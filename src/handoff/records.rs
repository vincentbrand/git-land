//! Handoff records: what the tool has decided to send to GitHub.
//!
//! A row of `handoffs` says "ref `<ref_name>` on remote `<remote>` may be
//! set to exactly commit `<sha>`". The pre-push gate
//! ([`crate::handoff::gate`]) allows a push only when it finds such a row,
//! so a handoff must be recorded *before* its push. The orchestration then
//! moves the row through its statuses as the PR is opened, checked and
//! merged.
//!
//! `pr_checks` holds what GitHub's runners answered per job for a handoff.
//! Drift detection (plan 06) compares it with the local verdicts, and the
//! savings report takes its run durations from it.

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::clock::parse_timestamp;
use crate::error::{Error, Result};
use crate::state::db::Migration;

use super::github::{CheckRun, CheckStatus};

pub const MIGRATIONS: &[Migration] = &[
    (
        "handoff-001-handoffs",
        "CREATE TABLE handoffs (
             id            INTEGER PRIMARY KEY AUTOINCREMENT,
             kind          TEXT NOT NULL CHECK (kind IN ('batch', 'regular')),
             remote        TEXT NOT NULL,
             ref_name      TEXT NOT NULL,
             sha           TEXT NOT NULL,
             target_branch TEXT NOT NULL,
             batch_id      TEXT,
             branch        TEXT,
             status        TEXT NOT NULL CHECK (status IN (
                               'recorded', 'pushed', 'pr_open', 'failed',
                               'merged', 'closed', 'abandoned', 'superseded')),
             pr_number     INTEGER,
             pr_url        TEXT,
             created_at    INTEGER NOT NULL,
             updated_at    INTEGER NOT NULL,
             UNIQUE (remote, ref_name, sha)
         );
         CREATE INDEX handoffs_by_status ON handoffs (status);
         CREATE INDEX handoffs_by_batch ON handoffs (batch_id);",
    ),
    (
        "handoff-002-pr-checks",
        "CREATE TABLE pr_checks (
             handoff_id       INTEGER NOT NULL REFERENCES handoffs (id) ON DELETE CASCADE,
             batch_id         TEXT,
             job_name         TEXT NOT NULL,
             workflow         TEXT NOT NULL DEFAULT '',
             event            TEXT NOT NULL DEFAULT '',
             result           TEXT NOT NULL CHECK (result IN (
                                  'pending', 'success', 'failure', 'skipped', 'cancelled')),
             state            TEXT NOT NULL DEFAULT '',
             link             TEXT,
             started_at       TEXT,
             completed_at     TEXT,
             duration_seconds INTEGER,
             recorded_at      INTEGER NOT NULL,
             PRIMARY KEY (handoff_id, workflow, job_name, event)
         );
         CREATE INDEX pr_checks_by_batch ON pr_checks (batch_id);
         CREATE INDEX pr_checks_by_job ON pr_checks (job_name);",
    ),
];

/// Why something is sent to GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandoffKind {
    /// The integration branch of a ready batch.
    Batch,
    /// One branch on the regular path (unknown verdict, or split from a
    /// failed batch).
    Regular,
}

impl HandoffKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HandoffKind::Batch => "batch",
            HandoffKind::Regular => "regular",
        }
    }

    fn parse(text: &str) -> Result<HandoffKind> {
        match text {
            "batch" => Ok(HandoffKind::Batch),
            "regular" => Ok(HandoffKind::Regular),
            other => Err(Error::State(format!("invalid handoff kind `{other}`"))),
        }
    }
}

/// Where a handoff is in its life.
///
/// ```text
/// recorded ──► pushed ──► pr_open ──► merged
///                            ├─► failed   (GitHub red, PR still open)
///                            └─► closed   (PR closed without a merge)
/// any open state ──► abandoned  (the tool gave it up)
///                └─► superseded (the same ref was handed off at a new commit)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandoffStatus {
    /// Decided and written down; the push has not been confirmed yet.
    Recorded,
    /// The ref is on the remote at the recorded commit; no PR yet.
    Pushed,
    /// The PR is open and GitHub is checking it (or it waits for a merge).
    PrOpen,
    /// GitHub's checks failed. The PR stays open until `retry` or `split`.
    Failed,
    /// The PR was merged.
    Merged,
    /// The PR was closed without a merge.
    Closed,
    /// Given up by the tool before it was merged.
    Abandoned,
    /// Replaced by a handoff of the same ref at another commit.
    Superseded,
}

impl HandoffStatus {
    pub const ALL: [HandoffStatus; 8] = [
        HandoffStatus::Recorded,
        HandoffStatus::Pushed,
        HandoffStatus::PrOpen,
        HandoffStatus::Failed,
        HandoffStatus::Merged,
        HandoffStatus::Closed,
        HandoffStatus::Abandoned,
        HandoffStatus::Superseded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HandoffStatus::Recorded => "recorded",
            HandoffStatus::Pushed => "pushed",
            HandoffStatus::PrOpen => "pr_open",
            HandoffStatus::Failed => "failed",
            HandoffStatus::Merged => "merged",
            HandoffStatus::Closed => "closed",
            HandoffStatus::Abandoned => "abandoned",
            HandoffStatus::Superseded => "superseded",
        }
    }

    fn parse(text: &str) -> Result<HandoffStatus> {
        HandoffStatus::ALL
            .into_iter()
            .find(|status| status.as_str() == text)
            .ok_or_else(|| Error::State(format!("invalid handoff status `{text}`")))
    }

    /// True while the pre-push gate lets this handoff through: the push is
    /// still expected (`recorded`) or would change nothing (`pushed`,
    /// `pr_open`). Everything else is over, and pushing the ref again would
    /// only recreate a branch on GitHub.
    pub fn allows_push(self) -> bool {
        matches!(
            self,
            HandoffStatus::Recorded | HandoffStatus::Pushed | HandoffStatus::PrOpen
        )
    }

    /// True while the handoff still needs attention from the orchestration
    /// (everything before `merged`, `closed`, `abandoned`, `superseded`).
    pub fn is_open(self) -> bool {
        matches!(
            self,
            HandoffStatus::Recorded
                | HandoffStatus::Pushed
                | HandoffStatus::PrOpen
                | HandoffStatus::Failed
        )
    }
}

impl std::fmt::Display for HandoffStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A handoff to record. `ref_name` may be a branch name (`land/batch-7`)
/// or a full ref (`refs/heads/land/batch-7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHandoff {
    pub kind: HandoffKind,
    /// Remote name, normally `target.remote`.
    pub remote: String,
    pub ref_name: String,
    /// Full commit id the remote ref may be set to.
    pub sha: String,
    /// Base branch of the PR.
    pub target_branch: String,
    /// The batch this belongs to (also set for branches split from one).
    pub batch_id: Option<String>,
    /// The local source branch, for the regular path.
    pub branch: Option<String>,
}

impl NewHandoff {
    /// The integration branch of batch `batch_id`.
    pub fn batch(
        remote: &str,
        branch: &str,
        sha: &str,
        target_branch: &str,
        batch_id: &str,
    ) -> NewHandoff {
        NewHandoff {
            kind: HandoffKind::Batch,
            remote: remote.to_string(),
            ref_name: branch.to_string(),
            sha: sha.to_string(),
            target_branch: target_branch.to_string(),
            batch_id: Some(batch_id.to_string()),
            branch: None,
        }
    }

    /// Local branch `branch`, pushed under its own name.
    pub fn regular(remote: &str, branch: &str, sha: &str, target_branch: &str) -> NewHandoff {
        NewHandoff {
            kind: HandoffKind::Regular,
            remote: remote.to_string(),
            ref_name: branch.to_string(),
            sha: sha.to_string(),
            target_branch: target_branch.to_string(),
            batch_id: None,
            branch: Some(branch.to_string()),
        }
    }
}

/// A stored handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub id: i64,
    pub kind: HandoffKind,
    pub remote: String,
    /// Always a full ref, `refs/heads/...`.
    pub ref_name: String,
    pub sha: String,
    pub target_branch: String,
    pub batch_id: Option<String>,
    pub branch: Option<String>,
    pub status: HandoffStatus,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    pub updated_at: i64,
}

impl Handoff {
    /// The remote branch name without `refs/heads/`; what `gh` calls the
    /// head of the PR.
    pub fn head_branch(&self) -> &str {
        self.ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.ref_name)
    }
}

/// `land/batch-7` and `refs/heads/land/batch-7` both become the full ref.
pub fn full_ref(name: &str) -> String {
    if name.starts_with("refs/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

/// True for a full object id: 40 (SHA-1) or 64 (SHA-256) hex digits.
pub fn is_full_sha(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

const COLUMNS: &str = "id, kind, remote, ref_name, sha, target_branch, batch_id, branch, \
                       status, pr_number, pr_url, created_at, updated_at";

fn from_row(row: &Row<'_>) -> rusqlite::Result<(Handoff, String, String)> {
    let kind: String = row.get(1)?;
    let status: String = row.get(8)?;
    let pr_number: Option<i64> = row.get(9)?;
    Ok((
        Handoff {
            id: row.get(0)?,
            kind: HandoffKind::Batch,
            remote: row.get(2)?,
            ref_name: row.get(3)?,
            sha: row.get(4)?,
            target_branch: row.get(5)?,
            batch_id: row.get(6)?,
            branch: row.get(7)?,
            status: HandoffStatus::Recorded,
            pr_number: pr_number.and_then(|n| u64::try_from(n).ok()),
            pr_url: row.get(10)?,
            created_at: row.get(11)?,
            updated_at: row.get(12)?,
        },
        kind,
        status,
    ))
}

fn finish(raw: (Handoff, String, String)) -> Result<Handoff> {
    let (mut handoff, kind, status) = raw;
    handoff.kind = HandoffKind::parse(&kind)?;
    handoff.status = HandoffStatus::parse(&status)?;
    Ok(handoff)
}

fn query(conn: &Connection, tail: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Vec<Handoff>> {
    let mut statement = conn.prepare(&format!("SELECT {COLUMNS} FROM handoffs {tail}"))?;
    let rows = statement
        .query_map(args, from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(finish).collect()
}

/// Run `work` inside `BEGIN IMMEDIATE`, so the read-modify-write cannot
/// interleave with another process.
fn immediate<T>(conn: &Connection, work: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match work() {
        Ok(value) => {
            conn.execute_batch("COMMIT")?;
            Ok(value)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

/// Write down that `new.ref_name` on `new.remote` may be pushed at exactly
/// `new.sha`. Call this before the push; the gate blocks it otherwise.
///
/// Only branches other than the target branch can be handed off, and only
/// at a full commit id.
///
/// Idempotent, so a restart can simply record again:
///
/// - the same remote, ref and commit already recorded → that row is
///   returned unchanged (a row that had been `abandoned` or `superseded` is
///   reopened as `recorded`);
/// - still-open handoffs of the same ref at *another* commit become
///   `superseded`, so only one commit per ref can pass the gate.
pub fn record_handoff(conn: &Connection, new: &NewHandoff, now: i64) -> Result<Handoff> {
    let sha = new.sha.to_ascii_lowercase();
    if !is_full_sha(&sha) {
        return Err(Error::State(format!(
            "a handoff needs a full commit id, got `{}`",
            new.sha
        )));
    }
    if new.remote.trim().is_empty() || new.ref_name.trim().is_empty() {
        return Err(Error::State(
            "a handoff needs a remote and a ref name".to_string(),
        ));
    }
    let ref_name = full_ref(&new.ref_name);
    if !ref_name.starts_with("refs/heads/") {
        return Err(Error::State(format!(
            "only branches can be handed off, not `{ref_name}`"
        )));
    }
    if ref_name == full_ref(&new.target_branch) {
        return Err(Error::State(format!(
            "`{}` is the target branch; it is never handed off, changes reach it through a PR",
            new.target_branch
        )));
    }
    immediate(conn, || {
        conn.execute(
            "UPDATE handoffs SET status = 'superseded', updated_at = ?4
             WHERE remote = ?1 AND ref_name = ?2 AND sha <> ?3
               AND status IN ('recorded', 'pushed', 'pr_open', 'failed')",
            params![new.remote, ref_name, sha, now],
        )?;
        if let Some(existing) = find_handoff(conn, &new.remote, &ref_name, &sha)? {
            if matches!(
                existing.status,
                HandoffStatus::Abandoned | HandoffStatus::Superseded
            ) {
                set_status(conn, existing.id, HandoffStatus::Recorded, now)?;
                return get_handoff(conn, existing.id);
            }
            return Ok(existing);
        }
        conn.execute(
            "INSERT INTO handoffs
                 (kind, remote, ref_name, sha, target_branch, batch_id, branch,
                  status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'recorded', ?8, ?8)",
            params![
                new.kind.as_str(),
                new.remote,
                ref_name,
                sha,
                new.target_branch,
                new.batch_id,
                new.branch,
                now
            ],
        )?;
        get_handoff(conn, conn.last_insert_rowid())
    })
}

/// The handoff with this id.
pub fn get_handoff(conn: &Connection, id: i64) -> Result<Handoff> {
    query(conn, "WHERE id = ?1", &[&id])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::State(format!("handoff {id} does not exist")))
}

/// The handoff of `ref_name` (branch name or full ref) on `remote` at
/// exactly `sha`, whatever its status.
pub fn find_handoff(
    conn: &Connection,
    remote: &str,
    ref_name: &str,
    sha: &str,
) -> Result<Option<Handoff>> {
    let ref_name = full_ref(ref_name);
    let sha = sha.to_ascii_lowercase();
    Ok(query(
        conn,
        "WHERE remote = ?1 AND ref_name = ?2 AND sha = ?3",
        &[&remote, &ref_name, &sha],
    )?
    .into_iter()
    .next())
}

/// Every handoff of `ref_name` on `remote`, newest first.
pub fn handoffs_for_ref(conn: &Connection, remote: &str, ref_name: &str) -> Result<Vec<Handoff>> {
    let ref_name = full_ref(ref_name);
    query(
        conn,
        "WHERE remote = ?1 AND ref_name = ?2 ORDER BY id DESC",
        &[&remote, &ref_name],
    )
}

/// Every handoff of batch `batch_id` (the batch PR and any regular PRs
/// split from it), oldest first.
pub fn handoffs_for_batch(conn: &Connection, batch_id: &str) -> Result<Vec<Handoff>> {
    query(conn, "WHERE batch_id = ?1 ORDER BY id", &[&batch_id])
}

/// Handoffs in any of `statuses`, oldest first. With
/// `&[Recorded, Pushed, PrOpen]` this is the work list after a restart.
pub fn handoffs_with_status(conn: &Connection, statuses: &[HandoffStatus]) -> Result<Vec<Handoff>> {
    let mut all = query(conn, "ORDER BY id", &[])?;
    all.retain(|handoff| statuses.contains(&handoff.status));
    Ok(all)
}

/// Handoffs that still need attention (see [`HandoffStatus::is_open`]).
pub fn open_handoffs(conn: &Connection) -> Result<Vec<Handoff>> {
    let open: Vec<HandoffStatus> = HandoffStatus::ALL
        .into_iter()
        .filter(|status| status.is_open())
        .collect();
    handoffs_with_status(conn, &open)
}

/// Move a handoff to `status`.
pub fn set_status(conn: &Connection, id: i64, status: HandoffStatus, now: i64) -> Result<()> {
    let changed = conn.execute(
        "UPDATE handoffs SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, status.as_str(), now],
    )?;
    if changed == 0 {
        return Err(Error::State(format!("handoff {id} does not exist")));
    }
    Ok(())
}

/// Store the PR of a handoff and mark it `pr_open`.
pub fn set_pr(conn: &Connection, id: i64, number: u64, url: &str, now: i64) -> Result<()> {
    let number = i64::try_from(number)
        .map_err(|_| Error::State(format!("PR number {number} is out of range")))?;
    let changed = conn.execute(
        "UPDATE handoffs SET pr_number = ?2, pr_url = ?3, status = 'pr_open', updated_at = ?4
         WHERE id = ?1",
        params![id, number, url, now],
    )?;
    if changed == 0 {
        return Err(Error::State(format!("handoff {id} does not exist")));
    }
    Ok(())
}

/// One job result from GitHub, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCheck {
    pub handoff_id: i64,
    pub batch_id: Option<String>,
    /// The check's name on GitHub (the job's display name).
    pub job_name: String,
    /// Workflow name, empty when GitHub did not say.
    pub workflow: String,
    /// The event that started the run (`pull_request`, `push`), may be empty.
    pub event: String,
    pub result: CheckStatus,
    /// GitHub's own state word, e.g. `TIMED_OUT`.
    pub state: String,
    pub link: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    /// Runner time of the job, once it has finished.
    pub duration_seconds: Option<i64>,
    pub recorded_at: i64,
}

fn duration_of(run: &CheckRun) -> Option<i64> {
    let started = parse_timestamp(run.started_at.as_deref()?).ok()?;
    let completed = parse_timestamp(run.completed_at.as_deref()?).ok()?;
    // gh prints year 1 for "not yet".
    (started > 0 && completed >= started).then_some(completed - started)
}

/// Store GitHub's per-job results for a handoff, replacing earlier answers
/// for the same job. Call it on every poll or once at the end; the last
/// call wins.
pub fn record_checks(
    conn: &Connection,
    handoff_id: i64,
    runs: &[CheckRun],
    now: i64,
) -> Result<()> {
    let handoff = get_handoff(conn, handoff_id)?;
    immediate(conn, || {
        for run in runs {
            conn.execute(
                "INSERT INTO pr_checks
                     (handoff_id, batch_id, job_name, workflow, event, result, state, link,
                      started_at, completed_at, duration_seconds, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT (handoff_id, workflow, job_name, event) DO UPDATE SET
                     batch_id = excluded.batch_id,
                     result = excluded.result,
                     state = excluded.state,
                     link = excluded.link,
                     started_at = excluded.started_at,
                     completed_at = excluded.completed_at,
                     duration_seconds = excluded.duration_seconds,
                     recorded_at = excluded.recorded_at",
                params![
                    handoff_id,
                    handoff.batch_id,
                    run.name,
                    run.workflow,
                    run.event,
                    run.status.as_str(),
                    run.state,
                    run.link,
                    run.started_at,
                    run.completed_at,
                    duration_of(run),
                    now
                ],
            )?;
        }
        Ok(())
    })
}

fn checks_query(
    conn: &Connection,
    tail: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<StoredCheck>> {
    let mut statement = conn.prepare(&format!(
        "SELECT handoff_id, batch_id, job_name, workflow, event, result, state, link,
                started_at, completed_at, duration_seconds, recorded_at
         FROM pr_checks {tail}"
    ))?;
    let rows = statement
        .query_map(args, |row| {
            Ok((
                StoredCheck {
                    handoff_id: row.get(0)?,
                    batch_id: row.get(1)?,
                    job_name: row.get(2)?,
                    workflow: row.get(3)?,
                    event: row.get(4)?,
                    result: CheckStatus::Pending,
                    state: row.get(6)?,
                    link: row.get(7)?,
                    started_at: row.get(8)?,
                    completed_at: row.get(9)?,
                    duration_seconds: row.get(10)?,
                    recorded_at: row.get(11)?,
                },
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(mut check, result)| {
            check.result = CheckStatus::parse(&result)
                .ok_or_else(|| Error::State(format!("invalid check result `{result}`")))?;
            Ok(check)
        })
        .collect()
}

/// GitHub's per-job results of one handoff, by workflow and job name.
pub fn checks_for(conn: &Connection, handoff_id: i64) -> Result<Vec<StoredCheck>> {
    checks_query(
        conn,
        "WHERE handoff_id = ?1 ORDER BY workflow, job_name, event",
        &[&handoff_id],
    )
}

/// GitHub's per-job results of every handoff of a batch.
pub fn checks_for_batch(conn: &Connection, batch_id: &str) -> Result<Vec<StoredCheck>> {
    checks_query(
        conn,
        "WHERE batch_id = ?1 ORDER BY handoff_id, workflow, job_name, event",
        &[&batch_id],
    )
}

/// Average runner seconds one handoff cost on GitHub (the sum of its job
/// durations), over handoffs recorded at or after `since` (unix seconds).
/// `None` when nothing has been measured. This is the "measured duration
/// of the repo's own GitHub runs" of the savings report.
pub fn average_run_seconds(conn: &Connection, since: Option<i64>) -> Result<Option<f64>> {
    Ok(conn
        .query_row(
            "SELECT avg(total) FROM (
                 SELECT sum(duration_seconds) AS total
                 FROM pr_checks
                 WHERE duration_seconds IS NOT NULL AND recorded_at >= ?1
                 GROUP BY handoff_id
             )",
            [since.unwrap_or(i64::MIN)],
            |row| row.get::<_, Option<f64>>(0),
        )
        .optional()?
        .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn conn() -> (tempfile::TempDir, Connection) {
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open(&tmp.path().join("state.db")).unwrap();
        (tmp, conn)
    }

    fn run(name: &str, status: CheckStatus, started: &str, completed: &str) -> CheckRun {
        CheckRun {
            name: name.to_string(),
            workflow: "ci".to_string(),
            event: "pull_request".to_string(),
            status,
            state: status.as_str().to_uppercase(),
            link: Some("https://example.invalid/run".to_string()),
            started_at: Some(started.to_string()),
            completed_at: Some(completed.to_string()),
        }
    }

    #[test]
    fn record_find_and_update() {
        let (_tmp, conn) = conn();
        let new = NewHandoff::batch("origin", "land/batch-7", A, "develop", "7");
        let handoff = record_handoff(&conn, &new, 100).unwrap();
        assert_eq!(handoff.ref_name, "refs/heads/land/batch-7");
        assert_eq!(handoff.head_branch(), "land/batch-7");
        assert_eq!(handoff.status, HandoffStatus::Recorded);
        assert_eq!(handoff.kind, HandoffKind::Batch);
        assert_eq!((handoff.created_at, handoff.updated_at), (100, 100));

        // Found by short or full ref name, and only at the exact commit.
        for name in ["land/batch-7", "refs/heads/land/batch-7"] {
            let found = find_handoff(&conn, "origin", name, A).unwrap().unwrap();
            assert_eq!(found, handoff);
        }
        assert!(find_handoff(&conn, "origin", "land/batch-7", B)
            .unwrap()
            .is_none());
        assert!(find_handoff(&conn, "fork", "land/batch-7", A)
            .unwrap()
            .is_none());

        set_status(&conn, handoff.id, HandoffStatus::Pushed, 110).unwrap();
        set_pr(
            &conn,
            handoff.id,
            12,
            "https://example.invalid/pull/12",
            120,
        )
        .unwrap();
        let stored = get_handoff(&conn, handoff.id).unwrap();
        assert_eq!(stored.status, HandoffStatus::PrOpen);
        assert_eq!(stored.pr_number, Some(12));
        assert_eq!(stored.updated_at, 120);
        assert_eq!(
            handoffs_for_batch(&conn, "7").unwrap(),
            vec![stored.clone()]
        );
        assert_eq!(open_handoffs(&conn).unwrap(), vec![stored]);
        assert!(set_status(&conn, 999, HandoffStatus::Merged, 1).is_err());
    }

    #[test]
    fn recording_twice_returns_the_same_row() {
        let (_tmp, conn) = conn();
        let new = NewHandoff::regular("origin", "agent/x", A, "develop");
        let first = record_handoff(&conn, &new, 1).unwrap();
        set_status(&conn, first.id, HandoffStatus::Pushed, 2).unwrap();
        let again = record_handoff(&conn, &new, 3).unwrap();
        assert_eq!(again.id, first.id);
        assert_eq!(again.status, HandoffStatus::Pushed, "status is kept");
        assert_eq!(again.branch.as_deref(), Some("agent/x"));
        let upper = NewHandoff {
            sha: A.to_uppercase(),
            ..new
        };
        assert_eq!(record_handoff(&conn, &upper, 4).unwrap().id, first.id);
    }

    #[test]
    fn a_new_commit_supersedes_the_old_handoff_of_the_ref() {
        let (_tmp, conn) = conn();
        let old = record_handoff(
            &conn,
            &NewHandoff::regular("origin", "agent/x", A, "develop"),
            1,
        )
        .unwrap();
        let new = record_handoff(
            &conn,
            &NewHandoff::regular("origin", "agent/x", B, "develop"),
            2,
        )
        .unwrap();
        assert_ne!(old.id, new.id);
        assert_eq!(
            get_handoff(&conn, old.id).unwrap().status,
            HandoffStatus::Superseded
        );
        assert!(!HandoffStatus::Superseded.allows_push());
        // Going back to the first commit reopens its row and closes the other.
        let back = record_handoff(
            &conn,
            &NewHandoff::regular("origin", "agent/x", A, "develop"),
            3,
        )
        .unwrap();
        assert_eq!(back.id, old.id);
        assert_eq!(back.status, HandoffStatus::Recorded);
        assert_eq!(
            get_handoff(&conn, new.id).unwrap().status,
            HandoffStatus::Superseded
        );
        let newest_first: Vec<i64> = handoffs_for_ref(&conn, "origin", "agent/x")
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(newest_first, vec![new.id, old.id]);
    }

    #[test]
    fn merged_handoffs_are_not_reopened() {
        let (_tmp, conn) = conn();
        let new = NewHandoff::batch("origin", "land/batch-1", A, "develop", "1");
        let handoff = record_handoff(&conn, &new, 1).unwrap();
        set_status(&conn, handoff.id, HandoffStatus::Merged, 2).unwrap();
        let again = record_handoff(&conn, &new, 3).unwrap();
        assert_eq!(again.status, HandoffStatus::Merged);
        assert!(!again.status.allows_push());
    }

    #[test]
    fn invalid_handoffs_are_rejected() {
        let (_tmp, conn) = conn();
        for (name, sha) in [
            ("agent/x", "abc123"),
            ("agent/x", "HEAD"),
            ("refs/tags/v1", A),
            ("develop", A),
            ("refs/heads/develop", A),
            ("", A),
        ] {
            let new = NewHandoff::regular("origin", name, sha, "develop");
            let err = record_handoff(&conn, &new, 1).unwrap_err().to_string();
            assert_eq!(err.lines().count(), 1, "{err}");
        }
    }

    #[test]
    fn status_words_round_trip_and_gate_set_is_small() {
        for status in HandoffStatus::ALL {
            assert_eq!(HandoffStatus::parse(status.as_str()).unwrap(), status);
        }
        let pushable: Vec<_> = HandoffStatus::ALL
            .into_iter()
            .filter(|s| s.allows_push())
            .collect();
        assert_eq!(
            pushable,
            [
                HandoffStatus::Recorded,
                HandoffStatus::Pushed,
                HandoffStatus::PrOpen
            ]
        );
    }

    #[test]
    fn checks_are_stored_per_job_and_updated_in_place() {
        let (_tmp, conn) = conn();
        let handoff = record_handoff(
            &conn,
            &NewHandoff::batch("origin", "land/batch-3", A, "develop", "3"),
            1,
        )
        .unwrap();
        let zero = "0001-01-01T00:00:00Z";
        let start = "2026-01-01T00:00:00Z";
        record_checks(
            &conn,
            handoff.id,
            &[
                run("test", CheckStatus::Pending, start, zero),
                run("lint", CheckStatus::Success, start, "2026-01-01T00:00:30Z"),
            ],
            10,
        )
        .unwrap();
        let stored = checks_for(&conn, handoff.id).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].job_name, "test");
        assert_eq!(stored[1].result, CheckStatus::Pending);
        assert_eq!(stored[1].duration_seconds, None);
        assert_eq!(stored[0].duration_seconds, Some(30));
        assert_eq!(stored[0].batch_id.as_deref(), Some("3"));

        record_checks(
            &conn,
            handoff.id,
            &[run(
                "test",
                CheckStatus::Failure,
                start,
                "2026-01-01T00:02:00Z",
            )],
            20,
        )
        .unwrap();
        let by_batch = checks_for_batch(&conn, "3").unwrap();
        assert_eq!(by_batch.len(), 2);
        let test = by_batch.iter().find(|c| c.job_name == "test").unwrap();
        assert_eq!(test.result, CheckStatus::Failure);
        assert_eq!(test.duration_seconds, Some(120));
        assert_eq!(test.recorded_at, 20);

        // 30 s + 120 s for the one handoff measured so far.
        assert_eq!(average_run_seconds(&conn, None).unwrap(), Some(150.0));
        assert_eq!(average_run_seconds(&conn, Some(15)).unwrap(), Some(120.0));
        assert_eq!(average_run_seconds(&conn, Some(99)).unwrap(), None);
        assert!(record_checks(&conn, 999, &[], 1).is_err());
    }
}
