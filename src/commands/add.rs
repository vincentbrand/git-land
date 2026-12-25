//! `git land add [<branch>]` — put a branch in the queue at its current
//! commit. Owned by **plan 03**.
//!
//! - No branch given: the branch checked out where the command runs.
//! - Already in the queue at this commit: nothing happens, whatever the
//!   entry's state. A red entry is checked again only after the branch
//!   moved (push a fix, then add); `git land remove` followed by `add`
//!   forces a new check of the same commit.
//! - In the queue at an older commit: the old verdict is stale, the entry
//!   goes back to `queued` at the new commit.
//!
//! Only the branch's commit is read. Nothing is checked out and no branch
//! is changed.

use std::process::ExitCode;

use crate::cli::AddArgs;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::queue::{short, AddOutcome, Queue, StaleEvent};

pub fn run(ctx: &Context, args: &AddArgs) -> Result<ExitCode> {
    let git = ctx.git();
    let branch = match &args.branch {
        Some(name) => name.strip_prefix("refs/heads/").unwrap_or(name).to_string(),
        None => git.current_branch()?.ok_or_else(|| {
            Error::other("HEAD is detached here: name the branch (`git land add <branch>`)")
        })?,
    };
    refuse_special(ctx, &branch)?;
    // Fail on a missing branch before any state is created.
    git.resolve_branch(&branch)?;

    let queue = Queue::open(ctx)?;
    let (outcome, stale) = {
        // Resolve and record under the lock, so two adds of a moving
        // branch cannot store the older commit last.
        let _lock = ctx.lock()?;
        let commit = git.resolve_branch(&branch)?;
        let outcome = queue.add(&branch, &commit)?;
        (outcome, queue.requeue_stale(&git)?)
    };

    match &outcome {
        AddOutcome::Added(entry) => {
            println!("queued {branch} at {}", entry.short_commit());
        }
        AddOutcome::Unchanged(entry) => {
            println!(
                "{branch} is already in the queue at {} ({}); nothing to do",
                entry.short_commit(),
                entry.state
            );
        }
        AddOutcome::Updated {
            entry,
            previous_commit,
        } => {
            println!(
                "queued {branch} at {} (was queued at {})",
                entry.short_commit(),
                short(previous_commit)
            );
        }
        AddOutcome::Requeued {
            entry,
            previous_state,
            previous_commit,
        } => {
            println!(
                "queued {branch} at {} (was {previous_state} at {})",
                entry.short_commit(),
                short(previous_commit)
            );
        }
        AddOutcome::InBatch(entry) => {
            return Err(Error::other(format!(
                "{branch} is part of batch {} at {}, which is being handed off; \
                 add it again when the batch has landed or come back",
                entry
                    .batch_id
                    .map_or_else(|| "?".to_string(), |id| id.to_string()),
                entry.short_commit()
            )));
        }
    }
    report_stale(&stale, Some(&branch));

    // Never under the lock: plan 04 takes it itself.
    if let Err(err) = crate::batch::on_pool_changed(ctx) {
        eprintln!("git-land: warning: evaluating the batch triggers failed: {err}");
    }
    Ok(ExitCode::SUCCESS)
}

/// The target branch and the tool's own integration branches are never
/// queued.
fn refuse_special(ctx: &Context, branch: &str) -> Result<()> {
    if branch == ctx.config.target.branch {
        return Err(Error::other(format!(
            "`{branch}` is the target branch; batches land there, it cannot be queued"
        )));
    }
    let prefix = &ctx.config.handoff.batch_branch_prefix;
    if branch.starts_with("land/") || (!prefix.is_empty() && branch.starts_with(prefix.as_str())) {
        return Err(Error::other(format!(
            "`{branch}` is an integration branch of git-land; it cannot be queued"
        )));
    }
    Ok(())
}

/// Tell the user what the stale sweep changed (on stderr, so stdout stays
/// parseable). `skip` names a branch the caller reports itself.
pub(crate) fn report_stale(events: &[StaleEvent], skip: Option<&str>) {
    for event in events {
        match event {
            StaleEvent::Requeued {
                branch,
                previous_state,
                previous_commit,
                commit,
            } if Some(branch.as_str()) != skip => eprintln!(
                "git-land: {branch} moved from {} to {}: was {previous_state}, queued again",
                short(previous_commit),
                short(commit)
            ),
            StaleEvent::Dropped {
                branch,
                previous_state,
                ..
            } if Some(branch.as_str()) != skip => eprintln!(
                "git-land: {branch} no longer exists: removed from the queue (was {previous_state})"
            ),
            _ => {}
        }
    }
}
