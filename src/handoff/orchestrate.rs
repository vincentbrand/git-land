//! The orchestration of the handoff: ready batches become one PR each,
//! unknown branches become regular PRs, and what GitHub answers flows back
//! into the batches and the queue. Glue over [`submit`] and [`follow`].
//!
//! # The seam: [`step`]
//!
//! `step(ctx) -> Result<StepReport>` is the one entry point. It is safe to
//! call at any time and any number of times; the background runner calls
//! it in a loop, `git land go`, `retry` and `split` call it once. Only one
//! process steps at a time (an advisory lock on `<state-dir>/handoff.lock`,
//! released by the operating system when the process dies); a call that
//! finds another one running returns at once with [`StepReport::busy`].
//!
//! One step does, in this order:
//!
//! 1. **Reconcile** (local, no network): every batch that is `handed-off`
//!    or `github-failed` and every `regular` entry is brought in line with
//!    its handoff record, so a crash between "GitHub answered" and "the
//!    queue knows" heals; handoffs that were recorded for an entry that has
//!    moved on are abandoned.
//! 2. **Nothing to do → stop.** No `gh` call, no git call to the remote.
//! 3. **Can the handoff work at all?** The pre-push gate must be installed
//!    and executable (`git land init`) and `gh` must be present and logged in (asked once
//!    per step, from gh's local configuration). If not, nothing is sent,
//!    everything stays where it is and [`StepReport::blocked`] says why.
//! 4. **Ready batches** ([`crate::batch::ready`]) are cleared, pushed and
//!    get their PR; the batch becomes `handed-off`.
//! 5. **Unknown entries** that neither wait for a batch nor are an
//!    infrastructure hiccup are recorded, pushed under their own branch
//!    name and get an ordinary PR with `handoff.regular_label`; the entry
//!    becomes `regular`. So do **green entries whose merge cannot be
//!    judged** (see below). Handoffs a crash (or `git land split`) left in
//!    `recorded` / `pushed` are completed the same way.
//! 6. **Open PRs are followed** ([`follow`]) and the answer is applied.
//! 7. **PRs of batches that were given up** (`retry`, `split`) are closed
//!    with a comment that points to what replaced them.
//!
//! `retry` and `split` first ask GitHub whether the batch was merged since
//! the last step; then it lands and there is nothing to give up.
//!
//! Every network failure is a line in [`StepReport::warnings`], never a
//! lost entry: records are written before anything is sent, every send can
//! be repeated, and the next step resumes from the records.
//!
//! # What may be handed off
//!
//! [`may_hand_off`] is the only function that produces a [`Cleared`], and
//! a [`Cleared`] is the only thing this module records and pushes. It
//! clears a ready batch whose final run is green and whose integration
//! branch is still exactly the recorded commit, and a branch whose own
//! verdict is unknown (regular path) or green (member of a split batch,
//! or of a merge that is recorded as unjudgeable for good with the target
//! as it is now) at the commit its local branch points to. An entry that
//! is red, a
//! conflict, queued, being checked or without a verdict is refused, as is
//! any entry with a red job. There is no other road to a push.
//!
//! # GitHub's answer → state
//!
//! | Handoff | GitHub | Batch | Entries | PR |
//! |---|---|---|---|---|
//! | batch | merged | `landed` | `landed`; the local integration branch is removed; source branches are deleted only with `handoff.delete_landed_branches` | merged |
//! | batch | red | `github-failed` | back to `green` (`unknown` for members that joined as unknown), **held**, hold reason names the batch and the PR | stays open |
//! | batch | green, `auto_merge` off | `handed-off` | `batched` | waits for a person |
//! | batch | green, `auto_merge` on, but it may not or cannot be merged from here (target moved, no merge commits allowed) | `handed-off` | `batched` | waits for a person; a warning every step |
//! | batch | nothing ran | `handed-off` | `batched` | open; a warning every step |
//! | batch | closed without merge | `github-failed` | back to `green`, held, reason says closed | closed, never re-opened |
//! | batch | green again after a red (re-run) | `handed-off` | `batched` again | open |
//! | regular | merged | – | `landed` | merged |
//! | regular | red | – | stays `regular`; the handoff is `failed` | stays open |
//! | regular | closed without merge | – | stays `regular`; the handoff is `closed` | closed |
//!
//! The queue has no step from `regular` back to `unknown`, so a regular PR
//! that failed or was closed keeps its entry in `regular` and the handoff
//! record carries GitHub's answer; `git land status` shows both with the
//! PR's URL. The way out is the usual one: commit a fix and `git land add`
//! (the new commit is checked and handed off again, into the same PR), or
//! `git land remove`. An unknown entry that turns up again at a commit
//! whose PR failed or was closed is held with that reason instead of being
//! sent a second time.
//!
//! Members of a failed batch stay held until `git land retry <batch>` or
//! `git land split <batch>` ([`retry`], [`split`]). A member whose branch
//! moves is re-queued by the normal queue rules and leaves the hold. Both
//! commands also take a batch that is `handed-off` (a person decides not
//! to wait for its PR) or `ready` (it could not be sent): the members are
//! pulled back first, then the command goes on as after a failure.
//!
//! # A PR that is green and still does not merge
//!
//! Green is not merged when GitHub refuses the merge (conflict with the
//! target, branch protection, merge queue). A refusal that says "not
//! mergeable" at once, or [`MERGE_ATTEMPTS`] failed merges in a row, make
//! the handoff `failed` with the cause: a batch becomes `github-failed`
//! and its members are held with a reason that names the cause, `retry`
//! and `split`; a regular entry shows the cause in `status`. Such a PR is
//! no longer merged or judged from here; if a person merges or closes it
//! on GitHub, that is taken in. While a merge is being retried the last
//! error is in `status` (`handoff_error`).
//!
//! Two causes are not failures, because neither the branches nor another
//! try can change them. The PR stays green and `handed-off`, `status` and
//! a warning say why, and a person merges it on GitHub:
//!
//! - **The target moved** since the batch was built, and building it
//!   again on its own did not help (see below).
//! - **The repository allows no merge commits** (squash-only, or a linear
//!   history). git land merges with a merge commit only. The refusal is
//!   remembered, the merge is tried once per PR.
//!
//! A PR is merged from here only when every job of the local run has a
//! check on GitHub (the name itself, a matrix leg of it, or with the
//! workflow in front; of the same workflow when GitHub names it) and all
//! of them succeeded. A job that ran or could not be judged locally and
//! was only skipped on GitHub was judged by nobody and counts as missing;
//! a job its own condition skipped locally may be skipped there too. A
//! list of checks that is green but lacks one of those jobs is not green,
//! however long it lasts: `status` says "green but expected checks
//! missing: …; waiting for a person". A handoff without a local job list
//! is never merged from here.
//!
//! Checks count only while the PR's head is the recorded commit. Right
//! after a push GitHub may still show the commit before, with its checks;
//! the step waits. When the head stays another commit (somebody pushed to
//! the branch) a person decides.
//!
//! # Whose PR it is
//!
//! `gh` is told which repository to talk to (from the push URL of
//! `target.remote`), PRs from forks are never adopted, and before a PR is
//! followed, landed or closed it has to be the recorded one
//! ([`pr_of`](super::flow::pr_of)). If a PR was merged at another commit
//! than the one sent, its branches land but local source branches are
//! never deleted for it.
//!
//! A PR somebody **else opened** for the same head and base (by hand, for a
//! branch that is also in the queue) is followed, and its merge lands the
//! branch. It is never merged, closed or labelled from here, and nothing
//! is pushed to its branch: `status` and every step say whose it is. PRs
//! this tool opens carry a random mark that is stored before `gh pr
//! create` runs, so one whose number got lost is still known as its own.
//!
//! # Batches in flight at the same time
//!
//! GitHub checks a PR against the target of the moment the checks start
//! and does not start them again when the target moves. Two batches that
//! are green side by side can be red together without any textual
//! conflict, and merging both lands a combination nobody has tested.
//!
//! With `handoff.auto_merge` on this is ruled out from here, twice:
//!
//! - **One batch at a time.** While the PR of a batch is open and not
//!   decided (merged, closed or failed), no other batch is sent
//!   ([`undecided_batch`]). `git land go` and `retry` leave the branches in
//!   the pool and say why. A batch an automatic trigger assembled all the
//!   same stays `ready`, unsent, with the reason in `status` and in a
//!   warning; when its turn comes and the target has moved it is given
//!   back to the pool and assembled again on the new target.
//! - **Only on the tested target.** Before the merge the target's tip on
//!   the remote is compared with the commit the batch was built on. If it
//!   moved (a person merged something), the batch is built again on the
//!   new target at the end of the step, the way `git land retry` does it,
//!   and sent; [`StepReport::rebuilt`] and the old batch's note say so.
//!   After [`MAX_REBUILDS`] times in a row for the same branch a person
//!   decides. The target can still move in the instant between the look
//!   and the merge; only a GitHub rule ("require branches to be up to
//!   date") closes that gap.
//!
//! A **regular PR** has no tested base to compare with: its merge with the
//! target was never verified locally. It merges when its own checks are
//! green, whatever has landed since they ran, but not while a batch is
//! undecided on GitHub: it would move the target away from under the
//! batch. A batch only a person can merge holds nothing back: that could
//! take for ever. In a step the batches are followed first, and once a batch is
//! decided the regular PRs that waited for it go before the next one is
//! sent.
//!
//! With `auto_merge` off batches overlap freely and the person who merges
//! decides. The second of two overlapping PRs was not tested with the
//! first; `git land retry <batch>` builds it on the new target.
//!
//! # Names on the remote
//!
//! Integration branches are named from a counter that lives in this
//! clone. A name another clone has used (or this one, before its state
//! was deleted) would be rejected by the push for ever, so a name is
//! never taken when the remote is known to have it: assembly skips names
//! the last fetch saw, and before the first push of a batch the remote is
//! asked. A batch whose name turns out to be taken is given back (its
//! branches return to the pool, not held), every branch under the prefix
//! is fetched, and the next batch takes a free name.
//!
//! A regular PR lives on the remote under the agent's own branch name. A
//! later commit of the branch goes into the same open PR. If the branch
//! was rewritten (rebased, amended), the remote branch is replaced with
//! `git push --force-with-lease=<branch>:<commit>` — only when the remote
//! is exactly at a commit this tool recorded for a regular handoff of
//! that branch, so nothing anybody else pushed is overwritten; the push
//! passes the gate like every other. Batch branches and the target are
//! never forced. A regular PR whose entry is no longer `regular` at the
//! PR's commit is never followed or merged: while the new commit may take
//! the PR over it stays open and `status` shows it "for the earlier
//! commit"; once the new commit is red, green or a conflict, or the entry
//! was removed, the PR is closed with a comment. A green regular PR whose
//! local branch has moved without `git land add` is not merged either.
//!
//! # Unknown because of the machine
//!
//! An unknown verdict whose reason is infrastructure (Docker down, image
//! pull failed, the run timed out) or whose check never ran says nothing
//! about the branch, and sending it would turn an outage of the local
//! machine into paid runs. Such an entry is not sent: it is queued again
//! for a local check [`INFRA_RECHECKS`] times, [`INFRA_RECHECK_AFTER_SECONDS`]
//! apart, and then held with a reason that says how to release it.
//!
//! With `batch.unknown_joins_batch`, unknown entries that
//! [`crate::batch::joins_batch`] wait for the batch and are not sent.
//!
//! # Green alone, unknown when merged
//!
//! A branch can be green on its own while its merge with the target cannot
//! be judged: the target gained a job this machine cannot run. The
//! assembly tells two cases apart ([`crate::batch::Outcome`]):
//!
//! - `unknown`: the final run was unknown because of the machine or the
//!   moment (Docker, a timeout, no result). The pool stays as it is and an
//!   automatic trigger leaves it alone for
//!   [`crate::batch::RETRY_AFTER_FAILURE_SECONDS`]. Nothing is sent. Every
//!   step says so in a warning with a text that does not change while it
//!   lasts (the runner logs it once), and `status` shows it.
//! - `merge-unknown`: no job is red, one is green, and every unknown job
//!   is unknown for a reason about the job itself (the criterion of
//!   [`crate::batch::unknown_is_eligible`], on the final run's jobs).
//!   Running it again changes nothing, so each member travels alone: the
//!   step sends it as a regular PR whose text says it is green on its own
//!   and which jobs of the merge could not be judged. The clearance needs
//!   the record of that assembly for exactly the entry's commit and
//!   exactly the target as it is now ([`BranchPath::MergeUnknown`]); a
//!   target that moved means a new assembly first. When the target alone
//!   is unknown for the same jobs, the batch's note and a warning say that
//!   every batch will end like this until that changes.
//!
//! With `batch.unknown_joins_batch = true` the assembly never reports the
//! second case: which unknown jobs a batch may carry is the batch module's
//! rule (only the ones a member brought along), everything else is the
//! first case, and nothing travels alone.
//!
//! # Locking
//!
//! Lock order: handoff lock, then (in `retry`) the assembly lock, then the
//! state lock ([`Context::lock`]), then the database. The state lock is
//! held only around read-check-write sequences on the queue and never
//! while `git push` or `gh` runs; what was decided before is checked again
//! after it is taken.
//!
//! # Learning
//!
//! After a batch PR answered red, green or merged, the step calls
//! [`crate::learning::compare_batch`], which stores agreement and drift
//! per job; drift that call found is repeated in [`StepReport::drift`].
//!
//! The reverse sample (`learning.red_sample_rate`) is **not** sent from
//! here: a red branch is never cleared by [`may_hand_off`], whatever the
//! rate says. Sending red samples needs a deliberate second road past
//! that function and a queue state for it; until then the rate has no
//! effect on what leaves the machine.

use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::Serialize;

use crate::batch::{self, Batch, BatchState, Details, Fired, Member, MemberOutcome, TriggerKind};
use crate::context::Context;
use crate::engine::reason::SKIPPED_BY_CONDITION;
use crate::engine::{JobResult, JobStatus, Verdict};
use crate::error::{one_line, Error, Result};
use crate::git::Git;
use crate::learning::{self, DriftKind};
use crate::queue::{short, Entry, Queue, State};
use crate::state::db::{meta_get, meta_set};

use super::body::{
    self, BatchBranch, BatchPr, CommitLine, DropReason, DroppedBranch, JobLine, PrText, RegularPr,
    RegularReason, Trigger, UnverifiedJob,
};
use super::flow::{
    head_text, is_foreign, look, merge_green, merged_at_other_head, other_owner, pr_of,
    record_merge, record_owner, retire_mark, submit_noting, Progress,
};
use super::github::{
    CheckRun, CheckStatus, Checks, ExpectedCheck, GhError, GitHub, PrFilter, PrState, Rollup,
};
use super::hook::{self, HookState};
use super::records::{
    checks_for, find_handoff, get_handoff, handoffs_for_batch, handoffs_with_status, is_full_sha,
    record_checks, record_handoff, set_pr, set_status, Handoff, HandoffKind, HandoffStatus,
    NewHandoff,
};

/// How often an unknown entry whose reason is the machine is queued again
/// for a local check before it is held.
pub const INFRA_RECHECKS: u32 = 2;

/// How long such an entry rests before it is checked again.
pub const INFRA_RECHECK_AFTER_SECONDS: i64 = 5 * 60;

/// How long after a PR was opened a missing check is taken as "not
/// registered yet" and waited for in silence. After it, a PR whose
/// reported checks are all green but which lacks a check for a job of the
/// local run is reported every step; it is still not merged from here.
pub const EXPECT_LOCAL_JOBS_SECONDS: i64 = 15 * 60;

/// How many steps in a row GitHub may refuse to merge a green PR before
/// the handoff counts as unmergeable. A refusal that says so itself ("not
/// mergeable") counts at once; no answer (no network, a rate limit, a
/// server error) does not count.
pub const MERGE_ATTEMPTS: u32 = 3;

/// How often in a row a batch that is green on GitHub is built again on
/// its own because the target moved meanwhile. After that a person
/// decides: something else merges faster than a batch gets through.
pub const MAX_REBUILDS: u32 = 3;

/// How long `retry` and `split` wait for a running step.
const COMMAND_LOCK_WAIT: Duration = Duration::from_secs(30);

// ---- the report ------------------------------------------------------------------

/// A handoff that got its PR in this step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Submitted {
    /// `batch` or `regular`.
    pub kind: &'static str,
    pub batch_id: Option<i64>,
    /// The branch on the remote: `land/batch-7`, or the agent's branch.
    pub branch: String,
    pub sha: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
}

/// What GitHub said about one open PR in this step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Followed {
    /// `batch` or `regular`.
    pub kind: &'static str,
    pub batch_id: Option<i64>,
    pub branch: String,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    /// `waiting`, `green` (waits for a person to merge), `red`,
    /// `nothing-ran`, `merged` or `closed`.
    pub outcome: &'static str,
    /// The checks that failed or were cancelled, for `red`.
    pub failed_jobs: Vec<String>,
}

/// A batch that GitHub turned down in this step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedBatch {
    pub batch_id: i64,
    pub pr_url: Option<String>,
    /// The failing checks; empty when the PR was closed without a merge.
    pub failed_jobs: Vec<String>,
    /// True when the PR was closed by a person instead of failing.
    pub closed: bool,
}

/// An entry that was put on hold in this step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Held {
    pub branch: String,
    pub reason: String,
}

/// A job that was green in the final local run of a batch and failed on
/// GitHub for the same commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drift {
    pub batch_id: i64,
    /// The check on GitHub that failed although its job was green locally.
    pub job: String,
    pub pr_url: Option<String>,
    /// GitHub's page of the failed run.
    pub link: Option<String>,
}

/// What one [`step`] did. Everything is empty when there was nothing to do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StepReport {
    /// Another process is stepping right now; nothing was done.
    pub busy: bool,
    /// The handoff cannot work right now (gate not installed, `gh` missing
    /// or not logged in). Nothing was sent; everything waits.
    pub blocked: Option<String>,
    /// Handoffs that got their PR.
    pub submitted: Vec<Submitted>,
    /// Open PRs and what GitHub said.
    pub followed: Vec<Followed>,
    /// Branches whose entry became `landed`.
    pub landed: Vec<String>,
    /// Batches that failed on GitHub or whose PR was closed.
    pub failed: Vec<FailedBatch>,
    /// Entries put on hold, with the reason.
    pub held: Vec<Held>,
    /// Branches queued again for a local check (unknown because of the
    /// machine).
    pub rechecks: Vec<String>,
    /// Drift events found (local green, GitHub red).
    pub drift: Vec<Drift>,
    /// URLs of PRs closed because their batch was retried or split.
    pub closed_prs: Vec<String>,
    /// Batches that were built again because the target had moved, one
    /// line each.
    pub rebuilt: Vec<String>,
    /// Local source branches deleted (`handoff.delete_landed_branches`).
    pub deleted_branches: Vec<String>,
    /// Everything that went wrong or needs a person, one line each.
    pub warnings: Vec<String>,
}

impl StepReport {
    /// True when the step did nothing and has nothing to say.
    pub fn is_empty(&self) -> bool {
        *self == StepReport::default()
    }

    /// Add what a later step did to this report.
    pub fn absorb(&mut self, later: StepReport) {
        self.busy = later.busy;
        self.blocked = later.blocked;
        self.submitted.extend(later.submitted);
        self.followed.extend(later.followed);
        self.landed.extend(later.landed);
        self.failed.extend(later.failed);
        self.held.extend(later.held);
        self.rechecks.extend(later.rechecks);
        self.drift.extend(later.drift);
        self.closed_prs.extend(later.closed_prs);
        self.rebuilt.extend(later.rebuilt);
        self.deleted_branches.extend(later.deleted_branches);
        for warning in later.warnings {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
    }

    /// The report as lines for a log, one event each.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.busy {
            lines.push("another git-land process is handing off right now".to_string());
        }
        if let Some(why) = &self.blocked {
            lines.push(format!("nothing was sent: {why}"));
        }
        for item in &self.submitted {
            let what = match item.batch_id {
                Some(id) if item.kind == "batch" => format!("batch {id}"),
                _ => item.branch.clone(),
            };
            lines.push(format!(
                "sent {what} at {}: {}",
                short(&item.sha),
                item.pr_url.as_deref().unwrap_or("(no PR yet)")
            ));
        }
        for item in &self.followed {
            let what = match item.batch_id {
                Some(id) if item.kind == "batch" => format!("batch {id}"),
                _ => item.branch.clone(),
            };
            let url = item.pr_url.as_deref().unwrap_or("?");
            lines.push(match item.outcome {
                "waiting" => format!("{what}: GitHub is still checking {url}"),
                "green" => format!("{what}: green on GitHub, waiting for a person to merge {url}"),
                "red" => format!(
                    "{what}: failed on GitHub ({}): {url}",
                    item.failed_jobs.join(", ")
                ),
                "nothing-ran" => format!("{what}: GitHub ran no checks on {url}"),
                "merged" => format!("{what}: merged, {url}"),
                _ => format!("{what}: closed without a merge, {url}"),
            });
        }
        for branch in &self.landed {
            lines.push(format!("landed {branch}"));
        }
        for item in &self.failed {
            lines.push(if item.closed {
                format!(
                    "batch {0} was closed on GitHub without a merge; its branches are held until `git land retry {0}` or `git land split {0}`",
                    item.batch_id
                )
            } else {
                format!(
                    "batch {0} failed on GitHub ({1}); its branches are held until `git land retry {0}` or `git land split {0}`",
                    item.batch_id,
                    item.failed_jobs.join(", ")
                )
            });
        }
        for item in &self.drift {
            lines.push(format!(
                "drift: job `{}` was green locally and failed on GitHub (batch {})",
                item.job, item.batch_id
            ));
        }
        for item in &self.held {
            lines.push(format!("held {}: {}", item.branch, item.reason));
        }
        for branch in &self.rechecks {
            lines.push(format!(
                "queued {branch} for another local check (unknown because of the machine)"
            ));
        }
        for url in &self.closed_prs {
            lines.push(format!("closed {url}"));
        }
        lines.extend(self.rebuilt.iter().cloned());
        for branch in &self.deleted_branches {
            lines.push(format!("deleted the landed branch {branch}"));
        }
        for warning in &self.warnings {
            lines.push(format!("warning: {warning}"));
        }
        lines
    }
}

/// What a step would find to do, counted without touching anything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OpenWork {
    /// Batches in `ready`.
    pub ready_batches: usize,
    /// Unknown entries that take the regular path now.
    pub unknowns: usize,
    /// Green entries whose merge with the target cannot be judged locally;
    /// they take the regular path now.
    pub merge_unknowns: usize,
    /// Unknown entries due for another local check, or to be held.
    pub rechecks_due: usize,
    /// Unknown entries resting before their next local check.
    pub rechecks_waiting: usize,
    /// Handoffs recorded or pushed that have no PR yet.
    pub submitting: usize,
    /// PRs GitHub is checking, or that wait for a person to merge.
    pub waiting: usize,
    /// PRs that failed on GitHub and are still open (a re-run or a merge
    /// by a person is still noticed).
    pub failed: usize,
    /// PRs of given-up batches that still have to be closed.
    pub closing: usize,
}

impl OpenWork {
    /// Something a step would act on right now.
    pub fn actionable(&self) -> bool {
        self.needs_github() || self.rechecks_due > 0
    }

    /// Something that needs `gh` or a push.
    pub fn needs_github(&self) -> bool {
        self.ready_batches
            + self.unknowns
            + self.merge_unknowns
            + self.submitting
            + self.waiting
            + self.failed
            + self.closing
            > 0
    }

    /// Anything at all, including entries that only wait for time to pass.
    pub fn any(&self) -> bool {
        self.actionable() || self.rechecks_waiting > 0
    }
}

// ---- the handoff lock ------------------------------------------------------------

/// Held for a whole step (and a whole `retry` or `split`): one process
/// hands off at a time.
#[derive(Debug)]
struct HandoffLock {
    file: File,
}

impl Drop for HandoffLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn handoff_lock(ctx: &Context, wait: Duration) -> Result<Option<HandoffLock>> {
    let state = ctx.state();
    state.ensure()?;
    let path = state.root().join("handoff.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| Error::path("open", &path, err))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(HandoffLock { file })),
            Err(TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(TryLockError::Error(err)) => return Err(Error::path("lock", &path, err)),
        }
    }
}

fn command_lock(ctx: &Context) -> Result<HandoffLock> {
    handoff_lock(ctx, COMMAND_LOCK_WAIT)?.ok_or_else(|| {
        Error::other("another git-land process is handing off right now; try again when it is done")
    })
}

// ---- what may be handed off ------------------------------------------------------

/// What the records say about a merge that could not be judged, for one
/// branch: the evidence behind [`BranchPath::MergeUnknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeRecord<'a> {
    pub batch_id: i64,
    pub state: BatchState,
    pub outcome: Option<batch::Outcome>,
    pub dry_run: bool,
    /// The commit of this branch that was in that merge.
    pub member_commit: Option<&'a str>,
    /// The target commit the merge was built on.
    pub base: Option<&'a str>,
    /// The target as it is known now.
    pub target_tip: Option<&'a str>,
}

/// Why a branch travels alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchPath<'a> {
    /// Its own verdict is unknown.
    Unknown,
    /// It is green on its own, and an assembly recorded that the merge of
    /// exactly this commit with exactly the current target cannot be
    /// judged locally, for reasons no retry changes
    /// ([`batch::Outcome::MergeUnknown`]).
    MergeUnknown(MergeRecord<'a>),
    /// It was a member of batch `batch_id`, which failed on GitHub and is
    /// being split.
    Split { batch_id: i64 },
    /// It is already recorded as `regular`; a crash or a failure stopped
    /// the push or the PR.
    Resume,
}

/// What is asked to be handed off.
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    /// A batch, the commit its local integration branch points to right
    /// now, and the queue entries of its merged members (in member order).
    Batch {
        batch: &'a Batch,
        local_head: Option<&'a str>,
        members: &'a [(Member, Option<Entry>)],
    },
    /// One branch, and the commit its local branch points to right now.
    Branch {
        entry: &'a Entry,
        path: BranchPath<'a>,
        tip: Option<&'a str>,
    },
}

/// Why something may not be handed off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    /// The batch cannot be sent as it is and should be given back to the
    /// pool (its integration branch is not the recorded commit any more).
    pub give_back: bool,
}

impl Refusal {
    fn new(reason: impl Into<String>) -> Refusal {
        Refusal {
            reason: reason.into(),
            give_back: false,
        }
    }
}

/// The permission to hand one commit to GitHub. Only [`may_hand_off`]
/// creates it, and it is the only thing this module records and pushes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    new: NewHandoff,
}

impl Cleared {
    /// The handoff this permission is for.
    pub fn handoff(&self) -> &NewHandoff {
        &self.new
    }
}

/// The one decision about what may be pushed. See the module
/// documentation for the rules.
pub fn may_hand_off(ctx: &Context, subject: Subject<'_>) -> std::result::Result<Cleared, Refusal> {
    let remote = ctx.config.target.remote.as_str();
    let target = ctx.config.target.branch.as_str();
    match subject {
        Subject::Batch {
            batch,
            local_head,
            members,
        } => {
            let id = batch.id;
            if batch.dry_run || batch.state != BatchState::Ready {
                return Err(Refusal::new(format!(
                    "batch {id} is {}, not ready",
                    batch.state
                )));
            }
            if !batch.outcome.is_some_and(batch::Outcome::is_ready)
                || batch.verdict != Some(Verdict::Green)
            {
                return Err(Refusal::new(format!(
                    "the final local run of batch {id} is not green"
                )));
            }
            let Some(head) = batch.head_commit.as_deref().filter(|sha| is_full_sha(sha)) else {
                return Err(Refusal::new(format!(
                    "batch {id} has no recorded commit to send"
                )));
            };
            if batch.branch == target || batch.branch.is_empty() {
                return Err(Refusal::new(format!(
                    "batch {id} has no integration branch of its own"
                )));
            }
            if local_head != Some(head) {
                return Err(Refusal {
                    reason: format!(
                        "the integration branch {} is {} but batch {id} was verified at {}",
                        batch.branch,
                        local_head.map_or("gone", short),
                        short(head)
                    ),
                    give_back: true,
                });
            }
            if members.is_empty() {
                return Err(Refusal::new(format!("batch {id} has no merged branch")));
            }
            for (member, entry) in members {
                let branch = &member.branch;
                let Some(entry) = entry else {
                    return Err(Refusal::new(format!(
                        "{branch} of batch {id} is not in the queue any more"
                    )));
                };
                if entry.state != State::Batched
                    || entry.batch_id != Some(id)
                    || entry.commit != member.commit
                {
                    return Err(Refusal::new(format!(
                        "{branch} is {} at {}, not batched in batch {id} at {}",
                        entry.state,
                        entry.short_commit(),
                        short(&member.commit)
                    )));
                }
                if !matches!(entry.verdict, Some(Verdict::Green | Verdict::Unknown)) {
                    return Err(Refusal::new(format!(
                        "{branch} of batch {id} has no green or unknown verdict of its own"
                    )));
                }
            }
            Ok(Cleared {
                new: NewHandoff::batch(
                    remote,
                    &batch.branch,
                    head,
                    &batch.target_branch,
                    &id.to_string(),
                ),
            })
        }
        Subject::Branch { entry, path, tip } => {
            let branch = entry.branch.as_str();
            let refuse = |why: &str| Err(Refusal::new(format!("{branch}: {why}")));
            // Red and conflict never leave the machine, whatever else holds.
            if matches!(entry.state, State::Red | State::Conflict) {
                return refuse("it is held locally (red or conflict) and is never pushed");
            }
            if entry.jobs.iter().any(|job| job.status() == JobStatus::Red) {
                return refuse("a job is red locally");
            }
            let state_ok = match path {
                BranchPath::Unknown => {
                    entry.state == State::Unknown
                        && !entry.held
                        && entry.verdict == Some(Verdict::Unknown)
                }
                BranchPath::MergeUnknown(record) => {
                    entry.state == State::Green
                        && !entry.held
                        && entry.verdict == Some(Verdict::Green)
                        // With the switch on, such a merge goes out as a
                        // batch; nothing travels alone for it.
                        && !ctx.config.batch.unknown_joins_batch
                        && record.state == BatchState::FailedLocal
                        && !record.dry_run
                        && record.outcome == Some(batch::Outcome::MergeUnknown)
                        && record.member_commit == Some(entry.commit.as_str())
                        && record.base.is_some()
                        && record.base == record.target_tip
                }
                BranchPath::Split { batch_id } => {
                    matches!(entry.state, State::Green | State::Unknown)
                        && is_batch_hold(entry, batch_id)
                        && entry.verdict == Some(state_verdict(entry.state))
                }
                BranchPath::Resume => {
                    entry.state == State::Regular
                        && matches!(entry.verdict, Some(Verdict::Green | Verdict::Unknown))
                }
            };
            if !state_ok {
                return refuse(&format!(
                    "it is {}{} with verdict {}, which does not go to GitHub",
                    entry.state,
                    if entry.held { " (held)" } else { "" },
                    entry.verdict.map_or("none", Verdict::as_str)
                ));
            }
            if !is_full_sha(&entry.commit) {
                return refuse("its commit is not a full id");
            }
            if branch == target {
                return refuse("it is the target branch");
            }
            let prefix = ctx.config.handoff.batch_branch_prefix.as_str();
            if branch.starts_with("land/") || branch.starts_with(prefix) {
                return refuse("its name belongs to git-land's integration branches");
            }
            if tip != Some(entry.commit.as_str()) {
                return refuse(&format!(
                    "the branch is {} now, the check was for {}",
                    tip.map_or("gone", short),
                    entry.short_commit()
                ));
            }
            let mut new = NewHandoff::regular(remote, branch, &entry.commit, target);
            if let BranchPath::Split { batch_id } = path {
                new.batch_id = Some(batch_id.to_string());
            }
            Ok(Cleared { new })
        }
    }
}

fn state_verdict(state: State) -> Verdict {
    match state {
        State::Unknown => Verdict::Unknown,
        _ => Verdict::Green,
    }
}

// ---- holds -----------------------------------------------------------------------

fn batch_hold_prefix(batch_id: i64) -> String {
    format!("batch {batch_id} ")
}

/// True when `entry` is held because batch `batch_id` failed on GitHub (a
/// hold this module set).
fn is_batch_hold(entry: &Entry, batch_id: i64) -> bool {
    entry.held
        && entry.batch_id == Some(batch_id)
        && entry
            .hold_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(&batch_hold_prefix(batch_id)))
}

fn decide_hint(batch_id: i64) -> String {
    format!("decide with `git land retry {batch_id}` (after a fix) or `git land split {batch_id}`")
}

// ---- unknown entries --------------------------------------------------------------

/// What happens to an entry in state `unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownPlan {
    /// Held; nothing happens until the hold is released.
    Held,
    /// A candidate for the next batch (`batch.unknown_joins_batch`).
    WaitsForBatch,
    /// Unknown because of the machine: checked again locally, now (`due`)
    /// or after a rest.
    Recheck { due: bool },
    /// Unknown because of the machine once too often: held, with the
    /// reason of the last check.
    HoldInfra(String),
    /// Takes the regular path.
    Send,
}

/// The reason of an unknown that describes the machine or the moment and
/// not the branch: an infrastructure category on any job, or a check that
/// never produced job results at all.
pub fn machine_reason(entry: &Entry) -> Option<String> {
    if entry.jobs.is_empty() {
        return Some(
            entry
                .reason
                .clone()
                .unwrap_or_else(|| "the check never ran".to_string()),
        );
    }
    entry
        .jobs
        .iter()
        .find(|job| job.status() == JobStatus::Unknown && job.is_infrastructure())
        .map(|job| {
            job.reason
                .as_deref()
                .map(one_line)
                .unwrap_or_else(|| format!("job {} could not run", job.name))
        })
}

fn recheck_key(branch: &str) -> String {
    format!("handoff.infra_recheck.{branch}")
}

/// Local re-checks already spent on this commit of the branch.
fn rechecks_done(conn: &Connection, entry: &Entry) -> Result<u32> {
    Ok(meta_get(conn, &recheck_key(&entry.branch))?
        .and_then(|value| {
            let (commit, count) = value.split_once(':')?;
            (commit == entry.commit).then(|| count.parse().ok())?
        })
        .unwrap_or(0))
}

/// Decide what happens to an unknown entry. `rechecks` is
/// the number of local re-checks already spent on its commit.
pub fn plan_unknown(ctx: &Context, entry: &Entry, rechecks: u32) -> UnknownPlan {
    if entry.held {
        return UnknownPlan::Held;
    }
    if batch::joins_batch(&ctx.config, entry) {
        return UnknownPlan::WaitsForBatch;
    }
    match machine_reason(entry) {
        Some(reason) if rechecks >= INFRA_RECHECKS => UnknownPlan::HoldInfra(reason),
        Some(_) => UnknownPlan::Recheck {
            due: ctx.clock.now() - entry.state_changed_at >= INFRA_RECHECK_AFTER_SECONDS,
        },
        None => UnknownPlan::Send,
    }
}

// ---- open work -------------------------------------------------------------------

fn batch_of(conn: &Connection, handoff: &Handoff) -> Result<Option<Batch>> {
    match handoff
        .batch_id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
    {
        Some(id) => batch::get(conn, id),
        None => Ok(None),
    }
}

/// True when the batch of a batch handoff was given up (or never existed):
/// its PR has to be closed, not followed.
fn batch_is_over(batch: Option<&Batch>) -> bool {
    !batch.is_some_and(|batch| {
        matches!(
            batch.state,
            BatchState::Ready | BatchState::HandedOff | BatchState::GithubFailed
        )
    })
}

fn open_work_in(ctx: &Context, queue: &Queue) -> Result<OpenWork> {
    let conn = queue.conn();
    let mut work = OpenWork {
        ready_batches: batch::ready(conn)?.len(),
        merge_unknowns: merge_unknown_candidates(ctx, queue)?.len(),
        ..OpenWork::default()
    };
    for entry in queue.list(Some(State::Unknown))? {
        match plan_unknown(ctx, &entry, rechecks_done(conn, &entry)?) {
            UnknownPlan::Send => work.unknowns += 1,
            UnknownPlan::Recheck { due: true } | UnknownPlan::HoldInfra(_) => {
                work.rechecks_due += 1
            }
            UnknownPlan::Recheck { due: false } => work.rechecks_waiting += 1,
            UnknownPlan::Held | UnknownPlan::WaitsForBatch => {}
        }
    }
    for handoff in super::records::open_handoffs(conn)? {
        if handoff.kind == HandoffKind::Batch && batch_is_over(batch_of(conn, &handoff)?.as_ref()) {
            work.closing += 1;
            continue;
        }
        match handoff.status {
            HandoffStatus::Recorded | HandoffStatus::Pushed => work.submitting += 1,
            HandoffStatus::PrOpen => work.waiting += 1,
            HandoffStatus::Failed => work.failed += 1,
            _ => {}
        }
    }
    Ok(work)
}

/// The green, unheld entries whose merge with the current target an
/// assembly found unjudgeable for good, each with the record of that
/// assembly. Reads only; [`may_hand_off`] decides.
fn merge_unknown_candidates(ctx: &Context, queue: &Queue) -> Result<Vec<(Entry, Batch, Member)>> {
    let mut found: Vec<(Entry, Batch, Member)> = Vec::new();
    if ctx.config.batch.unknown_joins_batch {
        return Ok(found);
    }
    let conn = queue.conn();
    let recent = batch::recent(conn, MERGE_UNKNOWN_LOOKBACK)?;
    if !recent
        .iter()
        .any(|item| item.outcome == Some(batch::Outcome::MergeUnknown))
    {
        return Ok(found);
    }
    let Some(target) = batch::target_ref(ctx)? else {
        return Ok(found);
    };
    for item in recent {
        if item.outcome != Some(batch::Outcome::MergeUnknown)
            || item.state != BatchState::FailedLocal
            || item.dry_run
            || item.base_commit.as_deref() != Some(target.commit.as_str())
        {
            continue;
        }
        for member in batch::members(conn, item.id)? {
            if member.outcome != MemberOutcome::LeftInPool
                || found
                    .iter()
                    .any(|(entry, _, _)| entry.branch == member.branch)
            {
                continue;
            }
            let Some(entry) = queue.get(&member.branch)? else {
                continue;
            };
            if entry.state == State::Green && !entry.held && entry.commit == member.commit {
                found.push((entry, item.clone(), member));
            }
        }
    }
    Ok(found)
}

/// How many of the newest batch records are searched for an unjudgeable
/// merge.
const MERGE_UNKNOWN_LOOKBACK: usize = 20;

fn merge_unknown_key(branch: &str) -> String {
    format!("handoff.merge_unknown.{branch}")
}

/// The jobs of a run that could not be judged: name and reason.
fn unjudged_jobs(item: &Batch) -> Vec<(String, String)> {
    item.result.as_ref().map_or_else(Vec::new, |result| {
        result
            .jobs
            .iter()
            .filter(|job| job.status() == JobStatus::Unknown)
            .map(|job| {
                (
                    job.name.clone(),
                    job.reason
                        .clone()
                        .unwrap_or_else(|| "no reason recorded".to_string()),
                )
            })
            .collect()
    })
}

/// The jobs GitHub must have judged before a PR counts as green: each job
/// of the local run that was judged or could not be (not the ones their
/// own condition skipped). With `act.if_skipped = "unknown"` a job skipped
/// by its condition is in the list, and may be skipped on GitHub too.
fn expected_checks(jobs: &[JobResult]) -> Vec<ExpectedCheck> {
    jobs.iter()
        .filter(|job| !job.is_run_level() && job.status() != JobStatus::Skipped)
        .map(|job| ExpectedCheck {
            may_skip: job.reason_code() == Some(SKIPPED_BY_CONDITION),
            ..ExpectedCheck::new(&job.name)
        })
        .collect()
}

/// A batch whose PR GitHub or a person still has to decide about. With
/// `handoff.auto_merge` no other batch is sent meanwhile: it would be
/// built on a target that is about to move, and merging both would land a
/// combination nobody has tested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Undecided {
    pub batch_id: i64,
    /// `None` while the batch is still being sent.
    pub pr_url: Option<String>,
    /// Why its PR waits for a person, when it does.
    pub waits_for: Option<String>,
}

impl Undecided {
    /// One line: what is waited for and the way out. Stays the same while
    /// nothing changes, so the runner logs it once.
    pub fn reason(&self) -> String {
        let id = self.batch_id;
        format!(
            "waiting for batch {id}{}: with handoff.auto_merge one batch is on GitHub at a time, \
             and it is not decided yet{}. It is decided when its PR is merged or closed or its \
             checks fail; `git land retry {id}` or `git land split {id}` gives it up",
            self.pr_url
                .as_deref()
                .map(|url| format!(" ({url})"))
                .unwrap_or_default(),
            self.waits_for
                .as_deref()
                .map(|why| format!(" ({why})"))
                .unwrap_or_default(),
        )
    }
}

/// The batch another batch has to wait for, `None` when the way is free
/// or `handoff.auto_merge` is off. `before` is the batch that wants to be
/// sent (`None`: one that does not exist yet). Reads only.
pub fn undecided_batch(
    ctx: &Context,
    conn: &Connection,
    before: Option<i64>,
) -> Result<Option<Undecided>> {
    if !ctx.config.handoff.auto_merge {
        return Ok(None);
    }
    for handoff in handoffs_with_status(
        conn,
        &[
            HandoffStatus::Recorded,
            HandoffStatus::Pushed,
            HandoffStatus::PrOpen,
        ],
    )? {
        if handoff.kind != HandoffKind::Batch {
            continue;
        }
        let Some(item) = batch_of(conn, &handoff)? else {
            continue;
        };
        if before == Some(item.id) || batch_is_over(Some(&item)) {
            continue;
        }
        // Of two that have no PR yet the older goes first; otherwise they
        // could wait for each other.
        if handoff.status != HandoffStatus::PrOpen && before.is_some_and(|id| id < item.id) {
            continue;
        }
        return Ok(Some(Undecided {
            batch_id: item.id,
            waits_for: match other_owner(conn, &handoff)? {
                Some(owner) => Some(waits_for_owner(&owner)),
                None => meta_get(conn, &person_key(handoff.id))?.filter(|why| !why.is_empty()),
            },
            pr_url: handoff.pr_url,
        }));
    }
    Ok(None)
}

/// What a [`step`] would find to do right now. Reads only.
pub fn open_work(ctx: &Context) -> Result<OpenWork> {
    if !ctx.state().db_path().is_file() {
        return Ok(OpenWork::default());
    }
    open_work_in(ctx, &Queue::open(ctx)?)
}

/// True while calling [`step`] again can still move something: a ready
/// batch, an unknown entry to send or to check again, a handoff without a
/// PR, an open PR. When the state cannot be read the answer is `true`, so
/// the caller steps and sees the error.
pub fn has_open_work(ctx: &Context) -> bool {
    open_work(ctx).map_or(true, |work| work.any())
}

// ---- the step --------------------------------------------------------------------

/// Do one round of handoff work with the `gh` of the configuration. See
/// the module documentation.
pub fn step(ctx: &Context) -> Result<StepReport> {
    step_with(ctx, &GitHub::new(ctx))
}

/// [`step`] with the client passed in (tests add environment to it).
pub fn step_with(ctx: &Context, github: &GitHub) -> Result<StepReport> {
    // Looking at a repository without state must not create any.
    if !ctx.state().db_path().is_file() {
        return Ok(StepReport::default());
    }
    let Some(_lock) = handoff_lock(ctx, Duration::ZERO)? else {
        return Ok(StepReport {
            busy: true,
            ..StepReport::default()
        });
    };
    let report = Stepper::new(ctx, github)?.run()?;
    rebuild(ctx, github, None, &crate::engine::check_commit, report)
}

/// Asked before each open PR: look at it in this step?
pub type FollowNow<'a> = &'a dyn Fn(&Handoff) -> bool;

/// [`step`] for a caller that steps often (the background runner): open
/// PRs for which `follow_now` says no are left for a later step, which
/// saves their API requests. Everything else is done as always. `checker`
/// judges a batch that is built again (see [`MAX_REBUILDS`]).
pub fn step_paced(
    ctx: &Context,
    follow_now: FollowNow<'_>,
    checker: batch::Checker<'_>,
) -> Result<StepReport> {
    if !ctx.state().db_path().is_file() {
        return Ok(StepReport::default());
    }
    let Some(_lock) = handoff_lock(ctx, Duration::ZERO)? else {
        return Ok(StepReport {
            busy: true,
            ..StepReport::default()
        });
    };
    let github = GitHub::new(ctx);
    let mut stepper = Stepper::new(ctx, &github)?;
    stepper.follow_now = Some(follow_now);
    let report = stepper.run()?;
    rebuild(ctx, &github, Some(follow_now), checker, report)
}

/// The end of a step, with the handoff lock held: when a batch turned out
/// green on a target that has moved, build its branches again on the new
/// one, as `git land retry` does, and send the result. The old batch is
/// noted down before anything changes; what a crash or another assembly
/// interrupts is continued by a later step.
fn rebuild(
    ctx: &Context,
    github: &GitHub,
    follow_now: Option<FollowNow<'_>>,
    checker: batch::Checker<'_>,
    mut report: StepReport,
) -> Result<StepReport> {
    if report.busy || report.blocked.is_some() {
        return Ok(report);
    }
    let queue = Queue::open(ctx)?;
    let conn = queue.conn();
    let Some(old) = meta_get(conn, REBUILD_KEY)?
        .and_then(|id| id.parse::<i64>().ok())
        .map(|id| batch::get(conn, id))
        .transpose()?
        .flatten()
    else {
        return Ok(report);
    };
    let members = batch::included(conn, old.id)?;
    let target = old.target_branch.as_str();
    match old.state {
        BatchState::HandedOff if ctx.config.handoff.auto_merge => {
            let mut stepper = Stepper::new(ctx, github)?;
            // The look that found it green may be a while ago.
            match stepper.merged_meanwhile(&old) {
                Ok(false) => {}
                Ok(true) => {
                    meta_set(conn, REBUILD_KEY, "")?;
                    report.absorb(stepper.report);
                    return Ok(report);
                }
                Err(err) => {
                    // The next look finds it green again, or decided.
                    meta_set(conn, REBUILD_KEY, "")?;
                    report.warnings.push(one_line(&format!(
                        "batch {} is not built again yet: {err}",
                        old.id
                    )));
                    return Ok(report);
                }
            }
            let times = stepper.rebuilds(old.id)? + 1;
            for member in &members {
                meta_set(conn, &rebuilds_key(&member.branch), &times.to_string())?;
            }
            let why = format!(
                "it was green on GitHub, but {target} had moved, so its branches are built again on the new {target} (time {times} of at most {MAX_REBUILDS} in a row)"
            );
            give_up(ctx, &queue, &old, &members, &why)?;
            report.rebuilt.push(format!("batch {}: {why}", old.id));
            if let Some(warning) = batch::delete_integration_branch(ctx, &old) {
                report.warnings.push(warning);
            }
        }
        // Given up here before; only the assembly is missing.
        BatchState::Discarded => {}
        // Decided some other way since.
        _ => {
            meta_set(conn, REBUILD_KEY, "")?;
            return Ok(report);
        }
    }
    let (line, new_batch) = match assemble_again(ctx, conn, &old, &members, checker) {
        Ok(Some(done)) => done,
        // Another assembly is running: the next step tries again.
        Ok(None) => return Ok(report),
        Err(err) => {
            report.warnings.push(one_line(&format!(
                "building the branches of batch {} again failed, the next step tries once more: {err}",
                old.id
            )));
            return Ok(report);
        }
    };
    meta_set(conn, REBUILD_KEY, "")?;
    report.rebuilt.push(format!("batch {}: {line}", old.id));
    if new_batch.is_some() {
        let mut stepper = Stepper::new(ctx, github)?;
        stepper.follow_now = follow_now;
        report.absorb(stepper.run()?);
    }
    Ok(report)
}

/// Give up a batch so that its branches can be assembled again: it becomes
/// `discarded` with `note`, and its members go back to the pool. Returns
/// the members that did.
fn give_up(
    ctx: &Context,
    queue: &Queue,
    old: &Batch,
    members: &[Member],
    note: &str,
) -> Result<Vec<String>> {
    let conn = queue.conn();
    let _state = ctx.lock()?;
    pull_back(ctx, queue, old, "retry")?;
    let released = queue.atomic(|| {
        batch::set_state(
            conn,
            old.id,
            BatchState::Discarded,
            Some(note),
            ctx.clock.now(),
        )?;
        let mut released = Vec::new();
        for member in members {
            let ours = queue.get(&member.branch)?.is_some_and(|entry| {
                entry.commit == member.commit && is_batch_hold(&entry, old.id)
            });
            if ours
                && queue
                    .set_hold(&member.branch, &member.commit, false, None)?
                    .applied()
            {
                released.push(member.branch.clone());
            }
        }
        Ok(released)
    })?;
    queue.requeue_stale(&ctx.shared_git())?;
    Ok(released)
}

/// Assemble the pool after `old` was given up. Returns how that ended, one
/// line, and the batch that replaces it, if there is one; `None` while
/// another process is assembling.
fn assemble_again(
    ctx: &Context,
    conn: &Connection,
    old: &Batch,
    members: &[Member],
    checker: batch::Checker<'_>,
) -> Result<Option<(String, Option<Batch>)>> {
    // Another batch may still be undecided on GitHub (`auto_merge`): then
    // the branches wait in the pool, where every other one waits.
    let (mut line, mut new_batch) = match undecided_batch(ctx, conn, None)? {
        Some(other) => (format!("none now: {}", other.reason()), None),
        None => {
            let request = batch::Request {
                trigger: Fired::manual(0),
                dry_run: false,
            };
            let assembly = batch::assemble_with(ctx, &request, checker)?;
            if assembly.status == batch::Status::Busy {
                return Ok(None);
            }
            (
                batch::summary_line(&assembly),
                assembly.batch.clone().filter(|_| assembly.is_ready()),
            )
        }
    };
    if new_batch.is_none() {
        // A trigger may have assembled the released branches already.
        let branches: HashSet<&str> = members
            .iter()
            .map(|member| member.branch.as_str())
            .collect();
        for item in batch::list(conn, None)? {
            let alive = item.id > old.id
                && !item.dry_run
                && matches!(item.state, BatchState::Ready | BatchState::HandedOff);
            if alive
                && batch::included(conn, item.id)?
                    .iter()
                    .any(|member| branches.contains(member.branch.as_str()))
            {
                line = format!(
                    "batch {} was assembled by a trigger while the branches were checked: {}",
                    item.id, item.branch
                );
                new_batch = Some(item);
                break;
            }
        }
    }
    if let Some(new) = &new_batch {
        meta_set(conn, &retry_of_key(new.id), &old.id.to_string())?;
        meta_set(conn, &successor_key(old.id), &new.id.to_string())?;
    }
    Ok(Some((line, new_batch)))
}

/// Why the handoff cannot work in this repository at all: the pre-push
/// gate is not in place. The tool's own pushes go through the gate, which
/// lets exactly the recorded commit pass; without it nothing guards the
/// remote, so nothing is sent.
fn gate_missing(ctx: &Context) -> Option<String> {
    let status = match hook::status(ctx) {
        Ok(status) => status,
        Err(err) => return Some(format!("cannot inspect the pre-push hook: {err}")),
    };
    // Installed means: exactly the gate this binary installs, and
    // executable. Anything less is no gate.
    if status.installed() {
        return None;
    }
    let path = status.path.display();
    Some(match status.state {
        HookState::Missing if status.not_executable => format!(
            "the pre-push hook {path} is not executable, so git does not run the gate; run `git land init`"
        ),
        HookState::Missing => {
            "the pre-push gate is not installed in this repository; run `git land init`".to_string()
        }
        HookState::Foreign => format!(
            "the pre-push hook {path} is not the gate; run `git land init` (it keeps the existing hook and runs it after the gate)"
        ),
        _ => format!(
            "the pre-push hook {path} is not the gate this version installs; run `git land init`"
        ),
    })
}

struct Stepper<'a> {
    ctx: &'a Context,
    github: &'a GitHub,
    queue: Queue,
    /// git in the shared git directory, independent of any checkout.
    git: Git,
    /// See [`step_paced`]; `None` looks at every PR.
    follow_now: Option<FollowNow<'a>>,
    report: StepReport,
}

impl<'a> Stepper<'a> {
    fn new(ctx: &'a Context, github: &'a GitHub) -> Result<Stepper<'a>> {
        Ok(Stepper {
            ctx,
            github,
            queue: Queue::open(ctx)?,
            git: ctx.git_in(&ctx.repo.common_dir),
            follow_now: None,
            report: StepReport::default(),
        })
    }

    fn conn(&self) -> &Connection {
        self.queue.conn()
    }

    fn now(&self) -> i64 {
        self.ctx.clock.now()
    }

    fn remote(&self) -> &str {
        self.ctx.config.target.remote.as_str()
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.report.warnings.push(one_line(&text.into()));
    }

    fn tip(&self, branch: &str) -> Option<String> {
        self.git.resolve_branch(branch).ok()
    }

    fn run(mut self) -> Result<StepReport> {
        self.reconcile()?;
        self.note_stalled_pool();
        let work = open_work_in(self.ctx, &self.queue)?;
        if !work.actionable() {
            return Ok(self.report);
        }
        if let Some(why) = gate_missing(self.ctx) {
            self.report.blocked = Some(why);
            return Ok(self.report);
        }
        self.recheck_machine_unknowns()?;
        if !work.needs_github() {
            return Ok(self.report);
        }
        if let Some(why) = self.github_unavailable() {
            self.report.blocked = Some(why);
            return Ok(self.report);
        }
        self.submit_ready_batches()?;
        self.send_unknowns()?;
        self.send_merge_unknowns()?;
        self.submit_recorded()?;
        self.follow_open()?;
        self.close_given_up()?;
        match batch::release_limit_holds(self.ctx) {
            Ok(_) => {}
            Err(err) => self.warn(format!("releasing bisect holds failed: {err}")),
        }
        Ok(self.report)
    }

    /// A pool that waits behind a failed assembly says so: nothing else
    /// would, an automatic trigger just leaves it alone for a while. The
    /// text is the same on every step while it lasts, so the runner logs
    /// it once.
    fn note_stalled_pool(&mut self) {
        let Ok(Some(last)) = batch::last_failure(self.ctx, &self.queue) else {
            return;
        };
        let Some(item) = last.batch else {
            return;
        };
        if item.outcome == Some(batch::Outcome::MergeUnknown)
            && !self.ctx.config.batch.unknown_joins_batch
        {
            // Not waiting: its branches go the regular way in this step.
            return;
        }
        self.warn(format!(
            "the pool is waiting: the last assembly (batch {}) ended without a batch ({}): {}. \
             The next automatic attempt is due at {}, or as soon as the pool or the target \
             changes; `git land go` tries now",
            item.id,
            item.outcome.map_or("unknown", batch::Outcome::as_str),
            item.note.as_deref().unwrap_or("no reason recorded"),
            crate::clock::format_rfc3339(last.retry_at)
        ));
    }

    /// `gh` present and logged in? Asked once per step, from gh's local
    /// configuration (no network).
    fn github_unavailable(&self) -> Option<String> {
        match self.github.has_token() {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "`{}` is not logged in; run `gh auth login`",
                self.ctx.gh_binary().display()
            )),
            Err(err @ GhError::NotFound(_)) => Some(err.to_string()),
            Err(err) => Some(format!("cannot ask gh for its login: {err}")),
        }
    }

    fn set_error(&self, name: &str, error: Option<&str>) {
        // Shown by `status`; losing it loses nothing.
        let _ = meta_set(self.conn(), &error_key(name), error.unwrap_or(""));
    }

    // ---- 1. reconcile ------------------------------------------------------------

    fn reconcile(&mut self) -> Result<()> {
        for state in [BatchState::HandedOff, BatchState::GithubFailed] {
            for item in batch::list(self.conn(), Some(state))? {
                self.sync_batch(item.id)?;
            }
        }
        for entry in self.queue.list(Some(State::Regular))? {
            self.sync_regular(&entry)?;
        }
        // A handoff recorded for an entry that has moved on is closed, so
        // the gate does not keep a door open for it.
        let unsent = handoffs_with_status(
            self.conn(),
            &[HandoffStatus::Recorded, HandoffStatus::Pushed],
        )?;
        for handoff in unsent {
            if handoff.kind != HandoffKind::Regular {
                continue;
            }
            let branch = handoff.head_branch().to_string();
            let in_place = self
                .queue
                .get(&branch)?
                .is_some_and(|entry| entry.state == State::Regular && entry.commit == handoff.sha);
            if !in_place {
                set_status(
                    self.conn(),
                    handoff.id,
                    HandoffStatus::Abandoned,
                    self.now(),
                )?;
                if handoff.status == HandoffStatus::Pushed {
                    self.warn(format!(
                        "{branch} was pushed at {} without a PR and its entry has moved on; the branch stays on {}",
                        short(&handoff.sha),
                        handoff.remote
                    ));
                }
            }
        }
        Ok(())
    }

    /// The handoff of the integration branch of `batch`, if recorded.
    fn batch_handoff(&self, batch: &Batch) -> Result<Option<Handoff>> {
        Ok(handoffs_for_batch(self.conn(), &batch.id.to_string())?
            .into_iter()
            .rfind(|handoff| {
                handoff.kind == HandoffKind::Batch
                    && handoff.head_branch() == batch.branch
                    && Some(handoff.sha.as_str()) == batch.head_commit.as_deref()
            }))
    }

    /// Bring a `handed-off` or `github-failed` batch and its members in
    /// line with what the handoff record says. Idempotent.
    fn sync_batch(&mut self, batch_id: i64) -> Result<()> {
        let Some(item) = batch::get(self.conn(), batch_id)? else {
            return Ok(());
        };
        if !matches!(item.state, BatchState::HandedOff | BatchState::GithubFailed) {
            return Ok(());
        }
        let handoff = self.batch_handoff(&item)?;
        match handoff.as_ref().map(|handoff| handoff.status) {
            Some(HandoffStatus::Merged) => self.land_batch(&item, handoff.as_ref()),
            Some(HandoffStatus::Failed) => self.fail_batch(&item, handoff.as_ref(), false),
            Some(HandoffStatus::Closed) => self.fail_batch(&item, handoff.as_ref(), true),
            Some(HandoffStatus::PrOpen) => {
                if item.state == BatchState::GithubFailed {
                    self.rebatch(&item)?;
                }
                Ok(())
            }
            // No PR behind a batch that claims to be handed off: send it
            // again from the start.
            _ if item.state == BatchState::HandedOff => {
                let _lock = self.ctx.lock()?;
                batch::set_state(
                    self.conn(),
                    item.id,
                    BatchState::Ready,
                    Some("handed off without a usable handoff record; sending it again"),
                    self.now(),
                )?;
                self.warn(format!(
                    "batch {} was handed off but has no open handoff record; it is ready again",
                    item.id
                ));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn land_batch(&mut self, item: &Batch, handoff: Option<&Handoff>) -> Result<()> {
        let url = handoff.and_then(|handoff| handoff.pr_url.clone());
        let members = batch::included(self.conn(), item.id)?;
        let note = format!(
            "merged on GitHub{}",
            url.as_deref()
                .map(|url| format!(": {url}"))
                .unwrap_or_default()
        );
        let landed = {
            let _lock = self.ctx.lock()?;
            self.queue.atomic(|| {
                batch::set_state(
                    self.conn(),
                    item.id,
                    BatchState::Landed,
                    Some(&note),
                    self.now(),
                )?;
                let mut landed = Vec::new();
                for member in &members {
                    let Some(entry) = self.queue.get(&member.branch)? else {
                        continue;
                    };
                    if entry.commit != member.commit {
                        continue;
                    }
                    // A member that was given back and held after a red
                    // run lands through the batch like the others.
                    if matches!(entry.state, State::Green | State::Unknown)
                        && is_batch_hold(&entry, item.id)
                        && !self
                            .queue
                            .set_batched(&member.branch, &member.commit, item.id)?
                            .applied()
                    {
                        continue;
                    }
                    if self
                        .queue
                        .set_landed(&member.branch, &member.commit)?
                        .applied()
                    {
                        meta_set(self.conn(), &rebuilds_key(&member.branch), "")?;
                        landed.push((member.branch.clone(), member.commit.clone()));
                    }
                }
                Ok(landed)
            })?
        };
        if let Some(warning) = batch::delete_integration_branch(self.ctx, item) {
            self.warn(warning);
        }
        let as_sent = self.landed_as_sent(handoff);
        for (branch, commit) in landed {
            if as_sent {
                self.delete_landed_branch(&branch, &commit);
            }
            self.report.landed.push(branch);
        }
        Ok(())
    }

    /// True when the merged PR was at the commit that was handed off. If
    /// somebody pushed to it before the merge, the local source branches
    /// may be the only place that still has the commits as they were, and
    /// they are kept.
    fn landed_as_sent(&mut self, handoff: Option<&Handoff>) -> bool {
        let Some(handoff) = handoff else {
            return false;
        };
        match merged_at_other_head(self.conn(), handoff.id) {
            Ok(None) => true,
            Ok(Some(head)) => {
                self.warn(format!(
                    "{} was merged at {}, not at the commit git land sent ({}): check that everything is in it. Local source branches are kept",
                    handoff.pr_url.as_deref().unwrap_or(handoff.head_branch()),
                    short(&head),
                    short(&handoff.sha)
                ));
                false
            }
            Err(_) => false,
        }
    }

    /// Let the learning side compare the batch's final local run with
    /// GitHub's answers (stored by `follow`). Idempotent there; only
    /// drift found by this call is reported. Never called inside a
    /// transaction: the learning store opens its own connection.
    fn learn(&mut self, batch_id: i64) {
        match learning::compare_batch(self.ctx, batch_id) {
            Ok(events) => {
                for event in events {
                    if event.kind != DriftKind::Drift || !event.new {
                        continue;
                    }
                    let pr_url = get_handoff(self.conn(), event.handoff_id)
                        .ok()
                        .and_then(|handoff| handoff.pr_url);
                    self.report.drift.push(Drift {
                        batch_id,
                        job: event.github_check,
                        pr_url,
                        link: event.github_link,
                    });
                }
            }
            Err(err) => self.warn(format!(
                "comparing batch {batch_id} with GitHub's result failed: {err}"
            )),
        }
    }

    /// GitHub turned the batch down (red, or the PR was closed): the batch
    /// is `github-failed` and its members are back in the pool, held.
    fn fail_batch(&mut self, item: &Batch, handoff: Option<&Handoff>, closed: bool) -> Result<()> {
        if item.state != BatchState::HandedOff {
            return Ok(());
        }
        let url = handoff.and_then(|handoff| handoff.pr_url.clone());
        let failed: Vec<(String, Option<String>)> = match handoff {
            Some(handoff) if !closed => checks_for(self.conn(), handoff.id)?
                .into_iter()
                .filter(|check| {
                    matches!(check.result, CheckStatus::Failure | CheckStatus::Cancelled)
                })
                .map(|check| (check.job_name, check.link))
                .collect(),
            _ => Vec::new(),
        };
        let names: Vec<String> = failed.iter().map(|(name, _)| name.clone()).collect();
        let at = url
            .as_deref()
            .map(|url| format!(" ({url})"))
            .unwrap_or_default();
        let unmergeable = match handoff {
            Some(handoff) if !closed => {
                meta_get(self.conn(), &unmergeable_key(handoff.id))?.filter(|text| !text.is_empty())
            }
            _ => None,
        };
        let what = if closed {
            format!(
                "{}was closed on GitHub without a merge{at}",
                batch_hold_prefix(item.id)
            )
        } else if let Some(cause) = &unmergeable {
            format!(
                "{}cannot be merged on GitHub: {cause}; the PR stays open{at}",
                batch_hold_prefix(item.id)
            )
        } else {
            format!(
                "{}failed on GitHub: {}; the PR stays open{at}",
                batch_hold_prefix(item.id),
                if names.is_empty() {
                    "see the PR".to_string()
                } else {
                    names.join(", ")
                }
            )
        };
        let reason = format!("{what}; {}", decide_hint(item.id));
        let members = batch::included(self.conn(), item.id)?;
        let held = {
            let _lock = self.ctx.lock()?;
            self.queue.atomic(|| {
                batch::set_state(
                    self.conn(),
                    item.id,
                    BatchState::GithubFailed,
                    Some(&what),
                    self.now(),
                )?;
                let mut held = Vec::new();
                for member in &members {
                    let ours = self.queue.get(&member.branch)?.is_some_and(|entry| {
                        entry.state == State::Batched && entry.batch_id == Some(item.id)
                    });
                    if ours
                        && self
                            .queue
                            .return_to_green(&member.branch, &member.commit, true, Some(&reason))?
                            .applied()
                    {
                        held.push(member.branch.clone());
                    }
                }
                Ok(held)
            })?
        };
        for branch in held {
            self.report.held.push(Held {
                branch,
                reason: reason.clone(),
            });
        }
        if !closed {
            self.learn(item.id);
        }
        self.report.failed.push(FailedBatch {
            batch_id: item.id,
            pr_url: url,
            failed_jobs: names,
            closed,
        });
        Ok(())
    }

    /// A failed batch whose PR is green again (somebody re-ran the job on
    /// GitHub): the members that still wait for a decision are batched
    /// again.
    fn rebatch(&mut self, item: &Batch) -> Result<()> {
        let members = batch::included(self.conn(), item.id)?;
        let _lock = self.ctx.lock()?;
        self.queue.atomic(|| {
            batch::set_state(
                self.conn(),
                item.id,
                BatchState::HandedOff,
                Some("GitHub is green after a re-run; the PR is open"),
                self.now(),
            )?;
            for member in &members {
                let ours = self.queue.get(&member.branch)?.is_some_and(|entry| {
                    entry.commit == member.commit
                        && matches!(entry.state, State::Green | State::Unknown)
                        && is_batch_hold(&entry, item.id)
                });
                if ours {
                    let _ = self
                        .queue
                        .set_batched(&member.branch, &member.commit, item.id)?;
                }
            }
            Ok(())
        })
    }

    /// A `regular` entry whose PR was merged lands.
    fn sync_regular(&mut self, entry: &Entry) -> Result<()> {
        let handoff = find_handoff(self.conn(), self.remote(), &entry.branch, &entry.commit)?;
        match handoff.as_ref().map(|handoff| handoff.status) {
            Some(HandoffStatus::Merged) => {
                let applied = {
                    let _lock = self.ctx.lock()?;
                    self.queue
                        .set_landed(&entry.branch, &entry.commit)?
                        .applied()
                };
                if applied {
                    if self.landed_as_sent(handoff.as_ref()) {
                        self.delete_landed_branch(&entry.branch, &entry.commit);
                    }
                    self.report.landed.push(entry.branch.clone());
                }
            }
            Some(_) => {}
            None => self.warn(format!(
                "{0} is `regular` at {1} but no handoff is recorded for that commit; `git land remove {0}` and `git land add {0}` checks it again",
                entry.branch,
                entry.short_commit()
            )),
        }
        Ok(())
    }

    /// `handoff.delete_landed_branches`: delete the local source branch of
    /// a landed entry, only if it still points at the landed commit and no
    /// worktree has it checked out.
    fn delete_landed_branch(&mut self, branch: &str, commit: &str) {
        if !self.ctx.config.handoff.delete_landed_branches
            || branch == self.ctx.config.target.branch
        {
            return;
        }
        if self.tip(branch).as_deref() != Some(commit) {
            return;
        }
        let checked_out = match self.git.worktree_list() {
            Ok(worktrees) => worktrees
                .iter()
                .any(|worktree| worktree.branch.as_deref() == Some(branch)),
            Err(err) => {
                self.warn(format!(
                    "not deleting {branch}: cannot list worktrees: {err}"
                ));
                return;
            }
        };
        if checked_out {
            return;
        }
        // Compare-and-delete: a branch that moved in this instant stays.
        let refname = format!("refs/heads/{branch}");
        match self.git.run(["update-ref", "-d", refname.as_str(), commit]) {
            Ok(_) => self.report.deleted_branches.push(branch.to_string()),
            Err(err) => self.warn(format!("cannot delete the landed branch {branch}: {err}")),
        }
    }

    // ---- unknown because of the machine ------------------------------------------

    fn recheck_machine_unknowns(&mut self) -> Result<()> {
        for seen in self.queue.list(Some(State::Unknown))? {
            let done = rechecks_done(self.conn(), &seen)?;
            let plan = plan_unknown(self.ctx, &seen, done);
            if !matches!(
                plan,
                UnknownPlan::Recheck { due: true } | UnknownPlan::HoldInfra(_)
            ) {
                continue;
            }
            let _lock = self.ctx.lock()?;
            self.queue.requeue_stale(&self.git)?;
            // Decide again on what is there now.
            let Some(entry) = self.queue.get(&seen.branch)? else {
                continue;
            };
            if entry.state != State::Unknown || entry.commit != seen.commit {
                continue;
            }
            match plan_unknown(self.ctx, &entry, done) {
                UnknownPlan::Recheck { due: true } => {
                    // The documented way to check a commit again.
                    self.queue.atomic(|| {
                        self.queue.remove(&entry.branch)?;
                        self.queue.add(&entry.branch, &entry.commit)?;
                        meta_set(
                            self.conn(),
                            &recheck_key(&entry.branch),
                            &format!("{}:{}", entry.commit, done + 1),
                        )
                    })?;
                    self.report.rechecks.push(entry.branch.clone());
                }
                UnknownPlan::HoldInfra(why) => {
                    let reason = format!(
                        "not sent to GitHub: the local check could not run ({why}), also after {INFRA_RECHECKS} more tries; fix the machine, then `git land remove {0}` and `git land add {0}`",
                        entry.branch
                    );
                    if self
                        .queue
                        .set_hold(&entry.branch, &entry.commit, true, Some(&reason))?
                        .applied()
                    {
                        self.report.held.push(Held {
                            branch: entry.branch.clone(),
                            reason,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    // ---- 4. ready batches --------------------------------------------------------

    fn submit_ready_batches(&mut self) -> Result<()> {
        for item in batch::ready(self.conn())? {
            if let Err(err) = self.submit_batch(&item) {
                let text = format!("batch {} was not sent: {err}", item.id);
                self.set_error(&item.branch, Some(&text));
                self.warn(text);
            }
        }
        Ok(())
    }

    /// Has the integration branch of this batch reached the remote?
    fn was_pushed(&self, item: &Batch) -> Result<bool> {
        Ok(self.batch_handoff(item)?.is_some_and(|handoff| {
            handoff.status != HandoffStatus::Recorded && handoff.status != HandoffStatus::Abandoned
        }))
    }

    /// Is the name of the integration branch free on the remote? Batch
    /// ids are counted per clone, so another clone (or this one before
    /// its state was deleted) may have pushed a branch of the same name;
    /// such a push could only be rejected, for ever. The batch is given
    /// back instead, and every branch under the prefix is fetched so the
    /// next assembly sees the taken names and picks a free one.
    fn name_refusal(&self, item: &Batch) -> Result<Option<Refusal>> {
        if self.was_pushed(item)? {
            return Ok(None);
        }
        let Some(there) = self.github.remote_branch_sha(&item.branch)? else {
            return Ok(None);
        };
        if Some(there.as_str()) == item.head_commit.as_deref() {
            return Ok(None);
        }
        let prefix = self.ctx.config.handoff.batch_branch_prefix.as_str();
        let refspec = format!(
            "+refs/heads/{prefix}*:refs/remotes/{}/{prefix}*",
            self.remote()
        );
        // Best effort: without it the next batch may collide once more.
        let _ = self.git.run_network_unchecked([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            self.remote(),
            refspec.as_str(),
        ]);
        let mut refusal = Refusal::new(format!(
            "{}/{} already exists at {} and is not this batch's (another clone, or state that was deleted, used the name)",
            self.remote(),
            item.branch,
            short(&there)
        ));
        refusal.give_back = true;
        Ok(Some(refusal))
    }

    /// Is the remote target still something this batch can be merged
    /// into? `Ok(None)` yes; `Ok(Some(refusal))` no.
    fn target_refusal(&self, item: &Batch) -> Result<Option<Refusal>> {
        let Some(base) = item.base_commit.as_deref() else {
            return Ok(None);
        };
        let target = item.target_branch.as_str();
        let Some(tip) = self.github.remote_branch_sha(target)? else {
            return Ok(Some(Refusal::new(format!(
                "{}/{target} does not exist; there is nothing to open a PR against",
                self.remote()
            ))));
        };
        if tip == base {
            return Ok(None);
        }
        // It could never be merged from here (see `merge_or_why_not`), so
        // it is built again now instead of after a paid run. The assembly
        // fetches the target. A batch that was pushed keeps its way: the
        // target may have moved because its own PR was merged.
        if self.ctx.config.handoff.auto_merge && !self.was_pushed(item)? {
            let mut refusal = Refusal::new(format!(
                "{}/{target} has moved since batch {} was built, and handoff.auto_merge merges only what was tested on the current target",
                self.remote(),
                item.id
            ));
            refusal.give_back = true;
            return Ok(Some(refusal));
        }
        // The target moved since the batch was assembled. Make sure its
        // new tip is known here, then look at how it moved.
        if self.git.rev_parse(&format!("{tip}^{{commit}}")).is_err() {
            let refspec = format!(
                "+refs/heads/{target}:refs/remotes/{}/{target}",
                self.remote()
            );
            self.git.run_network([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
                self.remote(),
                refspec.as_str(),
            ])?;
        }
        let ancestor =
            self.git
                .run_unchecked(["merge-base", "--is-ancestor", base, tip.as_str()])?;
        match ancestor.code {
            // Only new commits on top: GitHub checks the merge with them.
            Some(0) => Ok(None),
            Some(1) => Ok(Some(Refusal {
                reason: format!(
                    "{}/{target} was rewritten: {} , the commit batch {} is built on, is no longer part of it",
                    self.remote(),
                    short(base),
                    item.id
                ),
                give_back: true,
            })),
            _ => Err(Error::other(format!(
                "cannot compare the base of batch {} with {}/{target}: {}",
                item.id,
                self.remote(),
                one_line(&ancestor.stderr)
            ))),
        }
    }

    fn submit_batch(&mut self, seen: &Batch) -> Result<()> {
        // One batch at a time with `auto_merge`. Not for a batch that is
        // on GitHub already: it is only brought in line.
        if !self.was_pushed(seen)? {
            if let Some(other) = undecided_batch(self.ctx, self.conn(), Some(seen.id))? {
                let text = format!(
                    "batch {} is ready and not sent: {}",
                    seen.id,
                    other.reason()
                );
                self.set_error(&seen.branch, Some(&text));
                self.warn(text);
                return Ok(());
            }
        }
        // Network first, outside the state lock.
        let target_refusal = match self.name_refusal(seen)? {
            Some(refusal) => Some(refusal),
            None => self.target_refusal(seen)?,
        };
        let details = batch::details(self.ctx, self.conn(), seen.id)?;
        let cleared = {
            let _lock = self.ctx.lock()?;
            // Decide on what is there now.
            let item = batch::require(self.conn(), seen.id)?;
            let mut members = Vec::new();
            for member in batch::included(self.conn(), item.id)? {
                let entry = self.queue.get(&member.branch)?;
                members.push((member, entry));
            }
            let local_head = self.tip(&item.branch);
            let decision = may_hand_off(
                self.ctx,
                Subject::Batch {
                    batch: &item,
                    local_head: local_head.as_deref(),
                    members: &members,
                },
            );
            match (decision, target_refusal) {
                (Ok(cleared), None) => cleared,
                (Err(refusal), _) | (Ok(_), Some(refusal)) => {
                    if !refusal.give_back {
                        return Err(Error::other(refusal.reason));
                    }
                    self.give_back(&item, &refusal.reason)?;
                    return Ok(());
                }
            }
        };

        // (`send` takes over a PR the batch already has, in any state: a
        // step that died between "the PR is open" and "the batch knows"
        // left the batch `ready`, and the PR may be merged or closed by
        // now.)
        let text = body::batch_pr(&batch_pr_input(
            &details,
            meta_get(self.conn(), &retry_of_key(seen.id))?,
        ));
        let (handoff, fresh) = self.send(&cleared, &text, &[])?;
        if handoff.pr_number.is_none() {
            return Err(Error::other(format!(
                "the handoff is {} and has no PR",
                handoff.status
            )));
        }
        {
            let _lock = self.ctx.lock()?;
            batch::set_state(
                self.conn(),
                seen.id,
                BatchState::HandedOff,
                Some(&format!(
                    "PR open: {}",
                    handoff.pr_url.as_deref().unwrap_or("?")
                )),
                self.now(),
            )?;
        }
        self.set_error(&seen.branch, None);
        if fresh {
            self.report.submitted.push(Submitted {
                kind: "batch",
                batch_id: Some(seen.id),
                branch: seen.branch.clone(),
                sha: handoff.sha.clone(),
                pr_number: handoff.pr_number,
                pr_url: handoff.pr_url.clone(),
            });
        }
        // A handoff that was already over (merged, failed, closed) is
        // applied right away.
        self.sync_batch(seen.id)
    }

    /// A ready batch that cannot be sent as it is goes back to the pool:
    /// the batch is discarded and its members are green again, not held,
    /// so the next trigger assembles them afresh. Called under the state
    /// lock.
    fn give_back(&mut self, item: &Batch, why: &str) -> Result<()> {
        let members = batch::included(self.conn(), item.id)?;
        let note = format!("not sent: {why}; the branches went back to the pool");
        self.queue.atomic(|| {
            batch::set_state(
                self.conn(),
                item.id,
                BatchState::Discarded,
                Some(&note),
                self.now(),
            )?;
            for member in &members {
                let ours = self.queue.get(&member.branch)?.is_some_and(|entry| {
                    entry.state == State::Batched && entry.batch_id == Some(item.id)
                });
                if ours {
                    let _ =
                        self.queue
                            .return_to_green(&member.branch, &member.commit, false, None)?;
                }
            }
            Ok(())
        })?;
        self.warn(format!("batch {} was {note}", item.id));
        Ok(())
    }

    /// Record, push and open the PR of something that was cleared. The
    /// only place this module sends anything.
    fn send(
        &mut self,
        cleared: &Cleared,
        text: &PrText,
        labels: &[String],
    ) -> Result<(Handoff, bool)> {
        let new = cleared.handoff();
        // A PR this handoff already has is never asked for again.
        if let Some(row) = find_handoff(self.conn(), &new.remote, &new.ref_name, &new.sha)? {
            if has_pr(&row) {
                return Ok((row, false));
            }
        }
        // Neither is one GitHub has for this head at this commit and that
        // is open no more: the answer to `pr create` got lost and the PR
        // was merged or closed since. `submit` looks at open PRs only and
        // would open a second one. The PR is taken over as it is; the
        // next `follow` reads its real state.
        let head = new
            .ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&new.ref_name);
        let known = self.github.find_prs(head, PrFilter::All)?;
        let over = known.iter().find(|pr| {
            pr.state != PrState::Open
                && pr.base == new.target_branch
                && pr.head_sha.as_deref() == Some(new.sha.as_str())
        });
        if let Some(pr) = over {
            let row = record_handoff(self.conn(), new, self.now())?;
            record_owner(self.conn(), &row, pr, false)?;
            set_pr(self.conn(), row.id, pr.number, &pr.url, self.now())?;
            retire_mark(self.conn(), &row)?;
            return Ok((get_handoff(self.conn(), row.id)?, false));
        }
        // A push would change the PR somebody else opened for the branch.
        // The commit may be there already: then nothing is pushed, and the
        // PR is followed.
        let row = record_handoff(self.conn(), new, self.now())?;
        for pr in known.iter().filter(|pr| pr.state == PrState::Open) {
            if is_foreign(self.conn(), &row, pr)?
                && self.github.remote_branch_sha(head)?.as_deref() != Some(new.sha.as_str())
            {
                return Err(Error::other(format!(
                    "{} for `{head}` was opened by {}, not by git land, and a push would change it, so nothing was pushed. Push `{head}` yourself (`git push {} {head}`; the gate lets this commit through), or close that pull request",
                    pr.url,
                    pr.author
                        .as_deref()
                        .map_or_else(|| "somebody else".to_string(), |login| format!("@{login}")),
                    new.remote
                )));
            }
        }
        if new.kind == HandoffKind::Regular {
            self.replace_rewritten(new, head)?;
        }
        let mut warnings = Vec::new();
        let sent = submit_noting(
            self.ctx,
            self.conn(),
            self.github,
            cleared.handoff(),
            text,
            labels,
            &mut warnings,
        );
        for warning in warnings {
            self.warn(warning);
        }
        let sent = sent?;
        let fresh = sent.status == HandoffStatus::PrOpen;
        Ok((sent, fresh))
    }

    /// A regular branch that was rewritten (rebased, amended) after the
    /// tool pushed it cannot be fast-forwarded on the remote. When the
    /// remote branch is still at a commit this tool has a regular handoff
    /// record for, it is replaced with a leased force push: the remote
    /// refuses unless the branch is exactly at that commit. An open PR of
    /// the branch then shows the new commit, as after any force push.
    /// Anything else on the remote is somebody else's and is not touched.
    /// Never used for batch branches or the target.
    fn replace_rewritten(&self, new: &NewHandoff, head: &str) -> Result<()> {
        let Some(there) = self.github.remote_branch_sha(head)? else {
            return Ok(());
        };
        if there == new.sha {
            return Ok(());
        }
        let forward = self
            .git
            .run_unchecked([
                "merge-base",
                "--is-ancestor",
                there.as_str(),
                new.sha.as_str(),
            ])
            .is_ok_and(|output| output.success());
        if forward {
            return Ok(());
        }
        let ours = find_handoff(self.conn(), &new.remote, &new.ref_name, &there)?
            .is_some_and(|row| row.kind == HandoffKind::Regular);
        if !ours {
            return Err(Error::other(format!(
                "{}/{head} is at {}, which is not part of {} and was not pushed by this tool; it is not overwritten. Rebase onto it or delete the remote branch, then `git land add {head}`",
                new.remote,
                short(&there),
                short(&new.sha)
            )));
        }
        // The record first: the gate lets exactly this commit through.
        record_handoff(self.conn(), new, self.now())?;
        self.github.push_replacing(&new.sha, head, &there)?;
        Ok(())
    }

    // ---- 5. the regular path -----------------------------------------------------

    /// Unknown entries that take the regular path: recorded and marked
    /// `regular` here, pushed in [`Stepper::submit_recorded`].
    fn send_unknowns(&mut self) -> Result<()> {
        let candidates: Vec<Entry> = self
            .queue
            .list(Some(State::Unknown))?
            .into_iter()
            .filter(|entry| plan_unknown(self.ctx, entry, 0) == UnknownPlan::Send)
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        let _lock = self.ctx.lock()?;
        // A branch that moved since its check is queued again here and is
        // not sent.
        self.queue.requeue_stale(&self.git)?;
        for seen in candidates {
            let Some(entry) = self.queue.get(&seen.branch)? else {
                continue;
            };
            if entry.commit != seen.commit
                || plan_unknown(self.ctx, &entry, rechecks_done(self.conn(), &entry)?)
                    != UnknownPlan::Send
            {
                continue;
            }
            let tip = self.tip(&entry.branch);
            let cleared = match may_hand_off(
                self.ctx,
                Subject::Branch {
                    entry: &entry,
                    path: BranchPath::Unknown,
                    tip: tip.as_deref(),
                },
            ) {
                Ok(cleared) => cleared,
                Err(refusal) => {
                    self.hold(&entry, &format!("not sent to GitHub: {}", refusal.reason))?;
                    continue;
                }
            };
            self.record_regular(&entry, &cleared)?;
        }
        Ok(())
    }

    /// Green entries whose merge with the target cannot be judged locally,
    /// however often it is run: recorded and marked `regular` here, pushed
    /// in [`Stepper::submit_recorded`], each as its own PR.
    fn send_merge_unknowns(&mut self) -> Result<()> {
        let candidates = merge_unknown_candidates(self.ctx, &self.queue)?;
        if candidates.is_empty() {
            return Ok(());
        }
        let _lock = self.ctx.lock()?;
        self.queue.requeue_stale(&self.git)?;
        let target = batch::target_ref(self.ctx)?;
        let mut told: HashSet<i64> = HashSet::new();
        for (seen, item, member) in candidates {
            let Some(entry) = self.queue.get(&seen.branch)? else {
                continue;
            };
            if entry.state != State::Green || entry.held || entry.commit != seen.commit {
                continue;
            }
            let tip = self.tip(&entry.branch);
            let cleared = match may_hand_off(
                self.ctx,
                Subject::Branch {
                    entry: &entry,
                    path: BranchPath::MergeUnknown(MergeRecord {
                        batch_id: item.id,
                        state: item.state,
                        outcome: item.outcome,
                        dry_run: item.dry_run,
                        member_commit: Some(member.commit.as_str()),
                        base: item.base_commit.as_deref(),
                        target_tip: target.as_ref().map(|target| target.commit.as_str()),
                    }),
                    tip: tip.as_deref(),
                },
            ) {
                Ok(cleared) => cleared,
                Err(refusal) => {
                    self.hold(&entry, &format!("not sent to GitHub: {}", refusal.reason))?;
                    continue;
                }
            };
            // Why it travels alone, for the PR text; kept for a resume.
            let why = serde_json::json!({
                "commit": entry.commit,
                "batch": item.id,
                "target_sha": item.base_commit,
                "jobs": unjudged_jobs(&item),
            });
            meta_set(
                self.conn(),
                &merge_unknown_key(&entry.branch),
                &why.to_string(),
            )?;
            self.record_regular(&entry, &cleared)?;
            let target_too = item
                .note
                .as_deref()
                .is_some_and(|note| note.contains(batch::TARGET_ALONE_UNKNOWN));
            if target_too && told.insert(item.id) {
                self.warn(format!(
                    "batch {}: {} alone cannot be judged locally for the same jobs, so every \
                     batch will be unknown and every branch will travel alone until that \
                     changes; consider `batch.unknown_joins_batch = true`",
                    item.id, item.target_branch
                ));
            }
        }
        Ok(())
    }

    fn hold(&mut self, entry: &Entry, reason: &str) -> Result<()> {
        if self
            .queue
            .set_hold(&entry.branch, &entry.commit, true, Some(reason))?
            .applied()
        {
            self.report.held.push(Held {
                branch: entry.branch.clone(),
                reason: reason.to_string(),
            });
        }
        Ok(())
    }

    /// Write the handoff record of a cleared branch and mark its entry
    /// `regular`. Called under the state lock. The record comes first: a
    /// crash in between leaves a record without a `regular` entry, which
    /// [`Stepper::reconcile`] abandons, and the entry is decided afresh.
    ///
    /// A commit whose PR already failed or was closed is not sent a second
    /// time: the entry is held with that reason. Returns whether the entry
    /// is `regular` now.
    fn record_regular(&mut self, entry: &Entry, cleared: &Cleared) -> Result<bool> {
        let new = cleared.handoff();
        if let Some(earlier) = find_handoff(self.conn(), &new.remote, &new.ref_name, &new.sha)? {
            let pr = earlier
                .pr_url
                .clone()
                .unwrap_or_else(|| "its earlier PR".to_string());
            let over = match earlier.status {
                HandoffStatus::Failed => Some(format!(
                    "GitHub's checks failed on this commit ({pr}); commit a fix and `git land add {}`",
                    entry.branch
                )),
                HandoffStatus::Closed => Some(format!(
                    "{pr} for this commit was closed on GitHub without a merge; commit again and `git land add {0}`, or `git land remove {0}`",
                    entry.branch
                )),
                // Merged while the queue did not know: the entry lands.
                HandoffStatus::Merged => {
                    if self
                        .queue
                        .set_regular(&entry.branch, &entry.commit)?
                        .applied()
                        && self
                            .queue
                            .set_landed(&entry.branch, &entry.commit)?
                            .applied()
                    {
                        if self.landed_as_sent(Some(&earlier)) {
                            self.delete_landed_branch(&entry.branch, &entry.commit);
                        }
                        self.report.landed.push(entry.branch.clone());
                    }
                    return Ok(false);
                }
                _ => None,
            };
            if let Some(reason) = over {
                self.hold(entry, &format!("not sent to GitHub again: {reason}"))?;
                return Ok(false);
            }
        }
        record_handoff(self.conn(), new, self.now())?;
        Ok(self
            .queue
            .set_regular(&entry.branch, &entry.commit)?
            .applied())
    }

    /// Push and open the PR of every regular handoff that has none yet:
    /// the ones recorded in this step, the ones `git land split` recorded,
    /// and the ones a crash or a failure left behind.
    fn submit_recorded(&mut self) -> Result<()> {
        let unsent = handoffs_with_status(
            self.conn(),
            &[HandoffStatus::Recorded, HandoffStatus::Pushed],
        )?;
        for handoff in unsent {
            if handoff.kind != HandoffKind::Regular {
                continue;
            }
            let branch = handoff.head_branch().to_string();
            match self.submit_regular(&handoff) {
                Ok(()) => self.set_error(&branch, None),
                Err(err) => {
                    let text = format!("{branch} was not sent: {err}");
                    self.set_error(&branch, Some(&text));
                    self.warn(text);
                }
            }
        }
        Ok(())
    }

    fn submit_regular(&mut self, handoff: &Handoff) -> Result<()> {
        let branch = handoff.head_branch().to_string();
        let (entry, cleared) = {
            let _lock = self.ctx.lock()?;
            let Some(entry) = self.queue.get(&branch)? else {
                return Ok(());
            };
            let tip = self.tip(&branch);
            // Nothing was pushed yet and the branch has moved: the stale
            // commit is not sent, the queue takes the branch back.
            if handoff.status == HandoffStatus::Recorded
                && entry.state == State::Regular
                && entry.commit == handoff.sha
                && tip.as_deref() != Some(handoff.sha.as_str())
            {
                // The queue first: when this dies in between, the record
                // is an orphan and `reconcile` abandons it.
                match &tip {
                    Some(tip) => {
                        self.queue.add(&branch, tip)?;
                    }
                    None => {
                        self.queue.remove(&branch)?;
                    }
                }
                set_status(
                    self.conn(),
                    handoff.id,
                    HandoffStatus::Abandoned,
                    self.now(),
                )?;
                self.warn(format!(
                    "{branch} moved before it was pushed; nothing was sent at {} and the branch is {}",
                    short(&handoff.sha),
                    if tip.is_some() {
                        "queued again"
                    } else {
                        "gone from the queue"
                    }
                ));
                return Ok(());
            }
            // Once the commit is on the remote the PR is opened for it,
            // wherever the local branch is now.
            let tip = match handoff.status {
                HandoffStatus::Pushed => Some(handoff.sha.clone()),
                _ => tip,
            };
            let cleared = may_hand_off(
                self.ctx,
                Subject::Branch {
                    entry: &entry,
                    path: BranchPath::Resume,
                    tip: tip.as_deref(),
                },
            )
            .map_err(|refusal| Error::other(refusal.reason))?;
            if cleared.handoff().sha != handoff.sha {
                return Err(Error::other(format!(
                    "the entry is at {}, the handoff at {}",
                    entry.short_commit(),
                    short(&handoff.sha)
                )));
            }
            (entry, cleared)
        };
        let label = self.ctx.config.handoff.regular_label.clone();
        let reason = match handoff.batch_id.as_deref() {
            Some(batch_id) => RegularReason::SplitFromBatch {
                batch_id: batch_id.to_string(),
            },
            None => self
                .merge_unknown_reason(&branch, &handoff.sha)
                .unwrap_or(RegularReason::UnknownVerdict),
        };
        let text = body::regular_pr(&RegularPr {
            branch: branch.clone(),
            head: handoff.sha.clone(),
            target_branch: handoff.target_branch.clone(),
            reason,
            commits: self.commits_of(&handoff.sha),
            jobs: entry.jobs.iter().map(JobLine::from).collect(),
            label: Some(label.clone()),
        });
        // Same remote, ref, commit and batch as recorded: `submit` finds
        // the row again.
        let mut new = cleared;
        new.new.batch_id = handoff.batch_id.clone();
        let (sent, fresh) = self.send(&new, &text, &[label])?;
        if fresh {
            self.report.submitted.push(Submitted {
                kind: "regular",
                batch_id: sent.batch_id.as_deref().and_then(|id| id.parse().ok()),
                branch,
                sha: sent.sha.clone(),
                pr_number: sent.pr_number,
                pr_url: sent.pr_url.clone(),
            });
        }
        Ok(())
    }

    /// The reason recorded by [`Stepper::send_merge_unknowns`] for this
    /// branch at this commit, if there is one.
    fn merge_unknown_reason(&self, branch: &str, sha: &str) -> Option<RegularReason> {
        let text = meta_get(self.conn(), &merge_unknown_key(branch)).ok()??;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        if value["commit"].as_str() != Some(sha) {
            return None;
        }
        let jobs = value["jobs"]
            .as_array()
            .map(|jobs| {
                jobs.iter()
                    .filter_map(|job| {
                        Some((job[0].as_str()?.to_string(), job[1].as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(RegularReason::MergeUnknown {
            target_sha: value["target_sha"].as_str().unwrap_or_default().to_string(),
            jobs,
        })
    }

    /// The commits of `sha` that are not in the target as known locally,
    /// oldest first. Empty when that cannot be told.
    fn commits_of(&self, sha: &str) -> Vec<CommitLine> {
        let Ok(Some(target)) = batch::target_ref(self.ctx) else {
            return Vec::new();
        };
        let range = format!("{}..{sha}", target.commit);
        let Ok(log) = self.git.run([
            "log",
            "--reverse",
            "--format=%H%x09%s",
            range.as_str(),
            "--",
        ]) else {
            return Vec::new();
        };
        log.lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(sha, subject)| CommitLine {
                sha: sha.to_string(),
                subject: subject.to_string(),
            })
            .collect()
    }

    // ---- 6. follow ---------------------------------------------------------------

    /// A regular PR whose entry is no longer `regular` at the PR's commit
    /// (the branch moved, or was removed or added again) is never
    /// followed, so never merged. While the new commit may still take the
    /// PR over (queued, checking, unknown, regular) it is left alone;
    /// otherwise it is closed with a comment.
    fn orphaned_regular(&mut self, handoff: &Handoff, entry: Option<&Entry>) -> Result<()> {
        let branch = handoff.head_branch().to_string();
        let why = match entry {
            Some(entry)
                if matches!(
                    entry.state,
                    State::Queued | State::Checking | State::Unknown | State::Regular
                ) =>
            {
                return Ok(());
            }
            Some(entry) if entry.commit == handoff.sha => {
                format!("`{branch}` is {} in the local queue now", entry.state)
            }
            Some(entry) => format!(
                "`{branch}` moved to {} and that commit is {} locally",
                entry.short_commit(),
                entry.state
            ),
            None => format!("`{branch}` was taken out of the local queue"),
        };
        if handoff.pr_number.is_none() {
            return Ok(());
        }
        let pr = pr_of(self.conn(), self.github, handoff)?;
        let owner = other_owner(self.conn(), handoff)?;
        let status = match pr.state {
            PrState::Open if owner.is_some() => {
                self.warn(format!(
                    "{} is left open: {} opened it, not git land, and {why}",
                    pr.url,
                    owner.unwrap_or_default()
                ));
                HandoffStatus::Abandoned
            }
            PrState::Open => {
                let comment = format!(
                    "Closed by `git land`: this pull request is for {}, and {why}. It is not merged from here; a later commit arrives in a pull request of its own.",
                    short(&handoff.sha)
                );
                self.github.close_pr(pr.number, Some(&comment), false)?;
                if let Some(url) = &handoff.pr_url {
                    self.report.closed_prs.push(url.clone());
                }
                HandoffStatus::Abandoned
            }
            PrState::Closed => HandoffStatus::Closed,
            PrState::Merged => {
                self.warn(format!(
                    "{} was merged on GitHub although {why}",
                    handoff.pr_url.as_deref().unwrap_or("its PR")
                ));
                HandoffStatus::Merged
            }
        };
        set_status(self.conn(), handoff.id, status, self.now())
    }

    /// A handoff that was marked unmergeable is not followed (nothing is
    /// merged from here, its checks decide nothing any more); only what a
    /// person did to the PR is taken in.
    fn watch_unmergeable(&mut self, handoff: &Handoff, batch_id: Option<i64>) -> Result<()> {
        if handoff.pr_number.is_none() {
            return Ok(());
        }
        let pr = pr_of(self.conn(), self.github, handoff)?;
        match pr.state {
            PrState::Open => return Ok(()),
            PrState::Merged => record_merge(self.ctx, self.conn(), handoff, &pr)?,
            PrState::Closed => {
                set_status(self.conn(), handoff.id, HandoffStatus::Closed, self.now())?
            }
        }
        let _ = meta_set(self.conn(), &unmergeable_key(handoff.id), "");
        self.apply(handoff, batch_id)
    }

    /// Bring batch and queue in line with what the handoff record says.
    fn apply(&mut self, handoff: &Handoff, batch_id: Option<i64>) -> Result<()> {
        match handoff.kind {
            HandoffKind::Batch => {
                if let Some(id) = batch_id {
                    self.sync_batch(id)?;
                }
            }
            HandoffKind::Regular => {
                if let Some(entry) = self.queue.get(handoff.head_branch())? {
                    if entry.state == State::Regular && entry.commit == handoff.sha {
                        self.sync_regular(&entry)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// GitHub refused to merge the green PR of `handoff`. Refusals are
    /// counted; a PR GitHub will not merge becomes a failure with a reason
    /// instead of a warning that repeats for ever.
    fn merge_refused(
        &mut self,
        handoff: &Handoff,
        batch_id: Option<i64>,
        err: &GhError,
    ) -> Result<()> {
        let text = one_line(&err.to_string());
        let name = pr_name(handoff);
        self.set_error(handoff.head_branch(), Some(&text));
        let key = merge_failures_key(handoff.id);
        let failures = meta_get(self.conn(), &key)?
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        let lower = text.to_lowercase();
        let final_refusal = ["not mergeable", "merge conflict", "cannot be cleanly"]
            .iter()
            .any(|sign| lower.contains(sign));
        if !final_refusal && failures < MERGE_ATTEMPTS {
            meta_set(self.conn(), &key, &failures.to_string())?;
            self.warn(format!(
                "{name} is green but could not be merged (attempt {failures} of {MERGE_ATTEMPTS}): {text}"
            ));
            return Ok(());
        }
        meta_set(self.conn(), &key, "")?;
        meta_set(self.conn(), &unmergeable_key(handoff.id), &text)?;
        set_status(self.conn(), handoff.id, HandoffStatus::Failed, self.now())?;
        self.set_error(handoff.head_branch(), None);
        match handoff.kind {
            HandoffKind::Batch => self.apply(handoff, batch_id),
            HandoffKind::Regular => {
                self.warn(format!(
                    "{name} is green but GitHub does not merge it: {text}. Merge or close it on GitHub, or commit again and `git land add {}`",
                    handoff.head_branch()
                ));
                Ok(())
            }
        }
    }

    /// Merge the green PR of `handoff`, or say why not.
    fn merge_or_why_not(
        &self,
        handoff: &Handoff,
        item: Option<&Batch>,
        expected: &[ExpectedCheck],
    ) -> Result<Merge> {
        // Without a list of local jobs nothing says which checks GitHub
        // owes; such a PR is never merged from here.
        if expected.is_empty() {
            return Ok(Merge::NotFromHere(
                "the local run has no job list to compare GitHub's checks with".to_string(),
            ));
        }
        match item {
            // The checks say something about the batch on the target it was
            // built on. On any other target the combination is untested.
            // Between this look and the merge the target can still move;
            // only GitHub could rule that out.
            Some(item) => {
                let target = handoff.target_branch.as_str();
                let tip = self.github.remote_branch_sha(target)?;
                if tip.is_none() || tip != item.base_commit {
                    let done = self.rebuilds(item.id)?;
                    if tip.is_some() && done < MAX_REBUILDS {
                        return Ok(Merge::Rebuild);
                    }
                    return Ok(Merge::NotFromHere(format!(
                        "{target} has moved since the batch was built, so the two were never tested together{}; `git land retry {}` builds it again on the new {target}, or merge it on GitHub",
                        if tip.is_some() {
                            format!(", and it moved again after each of {done} rebuilds in a row")
                        } else {
                            String::new()
                        },
                        item.id
                    )));
                }
            }
            None => {
                // A regular PR whose local branch has moved on since: the
                // agent is not done with it.
                if self
                    .tip(handoff.head_branch())
                    .is_some_and(|tip| tip != handoff.sha)
                {
                    return Ok(Merge::NotFromHere(
                        "the local branch has moved since; `git land add` it, or merge the PR by hand"
                            .to_string(),
                    ));
                }
                // It would move the target away from under the batch. A
                // batch that waits for a person can wait for ever; nothing
                // is held back for that one.
                if let Some(other) = undecided_batch(self.ctx, self.conn(), None)?
                    .filter(|other| other.waits_for.is_none())
                {
                    return Ok(Merge::NotFromHere(format!(
                        "{WAITS_FOR_BATCH}{}{}, which was built on the {} of now; it is merged after that",
                        other.batch_id,
                        other
                            .pr_url
                            .map(|url| format!(" ({url})"))
                            .unwrap_or_default(),
                        handoff.target_branch
                    )));
                }
            }
        }
        let refused_key = no_merge_commits_key(handoff.id);
        let refused = "this repository does not allow merge commits, the only way git land merges; merge it on GitHub (squash or rebase is fine)";
        if meta_get(self.conn(), &refused_key)?.is_some() {
            return Ok(Merge::NotFromHere(refused.to_string()));
        }
        Ok(
            match merge_green(self.ctx, self.conn(), self.github, handoff)? {
                Ok(progress) => Merge::Done(progress),
                Err(err) if err.is_refusal() && refuses_merge_commits(&err.to_string()) => {
                    // A setting of the repository: neither the batch nor
                    // another try can change it.
                    meta_set(self.conn(), &refused_key, "1")?;
                    Merge::NotFromHere(refused.to_string())
                }
                Err(err) if err.is_refusal() => Merge::Refused(err),
                Err(err) => Merge::NoAnswer(err),
            },
        )
    }

    /// The most often one of the branches of this batch was built again on
    /// its own; see [`rebuilds_key`].
    fn rebuilds(&self, batch_id: i64) -> Result<u32> {
        let mut most = 0;
        for member in batch::included(self.conn(), batch_id)? {
            let count = meta_get(self.conn(), &rebuilds_key(&member.branch))?
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            most = most.max(count);
        }
        Ok(most)
    }

    fn follow_open(&mut self) -> Result<()> {
        let mut open =
            handoffs_with_status(self.conn(), &[HandoffStatus::PrOpen, HandoffStatus::Failed])?;
        // Batches first: a regular PR merged before them would move the
        // target away from under a batch that is green as well.
        open.sort_by_key(|handoff| handoff.kind != HandoffKind::Batch);
        let mut batch_decided = false;
        for handoff in open {
            if handoff.pr_number.is_none() {
                continue;
            }
            // A regular PR that waited for a batch goes as soon as that is
            // decided, whatever the pace: the next batch may be sent in the
            // next step, and it would wait again.
            let its_turn = batch_decided
                && handoff.kind == HandoffKind::Regular
                && meta_get(self.conn(), &person_key(handoff.id))?
                    .is_some_and(|why| why.contains(WAITS_FOR_BATCH));
            if !its_turn && self.follow_now.is_some_and(|now| !now(&handoff)) {
                continue;
            }
            let (kind, batch_id, item, expected) = match handoff.kind {
                HandoffKind::Batch => {
                    let item = batch_of(self.conn(), &handoff)?;
                    if batch_is_over(item.as_ref()) {
                        // Closed in step 7, not followed.
                        continue;
                    }
                    let jobs = item
                        .as_ref()
                        .and_then(|item| item.result.as_ref())
                        .map(|result| result.jobs.clone())
                        .unwrap_or_default();
                    (
                        "batch",
                        item.as_ref().map(|item| item.id),
                        item,
                        expected_checks(&jobs),
                    )
                }
                HandoffKind::Regular => {
                    let entry = self.queue.get(handoff.head_branch())?;
                    let in_place = entry.as_ref().is_some_and(|entry| {
                        entry.state == State::Regular && entry.commit == handoff.sha
                    });
                    if !in_place {
                        if let Err(err) = self.orphaned_regular(&handoff, entry.as_ref()) {
                            self.warn(format!(
                                "cannot close {}: {err}",
                                handoff.pr_url.as_deref().unwrap_or(handoff.head_branch())
                            ));
                        }
                        continue;
                    }
                    let jobs = entry.map(|entry| entry.jobs).unwrap_or_default();
                    (
                        "regular",
                        handoff.batch_id.as_deref().and_then(|id| id.parse().ok()),
                        None,
                        expected_checks(&jobs),
                    )
                }
            };
            let marked = meta_get(self.conn(), &unmergeable_key(handoff.id))?
                .is_some_and(|text| !text.is_empty());
            if marked {
                if let Err(err) = self.watch_unmergeable(&handoff, batch_id) {
                    self.warn(format!(
                        "cannot read the state of {}: {err}",
                        handoff.pr_url.as_deref().unwrap_or(handoff.head_branch())
                    ));
                }
                continue;
            }
            let name = pr_name(&handoff);
            let mut progress = match look(self.ctx, self.conn(), self.github, &handoff, &expected) {
                Ok(progress) => progress,
                Err(err) => {
                    self.no_answer(&handoff, &err.to_string());
                    continue;
                }
            };
            let owner = other_owner(self.conn(), &handoff)?;
            let mut why_not = None;
            if progress == Progress::Green && self.ctx.config.handoff.auto_merge && owner.is_none()
            {
                match self.merge_or_why_not(&handoff, item.as_ref(), &expected) {
                    Ok(Merge::Done(done)) => progress = done,
                    Ok(Merge::NotFromHere(why)) => {
                        why_not = Some(format!("green, but not merged from here: {why}"));
                    }
                    Ok(Merge::Rebuild) => {
                        // Done at the end of the step ([`rebuild`]).
                        if let Some(id) = batch_id {
                            meta_set(self.conn(), REBUILD_KEY, &id.to_string())?;
                        }
                    }
                    Ok(Merge::Refused(err)) => {
                        self.merge_refused(&handoff, batch_id, &err)?;
                        batch_decided |= self.batch_is_decided(batch_id)?;
                        continue;
                    }
                    Ok(Merge::NoAnswer(err)) => {
                        let text = one_line(&err.to_string());
                        self.set_error(handoff.head_branch(), Some(&text));
                        self.warn(format!(
                            "{name} is green and the merge got no answer from GitHub; it is tried again: {text}"
                        ));
                        continue;
                    }
                    Err(err) => {
                        self.no_answer(&handoff, &err.to_string());
                        continue;
                    }
                }
            }
            if let Some(owner) = &owner {
                if !matches!(progress, Progress::Merged { .. } | Progress::Closed) {
                    self.warn(format!("{name}: {}", waits_for_owner(owner)));
                }
            }
            self.set_error(handoff.head_branch(), None);
            let _ = meta_set(self.conn(), &merge_failures_key(handoff.id), "");
            let (outcome, failed_jobs) = match &progress {
                Progress::Waiting | Progress::OtherHead { .. } => ("waiting", Vec::new()),
                Progress::Green => ("green", Vec::new()),
                Progress::Red { failed } => ("red", failed.clone()),
                Progress::NothingRan => ("nothing-ran", Vec::new()),
                Progress::Merged { .. } => ("merged", Vec::new()),
                Progress::Closed => ("closed", Vec::new()),
            };
            if progress == Progress::NothingRan {
                self.warn(format!(
                    "GitHub ran no checks on {name}: every check was skipped, so it is not green. Look at the workflow triggers (`git land doctor`), then merge or close the PR by hand"
                ));
            }
            // Everything GitHub reported is green, but a job of the local
            // run has no check there: not green for this tool.
            let missing = match progress {
                Progress::Waiting => missing_checks(self.conn(), &handoff, &expected)?,
                _ => Vec::new(),
            };
            // For a while that is "not registered yet" and `status` reads
            // it as the step does: still checking. After that it is said
            // loudly, here and in `status`.
            let late = self.now() - handoff.updated_at > EXPECT_LOCAL_JOBS_SECONDS;
            let overdue = !missing.is_empty() && late;
            let _ = meta_set(
                self.conn(),
                &missing_checks_key(handoff.id),
                &if overdue {
                    missing.join(", ")
                } else {
                    String::new()
                },
            );
            if overdue {
                self.warn(format!(
                    "{name} is green but expected checks are missing: {}. It is not merged from here; merge or close it on GitHub",
                    missing.join(", ")
                ));
            }
            // Right after a push GitHub may still show the commit before;
            // later on it is somebody else's push.
            if let Progress::OtherHead { head } = &progress {
                if late {
                    why_not = Some(format!(
                        "at {} on GitHub, not at the commit git land sent ({}): its checks are not looked at and it is not merged from here; merge or close it on GitHub",
                        head_text(head.as_deref()),
                        short(&handoff.sha)
                    ));
                }
            }
            let _ = meta_set(
                self.conn(),
                &person_key(handoff.id),
                why_not.as_deref().unwrap_or(""),
            );
            if let Some(why) = why_not {
                self.warn(format!("{name} is {why}"));
            }
            self.report.followed.push(Followed {
                kind,
                batch_id,
                branch: handoff.head_branch().to_string(),
                pr_number: handoff.pr_number,
                pr_url: handoff.pr_url.clone(),
                outcome,
                failed_jobs,
            });
            // The handoff record carries the answer now; apply it.
            if handoff.kind == HandoffKind::Batch && matches!(outcome, "green" | "merged") {
                if let Some(id) = batch_id {
                    self.learn(id);
                }
            }
            self.apply(&handoff, batch_id)?;
            if handoff.kind == HandoffKind::Batch {
                batch_decided |= self.batch_is_decided(batch_id)?;
            }
        }
        Ok(())
    }

    /// Is the batch off GitHub's hands (landed, failed, closed)?
    fn batch_is_decided(&self, batch_id: Option<i64>) -> Result<bool> {
        Ok(match batch_id {
            Some(id) => {
                batch::get(self.conn(), id)?.is_some_and(|item| item.state != BatchState::HandedOff)
            }
            None => false,
        })
    }

    /// GitHub could not be asked about a PR; the next step asks again.
    fn no_answer(&mut self, handoff: &Handoff, why: &str) {
        let text = one_line(why);
        self.set_error(handoff.head_branch(), Some(&text));
        self.warn(format!(
            "cannot read the state of {}: {text}",
            pr_name(handoff)
        ));
    }

    /// Was the PR of a batch merged since the last step? If so the batch
    /// lands now. Asked before `retry` and `split` give it up.
    fn merged_meanwhile(&mut self, item: &Batch) -> Result<bool> {
        if !matches!(item.state, BatchState::HandedOff | BatchState::GithubFailed) {
            return Ok(false);
        }
        let Some(handoff) = self
            .batch_handoff(item)?
            .filter(|handoff| handoff.pr_number.is_some())
        else {
            return Ok(false);
        };
        let pr = pr_of(self.conn(), self.github, &handoff)?;
        if pr.state != PrState::Merged || pr.base != handoff.target_branch {
            return Ok(false);
        }
        if pr.head_sha.as_deref() == Some(handoff.sha.as_str()) {
            if let Ok(checks) = self.github.checks(pr.number) {
                record_checks(self.conn(), handoff.id, &checks.runs, self.now())?;
            }
        }
        record_merge(self.ctx, self.conn(), &handoff, &pr)?;
        self.learn(item.id);
        self.sync_batch(item.id)?;
        Ok(true)
    }

    // ---- 7. PRs of batches that were given up ------------------------------------

    fn close_given_up(&mut self) -> Result<()> {
        for handoff in super::records::open_handoffs(self.conn())? {
            if handoff.kind != HandoffKind::Batch {
                continue;
            }
            let item = batch_of(self.conn(), &handoff)?;
            if !batch_is_over(item.as_ref()) {
                continue;
            }
            if let Err(err) = self.close_one(&handoff, item.as_ref()) {
                self.warn(format!(
                    "cannot close {}: {err}",
                    handoff.pr_url.as_deref().unwrap_or(handoff.head_branch())
                ));
            }
        }
        Ok(())
    }

    fn close_one(&mut self, handoff: &Handoff, item: Option<&Batch>) -> Result<()> {
        let id = handoff.batch_id.clone().unwrap_or_default();
        let parts: Vec<Handoff> = handoffs_for_batch(self.conn(), &id)?
            .into_iter()
            .filter(|part| part.kind == HandoffKind::Regular)
            .collect();
        // Wait until what replaces the PR exists, so the comment can
        // point to it.
        if parts
            .iter()
            .any(|part| matches!(part.status, HandoffStatus::Recorded | HandoffStatus::Pushed))
        {
            return Ok(());
        }
        let urls: Vec<String> = parts
            .iter()
            .filter(|part| part.status != HandoffStatus::Abandoned)
            .filter_map(|part| part.pr_url.clone())
            .collect();
        let comment = if !urls.is_empty() {
            format!(
                "Closed by `git land split`: the branches of batch {id} were sent as separate pull requests: {}",
                urls.join(", ")
            )
        } else {
            match item.map(|item| self.successor(item)).transpose()?.flatten() {
                Some(next) if next.state == BatchState::Ready => return Ok(()),
                Some(next) => {
                    let url = self
                        .batch_handoff(&next)?
                        .and_then(|handoff| handoff.pr_url);
                    format!(
                        "Superseded by batch {}{}: the branches of batch {id} were assembled again.",
                        next.id,
                        url.map(|url| format!(" ({url})")).unwrap_or_default()
                    )
                }
                None => format!(
                    "Closed by `git land`: batch {id} was given up{}. Its branches are back in the queue and arrive in a later pull request.",
                    item.and_then(|item| item.note.as_deref())
                        .map(|note| format!(" ({note})"))
                        .unwrap_or_default()
                ),
            }
        };
        let mut status = HandoffStatus::Abandoned;
        if handoff.pr_number.is_some() {
            let pr = pr_of(self.conn(), self.github, handoff)?;
            let owner = other_owner(self.conn(), handoff)?;
            match pr.state {
                PrState::Open if owner.is_some() => self.warn(format!(
                    "{} is left open although batch {id} was given up: {} opened it, not git land",
                    pr.url,
                    owner.unwrap_or_default()
                )),
                PrState::Open => {
                    // The branch stays on the remote: the gate blocks
                    // deletes from here, and gh's `--delete-branch` would
                    // also touch the local checkout.
                    self.github.close_pr(pr.number, Some(&comment), false)?;
                    if let Some(url) = &handoff.pr_url {
                        self.report.closed_prs.push(url.clone());
                    }
                }
                PrState::Closed => status = HandoffStatus::Closed,
                PrState::Merged => {
                    status = HandoffStatus::Merged;
                    self.warn(format!(
                        "{} was merged on GitHub although batch {id} had been given up",
                        handoff.pr_url.as_deref().unwrap_or("its PR")
                    ));
                }
            }
        }
        set_status(self.conn(), handoff.id, status, self.now())
    }

    /// The batch that took over the branches of `old` after `retry`: the
    /// one `retry` wrote down, else the next batch that merged one of the
    /// same branches.
    fn successor(&self, old: &Batch) -> Result<Option<Batch>> {
        let alive = |item: &Batch| {
            !item.dry_run
                && matches!(
                    item.state,
                    BatchState::Ready
                        | BatchState::HandedOff
                        | BatchState::GithubFailed
                        | BatchState::Landed
                )
        };
        if let Some(id) = meta_get(self.conn(), &successor_key(old.id))?
            .and_then(|value| value.parse::<i64>().ok())
        {
            if let Some(next) = batch::get(self.conn(), id)?.filter(|item| alive(item)) {
                return Ok(Some(next));
            }
        }
        let branches: HashSet<String> = batch::included(self.conn(), old.id)?
            .into_iter()
            .map(|member| member.branch)
            .collect();
        for item in batch::list(self.conn(), None)? {
            if item.id <= old.id || !alive(&item) {
                continue;
            }
            let shares = batch::included(self.conn(), item.id)?
                .iter()
                .any(|member| branches.contains(&member.branch));
            if shares {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }
}

fn error_key(name: &str) -> String {
    format!("handoff.last_error.{name}")
}

fn unmergeable_key(handoff_id: i64) -> String {
    format!("handoff.unmergeable.{handoff_id}")
}

fn merge_failures_key(handoff_id: i64) -> String {
    format!("handoff.merge_failures.{handoff_id}")
}

/// What became of a green PR that `auto_merge` would merge.
enum Merge {
    Done(Progress),
    /// Left to a person, or to a later step: one line that stays the same
    /// while the cause lasts.
    NotFromHere(String),
    /// The target moved under the batch: it is built again on its own.
    Rebuild,
    /// GitHub said no.
    Refused(GhError),
    /// Nobody knows: no network, a time limit, a rate limit, a server
    /// error. Not counted against the PR.
    NoAnswer(GhError),
}

/// The start of the reason why a regular PR is held back.
const WAITS_FOR_BATCH: &str = "it waits for batch ";

/// The PR of a handoff, for messages.
fn pr_name(handoff: &Handoff) -> String {
    handoff
        .pr_url
        .clone()
        .unwrap_or_else(|| handoff.head_branch().to_string())
}

/// Why the PR of a handoff waits for a person although this tool could
/// merge it, one line; empty when it does not.
fn person_key(handoff_id: i64) -> String {
    format!("handoff.waits_for_person.{handoff_id}")
}

/// What is said about a PR this tool only follows.
fn waits_for_owner(owner: &str) -> String {
    format!("opened by {owner}, not by git land, which never merges, closes or changes it: it waits for them")
}

/// How often this branch was in a batch that was built again on its own
/// because the target had moved, since it last landed or a person decided.
fn rebuilds_key(branch: &str) -> String {
    format!("handoff.rebuilds.{branch}")
}

/// The batch that is to be built again; kept until its branches were
/// assembled, so a crash in between forgets nothing.
const REBUILD_KEY: &str = "handoff.rebuild";

fn no_merge_commits_key(handoff_id: i64) -> String {
    format!("handoff.no_merge_commits.{handoff_id}")
}

/// GitHub's refusals of a merge commit as such: a squash-only repository,
/// or a branch that requires a linear history.
fn refuses_merge_commits(error: &str) -> bool {
    let error = error.to_lowercase();
    [
        "merge commits are not allowed",
        "must not contain merge commits",
        "linear history",
    ]
    .iter()
    .any(|sign| error.contains(sign))
}

fn missing_checks_key(handoff_id: i64) -> String {
    format!("handoff.missing_checks.{handoff_id}")
}

/// GitHub's answers for a handoff as they were stored last.
fn stored_checks(conn: &Connection, handoff: &Handoff) -> Result<Checks> {
    Ok(Checks {
        runs: checks_for(conn, handoff.id)?
            .into_iter()
            .map(|check| CheckRun {
                name: check.job_name,
                workflow: check.workflow,
                event: check.event,
                status: check.result,
                state: check.state,
                link: check.link,
                started_at: check.started_at,
                completed_at: check.completed_at,
            })
            .collect(),
    })
}

/// The expected jobs GitHub has not judged although every check it did
/// report is final and none failed. Empty while anything is still running
/// (the missing ones may simply not be registered yet).
fn missing_checks(
    conn: &Connection,
    handoff: &Handoff,
    expected: &[ExpectedCheck],
) -> Result<Vec<String>> {
    let checks = stored_checks(conn, handoff)?;
    let settled = !checks.runs.is_empty()
        && checks
            .runs
            .iter()
            .all(|check| matches!(check.status, CheckStatus::Success | CheckStatus::Skipped));
    Ok(if settled {
        checks.missing(expected)
    } else {
        Vec::new()
    })
}

fn retry_of_key(new_batch: i64) -> String {
    format!("handoff.retry_of.{new_batch}")
}

fn successor_key(old_batch: i64) -> String {
    format!("handoff.retry_successor.{old_batch}")
}

/// Everything the PR of a ready batch says, from [`batch::details`].
fn batch_pr_input(details: &Details, retry_of: Option<String>) -> BatchPr {
    let item = &details.batch;
    let fired: Fired = item.trigger;
    let trigger = match (fired.kind, retry_of) {
        (_, Some(of_batch)) if !of_batch.is_empty() => Trigger::Retry { of_batch },
        (TriggerKind::Commits, _) => Trigger::Commits {
            count: fired.count,
            limit: fired.limit,
        },
        (TriggerKind::Lines, _) => Trigger::Lines {
            count: fired.count,
            limit: fired.limit,
        },
        (TriggerKind::Time, _) => Trigger::Age {
            hours: fired.count / 3600,
            limit: fired.limit / 3600,
        },
        (TriggerKind::Manual, _) => Trigger::Manual,
    };
    BatchPr {
        batch_id: item.id.to_string(),
        head_branch: item.branch.clone(),
        target_branch: item.target_branch.clone(),
        trigger,
        branches: details
            .branches
            .iter()
            .map(|branch| BatchBranch {
                name: branch.branch.clone(),
                head: branch.commit.clone(),
                commits: branch
                    .commits
                    .iter()
                    .map(|commit| CommitLine {
                        sha: commit.sha.clone(),
                        subject: commit.subject.clone(),
                    })
                    .collect(),
                // Never invent a green: a member without a stored verdict
                // is shown as unknown.
                verdict: branch.own_verdict.unwrap_or(Verdict::Unknown),
            })
            .collect(),
        jobs: details.jobs.iter().map(JobLine::from).collect(),
        not_verified: details
            .not_verified
            .iter()
            .map(|job| UnverifiedJob {
                job: job.name.clone(),
                reason: job.reason.clone(),
                branches: job.branches.clone(),
            })
            .collect(),
        dropped: details
            .dropped
            .iter()
            .map(|member| DroppedBranch {
                name: member.branch.clone(),
                head: member.commit.clone(),
                reason: match (member.outcome, &member.reason) {
                    (MemberOutcome::DroppedConflict, _) => DropReason::Conflict,
                    (MemberOutcome::DroppedLimit, _) => DropReason::BisectLimit,
                    (_, Some(reason)) => DropReason::Other(reason.clone()),
                    (_, None) => DropReason::FailsInCombination { with: Vec::new() },
                },
                detail: match member.outcome {
                    // The reason of a conflict names what it conflicted with.
                    MemberOutcome::DroppedConflict => {
                        member.reason.clone().or_else(|| member.detail.clone())
                    }
                    _ => member.detail.clone(),
                },
            })
            .collect(),
    }
}

// ---- status ----------------------------------------------------------------------

/// The GitHub side of a batch or a branch, for `git land status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrView {
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    /// The handoff's status word: `recorded`, `pushed`, `pr_open`,
    /// `failed`, `merged`, `closed`, `abandoned`, `superseded`; `waiting`
    /// for a ready batch that could not be sent yet.
    pub handoff: String,
    /// The same for people: `checks running`, `green, waiting for a merge`,
    /// `failed: test`, ...
    pub github: String,
    /// Why the last attempt to send it failed, if it did.
    pub last_error: Option<String>,
}

/// `expected` are the checks the step waits for on this PR (see
/// [`expected_checks`]): the text for an open PR comes from the same
/// [`Checks::rollup_expecting`] the step decides with, on the checks it
/// stored last.
fn pr_view(conn: &Connection, handoff: &Handoff, expected: &[ExpectedCheck]) -> Result<PrView> {
    let github = match handoff.status {
        HandoffStatus::Recorded | HandoffStatus::Pushed => "being sent".to_string(),
        HandoffStatus::PrOpen => {
            let checks = stored_checks(conn, handoff)?;
            let pending = checks
                .runs
                .iter()
                .any(|run| run.status == CheckStatus::Pending);
            let missing =
                meta_get(conn, &missing_checks_key(handoff.id))?.filter(|text| !text.is_empty());
            let person = meta_get(conn, &person_key(handoff.id))?.filter(|text| !text.is_empty());
            if let Some(person) = person {
                person
            } else if let Some(missing) = missing {
                format!("green but expected checks missing: {missing}; waiting for a person")
            } else if checks.runs.is_empty() {
                "waiting for checks".to_string()
            } else {
                match checks.rollup_expecting(expected) {
                    Rollup::Failure => "checks failing".to_string(),
                    Rollup::Pending if pending => "checks running".to_string(),
                    // Nothing is running, yet the step keeps waiting: a
                    // job of the local run has not shown up on GitHub.
                    Rollup::Pending => format!(
                        "checks running (not judged yet: {})",
                        checks.missing(expected).join(", ")
                    ),
                    Rollup::Success => "green, waiting for a merge".to_string(),
                    Rollup::NothingRan => "no checks ran".to_string(),
                }
            }
        }
        HandoffStatus::Failed => {
            let failed: Vec<String> = checks_for(conn, handoff.id)?
                .into_iter()
                .filter(|check| {
                    matches!(check.result, CheckStatus::Failure | CheckStatus::Cancelled)
                })
                .map(|check| check.job_name)
                .collect();
            let unmergeable =
                meta_get(conn, &unmergeable_key(handoff.id))?.filter(|text| !text.is_empty());
            if let Some(cause) = unmergeable {
                format!("cannot be merged: {cause}")
            } else if failed.is_empty() {
                "failed".to_string()
            } else {
                format!("failed: {}", failed.join(", "))
            }
        }
        HandoffStatus::Merged => "merged".to_string(),
        HandoffStatus::Closed => "closed without a merge".to_string(),
        HandoffStatus::Abandoned => "given up".to_string(),
        HandoffStatus::Superseded => "superseded".to_string(),
    };
    let github = match other_owner(conn, handoff)? {
        Some(owner)
            if matches!(
                handoff.status,
                HandoffStatus::PrOpen | HandoffStatus::Failed
            ) =>
        {
            format!("{github}; {}", waits_for_owner(&owner))
        }
        _ => github,
    };
    let last_error = meta_get(conn, &error_key(handoff.head_branch()))?
        .filter(|text| !text.is_empty() && handoff.status.allows_push());
    Ok(PrView {
        pr_number: handoff.pr_number,
        pr_url: handoff.pr_url.clone(),
        handoff: handoff.status.to_string(),
        github,
        last_error,
    })
}

/// The PR of a batch and what GitHub says, `None` when the batch was never
/// recorded for a handoff.
pub fn batch_pr_view(conn: &Connection, item: &Batch) -> Result<Option<PrView>> {
    let handoff = handoffs_for_batch(conn, &item.id.to_string())?
        .into_iter()
        .rfind(|handoff| {
            handoff.kind == HandoffKind::Batch && handoff.head_branch() == item.branch
        });
    let expected = expected_checks(item.result.as_ref().map_or(&[][..], |result| &result.jobs));
    if handoff.is_none() && item.state == BatchState::Ready {
        // Nothing was sent yet; if that has a reason it is said.
        return Ok(meta_get(conn, &error_key(&item.branch))?
            .filter(|text| !text.is_empty())
            .map(|error| PrView {
                pr_number: None,
                pr_url: None,
                handoff: "waiting".to_string(),
                github: "not sent".to_string(),
                last_error: Some(error),
            }));
    }
    handoff
        .map(|handoff| pr_view(conn, &handoff, &expected))
        .transpose()
}

/// The PR of a queue entry's commit and what GitHub says, `None` when
/// that commit was never recorded for a regular handoff.
pub fn entry_pr_view(ctx: &Context, conn: &Connection, entry: &Entry) -> Result<Option<PrView>> {
    let handoff = find_handoff(
        conn,
        &ctx.config.target.remote,
        &entry.branch,
        &entry.commit,
    )?
    .filter(|handoff| handoff.kind == HandoffKind::Regular);
    if let Some(handoff) = handoff {
        return pr_view(conn, &handoff, &expected_checks(&entry.jobs)).map(Some);
    }
    // No handoff for this commit, but a PR of the branch for an earlier
    // one may still be open: it is not dropped from sight.
    let earlier = handoffs_with_status(
        conn,
        &[
            HandoffStatus::PrOpen,
            HandoffStatus::Failed,
            HandoffStatus::Superseded,
        ],
    )?
    .into_iter()
    .rfind(|handoff| {
        handoff.kind == HandoffKind::Regular
            && handoff.remote == ctx.config.target.remote
            && handoff.head_branch() == entry.branch
            && handoff.pr_number.is_some()
    });
    let Some(earlier) = earlier else {
        return Ok(None);
    };
    // The step does not follow that PR, so it waits for nothing on it.
    let mut view = pr_view(conn, &earlier, &[])?;
    view.github = format!(
        "for the earlier commit {}: {}",
        short(&earlier.sha),
        view.github
    );
    Ok(Some(view))
}

// ---- retry and split -------------------------------------------------------------

/// True for a handoff whose PR exists (or existed): it is followed, never
/// submitted again.
fn has_pr(handoff: &Handoff) -> bool {
    handoff.pr_number.is_some()
        && matches!(
            handoff.status,
            HandoffStatus::PrOpen
                | HandoffStatus::Merged
                | HandoffStatus::Failed
                | HandoffStatus::Closed
        )
}

/// Read a batch id as people write it: `7`, `#7`, `batch-7`,
/// `land/batch-7`.
fn parse_batch_id(ctx: &Context, text: &str) -> Result<i64> {
    let prefix = ctx.config.handoff.batch_branch_prefix.as_str();
    let digits = text.trim();
    let digits = digits.strip_prefix(prefix).unwrap_or(digits);
    let digits = digits.strip_prefix("batch-").unwrap_or(digits);
    let digits = digits.strip_prefix('#').unwrap_or(digits);
    digits
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            Error::other(format!(
                "`{text}` is not a batch id; use the number `git land status` shows"
            ))
        })
}

/// The batch `retry` and `split` act on: one that is on its way to GitHub
/// or was turned down there. `github-failed` is the usual case; a
/// `handed-off` batch is pulled back by the person's decision (its PR
/// does not merge, or nobody wants to wait for it), and so is a `ready`
/// one that could not be sent.
fn decidable_batch(ctx: &Context, conn: &Connection, text: &str, command: &str) -> Result<Batch> {
    let id = parse_batch_id(ctx, text)?;
    let Some(item) = batch::get(conn, id)? else {
        return Err(Error::other(format!(
            "there is no batch {id}; `git land status` lists the batches"
        )));
    };
    let hint = match item.state {
        BatchState::GithubFailed | BatchState::HandedOff | BatchState::Ready => return Ok(item),
        BatchState::Landed => "it has landed".to_string(),
        BatchState::Assembling => "it is being assembled right now".to_string(),
        BatchState::DryRun => "it is the record of a dry run".to_string(),
        BatchState::Discarded | BatchState::FailedLocal => item
            .note
            .clone()
            .unwrap_or_else(|| "it was given up".to_string()),
    };
    Err(Error::other(format!(
        "batch {id} is {}: {hint}. `git land {command}` is for a batch that is ready, handed off or failed on GitHub",
        item.state
    )))
}

/// Before `retry` or `split` of a batch GitHub has not turned down: its
/// members leave the batch and wait, held, for what the command does
/// next, exactly as after a failure on GitHub. A `handed-off` batch
/// becomes `github-failed`; a `ready` one stays as it is (the command
/// discards it). Called under the state lock.
fn pull_back(ctx: &Context, queue: &Queue, item: &Batch, command: &str) -> Result<()> {
    if !matches!(item.state, BatchState::HandedOff | BatchState::Ready) {
        return Ok(());
    }
    let conn = queue.conn();
    let what = format!(
        "{}was pulled back by `git land {command}`",
        batch_hold_prefix(item.id)
    );
    let members = batch::included(conn, item.id)?;
    queue.atomic(|| {
        if item.state == BatchState::HandedOff {
            batch::set_state(
                conn,
                item.id,
                BatchState::GithubFailed,
                Some(&what),
                ctx.clock.now(),
            )?;
        }
        for member in &members {
            let ours = queue.get(&member.branch)?.is_some_and(|entry| {
                entry.state == State::Batched && entry.batch_id == Some(item.id)
            });
            if ours {
                let _ = queue.return_to_green(&member.branch, &member.commit, true, Some(&what))?;
            }
        }
        Ok(())
    })
}

fn no_state(command: &str) -> Error {
    Error::other(format!(
        "there are no batches in this repository yet; nothing to {command}"
    ))
}

/// What [`retry`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetryReport {
    /// The batch that was given up.
    pub old_batch: i64,
    /// Its PR turned out to be merged: the batch has landed, and nothing
    /// was given up or assembled.
    pub already_merged: bool,
    /// Members whose hold was released: back in the pool.
    pub released: Vec<String>,
    /// The batch that replaces it, when one could be assembled.
    pub new_batch: Option<Batch>,
    /// How the new assembly ended, one line.
    pub assembly: String,
    /// The step that sent the new batch and closed the old PR.
    pub step: StepReport,
}

/// `git land retry <batch>`: give up a batch that failed on GitHub and
/// assemble its branches again.
///
/// 0. GitHub is asked whether the PR was merged meanwhile. If so the batch
///    lands and nothing else happens.
/// 1. The old batch becomes `discarded`, the holds of its members are
///    released (they are back in the pool) and its local integration
///    branch is removed.
/// 2. Branches that moved are queued again by the normal rules and
///    checked now, so a fix that was committed is part of the new batch.
/// 3. A new batch is assembled like `git land go` does it: a fresh merge
///    on the current target, a fresh final local run. It gets a new id and
///    a new integration branch.
/// 4. One [`step`] sends the new batch and closes the old PR with a
///    comment that points to the new one. The old handoff is `abandoned`.
///    The old branch stays on the remote (the gate blocks deletes from
///    here).
///
/// When no new batch comes out of step 3 the branches simply stay in the
/// pool for the next trigger, and the old PR is closed all the same.
pub fn retry(ctx: &Context, batch_arg: &str) -> Result<RetryReport> {
    if !ctx.state().db_path().is_file() {
        return Err(no_state("retry"));
    }
    let lock = command_lock(ctx)?;
    let queue = Queue::open(ctx)?;
    let conn = queue.conn();
    let old = decidable_batch(ctx, conn, batch_arg, "retry")?;
    let members = batch::included(conn, old.id)?;
    let github = GitHub::new(ctx);
    let mut warnings = Vec::new();

    let mut first = Stepper::new(ctx, &github)?;
    match first.merged_meanwhile(&old) {
        Ok(true) => {
            return Ok(RetryReport {
                old_batch: old.id,
                already_merged: true,
                released: Vec::new(),
                new_batch: None,
                assembly: "nothing to assemble".to_string(),
                step: first.report,
            })
        }
        Ok(false) => {}
        // Harmless here: branches that have landed drop out of the new
        // assembly by themselves.
        Err(err) => warnings.push(one_line(&format!(
            "cannot ask GitHub whether batch {} was merged meanwhile: {err}",
            old.id
        ))),
    }

    // A person decided: counting starts again.
    for member in &members {
        meta_set(conn, &rebuilds_key(&member.branch), "")?;
    }
    let released = give_up(
        ctx,
        &queue,
        &old,
        &members,
        "given up by `git land retry`; its branches were assembled again",
    )?;
    let queued = !queue.list(Some(State::Queued))?.is_empty();
    if let Some(warning) = batch::delete_integration_branch(ctx, &old) {
        warnings.push(warning);
    }
    // "After a fix": what was committed since is checked before the pool
    // is merged again.
    if queued {
        match crate::worker::run_pending(ctx, &crate::worker::Limits::default()) {
            Ok(summary) => warnings.extend(summary.warnings),
            Err(err) => warnings.push(format!("checking the queued branches failed: {err}")),
        }
    }
    let (assembly, new_batch) =
        assemble_again(ctx, conn, &old, &members, &crate::engine::check_commit)?.unwrap_or_else(
            || {
                (
                    "none now: another git-land process is assembling a batch".to_string(),
                    None,
                )
            },
        );
    let mut step = Stepper::new(ctx, &github)?.run()?;
    drop(lock);
    warnings.append(&mut step.warnings);
    step.warnings = warnings;
    Ok(RetryReport {
        old_batch: old.id,
        already_merged: false,
        released,
        new_batch,
        assembly,
        step,
    })
}

/// What [`split`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SplitReport {
    pub batch: i64,
    /// Its PR turned out to be merged: the batch has landed, and nothing
    /// was split.
    pub already_merged: bool,
    /// Members recorded for a regular PR of their own.
    pub sent: Vec<String>,
    /// Members that were not sent, with the reason (moved on, no longer
    /// held, ...).
    pub skipped: Vec<Held>,
    /// The step that pushed them, opened their PRs and closed the batch PR.
    pub step: StepReport,
}

/// `git land split <batch>`: give up a batch that failed on GitHub and
/// send each of its branches as a regular PR.
///
/// Every member that still waits for the decision (held by this batch, at
/// the commit that was merged, its branch unmoved) is recorded for a
/// handoff at exactly that commit and becomes `regular`; the batch becomes
/// `discarded`. One [`step`] then pushes the branches, opens their PRs
/// (reason: split from the batch) and closes the batch PR with a comment
/// that lists them. Members that have moved on are left to the queue.
pub fn split(ctx: &Context, batch_arg: &str) -> Result<SplitReport> {
    if !ctx.state().db_path().is_file() {
        return Err(no_state("split"));
    }
    let lock = command_lock(ctx)?;
    let github = GitHub::new(ctx);
    let mut stepper = Stepper::new(ctx, &github)?;
    let old = decidable_batch(ctx, stepper.conn(), batch_arg, "split")?;
    // Pushing branches that have landed would start runs for nothing, and
    // GitHub opens no PR without a commit in it. When GitHub cannot be
    // asked nothing could be sent either.
    let merged = stepper.merged_meanwhile(&old).map_err(|err| {
        Error::other(format!(
            "cannot ask GitHub whether batch {} was merged meanwhile, so nothing was changed: {err}",
            old.id
        ))
    })?;
    if merged {
        return Ok(SplitReport {
            batch: old.id,
            already_merged: true,
            sent: Vec::new(),
            skipped: Vec::new(),
            step: stepper.report,
        });
    }
    let members = batch::included(stepper.conn(), old.id)?;
    let mut sent = Vec::new();
    let mut skipped = Vec::new();
    {
        let _state = ctx.lock()?;
        pull_back(ctx, &stepper.queue, &old, "split")?;
        stepper.queue.requeue_stale(&stepper.git)?;
        for member in &members {
            meta_set(stepper.conn(), &rebuilds_key(&member.branch), "")?;
            let skip = |reason: String| Held {
                branch: member.branch.clone(),
                reason,
            };
            let Some(entry) = stepper.queue.get(&member.branch)? else {
                skipped.push(skip("it is not in the queue any more".to_string()));
                continue;
            };
            if entry.commit != member.commit {
                skipped.push(skip(format!(
                    "it moved to {} and is {} now; the queue handles it",
                    entry.short_commit(),
                    entry.state
                )));
                continue;
            }
            let tip = stepper.tip(&entry.branch);
            let cleared = match may_hand_off(
                ctx,
                Subject::Branch {
                    entry: &entry,
                    path: BranchPath::Split { batch_id: old.id },
                    tip: tip.as_deref(),
                },
            ) {
                Ok(cleared) => cleared,
                Err(refusal) => {
                    skipped.push(skip(refusal.reason));
                    continue;
                }
            };
            if stepper.record_regular(&entry, &cleared)? {
                sent.push(entry.branch.clone());
            } else {
                skipped.push(skip(
                    "its commit was already sent once and that PR is over".to_string(),
                ));
            }
        }
        let note = format!(
            "split by `git land split`: {}",
            if sent.is_empty() {
                "no branch was left to send".to_string()
            } else {
                format!("sent as regular PRs: {}", sent.join(", "))
            }
        );
        batch::set_state(
            stepper.conn(),
            old.id,
            BatchState::Discarded,
            Some(&note),
            ctx.clock.now(),
        )?;
    }
    // Holds set while recording belong in the command's own lists.
    stepper.report.held.clear();
    if let Some(warning) = batch::delete_integration_branch(ctx, &old) {
        stepper.warn(warning);
    }
    let step = stepper.run()?;
    drop(lock);
    Ok(SplitReport {
        batch: old.id,
        already_merged: false,
        sent,
        skipped,
        step,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use crate::config::Config;
    use crate::repo::Repo;
    use std::path::PathBuf;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn ctx() -> Context {
        Context {
            repo: Repo {
                worktree_root: PathBuf::from("/nowhere"),
                common_dir: PathBuf::from("/nowhere/.git"),
                state_dir: PathBuf::from("/nowhere/.git/land"),
            },
            config: Config::default(),
            clock: Clock::fixed(1_000_000),
        }
    }

    fn job(name: &str, verdict: Verdict, reason: Option<&str>) -> JobResult {
        JobResult {
            job_id: format!("ci.yml/{name}"),
            name: name.to_string(),
            verdict,
            reason: reason.map(str::to_string),
            failed_step: None,
            duration_ms: 1,
        }
    }

    fn entry(state: State, verdict: Option<Verdict>) -> Entry {
        Entry {
            id: 1,
            branch: "agent/x".to_string(),
            commit: SHA.to_string(),
            state,
            verdict,
            reason: None,
            jobs: match verdict {
                Some(Verdict::Green) => vec![job("test", Verdict::Green, None)],
                Some(Verdict::Red) => {
                    vec![job("test", Verdict::Red, Some("step-failed: exit code 1"))]
                }
                Some(Verdict::Unknown) => vec![
                    job("test", Verdict::Green, None),
                    job(
                        "mac",
                        Verdict::Unknown,
                        Some("unsupported-runner: macos-latest cannot run locally"),
                    ),
                ],
                None => Vec::new(),
            },
            failing_job: None,
            failing_step: None,
            log_path: None,
            tree: None,
            held: false,
            hold_reason: None,
            batch_id: None,
            added_at: 0,
            queued_at: 0,
            state_changed_at: 0,
            green_at: None,
            green_seq: None,
            attempts: 1,
            claim_no: 1,
            worker_pid: None,
            worker_token: None,
            check_started_at: None,
        }
    }

    fn clears(entry: &Entry, path: BranchPath) -> bool {
        may_hand_off(
            &ctx(),
            Subject::Branch {
                entry,
                path,
                tip: Some(SHA),
            },
        )
        .is_ok()
    }

    /// The fourth path: a green entry travels alone only with the record
    /// of an unjudgeable merge of exactly this commit with exactly the
    /// current target. Every single deviation is refused.
    #[test]
    fn a_green_branch_is_cleared_only_with_the_record_of_its_unjudgeable_merge() {
        const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        const OTHER: &str = "cccccccccccccccccccccccccccccccccccccccc";
        let record = MergeRecord {
            batch_id: 3,
            state: BatchState::FailedLocal,
            outcome: Some(batch::Outcome::MergeUnknown),
            dry_run: false,
            member_commit: Some(SHA),
            base: Some(BASE),
            target_tip: Some(BASE),
        };
        let green = entry(State::Green, Some(Verdict::Green));
        assert!(clears(&green, BranchPath::MergeUnknown(record)));
        // A green entry has no other way out.
        for path in [
            BranchPath::Unknown,
            BranchPath::Split { batch_id: 3 },
            BranchPath::Resume,
        ] {
            assert!(!clears(&green, path), "{path:?}");
        }

        let wrong = [
            MergeRecord {
                outcome: Some(batch::Outcome::Unknown),
                ..record
            },
            MergeRecord {
                outcome: Some(batch::Outcome::TargetRed),
                ..record
            },
            MergeRecord {
                outcome: None,
                ..record
            },
            MergeRecord {
                state: BatchState::DryRun,
                ..record
            },
            MergeRecord {
                state: BatchState::Ready,
                ..record
            },
            MergeRecord {
                dry_run: true,
                ..record
            },
            MergeRecord {
                member_commit: Some(OTHER),
                ..record
            },
            MergeRecord {
                member_commit: None,
                ..record
            },
            MergeRecord {
                target_tip: Some(OTHER),
                ..record
            },
            MergeRecord {
                target_tip: None,
                ..record
            },
            MergeRecord {
                base: None,
                target_tip: None,
                ..record
            },
        ];
        for record in wrong {
            assert!(
                !clears(&green, BranchPath::MergeUnknown(record)),
                "{record:?}"
            );
        }

        // Only a green, unheld entry with a green verdict.
        for state in State::ALL {
            for verdict in [
                None,
                Some(Verdict::Green),
                Some(Verdict::Red),
                Some(Verdict::Unknown),
            ] {
                for held in [false, true] {
                    let mut entry = entry(state, verdict);
                    entry.held = held;
                    let expected =
                        state == State::Green && verdict == Some(Verdict::Green) && !held;
                    assert_eq!(
                        clears(&entry, BranchPath::MergeUnknown(record)),
                        expected,
                        "{state} {verdict:?} held={held}"
                    );
                }
            }
        }

        // With the switch on, the merge goes out as a batch instead.
        let mut ctx = ctx();
        ctx.config.batch.unknown_joins_batch = true;
        assert!(may_hand_off(
            &ctx,
            Subject::Branch {
                entry: &green,
                path: BranchPath::MergeUnknown(record),
                tip: Some(SHA),
            },
        )
        .is_err());
    }

    /// Every state, every verdict, every path: only the three documented
    /// combinations are cleared, and red and conflict never are.
    #[test]
    fn only_unknown_split_and_resumed_branches_are_cleared() {
        let verdicts = [
            None,
            Some(Verdict::Green),
            Some(Verdict::Red),
            Some(Verdict::Unknown),
        ];
        let paths = [
            BranchPath::Unknown,
            BranchPath::Split { batch_id: 7 },
            BranchPath::Resume,
        ];
        let mut cleared = Vec::new();
        for state in State::ALL {
            for verdict in verdicts {
                for held in [false, true] {
                    for path in paths {
                        let mut entry = entry(state, verdict);
                        if held {
                            entry.held = true;
                            entry.batch_id = Some(7);
                            entry.hold_reason = Some("batch 7 failed on GitHub: test".to_string());
                        }
                        if clears(&entry, path) {
                            cleared.push((state, verdict, held, path));
                        }
                    }
                }
            }
        }
        let green = Some(Verdict::Green);
        let unknown = Some(Verdict::Unknown);
        let split = BranchPath::Split { batch_id: 7 };
        assert_eq!(
            cleared,
            vec![
                (State::Green, green, true, split),
                (State::Unknown, unknown, false, BranchPath::Unknown),
                (State::Unknown, unknown, true, split),
                (State::Regular, green, false, BranchPath::Resume),
                (State::Regular, green, true, BranchPath::Resume),
                (State::Regular, unknown, false, BranchPath::Resume),
                (State::Regular, unknown, true, BranchPath::Resume),
            ]
        );
        for (state, verdict, _, _) in &cleared {
            assert!(!matches!(state, State::Red | State::Conflict));
            assert_ne!(*verdict, Some(Verdict::Red));
            assert!(verdict.is_some());
        }
    }

    #[test]
    fn a_red_job_or_a_moved_branch_is_never_cleared() {
        // Red in combination: the state is red, the own verdict green.
        let mut combined = entry(State::Red, Some(Verdict::Green));
        combined.held = true;
        combined.batch_id = Some(7);
        combined.hold_reason = Some("batch 7 failed on GitHub".to_string());
        for path in [
            BranchPath::Unknown,
            BranchPath::Split { batch_id: 7 },
            BranchPath::Resume,
        ] {
            assert!(!clears(&combined, path));
            assert!(!clears(&entry(State::Conflict, Some(Verdict::Green)), path));
        }

        // A red job in the list, whatever the verdict says.
        let mut odd = entry(State::Unknown, Some(Verdict::Unknown));
        odd.jobs
            .push(job("lint", Verdict::Red, Some("step-failed: exit code 1")));
        assert!(!clears(&odd, BranchPath::Unknown));

        // The branch is somewhere else, or gone.
        let unknown = entry(State::Unknown, Some(Verdict::Unknown));
        assert!(clears(&unknown, BranchPath::Unknown));
        for tip in [None, Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")] {
            let refusal = may_hand_off(
                &ctx(),
                Subject::Branch {
                    entry: &unknown,
                    path: BranchPath::Unknown,
                    tip,
                },
            )
            .unwrap_err();
            assert!(refusal.reason.contains("the check was for"), "{refusal:?}");
        }

        // Another batch's hold is not this split's.
        let mut other = entry(State::Green, Some(Verdict::Green));
        other.held = true;
        other.batch_id = Some(8);
        other.hold_reason = Some("batch 8 failed on GitHub".to_string());
        assert!(!clears(&other, BranchPath::Split { batch_id: 7 }));

        // The target and the tool's own branches are not agent branches.
        for name in ["develop", "land/batch-3"] {
            let mut special = entry(State::Unknown, Some(Verdict::Unknown));
            special.branch = name.to_string();
            assert!(!clears(&special, BranchPath::Unknown), "{name}");
        }
    }

    #[test]
    fn a_cleared_branch_is_handed_off_under_its_own_name_at_its_commit() {
        let unknown = entry(State::Unknown, Some(Verdict::Unknown));
        let cleared = may_hand_off(
            &ctx(),
            Subject::Branch {
                entry: &unknown,
                path: BranchPath::Unknown,
                tip: Some(SHA),
            },
        )
        .unwrap();
        assert_eq!(
            cleared.handoff(),
            &NewHandoff::regular("origin", "agent/x", SHA, "develop")
        );
    }

    #[test]
    fn unknown_entries_are_sorted_into_send_wait_recheck_and_hold() {
        let mut ctx = ctx();
        let plain = entry(State::Unknown, Some(Verdict::Unknown));
        assert_eq!(plan_unknown(&ctx, &plain, 0), UnknownPlan::Send);

        let mut held = plain.clone();
        held.held = true;
        assert_eq!(plan_unknown(&ctx, &held, 0), UnknownPlan::Held);

        // Docker was down: the machine, not the branch.
        let mut infra = plain.clone();
        infra.jobs = vec![
            job("lint", Verdict::Green, None),
            job(
                "test",
                Verdict::Unknown,
                Some("infra-docker-unavailable: cannot connect to the Docker daemon"),
            ),
        ];
        infra.state_changed_at = ctx.clock.now() - 10;
        assert_eq!(
            plan_unknown(&ctx, &infra, 0),
            UnknownPlan::Recheck { due: false }
        );
        infra.state_changed_at = ctx.clock.now() - INFRA_RECHECK_AFTER_SECONDS;
        assert_eq!(
            plan_unknown(&ctx, &infra, 0),
            UnknownPlan::Recheck { due: true }
        );
        assert!(matches!(
            plan_unknown(&ctx, &infra, INFRA_RECHECKS),
            UnknownPlan::HoldInfra(reason) if reason.contains("Docker")
        ));

        // A check that never ran has no jobs at all.
        let mut never = entry(State::Unknown, None);
        never.verdict = Some(Verdict::Unknown);
        never.reason = Some("docker is not running (gave up after 3 attempts)".to_string());
        assert!(matches!(
            plan_unknown(&ctx, &never, INFRA_RECHECKS),
            UnknownPlan::HoldInfra(reason) if reason.contains("gave up")
        ));

        // With the switch, an eligible unknown waits for the batch; one
        // without a single green job still goes alone.
        ctx.config.batch.unknown_joins_batch = true;
        assert_eq!(plan_unknown(&ctx, &plain, 0), UnknownPlan::WaitsForBatch);
        let mut nothing_green = plain.clone();
        nothing_green.jobs.remove(0);
        assert_eq!(plan_unknown(&ctx, &nothing_green, 0), UnknownPlan::Send);
    }

    #[test]
    fn batch_ids_are_read_as_people_write_them() {
        let ctx = ctx();
        for text in ["7", " 7 ", "#7", "batch-7", "land/batch-7"] {
            assert_eq!(parse_batch_id(&ctx, text).unwrap(), 7, "{text}");
        }
        for text in ["", "seven", "0", "-3", "7x"] {
            let err = parse_batch_id(&ctx, text).unwrap_err().to_string();
            assert!(err.contains("is not a batch id"), "{err}");
        }
    }

    #[test]
    fn open_work_counts_only_what_a_step_can_move() {
        let none = OpenWork::default();
        assert!(!none.any() && !none.actionable() && !none.needs_github());
        let resting = OpenWork {
            rechecks_waiting: 1,
            ..none
        };
        assert!(resting.any() && !resting.actionable());
        let local = OpenWork {
            rechecks_due: 1,
            ..none
        };
        assert!(local.actionable() && !local.needs_github());
        let waiting = OpenWork { waiting: 1, ..none };
        assert!(waiting.needs_github());
    }
}
