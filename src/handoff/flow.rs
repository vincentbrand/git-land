//! The two steps every handoff goes through, batch or regular:
//! [`submit`] (record, push, open the PR) and [`follow`] (read GitHub's
//! answer, store it, merge if configured). Both can be called again at any
//! time, after a crash at any point, without pushing or opening anything
//! twice.
//!
//! What stays with the caller: deciding *what* to hand off (a ready batch,
//! an unknown branch), building the PR text from its own data
//! ([`crate::handoff::body`]) and reacting to the [`Progress`] (queue
//! states, drift events, `retry`, `split`).

use rusqlite::Connection;

use crate::context::Context;
use crate::error::{Error, Result};

use super::body::PrText;
use super::github::{GitHub, MergeOptions, MergeOutcome, NewPr, PrState, Rollup};
use super::records::{
    get_handoff, record_checks, record_handoff, set_pr, set_status, Handoff, HandoffStatus,
    NewHandoff,
};

/// Colour and description of labels [`submit`] creates when missing.
const LABEL_COLOR: &str = "ededed";
const LABEL_DESCRIPTION: &str = "Sent by git land outside a batch";

/// Where a handoff stands after [`follow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// GitHub has not decided: no checks yet, some still running, or a
    /// failure whose other jobs have not finished.
    Waiting,
    /// GitHub is green and the PR is open: it waits for a person to merge
    /// it (`handoff.auto_merge = false`).
    Green,
    /// GitHub's checks failed; the PR stays open and the handoff is
    /// `failed`. `failed` names the checks that failed or were cancelled.
    Red { failed: Vec<String> },
    /// Every check was skipped: GitHub ran nothing. Not green.
    NothingRan,
    /// The PR is merged; the handoff is `merged`.
    Merged { merge_commit: Option<String> },
    /// The PR was closed without a merge; the handoff is `closed`.
    Closed,
}

/// Record the handoff, push the commit and make sure its PR exists.
/// Returns the stored handoff, normally in status `pr_open`.
///
/// Order matters and is kept: the record comes first (the gate needs it),
/// then the push, then the PR. A handoff that is already over (`merged`,
/// `closed`, `failed`) is returned as it is and nothing is sent.
pub fn submit(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    new: &NewHandoff,
    text: &PrText,
    labels: &[String],
) -> Result<Handoff> {
    let now = || ctx.clock.now();
    let handoff = record_handoff(conn, new, now())?;
    if !handoff.status.allows_push() {
        return Ok(handoff);
    }
    github.push(&handoff.sha, handoff.head_branch())?;
    if handoff.status == HandoffStatus::Recorded {
        set_status(conn, handoff.id, HandoffStatus::Pushed, now())?;
    }
    for label in labels {
        github.ensure_label(label, LABEL_COLOR, LABEL_DESCRIPTION)?;
    }
    let ensured = github.ensure_pr(&NewPr {
        head: handoff.head_branch().to_string(),
        base: handoff.target_branch.clone(),
        title: text.title.clone(),
        body: text.body.clone(),
        labels: labels.to_vec(),
    })?;
    set_pr(conn, handoff.id, ensured.pr.number, &ensured.pr.url, now())?;
    get_handoff(conn, handoff.id)
}

/// Ask GitHub how the PR of `handoff` is doing, store the per-job results
/// and update the handoff's status.
///
/// `expected_jobs` are check names that must have reported before the PR
/// counts as green (see
/// [`Checks::rollup_expecting`](super::github::Checks::rollup_expecting));
/// pass the job names of the local run, or nothing.
///
/// On green with `handoff.auto_merge` on, the PR is merged here (a merge
/// commit, and only if its head is still the recorded commit).
pub fn follow(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    handoff: &Handoff,
    expected_jobs: &[String],
) -> Result<Progress> {
    follow_with(
        ctx,
        conn,
        github,
        handoff,
        expected_jobs,
        ctx.config.handoff.auto_merge,
    )
}

/// [`follow`] with the caller deciding whether a green PR is merged here
/// (`merge`); the orchestration says no when it has reasons the checks
/// cannot show.
pub fn follow_with(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    handoff: &Handoff,
    expected_jobs: &[String],
    merge: bool,
) -> Result<Progress> {
    let now = || ctx.clock.now();
    let number = handoff.pr_number.ok_or_else(|| {
        Error::State(format!(
            "handoff {} of {} has no pull request yet",
            handoff.id,
            handoff.head_branch()
        ))
    })?;
    let pr = github.pr(number)?;
    match pr.state {
        PrState::Merged => {
            // Keep GitHub's final per-job answers for drift detection.
            if let Ok(checks) = github.checks(number) {
                record_checks(conn, handoff.id, &checks.runs, now())?;
            }
            set_status(conn, handoff.id, HandoffStatus::Merged, now())?;
            return Ok(Progress::Merged {
                merge_commit: pr.merge_commit,
            });
        }
        PrState::Closed => {
            set_status(conn, handoff.id, HandoffStatus::Closed, now())?;
            return Ok(Progress::Closed);
        }
        PrState::Open => {}
    }

    let checks = github.checks(number)?;
    record_checks(conn, handoff.id, &checks.runs, now())?;
    match checks.rollup_expecting(expected_jobs) {
        Rollup::Pending => Ok(Progress::Waiting),
        // Wait for the other jobs, so the stored results are final.
        Rollup::Failure if !checks.is_complete() => Ok(Progress::Waiting),
        Rollup::Failure => {
            set_status(conn, handoff.id, HandoffStatus::Failed, now())?;
            Ok(Progress::Red {
                failed: checks.failed().iter().map(|run| run.name.clone()).collect(),
            })
        }
        Rollup::NothingRan => Ok(Progress::NothingRan),
        Rollup::Success => {
            if handoff.status == HandoffStatus::Failed {
                // Re-run on GitHub and green now.
                set_status(conn, handoff.id, HandoffStatus::PrOpen, now())?;
            }
            if !merge {
                return Ok(Progress::Green);
            }
            let options = MergeOptions {
                match_head: Some(handoff.sha.clone()),
                ..MergeOptions::default()
            };
            match github.merge(number, &options)? {
                MergeOutcome::Merged(pr) => {
                    set_status(conn, handoff.id, HandoffStatus::Merged, now())?;
                    Ok(Progress::Merged {
                        merge_commit: pr.merge_commit,
                    })
                }
                MergeOutcome::AutoMergeEnabled(_) => Ok(Progress::Green),
            }
        }
    }
}
