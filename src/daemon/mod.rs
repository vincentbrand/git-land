//! Background runner — owned by **plan 06**.
//!
//! `git land run` is one long-running process per repository that makes
//! the whole flow automatic: watched branches are picked up, checked,
//! batched and handed to GitHub with no command typed.
//!
//! # What runs where
//!
//! Four threads, so neither a long `act` run nor a `gh` that hangs stops
//! the rest:
//!
//! | Thread | Does | Calls |
//! |---|---|---|
//! | main | pickup of `watch.branches` after `watch.settle_seconds` ([`pickup`]); wakes the lanes; the log ([`journal`]); signals | [`crate::queue::Queue::add`] |
//! | check lane | checks queued entries until the queue is empty, `act.concurrency` at a time | [`crate::worker::run_pending_with`] |
//! | trigger lane | evaluates the batch triggers and assembles a batch when one fires | [`crate::batch::on_pool_changed_with`] |
//! | handoff lane | one handoff step: ready batches, regular PRs for unknown branches, following open PRs | [`crate::handoff::step`] |
//!
//! Every iteration (every `watch.poll_seconds`) the main thread does its
//! pickup, wakes the check and the trigger lane, wakes the handoff lane
//! when there is open work ([`crate::handoff::has_open_work`]; without
//! any, every [`IDLE_HANDOFF_TICKS`] iterations), logs what changed and
//! sleeps. A lane that is still busy keeps the request and runs once more
//! when it is done. The trigger lane being woken on every iteration is
//! what makes the time trigger fire with no activity. The main thread
//! never waits for git over the network, for `act` or for `gh`, so it
//! always answers a signal within a fraction of a second.
//!
//! With `--once` / `--max-iterations <n>` the same threads do the work,
//! but the main thread waits for each lane before it goes on, so one
//! iteration is exactly: pickup, check until the queue is empty, triggers
//! and assembly, handoff step, log. After the last iteration the process
//! exits 0.
//!
//! # Locks and connections
//!
//! - **Single instance**: an advisory lock on `<state-dir>/runner.lock`,
//!   held for the life of the process and dropped by the operating system
//!   when it dies. A second `git land run` exits with an error that names
//!   the pid. The file holds `{"pid", "since", "version"}` for
//!   [`runner_status`].
//! - **State lock** ([`Context::lock`]): the runner itself takes it only
//!   for the add of a picked-up branch (resolve the branch, then write)
//!   and during shutdown; the modules it calls take it for their own
//!   short read-check-write moments. Never while git merges, `act` runs
//!   or `gh` is called, so `git land add` and `status` are never blocked
//!   for longer than that. Lock order everywhere: (assembly lock or
//!   handoff lock,) state lock, then the database.
//! - **Database**: no connection is shared between threads or kept across
//!   iterations; every pass opens its own through the modules it calls.
//! - Nothing here writes queue, batch or handoff rows directly; the
//!   runner only calls the entry points of plans 03 to 05, each of which
//!   is safe against a second process (`add`, `go`, `work`) doing the
//!   same.
//!
//! # Settings
//!
//! The config (`.git-land.toml` and the local override) is read again at
//! the start of every iteration and of every lane pass: an edit applies
//! without a restart. A config that does not parse is logged and the last
//! good one stays in use. So do the settings of a `.git-land.toml`
//! that is not there any more, because an old branch was checked out
//! ([`Config::load_remembered`]). A runner that was started in a linked
//! worktree goes on in the main checkout when that worktree is removed.
//! When the repository itself is gone the process ends.
//!
//! # GitHub's limits
//!
//! Open pull requests are looked at on an interval of their own and not on
//! every step, and a refusal for too many requests stops the handoff for a
//! while; see [`pace`].
//!
//! # Errors
//!
//! An error in one stage (`config`, `clock`, `pickup`, `check`, `trigger`,
//! `handoff`, `journal`, `recovery-*`) is logged and the loop goes on. A
//! stage that keeps failing is retried with a growing pause (doubling
//! from the poll interval up to [`MAX_BACKOFF`]) and logged when the
//! message changes and at failure 1, 2, 4, 8, ... so it is neither silent
//! nor a flood; `recovered` is logged when it works again. The other
//! stages are not slowed down. A handoff step that cannot send anything
//! (no gate, `gh` not logged in) counts as a failing `handoff` stage. The
//! warnings of a step that did work (a network failure on one PR, a PR
//! that needs a person) are logged the same sparing way as
//! `handoff-warnings`, without a pause.
//!
//! # Start and stop
//!
//! On start: [`crate::worker::recover`] (re-queues interrupted checks,
//! ends `act` processes a killed runner left behind; it must come before
//! the scratch clean-up, which removes what it recognises them by),
//! [`crate::worktree::cleanup_orphans`], [`crate::batch::recover`]
//! (discards half-assembled batches), then a handoff step (resumes open
//! batches and PRs).
//!
//! On SIGTERM, SIGINT or SIGHUP: nothing new is started. A handoff step
//! in flight gets up to ten seconds to finish. Then, under the state
//! lock, the `act` process groups started by this process get SIGTERM
//! (SIGKILL after `GIT_LAND_ACT_KILL_GRACE_SECONDS`, default 10), the
//! entries this process was checking go back to `queued` without the
//! interrupted check counting as an attempt, any other child still running
//! (`gh`, `git`) gets SIGTERM, the scratch checkouts of this process are
//! removed once no thread works in one any more ([`crate::git::gate`]; if
//! that takes too long the next start removes them), and the process
//! exits 0. A check that was interrupted
//! stores nothing. A half-assembled batch is left for
//! [`crate::batch::recover`] at the next start.
//!
//! After SIGKILL nothing of that happens; `act` (it has its own process
//! group) keeps running. The next start finds and ends it and re-queues
//! the entry, see [`crate::worker::recover`].
//!
//! # A check that does not start
//!
//! When a check of this runner (or the final run of a batch) has been in
//! flight for `GIT_LAND_CHECK_STALL_SECONDS` (default 120) with no `act`
//! process of this runner running, the log gets a `waiting stage=check`
//! line that names the branches and, with `act.machine_lock`, the lock
//! file: the usual cause is another git-land on the machine, or the
//! leftover `act` of one that was killed, holding the machine-wide lock.
//! The line is repeated at twice, four times ... that wait.
//!
//! # Time
//!
//! All times come from the context's clock. A process with a pinned clock
//! (`GIT_LAND_NOW`) never sees time pass, so the runner has one more
//! source: when `GIT_LAND_NOW_FILE` names a file, its content (unix
//! seconds or RFC 3339) is read at the start of every iteration and every
//! lane pass and pins the clock for that pass. Tests advance time by
//! rewriting the file. A missing or invalid file is logged and the last
//! good time stays.
//!
//! # Log
//!
//! `<state-dir>/logs/runner.log`, see [`log`] for the format and
//! [`journal`] for the events about entries, batches and handoffs. The
//! runner's own events: `start`, `stop`, `stopping`, `pickup`, `waiting`,
//! `cleanup`, `requeue`, `check`, `warning`, `handoff-note`, `error`,
//! `recovered`, `assembly` (what the trigger lane is about to do).

pub mod journal;
pub mod log;
pub mod pace;
pub mod pickup;
pub mod service;

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::batch;
use crate::clock::{parse_timestamp, Clock};
use crate::config::Config;
use crate::context::Context;
use crate::engine::{self, CheckOptions, CheckResult};
use crate::error::{Error, Result};
use crate::git::gate;
use crate::queue::{short, Claim, Queue, Release, State};
use crate::worker::{self, Limits, Outcome};
use crate::worktree::{self, Owner};

use journal::Journal;
use log::Logger;
use pace::Pace;
use pickup::Seen;

/// Names a file whose content is the current time; see the module
/// documentation.
pub const ENV_NOW_FILE: &str = "GIT_LAND_NOW_FILE";

/// The single-instance lock file in the state directory.
pub const LOCK_FILE: &str = "runner.lock";

/// With nothing open on GitHub, the handoff step still runs every this
/// many iterations, as a safety net.
pub const IDLE_HANDOFF_TICKS: u32 = 6;

/// The longest pause before a failing stage is tried again.
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// How long a starting runner waits for the instance lock before it
/// concludes that another runner holds it (`status` takes it for an
/// instant to look).
const INSTANCE_LOCK_WAIT: Duration = Duration::from_secs(1);

/// Seconds between SIGTERM and SIGKILL for `act` at shutdown; the
/// engine's own variable.
const ENV_KILL_GRACE_SECONDS: &str = "GIT_LAND_ACT_KILL_GRACE_SECONDS";

/// How long a handoff step in flight gets to finish at shutdown.
const HANDOFF_GRACE: Duration = Duration::from_secs(10);

/// How long threads that work in a scratch checkout get to come out of it
/// at shutdown.
const SCRATCH_GRACE: Duration = Duration::from_secs(5);

/// Seconds a check (or the final run of a batch) may be in flight with
/// no `act` process of this runner running before the log says so.
pub const ENV_CHECK_STALL_SECONDS: &str = "GIT_LAND_CHECK_STALL_SECONDS";
const DEFAULT_CHECK_STALL: Duration = Duration::from_secs(120);
const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(10);

/// The handoff orchestration of plan 05; the one place the runner calls
/// it.
mod seam {
    use crate::context::Context;
    use crate::error::Result;
    use crate::handoff::orchestrate::StepReport;
    use crate::handoff::Handoff;

    /// What one handoff step has to say to the log.
    #[derive(Debug, Default)]
    pub struct Step {
        /// The PRs that were looked at: number and what GitHub said.
        pub followed: Vec<(u64, &'static str)>,
        /// Events that happen once: held entries, failed batches, drift,
        /// closed PRs, re-checks. (New PRs, merges and landed entries
        /// are in the journal; "still waiting" is not an event.)
        pub notes: Vec<String>,
        /// Why nothing can be sent right now (gate not installed, `gh`
        /// missing or not logged in).
        pub blocked: Option<String>,
        /// What went wrong without stopping the step (network failures,
        /// a PR that needs a person). Repeated on every step while it
        /// lasts.
        pub warnings: Vec<String>,
    }

    /// One idempotent handoff step: reconcile, ready batches, regular PRs
    /// for unknown branches, following those open PRs for which
    /// `follow_now` answers true.
    pub fn step(ctx: &Context, follow_now: &dyn Fn(&Handoff) -> bool) -> Result<Step> {
        let report = crate::handoff::step_paced(ctx, follow_now, &super::guarded_check)?;
        let followed = report
            .followed
            .iter()
            .filter_map(|item| Some((item.pr_number?, item.outcome)))
            .collect();
        let once = StepReport {
            failed: report.failed,
            held: report.held,
            rechecks: report.rechecks,
            drift: report.drift,
            closed_prs: report.closed_prs,
            rebuilt: report.rebuilt,
            deleted_branches: report.deleted_branches,
            ..StepReport::default()
        };
        Ok(Step {
            followed,
            notes: once.lines(),
            blocked: report.blocked,
            warnings: report.warnings,
        })
    }

    /// True while a step can still move something.
    pub fn has_open_work(ctx: &Context) -> bool {
        crate::handoff::has_open_work(ctx)
    }
}

/// Stop requests from signals.
mod signals {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    static STOP: AtomicBool = AtomicBool::new(false);
    static SIGNAL: AtomicI32 = AtomicI32::new(0);

    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    /// Only stores into atomics: async-signal-safe.
    extern "C" fn on_signal(signal: i32) {
        SIGNAL.store(signal, Ordering::SeqCst);
        STOP.store(true, Ordering::SeqCst);
    }

    #[cfg(unix)]
    extern "C" {
        /// `signal(2)` of the C library std already links. BSD semantics
        /// on macOS and glibc: the handler stays installed.
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }

    /// Route SIGTERM, SIGINT and SIGHUP to the stop flag.
    pub fn install() {
        #[cfg(unix)]
        for number in [SIGTERM, SIGINT, SIGHUP] {
            // SAFETY: `signal` is the C library function with this
            // signature (the return value, the previous handler, is a
            // pointer-sized integer that is not used), and the handler
            // only writes atomics.
            unsafe {
                signal(number, on_signal);
            }
        }
    }

    pub fn stopping() -> bool {
        STOP.load(Ordering::SeqCst)
    }

    pub fn name() -> &'static str {
        match SIGNAL.load(Ordering::SeqCst) {
            SIGHUP => "SIGHUP",
            SIGINT => "SIGINT",
            SIGTERM => "SIGTERM",
            _ => "signal",
        }
    }
}

/// How `git land run` was started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// Stop after this many iterations; `None`: run until stopped.
    pub max_iterations: Option<u64>,
    /// Milliseconds between iterations instead of `watch.poll_seconds`.
    pub poll_ms: Option<u64>,
}

/// A live runner, as [`runner_status`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerStatus {
    /// Process id; 0 when the runner has not written it yet.
    pub pid: u32,
    /// When it started (unix seconds of the tool's clock).
    pub since: i64,
    /// Version of the binary that is running.
    #[serde(default)]
    pub version: String,
    /// Its log file.
    #[serde(skip)]
    pub log_path: PathBuf,
}

/// The runner of this repository, if one is alive right now. Exact: asks
/// the operating system whether the instance lock is held, so a killed
/// runner is never reported. Creates nothing.
pub fn runner_status(ctx: &Context) -> Result<Option<RunnerStatus>> {
    let path = ctx.state().root().join(LOCK_FILE);
    let mut file = match OpenOptions::new().read(true).open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::path("open", &path, err)),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(None)
        }
        Err(TryLockError::WouldBlock) => Ok(Some(read_status(ctx, &mut file))),
        Err(TryLockError::Error(err)) => Err(Error::path("lock", &path, err)),
    }
}

fn read_status(ctx: &Context, file: &mut File) -> RunnerStatus {
    let mut text = String::new();
    let _ = file.read_to_string(&mut text);
    let mut status: RunnerStatus = serde_json::from_str(&text).unwrap_or(RunnerStatus {
        pid: 0,
        since: 0,
        version: String::new(),
        log_path: PathBuf::new(),
    });
    status.log_path = ctx.state().logs_dir().join(log::FILE_NAME);
    status
}

/// The instance lock; held until dropped or the process ends.
struct InstanceLock {
    file: File,
}

impl InstanceLock {
    fn acquire(ctx: &Context) -> Result<InstanceLock> {
        let path = ctx.state().root().join(LOCK_FILE);
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| Error::path("open", &path, err))?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if started.elapsed() < INSTANCE_LOCK_WAIT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    let other = read_status(ctx, &mut file);
                    return Err(Error::other(format!(
                        "a runner is already running for this repository (pid {}, since {}); \
                         its log is {}",
                        other.pid,
                        crate::clock::format_rfc3339(other.since),
                        other.log_path.display()
                    )));
                }
                Err(TryLockError::Error(err)) => return Err(Error::path("lock", &path, err)),
            }
        }
        let status = RunnerStatus {
            pid: std::process::id(),
            since: ctx.clock.now(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            log_path: PathBuf::new(),
        };
        let text = serde_json::to_string(&status).unwrap_or_default();
        file.set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
            .and_then(|_| file.write_all(text.as_bytes()))
            .map_err(|err| Error::path("write", &path, err))?;
        Ok(InstanceLock { file })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
        let _ = self.file.unlock();
    }
}

/// A stage that is failing right now.
struct Trouble {
    message: String,
    count: u64,
    retry_at: Instant,
}

/// What every thread of the runner shares.
struct Shared {
    /// The repository; config and clock of the start.
    base: Context,
    /// The last config that parsed.
    config: Mutex<Config>,
    /// The last time that could be read.
    clock: Mutex<Clock>,
    clock_file: Option<PathBuf>,
    log: Logger,
    pace: Mutex<Pace>,
    troubles: Mutex<HashMap<&'static str, Trouble>>,
    /// Iterations are counted: no backoff, every stage runs every time.
    bounded: bool,
    poll_override: Option<Duration>,
}

fn guard<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Shared {
    fn event(&self, event: &str, fields: &[(&str, &str)]) {
        let now = guard(&self.clock).now();
        self.log.event(now, event, fields);
    }

    /// The pause between iterations.
    fn tick(&self) -> Duration {
        match self.poll_override {
            Some(tick) => tick.max(Duration::from_millis(1)),
            None => Duration::from_secs(guard(&self.config).watch.poll_seconds.max(1)),
        }
    }

    /// A stage worked: forget its trouble, and say so if it had any.
    fn ok(&self, stage: &'static str) {
        let trouble = guard(&self.troubles).remove(stage);
        if let Some(trouble) = trouble {
            self.event(
                "recovered",
                &[("stage", stage), ("failures", &trouble.count.to_string())],
            );
        }
    }

    /// A stage failed: log it (first time, on a new message, then at 2,
    /// 4, 8, ... repetitions) and set when it may be tried again.
    fn fail(&self, stage: &'static str, message: &str) {
        self.trouble(stage, message, true);
    }

    /// Something a stage keeps reporting while it goes on working (the
    /// warnings of a handoff step): logged like a failure, so it is seen
    /// once and not on every iteration, but the stage is not paused.
    fn complain(&self, stage: &'static str, message: &str) {
        self.trouble(stage, message, false);
    }

    fn trouble(&self, stage: &'static str, message: &str, pause: bool) {
        let tick = self.tick();
        let (count, report) = {
            let mut troubles = guard(&self.troubles);
            let trouble = troubles.entry(stage).or_insert_with(|| Trouble {
                message: String::new(),
                count: 0,
                retry_at: Instant::now(),
            });
            trouble.count += 1;
            let changed = trouble.message != message;
            if changed {
                trouble.message = message.to_string();
            }
            if pause {
                let doublings =
                    u32::try_from(trouble.count.saturating_sub(1).min(16)).unwrap_or(16);
                let wait = tick
                    .checked_mul(1u32 << doublings)
                    .unwrap_or(MAX_BACKOFF)
                    .min(MAX_BACKOFF);
                trouble.retry_at = Instant::now() + wait;
            }
            (trouble.count, changed || trouble.count.is_power_of_two())
        };
        if report {
            self.event(
                "error",
                &[
                    ("stage", stage),
                    ("count", &count.to_string()),
                    ("message", message),
                ],
            );
        }
    }

    /// False while a failing stage is waiting for its next try.
    fn due(&self, stage: &'static str) -> bool {
        self.bounded
            || guard(&self.troubles)
                .get(stage)
                .is_none_or(|trouble| Instant::now() >= trouble.retry_at)
    }

    /// Run one stage: skipped while it backs off, errors and panics are
    /// logged and never leave.
    fn stage(&self, stage: &'static str, work: impl FnOnce() -> Result<()>) {
        if !self.due(stage) {
            return;
        }
        match catch_unwind(AssertUnwindSafe(work)) {
            Ok(Ok(())) => self.ok(stage),
            Ok(Err(err)) => self.fail(stage, &err.to_string()),
            Err(_) => self.fail(stage, "the stage panicked"),
        }
    }

    /// The time right now: the clock file when there is one, else the
    /// clock the process was started with.
    fn read_clock(&self) -> Clock {
        let Some(path) = &self.clock_file else {
            return self.base.clock.clone();
        };
        let read = std::fs::read_to_string(path)
            .map_err(|err| Error::path("read", path, err))
            .and_then(|text| parse_timestamp(&text));
        match read {
            Ok(seconds) => {
                let clock = Clock::fixed(seconds);
                *guard(&self.clock) = clock.clone();
                self.ok("clock");
                clock
            }
            Err(err) => {
                self.fail("clock", &format!("{ENV_NOW_FILE}: {err}"));
                guard(&self.clock).clone()
            }
        }
    }

    /// A context for one pass: the config as it is on disk now and the
    /// time as it is now.
    fn context(&self) -> Context {
        let clock = self.read_clock();
        let mut repo = self.base.repo.clone();
        if repo.worktree_root.is_dir() {
            self.ok("checkout");
        } else {
            let main = service::main_checkout(&repo);
            let instead = if main.is_dir() {
                main
            } else {
                repo.common_dir.clone()
            };
            self.complain(
                "checkout",
                &format!(
                    "{}, where the runner was started, is gone; it goes on in {}",
                    repo.worktree_root.display(),
                    instead.display()
                ),
            );
            repo.worktree_root = instead;
        }
        let config = match Config::load_remembered(&repo.worktree_root, &repo.state_dir) {
            Ok((config, note)) => {
                *guard(&self.config) = config.clone();
                self.ok("config");
                match note {
                    Some(note) => self.complain("config-file", &note),
                    None => self.ok("config-file"),
                }
                config
            }
            Err(err) => {
                self.fail(
                    "config",
                    &format!("{err}; the previous settings stay in use"),
                );
                guard(&self.config).clone()
            }
        };
        Context {
            repo,
            config,
            clock,
        }
    }
}

/// Work for a lane thread: requests are counted, a pass serves every
/// request made before it started.
struct Lane {
    name: &'static str,
    /// `(requested, done)`.
    state: Mutex<(u64, u64)>,
    changed: Condvar,
    /// A pass is running right now.
    busy: AtomicBool,
}

impl Lane {
    fn new(name: &'static str) -> Arc<Lane> {
        Arc::new(Lane {
            name,
            state: Mutex::new((0, 0)),
            changed: Condvar::new(),
            busy: AtomicBool::new(false),
        })
    }

    /// Ask for a pass. Returns the ticket to [`Lane::wait`] for.
    fn request(&self) -> u64 {
        let mut state = guard(&self.state);
        state.0 += 1;
        self.changed.notify_all();
        state.0
    }

    /// Lane thread: block until there is a request that no pass has
    /// served; returns the newest ticket.
    fn next(&self) -> u64 {
        let mut state = guard(&self.state);
        while state.0 == state.1 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        state.0
    }

    fn finish(&self, ticket: u64) {
        let mut state = guard(&self.state);
        state.1 = state.1.max(ticket);
        self.changed.notify_all();
    }

    /// Block until the pass for `ticket` is done. False when a stop was
    /// requested first.
    fn wait(&self, ticket: u64) -> bool {
        let mut state = guard(&self.state);
        loop {
            if state.1 >= ticket {
                return true;
            }
            if signals::stopping() {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
        }
    }
}

/// Once a stop was requested a thread that reaches this never goes on:
/// whatever it was about to do (start `act`, store a result) must not
/// happen any more. The main thread ends the process.
fn hold_if_stopping() {
    while signals::stopping() {
        std::thread::park();
    }
}

/// The verdict engine, fenced by the stop flag: no check starts after a
/// stop was requested, and the result of a check that was interrupted by
/// the shutdown (its `act` was terminated) never reaches the queue.
fn guarded_check(
    ctx: &Context,
    workdir: &Path,
    commit: &str,
    opts: &CheckOptions,
) -> Result<CheckResult> {
    hold_if_stopping();
    let result = engine::check_commit(ctx, workdir, commit, opts);
    hold_if_stopping();
    result
}

fn spawn_lane(
    shared: &Arc<Shared>,
    lane: &Arc<Lane>,
    pass: fn(&Shared, &Context) -> Result<()>,
) -> Result<()> {
    let shared = Arc::clone(shared);
    let lane = Arc::clone(lane);
    std::thread::Builder::new()
        .name(format!("git-land-{}", lane.name))
        .spawn(move || loop {
            let ticket = lane.next();
            hold_if_stopping();
            lane.busy.store(true, Ordering::SeqCst);
            shared.stage(lane.name, || pass(&shared, &shared.context()));
            lane.busy.store(false, Ordering::SeqCst);
            hold_if_stopping();
            lane.finish(ticket);
        })
        .map(|_| ())
        .map_err(|err| Error::io("cannot start a runner thread", err))
}

/// One pass of the check lane.
fn check_pass(shared: &Shared, ctx: &Context) -> Result<()> {
    let limits = Limits {
        settle_seconds: ctx.config.watch.settle_seconds,
        ..Limits::default()
    };
    let summary = worker::run_pending_with(ctx, &limits, &guarded_check)?;
    match &summary.docker_down {
        Some(outage) => shared.complain(
            "docker",
            &format!(
                "Docker is not running: nothing is checked and everything stays queued until it is ({})",
                outage.why
            ),
        ),
        None => shared.ok("docker"),
    }
    let recovery = &summary.recovery;
    for branch in &recovery.requeued {
        shared.event(
            "requeue",
            &[("branch", branch), ("reason", "its check was interrupted")],
        );
    }
    for branch in &recovery.gave_up {
        shared.event(
            "requeue",
            &[
                ("branch", branch),
                ("reason", "its check was interrupted too often: unknown"),
            ],
        );
    }
    for pid in &recovery.stopped_processes {
        shared.event(
            "cleanup",
            &[("what", "leftover act process"), ("pid", &pid.to_string())],
        );
    }
    for path in &recovery.removed_worktrees {
        shared.event(
            "cleanup",
            &[
                ("what", "leftover scratch worktree"),
                ("path", &path.to_string_lossy()),
            ],
        );
    }
    // Stored verdicts show up in the journal; the rest is only known here.
    for check in &summary.checks {
        let (result, why) = match &check.outcome {
            Outcome::Verdict(_) => continue,
            Outcome::Discarded => (
                "discarded",
                "the branch moved or left the queue".to_string(),
            ),
            Outcome::Retry(why) => ("retry", why.clone()),
            Outcome::GaveUp(why) => ("gave-up", why.clone()),
        };
        shared.event(
            "check",
            &[
                ("branch", &check.branch),
                ("commit", short(&check.commit)),
                ("result", result),
                ("reason", &why),
            ],
        );
    }
    for warning in recovery.warnings.iter().chain(&summary.warnings) {
        shared.event("warning", &[("stage", "check"), ("message", warning)]);
    }
    Ok(())
}

/// One pass of the trigger lane.
fn trigger_pass(_shared: &Shared, ctx: &Context) -> Result<()> {
    // What it assembled shows up in the journal.
    batch::on_pool_changed_with(ctx, &guarded_check).map(|_| ())
}

/// One pass of the handoff lane: one step of plan 05.
fn handoff_pass(shared: &Shared, ctx: &Context) -> Result<()> {
    // Asked for before GitHub refused.
    if !shared.bounded && guard(&shared.pace).quiet(Instant::now()) {
        return Ok(());
    }
    let follow_now = |handoff: &crate::handoff::Handoff| {
        // Counted iterations look every time, like everything they do.
        shared.bounded
            || handoff.pr_number.is_none_or(|number| {
                guard(&shared.pace).look(number, handoff.status, Instant::now())
            })
    };
    let step = seam::step(ctx, &follow_now);
    let refusal = match &step {
        Ok(step) => step
            .warnings
            .iter()
            .chain(&step.blocked)
            .find(|text| pace::is_rate_limit(text))
            .cloned(),
        Err(err) => Some(err.to_string()).filter(|text| pace::is_rate_limit(text)),
    };
    if let Some(why) = refusal {
        let wait = guard(&shared.pace).refused(Instant::now());
        shared.complain(
            "github-rate-limit",
            &format!(
                "GitHub refuses more requests for now; it is left alone for {} minutes ({why})",
                wait.as_secs() / 60
            ),
        );
    } else if step.as_ref().is_ok_and(|step| !step.followed.is_empty()) {
        guard(&shared.pace).answered();
        shared.ok("github-rate-limit");
    }
    let step = step?;
    for (number, outcome) in &step.followed {
        guard(&shared.pace).found(*number, outcome, Instant::now());
    }
    for note in &step.notes {
        shared.event("handoff-note", &[("message", note)]);
    }
    if step.warnings.is_empty() {
        shared.ok("handoff-warnings");
    } else {
        shared.complain("handoff-warnings", &step.warnings.join("; "));
    }
    match step.blocked {
        // Nothing can be sent until someone fixes it: an error with a
        // growing pause, like any other.
        Some(why) => Err(Error::other(format!("nothing was sent: {why}"))),
        None => Ok(()),
    }
}

/// Watches for checks that are in flight while no `act` runs: what a
/// machine-wide act lock held elsewhere (another repository's git-land,
/// or the leftover `act` of one that was killed) looks like from here.
struct Stall {
    /// Since when work is in flight without an `act` process.
    since: Option<Instant>,
    /// Logged when the wait is this long; doubles with every line.
    next_line: Duration,
    last_probe: Instant,
    threshold: Duration,
}

impl Stall {
    fn new() -> Stall {
        let threshold = std::env::var(ENV_CHECK_STALL_SECONDS)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map_or(DEFAULT_CHECK_STALL, Duration::from_secs);
        Stall {
            since: None,
            next_line: threshold,
            last_probe: Instant::now(),
            threshold,
        }
    }

    fn reset(&mut self) {
        self.since = None;
        self.next_line = self.threshold;
    }
}

/// The main thread's state.
struct Runner {
    shared: Arc<Shared>,
    check_lane: Arc<Lane>,
    trigger_lane: Arc<Lane>,
    handoff_lane: Arc<Lane>,
    stall: Stall,
    journal: Journal,
    seen: Seen,
    /// Iterations since the last handoff step.
    since_handoff: u32,
    /// Keeps this process's worker identity (and with it the names of its
    /// scratch checkouts) the same for the whole run.
    owner: Arc<Owner>,
    _instance: InstanceLock,
}

/// `git land run`: see the module documentation.
pub fn run(ctx: &Context, options: &RunOptions) -> Result<ExitCode> {
    let state = ctx.state();
    state.ensure()?;
    let instance = InstanceLock::acquire(ctx)?;
    signals::install();

    let clock_file = std::env::var_os(ENV_NOW_FILE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let shared = Arc::new(Shared {
        base: ctx.clone(),
        config: Mutex::new(ctx.config.clone()),
        clock: Mutex::new(ctx.clock.clone()),
        clock_file,
        log: Logger::new(&state.logs_dir()),
        pace: Mutex::new(Pace::from_env()),
        troubles: Mutex::new(HashMap::new()),
        bounded: options.max_iterations.is_some(),
        poll_override: options.poll_ms.map(Duration::from_millis),
    });
    {
        // What an assembly is about to do. Without this a fetch that hangs
        // would leave no trace at all.
        let shared = Arc::downgrade(&shared);
        batch::set_notice(move |text| {
            if let Some(shared) = shared.upgrade() {
                shared.event("assembly", &[("message", text)]);
            }
        });
    }
    // Before the first line, so it carries the right time.
    let first = shared.context();
    shared.event(
        "start",
        &[
            ("pid", &std::process::id().to_string()),
            ("version", env!("CARGO_PKG_VERSION")),
            ("repo", &ctx.repo.worktree_root.to_string_lossy()),
            (
                "iterations",
                &options
                    .max_iterations
                    .map_or_else(|| "unlimited".to_string(), |max| max.to_string()),
            ),
            ("watch", &first.config.watch.branches.join(",")),
        ],
    );

    let mut runner = Runner {
        check_lane: Lane::new("check"),
        trigger_lane: Lane::new("trigger"),
        handoff_lane: Lane::new("handoff"),
        stall: Stall::new(),
        journal: Journal::default(),
        seen: Seen::load(state.root()),
        since_handoff: 0,
        owner: Owner::for_process(ctx)?,
        _instance: instance,
        shared,
    };
    spawn_lane(&runner.shared, &runner.check_lane, check_pass)?;
    spawn_lane(&runner.shared, &runner.trigger_lane, trigger_pass)?;
    spawn_lane(&runner.shared, &runner.handoff_lane, handoff_pass)?;

    runner.recover(&first);
    let mut iterations: u64 = 0;
    loop {
        if signals::stopping() {
            runner.shutdown();
        }
        if options.max_iterations.is_some_and(|max| iterations >= max) {
            break;
        }
        if !ctx.repo.common_dir.join("HEAD").is_file() {
            // Moved or deleted. Going on would create its state directory
            // again; the service manager may try later.
            eprintln!(
                "git-land: {} is gone; the runner stops. If the repository was moved, run `git land run --install` in its new place",
                ctx.repo.common_dir.display()
            );
            std::process::exit(i32::from(crate::exit::ERROR));
        }
        runner.iteration();
        iterations += 1;
        if options.max_iterations.is_some_and(|max| iterations >= max) {
            break;
        }
        runner.nap();
    }
    if signals::stopping() {
        runner.shutdown();
    }
    runner.shared.event(
        "stop",
        &[
            ("reason", "iteration limit"),
            ("iterations", &iterations.to_string()),
        ],
    );
    Ok(ExitCode::SUCCESS)
}

impl Runner {
    /// Sleep one tick, in slices, so a signal is noticed quickly.
    fn nap(&self) {
        let until = Instant::now() + self.shared.tick();
        while !signals::stopping() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// Start-up recovery.
    fn recover(&mut self, ctx: &Context) {
        let shared = Arc::clone(&self.shared);
        // What recovery changes is logged against the state it found.
        shared.stage("journal", || self.journal.baseline(ctx));
        // Checks first: `worker::recover` finds the `act` processes of a
        // killed runner through what that runner left in the state
        // directory, which the scratch clean-up removes.
        shared.stage("recovery-checks", || {
            let recovery = worker::recover(ctx)?;
            for branch in &recovery.requeued {
                shared.event(
                    "requeue",
                    &[("branch", branch), ("reason", "its check was interrupted")],
                );
            }
            for branch in &recovery.gave_up {
                shared.event(
                    "requeue",
                    &[
                        ("branch", branch),
                        ("reason", "its check was interrupted too often: unknown"),
                    ],
                );
            }
            for pid in &recovery.stopped_processes {
                shared.event(
                    "cleanup",
                    &[("what", "leftover act process"), ("pid", &pid.to_string())],
                );
            }
            for path in &recovery.removed_worktrees {
                shared.event(
                    "cleanup",
                    &[
                        ("what", "leftover scratch worktree"),
                        ("path", &path.to_string_lossy()),
                    ],
                );
            }
            for warning in &recovery.warnings {
                shared.event("warning", &[("stage", "recovery"), ("message", warning)]);
            }
            Ok(())
        });
        shared.stage("recovery-scratch", || {
            let cleanup = worktree::cleanup_orphans(ctx)?;
            for path in &cleanup.removed {
                shared.event(
                    "cleanup",
                    &[
                        ("what", "leftover scratch worktree"),
                        ("path", &path.to_string_lossy()),
                    ],
                );
            }
            for (path, why) in &cleanup.failed {
                shared.event(
                    "warning",
                    &[
                        ("stage", "recovery"),
                        (
                            "message",
                            &format!("cannot remove {}: {why}", path.display()),
                        ),
                    ],
                );
            }
            Ok(())
        });
        shared.stage("recovery-batches", || {
            for batch in batch::recover(ctx)? {
                shared.event(
                    "cleanup",
                    &[
                        ("what", "half-assembled batch"),
                        ("id", &batch.id.to_string()),
                    ],
                );
            }
            Ok(())
        });
        if self.handoff(ctx, true) {
            self.log_changes(ctx);
        }
    }

    /// One iteration; see the module documentation.
    fn iteration(&mut self) {
        let shared = Arc::clone(&self.shared);
        let mut ctx = shared.context();

        shared.stage("pickup", || {
            let before = self.seen.clone();
            let result = pickup::run(&ctx, &mut self.seen);
            if self.seen != before {
                self.seen.save(ctx.state().root())?;
            }
            for event in result? {
                match event {
                    pickup::Event::PickedUp {
                        branch,
                        commit,
                        how,
                    } => shared.event(
                        "pickup",
                        &[
                            ("branch", &branch),
                            ("commit", short(&commit)),
                            ("how", how),
                        ],
                    ),
                    pickup::Event::Waiting {
                        branch,
                        commit,
                        reason,
                    } => shared.event(
                        "waiting",
                        &[
                            ("branch", &branch),
                            ("commit", short(&commit)),
                            ("reason", &reason),
                        ],
                    ),
                }
            }
            Ok(())
        });

        if shared.bounded {
            // In order, each to its end: what the checks made green is
            // there for the triggers, what they assembled for the handoff.
            // The log is brought up to date after each, so it shows the
            // states in between (`green` before `batched`, `ready`
            // before `handed-off`).
            for lane in [Arc::clone(&self.check_lane), Arc::clone(&self.trigger_lane)] {
                if !lane.wait(lane.request()) {
                    return;
                }
                self.log_changes(&ctx);
            }
            ctx = shared.context();
        } else {
            self.check_lane.request();
            self.trigger_lane.request();
            self.watch_for_stall(&ctx);
        }
        if signals::stopping() || !self.handoff(&ctx, false) {
            return;
        }
        self.log_changes(&ctx);
    }

    /// Ask the handoff lane for a step when one is due: always when
    /// `force` or when iterations are counted, else while there is open
    /// work and every [`IDLE_HANDOFF_TICKS`] iterations. With counted
    /// iterations the step is waited for; false when a stop came first.
    fn handoff(&mut self, ctx: &Context, force: bool) -> bool {
        if !self.shared.bounded && guard(&self.shared.pace).quiet(Instant::now()) {
            return true;
        }
        let due = force
            || self.shared.bounded
            || self.since_handoff >= IDLE_HANDOFF_TICKS
            || seam::has_open_work(ctx);
        if !due {
            self.since_handoff = self.since_handoff.saturating_add(1);
            return true;
        }
        self.since_handoff = 0;
        let ticket = self.handoff_lane.request();
        !self.shared.bounded || self.handoff_lane.wait(ticket)
    }

    /// Say so in the log when a check of this runner, or the final run of
    /// a batch, has been in flight for a while with no `act` process of
    /// this runner running. Looked at once a second at most; logged at
    /// the threshold and then at twice, four times ... that wait.
    fn watch_for_stall(&mut self, ctx: &Context) {
        if self.stall.last_probe.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.stall.last_probe = Instant::now();
        let token = self.owner.token().to_string();
        let mut waiting: Vec<String> = Vec::new();
        let found = (|| -> Result<()> {
            let queue = Queue::open(ctx)?;
            for entry in queue.list(Some(State::Checking))? {
                if entry.worker_token.as_deref() == Some(token.as_str()) {
                    waiting.push(entry.branch);
                }
            }
            for item in batch::recent(queue.conn(), 20)? {
                if item.state == batch::BatchState::Assembling {
                    waiting.push(format!("batch {}", item.id));
                }
            }
            Ok(())
        })();
        if found.is_err() || waiting.is_empty() || !act_children().is_empty() {
            self.stall.reset();
            return;
        }
        let since = *self.stall.since.get_or_insert_with(Instant::now);
        let waited = since.elapsed();
        if waited < self.stall.next_line {
            return;
        }
        self.stall.next_line = self.stall.next_line.max(Duration::from_secs(1)) * 2;
        let lock = if ctx.config.act.machine_lock {
            format!(
                "; probably waiting for the machine-wide act lock {} (another git-land on this \
                 machine is checking, or a leftover act of one that was killed holds it: \
                 look for act processes)",
                engine::runner::MachineLock::path().display()
            )
        } else {
            String::new()
        };
        self.shared.event(
            "waiting",
            &[
                ("stage", "check"),
                ("for", &waiting.join(",")),
                ("seconds", &waited.as_secs().to_string()),
                (
                    "reason",
                    &format!("in flight, but no act process of this runner is running{lock}"),
                ),
            ],
        );
    }

    fn log_changes(&mut self, ctx: &Context) {
        let shared = Arc::clone(&self.shared);
        shared.stage("journal", || {
            for line in self.journal.sweep(ctx)? {
                let fields: Vec<(&str, &str)> = line
                    .fields
                    .iter()
                    .map(|(key, value)| (*key, value.as_str()))
                    .collect();
                shared.event(line.event, &fields);
            }
            Ok(())
        });
    }

    /// Stop after a signal: end `act`, give the interrupted entries back,
    /// remove this process's scratch checkouts, exit 0. The lane threads
    /// are held by [`hold_if_stopping`] or blocked on the state lock; the
    /// process ends under them.
    fn shutdown(&mut self) -> ! {
        let shared = Arc::clone(&self.shared);
        // No thread starts anything in a scratch checkout any more, and
        // one that is in a git command there does not go on after it.
        gate::close();
        shared.event("stopping", &[("signal", signals::name())]);
        let ctx = shared.context();
        // A handoff step in flight gets a moment to finish what it is
        // doing (a push, a `gh` call). Cut short it is no worse than a
        // crash at that point, which the next step repairs.
        let begun = Instant::now();
        while self.handoff_lane.busy.load(Ordering::SeqCst) && begun.elapsed() < HANDOFF_GRACE {
            std::thread::sleep(Duration::from_millis(20));
        }
        let cut_short = self.handoff_lane.busy.load(Ordering::SeqCst);
        // From here on no thread of this process can store a result:
        // storing needs this lock.
        let lock = ctx.lock();
        if let Err(err) = &lock {
            shared.event(
                "warning",
                &[("stage", "shutdown"), ("message", &err.to_string())],
            );
        }
        let stopped = stop_act_children();
        let token = self.owner.token().to_string();
        let mut requeued = 0usize;
        let released = (|| -> Result<()> {
            let queue = Queue::open(&ctx)?;
            for entry in queue.list(Some(State::Checking))? {
                if entry.worker_token.as_deref() != Some(token.as_str()) {
                    continue;
                }
                let claim = Claim {
                    id: entry.id,
                    branch: entry.branch.clone(),
                    commit: entry.commit.clone(),
                    claim_no: entry.claim_no,
                    attempt: entry.attempts,
                };
                // Back to `queued` at the same commit, attempts reset:
                // being stopped says nothing about the commit.
                if queue
                    .release(
                        &claim,
                        Release::Moved(&entry.commit),
                        "the runner was stopped",
                    )?
                    .applied()
                {
                    requeued += 1;
                    shared.event(
                        "requeue",
                        &[
                            ("branch", &entry.branch),
                            ("commit", short(&entry.commit)),
                            ("reason", "the runner was stopped during its check"),
                        ],
                    );
                }
            }
            Ok(())
        })();
        if let Err(err) = released {
            shared.event(
                "warning",
                &[("stage", "shutdown"), ("message", &err.to_string())],
            );
        }
        // Whatever else this process started and nobody waits for any
        // more (a `gh` or `git` that hangs).
        for child in children().into_iter().filter(|child| !child.zombie) {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &child.pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        // Deleting a checkout under a thread that works in it is not only
        // untidy: see `crate::git::gate`.
        if gate::drained(SCRATCH_GRACE) {
            let prefix = format!("w-{token}-");
            if let Ok(entries) = std::fs::read_dir(ctx.state().worktrees_dir()) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(&prefix) {
                        let _ = std::fs::remove_dir_all(entry.path());
                    }
                }
            }
        } else {
            shared.event(
                "warning",
                &[
                    ("stage", "shutdown"),
                    (
                        "message",
                        "a git command in a scratch checkout does not end; the next start removes the checkout",
                    ),
                ],
            );
        }
        let mut fields = vec![
            ("reason", signals::name().to_string()),
            ("act_stopped", stopped.to_string()),
            ("requeued", requeued.to_string()),
        ];
        if cut_short {
            fields.push(("handoff", "cut short".to_string()));
        }
        let fields: Vec<(&str, &str)> = fields
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        shared.event("stop", &fields);
        // Explicit: `exit` runs no destructors.
        let _ = self._instance.file.set_len(0);
        drop(lock);
        std::process::exit(0);
    }
}

/// A child process of this one.
struct ChildProcess {
    pid: u32,
    /// Leads a process group of its own.
    leads_group: bool,
    zombie: bool,
}

/// The direct children of this process (without the `ps` that lists them).
fn children() -> Vec<ChildProcess> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid=,stat="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let me = std::process::id();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid: u32 = parts.next()?.parse().ok()?;
            let parent: u32 = parts.next()?.parse().ok()?;
            let group: u32 = parts.next()?.parse().ok()?;
            let stat = parts.next().unwrap_or("");
            (parent == me).then_some(ChildProcess {
                pid,
                leads_group: group == pid,
                zombie: stat.starts_with('Z'),
            })
        })
        .collect()
}

/// Live children that lead a process group of their own. Only the verdict
/// engine starts such children: each is one `act`.
fn act_children() -> Vec<u32> {
    children()
        .into_iter()
        .filter(|child| child.leads_group && !child.zombie)
        .map(|child| child.pid)
        .collect()
}

fn signal_group(group: u32, signal: &str) {
    let _ = Command::new("/bin/kill")
        .args([format!("-{signal}"), "--".to_string(), format!("-{group}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// End every `act` this process started: SIGTERM to its group (`act`
/// removes its containers then), SIGKILL after the grace period. Keeps
/// looking until none has been there for a moment, because a thread that
/// was between two runs may still start one. Returns how many were ended.
fn stop_act_children() -> usize {
    let grace = std::env::var(ENV_KILL_GRACE_SECONDS)
        .ok()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map_or(DEFAULT_KILL_GRACE, Duration::from_secs_f64);
    let begun = Instant::now();
    let mut signalled = BTreeSet::new();
    let mut killed = BTreeSet::new();
    let mut quiet = 0;
    while quiet < 4 && begun.elapsed() < grace + Duration::from_secs(5) {
        let children = act_children();
        if children.is_empty() {
            quiet += 1;
        } else {
            quiet = 0;
        }
        let hard = begun.elapsed() >= grace;
        for child in children {
            if signalled.insert(child) {
                signal_group(child, "TERM");
            }
            if hard && killed.insert(child) {
                signal_group(child, "KILL");
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signalled.len()
}
