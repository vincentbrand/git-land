//! `git land split <batch>` — send the branches of a failed batch as
//! regular PRs. Owned by **plan 05**.
//!
//! For a batch that failed on GitHub (`github-failed` in `git land
//! status`): the batch is given up, each of its branches that still waits
//! for the decision is pushed under its own name at exactly the commit
//! that was in the batch and gets an ordinary PR, and the batch PR is
//! closed with a comment that lists them. GitHub then judges every branch
//! separately. See [`crate::handoff::orchestrate::split`].
//!
//! `<batch>` is the number `git land status` shows (`7`, `#7` and
//! `land/batch-7` work too).
//!
//! # Exit code
//!
//! | Code | Meaning |
//! |---|---|
//! | 0 | every branch that was to be sent has its PR, or the batch turned out to be merged on GitHub and has landed |
//! | 1 | the batch was given up, but a branch has no PR yet (the output says why; the next `git land go` or the runner continues) |
//! | 4 | nothing was changed: no such batch, the batch did not fail on GitHub, or the command could not run |

use std::process::ExitCode;

use crate::cli::BatchArgs;
use crate::context::Context;
use crate::error::Result;
use crate::exit;
use crate::handoff;

pub fn run(ctx: &Context, args: &BatchArgs) -> Result<ExitCode> {
    let report = handoff::split(ctx, &args.batch)?;
    if report.already_merged {
        println!(
            "batch {}: its pull request was merged on GitHub; it has landed and nothing was split",
            report.batch
        );
        for line in report.step.lines() {
            println!("handoff:   {line}");
        }
        return Ok(ExitCode::from(exit::OK));
    }
    println!(
        "batch {}: given up; {}",
        report.batch,
        match report.sent.len() {
            0 => "no branch was left to send".to_string(),
            1 => "1 branch goes to GitHub on its own".to_string(),
            count => format!("{count} branches go to GitHub on their own"),
        }
    );
    for skipped in &report.skipped {
        println!("not sent:  {}: {}", skipped.branch, skipped.reason);
    }
    for line in report.step.lines() {
        println!("handoff:   {line}");
    }
    let all_sent = report.sent.iter().all(|branch| {
        report
            .step
            .submitted
            .iter()
            .any(|item| item.kind == "regular" && &item.branch == branch)
    });
    Ok(ExitCode::from(if all_sent {
        exit::OK
    } else {
        exit::FAILED
    }))
}
