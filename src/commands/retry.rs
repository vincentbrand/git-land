//! `git land retry <batch>` — send a failed batch again after a fix. Owned
//! by **plan 05**.
//!
//! For a batch that failed on GitHub (`github-failed` in `git land
//! status`): the old batch is given up, the holds on its branches are
//! released, branches that got a fix are checked, and everything is
//! assembled into a **new** batch exactly as `git land go` would (fresh
//! merge on the current target, fresh final local run). The new batch is
//! sent, and the old PR is closed with a comment that points to the new
//! one. See [`crate::handoff::orchestrate::retry`].
//!
//! `<batch>` is the number `git land status` shows (`7`, `#7` and
//! `land/batch-7` work too).
//!
//! # Exit code
//!
//! | Code | Meaning |
//! |---|---|
//! | 0 | the new batch is on GitHub, or the old one turned out to be merged there and has landed |
//! | 1 | the old batch was given up, but no new batch is on GitHub yet (nothing could be assembled, it could not be sent, or with `auto_merge` another batch is undecided on GitHub); the output says why and the next `git land go` or the runner continues |
//! | 4 | nothing was changed: no such batch, the batch did not fail on GitHub, or the command could not run |

use std::process::ExitCode;

use crate::cli::BatchArgs;
use crate::context::Context;
use crate::error::Result;
use crate::exit;
use crate::handoff;

pub fn run(ctx: &Context, args: &BatchArgs) -> Result<ExitCode> {
    let report = handoff::retry(ctx, &args.batch)?;
    if report.already_merged {
        println!(
            "batch {}: its pull request was merged on GitHub; it has landed and nothing was retried",
            report.old_batch
        );
        for line in report.step.lines() {
            println!("handoff:   {line}");
        }
        return Ok(ExitCode::from(exit::OK));
    }
    println!(
        "batch {}: given up; {}",
        report.old_batch,
        match report.released.len() {
            0 => "none of its branches was still waiting".to_string(),
            1 => format!("{} is back in the pool", report.released[0]),
            count => format!("{count} branches are back in the pool"),
        }
    );
    println!("assembly:  {}", report.assembly);
    for line in report.step.lines() {
        println!("handoff:   {line}");
    }
    let sent = report.new_batch.as_ref().is_some_and(|new| {
        new.state == crate::batch::BatchState::HandedOff
            || report
                .step
                .submitted
                .iter()
                .any(|item| item.batch_id == Some(new.id) && item.kind == "batch")
    });
    match (&report.new_batch, sent) {
        (Some(new), true) => println!(
            "result:    batch {} replaces batch {}",
            new.id, report.old_batch
        ),
        (Some(new), false) => println!(
            "result:    batch {} is ready but was not sent; `git land go` tries again",
            new.id
        ),
        (None, _) => {
            println!("result:    no new batch; the branches stay in the queue for the next batch")
        }
    }
    Ok(ExitCode::from(if sent { exit::OK } else { exit::FAILED }))
}
