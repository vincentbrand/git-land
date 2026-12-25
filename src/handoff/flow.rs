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
use crate::queue::short;
use crate::state::db::{meta_get, meta_set};

use super::body::PrText;
use super::github::{
    ExpectedCheck, GitHub, MergeOptions, MergeOutcome, NewPr, PrState, PullRequest, Rollup,
};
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
    /// The PR is not at the recorded commit: GitHub has not taken in a
    /// push yet, or somebody else pushed to the branch. Whatever checks it
    /// shows are not about our commit and are not looked at.
    OtherHead { head: Option<String> },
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
    submit_noting(ctx, conn, github, new, text, labels, &mut Vec::new())
}

/// [`submit`], with what went wrong without stopping it added to
/// `warnings`: a label that cannot be created is left off the PR.
pub fn submit_noting(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    new: &NewHandoff,
    text: &PrText,
    labels: &[String],
    warnings: &mut Vec<String>,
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
    let mut usable = Vec::new();
    for label in labels {
        match github.ensure_label(label, LABEL_COLOR, LABEL_DESCRIPTION) {
            Ok(()) => usable.push(label.clone()),
            Err(err) => warnings.push(format!(
                "the pull request of {} goes without the label `{label}`: {err}",
                handoff.head_branch()
            )),
        }
    }
    let ensured = github.ensure_pr(&NewPr {
        head: handoff.head_branch().to_string(),
        base: handoff.target_branch.clone(),
        title: text.title.clone(),
        body: text.body.clone(),
        labels: usable,
    })?;
    set_pr(conn, handoff.id, ensured.pr.number, &ensured.pr.url, now())?;
    get_handoff(conn, handoff.id)
}

/// The PR of `handoff` as GitHub has it now, and only that PR: a number
/// means something else in another repository, and which repository is
/// asked follows from the configuration of the moment. It is ours when its
/// head is our branch in the repository itself, and it is at the recorded
/// commit or has the recorded URL (somebody may have pushed to it).
pub fn pr_of(github: &GitHub, handoff: &Handoff) -> Result<PullRequest> {
    let number = handoff.pr_number.ok_or_else(|| {
        Error::State(format!(
            "handoff {} of {} has no pull request yet",
            handoff.id,
            handoff.head_branch()
        ))
    })?;
    let pr = github.pr(number)?;
    let same_url = handoff
        .pr_url
        .as_deref()
        .is_some_and(|url| url.eq_ignore_ascii_case(&pr.url));
    let ours = pr.head == handoff.head_branch()
        && !pr.cross_repository
        && (same_url || pr.head_sha.as_deref() == Some(handoff.sha.as_str()));
    if ours {
        Ok(pr)
    } else {
        Err(Error::other(format!(
            "pull request #{number} is {} from `{}` now, not the one recorded for {} ({}); \
             nothing was done with it. Does `{}` still name the same repository?",
            pr.url,
            pr.head,
            handoff.head_branch(),
            handoff.pr_url.as_deref().unwrap_or("no URL recorded"),
            handoff.remote
        )))
    }
}

fn merged_head_key(handoff_id: i64) -> String {
    format!("handoff.merged_head.{handoff_id}")
}

/// The head a merged PR had when it was not the recorded commit: somebody
/// pushed to it, so what landed may not be exactly what was handed off.
pub fn merged_at_other_head(conn: &Connection, handoff_id: i64) -> Result<Option<String>> {
    Ok(meta_get(conn, &merged_head_key(handoff_id))?.filter(|head| !head.is_empty()))
}

/// Store that the PR of `handoff` was merged.
pub fn record_merge(
    ctx: &Context,
    conn: &Connection,
    handoff: &Handoff,
    pr: &PullRequest,
) -> Result<()> {
    if pr.head_sha.as_deref() != Some(handoff.sha.as_str()) {
        // Before the status, so no crash can lose it.
        let head = pr.head_sha.as_deref().unwrap_or("an unknown commit");
        meta_set(conn, &merged_head_key(handoff.id), head)?;
    }
    set_status(conn, handoff.id, HandoffStatus::Merged, ctx.clock.now())
}

/// Ask GitHub how the PR of `handoff` is doing, store the per-job results
/// and update the handoff's status. Merges nothing.
///
/// `expected` are the jobs that must have been judged before the PR counts
/// as green (see
/// [`Checks::rollup_expecting`](super::github::Checks::rollup_expecting));
/// pass the jobs of the local run, or nothing.
///
/// Checks count only while the PR's head is the recorded commit. `gh`
/// reports the checks without saying which commit they are for, so the
/// head is read before them and, when they decide something, once more
/// after them.
pub fn look(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    handoff: &Handoff,
    expected: &[ExpectedCheck],
) -> Result<Progress> {
    let now = || ctx.clock.now();
    let pr = pr_of(github, handoff)?;
    let at_our_commit = |pr: &PullRequest| pr.head_sha.as_deref() == Some(handoff.sha.as_str());
    if pr.state != PrState::Closed && pr.base != handoff.target_branch {
        return Err(Error::other(format!(
            "pull request #{} goes into `{}` now, not into `{}`; it is not followed until that is \
             undone or it is closed",
            pr.number, pr.base, handoff.target_branch
        )));
    }
    match pr.state {
        PrState::Merged => {
            // Keep GitHub's final per-job answers for drift detection.
            if at_our_commit(&pr) {
                if let Ok(checks) = github.checks(pr.number) {
                    record_checks(conn, handoff.id, &checks.runs, now())?;
                }
            }
            record_merge(ctx, conn, handoff, &pr)?;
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
    if !at_our_commit(&pr) {
        return Ok(Progress::OtherHead { head: pr.head_sha });
    }

    let checks = github.checks(pr.number)?;
    let rollup = checks.rollup_expecting(expected);
    if rollup != Rollup::Pending {
        let after = pr_of(github, handoff)?;
        if !at_our_commit(&after) {
            return Ok(Progress::OtherHead {
                head: after.head_sha,
            });
        }
    }
    record_checks(conn, handoff.id, &checks.runs, now())?;
    match rollup {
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
            Ok(Progress::Green)
        }
    }
}

/// Merge the PR of `handoff`, which [`look`] has just called
/// [`Progress::Green`]: with a merge commit, and only if its head is still
/// the recorded commit.
pub fn merge_green(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    handoff: &Handoff,
) -> Result<Progress> {
    let number = handoff
        .pr_number
        .ok_or_else(|| Error::State(format!("handoff {} has no pull request yet", handoff.id)))?;
    let options = MergeOptions {
        match_head: Some(handoff.sha.clone()),
        ..MergeOptions::default()
    };
    match github.merge(number, &options)? {
        MergeOutcome::Merged(pr) => {
            set_status(conn, handoff.id, HandoffStatus::Merged, ctx.clock.now())?;
            Ok(Progress::Merged {
                merge_commit: pr.merge_commit,
            })
        }
        MergeOutcome::AutoMergeEnabled(_) => Ok(Progress::Green),
    }
}

/// [`look`], and with `handoff.auto_merge` on [`merge_green`] when the PR
/// is green. The orchestration calls the two itself: it has reasons not to
/// merge that the checks cannot show.
pub fn follow(
    ctx: &Context,
    conn: &Connection,
    github: &GitHub,
    handoff: &Handoff,
    expected: &[ExpectedCheck],
) -> Result<Progress> {
    match look(ctx, conn, github, handoff, expected)? {
        Progress::Green if ctx.config.handoff.auto_merge => merge_green(ctx, conn, github, handoff),
        progress => Ok(progress),
    }
}

/// `abc1234`, or words when GitHub did not say.
pub(super) fn head_text(head: Option<&str>) -> String {
    head.map_or_else(
        || "a commit GitHub did not name".to_string(),
        |sha| short(sha).to_string(),
    )
}
