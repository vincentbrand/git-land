//! Worker — owned by **plan 03**.
//!
//! [`run_pending`] is the whole worker: recover from crashes, then take
//! queued entries one by one, check each in its own scratch worktree with
//! [`crate::engine::check_commit`] and store the verdict, with up to
//! `act.concurrency` checks in parallel, until nothing is queued.
//! `git land work` calls it once; the background runner (plan 06) calls it
//! whenever there may be work.
//!
//! # Locking
//!
//! The state lock ([`crate::Context::lock`]) is held only for the two
//! short moments that combine git state with queue state: claiming (sweep
//! for moved branches, then claim) and finishing (sweep again, then store
//! or discard). It is never held while a scratch checkout is created or
//! while `act` runs, so `git land add` and `status` are not blocked by a
//! running check. Claims are atomic in the database, so several threads
//! and several `work` processes never check the same entry twice.
//!
//! # What can happen to a claimed entry
//!
//! | During the check | Result |
//! |---|---|
//! | nothing | verdict stored: `green`, `red` or `unknown` |
//! | branch moved | result discarded, entry `queued` at the new commit |
//! | branch deleted, entry removed or re-added | result discarded |
//! | check could not run (engine error, no scratch worktree) | `queued` again; `unknown` after [`crate::queue::MAX_CHECK_ATTEMPTS`] |
//! | worker killed | next [`run_pending`] / [`recover`] re-queues it and removes the scratch worktree |

use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::context::Context;
use crate::docker::{self, Outage};
use crate::engine::{self, CheckOptions, CheckResult, Verdict};
use crate::error::{Error, Result};
use crate::queue::{Claim, Entry, Queue, Release, State, Transition};
use crate::worktree::{self, Owner, Scratch};

/// Bounds for one [`run_pending`] call. `Limits::default()` means: until
/// the queue is empty, `act.concurrency` checks at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limits {
    /// Start at most this many checks (`work --once` is `Some(1)`).
    pub max_checks: Option<usize>,
    /// Checks in parallel; default `act.concurrency`.
    pub concurrency: Option<usize>,
    /// Leave a queued branch alone until it has been quiet for this many
    /// seconds (see [`Queue::next_settled`]). The background runner sets
    /// it; `git land work` checks what is there.
    pub settle_seconds: u64,
}

/// How one claimed entry ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A verdict was stored.
    Verdict(Verdict),
    /// The branch moved, or the entry was removed or re-added, during the
    /// check; the result was thrown away.
    Discarded,
    /// The check could not run; the entry is queued again.
    Retry(String),
    /// The check could not run and the entry is out of attempts: stored as
    /// unknown with this reason.
    GaveUp(String),
}

/// One finished check of a [`run_pending`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub branch: String,
    pub commit: String,
    pub outcome: Outcome,
}

/// What [`run_pending`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    /// Every claim that was finished, in the order they finished.
    pub checks: Vec<Checked>,
    /// What crash recovery found before the first check.
    pub recovery: Recovery,
    /// Things that went wrong without stopping the worker (a scratch
    /// worktree that could not be removed, a failed trigger evaluation).
    pub warnings: Vec<String>,
    /// Docker is not there: nothing (more) was checked, everything stays
    /// queued.
    pub docker_down: Option<Outage>,
}

impl Summary {
    /// Number of stored verdicts equal to `verdict` (give-ups count as
    /// unknown).
    pub fn count(&self, verdict: Verdict) -> usize {
        self.checks
            .iter()
            .filter(|check| match &check.outcome {
                Outcome::Verdict(stored) => *stored == verdict,
                Outcome::GaveUp(_) => verdict == Verdict::Unknown,
                _ => false,
            })
            .count()
    }

    /// Number of results thrown away because the entry changed meanwhile.
    pub fn discarded(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.outcome == Outcome::Discarded)
            .count()
    }
}

/// What [`recover`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Branches whose interrupted check was queued again.
    pub requeued: Vec<String>,
    /// Branches whose check was interrupted too often: stored as unknown.
    pub gave_up: Vec<String>,
    /// Leftover scratch worktrees removed.
    pub removed_worktrees: Vec<PathBuf>,
    /// Pids of `act` processes of dead workers that were ended.
    pub stopped_processes: Vec<u32>,
    /// Leftovers that could not be removed (tried again next time).
    pub warnings: Vec<String>,
}

impl Recovery {
    pub fn is_empty(&self) -> bool {
        self.requeued.is_empty()
            && self.gave_up.is_empty()
            && self.removed_worktrees.is_empty()
            && self.stopped_processes.is_empty()
            && self.warnings.is_empty()
    }
}

/// The function that checks one commit in a checkout of it; the signature
/// of [`engine::check_commit`].
pub type Checker<'a> =
    &'a (dyn Fn(&Context, &Path, &str, &CheckOptions) -> Result<CheckResult> + Sync);

/// Claims this process is working on right now, as
/// `(state dir, entry id, claim number)`. [`recover`] uses it to tell a
/// claim that is in flight from one that a failed thread left behind.
static IN_FLIGHT: Mutex<Option<HashSet<(PathBuf, i64, i64)>>> = Mutex::new(None);

fn in_flight() -> MutexGuard<'static, Option<HashSet<(PathBuf, i64, i64)>>> {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Marks a claim as in flight until dropped.
struct Flight(PathBuf, i64, i64);

impl Flight {
    fn start(ctx: &Context, claim: &Claim) -> Flight {
        let key = (ctx.repo.state_dir.clone(), claim.id, claim.claim_no);
        in_flight()
            .get_or_insert_with(HashSet::new)
            .insert(key.clone());
        Flight(key.0, key.1, key.2)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if let Some(set) = in_flight().as_mut() {
            set.remove(&(self.0.clone(), self.1, self.2));
        }
    }
}

/// Crash recovery. Runs at the start of every [`run_pending`]; the
/// background runner may also call it on its own.
///
/// - Entries in `checking` whose worker process is dead go back to
///   `queued` (or to `unknown` once out of attempts). So do entries
///   claimed by this process that no thread is working on any more.
/// - Scratch worktrees of dead processes are removed, together with git's
///   records of them.
///
/// Entries and worktrees of live workers are not touched, so this is safe
/// while other `work` processes run.
pub fn recover(ctx: &Context) -> Result<Recovery> {
    let mut recovery = Recovery::default();
    let state = ctx.state();
    if !state.exists() {
        return Ok(recovery);
    }
    let own = Owner::for_process(ctx)?;
    {
        let queue = Queue::open(ctx)?;
        let _lock = ctx.lock()?;
        let recovered = queue.recover_dead(|entry| {
            let Some(token) = entry.worker_token.as_deref() else {
                return false;
            };
            if token == own.token() {
                let key = (ctx.repo.state_dir.clone(), entry.id, entry.claim_no);
                in_flight().as_ref().is_some_and(|set| set.contains(&key))
            } else {
                worktree::is_alive(&state, token)
            }
        })?;
        for item in recovered {
            if item.requeued {
                recovery.requeued.push(item.entry.branch);
            } else {
                recovery.gave_up.push(item.entry.branch);
            }
        }
    }
    // A killed worker leaves its `act` running (the engine starts it in a
    // process group of its own). End it before its directory goes: it
    // would hold the machine lock for as long as it lives, and nothing
    // enforces its timeout any more.
    match stop_orphaned_act(ctx) {
        Ok(stopped) => recovery.stopped_processes = stopped,
        Err(err) => recovery
            .warnings
            .push(format!("cannot look for leftover act processes: {err}")),
    }
    let cleanup = worktree::cleanup_orphans(ctx)?;
    recovery.removed_worktrees = cleanup.removed;
    // Containers of those checks: nothing else would ever stop them.
    // (When Docker cannot be asked, the next check or recovery tries.)
    for name in engine::containers::sweep_repository(ctx).unwrap_or_default() {
        recovery.warnings.push(format!(
            "removed leftover act container {name} of a dead check"
        ));
    }
    for (path, why) in cleanup.failed {
        recovery
            .warnings
            .push(format!("cannot remove {}: {why}", path.display()));
    }
    Ok(recovery)
}

/// How long an orphaned `act` gets to clean up after SIGTERM (it removes
/// its containers then) before its process group is killed.
const ORPHAN_GRACE: Duration = Duration::from_secs(10);

/// End the `act` processes that dead workers of this repository left
/// running, and return their pids.
///
/// They are recognised by their command line: the engine passes every
/// `act` it starts an artifact directory
/// `<state-dir>/act/artifacts/<millis>-<worker pid>-<n>`. A process whose
/// command line names such a directory with the pid of a dead owner, and
/// with no live owner of that pid, is one of ours and nobody is waiting
/// for it. The group gets SIGTERM, then SIGKILL after [`ORPHAN_GRACE`].
fn stop_orphaned_act(ctx: &Context) -> Result<Vec<u32>> {
    let live = worktree::live_owner_pids(ctx)?;
    let dead: Vec<u32> = worktree::dead_owners(ctx)?
        .iter()
        .filter_map(|token| worktree::pid_of(token))
        .filter(|pid| !live.contains(pid))
        .collect();
    if dead.is_empty() {
        return Ok(Vec::new());
    }
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|err| Error::io("cannot run ps", err))?;
    let needle = format!(
        "{}/",
        ctx.state()
            .root()
            .join("act")
            .join("artifacts")
            .to_string_lossy()
    );
    let mut orphans = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim_start();
        let Some((pid, command)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        let ours = command.match_indices(&needle).any(|(at, _)| {
            // `<millis>-<worker pid>-<n>`
            let mut parts = command[at + needle.len()..].splitn(3, '-');
            let millis = parts.next().unwrap_or("");
            let worker = parts.next().and_then(|text| text.parse::<u32>().ok());
            !millis.is_empty()
                && millis.bytes().all(|b| b.is_ascii_digit())
                && worker.is_some_and(|worker| dead.contains(&worker))
        });
        if ours && pid != std::process::id() {
            orphans.push(pid);
        }
    }
    if orphans.is_empty() {
        return Ok(orphans);
    }
    let signal = |name: &str, target: String| {
        let _ = Command::new("/bin/kill")
            .args([format!("-{name}"), "--".to_string(), target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    };
    let running = |pid: u32| {
        Command::new("/bin/kill")
            .args(["-0", "--", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    for pid in &orphans {
        // The engine makes act the leader of its own group.
        signal("TERM", format!("-{pid}"));
        signal("TERM", pid.to_string());
    }
    let begun = Instant::now();
    while orphans.iter().any(|pid| running(*pid)) && begun.elapsed() < ORPHAN_GRACE {
        std::thread::sleep(Duration::from_millis(50));
    }
    for pid in &orphans {
        if running(*pid) {
            signal("KILL", format!("-{pid}"));
            signal("KILL", pid.to_string());
        }
    }
    Ok(orphans)
}

/// Check queued entries with the verdict engine until the queue is empty
/// or `limits` are reached. See the module documentation for locking and
/// outcomes. Returns after every started check has finished.
///
/// After each stored verdict [`crate::batch::on_pool_changed`] is called
/// (never under the state lock, one call at a time per process).
pub fn run_pending(ctx: &Context, limits: &Limits) -> Result<Summary> {
    run_pending_with(ctx, limits, &engine::check_commit)
}

/// [`run_pending`] with the checking function passed in, for callers that
/// wrap the engine and for tests.
pub fn run_pending_with(ctx: &Context, limits: &Limits, checker: Checker<'_>) -> Result<Summary> {
    let owner = Owner::for_process(ctx)?;
    let recovery = recover(ctx)?;
    let mut warnings = Vec::new();
    let docker_down = {
        let queue = Queue::open(ctx)?;
        // Housekeeping is never worth failing for.
        if let Err(err) = crate::state::logs::prune_daily(ctx, queue.conn()) {
            warnings.push(format!("deleting old logs failed: {err}"));
        }
        let was_down = docker::outage(queue.conn())?.is_some();
        let down = docker::still_down(queue.conn())?;
        if down.is_none() {
            if was_down {
                crate::batch::docker_is_back(&queue)?;
            }
            release_docker_holds(ctx, &queue, was_down)?;
        }
        down
    };
    if let Some(outage) = docker_down {
        return Ok(Summary {
            recovery,
            warnings,
            docker_down: Some(outage),
            ..Summary::default()
        });
    }

    let concurrency = limits
        .concurrency
        .unwrap_or(usize::try_from(ctx.config.act.concurrency).unwrap_or(1))
        .max(1);
    let threads = match limits.max_checks {
        Some(max) => concurrency.min(max),
        None => concurrency,
    };
    let shared = Shared {
        ctx,
        owner: &owner,
        checker,
        budget: AtomicUsize::new(limits.max_checks.unwrap_or(usize::MAX)),
        summary: Mutex::new(Summary {
            recovery,
            warnings,
            ..Summary::default()
        }),
        settle_seconds: limits.settle_seconds,
        stop: AtomicBool::new(false),
        pool_changed: Mutex::new(()),
    };

    let mut first_error = None;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| scope.spawn(|| shared.work()))
            .collect();
        for handle in handles {
            let result = handle
                .join()
                .unwrap_or_else(|_| Err(Error::other("a worker thread panicked")));
            if let Err(err) = result {
                first_error.get_or_insert(err);
            }
        }
    });
    match first_error {
        Some(err) => Err(err),
        None => Ok(shared
            .summary
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner())),
    }
}

/// How long after its check a branch that is held because Docker was not
/// there is tried again.
const DOCKER_HOLD_SECONDS: i64 = 10 * 60;

/// Queue the branches again that are held because Docker was not there,
/// once it is: all of them right after an outage (`now`), otherwise those
/// whose check is [`DOCKER_HOLD_SECONDS`] ago.
fn release_docker_holds(ctx: &Context, queue: &Queue, now: bool) -> Result<()> {
    let held = |entry: &Entry| {
        entry.state == State::Unknown
            && entry.held
            && docker::was_missing(&entry.jobs)
            && (now || ctx.clock.now() - entry.state_changed_at >= DOCKER_HOLD_SECONDS)
    };
    if !queue.list(Some(State::Unknown))?.iter().any(held)
        || matches!(docker::probe(), docker::Daemon::Down(_))
    {
        return Ok(());
    }
    let _lock = ctx.lock()?;
    queue.atomic(|| {
        for entry in queue.list(Some(State::Unknown))? {
            if held(&entry) {
                // The documented way to check a commit again.
                queue.remove(&entry.branch)?;
                queue.add(&entry.branch, &entry.commit)?;
            }
        }
        Ok(())
    })
}

struct Shared<'a> {
    ctx: &'a Context,
    owner: &'a Arc<Owner>,
    checker: Checker<'a>,
    /// Checks that may still be started.
    budget: AtomicUsize,
    summary: Mutex<Summary>,
    /// Serialises the calls of `batch::on_pool_changed`.
    pool_changed: Mutex<()>,
    settle_seconds: u64,
    /// Docker is gone: no thread claims anything any more.
    stop: AtomicBool,
}

impl Shared<'_> {
    fn summary(&self) -> MutexGuard<'_, Summary> {
        self.summary
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn warn(&self, message: String) {
        self.summary().warnings.push(message);
    }

    /// Reserve one check from the budget.
    // Newer Rust renames `fetch_update` to `try_update`, which the minimum
    // supported version (`rust-version` in Cargo.toml) does not have.
    #[allow(deprecated)]
    fn reserve(&self) -> bool {
        self.budget
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    /// One worker thread: claim, check, finish, until nothing is queued.
    fn work(&self) -> Result<()> {
        let queue = Queue::open(self.ctx)?;
        let worker = self.owner.worker_id();
        loop {
            // A signal stopped a check of this process: start no other.
            if engine::interrupted().is_some()
                || self.stop.load(Ordering::SeqCst)
                || !self.reserve()
            {
                return Ok(());
            }
            let claimed = {
                let _lock = self.ctx.lock()?;
                // Claim time is one of the moments a moved branch is
                // noticed: never start a check of a commit that is
                // already stale.
                queue.requeue_stale(&self.ctx.shared_git())?;
                let claim = queue.next_settled(&worker, self.settle_seconds)?;
                claim.map(|claim| (Flight::start(self.ctx, &claim), claim))
            };
            let Some((flight, claim)) = claimed else {
                self.budget.fetch_add(1, Ordering::SeqCst);
                return Ok(());
            };

            let checked = self.check(&claim);
            if engine::interrupted().is_some() {
                // Being stopped says nothing about the commit: back to
                // `queued` at the same commit, the attempt not counted.
                // (The scratch checkout is gone already, see `check`.)
                let _lock = self.ctx.lock();
                let _ = queue.release(
                    &claim,
                    Release::Moved(&claim.commit),
                    "the check was interrupted",
                );
                drop(flight);
                return Ok(());
            }
            if checked
                .as_ref()
                .is_ok_and(|result| docker::was_missing(&result.jobs))
            {
                let outage = docker::note_missing(queue.conn(), self.ctx.clock.now())?;
                if let Some(outage) = outage {
                    // Says nothing about the commit: back to `queued`, the
                    // attempt not counted, and nothing else is started.
                    self.stop.store(true, Ordering::SeqCst);
                    let _lock = self.ctx.lock();
                    let _ = queue.release(&claim, Release::Moved(&claim.commit), &outage.why)?;
                    self.summary().docker_down = Some(outage);
                    return Ok(());
                }
            }
            let result = checked.as_ref().ok().cloned();
            let finished = self.finish(&queue, &claim, checked);
            let outcome = match finished {
                Ok(outcome) => outcome,
                Err(err) => {
                    // Storing failed. Give the entry back so it is not
                    // stuck in `checking` for as long as this process
                    // lives, then stop this thread with the error.
                    let _ = queue.release(&claim, Release::Retry, &err.to_string());
                    return Err(err);
                }
            };
            drop(flight);
            // Skip list and per-job history (plan 06), for a verdict that
            // was stored, outside the state lock. Learning is never worth
            // failing a check for.
            if let (Outcome::Verdict(_), Some(result)) = (&outcome, &result) {
                if let Err(err) = crate::learning::observe_check(self.ctx, result) {
                    self.warn(format!(
                        "learning from the check of {} failed: {err}",
                        claim.branch
                    ));
                }
            }

            let stored = matches!(outcome, Outcome::Verdict(_) | Outcome::GaveUp(_));
            self.summary().checks.push(Checked {
                branch: claim.branch.clone(),
                commit: claim.commit.clone(),
                outcome,
            });
            if stored {
                let _one_at_a_time = self
                    .pool_changed
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if let Err(err) = crate::batch::on_pool_changed(self.ctx) {
                    self.warn(format!(
                        "evaluating the batch triggers after {} failed: {err}",
                        claim.branch
                    ));
                }
            }
        }
    }

    /// Run the check in a scratch worktree at the claimed commit. The
    /// worktree is removed whatever happens. `Err` carries the reason the
    /// check could not run.
    fn check(&self, claim: &Claim) -> std::result::Result<CheckResult, String> {
        let scratch = Scratch::create(self.ctx, &claim.commit)
            .map_err(|err| format!("cannot create a scratch worktree: {err}"))?;
        let opts = CheckOptions::default();
        let result = catch_unwind(AssertUnwindSafe(|| {
            (self.checker)(self.ctx, scratch.path(), &claim.commit, &opts)
        }));
        let path = scratch.path().to_path_buf();
        if let Err(err) = scratch.remove() {
            self.warn(format!(
                "cannot remove the scratch worktree {}: {err}",
                path.display()
            ));
        }
        match result {
            Ok(Ok(result)) if result.commit != claim.commit => Err(format!(
                "the engine answered for commit {} instead of {}",
                crate::queue::short(&result.commit),
                crate::queue::short(&claim.commit)
            )),
            Ok(Ok(result)) => Ok(result),
            Ok(Err(err)) => Err(format!("the check could not run: {err}")),
            Err(_) => Err("the check could not run: the verdict engine panicked".to_string()),
        }
    }

    /// Store or discard the outcome of a check.
    fn finish(
        &self,
        queue: &Queue,
        claim: &Claim,
        checked: std::result::Result<CheckResult, String>,
    ) -> Result<Outcome> {
        // Without the lock an `add` could slip in between the sweep and
        // the store; the claim guard still keeps the queue consistent, so
        // a lock that cannot be had is not worth losing the result for.
        let lock = self.ctx.lock();
        if let Err(err) = &lock {
            self.warn(format!("storing a result without the state lock: {err}"));
        }
        // If the branch moved (or vanished) during the check, this takes
        // the entry out of `checking` and the claim dies with it.
        queue.requeue_stale(&self.ctx.shared_git())?;
        let (transition, outcome) = match checked {
            Ok(result) => (
                queue.record_verdict(claim, &result)?,
                Outcome::Verdict(result.verdict),
            ),
            Err(why) => {
                let transition = queue.release(claim, Release::Retry, &why)?;
                let outcome = match &transition {
                    Transition::Applied(entry) if entry.state == State::Unknown => {
                        Outcome::GaveUp(entry.reason.clone().unwrap_or(why))
                    }
                    _ => Outcome::Retry(why),
                };
                (transition, outcome)
            }
        };
        drop(lock);
        Ok(if transition.applied() {
            outcome
        } else {
            Outcome::Discarded
        })
    }
}
