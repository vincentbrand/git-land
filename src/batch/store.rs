//! The batch tables: `batches`, `batch_members` and `batch_checks` (the
//! log of every combination that was checked), and the batch state machine.
//!
//! Every function takes a [`Connection`], so a caller can combine it with
//! queue changes in one transaction: inside [`crate::queue::Queue::atomic`]
//! pass [`crate::queue::Queue::conn`]. Outside of one, any connection from
//! [`crate::Context::open_db`] will do; each call is then atomic by itself.

use std::fmt;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::engine::{CheckResult, Verdict};
use crate::error::{Error, Result};
use crate::state::db::Migration;

/// Tables owned by plan 04.
pub const MIGRATIONS: &[Migration] = &[(
    "batch-001-batches",
    "CREATE TABLE batches (
         id                INTEGER PRIMARY KEY AUTOINCREMENT,
         state             TEXT    NOT NULL CHECK (state IN
             ('assembling','ready','failed-local','discarded','dry-run',
              'handed-off','github-failed','landed')),
         outcome           TEXT,
         dry_run           INTEGER NOT NULL DEFAULT 0,
         branch            TEXT    NOT NULL,
         target_branch     TEXT    NOT NULL,
         target_ref        TEXT,
         base_commit       TEXT,
         head_commit       TEXT,
         tree              TEXT,
         trigger_kind      TEXT    NOT NULL CHECK (trigger_kind IN
             ('commits','lines','time','manual')),
         trigger_count     INTEGER NOT NULL DEFAULT 0,
         trigger_limit     INTEGER NOT NULL DEFAULT 0,
         verdict           TEXT    CHECK (verdict IN ('green','red','unknown')),
         result_json       TEXT,
         not_verified_json TEXT,
         note              TEXT,
         warnings_json     TEXT,
         rounds            INTEGER NOT NULL DEFAULT 0,
         owner_pid         INTEGER,
         created_at        INTEGER NOT NULL,
         updated_at        INTEGER NOT NULL
     );
     CREATE INDEX batches_state ON batches (state);
     CREATE TABLE batch_members (
         batch_id      INTEGER NOT NULL REFERENCES batches (id) ON DELETE CASCADE,
         position      INTEGER NOT NULL,
         branch        TEXT    NOT NULL,
         commit_sha    TEXT    NOT NULL,
         own_verdict   TEXT    CHECK (own_verdict IN ('green','red','unknown')),
         outcome       TEXT    NOT NULL CHECK (outcome IN
             ('included','dropped-conflict','dropped-clash','dropped-limit',
              'already-landed','left-in-pool')),
         reason        TEXT,
         detail        TEXT,
         merge_commit  TEXT,
         applied       INTEGER NOT NULL DEFAULT 1,
         hold_released INTEGER NOT NULL DEFAULT 0,
         PRIMARY KEY (batch_id, position)
     ) WITHOUT ROWID;
     CREATE INDEX batch_members_outcome ON batch_members (outcome);
     CREATE TABLE batch_checks (
         id          INTEGER PRIMARY KEY AUTOINCREMENT,
         batch_id    INTEGER NOT NULL REFERENCES batches (id) ON DELETE CASCADE,
         phase       TEXT    NOT NULL,
         round       INTEGER NOT NULL DEFAULT 0,
         branches    TEXT    NOT NULL,
         head_commit TEXT    NOT NULL,
         tree        TEXT    NOT NULL,
         verdict     TEXT    NOT NULL CHECK (verdict IN ('green','red','unknown')),
         raw_verdict TEXT    CHECK (raw_verdict IN ('green','red','unknown')),
         reused      INTEGER NOT NULL DEFAULT 0,
         note        TEXT,
         log_path    TEXT,
         created_at  INTEGER NOT NULL
     );
     CREATE INDEX batch_checks_batch ON batch_checks (batch_id);",
)];

/// Where a batch is in its life. Stored and printed as [`BatchState::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchState {
    /// Being merged and checked right now (or left behind by a process
    /// that died; [`crate::batch::recover`] discards those).
    Assembling,
    /// Verified locally; the integration branch exists and the members are
    /// `batched`. Plan 05 takes over.
    Ready,
    /// The assembly ended without a batch because of what the local runs
    /// said (unknown twice, the target itself red, nothing left).
    FailedLocal,
    /// Given up for another reason (interrupted, an error, nothing to
    /// merge, or dropped by plan 05 after `split`).
    Discarded,
    /// The record of a `git land go --dry-run`. Never handed off.
    DryRun,
    /// Pushed, PR open (plan 05).
    HandedOff,
    /// GitHub's run on the batch PR failed (plan 05).
    GithubFailed,
    /// Merged into the target branch (plan 05).
    Landed,
}

impl BatchState {
    /// Every state, in display order.
    pub const ALL: [BatchState; 8] = [
        BatchState::Assembling,
        BatchState::Ready,
        BatchState::HandedOff,
        BatchState::GithubFailed,
        BatchState::Landed,
        BatchState::FailedLocal,
        BatchState::Discarded,
        BatchState::DryRun,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            BatchState::Assembling => "assembling",
            BatchState::Ready => "ready",
            BatchState::FailedLocal => "failed-local",
            BatchState::Discarded => "discarded",
            BatchState::DryRun => "dry-run",
            BatchState::HandedOff => "handed-off",
            BatchState::GithubFailed => "github-failed",
            BatchState::Landed => "landed",
        }
    }

    /// The batch state machine.
    ///
    /// | From | To | Who |
    /// |---|---|---|
    /// | assembling | ready, failed-local, discarded, dry-run | plan 04 |
    /// | ready | handed-off (pushed, PR open), discarded (given up before the push) | plan 05 |
    /// | handed-off | landed, github-failed, ready (the push or PR was undone) | plan 05 |
    /// | github-failed | handed-off (`retry`), landed (a re-run went green and it merged), discarded (`split`) | plan 05 |
    ///
    /// `landed`, `failed-local`, `discarded` and `dry-run` are final.
    pub fn can_transition(self, to: BatchState) -> bool {
        use BatchState::*;
        matches!(
            (self, to),
            (Assembling, Ready | FailedLocal | Discarded | DryRun)
                | (Ready, HandedOff | Discarded)
                | (HandedOff, Landed | GithubFailed | Ready)
                | (GithubFailed, HandedOff | Landed | Discarded)
        )
    }

    /// No transition leads out of this state.
    pub fn is_final(self) -> bool {
        BatchState::ALL.iter().all(|to| !self.can_transition(*to))
    }

    /// The members of a batch in this state are `batched` in the queue:
    /// the batch owns them until it lands or gives them back.
    pub fn owns_members(self) -> bool {
        matches!(
            self,
            BatchState::Ready | BatchState::HandedOff | BatchState::GithubFailed
        )
    }
}

impl fmt::Display for BatchState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BatchState {
    type Err = Error;

    fn from_str(text: &str) -> Result<BatchState> {
        BatchState::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .ok_or_else(|| Error::State(format!("invalid batch state `{text}`")))
    }
}

/// How an assembly ended; the machine-readable half of [`Batch::note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Every mergeable branch is in the batch and the final run is green.
    Ready,
    /// The bisect limit was reached: the batch holds the largest subset
    /// that was verified green, the rest is held.
    ReadyPartial,
    /// Every pooled branch was already contained in the target.
    NothingToMerge,
    /// Every branch was dropped (conflicts, culprits); no batch.
    NothingLeft,
    /// The target branch is red by itself; nobody is blamed.
    TargetRed,
    /// A run that decides something stayed unknown; nobody is blamed.
    Unknown,
    /// The final run on the merged result is unknown for reasons that are
    /// about its jobs (they cannot be judged locally), so no retry can
    /// change it. The pool is unchanged here; the handoff sends the
    /// members to GitHub as regular PRs.
    MergeUnknown,
    /// The same combination was red and then green; nobody is blamed.
    Inconsistent,
    /// The bisect limit was reached before any subset was verified green.
    BisectLimit,
    /// Branches kept moving while the batch was assembled.
    PoolChanged,
    /// The assembling process died.
    Interrupted,
    /// The assembly stopped with an error.
    Error,
}

impl Outcome {
    pub const ALL: [Outcome; 12] = [
        Outcome::Ready,
        Outcome::ReadyPartial,
        Outcome::NothingToMerge,
        Outcome::NothingLeft,
        Outcome::TargetRed,
        Outcome::Unknown,
        Outcome::MergeUnknown,
        Outcome::Inconsistent,
        Outcome::BisectLimit,
        Outcome::PoolChanged,
        Outcome::Interrupted,
        Outcome::Error,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ready => "ready",
            Outcome::ReadyPartial => "ready-partial",
            Outcome::NothingToMerge => "nothing-to-merge",
            Outcome::NothingLeft => "nothing-left",
            Outcome::TargetRed => "target-red",
            Outcome::Unknown => "unknown",
            Outcome::MergeUnknown => "merge-unknown",
            Outcome::Inconsistent => "inconsistent",
            Outcome::BisectLimit => "bisect-limit",
            Outcome::PoolChanged => "pool-changed",
            Outcome::Interrupted => "interrupted",
            Outcome::Error => "error",
        }
    }

    /// A batch came out of it.
    pub fn is_ready(self) -> bool {
        matches!(self, Outcome::Ready | Outcome::ReadyPartial)
    }

    /// The state a real (not dry) assembly with this outcome ends in.
    pub fn state(self) -> BatchState {
        match self {
            Outcome::Ready | Outcome::ReadyPartial => BatchState::Ready,
            Outcome::NothingLeft
            | Outcome::TargetRed
            | Outcome::Unknown
            | Outcome::MergeUnknown
            | Outcome::Inconsistent
            | Outcome::BisectLimit => BatchState::FailedLocal,
            Outcome::NothingToMerge
            | Outcome::PoolChanged
            | Outcome::Interrupted
            | Outcome::Error => BatchState::Discarded,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Outcome {
    type Err = Error;

    fn from_str(text: &str) -> Result<Outcome> {
        Outcome::ALL
            .into_iter()
            .find(|outcome| outcome.as_str() == text)
            .ok_or_else(|| Error::State(format!("invalid batch outcome `{text}`")))
    }
}

/// Which trigger closed a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TriggerKind {
    /// `batch.max_commits`.
    Commits,
    /// `batch.max_lines`.
    Lines,
    /// `batch.max_age_hours`.
    Time,
    /// `git land go`.
    Manual,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerKind::Commits => "commits",
            TriggerKind::Lines => "lines",
            TriggerKind::Time => "time",
            TriggerKind::Manual => "manual",
        }
    }
}

impl fmt::Display for TriggerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TriggerKind {
    type Err = Error;

    fn from_str(text: &str) -> Result<TriggerKind> {
        match text {
            "commits" => Ok(TriggerKind::Commits),
            "lines" => Ok(TriggerKind::Lines),
            "time" => Ok(TriggerKind::Time),
            "manual" => Ok(TriggerKind::Manual),
            other => Err(Error::State(format!("invalid trigger `{other}`"))),
        }
    }
}

/// The trigger that closed a batch, with the numbers at that moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    pub kind: TriggerKind,
    /// Commits, lines, or seconds of age of the oldest pooled entry; for
    /// `manual` the number of pooled branches.
    pub count: u64,
    /// The threshold in the same unit (seconds for `time`); 0 for `manual`.
    pub limit: u64,
}

impl Fired {
    /// `git land go`.
    pub fn manual(pool_size: usize) -> Fired {
        Fired {
            kind: TriggerKind::Manual,
            count: pool_size as u64,
            limit: 0,
        }
    }
}

impl fmt::Display for Fired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            TriggerKind::Commits => write!(f, "commits {}/{}", self.count, self.limit),
            TriggerKind::Lines => write!(f, "lines {}/{}", self.count, self.limit),
            TriggerKind::Time => write!(
                f,
                "age {}/{}",
                super::triggers::duration_text(self.count),
                super::triggers::duration_text(self.limit)
            ),
            TriggerKind::Manual => f.write_str("manual (`git land go`)"),
        }
    }
}

/// What happened to one pooled branch in one batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemberOutcome {
    /// Merged into the integration branch.
    Included,
    /// Its merge conflicted; the entry is `conflict`.
    DroppedConflict,
    /// Bisect named it: green alone, red in combination; the entry is `red`.
    DroppedClash,
    /// Left out when the bisect limit was reached; the entry is green and held.
    DroppedLimit,
    /// Its commit was already contained in the target; the entry is `landed`.
    AlreadyLanded,
    /// Part of an assembly that produced no batch (or of a dry run that
    /// would not have batched it); the entry stays where it was.
    LeftInPool,
}

impl MemberOutcome {
    pub const ALL: [MemberOutcome; 6] = [
        MemberOutcome::Included,
        MemberOutcome::DroppedConflict,
        MemberOutcome::DroppedClash,
        MemberOutcome::DroppedLimit,
        MemberOutcome::AlreadyLanded,
        MemberOutcome::LeftInPool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MemberOutcome::Included => "included",
            MemberOutcome::DroppedConflict => "dropped-conflict",
            MemberOutcome::DroppedClash => "dropped-clash",
            MemberOutcome::DroppedLimit => "dropped-limit",
            MemberOutcome::AlreadyLanded => "already-landed",
            MemberOutcome::LeftInPool => "left-in-pool",
        }
    }

    /// Dropped from the batch for a reason the PR body should name.
    pub fn is_dropped(self) -> bool {
        matches!(
            self,
            MemberOutcome::DroppedConflict
                | MemberOutcome::DroppedClash
                | MemberOutcome::DroppedLimit
        )
    }
}

impl fmt::Display for MemberOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MemberOutcome {
    type Err = Error;

    fn from_str(text: &str) -> Result<MemberOutcome> {
        MemberOutcome::ALL
            .into_iter()
            .find(|outcome| outcome.as_str() == text)
            .ok_or_else(|| Error::State(format!("invalid member outcome `{text}`")))
    }
}

/// A job of the final run that nobody judged locally (see
/// `batch.unknown_joins_batch` in the module documentation of
/// [`crate::batch`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotVerified {
    pub job_id: String,
    /// Name shown to people.
    pub name: String,
    /// Why the final run could not judge it.
    pub reason: String,
    /// The member branches on which the job was already unknown.
    pub branches: Vec<String>,
}

/// One batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Batch {
    pub id: i64,
    pub state: BatchState,
    /// How the assembly ended; `None` while assembling.
    pub outcome: Option<Outcome>,
    /// Record of `go --dry-run`: never handed off, queue untouched.
    pub dry_run: bool,
    /// Integration branch, short name: `<handoff.batch_branch_prefix><id>`.
    /// It exists in the repository only for a ready batch and after a dry
    /// run.
    pub branch: String,
    /// The branch the batch lands in (`target.branch`).
    pub target_branch: String,
    /// The ref the base was read from (`refs/remotes/origin/develop`, or
    /// `refs/heads/develop` without a remote).
    pub target_ref: Option<String>,
    /// The target commit the integration branch starts from.
    pub base_commit: Option<String>,
    /// Tip of the integration branch.
    pub head_commit: Option<String>,
    /// Tree of `head_commit`.
    pub tree: Option<String>,
    pub trigger: Fired,
    /// Verdict of the final run as it counts for the batch (jobs listed in
    /// `not_verified` do not count against it).
    pub verdict: Option<Verdict>,
    /// The final run as the engine reported it.
    pub result: Option<CheckResult>,
    /// Jobs of the final run that are unknown and tolerated.
    pub not_verified: Vec<NotVerified>,
    /// One line for people: why the batch ended the way it did.
    pub note: Option<String>,
    /// Things worth knowing that did not stop the assembly (no remote,
    /// fetch failed, ...).
    pub warnings: Vec<String>,
    /// Bisect rounds used.
    pub rounds: u32,
    pub owner_pid: Option<u32>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Batch {
    /// Full name of the integration branch.
    pub fn refname(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }
}

/// One pooled branch as a batch saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    pub batch_id: i64,
    /// Place in pool order (0 first).
    pub position: i64,
    pub branch: String,
    /// The commit that was merged (never the branch name: it may have moved).
    pub commit: String,
    /// The branch's own verdict.
    pub own_verdict: Option<Verdict>,
    pub outcome: MemberOutcome,
    /// Why it was dropped; one line.
    pub reason: Option<String>,
    /// More detail: conflicting files, the failing job.
    pub detail: Option<String>,
    /// The merge commit on the integration branch (`None` when the commit
    /// was already contained in an earlier member).
    pub merge_commit: Option<String>,
    /// False when the queue entry had changed by the time the outcome was
    /// to be stored, and for every member of a dry run: the queue was not
    /// touched for this member.
    pub applied: bool,
}

/// One combination that was checked while assembling a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckLog {
    pub id: i64,
    pub batch_id: i64,
    /// `final`, `retry`, `bisect`, `target`, `confirm` or `reassemble`.
    pub phase: String,
    /// Bisect round the check was charged to; 0 when it cost none.
    pub round: u32,
    /// Branches merged onto the target, in order; empty for the target alone.
    pub branches: Vec<String>,
    pub head_commit: String,
    pub tree: String,
    /// The verdict as it counted.
    pub verdict: Verdict,
    /// The verdict the engine reported; `None` when the check could not run.
    pub raw_verdict: Option<Verdict>,
    /// True when the tree had been checked before in this assembly and the
    /// checker was not called again.
    pub reused: bool,
    pub note: Option<String>,
    pub log_path: Option<String>,
    pub created_at: i64,
}

const BATCH_COLUMNS: &str = "id, state, outcome, dry_run, branch, target_branch, target_ref, \
     base_commit, head_commit, tree, trigger_kind, trigger_count, trigger_limit, verdict, \
     result_json, not_verified_json, note, warnings_json, rounds, owner_pid, created_at, \
     updated_at";

fn parse_column<T: std::str::FromStr>(index: usize, text: &str) -> rusqlite::Result<T> {
    text.parse().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            format!("unexpected value `{text}`").into(),
        )
    })
}

fn parse_opt<T: std::str::FromStr>(
    index: usize,
    text: Option<String>,
) -> rusqlite::Result<Option<T>> {
    match text {
        Some(text) => Ok(Some(parse_column(index, &text)?)),
        None => Ok(None),
    }
}

fn from_json<T: serde::de::DeserializeOwned + Default>(text: Option<String>) -> T {
    // Written by this or a newer version; a value that cannot be read must
    // not hide the batch from `status`.
    text.and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|err| Error::State(format!("batch: cannot encode a value: {err}")))
}

fn read_batch(row: &Row<'_>) -> rusqlite::Result<Batch> {
    let result: Option<String> = row.get(14)?;
    Ok(Batch {
        id: row.get(0)?,
        state: parse_column(1, &row.get::<_, String>(1)?)?,
        outcome: parse_opt(2, row.get(2)?)?,
        dry_run: row.get(3)?,
        branch: row.get(4)?,
        target_branch: row.get(5)?,
        target_ref: row.get(6)?,
        base_commit: row.get(7)?,
        head_commit: row.get(8)?,
        tree: row.get(9)?,
        trigger: Fired {
            kind: parse_column(10, &row.get::<_, String>(10)?)?,
            count: u64::try_from(row.get::<_, i64>(11)?).unwrap_or(0),
            limit: u64::try_from(row.get::<_, i64>(12)?).unwrap_or(0),
        },
        verdict: parse_opt(13, row.get(13)?)?,
        result: result.and_then(|text| serde_json::from_str(&text).ok()),
        not_verified: from_json(row.get(15)?),
        note: row.get(16)?,
        warnings: from_json(row.get(17)?),
        rounds: row.get(18)?,
        owner_pid: row.get(19)?,
        created_at: row.get(20)?,
        updated_at: row.get(21)?,
    })
}

fn read_member(row: &Row<'_>) -> rusqlite::Result<Member> {
    Ok(Member {
        batch_id: row.get(0)?,
        position: row.get(1)?,
        branch: row.get(2)?,
        commit: row.get(3)?,
        own_verdict: parse_opt(4, row.get(4)?)?,
        outcome: parse_column(5, &row.get::<_, String>(5)?)?,
        reason: row.get(6)?,
        detail: row.get(7)?,
        merge_commit: row.get(8)?,
        applied: row.get(9)?,
    })
}

fn read_check(row: &Row<'_>) -> rusqlite::Result<CheckLog> {
    Ok(CheckLog {
        id: row.get(0)?,
        batch_id: row.get(1)?,
        phase: row.get(2)?,
        round: row.get(3)?,
        branches: from_json(row.get(4)?),
        head_commit: row.get(5)?,
        tree: row.get(6)?,
        verdict: parse_column(7, &row.get::<_, String>(7)?)?,
        raw_verdict: parse_opt(8, row.get(8)?)?,
        reused: row.get(9)?,
        note: row.get(10)?,
        log_path: row.get(11)?,
        created_at: row.get(12)?,
    })
}

// ---- reading -----------------------------------------------------------------

/// The batch with this id, if any.
pub fn get(conn: &Connection, id: i64) -> Result<Option<Batch>> {
    Ok(conn
        .query_row(
            &format!("SELECT {BATCH_COLUMNS} FROM batches WHERE id = ?1"),
            [id],
            read_batch,
        )
        .optional()?)
}

/// The batch with this id; an error when there is none.
pub fn require(conn: &Connection, id: i64) -> Result<Batch> {
    get(conn, id)?.ok_or_else(|| Error::State(format!("there is no batch {id}")))
}

/// All batches, oldest first; with `state`, only those in it. Dry runs
/// are included (they have their own state).
pub fn list(conn: &Connection, state: Option<BatchState>) -> Result<Vec<Batch>> {
    let (tail, params): (&str, Vec<String>) = match state {
        Some(state) => (
            "WHERE state = ?1 ORDER BY id",
            vec![state.as_str().to_string()],
        ),
        None => ("ORDER BY id", Vec::new()),
    };
    let mut statement = conn.prepare(&format!("SELECT {BATCH_COLUMNS} FROM batches {tail}"))?;
    let batches = statement
        .query_map(rusqlite::params_from_iter(params), read_batch)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(batches)
}

/// The newest `limit` batches, newest first.
pub fn recent(conn: &Connection, limit: usize) -> Result<Vec<Batch>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {BATCH_COLUMNS} FROM batches ORDER BY id DESC LIMIT ?1"
    ))?;
    let batches = statement
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], read_batch)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(batches)
}

/// Batches waiting for the handoff (plan 05): state `ready`, oldest first.
/// A dry run is never among them.
pub fn ready(conn: &Connection) -> Result<Vec<Batch>> {
    Ok(list(conn, Some(BatchState::Ready))?
        .into_iter()
        .filter(|batch| !batch.dry_run)
        .collect())
}

/// Every pooled branch the batch looked at, in pool order, whatever
/// happened to it.
pub fn members(conn: &Connection, batch_id: i64) -> Result<Vec<Member>> {
    let mut statement = conn.prepare(
        "SELECT batch_id, position, branch, commit_sha, own_verdict, outcome, reason, detail,
                merge_commit, applied
         FROM batch_members WHERE batch_id = ?1 ORDER BY position",
    )?;
    let members = statement
        .query_map([batch_id], read_member)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(members)
}

/// The branches merged into the integration branch, in merge order.
pub fn included(conn: &Connection, batch_id: i64) -> Result<Vec<Member>> {
    Ok(members(conn, batch_id)?
        .into_iter()
        .filter(|member| member.outcome == MemberOutcome::Included)
        .collect())
}

/// Every combination checked for the batch, in the order it happened.
pub fn checks(conn: &Connection, batch_id: i64) -> Result<Vec<CheckLog>> {
    let mut statement = conn.prepare(
        "SELECT id, batch_id, phase, round, branches, head_commit, tree, verdict, raw_verdict,
                reused, note, log_path, created_at
         FROM batch_checks WHERE batch_id = ?1 ORDER BY id",
    )?;
    let checks = statement
        .query_map([batch_id], read_check)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(checks)
}

// ---- writing -----------------------------------------------------------------

/// Move a batch to `to`, checked against [`BatchState::can_transition`].
/// With `note`, the batch's note is replaced. Returns the batch as it is
/// now; an illegal transition or a missing batch is an error and changes
/// nothing.
///
/// This changes the batch only. The queue entries of its members are the
/// caller's to move ([`crate::queue::Queue::set_landed`],
/// [`crate::queue::Queue::return_to_green`]); do both inside one
/// [`crate::queue::Queue::atomic`].
pub fn set_state(
    conn: &Connection,
    id: i64,
    to: BatchState,
    note: Option<&str>,
    now: i64,
) -> Result<Batch> {
    let batch = require(conn, id)?;
    if !batch.state.can_transition(to) {
        return Err(Error::State(format!(
            "batch {id} cannot go from {} to {to}",
            batch.state
        )));
    }
    // The state in the WHERE clause makes two racing writers agree.
    let changed = conn.execute(
        "UPDATE batches SET state = ?2, note = COALESCE(?3, note), updated_at = ?4
         WHERE id = ?1 AND state = ?5",
        params![
            id,
            to.as_str(),
            note.map(crate::error::one_line),
            now,
            batch.state.as_str()
        ],
    )?;
    if changed != 1 {
        return Err(Error::State(format!(
            "batch {id} changed state while it was being moved to {to}"
        )));
    }
    require(conn, id)
}

/// What [`create`] needs.
pub(super) struct NewBatch<'a> {
    pub prefix: &'a str,
    pub target_branch: &'a str,
    pub trigger: Fired,
    pub dry_run: bool,
    pub now: i64,
}

/// Insert a batch in state `assembling`; the id decides the branch name.
pub(super) fn create(conn: &Connection, new: &NewBatch<'_>) -> Result<Batch> {
    conn.execute(
        "INSERT INTO batches
             (state, dry_run, branch, target_branch, trigger_kind, trigger_count, trigger_limit,
              owner_pid, created_at, updated_at)
         VALUES ('assembling', ?1, '', ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            new.dry_run,
            new.target_branch,
            new.trigger.kind.as_str(),
            i64::try_from(new.trigger.count).unwrap_or(i64::MAX),
            i64::try_from(new.trigger.limit).unwrap_or(i64::MAX),
            std::process::id(),
            new.now,
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "UPDATE batches SET branch = ?2 WHERE id = ?1",
        params![id, format!("{}{id}", new.prefix)],
    )?;
    require(conn, id)
}

/// Store everything about `batch` except its id and creation time. The
/// state change is not validated here: the callers in this module only
/// ever leave `assembling`.
pub(super) fn save(conn: &Connection, batch: &Batch) -> Result<()> {
    let result = match &batch.result {
        Some(result) => Some(to_json(result)?),
        None => None,
    };
    conn.execute(
        "UPDATE batches SET
             state = ?2, outcome = ?3, dry_run = ?4, target_ref = ?5, base_commit = ?6,
             head_commit = ?7, tree = ?8, verdict = ?9, result_json = ?10,
             not_verified_json = ?11, note = ?12, warnings_json = ?13, rounds = ?14,
             updated_at = ?15
         WHERE id = ?1",
        params![
            batch.id,
            batch.state.as_str(),
            batch.outcome.map(Outcome::as_str),
            batch.dry_run,
            batch.target_ref,
            batch.base_commit,
            batch.head_commit,
            batch.tree,
            batch.verdict.map(Verdict::as_str),
            result,
            to_json(&batch.not_verified)?,
            batch.note.as_deref().map(crate::error::one_line),
            to_json(&batch.warnings)?,
            batch.rounds,
            batch.updated_at,
        ],
    )?;
    Ok(())
}

/// Replace the member rows of a batch.
pub(super) fn save_members(conn: &Connection, batch_id: i64, members: &[Member]) -> Result<()> {
    conn.execute("DELETE FROM batch_members WHERE batch_id = ?1", [batch_id])?;
    for member in members {
        conn.execute(
            "INSERT INTO batch_members
                 (batch_id, position, branch, commit_sha, own_verdict, outcome, reason, detail,
                  merge_commit, applied)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                batch_id,
                member.position,
                member.branch,
                member.commit,
                member.own_verdict.map(Verdict::as_str),
                member.outcome.as_str(),
                member.reason.as_deref().map(crate::error::one_line),
                member.detail,
                member.merge_commit,
                member.applied,
            ],
        )?;
    }
    Ok(())
}

/// Append one line to the check log of a batch.
pub(super) fn log_check(conn: &Connection, check: &CheckLog) -> Result<()> {
    conn.execute(
        "INSERT INTO batch_checks
             (batch_id, phase, round, branches, head_commit, tree, verdict, raw_verdict, reused,
              note, log_path, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            check.batch_id,
            check.phase,
            check.round,
            to_json(&check.branches)?,
            check.head_commit,
            check.tree,
            check.verdict.as_str(),
            check.raw_verdict.map(Verdict::as_str),
            check.reused,
            check.note.as_deref().map(crate::error::one_line),
            check.log_path,
            check.created_at,
        ],
    )?;
    Ok(())
}

/// Members held by a bisect limit whose batch is over: `(batch id, branch,
/// commit)`. See [`crate::batch::release_limit_holds`].
pub(super) fn releasable_holds(conn: &Connection) -> Result<Vec<(i64, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT m.batch_id, m.branch, m.commit_sha
         FROM batch_members m JOIN batches b ON b.id = m.batch_id
         WHERE m.outcome = 'dropped-limit' AND m.hold_released = 0 AND m.applied = 1
           AND b.state IN ('landed', 'discarded', 'failed-local')
         ORDER BY m.batch_id, m.position",
    )?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(super) fn mark_hold_released(conn: &Connection, batch_id: i64, branch: &str) -> Result<()> {
    conn.execute(
        "UPDATE batch_members SET hold_released = 1 WHERE batch_id = ?1 AND branch = ?2",
        params![batch_id, branch],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for state in BatchState::ALL {
            assert_eq!(state.as_str().parse::<BatchState>().unwrap(), state);
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{}\"", state.as_str())
            );
        }
        for outcome in Outcome::ALL {
            assert_eq!(outcome.as_str().parse::<Outcome>().unwrap(), outcome);
            assert_eq!(
                serde_json::to_string(&outcome).unwrap(),
                format!("\"{}\"", outcome.as_str())
            );
        }
        for outcome in MemberOutcome::ALL {
            assert_eq!(outcome.as_str().parse::<MemberOutcome>().unwrap(), outcome);
            assert_eq!(
                serde_json::to_string(&outcome).unwrap(),
                format!("\"{}\"", outcome.as_str())
            );
        }
        assert!("Ready".parse::<BatchState>().is_err());
    }

    #[test]
    fn the_state_machine_is_exactly_the_documented_one() {
        use BatchState::*;
        let allowed = [
            (Assembling, Ready),
            (Assembling, FailedLocal),
            (Assembling, Discarded),
            (Assembling, DryRun),
            (Ready, HandedOff),
            (Ready, Discarded),
            (HandedOff, Landed),
            (HandedOff, GithubFailed),
            (HandedOff, Ready),
            (GithubFailed, HandedOff),
            (GithubFailed, Landed),
            (GithubFailed, Discarded),
        ];
        for from in BatchState::ALL {
            for to in BatchState::ALL {
                assert_eq!(
                    from.can_transition(to),
                    allowed.contains(&(from, to)),
                    "{from} -> {to}"
                );
            }
        }
        for state in [Landed, FailedLocal, Discarded, DryRun] {
            assert!(state.is_final(), "{state}");
        }
        for state in [Assembling, Ready, HandedOff, GithubFailed] {
            assert!(!state.is_final(), "{state}");
        }
    }

    #[test]
    fn outcomes_map_to_states() {
        assert_eq!(Outcome::Ready.state(), BatchState::Ready);
        assert_eq!(Outcome::ReadyPartial.state(), BatchState::Ready);
        assert_eq!(Outcome::Unknown.state(), BatchState::FailedLocal);
        assert_eq!(Outcome::TargetRed.state(), BatchState::FailedLocal);
        assert_eq!(Outcome::Interrupted.state(), BatchState::Discarded);
        for outcome in Outcome::ALL {
            assert!(BatchState::Assembling.can_transition(outcome.state()));
            assert_eq!(outcome.is_ready(), outcome.state() == BatchState::Ready);
        }
    }
}
