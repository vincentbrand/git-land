//! `git land remove <branch>` — take a branch out of the queue. Owned by
//! **plan 03**.
//!
//! Works in every state except `batched` (the batch has to land or come
//! back first). A check that is running for the branch is abandoned: its
//! result is thrown away when it finishes. The branch itself is not
//! touched.

use std::process::ExitCode;

use crate::cli::RemoveArgs;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::queue::{Queue, RemoveOutcome};

pub fn run(ctx: &Context, args: &RemoveArgs) -> Result<ExitCode> {
    let branch = args
        .branch
        .strip_prefix("refs/heads/")
        .unwrap_or(&args.branch);
    let not_queued = || Error::other(format!("{branch} is not in the queue"));
    if !ctx.state().db_path().is_file() {
        return Err(not_queued());
    }
    let queue = Queue::open(ctx)?;
    let outcome = {
        let _lock = ctx.lock()?;
        let outcome = queue.remove(branch)?;
        if let RemoveOutcome::Removed(entry) = &outcome {
            // So the background runner does not pick the branch up again
            // at this commit.
            if let Err(err) = crate::daemon::pickup::dismiss(ctx, branch, &entry.commit) {
                eprintln!("warning: {err}; a running `git land run` may queue {branch} again");
            }
        }
        outcome
    };
    match outcome {
        RemoveOutcome::Removed(entry) => {
            println!(
                "removed {branch} from the queue (was {} at {})",
                entry.state,
                entry.short_commit()
            );
            Ok(ExitCode::SUCCESS)
        }
        RemoveOutcome::NotFound => Err(not_queued()),
        RemoveOutcome::InBatch(entry) => Err(Error::other(format!(
            "{branch} is part of batch {}, which is being handed off; it cannot be removed now",
            entry
                .batch_id
                .map_or_else(|| "?".to_string(), |id| id.to_string())
        ))),
    }
}
