//! `git land work [--once] [--max <n>]` — check queued entries until the
//! queue is empty (internal; the background runner of plan 06 calls
//! [`crate::worker::run_pending`] directly). Owned by **plan 03**.
//!
//! Exit code 0 when the worker ran, whatever the verdicts were. Interrupted
//! by SIGINT, SIGTERM or SIGHUP during a check: `act` is stopped, the
//! entries being checked go back to `queued` (the attempt is not counted),
//! the scratch checkouts are removed and the exit code is 128 plus the
//! signal number.

use std::process::ExitCode;

use crate::cli::WorkArgs;
use crate::context::Context;
use crate::engine::Verdict;
use crate::error::Result;
use crate::queue::short;
use crate::worker::{self, Limits, Outcome};

pub fn run(ctx: &Context, args: &WorkArgs) -> Result<ExitCode> {
    let limits = Limits {
        max_checks: if args.once { Some(1) } else { args.max },
        ..Limits::default()
    };
    let summary = worker::run_pending(ctx, &limits)?;

    for branch in &summary.recovery.requeued {
        println!("recovered {branch}: its check was interrupted, queued again");
    }
    for branch in &summary.recovery.gave_up {
        println!("recovered {branch}: its check was interrupted too often, stored as unknown");
    }
    for pid in &summary.recovery.stopped_processes {
        println!("stopped leftover act process {pid} of a dead worker");
    }
    for path in &summary.recovery.removed_worktrees {
        println!("removed leftover scratch worktree {}", path.display());
    }
    for check in &summary.checks {
        let commit = short(&check.commit);
        match &check.outcome {
            Outcome::Verdict(verdict) => println!("{} {commit}: {verdict}", check.branch),
            Outcome::Discarded => println!(
                "{} {commit}: result discarded (the branch moved or left the queue)",
                check.branch
            ),
            Outcome::Retry(why) => println!("{} {commit}: {why}; queued again", check.branch),
            Outcome::GaveUp(why) => println!("{} {commit}: unknown ({why})", check.branch),
        }
    }
    for warning in summary.recovery.warnings.iter().chain(&summary.warnings) {
        eprintln!("git-land: warning: {warning}");
    }
    if let Some(outage) = &summary.docker_down {
        eprintln!(
            "git-land: Docker is not running, so nothing can be checked; the branches stay queued ({})",
            outage.why
        );
    }
    if summary.checks.is_empty() {
        println!(
            "{}",
            if summary.docker_down.is_some() {
                "nothing checked"
            } else {
                "nothing queued"
            }
        );
    } else {
        println!(
            "checked {}: {} green, {} red, {} unknown, {} discarded",
            summary.checks.len(),
            summary.count(Verdict::Green),
            summary.count(Verdict::Red),
            summary.count(Verdict::Unknown),
            summary.discarded()
        );
    }
    if let Some(signal) = crate::engine::interrupted() {
        eprintln!(
            "git-land: interrupted by {}; act was stopped, the interrupted checks are queued again",
            crate::engine::interrupt::name(signal)
        );
        return Ok(ExitCode::from(crate::engine::interrupt::exit_code(signal)));
    }
    Ok(ExitCode::SUCCESS)
}
