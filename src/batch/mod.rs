//! Batch assembly and triggers — owned by **plan 04**.
//!
//! Green branches collect in the pool. When a trigger fires the pool is
//! merged locally into one integration branch, checked once more and
//! marked ready for the handoff (plan 05). Nothing is pushed here.
//!
//! # For plans 05 and 06
//!
//! ```ignore
//! let conn = ctx.open_db()?;                        // or queue.conn()
//! for batch in batch::ready(&conn)? {               // state `ready`, never a dry run
//!     let details = batch::details(ctx, &conn, batch.id)?;   // everything the PR body says
//!     // push `batch.branch` at `batch.head_commit`, open the PR, then:
//!     batch::set_state(&conn, batch.id, BatchState::HandedOff, None, ctx.clock.now())?;
//! }
//! batch::on_pool_changed(ctx)?;   // evaluate the triggers (plan 06: also on a timer)
//! batch::recover(ctx)?;           // on daemon start
//! ```
//!
//! - [`BatchState::can_transition`] is the batch state machine; [`set_state`]
//!   is the only way to move a batch once it has left `assembling`. It moves
//!   the batch only: the queue entries of the members are moved by the
//!   caller ([`crate::queue::Queue::set_landed`],
//!   [`crate::queue::Queue::return_to_green`]), in the same
//!   [`crate::queue::Queue::atomic`].
//! - While a batch is `ready`, `handed-off` or `github-failed` its members
//!   are `batched` in the queue with `batch_id` set.
//! - [`joins_batch`] says whether an entry is a candidate for a batch. With
//!   `batch.unknown_joins_batch` that includes some unknown entries: plan
//!   05 must leave those to the batch instead of sending them the regular
//!   way.
//! - Call [`release_limit_holds`] after a batch reached `landed` or
//!   `discarded` if the held branches should come back at once
//!   ([`on_pool_changed`] also does it).
//!
//! # The pool
//!
//! Every entry that is `green` and not held, ordered by when it turned
//! green ([`crate::queue::Queue::pool`]). With `batch.unknown_joins_batch`,
//! unknown entries that are [eligible](unknown_is_eligible) are pooled as
//! well, at the time they got their verdict.
//!
//! # Triggers
//!
//! All are live at once; a trigger set to 0 is off; an empty pool never
//! closes a batch. Evaluation never fetches: the pool is compared with the
//! remote-tracking ref `refs/remotes/<target.remote>/<target.branch>` as it
//! is, or with the local target branch when that ref does not exist.
//!
//! | Trigger | Fires when | Counts |
//! |---|---|---|
//! | commits | count >= `batch.max_commits` | unique commits reachable from any pooled commit and not from the target (`git rev-list --count <pool> --not <target>`): shared ancestry of stacked branches counts once, merge commits count |
//! | lines | count >= `batch.max_lines` | per pooled branch, added plus deleted lines of `git diff --numstat -M <target>...<commit>` (against the merge base, what a PR of the branch would show), summed over the pool; binary files count 0; a branch stacked on another pooled branch counts the shared lines again |
//! | time | age >= `batch.max_age_hours` | now minus the turned-green time of the oldest pooled entry |
//! | manual | `git land go` | closes the batch whatever the thresholds say |
//!
//! When several thresholds are reached at the same evaluation the batch is
//! recorded with the first of **commits, lines, time**.
//!
//! After an assembly that ended without a batch (final run unknown, target
//! red, ...) the automatic triggers leave the pool alone until the pool or
//! the target changes, or [`RETRY_AFTER_FAILURE_SECONDS`] have passed, so a
//! pool that cannot be batched is not assembled again on every `add`.
//! `git land go` is not held back by this.
//!
//! # Assembly
//!
//! 1. Fetch the target branch (only its remote-tracking ref moves; no
//!    `FETCH_HEAD`). Without a remote of that name, or when the fetch
//!    fails or takes longer than [`crate::git::ENV_NETWORK_TIMEOUT`], what is known locally is used and the batch says so in
//!    [`Batch::warnings`].
//! 2. Under the state lock: sweep for moved branches
//!    ([`crate::queue::Queue::requeue_stale`]) and read the pool.
//! 3. In a scratch checkout ([`crate::worktree::Scratch`]) at the target
//!    commit, merge the pooled **commits** (never the branch names) in
//!    pool order, each with `git merge --no-ff` and the message
//!    `Merge branch '<branch>' (<short sha>) into <integration branch>`.
//!    Author, committer and dates are fixed (the batch's creation time
//!    from the clock), so the same combination always gives the same
//!    commits.
//!    - A merge that conflicts is aborted and the branch is dropped
//!      (`conflict`, held and reported like red), when what it conflicts
//!      with is the target or lands with this batch. A branch that
//!      conflicted after a culprit was merged is tried again without the
//!      culprit; when no batch comes out of the assembly it stays in the
//!      pool.
//!    - A commit already contained in the target has nothing to merge: the
//!      entry is marked `landed` (through this batch, the queue has no
//!      direct step) and is not a member.
//!    - A commit already contained in what was merged before it (a branch
//!      stacked on an earlier member) is a member without a merge commit.
//! 4. The final run: the checker on the merged head.
//!
//! | Final run | What happens |
//! |---|---|
//! | green | the integration branch `refs/heads/<prefix><id>` is created, the batch is `ready`, the members are `batched` (one transaction) |
//! | red | bisect |
//! | unknown | run again without any cache; still unknown: no integration branch, batch `failed-local`, pool unchanged |
//!
//! Facts found on the way are stored however the assembly ends: conflicts
//! with the target, culprits and branches already in the target. Only becoming `batched`
//! depends on a ready batch.
//!
//! If a member moved or left the pool while the batch was assembled, the
//! batch is not stored: the assembly starts over with the pool as it is
//! then (results by tree are kept, so nothing is checked twice), at most
//! three times.
//!
//! # Bisect
//!
//! A red final run on the members `m1..mn` (pool order) searches the
//! shortest red prefix by halving: check the first half; green → the
//! trouble needs something from the second half, grow the prefix into it;
//! red → look inside the first half. It ends with a green prefix
//! `m1..mk-1` and a red `m1..mk`: `mk`, the branch whose addition turns
//! the run red, is the culprit. Before it is blamed:
//!
//! - when no prefix was green (`k = 1`), the target alone is checked: red
//!   means the target itself is broken, nobody is blamed, pool unchanged;
//! - the red run on `m1..mk` is repeated without any cache; green this
//!   time means flaky: nobody is blamed, pool unchanged.
//!
//! The culprit becomes `red` with the reason "fails in combination with
//! `m1, ..., mk-1`" (or "... with the new target alone" for `k = 1`) and
//! the jobs of the red run. The rest is merged and checked again, and
//! bisected again if still red (several culprits). An unknown run anywhere
//! in a bisect ends it without blame, like an unknown final run.
//!
//! The same merged tree is never checked twice in one assembly, and the
//! engine caches by tree across assemblies.
//!
//! `batch.max_bisect_rounds` limits the checker runs after the first final
//! run (bisect steps, the target, confirmations, re-merges). At the limit
//! the largest combination that was verified green becomes the batch and
//! the remaining candidates stay green but **held** until that batch has
//! landed or was given up ([`release_limit_holds`]); re-adding a branch at
//! a new commit releases it as well. Without any green combination there
//! is no batch and nothing is held.
//!
//! # `batch.unknown_joins_batch`
//!
//! Off (default): an unknown entry is never pooled. On: an unknown entry
//! is pooled when no job is red, at least one job is green and every
//! unknown job has a reason that is about the job and repeats (unsupported
//! runner, missing secret, skip list, ...), never infrastructure or a
//! timeout ([`unknown_is_eligible`]). In a run on a merge, a job counts as
//! *already known as unknown* when it is unknown on **any** unknown member
//! of that merge (the merge inherits what made it unjudgeable): it does
//! not count against the run if it is unknown there too, for such a
//! reason, and is listed in [`Batch::not_verified`]. A job that was green
//! on every member and is unknown in the run counts as unknown, a red job
//! always counts, and a run without a single green job is unknown.
//!
//! # Locking
//!
//! One assembly at a time per repository: an advisory lock on
//! `<state-dir>/batch.lock`, held from before the pool is read until the
//! batch is stored, released by the operating system if the process dies.
//! Lock order is assembly lock, then the state lock, then the database;
//! the state lock is held only while the pool is read and while the result
//! is stored, never while git merges or `act` runs.
//!
//! # Crash safety
//!
//! A batch touches the queue in one transaction, at the very end. A
//! process that dies before leaves a batch in `assembling` and nothing
//! else; [`recover`] (run at the start of every assembly) discards it and
//! removes its integration branch if it got that far.

mod assemble;
mod store;
mod triggers;

use std::sync::OnceLock;
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;

use crate::context::Context;
use crate::docker;
use crate::engine::{self, JobResult, Verdict};
use crate::error::Result;
use crate::queue::Queue;

pub use assemble::{
    last_failure, Assembly, Checker, LastFailure, Request, Status, RETRY_AFTER_FAILURE_SECONDS,
    TARGET_ALONE_UNKNOWN,
};
pub use store::{
    checks, get, included, list, members, ready, recent, require, set_state, Batch, BatchState,
    CheckLog, Fired, Member, MemberOutcome, NotVerified, Outcome, TriggerKind, MIGRATIONS,
};
pub use triggers::{
    candidates, duration_text, evaluate, joins_batch, pooled_at, progress, target_ref,
    unknown_is_eligible, Progress, TargetRef,
};

/// How many batches one [`on_pool_changed`] call closes in a row when the
/// pool that is left still fires a trigger.
const MAX_BATCHES_PER_CALL: usize = 5;

type Notice = Box<dyn Fn(&str) + Send + Sync>;

static NOTICE: OnceLock<Notice> = OnceLock::new();

/// Where the lines about an assembly in progress go; stderr until the
/// background runner sets its log. The first call decides.
pub fn set_notice(notice: impl Fn(&str) + Send + Sync + 'static) {
    let _ = NOTICE.set(Box::new(notice));
}

fn notice(text: &str) {
    match NOTICE.get() {
        Some(notice) => notice(text),
        None => eprintln!("git-land: {text}"),
    }
}

/// Docker is back: a pool whose last assembly failed for lack of it is
/// tried again without waiting.
pub(crate) fn docker_is_back(queue: &Queue) -> Result<()> {
    assemble::forget_failure(queue)
}

/// Called whenever the batch pool may have changed: after `git land add`,
/// after every check whose verdict was stored, and by the background
/// runner on a timer. Evaluates the triggers and assembles a batch when
/// one fires.
///
/// - Called **without** the state lock ([`Context::lock`]) held.
/// - Cheap when nothing fires: one query for an empty pool, a few git
///   calls otherwise; no fetch.
/// - Safe from several threads and processes at once: only one assembly
///   runs at a time, a call that finds one running returns at once.
/// - An assembly runs inside the call and takes as long as merging and
///   checking take.
pub fn on_pool_changed(ctx: &Context) -> Result<()> {
    on_pool_changed_with(ctx, &engine::check_commit).map(|_| ())
}

/// [`on_pool_changed`] with the checking function passed in, returning the
/// assemblies that ran.
pub fn on_pool_changed_with(ctx: &Context, checker: Checker<'_>) -> Result<Vec<Assembly>> {
    let mut done = Vec::new();
    // Looking at a repository without state must not create any.
    if !ctx.state().db_path().is_file() {
        return Ok(done);
    }
    let queue = Queue::open(ctx)?;
    release_holds(&queue)?;
    for _ in 0..MAX_BATCHES_PER_CALL {
        // A first look without the lock, so the common case (nothing
        // fires) never waits for anything.
        if triggers::evaluate(ctx, &queue)?.fired.is_none() {
            break;
        }
        let Some(lock) = assemble::assembly_lock(ctx, Duration::ZERO)? else {
            // Another process is assembling; it looks again when done.
            break;
        };
        // Again under the lock: the other assembly may just have taken
        // the pool.
        let progress = triggers::evaluate(ctx, &queue)?;
        let Some(fired) = progress.fired else {
            break;
        };
        if assemble::backing_off(ctx, &queue, &progress.pool)?
            || docker::still_down(queue.conn())?.is_some()
        {
            break;
        }
        notice(&format!(
            "trigger reached ({fired}): assembling a batch from {} pooled {}",
            progress.pool.len(),
            if progress.pool.len() == 1 {
                "branch"
            } else {
                "branches"
            }
        ));
        let request = Request {
            trigger: fired,
            dry_run: false,
        };
        let assembly = assemble::assemble_locked(ctx, &request, checker, &lock)?;
        drop(lock);
        notice(&summary_line(&assembly));
        let ready = assembly.is_ready();
        let jobs = assembly
            .batch
            .as_ref()
            .and_then(|batch| batch.result.as_ref())
            .map(|result| &result.jobs[..]);
        if !ready && jobs.is_some_and(docker::was_missing) {
            docker::note_missing(queue.conn(), ctx.clock.now())?;
        }
        done.push(assembly);
        // Only a batch that took branches out of the pool can leave a
        // pool that is worth another look.
        if !ready {
            break;
        }
    }
    Ok(done)
}

/// Close a batch now, whatever the thresholds say (`git land go`): merge
/// the pool, run the final check, bisect if needed. See [`Assembly`] for
/// the answers; an empty pool creates no batch.
pub fn assemble(ctx: &Context, request: &Request) -> Result<Assembly> {
    assemble_with(ctx, request, &engine::check_commit)
}

/// [`assemble`] with the checking function passed in.
pub fn assemble_with(ctx: &Context, request: &Request, checker: Checker<'_>) -> Result<Assembly> {
    let Some(lock) = assemble::assembly_lock(ctx, assemble::GO_LOCK_WAIT)? else {
        return Ok(Assembly {
            status: Status::Busy,
            batch: None,
            members: Vec::new(),
        });
    };
    if !request.dry_run {
        release_holds(&Queue::open(ctx)?)?;
    }
    assemble::assemble_locked(ctx, request, checker, &lock)
}

/// Crash recovery: discard batches a dead process left in `assembling`
/// (their integration branch, if it got that far, is removed; the queue
/// was not touched by them). Returns the discarded batches. Does nothing
/// while an assembly is running. Runs at the start of every assembly; the
/// background runner calls it on start.
pub fn recover(ctx: &Context) -> Result<Vec<Batch>> {
    if !ctx.state().db_path().is_file() {
        return Ok(Vec::new());
    }
    match assemble::assembly_lock(ctx, Duration::ZERO)? {
        Some(lock) => assemble::recover_locked(ctx, &lock),
        None => Ok(Vec::new()),
    }
}

/// Release the branches that were held at a bisect limit and whose batch
/// is over (`landed`, `discarded` or `failed-local`): they are back in the
/// pool. Returns the released branches. Idempotent and cheap; also done
/// by [`on_pool_changed`].
pub fn release_limit_holds(ctx: &Context) -> Result<Vec<String>> {
    if !ctx.state().db_path().is_file() {
        return Ok(Vec::new());
    }
    release_holds(&Queue::open(ctx)?)
}

fn release_holds(queue: &Queue) -> Result<Vec<String>> {
    let conn = queue.conn();
    let mut released = Vec::new();
    for (batch_id, branch, commit) in store::releasable_holds(conn)? {
        queue.atomic(|| {
            // Only a hold this module set: the entry is still at the
            // commit and still carries the reason written then.
            let ours = queue.get(&branch)?.is_some_and(|entry| {
                entry.commit == commit
                    && entry.held
                    && entry.hold_reason.as_deref()
                        == Some(assemble::limit_hold_reason(batch_id).as_str())
            });
            if ours && queue.set_hold(&branch, &commit, false, None)?.applied() {
                released.push(branch.clone());
            }
            store::mark_hold_released(conn, batch_id, &branch)
        })?;
    }
    Ok(released)
}

/// Remove the integration branch of a batch from the local repository
/// (for plan 05 after a batch landed or was split). Only `land/*` branches
/// are ever deleted, and never one that is checked out. Returns a warning
/// when the branch exists and could not be deleted.
pub fn delete_integration_branch(ctx: &Context, batch: &Batch) -> Option<String> {
    assemble::delete_integration_branch(ctx, &batch.branch)
}

/// One line about how an assembly ended, for logs.
pub fn summary_line(assembly: &Assembly) -> String {
    match (&assembly.status, &assembly.batch) {
        (Status::EmptyPool, _) => "nothing to batch: the pool is empty".to_string(),
        (Status::Busy, _) => "another git-land process is assembling a batch".to_string(),
        (_, Some(batch)) => {
            let included = assembly
                .members
                .iter()
                .filter(|member| member.outcome == MemberOutcome::Included)
                .count();
            let dropped = assembly
                .members
                .iter()
                .filter(|member| member.outcome.is_dropped())
                .count();
            let note = batch.note.clone().unwrap_or_default();
            if assembly.is_ready() {
                format!(
                    "batch {} is ready: {} with {included} {}{} ({note})",
                    batch.id,
                    batch.branch,
                    if included == 1 { "branch" } else { "branches" },
                    if dropped > 0 {
                        format!(", {dropped} dropped")
                    } else {
                        String::new()
                    },
                )
            } else {
                format!(
                    "batch {} was not formed ({}): {note}",
                    batch.id, batch.state
                )
            }
        }
        (Status::Finished, None) => "the assembly finished without a batch".to_string(),
    }
}

/// One commit of a member branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitInfo {
    pub sha: String,
    /// First line of the commit message.
    pub subject: String,
}

/// A branch merged into a batch, with its commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncludedBranch {
    pub branch: String,
    /// The commit that was checked and merged.
    pub commit: String,
    /// The branch's own verdict: green, or unknown when
    /// `batch.unknown_joins_batch` let it in.
    pub own_verdict: Option<Verdict>,
    pub merge_commit: Option<String>,
    /// Its commits that are not in the batch's base, oldest first.
    pub commits: Vec<CommitInfo>,
}

/// Everything there is to say about one batch: what the PR body needs
/// (plan 05) and what `status` and the report show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Details {
    /// State, integration branch, base and head commit, trigger, final
    /// verdict, notes.
    pub batch: Batch,
    /// The merged branches, in merge order.
    pub branches: Vec<IncludedBranch>,
    /// Per-job verdicts of the final local run on the merged result.
    pub jobs: Vec<JobResult>,
    /// Jobs of the final run that were not verified locally and do not
    /// count against the batch (`batch.unknown_joins_batch`).
    pub not_verified: Vec<NotVerified>,
    /// Branches that were pooled but are not in the batch, with
    /// [`Member::reason`] and [`Member::detail`]: conflicts, culprits
    /// ("fails in combination with ..."), held at the bisect limit.
    pub dropped: Vec<Member>,
    /// Every pooled branch the batch looked at, in pool order.
    pub members: Vec<Member>,
    /// Every combination that was checked, in order.
    pub checks: Vec<CheckLog>,
}

/// Collect [`Details`] of batch `id`. Reads the commits of the member
/// branches from git; changes nothing.
pub fn details(ctx: &Context, conn: &Connection, id: i64) -> Result<Details> {
    let batch = store::require(conn, id)?;
    let members = store::members(conn, id)?;
    let git = triggers::main_git(ctx);
    let mut branches = Vec::new();
    for member in &members {
        if member.outcome != MemberOutcome::Included {
            continue;
        }
        let mut commits = Vec::new();
        if let Some(base) = &batch.base_commit {
            let log = git.run([
                "log",
                "--reverse",
                "--format=%H%x09%s",
                &format!("{base}..{}", member.commit),
                "--",
            ])?;
            for line in log.lines() {
                if let Some((sha, subject)) = line.split_once('\t') {
                    commits.push(CommitInfo {
                        sha: sha.to_string(),
                        subject: subject.to_string(),
                    });
                }
            }
        }
        branches.push(IncludedBranch {
            branch: member.branch.clone(),
            commit: member.commit.clone(),
            own_verdict: member.own_verdict,
            merge_commit: member.merge_commit.clone(),
            commits,
        });
    }
    Ok(Details {
        jobs: batch
            .result
            .as_ref()
            .map(|result| result.jobs.clone())
            .unwrap_or_default(),
        not_verified: batch.not_verified.clone(),
        dropped: members
            .iter()
            .filter(|member| member.outcome.is_dropped())
            .cloned()
            .collect(),
        checks: store::checks(conn, id)?,
        branches,
        members,
        batch,
    })
}
