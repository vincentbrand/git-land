//! Verdict engine — owned by **plan 02**.
//!
//! Runs `act` on one commit and answers green, red or unknown per job and
//! for the commit as a whole. **Unknown is the default**: nothing is ever
//! reported green unless the job really ran and passed.
//!
//! - [`plan`]: preflight. Reads the workflow files, lists the jobs `act`
//!   should run and marks the ones that cannot be judged locally.
//! - [`runner`]: one `act` invocation for all jobs, with timeout, log and
//!   the machine-wide lock.
//! - [`classify`]: turns `act --json` output into a status per job, by the
//!   rule table of `notes/act-findings.md` (data in `rules.json`).
//! - [`cache`]: the result store.
//! - [`reason`]: the machine-readable reason categories.
//! - [`containers`]: finding and removing containers a stopped run left.
//! - [`doctor`]: what `git land doctor` should report about the setup.
//!
//! # For the other plans
//!
//! - [`check_commit`] checks a commit in a checkout of exactly that commit.
//! - [`cached_for_tree`] answers from the cache alone, by tree (plan 04).
//! - A [`JobResult`] carries its reason as `"<code>: <text>"`. Use
//!   [`JobResult::reason_code`], [`JobResult::is_infrastructure`] and
//!   [`JobResult::is_skipped`] instead of parsing it.
//! - **Skipped jobs.** With `act.if_skipped = "not-applicable"` a job whose
//!   own `if:` is false for the commit is *skipped*: it has
//!   [`Verdict::Unknown`] (so code that ignores this can never show it
//!   green) and the reason code `not-applicable`, and [`aggregate`] leaves
//!   it out. [`JobResult::status`] gives the four states.
//! - A check without any job has one entry with the job id
//!   [`RUN_LEVEL_JOB_ID`] that carries the reason.

pub mod cache;
pub mod classify;
pub mod containers;
pub mod doctor;
pub mod interrupt;
pub mod plan;
pub mod reason;
pub mod runner;
pub mod workflow;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::state::db::Migration;

pub use interrupt::interrupted;
pub use reason::reason_is_infrastructure;

/// Tables owned by the verdict engine (result cache). Registered in
/// [`crate::state::db::REGISTRY`].
pub const MIGRATIONS: &[Migration] = cache::MIGRATIONS;

/// `job_id` of the single entry of a check that has no job to show (no
/// workflow listens to the event, a workflow file is invalid).
pub const RUN_LEVEL_JOB_ID: &str = "*";

/// The three answers of a local check. Unknown is the default: a job is
/// only green or red when the evidence is clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Ran to the end and every step succeeded.
    Green,
    /// A step of the project's own workflow ran and failed.
    Red,
    /// Anything else: could not be judged locally.
    Unknown,
}

impl Verdict {
    /// `green`, `red` or `unknown`; the form used in JSON and the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Green => "green",
            Verdict::Red => "red",
            Verdict::Unknown => "unknown",
        }
    }

    /// Exit code of `git land check`: 0 green, 1 red, 2 unknown.
    pub fn exit_code(self) -> u8 {
        match self {
            Verdict::Green => crate::exit::OK,
            Verdict::Red => crate::exit::FAILED,
            Verdict::Unknown => crate::exit::UNKNOWN,
        }
    }

    /// Combine job verdicts into one: any red → red, otherwise any unknown
    /// → unknown, otherwise green. No jobs at all → unknown, never green.
    pub fn aggregate<I: IntoIterator<Item = Verdict>>(verdicts: I) -> Verdict {
        let mut any = false;
        let mut unknown = false;
        for verdict in verdicts {
            any = true;
            match verdict {
                Verdict::Red => return Verdict::Red,
                Verdict::Unknown => unknown = true,
                Verdict::Green => {}
            }
        }
        if !any || unknown {
            Verdict::Unknown
        } else {
            Verdict::Green
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Verdict {
    type Err = Error;

    fn from_str(text: &str) -> Result<Verdict> {
        match text {
            "green" => Ok(Verdict::Green),
            "red" => Ok(Verdict::Red),
            "unknown" => Ok(Verdict::Unknown),
            other => Err(Error::other(format!("invalid verdict `{other}`"))),
        }
    }
}

impl From<Verdict> for ExitCode {
    fn from(verdict: Verdict) -> ExitCode {
        ExitCode::from(verdict.exit_code())
    }
}

/// The outcome of one workflow job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    /// Stable identifier of the job (workflow file plus job key).
    pub job_id: String,
    /// Name shown to people.
    pub name: String,
    pub verdict: Verdict,
    /// Why the job is red or unknown. Every unknown carries a reason.
    pub reason: Option<String>,
    /// The step that failed, for red jobs.
    pub failed_step: Option<String>,
    pub duration_ms: u64,
}

/// The outcome of checking one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Full SHA of the checked commit.
    pub commit: String,
    /// Tree id of that commit; combinations are cached by it (plan 04).
    pub tree: String,
    /// [`aggregate`] of `jobs`.
    pub verdict: Verdict,
    pub jobs: Vec<JobResult>,
    /// Full `act` output under `<state-dir>/logs/`.
    pub log_path: PathBuf,
    /// True when the result came from the cache and nothing ran.
    pub cached: bool,
    pub duration_ms: u64,
}

/// The four states of a job. [`Verdict`] has three; `Skipped` is the
/// neutral one (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Green,
    Red,
    Unknown,
    /// Did not run because its own `if:` is false; counts for nothing.
    Skipped,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Green => "green",
            JobStatus::Red => "red",
            JobStatus::Unknown => "unknown",
            JobStatus::Skipped => "skipped",
        }
    }
}

impl JobResult {
    /// The machine-readable category of the reason, one of
    /// [`reason::ALL`]: `unsupported-runner`, `missing-secret`, `timeout`,
    /// ... `None` for a green job and for a reason the engine did not
    /// write.
    pub fn reason_code(&self) -> Option<&'static str> {
        self.reason
            .as_deref()
            .and_then(|text| reason::split(text).0)
    }

    /// The reason without its category prefix.
    pub fn reason_text(&self) -> Option<&str> {
        self.reason.as_deref().map(|text| reason::split(text).1)
    }

    /// The reason describes the machine or the moment (Docker down,
    /// timeout, a colliding run), not the job. Such a job must not go on
    /// the skip list.
    pub fn is_infrastructure(&self) -> bool {
        self.reason_code().is_some_and(reason_is_infrastructure)
    }

    /// The job did not run because its own `if:` is false, and
    /// `act.if_skipped = "not-applicable"` says that counts for nothing.
    /// Never true for a green or red job.
    pub fn is_skipped(&self) -> bool {
        self.verdict == Verdict::Unknown && self.reason_code() == Some(reason::NOT_APPLICABLE)
    }

    /// The entry stands for the whole check, not for a job.
    pub fn is_run_level(&self) -> bool {
        self.job_id == RUN_LEVEL_JOB_ID
    }

    pub fn status(&self) -> JobStatus {
        match self.verdict {
            Verdict::Green => JobStatus::Green,
            Verdict::Red => JobStatus::Red,
            Verdict::Unknown if self.is_skipped() => JobStatus::Skipped,
            Verdict::Unknown => JobStatus::Unknown,
        }
    }
}

/// Knobs for one check. Construct with `CheckOptions::default()` and set
/// fields, so new options do not break callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckOptions {
    /// Ignore a cached result and run again.
    pub no_cache: bool,
    /// Kill `act` after this long instead of `act.timeout_minutes`.
    pub timeout: Option<std::time::Duration>,
}

/// The verdict of a whole check: any red job → red, otherwise any unknown
/// job → unknown, otherwise green. Skipped jobs ([`JobResult::is_skipped`])
/// are left out. No job left → unknown, never green: a check in which
/// nothing ran and passed is not green.
pub fn aggregate(jobs: &[JobResult]) -> Verdict {
    Verdict::aggregate(
        jobs.iter()
            .filter(|job| !job.is_skipped())
            .map(|job| job.verdict),
    )
}

/// The plan-06 hook as the engine calls it: `(workflow file, job id)` →
/// why the job must be unknown right now.
pub type Overrides<'a> = &'a dyn Fn(&str, &str) -> Result<Option<String>>;

/// Check `commit` with `act`, running in `workdir`.
///
/// `workdir` must be a checkout of exactly that commit: HEAD is `commit`
/// and there is no modified or untracked file (ignored files are fine;
/// act does not copy them). Anything else is an error, not a verdict,
/// because act copies the directory as it is into every job. Use a
/// self-contained clone, not a linked worktree: `git` inside a job fails
/// in a linked worktree (reported as unknown, `act-limitation`).
///
/// One `act` invocation runs all jobs. Jobs that preflight marks unknown
/// do not stop the others; when every job is unknown before the run, act
/// is not started. A result that is deterministic is stored and returned
/// for the same tree and settings without running again
/// (`CheckResult::cached`), unless `opts.no_cache`.
///
/// SIGINT, SIGTERM or SIGHUP to this process while act runs stops act
/// (with its containers) and the call returns an error; [`interrupted`]
/// then names the signal, so that the caller can clean up and exit with
/// [`interrupt::exit_code`]. See [`interrupt`].
///
/// Errors are for things that are wrong with the call or the machine's
/// setup (not a checkout of the commit, unreadable config or state). A
/// missing or broken `act`, Docker being down and timeouts are verdicts:
/// unknown, with an infrastructure reason.
pub fn check_commit(
    ctx: &Context,
    workdir: &Path,
    commit: &str,
    opts: &CheckOptions,
) -> Result<CheckResult> {
    check_commit_with(ctx, workdir, commit, opts, &|file, job| {
        crate::learning::preflight_override(ctx, file, job)
    })
}

/// The stored result for `tree` under the current config and machine
/// settings, without running anything; `None` when there is none. The
/// skip list and drift demotion are applied to it. `commit` in the result
/// is the commit the stored run checked.
pub fn cached_for_tree(ctx: &Context, tree: &str) -> Result<Option<CheckResult>> {
    cached_for_tree_with(ctx, tree, &|file, job| {
        crate::learning::preflight_override(ctx, file, job)
    })
}

/// [`cached_for_tree`] with the plan-06 hook passed in.
#[doc(hidden)]
pub fn cached_for_tree_with(
    ctx: &Context,
    tree: &str,
    overrides: Overrides,
) -> Result<Option<CheckResult>> {
    let Some(version) = runner::act_version(&ctx.act_binary()) else {
        return Ok(None);
    };
    let Some(key) = cache::key(ctx, &ctx.git(), tree, &version)? else {
        return Ok(None);
    };
    let Some(mut result) = cache::lookup(ctx, &key)? else {
        return Ok(None);
    };
    apply_overrides(&mut result, overrides)?;
    Ok(Some(result))
}

fn job_result(outcome: classify::Outcome) -> JobResult {
    JobResult {
        job_id: outcome.key,
        name: outcome.display,
        verdict: match outcome.status {
            classify::Status::Green => Verdict::Green,
            classify::Status::Red => Verdict::Red,
            // Skipped is unknown plus the `not-applicable` reason.
            classify::Status::Unknown | classify::Status::Skipped => Verdict::Unknown,
        },
        reason: outcome
            .reason
            .map(|reason| reason::format(reason.code, &reason.text)),
        failed_step: outcome.failed_step,
        duration_ms: outcome.duration_ms,
    }
}

fn unknown_job(job: &plan::PlannedJob, code: &'static str, text: &str) -> JobResult {
    JobResult {
        job_id: job.key.clone(),
        name: job.display.clone(),
        verdict: Verdict::Unknown,
        reason: Some(reason::format(code, text)),
        failed_step: None,
        duration_ms: 0,
    }
}

/// Turn every **green** job the hook names into unknown. Never the other
/// way; not for a job that is unknown or skipped already (that reason is
/// the more specific one); and never for a red job: a step that really
/// failed here stays red, whatever the skip list or drift say. An
/// override may take trust away from a green, it must not hide a failure.
fn apply_overrides(result: &mut CheckResult, overrides: Overrides) -> Result<()> {
    for job in &mut result.jobs {
        if job.verdict != Verdict::Green {
            continue;
        }
        let Some((file, id)) = job.job_id.split_once('/') else {
            continue;
        };
        if let Some(text) = overrides(file, id)? {
            job.verdict = Verdict::Unknown;
            job.reason = Some(reason::format(reason::PREFLIGHT_OVERRIDE, &text));
            job.failed_step = None;
        }
    }
    result.verdict = aggregate(&result.jobs);
    Ok(())
}

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// [`check_commit`] with the plan-06 hook passed in.
#[doc(hidden)]
pub fn check_commit_with(
    ctx: &Context,
    workdir: &Path,
    commit: &str,
    opts: &CheckOptions,
    overrides: Overrides,
) -> Result<CheckResult> {
    let started = std::time::Instant::now();
    let git = ctx.git_in(workdir);
    let wanted = git.rev_parse(&format!("{commit}^{{commit}}"))?;
    let head = git.rev_parse("HEAD^{commit}")?;
    if head != wanted {
        return Err(Error::other(format!(
            "{} is at {head}, not at the commit to check ({wanted})",
            workdir.display()
        )));
    }
    let top = git.run(["rev-parse", "--show-toplevel"])?;
    let same_dir = match (Path::new(&top).canonicalize(), workdir.canonicalize()) {
        (Ok(top), Ok(dir)) => top == dir,
        _ => false,
    };
    if !same_dir {
        return Err(Error::other(format!(
            "{} is not the root of a checkout",
            workdir.display()
        )));
    }
    // act copies the directory as it is: modified and untracked files
    // would be tested instead of the commit.
    let dirty = git.run(["status", "--porcelain", "--untracked-files=all"])?;
    if let Some(first) = dirty.lines().next() {
        return Err(Error::other(format!(
            "{} is not a clean checkout of {wanted} (`{}`): act would test files that are not in the commit",
            workdir.display(),
            first.trim()
        )));
    }
    let tree = git.tree_of(&wanted)?;

    let settings = plan::Settings::resolve(ctx, workdir)?;
    let planned = plan::plan(workdir, &settings)?;
    let binary = ctx.act_binary();
    let version = runner::act_version(&binary);
    let key = match &version {
        Some(version) => cache::key(ctx, &git, &tree, version)?,
        None => None,
    };
    // Without the submodules a job needs, neither red nor green means
    // anything (nor does a result stored before this was looked at).
    let unfilled = if planned.jobs.is_empty() {
        Vec::new()
    } else {
        crate::worktree::unfilled_submodules(&git, workdir)?
    };
    if let (false, true, Some(key)) = (opts.no_cache, unfilled.is_empty(), &key) {
        if let Some(mut result) = cache::lookup(ctx, key)? {
            result.commit = wanted;
            apply_overrides(&mut result, overrides)?;
            return Ok(result);
        }
    }

    let finish = |jobs: Vec<JobResult>, log_path: PathBuf| CheckResult {
        commit: wanted.clone(),
        tree: tree.clone(),
        verdict: aggregate(&jobs),
        jobs,
        log_path,
        cached: false,
        duration_ms: millis(started.elapsed()),
    };
    let note = |text: &str| -> Result<PathBuf> {
        let state = ctx.state();
        state.ensure()?;
        let short: String = wanted.chars().take(12).collect();
        let path = state.logs_dir().join(format!(
            "check-{short}-{}-{}.log",
            ctx.clock.now_millis(),
            std::process::id()
        ));
        std::fs::write(
            &path,
            format!("# git-land check of {wanted}\n# act was not run: {text}\n"),
        )
        .map_err(|err| Error::path("write", &path, err))?;
        Ok(path)
    };

    if !unfilled.is_empty() {
        let text = format!(
            "the commit uses submodules and local checks do not fill them in ({}): only GitHub can judge this",
            unfilled.join(", ")
        );
        let log = note(&text)?;
        let jobs = planned
            .jobs
            .iter()
            .map(|job| unknown_job(job, reason::SUBMODULES_MISSING, &text))
            .collect();
        return Ok(finish(jobs, log));
    }

    if planned.jobs.is_empty() {
        let why = planned.empty_reason.unwrap_or_else(|| {
            plan::Reason::new(reason::NO_JOBS_FOR_EVENT, "there is no job to run")
        });
        let log = note(&why.text)?;
        let job = JobResult {
            job_id: RUN_LEVEL_JOB_ID.to_string(),
            name: "(all jobs)".to_string(),
            verdict: Verdict::Unknown,
            reason: Some(reason::format(why.code, &why.text)),
            failed_step: None,
            duration_ms: 0,
        };
        return Ok(finish(vec![job], log));
    }

    // Jobs that are unknown before the run. When that is all of them, no
    // Docker time is spent: the check is unknown whatever act would print.
    let mut before: Vec<Option<JobResult>> = Vec::new();
    for job in &planned.jobs {
        before.push(match (&job.preflight, overrides(&job.file, &job.id)?) {
            (Some(hit), _) => Some(unknown_job(job, hit.code, &hit.text)),
            (None, Some(text)) => Some(unknown_job(job, reason::PREFLIGHT_OVERRIDE, &text)),
            (None, None) => None,
        });
    }
    if before.iter().all(Option::is_some) {
        let log = note("every job is unknown before the run")?;
        return Ok(finish(before.into_iter().flatten().collect(), log));
    }

    // Second line of defence against containers a stopped run of this
    // repository left behind (first: the sweep after the stopped run).
    // One bounded look; when Docker cannot be asked the run says why.
    let _ = containers::sweep_repository(ctx);

    // `-v` only where it is needed: it is the one way to see that act
    // skipped a job because of the job's own `if:`.
    let verbose = settings.if_skipped == crate::config::IfSkipped::NotApplicable
        && planned.jobs.iter().any(|job| job.if_expr.is_some());
    let run_started = std::time::Instant::now();
    let run = runner::run(
        ctx,
        workdir,
        &wanted,
        &settings,
        verbose,
        runner::timeout(ctx, opts.timeout)?,
    )?;
    // Waiting for the machine lock is not time this check computed: with
    // `act.concurrency` above 1 it is the run time of the check before it,
    // and the report would count that twice.
    let lock_wait = run_started.elapsed().saturating_sub(run.duration);
    if let Some(signal) = run.interrupted {
        // Not a verdict: the caller asks `interrupted()`, cleans up and
        // exits. Nothing is stored.
        return Err(Error::other(format!(
            "interrupted by {}; act was stopped (log: {})",
            interrupt::name(signal),
            run.log_path.display()
        )));
    }
    if let Some(held) = &run.lock_timeout {
        let jobs = planned
            .jobs
            .iter()
            .map(|job| unknown_job(job, reason::INFRA_MACHINE_LOCK_TIMEOUT, held))
            .collect();
        return Ok(finish(jobs, run.log_path));
    }
    if let Some(problem) = &run.spawn_error {
        let jobs = planned
            .jobs
            .iter()
            .map(|job| unknown_job(job, reason::ACT_NOT_RUNNABLE, problem))
            .collect();
        return Ok(finish(jobs, run.log_path));
    }
    let output = classify::RunOutput {
        stdout: &run.stdout,
        stderr: &run.stderr,
        exit_code: run.exit_code,
        timed_out: run.timed_out,
    };
    let jobs: Vec<JobResult> = classify::classify(&planned.jobs, &output, settings.if_skipped)
        .into_iter()
        .map(job_result)
        .collect();
    let mut result = finish(jobs, run.log_path);
    result.duration_ms = result.duration_ms.saturating_sub(millis(lock_wait));

    // Stored as act and the workflow files gave it, before the skip list
    // and drift demotion: those are applied on every read.
    let deterministic = !run.timed_out
        && result.jobs.iter().all(|job| {
            job.verdict == Verdict::Green
                || job
                    .reason_code()
                    .is_some_and(reason::reason_is_deterministic)
        });
    // The key is taken again: an image the run pulled has its id now. When
    // anything else changed meanwhile (an image tag moved, the secrets file
    // was edited) nobody knows what the run used, and nothing is stored.
    // Nor is the result of a job that reads the commit history: it does
    // not belong to the tree alone.
    if let (Some(before), Some(version)) = (&key, &version) {
        if let Some(after) = cache::key(ctx, &git, &tree, version)? {
            if cache::same_inputs(before, &after) {
                let storable = deterministic && !planned.reads_history;
                cache::record(ctx, &after, &mut result, storable)?;
            }
        }
    }
    apply_overrides(&mut result, overrides)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Verdict::{Green, Red, Unknown};

    fn job(verdict: Verdict) -> JobResult {
        JobResult {
            job_id: "ci.yml/test".to_string(),
            name: "test".to_string(),
            verdict,
            reason: None,
            failed_step: None,
            duration_ms: 0,
        }
    }

    fn agg(verdicts: &[Verdict]) -> Verdict {
        let jobs: Vec<JobResult> = verdicts.iter().copied().map(job).collect();
        aggregate(&jobs)
    }

    #[test]
    fn zero_jobs_is_unknown_never_green() {
        assert_eq!(agg(&[]), Unknown);
    }

    #[test]
    fn all_green_is_green() {
        assert_eq!(agg(&[Green]), Green);
        assert_eq!(agg(&[Green, Green, Green]), Green);
    }

    #[test]
    fn any_red_is_red_even_with_unknowns() {
        assert_eq!(agg(&[Red]), Red);
        assert_eq!(agg(&[Green, Red, Green]), Red);
        assert_eq!(agg(&[Unknown, Red]), Red);
        assert_eq!(agg(&[Red, Unknown, Green]), Red);
    }

    #[test]
    fn unknown_without_red_is_unknown() {
        assert_eq!(agg(&[Unknown]), Unknown);
        assert_eq!(agg(&[Green, Unknown]), Unknown);
        assert_eq!(agg(&[Unknown, Green, Green]), Unknown);
    }

    #[test]
    fn exhaustive_over_three_jobs() {
        let all = [Green, Red, Unknown];
        for a in all {
            for b in all {
                for c in all {
                    let set = [a, b, c];
                    let expected = if set.contains(&Red) {
                        Red
                    } else if set.contains(&Unknown) {
                        Unknown
                    } else {
                        Green
                    };
                    assert_eq!(agg(&set), expected, "{set:?}");
                }
            }
        }
    }

    fn job_with(verdict: Verdict, reason: &str) -> JobResult {
        JobResult {
            reason: Some(reason.to_string()),
            ..job(verdict)
        }
    }

    #[test]
    fn skipped_jobs_are_neutral_and_never_green() {
        let skipped = job_with(
            Unknown,
            "not-applicable: its `if:` (x) is false for this commit",
        );
        assert!(skipped.is_skipped());
        assert_eq!(skipped.status(), JobStatus::Skipped);
        assert_eq!(
            skipped.verdict, Unknown,
            "code that ignores `skipped` sees unknown, not green"
        );
        assert_eq!(aggregate(&[job(Green), skipped.clone()]), Green);
        assert_eq!(
            aggregate(&[skipped.clone(), job(Green), skipped.clone()]),
            Green
        );
        assert_eq!(aggregate(&[job(Red), skipped.clone()]), Red);
        assert_eq!(
            aggregate(&[job(Unknown), job(Green), skipped.clone()]),
            Unknown
        );
        // Nothing ran and passed: not green.
        assert_eq!(aggregate(std::slice::from_ref(&skipped)), Unknown);
        assert_eq!(aggregate(&[skipped.clone(), skipped.clone()]), Unknown);
        // The plain three-valued aggregate treats it as unknown.
        assert_eq!(Verdict::aggregate([Green, skipped.verdict]), Unknown);
        // The reason code alone does not make a green or red job skipped.
        assert!(!job_with(Green, "not-applicable: x").is_skipped());
        assert!(!job_with(Red, "not-applicable: x").is_skipped());
        assert_eq!(
            job_with(Green, "not-applicable: x").status(),
            JobStatus::Green
        );
        assert_eq!(
            serde_json::to_string(&JobStatus::Skipped).unwrap(),
            "\"skipped\""
        );
    }

    #[test]
    fn reason_codes_of_a_job() {
        let timeout = job_with(Unknown, "timeout: act was stopped");
        assert_eq!(timeout.reason_code(), Some("timeout"));
        assert_eq!(timeout.reason_text(), Some("act was stopped"));
        assert!(timeout.is_infrastructure());
        assert_eq!(timeout.status(), JobStatus::Unknown);
        let runner = job_with(
            Unknown,
            "unsupported-runner: runs-on label `macos-latest` has no image",
        );
        assert_eq!(runner.reason_code(), Some("unsupported-runner"));
        assert!(!runner.is_infrastructure());
        // A reason somebody else wrote has no code.
        let foreign = job_with(Unknown, "docker: not running");
        assert_eq!(foreign.reason_code(), None);
        assert_eq!(foreign.reason_text(), Some("docker: not running"));
        assert!(!foreign.is_infrastructure() && !foreign.is_skipped());
        assert_eq!(job(Green).reason_code(), None);
        assert!(!job(Green).is_run_level());
        assert!(reason_is_infrastructure("infra-docker-unavailable"));
        assert!(!reason_is_infrastructure("missing-secret"));
    }

    #[test]
    fn exit_codes_display_and_parsing() {
        assert_eq!(Green.exit_code(), 0);
        assert_eq!(Red.exit_code(), 1);
        assert_eq!(Unknown.exit_code(), 2);
        assert_eq!(Green.to_string(), "green");
        assert_eq!(format!("{Red}/{Unknown}"), "red/unknown");
        for verdict in [Green, Red, Unknown] {
            assert_eq!(verdict.to_string().parse::<Verdict>().unwrap(), verdict);
        }
        assert!("Green".parse::<Verdict>().is_err());
    }

    #[test]
    fn serde_is_lowercase() {
        assert_eq!(serde_json::to_string(&Unknown).unwrap(), "\"unknown\"");
        assert_eq!(serde_json::from_str::<Verdict>("\"red\"").unwrap(), Red);
        let result = CheckResult {
            commit: "c".to_string(),
            tree: "t".to_string(),
            verdict: Green,
            jobs: vec![job(Green)],
            log_path: PathBuf::from("/state/logs/c.log"),
            cached: false,
            duration_ms: 12,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["verdict"], "green");
        assert_eq!(json["jobs"][0]["verdict"], "green");
        assert_eq!(json["jobs"][0]["reason"], serde_json::Value::Null);
        assert_eq!(json["cached"], false);
        let back: CheckResult = serde_json::from_value(json).unwrap();
        assert_eq!(back, result);
    }
}
