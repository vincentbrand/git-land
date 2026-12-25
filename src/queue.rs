//! Queue — owned by **plan 03**.
//!
//! One row per branch, recorded at a commit, moving through the states
//!
//! ```text
//! queued ──► checking ──► green ──► batched ──► landed
//!                     ├─► red       (held locally, reported)
//!                     └─► unknown ─► regular ──► landed
//!            green/unknown ─► conflict | red ("fails in combination")
//! ```
//!
//! # How to use it (plans 04, 05, 06)
//!
//! ```ignore
//! let queue = Queue::open(ctx)?;                 // own connection, ctx clock
//! for entry in queue.pool()? { ... }             // green, not held, oldest green first
//! queue.set_batched(&entry.branch, &entry.commit, batch_id)?.require()?;
//! ```
//!
//! Rules every caller can rely on:
//!
//! - **An entry is tied to a commit.** Every mutator that acts on behalf of
//!   a batch or a handoff takes `(branch, commit)` and is *rejected*
//!   ([`Transition::Rejected`]) when the entry is gone, has moved to another
//!   commit, or is in a state the transition is not allowed from. A
//!   rejection is a normal answer, not an error: the entry changed under
//!   you (the agent re-added or removed it), drop it from what you are
//!   doing. Use [`Transition::require`] where a rejection is a bug.
//! - **[`State::can_transition`] is the whole state machine** and the
//!   private `transition` function is the only code that changes `state`.
//! - **Every call is atomic** (one `BEGIN IMMEDIATE` transaction, safe
//!   across processes and threads). To make several calls atomic together
//!   wrap them in [`Queue::atomic`]. The queue never takes the file lock
//!   [`crate::Context::lock`] itself, so calling it while you hold that
//!   lock is fine. Take the file lock yourself when a decision combines
//!   git state with queue state (resolve a branch, then write).
//! - **Times** are unix seconds from [`crate::Context::clock`].
//! - **`verdict` is the result of the branch's own check** and is kept when
//!   the state later changes (a branch that is `red` "in combination" still
//!   has `verdict = green`). Nothing here ever invents a green verdict.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::clock::Clock;
use crate::context::Context;
use crate::engine::{CheckResult, JobResult, Verdict};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::state::db::Migration;

/// Tables owned by this module. Registered in
/// [`crate::state::db::REGISTRY`]; append `(id, sql)` pairs here.
pub const MIGRATIONS: &[Migration] = &[
    (
        "queue-001-entries",
        "CREATE TABLE queue_entries (
         id               INTEGER PRIMARY KEY AUTOINCREMENT,
         branch           TEXT    NOT NULL UNIQUE,
         commit_sha       TEXT    NOT NULL,
         state            TEXT    NOT NULL CHECK (state IN
             ('queued','checking','green','red','unknown','conflict','batched','landed','regular')),
         verdict          TEXT    CHECK (verdict IN ('green','red','unknown')),
         reason           TEXT,
         jobs_json        TEXT,
         failing_job      TEXT,
         failing_step     TEXT,
         log_path         TEXT,
         tree             TEXT,
         held             INTEGER NOT NULL DEFAULT 0,
         hold_reason      TEXT,
         batch_id         INTEGER,
         added_at         INTEGER NOT NULL,
         queued_at        INTEGER NOT NULL,
         state_changed_at INTEGER NOT NULL,
         green_at         INTEGER,
         green_seq        INTEGER,
         attempts         INTEGER NOT NULL DEFAULT 0,
         claim_no         INTEGER NOT NULL DEFAULT 0,
         worker_pid       INTEGER,
         worker_token     TEXT,
         check_started_at INTEGER
     );
     CREATE INDEX queue_entries_state ON queue_entries (state);
     CREATE TABLE queue_checks (
         id          INTEGER PRIMARY KEY AUTOINCREMENT,
         branch      TEXT    NOT NULL,
         commit_sha  TEXT    NOT NULL,
         verdict     TEXT    NOT NULL CHECK (verdict IN ('green','red','unknown')),
         reason      TEXT,
         cached      INTEGER NOT NULL DEFAULT 0,
         duration_ms INTEGER NOT NULL DEFAULT 0,
         started_at  INTEGER,
         finished_at INTEGER NOT NULL
     );
     CREATE INDEX queue_checks_finished ON queue_checks (finished_at);",
    ),
    (
        // When the sweep last moved a queued entry to another commit, unix
        // seconds; NULL when nobody has to wait for the branch to be quiet.
        "queue-002-moved-at",
        "ALTER TABLE queue_entries ADD COLUMN moved_at INTEGER;",
    ),
];

/// How often one commit of a branch is tried before the queue gives up and
/// stores `unknown`: counts checks that ended without a verdict (the
/// engine returned an error) and checks whose worker died.
pub const MAX_CHECK_ATTEMPTS: u32 = 3;

/// Where an entry is in its life. Stored and printed in lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Waiting for a worker.
    Queued,
    /// A worker is checking it right now.
    Checking,
    /// Checked green on its own commit; in the batch pool unless held.
    Green,
    /// Held locally: its own check was red, or it "fails in combination".
    Red,
    /// Could not be judged locally; takes the regular path (plan 05).
    Unknown,
    /// Could not be merged into a batch; held like red.
    Conflict,
    /// Part of a ready batch (`batch_id`).
    Batched,
    /// Merged into the target branch.
    Landed,
    /// Handed to GitHub as an ordinary PR (plan 05).
    Regular,
}

impl State {
    /// Every state, in display order.
    pub const ALL: [State; 9] = [
        State::Queued,
        State::Checking,
        State::Green,
        State::Red,
        State::Unknown,
        State::Conflict,
        State::Batched,
        State::Regular,
        State::Landed,
    ];

    /// The lowercase name used in the database, in JSON and on screen.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Checking => "checking",
            State::Green => "green",
            State::Red => "red",
            State::Unknown => "unknown",
            State::Conflict => "conflict",
            State::Batched => "batched",
            State::Landed => "landed",
            State::Regular => "regular",
        }
    }

    /// The state machine. `true` when an entry may go from `self` to `to`.
    ///
    /// | From | To |
    /// |---|---|
    /// | queued | checking |
    /// | checking | green, red, unknown (verdict), queued (discarded / interrupted) |
    /// | green | batched, conflict, red (in combination), regular (split), queued |
    /// | unknown | regular, batched (`unknown_joins_batch`), conflict, red, queued |
    /// | red | queued |
    /// | conflict | queued |
    /// | batched | landed, green / unknown (returned, by its own verdict) |
    /// | regular | landed, queued |
    /// | landed | queued |
    ///
    /// `→ queued` always means "check again", normally at a new commit.
    /// Nothing leaves `batched` except through the batch: the commit is in
    /// flight and has to land or come back first.
    pub fn can_transition(self, to: State) -> bool {
        use State::*;
        matches!(
            (self, to),
            (Queued, Checking)
                | (Checking, Green | Red | Unknown | Queued)
                | (Green, Batched | Conflict | Red | Regular | Queued)
                | (Unknown, Regular | Batched | Conflict | Red | Queued)
                | (Red, Queued)
                | (Conflict, Queued)
                | (Batched, Landed | Green | Unknown)
                | (Regular, Landed | Queued)
                | (Landed, Queued)
        )
    }

    /// States whose verdict goes stale when the branch moves: the entry is
    /// re-queued at the new commit by [`Queue::requeue_stale`]. `queued`
    /// entries simply follow the branch. `batched`, `regular` and `landed`
    /// are left alone (their commit already left the queue); they are
    /// re-queued by an explicit `add`.
    pub fn follows_branch(self) -> bool {
        matches!(
            self,
            State::Queued
                | State::Checking
                | State::Green
                | State::Red
                | State::Unknown
                | State::Conflict
        )
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for State {
    type Err = Error;

    fn from_str(text: &str) -> Result<State> {
        State::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .ok_or_else(|| Error::State(format!("invalid queue state `{text}`")))
    }
}

/// One branch in the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// Row id. Stable while the entry exists; `remove` + `add` gives a new one.
    pub id: i64,
    /// Short branch name (`agent/foo`). Unique.
    pub branch: String,
    /// Full SHA the entry is tied to.
    pub commit: String,
    pub state: State,
    /// Result of the branch's own check at `commit`; `None` until checked.
    pub verdict: Option<Verdict>,
    /// Why the entry is red, unknown or a conflict. One line.
    pub reason: Option<String>,
    /// Per-job results of the last check (of the combined run for a branch
    /// that is red in combination, when plan 04 supplied one).
    pub jobs: Vec<JobResult>,
    /// `job_id` of the first red job.
    pub failing_job: Option<String>,
    /// The step of that job that failed.
    pub failing_step: Option<String>,
    /// Full `act` output of the check.
    pub log_path: Option<PathBuf>,
    /// Tree id of `commit`, as reported by the engine.
    pub tree: Option<String>,
    /// Held entries stay `green` / `unknown` but are not in [`Queue::pool`]
    /// (plan 05 holds the members of a batch that failed on GitHub).
    pub held: bool,
    pub hold_reason: Option<String>,
    /// The batch the entry is in (`batched`) or was last returned from.
    /// Cleared when the entry is re-queued.
    pub batch_id: Option<i64>,
    /// When the branch first entered the queue.
    pub added_at: i64,
    /// When it last became `queued`; the worker takes the oldest first.
    pub queued_at: i64,
    /// When `state` last changed.
    pub state_changed_at: i64,
    /// When the entry turned green. Pool order is `(green_at, green_seq)`.
    pub green_at: Option<i64>,
    /// Strictly increasing per green verdict; breaks ties within a second.
    pub green_seq: Option<i64>,
    /// Checks started for this commit (see [`MAX_CHECK_ATTEMPTS`]).
    pub attempts: u32,
    /// Total claims of this row; identifies one claim (see [`Claim`]).
    pub claim_no: i64,
    /// The worker checking the entry, while `checking`.
    pub worker_pid: Option<u32>,
    pub worker_token: Option<String>,
    pub check_started_at: Option<i64>,
}

impl Entry {
    /// True when the entry is in the batch pool: green and not held.
    pub fn in_pool(&self) -> bool {
        self.state == State::Green && !self.held
    }

    /// First seven characters of the commit, for messages.
    pub fn short_commit(&self) -> &str {
        short(&self.commit)
    }
}

/// First seven characters of a SHA, for messages.
pub fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The identity of a worker process, stored with every claim so a later
/// start can tell whether the worker is still alive (see
/// [`crate::worktree::Owner`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerId {
    /// Liveness token of the process.
    pub token: String,
    pub pid: u32,
}

/// The right to finish one check: returned by [`Queue::next_queued`], handed
/// back to [`Queue::record_verdict`], [`Queue::record_unknown`] or
/// [`Queue::release`]. It dies as soon as the entry is removed, re-added at
/// a new commit, re-queued as stale or recovered from a dead worker; the
/// finishing call is then rejected and the result must be thrown away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub id: i64,
    pub branch: String,
    /// The commit to check.
    pub commit: String,
    /// `claim_no` of the entry at claim time.
    pub claim_no: i64,
    /// 1 for the first check of this commit.
    pub attempt: u32,
}

/// Why a transition did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// No entry for the branch (removed, or never added).
    NotFound,
    /// The entry is tied to another commit now.
    Moved { current: String },
    /// The claim is no longer valid (see [`Claim`]).
    ClaimLost,
    /// The state machine does not allow it.
    Illegal { from: State, to: State },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::NotFound => f.write_str("the branch is not in the queue"),
            Rejection::Moved { current } => {
                write!(f, "the entry moved to commit {}", short(current))
            }
            Rejection::ClaimLost => f.write_str("the claim on the entry was lost"),
            Rejection::Illegal { from, to } => {
                write!(f, "an entry cannot go from {from} to {to}")
            }
        }
    }
}

/// The answer of every state-changing call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a rejected transition changed nothing; handle it or call .require()"]
pub enum Transition {
    /// Done; the entry as it is now.
    Applied(Box<Entry>),
    /// Nothing was changed.
    Rejected(Rejection),
}

impl Transition {
    pub fn applied(&self) -> bool {
        matches!(self, Transition::Applied(_))
    }

    /// The updated entry, or `None` when rejected.
    pub fn entry(self) -> Option<Entry> {
        match self {
            Transition::Applied(entry) => Some(*entry),
            Transition::Rejected(_) => None,
        }
    }

    /// Turn a rejection into an error, for callers that hold a guarantee
    /// that the transition must be possible.
    pub fn require(self) -> Result<Entry> {
        match self {
            Transition::Applied(entry) => Ok(*entry),
            Transition::Rejected(why) => Err(Error::State(format!("queue: {why}"))),
        }
    }
}

/// What [`Queue::add`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddOutcome {
    /// New entry, `queued`.
    Added(Entry),
    /// Already in the queue at this commit, whatever its state: nothing
    /// changed. (A red entry stays red until the branch moves.)
    Unchanged(Entry),
    /// Was `queued` at an older commit; now queued at the new one, keeping
    /// its place.
    Updated {
        entry: Entry,
        previous_commit: String,
    },
    /// Had a state at an older commit; back to `queued` at the new one.
    Requeued {
        entry: Entry,
        previous_state: State,
        previous_commit: String,
    },
    /// Part of a batch that is being handed off at another commit; nothing
    /// changed. Add it again once the batch has landed or come back.
    InBatch(Entry),
}

/// What [`Queue::remove`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed(Entry),
    NotFound,
    /// The entry is part of a batch in flight and was left in place.
    InBatch(Entry),
}

/// One change made by [`Queue::requeue_stale`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleEvent {
    /// The branch moved; the entry is `queued` at the new commit.
    Requeued {
        branch: String,
        previous_state: State,
        previous_commit: String,
        commit: String,
    },
    /// The branch no longer exists; the entry was dropped.
    Dropped {
        branch: String,
        previous_state: State,
        commit: String,
    },
}

/// One entry recovered by [`Queue::recover_dead`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub entry: Entry,
    /// False when the entry ran out of attempts and was stored as unknown.
    pub requeued: bool,
}

/// One finished check, for the savings report (plan 06).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckRecord {
    pub branch: String,
    pub commit: String,
    pub verdict: Verdict,
    pub reason: Option<String>,
    pub cached: bool,
    pub duration_ms: u64,
    pub started_at: Option<i64>,
    pub finished_at: i64,
}

/// What to do with a claimed entry whose check produced no verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release<'a> {
    /// The branch moved during the check: queue it at the new commit with
    /// a fresh attempt count.
    Moved(&'a str),
    /// Try the same commit again; the attempt stays counted.
    Retry,
}

const COLUMNS: &str = "id, branch, commit_sha, state, verdict, reason, jobs_json, failing_job, \
     failing_step, log_path, tree, held, hold_reason, batch_id, added_at, queued_at, \
     state_changed_at, green_at, green_seq, attempts, claim_no, worker_pid, worker_token, \
     check_started_at";

/// How the private `transition` finds its entry and what must hold.
enum Guard<'a> {
    /// The entry of `branch`, which must be at `commit`.
    At { branch: &'a str, commit: &'a str },
    /// The entry of `branch` at whatever commit it has.
    Branch(&'a str),
    /// The entry a claim was made on, which must still be that claim.
    Claim(&'a Claim),
    /// By row id, without further conditions.
    Id(i64),
}

/// Handle on the queue tables. Cheap to create; one per thread.
pub struct Queue {
    conn: Connection,
    clock: Clock,
}

impl Queue {
    /// Open the queue of the repository of `ctx` (creates the state
    /// directory and database if needed) with the context's clock.
    pub fn open(ctx: &Context) -> Result<Queue> {
        Ok(Queue {
            conn: ctx.open_db()?,
            clock: ctx.clock.clone(),
        })
    }

    /// A queue on an already opened, migrated connection.
    pub fn new(conn: Connection, clock: Clock) -> Queue {
        Queue { conn, clock }
    }

    /// The underlying connection, for callers that keep their own tables
    /// consistent with the queue inside [`Queue::atomic`].
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn now(&self) -> i64 {
        self.clock.now()
    }

    /// Run `work` in one transaction: everything it does through this queue
    /// (and through [`Queue::conn`]) is committed together, or rolled back
    /// when it returns an error. Nests (inner calls become savepoints).
    /// The transaction takes SQLite's write lock at once, so keep `work`
    /// short: no git, no `act`.
    pub fn atomic<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let nested = !self.conn.is_autocommit();
        self.conn.execute_batch(if nested {
            "SAVEPOINT queue_atomic"
        } else {
            "BEGIN IMMEDIATE"
        })?;
        match work() {
            Ok(value) => {
                self.conn.execute_batch(if nested {
                    "RELEASE queue_atomic"
                } else {
                    "COMMIT"
                })?;
                Ok(value)
            }
            Err(err) => {
                // Keep the original error; a failed rollback changes nothing
                // about what the caller has to know.
                let _ = self.conn.execute_batch(if nested {
                    "ROLLBACK TO queue_atomic; RELEASE queue_atomic"
                } else {
                    "ROLLBACK"
                });
                Err(err)
            }
        }
    }

    // ---- reading -----------------------------------------------------------

    /// The entry of `branch`, if any.
    pub fn get(&self, branch: &str) -> Result<Option<Entry>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM queue_entries WHERE branch = ?1"),
                [branch],
                read_entry,
            )
            .optional()?)
    }

    /// The entry with row id `id`, if any.
    pub fn get_by_id(&self, id: i64) -> Result<Option<Entry>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM queue_entries WHERE id = ?1"),
                [id],
                read_entry,
            )
            .optional()?)
    }

    /// All entries, or only those in `state`, in the order they were added.
    pub fn list(&self, state: Option<State>) -> Result<Vec<Entry>> {
        match state {
            Some(state) => self.select("WHERE state = ?1 ORDER BY added_at, id", [state.as_str()]),
            None => self.select("ORDER BY added_at, id", []),
        }
    }

    /// The batch pool: entries that are `green` and not held, ordered by
    /// when they turned green (oldest first).
    ///
    /// The pool is as fresh as the last stale sweep. Before assembling a
    /// batch, call [`Queue::requeue_stale`] (under
    /// [`crate::Context::lock`]) so branches that moved since their check
    /// are out, and pass each entry's `commit` (not the branch name) to
    /// git and back to [`Queue::set_batched`].
    pub fn pool(&self) -> Result<Vec<Entry>> {
        self.select(
            "WHERE state = 'green' AND held = 0 ORDER BY green_at, green_seq, id",
            [],
        )
    }

    /// Entries whose `batch_id` is `batch_id` (members while `batched`, and
    /// returned members until they are re-queued), in pool order.
    pub fn batch_members(&self, batch_id: i64) -> Result<Vec<Entry>> {
        self.select(
            "WHERE batch_id = ?1 ORDER BY green_at, green_seq, id",
            [batch_id],
        )
    }

    /// Number of entries per state (states without entries are absent).
    pub fn counts(&self) -> Result<HashMap<State, usize>> {
        let mut statement = self
            .conn
            .prepare("SELECT state, count(*) FROM queue_entries GROUP BY state")?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut counts = HashMap::new();
        for (state, count) in rows {
            counts.insert(state.parse::<State>()?, usize::try_from(count).unwrap_or(0));
        }
        Ok(counts)
    }

    /// Finished checks (one row per stored verdict, newest last), optionally
    /// only those finished at or after `since`. Rows survive `remove` and
    /// re-queueing, so this is the history for the report (plan 06).
    pub fn check_history(&self, since: Option<i64>) -> Result<Vec<CheckRecord>> {
        let mut statement = self.conn.prepare(
            "SELECT branch, commit_sha, verdict, reason, cached, duration_ms, started_at, finished_at
             FROM queue_checks WHERE finished_at >= ?1 ORDER BY id",
        )?;
        let rows = statement
            .query_map([since.unwrap_or(i64::MIN)], |row| {
                Ok(CheckRecord {
                    branch: row.get(0)?,
                    commit: row.get(1)?,
                    verdict: parse_column(2, &row.get::<_, String>(2)?)?,
                    reason: row.get(3)?,
                    cached: row.get(4)?,
                    duration_ms: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                    started_at: row.get(6)?,
                    finished_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn select<P: rusqlite::Params>(&self, tail: &str, params: P) -> Result<Vec<Entry>> {
        let mut statement = self
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM queue_entries {tail}"))?;
        let entries = statement
            .query_map(params, read_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries)
    }

    // ---- add / remove ------------------------------------------------------

    /// Record `branch` at `commit` (a full SHA; resolve it yourself, under
    /// [`crate::Context::lock`]).
    ///
    /// - Not in the queue: a new `queued` entry.
    /// - Same commit: nothing changes, whatever the state. A red, unknown
    ///   or conflict entry is *not* checked again at the same commit; push
    ///   a fix first. (To force a new check of the same commit, `remove`
    ///   the branch and add it again.)
    /// - Other commit: the old verdict is stale and the entry goes back to
    ///   `queued` at the new commit (a running check is abandoned: its
    ///   claim dies). Exception: a `batched` entry is left alone, see
    ///   [`AddOutcome::InBatch`].
    pub fn add(&self, branch: &str, commit: &str) -> Result<AddOutcome> {
        self.atomic(|| {
            let Some(existing) = self.get(branch)? else {
                let now = self.now();
                self.conn.execute(
                    "INSERT INTO queue_entries
                         (branch, commit_sha, state, added_at, queued_at, state_changed_at)
                     VALUES (?1, ?2, 'queued', ?3, ?3, ?3)",
                    params![branch, commit, now],
                )?;
                let entry = self.expect(self.conn.last_insert_rowid())?;
                return Ok(AddOutcome::Added(entry));
            };
            // Asked for by hand: no wait for the branch to be quiet.
            self.conn.execute(
                "UPDATE queue_entries SET moved_at = NULL WHERE id = ?1",
                [existing.id],
            )?;
            if existing.commit == commit {
                return Ok(AddOutcome::Unchanged(existing));
            }
            let previous_commit = existing.commit.clone();
            match existing.state {
                State::Batched => Ok(AddOutcome::InBatch(existing)),
                State::Queued => {
                    self.conn.execute(
                        "UPDATE queue_entries SET commit_sha = ?2, attempts = 0 WHERE id = ?1",
                        params![existing.id, commit],
                    )?;
                    Ok(AddOutcome::Updated {
                        entry: self.expect(existing.id)?,
                        previous_commit,
                    })
                }
                previous_state => {
                    let entry = self
                        .transition(Guard::Id(existing.id), State::Queued, |entry| {
                            entry.commit = commit.to_string();
                            entry.attempts = 0;
                            Ok(())
                        })?
                        .require()?;
                    Ok(AddOutcome::Requeued {
                        entry,
                        previous_state,
                        previous_commit,
                    })
                }
            }
        })
    }

    /// Take `branch` out of the queue, in any state except `batched` (the
    /// batch owns it until it lands or comes back). A running check is
    /// abandoned: its claim dies and its result is thrown away.
    pub fn remove(&self, branch: &str) -> Result<RemoveOutcome> {
        self.atomic(|| {
            let Some(entry) = self.get(branch)? else {
                return Ok(RemoveOutcome::NotFound);
            };
            if entry.state == State::Batched {
                return Ok(RemoveOutcome::InBatch(entry));
            }
            self.conn
                .execute("DELETE FROM queue_entries WHERE id = ?1", [entry.id])?;
            Ok(RemoveOutcome::Removed(entry))
        })
    }

    // ---- the worker's side -------------------------------------------------

    /// Claim the entry that has been `queued` longest: it becomes
    /// `checking`, owned by `worker`. Atomic across threads and processes:
    /// two callers never get the same entry. `None` when nothing is queued.
    ///
    /// The caller checks [`Claim::commit`] and then finishes the claim with
    /// exactly one of [`Queue::record_verdict`], [`Queue::record_unknown`]
    /// or [`Queue::release`]. A claim whose worker dies is found by
    /// [`Queue::recover_dead`].
    pub fn next_queued(&self, worker: &WorkerId) -> Result<Option<Claim>> {
        self.next_settled(worker, 0)
    }

    /// [`Queue::next_queued`], leaving out entries whose branch the sweep
    /// found at a new commit less than `settle_seconds` ago: whoever works
    /// on it is probably not done, and a check of every commit in between
    /// would be thrown away. An explicit [`Queue::add`] does not wait.
    pub fn next_settled(&self, worker: &WorkerId, settle_seconds: u64) -> Result<Option<Claim>> {
        let settle = i64::try_from(settle_seconds).unwrap_or(i64::MAX);
        self.atomic(|| {
            let now = self.now();
            let id: Option<i64> = self
                .conn
                .query_row(
                    // A time in the future is a clock that was set back:
                    // no reason to wait.
                    "SELECT id FROM queue_entries WHERE state = 'queued'
                       AND (moved_at IS NULL OR moved_at > ?1 OR ?1 - moved_at >= ?2)
                     ORDER BY queued_at, id LIMIT 1",
                    [now, settle],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(id) = id else {
                return Ok(None);
            };
            let entry = self
                .transition(Guard::Id(id), State::Checking, |entry| {
                    entry.attempts += 1;
                    entry.claim_no += 1;
                    entry.worker_pid = Some(worker.pid);
                    entry.worker_token = Some(worker.token.clone());
                    entry.check_started_at = Some(now);
                    Ok(())
                })?
                .require()?;
            Ok(Some(Claim {
                id: entry.id,
                branch: entry.branch,
                commit: entry.commit,
                claim_no: entry.claim_no,
                attempt: entry.attempts,
            }))
        })
    }

    /// Store the result of a claimed check: the entry becomes `green`,
    /// `red` or `unknown` with reason, per-job results, failing job and
    /// step, and log path. Rejected with [`Rejection::ClaimLost`] when the
    /// claim died meanwhile; the result must then be thrown away.
    ///
    /// The caller must have verified (under [`crate::Context::lock`]) that
    /// the branch still points at [`Claim::commit`]; if it moved, call
    /// [`Queue::release`] with [`Release::Moved`] instead.
    pub fn record_verdict(&self, claim: &Claim, result: &CheckResult) -> Result<Transition> {
        if result.commit != claim.commit {
            return Err(Error::State(format!(
                "queue: check result is for commit {}, the claim is for {}",
                short(&result.commit),
                short(&claim.commit)
            )));
        }
        let to = match result.verdict {
            Verdict::Green => State::Green,
            Verdict::Red => State::Red,
            Verdict::Unknown => State::Unknown,
        };
        self.atomic(|| {
            let now = self.now();
            let started = self.started_at(claim)?;
            let transition = self.transition(Guard::Claim(claim), to, |entry| {
                apply_result(entry, result);
                entry.verdict = Some(result.verdict);
                Ok(())
            })?;
            if let Transition::Applied(entry) = &transition {
                self.log_check(
                    entry,
                    result.verdict,
                    result.cached,
                    result.duration_ms,
                    started,
                    now,
                )?;
            }
            Ok(transition)
        })
    }

    /// Finish a claim without a job-level result: the entry becomes
    /// `unknown` with `reason`. For checks that could not be run at all.
    /// "When in doubt, unknown."
    pub fn record_unknown(&self, claim: &Claim, reason: &str) -> Result<Transition> {
        self.atomic(|| {
            let now = self.now();
            let started = self.started_at(claim)?;
            let transition = self.transition(Guard::Claim(claim), State::Unknown, |entry| {
                entry.verdict = Some(Verdict::Unknown);
                entry.reason = Some(one_line(reason));
                Ok(())
            })?;
            if let Transition::Applied(entry) = &transition {
                self.log_check(entry, Verdict::Unknown, false, 0, started, now)?;
            }
            Ok(transition)
        })
    }

    /// Give a claimed entry back to the queue without a verdict, see
    /// [`Release`]. With [`Release::Retry`] the entry is stored as
    /// `unknown` with `why` instead once [`MAX_CHECK_ATTEMPTS`] is reached,
    /// so a check that can never run does not loop forever.
    pub fn release(&self, claim: &Claim, release: Release<'_>, why: &str) -> Result<Transition> {
        match release {
            Release::Moved(commit) => {
                self.transition(Guard::Claim(claim), State::Queued, |entry| {
                    entry.commit = commit.to_string();
                    entry.attempts = 0;
                    Ok(())
                })
            }
            Release::Retry if claim.attempt >= MAX_CHECK_ATTEMPTS => self.record_unknown(
                claim,
                &format!(
                    "{} (gave up after {} attempts)",
                    one_line(why),
                    claim.attempt
                ),
            ),
            Release::Retry => self.transition(Guard::Claim(claim), State::Queued, |_| Ok(())),
        }
    }

    /// Crash recovery: every `checking` entry for which `is_alive` answers
    /// false goes back to `queued`, or to `unknown` when it has used up
    /// [`MAX_CHECK_ATTEMPTS`] (a commit that kills its worker every time
    /// must not loop forever). The predicate decides from the entry's
    /// `worker_token` (see [`crate::worktree::is_alive`]);
    /// [`crate::worker::recover`] is the ready-made caller.
    pub fn recover_dead(&self, is_alive: impl Fn(&Entry) -> bool) -> Result<Vec<Recovered>> {
        self.atomic(|| {
            let mut recovered = Vec::new();
            for entry in self.list(Some(State::Checking))? {
                if is_alive(&entry) {
                    continue;
                }
                if entry.attempts >= MAX_CHECK_ATTEMPTS {
                    let reason = format!(
                        "the check was interrupted {} times and never finished",
                        entry.attempts
                    );
                    let now = self.now();
                    let started = entry.check_started_at;
                    let entry = self
                        .transition(Guard::Id(entry.id), State::Unknown, |entry| {
                            entry.verdict = Some(Verdict::Unknown);
                            entry.reason = Some(reason.clone());
                            Ok(())
                        })?
                        .require()?;
                    self.log_check(&entry, Verdict::Unknown, false, 0, started, now)?;
                    recovered.push(Recovered {
                        entry,
                        requeued: false,
                    });
                } else {
                    let entry = self
                        .transition(Guard::Id(entry.id), State::Queued, |_| Ok(()))?
                        .require()?;
                    recovered.push(Recovered {
                        entry,
                        requeued: true,
                    });
                }
            }
            Ok(recovered)
        })
    }

    // ---- stale detection ---------------------------------------------------

    /// Compare every entry with its branch and re-queue what moved; see
    /// [`Queue::apply_tips`]. Reads all local branches with one git call.
    /// Call it under [`crate::Context::lock`] so no `add` slips in between
    /// reading the branches and updating the queue.
    pub fn requeue_stale(&self, git: &Git) -> Result<Vec<StaleEvent>> {
        if self.list(None)?.is_empty() {
            return Ok(Vec::new());
        }
        let stdout = git.run([
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
        ])?;
        let mut tips = HashMap::new();
        for line in stdout.lines() {
            if let Some((sha, name)) = line.split_once(' ') {
                if let Some(branch) = name.strip_prefix("refs/heads/") {
                    tips.insert(branch.to_string(), sha.to_string());
                }
            }
        }
        self.apply_tips(&tips)
    }

    /// Stale detection against a snapshot of the local branches
    /// (`branch → commit`). For entries in a state that
    /// [`State::follows_branch`]:
    ///
    /// - branch at another commit: the entry is `queued` at that commit
    ///   (verdict, hold and claim are cleared; a `queued` entry keeps its
    ///   place in line);
    /// - branch gone: the entry is dropped.
    ///
    /// `batched`, `regular` and `landed` entries are never touched.
    pub fn apply_tips(&self, tips: &HashMap<String, String>) -> Result<Vec<StaleEvent>> {
        self.atomic(|| {
            let mut events = Vec::new();
            for entry in self.list(None)? {
                if !entry.state.follows_branch() {
                    continue;
                }
                match tips.get(&entry.branch) {
                    Some(tip) if *tip == entry.commit => {}
                    Some(tip) => {
                        if entry.state == State::Queued {
                            self.conn.execute(
                                "UPDATE queue_entries SET commit_sha = ?2, attempts = 0
                                 WHERE id = ?1",
                                params![entry.id, tip],
                            )?;
                        } else {
                            self.transition(Guard::Id(entry.id), State::Queued, |entry| {
                                entry.commit = tip.clone();
                                entry.attempts = 0;
                                Ok(())
                            })?
                            .require()?;
                        }
                        self.conn.execute(
                            "UPDATE queue_entries SET moved_at = ?2 WHERE id = ?1",
                            params![entry.id, self.now()],
                        )?;
                        events.push(StaleEvent::Requeued {
                            branch: entry.branch,
                            previous_state: entry.state,
                            previous_commit: entry.commit,
                            commit: tip.clone(),
                        });
                    }
                    None => {
                        self.conn
                            .execute("DELETE FROM queue_entries WHERE id = ?1", [entry.id])?;
                        events.push(StaleEvent::Dropped {
                            branch: entry.branch,
                            previous_state: entry.state,
                            commit: entry.commit,
                        });
                    }
                }
            }
            Ok(events)
        })
    }

    // ---- the batch's side (plans 04 and 05) --------------------------------

    /// `green` / `unknown` → `conflict`: the branch could not be merged
    /// into a batch. Held and reported like red; the agent rebases and
    /// re-adds. `reason` should name what it conflicted with.
    pub fn mark_conflict(&self, branch: &str, commit: &str, reason: &str) -> Result<Transition> {
        self.transition(Guard::At { branch, commit }, State::Conflict, |entry| {
            entry.reason = Some(one_line(reason));
            Ok(())
        })
    }

    /// `green` / `unknown` → `red`: green alone, red in the batch. `reason`
    /// should say "fails in combination with ..." and name the branches.
    /// With `combined`, the per-job results, failing job, failing step and
    /// log path of that combined run replace the stored ones, so
    /// `git land status <branch>` shows the failure the agent has to fix.
    /// `verdict` keeps the result of the branch's own check.
    pub fn mark_red_in_combination(
        &self,
        branch: &str,
        commit: &str,
        reason: &str,
        combined: Option<&CheckResult>,
    ) -> Result<Transition> {
        self.transition(Guard::At { branch, commit }, State::Red, |entry| {
            if let Some(result) = combined {
                let tree = entry.tree.take();
                apply_result(entry, result);
                // The tree stays the branch's own; the combined one is not
                // this commit's.
                entry.tree = tree;
            }
            entry.reason = Some(one_line(reason));
            Ok(())
        })
    }

    /// `green` / `unknown` → `batched`, member of `batch_id`. Wrap the calls
    /// for all members of a batch in [`Queue::atomic`]. A hold is cleared.
    /// (`unknown` only joins a batch with `batch.unknown_joins_batch`; the
    /// queue does not check the setting.)
    pub fn set_batched(&self, branch: &str, commit: &str, batch_id: i64) -> Result<Transition> {
        self.transition(Guard::At { branch, commit }, State::Batched, |entry| {
            entry.batch_id = Some(batch_id);
            Ok(())
        })
    }

    /// `batched` → back to where the entry's own verdict puts it: `green`
    /// for a green entry (the name-giving case), `unknown` for an unknown
    /// one that had joined the batch. With `held`, the entry is kept out of
    /// [`Queue::pool`] until [`Queue::set_hold`] releases it or it is
    /// re-queued; `reason` says why (for example "batch 7 failed on
    /// GitHub"). `batch_id` and the original green time are kept.
    pub fn return_to_green(
        &self,
        branch: &str,
        commit: &str,
        held: bool,
        reason: Option<&str>,
    ) -> Result<Transition> {
        self.atomic(|| {
            let Some(entry) = self.get(branch)? else {
                return Ok(Transition::Rejected(Rejection::NotFound));
            };
            let to = match entry.verdict {
                Some(Verdict::Unknown) => State::Unknown,
                _ => State::Green,
            };
            self.transition(Guard::At { branch, commit }, to, |entry| {
                entry.held = held;
                entry.hold_reason = if held { reason.map(one_line) } else { None };
                Ok(())
            })
        })
    }

    /// Hold or release a `green` / `unknown` entry without changing its
    /// state. Rejected in any other state.
    pub fn set_hold(
        &self,
        branch: &str,
        commit: &str,
        held: bool,
        reason: Option<&str>,
    ) -> Result<Transition> {
        self.atomic(|| {
            let entry = match self.guarded(&Guard::At { branch, commit })? {
                Ok(entry) => entry,
                Err(why) => return Ok(Transition::Rejected(why)),
            };
            if !matches!(entry.state, State::Green | State::Unknown) {
                return Ok(Transition::Rejected(Rejection::Illegal {
                    from: entry.state,
                    to: entry.state,
                }));
            }
            self.conn.execute(
                "UPDATE queue_entries SET held = ?2, hold_reason = ?3 WHERE id = ?1",
                params![
                    entry.id,
                    held,
                    if held { reason.map(one_line) } else { None }
                ],
            )?;
            Ok(Transition::Applied(Box::new(self.expect(entry.id)?)))
        })
    }

    /// `batched` / `regular` → `landed`: the commit is merged into the
    /// target branch.
    pub fn set_landed(&self, branch: &str, commit: &str) -> Result<Transition> {
        self.transition(Guard::At { branch, commit }, State::Landed, |_| Ok(()))
    }

    /// `unknown` / `green` → `regular`: the branch was handed to GitHub as
    /// an ordinary PR (an unknown verdict, or a green member of a failed
    /// batch sent on its own by `git land split`). A hold is cleared.
    pub fn set_regular(&self, branch: &str, commit: &str) -> Result<Transition> {
        self.transition(Guard::At { branch, commit }, State::Regular, |_| Ok(()))
    }

    // ---- the one place where state changes ---------------------------------

    /// Find the entry `guard` names, check the guard and the state machine,
    /// apply the bookkeeping every arrival in `to` implies, let `patch` set
    /// what is specific to the caller, and store the row.
    fn transition(
        &self,
        guard: Guard<'_>,
        to: State,
        patch: impl FnOnce(&mut Entry) -> Result<()>,
    ) -> Result<Transition> {
        self.atomic(|| {
            let mut entry = match self.guarded(&guard)? {
                Ok(entry) => entry,
                Err(why) => return Ok(Transition::Rejected(why)),
            };
            let from = entry.state;
            if !from.can_transition(to) {
                return Ok(Transition::Rejected(Rejection::Illegal { from, to }));
            }
            // An entry only returns from a batch to the state its own
            // verdict justifies: never green without a green verdict.
            if from == State::Batched
                && matches!(to, State::Green | State::Unknown)
                && entry.verdict.map(verdict_state) != Some(to)
            {
                return Ok(Transition::Rejected(Rejection::Illegal { from, to }));
            }

            let now = self.now();
            entry.state = to;
            entry.state_changed_at = now;
            // A claim exists only while checking.
            if to != State::Checking {
                entry.worker_pid = None;
                entry.worker_token = None;
                entry.check_started_at = None;
            }
            // A hold only survives when the caller sets one (patch).
            entry.held = false;
            entry.hold_reason = None;
            match to {
                State::Queued => {
                    entry.queued_at = now;
                    entry.verdict = None;
                    entry.reason = None;
                    entry.jobs.clear();
                    entry.failing_job = None;
                    entry.failing_step = None;
                    entry.log_path = None;
                    entry.tree = None;
                    entry.batch_id = None;
                    entry.green_at = None;
                    entry.green_seq = None;
                }
                State::Green if from == State::Checking => {
                    entry.green_at = Some(now);
                    entry.green_seq = Some(self.conn.query_row(
                        "SELECT COALESCE(MAX(green_seq), 0) + 1 FROM queue_entries",
                        [],
                        |row| row.get(0),
                    )?);
                }
                _ => {}
            }
            patch(&mut entry)?;
            debug_assert_eq!(entry.state, to, "patch must not change the state");
            self.store(&entry)?;
            Ok(Transition::Applied(Box::new(entry)))
        })
    }

    /// Load the entry a guard names and check the guard's condition.
    fn guarded(&self, guard: &Guard<'_>) -> Result<std::result::Result<Entry, Rejection>> {
        let found = match guard {
            Guard::At { branch, .. } | Guard::Branch(branch) => self.get(branch)?,
            Guard::Claim(claim) => self.get_by_id(claim.id)?,
            Guard::Id(id) => self.get_by_id(*id)?,
        };
        let Some(entry) = found else {
            return Ok(Err(match guard {
                Guard::Claim(_) => Rejection::ClaimLost,
                _ => Rejection::NotFound,
            }));
        };
        match guard {
            Guard::At { commit, .. } if entry.commit != *commit => Ok(Err(Rejection::Moved {
                current: entry.commit,
            })),
            Guard::Claim(claim)
                if entry.state != State::Checking
                    || entry.claim_no != claim.claim_no
                    || entry.commit != claim.commit =>
            {
                Ok(Err(Rejection::ClaimLost))
            }
            _ => Ok(Ok(entry)),
        }
    }

    /// When the check of a claim started (the claim clears it when it ends).
    fn started_at(&self, claim: &Claim) -> Result<Option<i64>> {
        Ok(self
            .get_by_id(claim.id)?
            .and_then(|entry| entry.check_started_at))
    }

    fn expect(&self, id: i64) -> Result<Entry> {
        self.get_by_id(id)?
            .ok_or_else(|| Error::State(format!("queue: entry {id} disappeared")))
    }

    fn store(&self, entry: &Entry) -> Result<()> {
        let jobs_json = if entry.jobs.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&entry.jobs)
                    .map_err(|err| Error::State(format!("queue: cannot encode jobs: {err}")))?,
            )
        };
        self.conn.execute(
            "UPDATE queue_entries SET
                 commit_sha = ?2, state = ?3, verdict = ?4, reason = ?5, jobs_json = ?6,
                 failing_job = ?7, failing_step = ?8, log_path = ?9, tree = ?10, held = ?11,
                 hold_reason = ?12, batch_id = ?13, queued_at = ?14, state_changed_at = ?15,
                 green_at = ?16, green_seq = ?17, attempts = ?18, claim_no = ?19,
                 worker_pid = ?20, worker_token = ?21, check_started_at = ?22
             WHERE id = ?1",
            params![
                entry.id,
                entry.commit,
                entry.state.as_str(),
                entry.verdict.map(Verdict::as_str),
                entry.reason,
                jobs_json,
                entry.failing_job,
                entry.failing_step,
                entry
                    .log_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                entry.tree,
                entry.held,
                entry.hold_reason,
                entry.batch_id,
                entry.queued_at,
                entry.state_changed_at,
                entry.green_at,
                entry.green_seq,
                entry.attempts,
                entry.claim_no,
                entry.worker_pid,
                entry.worker_token,
                entry.check_started_at,
            ],
        )?;
        Ok(())
    }

    fn log_check(
        &self,
        entry: &Entry,
        verdict: Verdict,
        cached: bool,
        duration_ms: u64,
        started_at: Option<i64>,
        finished_at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO queue_checks
                 (branch, commit_sha, verdict, reason, cached, duration_ms, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                entry.branch,
                entry.commit,
                verdict.as_str(),
                entry.reason,
                cached,
                i64::try_from(duration_ms).unwrap_or(i64::MAX),
                started_at,
                finished_at,
            ],
        )?;
        Ok(())
    }
}

/// Transition to `to` for the entry of `branch` at whatever commit it has.
/// Only for tests and repair tools: everything else names the commit.
#[doc(hidden)]
pub fn force_transition(queue: &Queue, branch: &str, to: State) -> Result<Transition> {
    queue.transition(Guard::Branch(branch), to, |entry| {
        if matches!(to, State::Green | State::Red | State::Unknown) && entry.verdict.is_none() {
            entry.verdict = Some(match to {
                State::Green => Verdict::Green,
                State::Red => Verdict::Red,
                _ => Verdict::Unknown,
            });
        }
        Ok(())
    })
}

fn verdict_state(verdict: Verdict) -> State {
    match verdict {
        Verdict::Green => State::Green,
        Verdict::Red => State::Red,
        Verdict::Unknown => State::Unknown,
    }
}

/// Copy what a check found into the entry: jobs, reason, failing job and
/// step, log path, tree.
fn apply_result(entry: &mut Entry, result: &CheckResult) {
    let (reason, failing_job, failing_step) = summarize(result);
    entry.reason = reason;
    entry.failing_job = failing_job;
    entry.failing_step = failing_step;
    entry.jobs = result.jobs.clone();
    entry.log_path = Some(result.log_path.clone());
    entry.tree = Some(result.tree.clone());
}

/// One-line reason plus failing job and step of a check result. Red: the
/// first red job. Unknown: the first unknown job. Green: nothing.
fn summarize(result: &CheckResult) -> (Option<String>, Option<String>, Option<String>) {
    let of = |verdict: Verdict| {
        // A job its own condition switched off is no unknown for people.
        let mut jobs = result
            .jobs
            .iter()
            .filter(move |job| job.verdict == verdict && !job.is_skipped());
        let first = jobs.next();
        (first, jobs.count())
    };
    let more = |count: usize, what: &str| match count {
        0 => String::new(),
        1 => format!(" (+1 more {what} job)"),
        n => format!(" (+{n} more {what} jobs)"),
    };
    match result.verdict {
        Verdict::Green => (None, None, None),
        Verdict::Red => {
            let (first, rest) = of(Verdict::Red);
            let Some(job) = first else {
                return (Some("the check was red".to_string()), None, None);
            };
            let mut reason = format!("job `{}` failed", job.name);
            if let Some(step) = &job.failed_step {
                reason.push_str(&format!(" at step `{step}`"));
            }
            if let Some(why) = job.reason.as_deref().filter(|why| !why.trim().is_empty()) {
                reason.push_str(&format!(": {}", one_line(why)));
            }
            reason.push_str(&more(rest, "failing"));
            (
                Some(reason),
                Some(job.job_id.clone()),
                job.failed_step.clone(),
            )
        }
        Verdict::Unknown => {
            let (first, rest) = of(Verdict::Unknown);
            let Some(job) = first else {
                return (
                    Some("no job could be judged locally".to_string()),
                    None,
                    None,
                );
            };
            let why = job
                .reason
                .as_deref()
                .map(one_line)
                .filter(|why| !why.is_empty())
                .unwrap_or_else(|| "could not be judged locally".to_string());
            (
                Some(format!(
                    "job `{}`: {why}{}",
                    job.name,
                    more(rest, "unknown")
                )),
                None,
                None,
            )
        }
    }
}

/// Reasons are shown in tables and one-line messages.
fn one_line(text: &str) -> String {
    crate::error::one_line(text)
}

fn parse_column<T: std::str::FromStr>(index: usize, text: &str) -> rusqlite::Result<T> {
    text.parse().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("unexpected value `{text}`").into(),
        )
    })
}

fn read_entry(row: &Row<'_>) -> rusqlite::Result<Entry> {
    let verdict: Option<String> = row.get(4)?;
    let jobs_json: Option<String> = row.get(6)?;
    // Written by this or a newer version of the engine's `JobResult`; a
    // row whose job list cannot be read still has to show up in `status`,
    // so an unreadable list is an empty one.
    let jobs = jobs_json
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    Ok(Entry {
        id: row.get(0)?,
        branch: row.get(1)?,
        commit: row.get(2)?,
        state: parse_column(3, &row.get::<_, String>(3)?)?,
        verdict: match verdict {
            Some(text) => Some(parse_column(4, &text)?),
            None => None,
        },
        reason: row.get(5)?,
        jobs,
        failing_job: row.get(7)?,
        failing_step: row.get(8)?,
        log_path: row.get::<_, Option<String>>(9)?.map(PathBuf::from),
        tree: row.get(10)?,
        held: row.get(11)?,
        hold_reason: row.get(12)?,
        batch_id: row.get(13)?,
        added_at: row.get(14)?,
        queued_at: row.get(15)?,
        state_changed_at: row.get(16)?,
        green_at: row.get(17)?,
        green_seq: row.get(18)?,
        attempts: row.get(19)?,
        claim_no: row.get(20)?,
        worker_pid: row.get(21)?,
        worker_token: row.get(22)?,
        check_started_at: row.get(23)?,
    })
}
