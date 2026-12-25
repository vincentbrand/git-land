//! Skip list and drift detection — owned by **plan 06**.
//!
//! Two things are learned from what happened, and both can only ever turn
//! a local result into **unknown**, never into green:
//!
//! - **Skip list** ([`skips`]): a job that keeps coming back unknown for the
//!   same reason stops being tried locally (`learning.skip_after`,
//!   `learning.skip_retry_days`).
//! - **Drift** ([`drift`]): a job that is green locally and red on GitHub
//!   `learning.drift_limit` times within `learning.drift_window_days` is no
//!   longer trusted locally until somebody clears it.
//!
//! # Who calls what
//!
//! | Caller | Call | When |
//! |---|---|---|
//! | verdict engine (plan 02) | [`preflight_override`] | for every planned job of every check, and for every stored result read from the cache |
//! | worker (plan 03) | [`observe_check`] | once per verdict stored in the queue |
//! | `git land check`, batch assembly (plan 04) | [`observe_run`] | once per engine result that was not stored in the queue: a direct check, and every run of a batch (final, bisect, confirmation) |
//! | handoff orchestration | [`compare_batch`] | after [`crate::handoff::follow`] of a **batch** handoff answered `Red`, `Green` or `Merged` (any time is fine: it is idempotent and ignores checks that are not final) |
//! | handoff orchestration | [`should_sample_red`], [`record_red_sample`], [`compare_red_sample`] | the reverse sample of `learning.red_sample_rate`, see [`drift`] |
//! | `git land skips` | [`skip_entries`], [`demotions`], [`preflight_unknowns`], [`clear`], [`clear_all`] | |
//! | `git land report` | [`job_stats`], [`comparison_counts`], [`drift_events`], [`red_sample_counts`] | |
//!
//! # Safety properties
//!
//! - Nothing in this module produces a verdict. The only way it reaches a
//!   check is the `Option<String>` of [`preflight_override`], which the
//!   engine turns into unknown (`preflight-override`), for a result that
//!   was just computed and for one read from the cache alike.
//! - The skip list is an optimisation and fails open: when it cannot prove
//!   that an entry applies to the commit being checked, or cannot read its
//!   own tables, the job is tried for real. Drift demotion is a matter of
//!   trust and fails closed: an unreadable table is an error, not a green.
//! - Nothing is skipped forever: an entry is tried again when the workflow
//!   changes, when `act` changes, after `learning.skip_retry_days`, and
//!   whenever somebody runs `git land skips clear <job>`.

pub mod drift;
pub mod matcher;
pub mod skips;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::context::Context;
use crate::engine::CheckResult;
use crate::error::{Error, Result};
use crate::state::db::Migration;

pub use drift::{
    compare_batch, compare_red_sample, comparison_counts, demotions, drift_events,
    record_github_result, record_red_sample, red_sample_counts, should_sample_red,
    ComparisonCounts, Demotion, DriftEvent, DriftKind, RedSampleCounts,
};
pub use skips::{skip_entries, SkipEntry, SkipState, SKIP_REASONS};

/// Tables owned by this module. Registered in
/// [`crate::state::db::REGISTRY`]; append `(id, sql)` pairs here.
pub const MIGRATIONS: &[Migration] = &[
    (
        "learning-001-job-outcomes",
        // One row per job of every check whose verdict was stored: the
        // history behind "unknown rate per job".
        "CREATE TABLE learning_job_outcomes (
             id          INTEGER PRIMARY KEY AUTOINCREMENT,
             job_id      TEXT    NOT NULL,
             name        TEXT    NOT NULL,
             commit_sha  TEXT    NOT NULL,
             tree        TEXT    NOT NULL,
             status      TEXT    NOT NULL CHECK (status IN ('green','red','unknown','skipped')),
             reason_code TEXT,
             cached      INTEGER NOT NULL DEFAULT 0,
             duration_ms INTEGER NOT NULL DEFAULT 0,
             observed_at INTEGER NOT NULL
         );
         CREATE INDEX learning_job_outcomes_at ON learning_job_outcomes (observed_at);
         CREATE INDEX learning_job_outcomes_job ON learning_job_outcomes (job_id, id);",
    ),
    (
        "learning-002-skips",
        // Evidence: one row per (job, tree) in which the job really ran and
        // could not be judged. The primary key is what keeps a re-queued
        // branch or a replayed result from counting twice.
        "CREATE TABLE learning_skip_evidence (
             job_id      TEXT    NOT NULL,
             tree        TEXT    NOT NULL,
             reason_code TEXT    NOT NULL,
             reason_text TEXT    NOT NULL DEFAULT '',
             workflow_fp TEXT    NOT NULL,
             act_version TEXT    NOT NULL,
             commit_sha  TEXT    NOT NULL,
             observed_at INTEGER NOT NULL,
             PRIMARY KEY (job_id, tree)
         ) WITHOUT ROWID;
         CREATE TABLE learning_skips (
             job_id           TEXT    PRIMARY KEY,
             name             TEXT    NOT NULL,
             workflow_file    TEXT    NOT NULL,
             reason_code      TEXT    NOT NULL,
             reason_text      TEXT    NOT NULL DEFAULT '',
             act_version      TEXT    NOT NULL,
             state            TEXT    NOT NULL CHECK (state IN ('active','retrying')),
             retry_cause      TEXT,
             retry_started_at INTEGER,
             listed_at        INTEGER NOT NULL,
             confirmed_at     INTEGER NOT NULL,
             seen_count       INTEGER NOT NULL,
             last_seen_at     INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE learning_skip_variants (
             job_id      TEXT    NOT NULL REFERENCES learning_skips (job_id) ON DELETE CASCADE,
             workflow_fp TEXT    NOT NULL,
             added_at    INTEGER NOT NULL,
             PRIMARY KEY (job_id, workflow_fp)
         ) WITHOUT ROWID;",
    ),
    (
        "learning-003-drift",
        // One row per (handoff, subject): what comparing the local result
        // with GitHub's said. `subject` is the local job id, or
        // `?<workflow>/<check>` for a GitHub failure no local job matches.
        "CREATE TABLE learning_comparisons (
             id              INTEGER PRIMARY KEY AUTOINCREMENT,
             kind            TEXT    NOT NULL CHECK (kind IN
                 ('agree','drift','unmatched','false-red','red-agree')),
             handoff_id      INTEGER NOT NULL,
             batch_id        TEXT,
             branch          TEXT,
             subject         TEXT    NOT NULL,
             job_id          TEXT,
             job_name        TEXT,
             github_check    TEXT    NOT NULL DEFAULT '',
             github_workflow TEXT    NOT NULL DEFAULT '',
             github_state    TEXT    NOT NULL DEFAULT '',
             github_link     TEXT,
             github_checks   INTEGER NOT NULL DEFAULT 0,
             matched_by      TEXT,
             local_log       TEXT,
             commit_sha      TEXT,
             detected_at     INTEGER NOT NULL,
             UNIQUE (handoff_id, subject)
         );
         CREATE INDEX learning_comparisons_job ON learning_comparisons (job_id, kind);
         CREATE INDEX learning_comparisons_at ON learning_comparisons (detected_at);
         CREATE TABLE learning_demotions (
             job_id     TEXT    PRIMARY KEY,
             name       TEXT    NOT NULL DEFAULT '',
             demoted_at INTEGER NOT NULL,
             events     INTEGER NOT NULL,
             detail     TEXT    NOT NULL DEFAULT ''
         ) WITHOUT ROWID;
         CREATE TABLE learning_drift_clears (
             job_id        TEXT    PRIMARY KEY,
             cleared_at    INTEGER NOT NULL,
             last_event_id INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE learning_red_samples (
             handoff_id  INTEGER PRIMARY KEY,
             branch      TEXT    NOT NULL,
             commit_sha  TEXT    NOT NULL,
             jobs_json   TEXT    NOT NULL,
             local_log   TEXT,
             sampled_at  INTEGER NOT NULL,
             compared_at INTEGER,
             result      TEXT    CHECK (result IN ('false-red','agree','undecided'))
         );",
    ),
    (
        "learning-004-sources",
        // Who made the check a row came from (see [`Source`]); rows written
        // before this are the worker's. `workflow_fp` is the content of the
        // job's workflow file in the checked tree (not set for a skipped
        // job). `learning_runs` has one row per observed engine
        // result, whoever made it: the time it took.
        "ALTER TABLE learning_job_outcomes ADD COLUMN source TEXT NOT NULL DEFAULT 'queue';
         ALTER TABLE learning_job_outcomes ADD COLUMN workflow_fp TEXT;
         CREATE TABLE learning_runs (
             id          INTEGER PRIMARY KEY AUTOINCREMENT,
             source      TEXT    NOT NULL CHECK (source IN ('queue','direct','batch')),
             commit_sha  TEXT    NOT NULL,
             tree        TEXT    NOT NULL,
             verdict     TEXT    NOT NULL,
             cached      INTEGER NOT NULL DEFAULT 0,
             duration_ms INTEGER NOT NULL DEFAULT 0,
             observed_at INTEGER NOT NULL
         );
         CREATE INDEX learning_runs_at ON learning_runs (observed_at);",
    ),
];

/// Who made a check that the learning store is told about. It keeps the
/// report honest: only [`Source::Queue`] checks are "branches processed"
/// (those are counted from the queue's own history, not from here); the
/// others add local compute time and per-job history, nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The worker checked a queued branch and stored the verdict.
    Queue,
    /// `git land check`: asked for by hand, stored nowhere else.
    Direct,
    /// A run of a batch assembly: the final run, a bisect step or the
    /// confirmation of a red.
    Batch,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Queue => "queue",
            Source::Direct => "direct",
            Source::Batch => "batch",
        }
    }
}

/// Hook for the verdict engine (plan 02), called for every job of every
/// check, cached or not: `Some(reason)` when the job must not be trusted
/// locally right now, because it is on the skip list or was demoted for
/// drift. The engine then reports the job as unknown with the category
/// `preflight-override` and this text, and does not start `act` at all
/// when every job is unknown before the run. `workflow_file` is the file
/// name inside the workflow directory (`ci.yml`), `job_id` the job's key
/// in that file.
///
/// The text starts with `drift:` or `skip list:` so people see which of
/// the two it was, and names the command that undoes it.
///
/// - **Drift demotion** applies to every commit, whatever its workflow
///   files say, until `git land skips clear <job>`. A database that cannot
///   be read is an error (the check fails and is tried again); it is never
///   taken as "not demoted".
/// - **Skip list** entries apply only when all of this holds, and the job
///   is tried for real otherwise: the entry is not due for a retry
///   (`learning.skip_retry_days`), `act --version` is what it was when the
///   entry was confirmed, and the workflow file (with the local files it
///   `uses:`) in the scratch checkouts this process is checking right now
///   has the content the entry was learned from. See [`skips`].
///
/// It may only ever turn a result into unknown, and it creates no state:
/// in a repository without `state.db` it answers `None`.
pub fn preflight_override(
    ctx: &Context,
    workflow_file: &str,
    job_id: &str,
) -> Result<Option<String>> {
    let Some(conn) = open_existing(ctx)? else {
        return Ok(None);
    };
    let full = format!("{workflow_file}/{job_id}");
    if let Some(demotion) = drift::demotion_of(&conn, &full)? {
        return Ok(Some(demotion.override_text(ctx)));
    }
    // Best effort from here on: the skip list saves time, it decides
    // nothing. Whatever goes wrong, the job is simply tried.
    Ok(skips::override_for(ctx, &conn, workflow_file, &full).unwrap_or(None))
}

/// Tell the learning store about a check whose verdict was just stored in
/// the queue. Call it **once per stored verdict** (the worker does, right
/// after [`crate::queue::Queue::record_verdict`] applied). Everybody else
/// who runs the engine calls [`observe_run`].
///
/// It records one history row per job (the report's "unknown rate per
/// job") and feeds the skip list: see [`skips`] for what counts.
///
/// An error here must never fail the check: log it as a warning and go on.
pub fn observe_check(ctx: &Context, result: &CheckResult) -> Result<()> {
    observe(ctx, result, Source::Queue)
}

/// Tell the learning store about an engine result that is **not** a
/// verdict stored in the queue: a direct `git land check`
/// ([`Source::Direct`]) or a run of a batch assembly ([`Source::Batch`]).
/// Call it once per result the engine returned, outside any transaction
/// and outside the state lock (it opens its own connection).
///
/// Such a run counts for the skip list like any other (it can add an
/// observation and it can take a job off the list), and for the report's
/// local compute time and per-job history. It is never a "branch
/// processed". A result that came from the cache ran nothing: only the
/// fact that it took no time is stored.
///
/// It cannot fail the caller: an error is written to stderr as a warning.
pub fn observe_run(ctx: &Context, result: &CheckResult, source: Source) {
    if let Err(err) = observe(ctx, result, source) {
        eprintln!(
            "git-land: warning: learning from the {} check of {} failed: {err}",
            source.as_str(),
            result.commit.get(..12).unwrap_or(&result.commit)
        );
    }
}

fn observe(ctx: &Context, result: &CheckResult, source: Source) -> Result<()> {
    let conn = ctx.open_db()?;
    let now = ctx.clock.now();
    // A replay outside the queue is nobody's branch and ran nothing.
    let with_jobs = !(result.cached && source != Source::Queue);
    let git = ctx.git();
    let mut fingerprints: std::collections::HashMap<String, Option<String>> = Default::default();
    // The content of the job's workflow file in the checked tree: what a
    // preflight decision was made for (see [`preflight_unknowns`]).
    let mut decided_for = |job: &crate::engine::JobResult| -> Option<String> {
        if job.is_skipped() {
            return None;
        }
        let (file, _) = job.job_id.split_once('/')?;
        fingerprints
            .entry(file.to_string())
            .or_insert_with(|| {
                skips::fingerprint(&git, &result.tree, &ctx.config.act.workflows, file)
            })
            .clone()
    };
    let rows: Vec<(&crate::engine::JobResult, Option<String>)> = result
        .jobs
        .iter()
        .filter(|job| with_jobs && !job.is_run_level())
        .map(|job| (job, decided_for(job)))
        .collect();
    immediate(&conn, || {
        conn.execute(
            "INSERT INTO learning_runs
                 (source, commit_sha, tree, verdict, cached, duration_ms, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                source.as_str(),
                result.commit,
                result.tree,
                result.verdict.to_string(),
                result.cached,
                i64::try_from(result.duration_ms).unwrap_or(i64::MAX),
                now
            ],
        )?;
        for (job, workflow_fp) in &rows {
            conn.execute(
                "INSERT INTO learning_job_outcomes
                     (job_id, name, commit_sha, tree, status, reason_code, cached,
                      duration_ms, observed_at, source, workflow_fp)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    job.job_id,
                    job.name,
                    result.commit,
                    result.tree,
                    job.status().as_str(),
                    job.reason_code(),
                    result.cached,
                    i64::try_from(job.duration_ms).unwrap_or(i64::MAX),
                    now,
                    source.as_str(),
                    workflow_fp
                ],
            )?;
        }
        Ok(())
    })?;
    skips::learn(ctx, &conn, result)
}

/// Time spent in engine runs of one [`Source`], from [`observe_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunTime {
    /// Results observed, replays from the cache included.
    pub runs: u64,
    /// Those that really ran.
    pub ran: u64,
    /// What the ones that ran took together.
    pub duration_ms: u64,
}

/// The engine results of `source` observed at or after `since`.
pub fn run_time(conn: &Connection, source: Source, since: Option<i64>) -> Result<RunTime> {
    let (runs, ran, ms): (i64, i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(cached = 0), 0),
                coalesce(sum(CASE WHEN cached = 0 THEN duration_ms ELSE 0 END), 0)
         FROM learning_runs WHERE source = ?1 AND observed_at >= ?2",
        params![source.as_str(), since.unwrap_or(i64::MIN)],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(RunTime {
        runs: count(runs),
        ran: count(ran),
        duration_ms: count(ms),
    })
}

/// Was a batch run of `commit` observed (so its time is in [`run_time`])?
pub fn batch_run_observed(conn: &Connection, commit: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM learning_runs WHERE source = 'batch' AND commit_sha = ?1)",
        [commit],
        |row| row.get(0),
    )?)
}

/// Per-job numbers over the checks observed at or after `since`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobStats {
    pub job_id: String,
    /// The newest name seen for the job.
    pub name: String,
    /// Checks in which the job was green, red or unknown (skipped ones are
    /// left out: they say nothing).
    pub checks: u64,
    pub green: u64,
    pub red: u64,
    pub unknown: u64,
    /// Checks in which the job's own `if:` was false.
    pub skipped: u64,
    /// `unknown / checks`; 0 when there was no check.
    pub unknown_rate: f64,
    /// The most frequent reason code among the unknown ones.
    pub top_reason: Option<String>,
}

/// The history [`observe_check`] and [`observe_run`] wrote, per job,
/// ordered by job id. Every verdict stored in the queue counts once, cached
/// or not: each is one branch that got this answer. Direct checks and batch
/// runs count when they really ran.
pub fn job_stats(conn: &Connection, since: Option<i64>) -> Result<Vec<JobStats>> {
    let since = since.unwrap_or(i64::MIN);
    let mut statement = conn.prepare(
        "SELECT job_id,
                sum(status = 'green'), sum(status = 'red'), sum(status = 'unknown'),
                sum(status = 'skipped'),
                (SELECT name FROM learning_job_outcomes n
                  WHERE n.job_id = o.job_id ORDER BY n.id DESC LIMIT 1)
         FROM learning_job_outcomes o
         WHERE observed_at >= ?1
         GROUP BY job_id ORDER BY job_id",
    )?;
    let rows = statement
        .query_map([since], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stats = Vec::new();
    for (job_id, green, red, unknown, skipped, name) in rows {
        let top_reason: Option<String> = conn
            .query_row(
                "SELECT reason_code FROM learning_job_outcomes
                 WHERE job_id = ?1 AND observed_at >= ?2 AND status = 'unknown'
                   AND reason_code IS NOT NULL
                 GROUP BY reason_code ORDER BY count(*) DESC, reason_code LIMIT 1",
                params![job_id, since],
                |row| row.get(0),
            )
            .optional()?;
        let count = |value: i64| u64::try_from(value).unwrap_or(0);
        let checks = count(green) + count(red) + count(unknown);
        stats.push(JobStats {
            job_id,
            name,
            checks,
            green: count(green),
            red: count(red),
            unknown: count(unknown),
            skipped: count(skipped),
            unknown_rate: ratio(count(unknown), checks),
            top_reason,
        });
    }
    Ok(stats)
}

/// A job that preflight marks unknown on every check where it applies: it
/// never reaches `act`, so it costs no Docker time and is not on the skip
/// list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreflightUnknown {
    pub job_id: String,
    pub name: String,
    pub reason_code: String,
    /// When preflight last decided it (unix seconds).
    pub last_seen_at: i64,
}

/// Jobs that are always unknown locally because preflight decides them
/// from the workflow files alone (unsupported runner, missing secret,
/// ...). Shown by `git land skips` so the list of "not judged locally" is
/// complete.
///
/// Only checks of the workflow file as it is **now** are looked at: its
/// content (with the local files it uses) on the target branch
/// (remote-tracking or local) or at `HEAD`. Of those, the newest check
/// that **said something about the job** decides: the job is listed when
/// that check was decided by preflight.
///
/// - Checks in which the job was skipped (its `if:` was false, or the
///   event did not apply), did not run because of another job, hit an
///   infrastructure problem or were overridden by this module say nothing
///   and do not take the job off the list.
/// - A check in which the job ran (green, red, or unknown for a reason of
///   its own) does: preflight no longer stops it (a secret was configured,
///   a platform mapped).
/// - After a change of the workflow file the job is not listed until a
///   check of the new content decides it again; a branch that carries
///   another version of the file changes nothing.
///
/// Rows from before the content was recorded are compared by the tree
/// they were observed on.
pub fn preflight_unknowns(ctx: &Context) -> Result<Vec<PreflightUnknown>> {
    let Some(conn) = open_existing(ctx)? else {
        return Ok(Vec::new());
    };
    // Newest first per job; the first row that says something decides.
    let mut statement = conn.prepare(
        "SELECT job_id, name, status, reason_code, workflow_fp, tree, observed_at
         FROM learning_job_outcomes
         WHERE status <> 'skipped'
         ORDER BY job_id, id DESC",
    )?;
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
    );
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<Row>>>()?;

    let git = ctx.git();
    let workflows = &ctx.config.act.workflows;
    let target = &ctx.config.target;
    let places = [
        format!("refs/remotes/{}/{}", target.remote, target.branch),
        format!("refs/heads/{}", target.branch),
        "HEAD".to_string(),
    ];
    let mut current: std::collections::HashMap<String, Vec<String>> = Default::default();
    let mut current_of = |file: &str| -> Vec<String> {
        current
            .entry(file.to_string())
            .or_insert_with(|| {
                places
                    .iter()
                    .filter_map(|place| skips::fingerprint(&git, place, workflows, file))
                    .collect()
            })
            .clone()
    };

    let mut then: std::collections::HashMap<(String, String), Option<String>> = Default::default();
    let mut listed = Vec::new();
    let mut decided: Option<String> = None;
    for (job_id, name, status, code, workflow_fp, tree, observed_at) in rows {
        if decided.as_deref() == Some(job_id.as_str()) {
            continue;
        }
        let code = code.unwrap_or_default();
        let says_nothing = status == "unknown"
            && (code.is_empty()
                || code == crate::engine::reason::PREFLIGHT_OVERRIDE
                || code == crate::engine::reason::UPSTREAM_NOT_GREEN
                || skips::SAYS_NOTHING.contains(&code.as_str())
                || crate::engine::reason_is_infrastructure(&code));
        if says_nothing {
            continue;
        }
        let Some((file, _)) = job_id.split_once('/') else {
            continue;
        };
        let fp = workflow_fp.or_else(|| {
            then.entry((tree.clone(), file.to_string()))
                .or_insert_with(|| skips::fingerprint(&git, &tree, workflows, file))
                .clone()
        });
        if !fp.is_some_and(|fp| current_of(file).contains(&fp)) {
            // Another version of the workflow file: not about this one.
            continue;
        }
        decided = Some(job_id.clone());
        if status == "unknown" && skips::PREFLIGHT_REASONS.contains(&code.as_str()) {
            listed.push(PreflightUnknown {
                job_id,
                name,
                reason_code: code,
                last_seen_at: observed_at,
            });
        }
    }
    Ok(listed)
}

/// What [`clear`] removed for one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cleared {
    pub job_id: String,
    /// The job was on the skip list (listed or being retried).
    pub skip: bool,
    /// The job was demoted for drift.
    pub demotion: bool,
}

/// `git land skips clear <job>`: take one job off the skip list and lift
/// its drift demotion, whichever it has. `job` is the full job id
/// (`ci.yml/test`) or the job key alone (`test`) when only one listed job
/// has it.
///
/// After this the job is tried locally again. The evidence that put it on
/// the skip list is forgotten (it takes `learning.skip_after` new
/// observations to list it again), and the drift events recorded so far
/// stay in the report but no longer count towards a new demotion.
pub fn clear(ctx: &Context, job: &str) -> Result<Cleared> {
    let Some(conn) = open_existing(ctx)? else {
        return Err(not_listed(job, &[]));
    };
    let listed = listed_jobs(&conn)?;
    let matches: Vec<&String> = if listed.iter().any(|id| id == job) {
        listed.iter().filter(|id| *id == job).collect()
    } else {
        listed
            .iter()
            .filter(|id| id.split_once('/').is_some_and(|(_, key)| key == job))
            .collect()
    };
    let job_id = match matches.as_slice() {
        [one] => (*one).clone(),
        [] => return Err(not_listed(job, &listed)),
        several => {
            return Err(Error::other(format!(
                "`{job}` is ambiguous: {}",
                several
                    .iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )))
        }
    };
    clear_one(ctx, &conn, &job_id)
}

/// `git land skips clear --all`: [`clear`] for every listed job.
pub fn clear_all(ctx: &Context) -> Result<Vec<Cleared>> {
    let Some(conn) = open_existing(ctx)? else {
        return Ok(Vec::new());
    };
    listed_jobs(&conn)?
        .iter()
        .map(|job_id| clear_one(ctx, &conn, job_id))
        .collect()
}

fn clear_one(ctx: &Context, conn: &Connection, job_id: &str) -> Result<Cleared> {
    let now = ctx.clock.now();
    immediate(conn, || {
        Ok(Cleared {
            job_id: job_id.to_string(),
            skip: skips::remove(conn, job_id)?,
            demotion: drift::clear_demotion(conn, job_id, now)?,
        })
    })
}

/// Job ids that are on the skip list or demoted, sorted, each once.
fn listed_jobs(conn: &Connection) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT job_id FROM learning_skips UNION SELECT job_id FROM learning_demotions
         ORDER BY job_id",
    )?;
    let rows = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(rows)
}

fn not_listed(job: &str, listed: &[String]) -> Error {
    if listed.is_empty() {
        Error::other(format!(
            "`{job}` is not on the skip list and not demoted (nothing is)"
        ))
    } else {
        Error::other(format!(
            "`{job}` is not on the skip list and not demoted; listed: {}",
            listed.join(", ")
        ))
    }
}

/// The database, if the repository has one. Reading must not create state.
pub(crate) fn open_existing(ctx: &Context) -> Result<Option<Connection>> {
    if !ctx.state().db_path().is_file() {
        return Ok(None);
    }
    ctx.open_db().map(Some)
}

/// Run `work` in one `BEGIN IMMEDIATE` transaction.
pub(crate) fn immediate<T>(conn: &Connection, work: impl FnOnce() -> Result<T>) -> Result<T> {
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

/// `part / whole`, 0 when there is nothing to divide by.
pub(crate) fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// Seconds in `days`, saturating.
pub(crate) fn days(days: u64) -> i64 {
    i64::try_from(days.saturating_mul(86_400)).unwrap_or(i64::MAX)
}
