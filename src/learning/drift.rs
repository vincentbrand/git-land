//! Drift: local results compared with GitHub's.
//!
//! # Batches
//!
//! [`compare_batch`] takes the final local run of a batch
//! ([`crate::batch::Batch::result`]) and GitHub's per-job answers for the
//! batch's own PR (`pr_checks` of its handoffs of kind `batch`) and stores
//! one row per local job and handoff:
//!
//! | Local | GitHub | Stored as |
//! |---|---|---|
//! | green | every matching check succeeded | `agree` |
//! | green | at least one matching check failed | `drift` (one event per job and handoff, however many matrix legs failed) |
//! | not green (unknown, skipped, not verified) | anything | nothing: the job did not run on both sides |
//! | — | a failed check that matches no local job | `unmatched` |
//!
//! GitHub checks that are pending, skipped or cancelled say nothing and
//! are left out; "failed" is [`CheckStatus::Failure`] (failed, errored,
//! timed out). Names are matched by [`super::matcher`], which never
//! guesses. A handoff whose commit is not the batch's head is left out:
//! the local run was about another commit.
//!
//! Comparing is **idempotent**: rows are keyed by handoff and job, a
//! second call finds them and adds nothing. It also follows GitHub: when a
//! re-run there turned a failure into a success, the drift event is taken
//! back.
//!
//! # Demotion
//!
//! A job with `learning.drift_limit` drift events detected within the last
//! `learning.drift_window_days` (0 = no window, every event counts) is
//! **demoted**: [`super::preflight_override`] answers unknown for it, for
//! fresh runs and cached results alike, until `git land skips clear
//! <job>`. A demotion does not lapse by itself and is not taken back when
//! its events age out of the window. Clearing remembers the newest event
//! of the job; older events never count again, so a cleared job needs
//! `drift_limit` *new* events to be demoted again. `unmatched` events are
//! reported and demote nobody.
//!
//! # The reverse sample
//!
//! With `learning.red_sample_rate` above 0 a share of locally red branches
//! is sent to GitHub the regular way to catch false reds. The
//! orchestration does the sending; this module decides and compares:
//!
//! ```ignore
//! if learning::should_sample_red(ctx, &entry) {
//!     let handoff = handoff::submit(ctx, &conn, &github, &NewHandoff::regular(..), ..)?;
//!     learning::record_red_sample(ctx, &entry, handoff.id)?;   // idempotent
//! }
//! // later, whenever handoff::follow(..) of that handoff was called:
//! learning::compare_red_sample(ctx, handoff.id)?;              // idempotent
//! ```
//!
//! A locally red job whose matching GitHub checks all succeeded is a
//! `false-red` event; one with a failed check is `red-agree`. Both are
//! reported; neither changes how a job is treated.

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::batch;
use crate::clock::format_rfc3339;
use crate::context::Context;
use crate::engine::{JobResult, JobStatus};
use crate::error::{Error, Result};
use crate::handoff::{self, CheckRun, CheckStatus, HandoffKind, StoredCheck};
use crate::queue::{Entry, State};

use super::matcher::{match_check, LocalJob, Match};
use super::{days, immediate};

/// What a comparison said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriftKind {
    /// Green locally and on GitHub.
    Agree,
    /// Green locally, red on GitHub. The dangerous one.
    Drift,
    /// Red on GitHub, and no local job the check could be matched to.
    Unmatched,
    /// Red locally, green on GitHub (reverse sample).
    FalseRed,
    /// Red locally and on GitHub (reverse sample).
    RedAgree,
}

impl DriftKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DriftKind::Agree => "agree",
            DriftKind::Drift => "drift",
            DriftKind::Unmatched => "unmatched",
            DriftKind::FalseRed => "false-red",
            DriftKind::RedAgree => "red-agree",
        }
    }

    fn parse(text: &str) -> Result<DriftKind> {
        [
            DriftKind::Agree,
            DriftKind::Drift,
            DriftKind::Unmatched,
            DriftKind::FalseRed,
            DriftKind::RedAgree,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == text)
        .ok_or_else(|| Error::State(format!("invalid comparison kind `{text}`")))
    }
}

/// One stored comparison. The ones worth acting on (`drift`, `unmatched`,
/// `false-red`) are what [`compare_batch`], [`compare_red_sample`] and
/// [`drift_events`] return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriftEvent {
    pub id: i64,
    pub kind: DriftKind,
    /// The handoff whose GitHub checks were compared.
    pub handoff_id: i64,
    /// The batch, for a batch handoff.
    pub batch_id: Option<String>,
    /// The branch, for a reverse sample.
    pub branch: Option<String>,
    /// The local job (`<workflow file>/<job key>`); `None` for `unmatched`.
    pub job_id: Option<String>,
    pub job_name: Option<String>,
    /// The GitHub check that decided it (the first failed one, by name).
    pub github_check: String,
    pub github_workflow: String,
    /// GitHub's own state word of that check, e.g. `FAILURE`.
    pub github_state: String,
    /// Link to that check on GitHub: the GitHub half of the log reference.
    pub github_link: Option<String>,
    /// How many GitHub checks stand behind the event (failed matrix legs
    /// for `drift`, successful ones for `agree`).
    pub github_checks: u32,
    /// The [`super::matcher::Rule`] that tied the check to the job.
    pub matched_by: Option<String>,
    /// The local half of the log reference: the `act` log of the run.
    pub local_log: Option<String>,
    /// The commit both sides ran.
    pub commit: Option<String>,
    /// When the tool first saw this (its own clock).
    pub detected_at: i64,
    /// True when this call stored the event; false when it was there
    /// already.
    pub new: bool,
}

const COLUMNS: &str = "id, kind, handoff_id, batch_id, branch, job_id, job_name, github_check, \
     github_workflow, github_state, github_link, github_checks, matched_by, local_log, \
     commit_sha, detected_at";

fn read_event(row: &Row<'_>) -> rusqlite::Result<(DriftEvent, String)> {
    Ok((
        DriftEvent {
            id: row.get(0)?,
            kind: DriftKind::Agree,
            handoff_id: row.get(2)?,
            batch_id: row.get(3)?,
            branch: row.get(4)?,
            job_id: row.get(5)?,
            job_name: row.get(6)?,
            github_check: row.get(7)?,
            github_workflow: row.get(8)?,
            github_state: row.get(9)?,
            github_link: row.get(10)?,
            github_checks: u32::try_from(row.get::<_, i64>(11)?).unwrap_or(u32::MAX),
            matched_by: row.get(12)?,
            local_log: row.get(13)?,
            commit: row.get(14)?,
            detected_at: row.get(15)?,
            new: false,
        },
        row.get::<_, String>(1)?,
    ))
}

fn query_events(
    conn: &Connection,
    tail: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<DriftEvent>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM learning_comparisons {tail}"
    ))?;
    let rows = statement
        .query_map(args, read_event)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(mut event, kind)| {
            event.kind = DriftKind::parse(&kind)?;
            Ok(event)
        })
        .collect()
}

/// A comparison result before it is stored.
struct Finding {
    kind: DriftKind,
    subject: String,
    job_id: Option<String>,
    job_name: Option<String>,
    github_check: String,
    github_workflow: String,
    github_state: String,
    github_link: Option<String>,
    github_checks: u32,
    matched_by: Option<String>,
}

/// GitHub's final answers for one local job.
#[derive(Default)]
struct Answers<'a> {
    passed: Vec<(&'a StoredCheck, &'static str)>,
    failed: Vec<(&'a StoredCheck, &'static str)>,
    pending: bool,
}

/// Sort GitHub's checks by the local job they are about.
fn sort_checks<'a>(
    jobs: &[JobResult],
    checks: &'a [StoredCheck],
) -> (Vec<Answers<'a>>, Vec<(&'a StoredCheck, bool)>) {
    let local: Vec<LocalJob<'_>> = jobs
        .iter()
        .map(|job| LocalJob {
            job_id: &job.job_id,
            name: &job.name,
        })
        .collect();
    let mut answers: Vec<Answers<'a>> = jobs.iter().map(|_| Answers::default()).collect();
    let mut unmatched = Vec::new();
    for check in checks {
        let matched = match_check(&check.job_name, &check.workflow, &local);
        match (matched, check.result) {
            (Match::One(index, _), CheckStatus::Pending) => answers[index].pending = true,
            (Match::One(index, rule), CheckStatus::Success) => {
                answers[index].passed.push((check, rule.as_str()))
            }
            (Match::One(index, rule), CheckStatus::Failure) => {
                answers[index].failed.push((check, rule.as_str()))
            }
            (Match::Ambiguous(_), CheckStatus::Failure) => unmatched.push((check, true)),
            (Match::None, CheckStatus::Failure) => unmatched.push((check, false)),
            // Skipped, cancelled, or a success nobody can place: nothing
            // to compare.
            _ => {}
        }
    }
    (answers, unmatched)
}

fn finding(
    kind: DriftKind,
    job: &JobResult,
    decided_by: &[(&StoredCheck, &'static str)],
) -> Option<Finding> {
    let (check, rule) = decided_by
        .iter()
        .min_by_key(|(check, _)| (&check.workflow, &check.job_name, &check.event))?;
    Some(Finding {
        kind,
        subject: job.job_id.clone(),
        job_id: Some(job.job_id.clone()),
        job_name: Some(job.name.clone()),
        github_check: check.job_name.clone(),
        github_workflow: check.workflow.clone(),
        github_state: check.state.clone(),
        github_link: check.link.clone(),
        github_checks: u32::try_from(decided_by.len()).unwrap_or(u32::MAX),
        matched_by: Some(rule.to_string()),
    })
}

/// Compare the green jobs of a batch's final run with GitHub's checks.
fn batch_findings(jobs: &[JobResult], checks: &[StoredCheck]) -> Vec<Finding> {
    let (answers, unmatched) = sort_checks(jobs, checks);
    let mut findings = Vec::new();
    for (job, answer) in jobs.iter().zip(&answers) {
        // Only a job that ran and passed locally can drift or agree.
        if job.status() != JobStatus::Green {
            continue;
        }
        let found = if !answer.failed.is_empty() {
            finding(DriftKind::Drift, job, &answer.failed)
        } else {
            finding(DriftKind::Agree, job, &answer.passed)
        };
        findings.extend(found);
    }
    for (check, ambiguous) in unmatched {
        let subject = format!("?{}/{}", check.workflow, check.job_name);
        if findings.iter().any(|finding| finding.subject == subject) {
            continue;
        }
        findings.push(Finding {
            kind: DriftKind::Unmatched,
            subject,
            job_id: None,
            job_name: None,
            github_check: check.job_name.clone(),
            github_workflow: check.workflow.clone(),
            github_state: check.state.clone(),
            github_link: check.link.clone(),
            github_checks: 1,
            matched_by: ambiguous.then(|| "ambiguous".to_string()),
        });
    }
    findings
}

/// Compare the red jobs of a branch's own check with GitHub's checks.
fn sample_findings(jobs: &[JobResult], checks: &[StoredCheck]) -> (Vec<Finding>, bool) {
    let (answers, _) = sort_checks(jobs, checks);
    let mut findings = Vec::new();
    let mut undecided = false;
    for (job, answer) in jobs.iter().zip(&answers) {
        if job.status() != JobStatus::Red {
            continue;
        }
        let found = if !answer.failed.is_empty() {
            finding(DriftKind::RedAgree, job, &answer.failed)
        } else if answer.pending {
            // GitHub has not finished this job: not a false red yet.
            None
        } else {
            finding(DriftKind::FalseRed, job, &answer.passed)
        };
        undecided |= found.is_none();
        findings.extend(found);
    }
    (findings, undecided)
}

/// Where the compared handoff comes from.
struct Source<'a> {
    handoff_id: i64,
    batch_id: Option<&'a str>,
    branch: Option<&'a str>,
    commit: &'a str,
    local_log: Option<String>,
    /// The kinds this comparison owns: rows of other kinds are not touched.
    kinds: &'a [DriftKind],
}

/// Make the stored rows of one handoff equal to `findings`: keep what is
/// still true (with its id and detection time), take back what is not,
/// add what is new. Returns the rows, new ones flagged.
fn reconcile(
    conn: &Connection,
    source: &Source<'_>,
    findings: Vec<Finding>,
    now: i64,
) -> Result<Vec<DriftEvent>> {
    let existing = query_events(
        conn,
        "WHERE handoff_id = ?1 ORDER BY id",
        &[&source.handoff_id],
    )?;
    let subject_of = |event: &DriftEvent| match &event.job_id {
        Some(job_id) => job_id.clone(),
        None => format!("?{}/{}", event.github_workflow, event.github_check),
    };
    let mut kept = Vec::new();
    for event in existing {
        if !source.kinds.contains(&event.kind) {
            continue;
        }
        let subject = subject_of(&event);
        match findings
            .iter()
            .find(|finding| finding.subject == subject && finding.kind == event.kind)
        {
            Some(finding) => {
                conn.execute(
                    "UPDATE learning_comparisons SET
                         github_check = ?2, github_workflow = ?3, github_state = ?4,
                         github_link = ?5, github_checks = ?6, matched_by = ?7
                     WHERE id = ?1",
                    params![
                        event.id,
                        finding.github_check,
                        finding.github_workflow,
                        finding.github_state,
                        finding.github_link,
                        finding.github_checks,
                        finding.matched_by
                    ],
                )?;
                kept.push((subject, event.kind));
            }
            None => {
                conn.execute("DELETE FROM learning_comparisons WHERE id = ?1", [event.id])?;
            }
        }
    }
    let mut new_ids = Vec::new();
    for finding in &findings {
        if kept
            .iter()
            .any(|(subject, kind)| *subject == finding.subject && *kind == finding.kind)
        {
            continue;
        }
        conn.execute(
            "INSERT INTO learning_comparisons
                 (kind, handoff_id, batch_id, branch, subject, job_id, job_name, github_check,
                  github_workflow, github_state, github_link, github_checks, matched_by,
                  local_log, commit_sha, detected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                finding.kind.as_str(),
                source.handoff_id,
                source.batch_id,
                source.branch,
                finding.subject,
                finding.job_id,
                finding.job_name,
                finding.github_check,
                finding.github_workflow,
                finding.github_state,
                finding.github_link,
                finding.github_checks,
                finding.matched_by,
                source.local_log,
                source.commit,
                now
            ],
        )?;
        new_ids.push(conn.last_insert_rowid());
    }
    let mut events = query_events(
        conn,
        "WHERE handoff_id = ?1 ORDER BY id",
        &[&source.handoff_id],
    )?;
    for event in &mut events {
        event.new = new_ids.contains(&event.id);
    }
    Ok(events)
}

/// Compare the final local run of batch `batch_id` with what GitHub
/// answered for the batch's PR, store the outcome per job and demote jobs
/// that reached `learning.drift_limit`. Returns the batch's `drift` and
/// `unmatched` events, [`DriftEvent::new`] set on the ones this call
/// found.
///
/// Call it after [`crate::handoff::follow`] of a batch handoff (which
/// stores GitHub's answers), at the latest when it answered `Red`, `Green`
/// or `Merged`. Calling it more often, earlier, or again after a restart
/// is fine: checks that are not final are ignored and nothing is counted
/// twice. A batch without a stored local run or without a batch handoff
/// compares to nothing.
pub fn compare_batch(ctx: &Context, batch_id: i64) -> Result<Vec<DriftEvent>> {
    let conn = ctx.open_db()?;
    let Some(batch) = batch::get(&conn, batch_id)? else {
        return Err(Error::State(format!("there is no batch {batch_id}")));
    };
    let Some(local) = &batch.result else {
        return Ok(Vec::new());
    };
    let id_text = batch_id.to_string();
    let now = ctx.clock.now();
    let mut events = Vec::new();
    for handoff in handoff::handoffs_for_batch(&conn, &id_text)? {
        // Branches split from the batch are regular PRs of their own.
        if handoff.kind != HandoffKind::Batch {
            continue;
        }
        // The local run was about the batch's head and nothing else.
        if batch
            .head_commit
            .as_deref()
            .is_some_and(|head| !head.eq_ignore_ascii_case(&handoff.sha))
        {
            continue;
        }
        let checks = handoff::checks_for(&conn, handoff.id)?;
        let source = Source {
            handoff_id: handoff.id,
            batch_id: Some(&id_text),
            branch: None,
            commit: &handoff.sha,
            local_log: Some(local.log_path.display().to_string()),
            kinds: &[DriftKind::Agree, DriftKind::Drift, DriftKind::Unmatched],
        };
        let stored = immediate(&conn, || {
            let stored = reconcile(&conn, &source, batch_findings(&local.jobs, &checks), now)?;
            for event in stored.iter().filter(|event| event.kind == DriftKind::Drift) {
                if let Some(job_id) = &event.job_id {
                    demote_if_due(ctx, &conn, job_id, event.job_name.as_deref(), now)?;
                }
            }
            Ok(stored)
        })?;
        events.extend(
            stored
                .into_iter()
                .filter(|event| matches!(event.kind, DriftKind::Drift | DriftKind::Unmatched)),
        );
    }
    Ok(events)
}

/// Store GitHub's per-job results for a handoff
/// ([`crate::handoff::record_checks`]) and, when it is a batch handoff,
/// compare them at once ([`compare_batch`]). For callers that poll GitHub
/// themselves; after [`crate::handoff::follow`], which stores the checks
/// already, call [`compare_batch`] alone.
pub fn record_github_result(
    ctx: &Context,
    handoff_id: i64,
    runs: &[CheckRun],
) -> Result<Vec<DriftEvent>> {
    let conn = ctx.open_db()?;
    handoff::record_checks(&conn, handoff_id, runs, ctx.clock.now())?;
    let handoff = handoff::get_handoff(&conn, handoff_id)?;
    drop(conn);
    match (
        handoff.kind,
        handoff.batch_id.as_deref().map(str::parse::<i64>),
    ) {
        (HandoffKind::Batch, Some(Ok(batch_id))) => compare_batch(ctx, batch_id),
        _ => Ok(Vec::new()),
    }
}

/// Drift events of `job_id` that count towards a demotion right now.
fn countable_events(
    ctx: &Context,
    conn: &Connection,
    job_id: &str,
    now: i64,
) -> Result<Vec<DriftEvent>> {
    let window = ctx.config.learning.drift_window_days;
    let oldest = match window {
        0 => i64::MIN,
        window => now.saturating_sub(days(window)),
    };
    query_events(
        conn,
        "WHERE kind = 'drift' AND job_id = ?1 AND detected_at >= ?2
           AND id > coalesce((SELECT last_event_id FROM learning_drift_clears
                              WHERE job_id = ?1), 0)
         ORDER BY id",
        &[&job_id, &oldest],
    )
}

fn demote_if_due(
    ctx: &Context,
    conn: &Connection,
    job_id: &str,
    name: Option<&str>,
    now: i64,
) -> Result<()> {
    if demotion_of(conn, job_id)?.is_some() {
        return Ok(());
    }
    let events = countable_events(ctx, conn, job_id, now)?;
    if events.len() < ctx.config.learning.drift_limit as usize {
        return Ok(());
    }
    let mut batches: Vec<String> = events
        .iter()
        .filter_map(|event| event.batch_id.clone())
        .collect();
    batches.dedup();
    let detail = match batches.as_slice() {
        [] => String::new(),
        [one] => format!("batch {one}"),
        several => format!("batches {}", several.join(", ")),
    };
    conn.execute(
        "INSERT OR IGNORE INTO learning_demotions (job_id, name, demoted_at, events, detail)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            job_id,
            name.unwrap_or(""),
            now,
            i64::try_from(events.len()).unwrap_or(i64::MAX),
            detail
        ],
    )?;
    Ok(())
}

/// A job that is no longer trusted locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Demotion {
    pub job_id: String,
    pub name: String,
    pub demoted_at: i64,
    /// Drift events that counted when it was demoted.
    pub events: u32,
    /// Where they happened, e.g. `batches 3, 5`.
    pub detail: String,
}

impl Demotion {
    /// One line for people: why the job is not trusted.
    pub fn reason(&self) -> String {
        let times = if self.events == 1 { "once" } else { "times" };
        let count = if self.events == 1 {
            String::new()
        } else {
            format!("{} ", self.events)
        };
        let whereabouts = if self.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.detail)
        };
        format!("green locally but red on GitHub {count}{times}{whereabouts}")
    }

    /// The text [`super::preflight_override`] hands to the engine.
    pub(crate) fn override_text(&self, ctx: &Context) -> String {
        let window = match ctx.config.learning.drift_window_days {
            0 => String::new(),
            window => format!(" within {window} days"),
        };
        format!(
            "drift: {}{window}; not trusted locally since {} until `git land skips clear {}`",
            self.reason(),
            format_rfc3339(self.demoted_at),
            self.job_id
        )
    }
}

fn read_demotion(row: &Row<'_>) -> rusqlite::Result<Demotion> {
    Ok(Demotion {
        job_id: row.get(0)?,
        name: row.get(1)?,
        demoted_at: row.get(2)?,
        events: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(u32::MAX),
        detail: row.get(4)?,
    })
}

pub(crate) fn demotion_of(conn: &Connection, job_id: &str) -> Result<Option<Demotion>> {
    Ok(conn
        .query_row(
            "SELECT job_id, name, demoted_at, events, detail FROM learning_demotions
             WHERE job_id = ?1",
            [job_id],
            read_demotion,
        )
        .optional()?)
}

/// Every demoted job, by job id. Empty for a repository without state.
pub fn demotions(ctx: &Context) -> Result<Vec<Demotion>> {
    let Some(conn) = super::open_existing(ctx)? else {
        return Ok(Vec::new());
    };
    let mut statement = conn.prepare(
        "SELECT job_id, name, demoted_at, events, detail FROM learning_demotions ORDER BY job_id",
    )?;
    let rows = statement
        .query_map([], read_demotion)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Lift the demotion of `job_id`, and make sure the events recorded so far
/// never count again. True when the job was demoted.
pub(crate) fn clear_demotion(conn: &Connection, job_id: &str, now: i64) -> Result<bool> {
    let demoted = conn.execute("DELETE FROM learning_demotions WHERE job_id = ?1", [job_id])? > 0;
    if demoted {
        // The newest row of the whole table, not of the job: an event that
        // is taken back and found again later gets a new id above it.
        conn.execute(
            "INSERT INTO learning_drift_clears (job_id, cleared_at, last_event_id)
             VALUES (?1, ?2, (SELECT coalesce(max(id), 0) FROM learning_comparisons))
             ON CONFLICT (job_id) DO UPDATE SET
                 cleared_at = excluded.cleared_at, last_event_id = excluded.last_event_id",
            params![job_id, now],
        )?;
    }
    Ok(demoted)
}

/// The events worth showing (`drift`, `unmatched`, `false-red`) detected
/// at or after `since`, oldest first.
pub fn drift_events(conn: &Connection, since: Option<i64>) -> Result<Vec<DriftEvent>> {
    query_events(
        conn,
        "WHERE kind IN ('drift', 'unmatched', 'false-red') AND detected_at >= ?1 ORDER BY id",
        &[&since.unwrap_or(i64::MIN)],
    )
}

/// How many comparisons of each kind were detected at or after `since`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ComparisonCounts {
    pub agree: u64,
    pub drift: u64,
    pub unmatched: u64,
    pub false_red: u64,
    pub red_agree: u64,
}

pub fn comparison_counts(conn: &Connection, since: Option<i64>) -> Result<ComparisonCounts> {
    let mut statement = conn.prepare(
        "SELECT kind, count(*) FROM learning_comparisons WHERE detected_at >= ?1 GROUP BY kind",
    )?;
    let rows = statement
        .query_map([since.unwrap_or(i64::MIN)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counts = ComparisonCounts::default();
    for (kind, count) in rows {
        let count = u64::try_from(count).unwrap_or(0);
        match DriftKind::parse(&kind)? {
            DriftKind::Agree => counts.agree = count,
            DriftKind::Drift => counts.drift = count,
            DriftKind::Unmatched => counts.unmatched = count,
            DriftKind::FalseRed => counts.false_red = count,
            DriftKind::RedAgree => counts.red_agree = count,
        }
    }
    Ok(counts)
}

/// Should this locally red branch be sent to GitHub the regular way, to
/// see whether GitHub agrees (`learning.red_sample_rate`)?
///
/// False unless the entry is red by its **own** check (a branch that is
/// red "in combination" passed on its own and is not a sample). The
/// answer depends only on the rate, the branch name and the commit, so it
/// is the same on every call and after a restart: no bookkeeping is
/// needed to avoid asking twice. A rate of 0.0 (the default) is always
/// false, 1.0 always true.
pub fn should_sample_red(ctx: &Context, entry: &Entry) -> bool {
    let rate = ctx.config.learning.red_sample_rate;
    let own_red = entry.state == State::Red && entry.verdict == Some(crate::engine::Verdict::Red);
    own_red && rate > 0.0 && sample_point(&entry.branch, &entry.commit) < rate
}

/// A number in `[0, 1)` that is fixed for a branch at a commit and spread
/// evenly over all of them.
fn sample_point(branch: &str, commit: &str) -> f64 {
    // FNV-1a, then the splitmix64 finaliser so that the high bits depend
    // on every input byte.
    let mut hash = branch
        .bytes()
        .chain([0])
        .chain(commit.bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    (hash >> 11) as f64 / (1u64 << 53) as f64
}

/// Write down that the red `entry` was sent to GitHub as handoff
/// `handoff_id`, with the local result as it is now (the entry may be
/// re-queued before GitHub answers). Idempotent per handoff: a second call
/// changes nothing.
pub fn record_red_sample(ctx: &Context, entry: &Entry, handoff_id: i64) -> Result<()> {
    let conn = ctx.open_db()?;
    let jobs = serde_json::to_string(&entry.jobs)
        .map_err(|err| Error::other(format!("cannot store the sampled jobs: {err}")))?;
    conn.execute(
        "INSERT OR IGNORE INTO learning_red_samples
             (handoff_id, branch, commit_sha, jobs_json, local_log, sampled_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            handoff_id,
            entry.branch,
            entry.commit,
            jobs,
            entry
                .log_path
                .as_ref()
                .map(|path| path.display().to_string()),
            ctx.clock.now()
        ],
    )?;
    Ok(())
}

/// Compare a recorded red sample with GitHub's checks of its handoff (as
/// stored by [`crate::handoff::follow`]). Returns the `false-red` events:
/// jobs that were red locally and whose GitHub checks all succeeded.
/// Idempotent; a job GitHub has not finished is left undecided and picked
/// up by a later call. An error when `handoff_id` was never recorded as a
/// sample.
pub fn compare_red_sample(ctx: &Context, handoff_id: i64) -> Result<Vec<DriftEvent>> {
    let conn = ctx.open_db()?;
    let sample: Option<(String, String, String, Option<String>)> = conn
        .query_row(
            "SELECT branch, commit_sha, jobs_json, local_log FROM learning_red_samples
             WHERE handoff_id = ?1",
            [handoff_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((branch, commit, jobs_json, local_log)) = sample else {
        return Err(Error::State(format!(
            "handoff {handoff_id} is not a recorded red sample"
        )));
    };
    let jobs: Vec<JobResult> = serde_json::from_str(&jobs_json)
        .map_err(|err| Error::State(format!("unreadable red sample {handoff_id}: {err}")))?;
    let checks = handoff::checks_for(&conn, handoff_id)?;
    let (findings, undecided) = sample_findings(&jobs, &checks);
    let source = Source {
        handoff_id,
        batch_id: None,
        branch: Some(&branch),
        commit: &commit,
        local_log,
        kinds: &[DriftKind::FalseRed, DriftKind::RedAgree],
    };
    let now = ctx.clock.now();
    let events = immediate(&conn, || {
        let events = reconcile(&conn, &source, findings, now)?;
        let any = |kind| events.iter().any(|event: &DriftEvent| event.kind == kind);
        let result = if any(DriftKind::RedAgree) {
            "agree"
        } else if any(DriftKind::FalseRed) && !undecided {
            "false-red"
        } else {
            "undecided"
        };
        conn.execute(
            "UPDATE learning_red_samples SET compared_at = ?2, result = ?3 WHERE handoff_id = ?1",
            params![handoff_id, now, result],
        )?;
        Ok(events)
    })?;
    Ok(events
        .into_iter()
        .filter(|event| event.kind == DriftKind::FalseRed)
        .collect())
}

/// The reverse sample in numbers, for samples taken at or after `since`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RedSampleCounts {
    /// Red branches sent to GitHub as a sample.
    pub sampled: u64,
    /// Samples in which GitHub was red too.
    pub agreed: u64,
    /// Samples in which GitHub was green: the local red was wrong.
    pub false_red: u64,
    /// Samples GitHub has not answered (or not for a job that matches).
    pub undecided: u64,
}

pub fn red_sample_counts(conn: &Connection, since: Option<i64>) -> Result<RedSampleCounts> {
    let (sampled, agreed, false_red): (i64, i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(result = 'agree'), 0),
                coalesce(sum(result = 'false-red'), 0)
         FROM learning_red_samples WHERE sampled_at >= ?1",
        [since.unwrap_or(i64::MIN)],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(RedSampleCounts {
        sampled: count(sampled),
        agreed: count(agreed),
        false_red: count(false_red),
        undecided: count(sampled - agreed - false_red),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_points_are_stable_and_spread() {
        let point = sample_point("agent/x", "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(
            point,
            sample_point("agent/x", "0123456789abcdef0123456789abcdef01234567")
        );
        assert!((0.0..1.0).contains(&point));
        // Branch and commit are separate inputs.
        assert_ne!(sample_point("ab", "c"), sample_point("a", "bc"));
        let below = (0..2000)
            .filter(|n| sample_point("agent/x", &format!("{n:040x}")) < 0.25)
            .count();
        assert!((400..600).contains(&below), "{below} of 2000 below 0.25");
    }

    #[test]
    fn demotion_text() {
        let mut demotion = Demotion {
            job_id: "ci.yml/test".to_string(),
            name: "CI / test".to_string(),
            demoted_at: 0,
            events: 2,
            detail: "batches 3, 5".to_string(),
        };
        assert_eq!(
            demotion.reason(),
            "green locally but red on GitHub 2 times (batches 3, 5)"
        );
        demotion.events = 1;
        demotion.detail.clear();
        assert_eq!(demotion.reason(), "green locally but red on GitHub once");
    }
}
