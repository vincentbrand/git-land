//! `git land check [<branch>] [--json]` — run the local check on one
//! branch and print the verdict. Owned by **plan 02**.
//!
//! Read-only for the user: the commit is checked in a scratch checkout
//! under the state directory, never in the worktree the command was
//! started in, and no branch is moved. Without an argument the current
//! `HEAD` is checked (the commit, not uncommitted work); the argument may
//! also be any commit-ish.
//!
//! Exit code: 0 green, 1 red, 2 unknown; 4 when the check could not be
//! made at all. Interrupted by SIGINT, SIGTERM or SIGHUP while `act`
//! runs: act and its containers are stopped, the scratch checkout is
//! removed, nothing is stored and the exit code is 128 plus the signal
//! number (130, 143, 129).
//!
//! # `--json`
//!
//! One JSON object on stdout; fields are only ever added:
//!
//! ```json
//! {
//!   "branch": "agent/foo",            // null for a detached HEAD or a commit-ish
//!   "commit": "<full sha>",
//!   "tree": "<tree id>",
//!   "verdict": "green" | "red" | "unknown",
//!   "cached": false,                  // true: nothing ran, the stored result was used
//!   "log_path": "<state dir>/logs/check-….log",
//!   "duration_ms": 1234,
//!   "jobs": [{
//!     "job_id": "ci.yml/test",        // <workflow file>/<job key>; "*" stands for the whole check
//!     "name": "CI / Unit tests",
//!     "verdict": "green" | "red" | "unknown",
//!     "status": "green" | "red" | "unknown" | "skipped",
//!     "reason": "step-failed: step \"Run tests\" failed",   // null for green (except `flaky: ...`)
//!     "reason_code": "step-failed",   // see engine::reason::ALL; null for green
//!     "reason_text": "step \"Run tests\" failed",
//!     "infrastructure": false,        // the reason is the machine's, not the job's
//!     "failed_step": "Run tests",     // null unless a step is to blame
//!     "duration_ms": 96
//!   }]
//! }
//! ```
//!
//! Everything but `branch`, `status`, `reason_code`, `reason_text` and
//! `infrastructure` is [`crate::engine::CheckResult`] as serde writes it.
//! A job with `"status": "skipped"` (only with
//! `act.if_skipped = "not-applicable"`) has `"verdict": "unknown"` and does
//! not count towards the check's verdict.

use std::process::ExitCode;

use crate::cli::CheckArgs;
use crate::context::Context;
use crate::engine::{self, CheckOptions, CheckResult};
use crate::error::{Error, Result};
use crate::worktree::Scratch;

/// Set to a non-empty value other than `0` to ignore the result cache.
pub const ENV_NO_CACHE: &str = "GIT_LAND_NO_CACHE";

pub fn run(ctx: &Context, args: &CheckArgs) -> Result<ExitCode> {
    let git = ctx.git();
    let (branch, commit) = match &args.branch {
        None => (git.current_branch()?, git.rev_parse("HEAD^{commit}")?),
        Some(name) => match is_branch(&git, name).then(|| git.resolve_branch(name)) {
            Some(Ok(commit)) => (Some(name.clone()), commit),
            _ => {
                let commit = git.rev_parse(&format!("{name}^{{commit}}")).map_err(|_| {
                    Error::other(format!("`{name}` is neither a local branch nor a commit"))
                })?;
                (None, commit)
            }
        },
    };
    let opts = CheckOptions {
        no_cache: std::env::var_os(ENV_NO_CACHE)
            .is_some_and(|value| !value.is_empty() && value != "0"),
        ..CheckOptions::default()
    };

    // A stored result needs no checkout at all.
    let stored = if opts.no_cache {
        None
    } else {
        engine::cached_for_tree(ctx, &git.tree_of(&commit)?)?
    };
    let result = match stored {
        Some(mut result) => {
            result.commit = commit.clone();
            result
        }
        None => {
            // Never the user's checkout: act copies the directory as it is
            // on disk, and the user may be in the middle of something.
            if crate::progress::interactive() {
                let short = commit.get(..12).unwrap_or(&commit);
                let what = match &branch {
                    Some(branch) => format!("{branch} ({short})"),
                    None => short.to_string(),
                };
                crate::progress::note(&format!(
                    "git-land: checking {what} with act; this can take a few minutes (Ctrl-C stops it)"
                ));
            }
            let ticker = crate::progress::Ticker::start("running the workflow locally");
            let scratch = Scratch::create(ctx, &commit)?;
            let checked = engine::check_commit(ctx, scratch.path(), &commit, &opts);
            let removed = scratch.remove();
            drop(ticker);
            if let Some(signal) = engine::interrupted() {
                // act was stopped and the scratch checkout is gone; end
                // the way a process ended by that signal is reported.
                eprintln!(
                    "git-land: interrupted by {}; act was stopped, nothing was stored",
                    engine::interrupt::name(signal)
                );
                return Ok(ExitCode::from(engine::interrupt::exit_code(signal)));
            }
            let result = checked?;
            removed?;
            result
        }
    };

    // Skip list, per-job history and compute time (plan 06). Cannot fail.
    crate::learning::observe_run(ctx, &result, crate::learning::Source::Direct);

    if args.json {
        println!("{}", to_json(branch.as_deref(), &result));
    } else {
        print!("{}", to_table(branch.as_deref(), &result));
    }
    Ok(result.verdict.into())
}

/// Is `name` exactly the name of a local branch (and not an expression
/// such as `develop~2` that merely starts with one)?
fn is_branch(git: &crate::git::Git, name: &str) -> bool {
    git.run_unchecked([
        "show-ref",
        "--verify",
        "--quiet",
        &format!("refs/heads/{name}"),
    ])
    .is_ok_and(|output| output.success())
}

/// The documented `--json` object.
pub fn to_json(branch: Option<&str>, result: &CheckResult) -> serde_json::Value {
    let mut value = serde_json::to_value(result).unwrap_or_default();
    value["branch"] = branch.into();
    if let Some(jobs) = value["jobs"].as_array_mut() {
        for (json, job) in jobs.iter_mut().zip(&result.jobs) {
            json["status"] = job.status().as_str().into();
            json["reason_code"] = job.reason_code().into();
            json["reason_text"] = job.reason_text().into();
            json["infrastructure"] = job.is_infrastructure().into();
        }
    }
    value
}

/// The table for people: one line per job, then the verdict and the log.
pub fn to_table(branch: Option<&str>, result: &CheckResult) -> String {
    let name_width = result
        .jobs
        .iter()
        .map(|job| job.name.chars().count())
        .chain(["JOB".len()])
        .max()
        .unwrap_or(3);
    let mut out = format!("{:<name_width$}  {:<7}  REASON\n", "JOB", "VERDICT");
    for job in &result.jobs {
        let line = format!(
            "{:<name_width$}  {:<7}  {}",
            job.name,
            job.status().as_str(),
            job.reason.as_deref().unwrap_or("")
        );
        out.push_str(line.trim_end());
        out.push('\n');
    }
    let short: String = result.commit.chars().take(12).collect();
    let what = match branch {
        Some(branch) => format!("{branch} ({short})"),
        None => short,
    };
    out.push_str(&format!(
        "\n{what}: {}{}\nlog: {}\n",
        result.verdict,
        if result.cached {
            " (cached, nothing ran)"
        } else {
            ""
        },
        result.log_path.display()
    ));
    out
}
