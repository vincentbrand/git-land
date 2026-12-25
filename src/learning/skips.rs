//! The skip list: jobs that are not tried locally for now.
//!
//! # What counts
//!
//! An **observation** is one job of one check that [`super::observe_check`]
//! was told about, in which `act` really ran the job and the job could not
//! be judged for a reason that is about the job itself: one of
//! [`SKIP_REASONS`]. Everything else says nothing about whether trying the
//! job locally is a waste of time and is ignored:
//!
//! - a result that came from the cache (nothing ran, nothing was learned);
//! - infrastructure reasons (Docker down, image pull, timeout, ...; the
//!   engine's [`crate::engine::reason_is_infrastructure`]);
//! - a job that was skipped (`not-applicable`, `skipped-by-condition`) or
//!   did not run because a needed job was not green (`upstream-not-green`);
//! - a job preflight marked unknown from the workflow files alone
//!   (unsupported runner, missing secret, ...): it never reaches `act`, so
//!   there is no time to save; `git land skips` shows those separately;
//! - reasons about the run as a whole (`unrecognised-output`, ...), which
//!   would otherwise put every job on the list at once;
//! - a job this module itself turned into unknown (`preflight-override`).
//!
//! Observations are counted per **tree**: the same content checked again
//! (a branch re-queued unchanged, a second branch with the same tree, a
//! run repeated without the cache) is one observation, not two.
//!
//! A job goes on the list when `learning.skip_after` observations of it
//! agree in reason code, in the content of its workflow file and in the
//! `act` version, with nothing in between that says otherwise: a green or
//! red result of the job forgets its observations.
//!
//! # When an entry applies
//!
//! An entry is tied to the conditions it was learned under: the reason
//! code, the `act` version and one or more **workflow fingerprints** (the
//! git object id of the job's workflow file, plus the ids of the local
//! files and directories it `uses: ./...`). [`override_for`] answers "skip
//! it" only when the commit being checked has one of those fingerprints.
//! The engine does not say which commit that is, so it is read from the
//! scratch checkouts of this process ([`crate::worktree::Scratch`], where
//! every check runs). No scratch checkout, several with different
//! content, or one that cannot be read: the entry does not apply and the
//! job is tried for real.
//!
//! # Retry
//!
//! | Trigger | What happens |
//! |---|---|
//! | the workflow file (or a local file it uses) has other content in the checked commit | the entry does not cover that commit: the job runs for real there |
//! | `act --version` differs from the entry's | the entry becomes `retrying`: the job runs for real everywhere |
//! | `learning.skip_retry_days` since it was listed or last confirmed (0 = never) | the entry becomes `retrying` |
//!
//! What the real run says decides, without waiting for `skip_after` new
//! observations: unknown for the same reason → the entry is active again
//! at once, for that workflow content and `act` version (**straight
//! back**; one wasted run per retry, not `skip_after`); green or red → the
//! entry is removed; unknown for another listable reason → the entry is
//! removed and counting starts over; anything else → no information, the
//! entry stays as it is. A `retrying` entry nobody confirmed for another
//! retry period (at least a day) is dropped.
//!
//! # What the engine does with an entry
//!
//! `act` is not started when **every** job of a check is unknown before
//! the run (skip list, drift demotion or preflight): that is where the
//! list saves Docker time. When some other job still has to run, the
//! engine starts `act` once for the whole check and the listed job runs
//! with it. Its result is then: unknown with its real reason if it could
//! not be judged again (one more observation); **red** if a step failed
//! (the engine never lets an override hide a failure); and unknown with
//! the skip list's reason if it was green. In the last two cases the entry
//! was wrong about the job. A red arrives here as it is; for a green the
//! engine stored what `act` really said, [`learn`] reads that. Either way
//! the entry is removed, so the next check trusts the job again.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

use crate::clock::format_rfc3339;
use crate::context::Context;
use crate::engine::{reason, runner, CheckResult, JobResult, Verdict};
use crate::error::Result;
use crate::git::Git;

use super::{days, immediate};

/// Reason codes that can put a job on the skip list: the per-job outcomes
/// of a real `act` run that could not be judged. An allow-list, so a code
/// the engine adds later does not count until somebody decides it should.
pub const SKIP_REASONS: &[&str] = &[
    reason::NO_RESULT,
    reason::PARTIAL_MATRIX,
    reason::FAILURE_UNCLASSIFIED,
    reason::ACT_LIMITATION,
    reason::STEP_TIMEOUT,
];

/// Reason codes preflight decides from the workflow files alone.
pub(crate) const PREFLIGHT_REASONS: &[&str] = &[
    reason::UNSUPPORTED_RUNNER,
    reason::RUNNER_UNRESOLVED,
    reason::NO_PLATFORM_MAP,
    reason::MISSING_SECRET,
    reason::OIDC,
    reason::AMBIGUOUS_JOB,
    reason::REUSABLE_REMOTE,
    reason::REUSABLE_UNSUPPORTED,
    reason::WORKFLOW_UNREADABLE,
    reason::UNSUPPORTED_ACTRC,
    // Decided from the workflow text without starting act.
    reason::UNTRUSTED_CONTEXT,
    reason::NOT_LOCAL,
];

/// Unknown reasons that say nothing about the job itself: a skipped job,
/// and reasons about the run as a whole.
pub(crate) const SAYS_NOTHING: &[&str] = &[
    reason::NOT_APPLICABLE,
    reason::SKIPPED_BY_CONDITION,
    reason::WORKFLOW_INVALID,
    reason::NO_JOBS_FOR_EVENT,
    reason::DRY_RUN,
    reason::UNRECOGNISED_OUTPUT,
    reason::EXIT_CODE_MISMATCH,
    reason::UNEXPECTED_JOB,
];

/// How the text handed to the engine for a skipped job starts.
pub(crate) const OVERRIDE_PREFIX: &str = "skip list:";

/// Local `uses: ./...` references followed per workflow file, and how deep.
const MAX_USES: usize = 32;
const MAX_USES_DEPTH: usize = 2;

/// Where a skip-list entry is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SkipState {
    /// The job is answered unknown before the run.
    Active,
    /// The job is being tried for real again; the next real result decides.
    Retrying,
}

impl SkipState {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipState::Active => "active",
            SkipState::Retrying => "retrying",
        }
    }
}

/// One job on the skip list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkipEntry {
    /// `<workflow file>/<job key>`.
    pub job_id: String,
    /// Name shown to people.
    pub name: String,
    pub workflow_file: String,
    /// Why the job could not be judged, one of [`SKIP_REASONS`].
    pub reason_code: String,
    /// The engine's text for it, from the newest observation.
    pub reason_text: String,
    /// `act --version` the entry holds for.
    pub act_version: String,
    pub state: SkipState,
    /// Why a retry started; only while `retrying`.
    pub retry_cause: Option<String>,
    pub retry_started_at: Option<i64>,
    /// When the job first went on the list.
    pub listed_at: i64,
    /// When it was listed or last confirmed by a retry.
    pub confirmed_at: i64,
    /// Real runs in which the job was unknown for this reason.
    pub seen_count: u32,
    pub last_seen_at: i64,
    /// When the next retry is due: `confirmed_at` plus
    /// `learning.skip_retry_days`. `None` with `skip_retry_days = 0` and
    /// while a retry is running.
    pub retry_at: Option<i64>,
    /// The workflow contents the entry covers.
    pub workflow_fingerprints: Vec<String>,
}

impl SkipEntry {
    /// `"<code>: <text>"`, the reason as the engine wrote it.
    pub fn reason(&self) -> String {
        reason::format(&self.reason_code, &self.reason_text)
    }

    /// The text [`super::preflight_override`] hands to the engine.
    pub(crate) fn override_text(&self) -> String {
        let retry = match self.retry_at {
            Some(at) => format!("tried again after {}", format_rfc3339(at)),
            None => "tried again when its workflow or act changes".to_string(),
        };
        format!(
            "{OVERRIDE_PREFIX} {} (unknown in {} local runs since {}; {retry}, or now with `git land skips clear {}`)",
            self.reason(),
            self.seen_count,
            format_rfc3339(self.listed_at),
            self.job_id
        )
    }
}

const COLUMNS: &str = "job_id, name, workflow_file, reason_code, reason_text, act_version, state, \
     retry_cause, retry_started_at, listed_at, confirmed_at, seen_count, last_seen_at";

fn read_entry(row: &Row<'_>) -> rusqlite::Result<SkipEntry> {
    let state: String = row.get(6)?;
    Ok(SkipEntry {
        job_id: row.get(0)?,
        name: row.get(1)?,
        workflow_file: row.get(2)?,
        reason_code: row.get(3)?,
        reason_text: row.get(4)?,
        act_version: row.get(5)?,
        state: if state == "active" {
            SkipState::Active
        } else {
            SkipState::Retrying
        },
        retry_cause: row.get(7)?,
        retry_started_at: row.get(8)?,
        listed_at: row.get(9)?,
        confirmed_at: row.get(10)?,
        seen_count: u32::try_from(row.get::<_, i64>(11)?).unwrap_or(u32::MAX),
        last_seen_at: row.get(12)?,
        retry_at: None,
        workflow_fingerprints: Vec::new(),
    })
}

fn complete(ctx: &Context, conn: &Connection, mut entry: SkipEntry) -> Result<SkipEntry> {
    let retry_days = ctx.config.learning.skip_retry_days;
    entry.retry_at = (entry.state == SkipState::Active && retry_days > 0)
        .then(|| entry.confirmed_at.saturating_add(days(retry_days)));
    let mut statement = conn.prepare(
        "SELECT workflow_fp FROM learning_skip_variants WHERE job_id = ?1 ORDER BY workflow_fp",
    )?;
    entry.workflow_fingerprints = statement
        .query_map([&entry.job_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(entry)
}

fn get(ctx: &Context, conn: &Connection, job_id: &str) -> Result<Option<SkipEntry>> {
    let entry = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM learning_skips WHERE job_id = ?1"),
            [job_id],
            read_entry,
        )
        .optional()?;
    entry.map(|entry| complete(ctx, conn, entry)).transpose()
}

/// The skip list, by job id: active entries and those being retried.
/// Empty for a repository without state.
pub fn skip_entries(ctx: &Context) -> Result<Vec<SkipEntry>> {
    let Some(conn) = super::open_existing(ctx)? else {
        return Ok(Vec::new());
    };
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM learning_skips ORDER BY job_id"
    ))?;
    let entries = statement
        .query_map([], read_entry)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    entries
        .into_iter()
        .map(|entry| complete(ctx, &conn, entry))
        .collect()
}

/// Take a job off the list and forget its observations. True when there
/// was an entry.
pub(crate) fn remove(conn: &Connection, job_id: &str) -> Result<bool> {
    conn.execute(
        "DELETE FROM learning_skip_evidence WHERE job_id = ?1",
        [job_id],
    )?;
    Ok(conn.execute("DELETE FROM learning_skips WHERE job_id = ?1", [job_id])? > 0)
}

fn start_retry(conn: &Connection, job_id: &str, cause: &str, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE learning_skips SET state = 'retrying', retry_cause = ?2, retry_started_at = ?3
         WHERE job_id = ?1 AND state = 'active'",
        params![job_id, cause, now],
    )?;
    Ok(())
}

/// The skip-list half of [`super::preflight_override`]: the text for the
/// engine when `job_id` (`<file>/<job key>`) is to be skipped for the
/// commit this process is checking. See the module documentation.
pub(crate) fn override_for(
    ctx: &Context,
    conn: &Connection,
    workflow_file: &str,
    job_id: &str,
) -> Result<Option<String>> {
    let Some(entry) = get(ctx, conn, job_id)? else {
        return Ok(None);
    };
    if entry.state != SkipState::Active {
        return Ok(None);
    }
    let now = ctx.clock.now();
    if entry.retry_at.is_some_and(|at| now >= at) {
        let cause = format!("not tried for {} days", ctx.config.learning.skip_retry_days);
        start_retry(conn, job_id, &cause, now)?;
        return Ok(None);
    }
    // Without a version nothing can be compared; act will not run anyway.
    let Some(version) = current_act_version(ctx) else {
        return Ok(None);
    };
    if version != entry.act_version {
        let cause = format!("act changed from `{}` to `{version}`", entry.act_version);
        start_retry(conn, job_id, &cause, now)?;
        return Ok(None);
    }
    let checked = scratch_fingerprints(ctx, workflow_file);
    let covered = !checked.is_empty()
        && checked.iter().all(|fingerprint| {
            fingerprint
                .as_ref()
                .is_some_and(|fp| entry.workflow_fingerprints.contains(fp))
        });
    Ok(covered.then(|| entry.override_text()))
}

/// What a job of a real run says about trying it locally.
enum Evidence<'a> {
    /// It ran and was judged.
    Judged,
    /// It ran and could not be judged, for a reason about the job.
    Unjudgeable(&'static str, &'a str),
}

fn evidence(job: &JobResult) -> Option<Evidence<'_>> {
    if job.is_run_level() || !job.job_id.contains('/') {
        return None;
    }
    match job.verdict {
        Verdict::Green | Verdict::Red => Some(Evidence::Judged),
        Verdict::Unknown => {
            let code = job.reason_code()?;
            (SKIP_REASONS.contains(&code) && !job.is_infrastructure() && !job.is_skipped())
                .then(|| Evidence::Unjudgeable(code, job.reason_text().unwrap_or("")))
        }
    }
}

/// The skip-list half of [`super::observe_check`].
pub(crate) fn learn(ctx: &Context, conn: &Connection, result: &CheckResult) -> Result<()> {
    prune(conn, ctx.config.learning.skip_retry_days, ctx.clock.now())?;
    // A replayed result ran nothing: no news about any job.
    if result.cached {
        return Ok(());
    }
    let mut observed: Vec<(&JobResult, Evidence<'_>)> = result
        .jobs
        .iter()
        .filter_map(|job| evidence(job).map(|evidence| (job, evidence)))
        .collect();
    // A listed job still runs when act is started for the other jobs of
    // the check. A red one comes through as red. A green one is turned
    // into unknown by the skip list, but the engine stored what act really
    // said before that. A job that was judged there is news: the entry is
    // wrong about it. (A green that is not stored, a flaky one, is not
    // found: the entry then stays until the next retry.)
    let skipped_here = |job: &&JobResult| {
        job.reason_code() == Some(reason::PREFLIGHT_OVERRIDE)
            && job
                .reason_text()
                .is_some_and(|text| text.starts_with(OVERRIDE_PREFIX))
    };
    let as_it_ran = if result.jobs.iter().any(|job| skipped_here(&job)) {
        crate::engine::cached_for_tree_with(ctx, &result.tree, &|_, _| Ok(None))
            .ok()
            .flatten()
    } else {
        None
    };
    if let Some(real) = &as_it_ran {
        for job in result.jobs.iter().filter(skipped_here) {
            let ran = real.jobs.iter().find(|ran| ran.job_id == job.job_id);
            if let Some(ran) = ran.filter(|ran| ran.verdict != Verdict::Unknown) {
                observed.push((ran, Evidence::Judged));
            }
        }
    }
    if observed.is_empty() {
        return Ok(());
    }

    // The conditions of this run, read only when a job needs them.
    let git = ctx.git();
    let mut fingerprints: HashMap<String, Option<String>> = HashMap::new();
    let mut fingerprint_of = |file: &str| -> Option<String> {
        fingerprints
            .entry(file.to_string())
            .or_insert_with(|| fingerprint(&git, &result.tree, &ctx.config.act.workflows, file))
            .clone()
    };
    let mut version: Option<Option<String>> = None;
    let mut act_version = || -> Option<String> {
        version
            .get_or_insert_with(|| current_act_version(ctx))
            .clone()
    };

    for (job, evidence) in observed {
        let Some((file, _)) = job.job_id.split_once('/') else {
            continue;
        };
        match evidence {
            Evidence::Judged => {
                let known: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM learning_skip_evidence WHERE job_id = ?1)
                         OR EXISTS (SELECT 1 FROM learning_skips WHERE job_id = ?1)",
                    [&job.job_id],
                    |row| row.get(0),
                )?;
                if !known {
                    continue;
                }
                let fp = fingerprint_of(file);
                immediate(conn, || {
                    conn.execute(
                        "DELETE FROM learning_skip_evidence WHERE job_id = ?1",
                        [&job.job_id],
                    )?;
                    // The job can be judged after all: under a retry, or
                    // for content the entry claims to cover. For other
                    // content the entry stays what it is.
                    let refuted = get(ctx, conn, &job.job_id)?.is_some_and(|entry| {
                        entry.state == SkipState::Retrying
                            || fp
                                .as_ref()
                                .is_none_or(|fp| entry.workflow_fingerprints.contains(fp))
                    });
                    if refuted {
                        conn.execute(
                            "DELETE FROM learning_skips WHERE job_id = ?1",
                            [&job.job_id],
                        )?;
                    }
                    Ok(())
                })?;
            }
            Evidence::Unjudgeable(code, text) => {
                // Without the conditions of the run nothing can be tied
                // to them: no observation.
                let (Some(fp), Some(version)) = (fingerprint_of(file), act_version()) else {
                    continue;
                };
                let seen = Seen {
                    job,
                    file,
                    code,
                    text,
                    fp: &fp,
                    version: &version,
                };
                immediate(conn, || unjudgeable(ctx, conn, result, &seen))?;
            }
        }
    }
    Ok(())
}

/// One real run in which a job could not be judged.
struct Seen<'a> {
    job: &'a JobResult,
    file: &'a str,
    code: &'static str,
    text: &'a str,
    fp: &'a str,
    version: &'a str,
}

/// Record the observation and list, confirm or drop the job's entry.
/// Runs inside one transaction.
fn unjudgeable(
    ctx: &Context,
    conn: &Connection,
    result: &CheckResult,
    seen: &Seen<'_>,
) -> Result<()> {
    let now = ctx.clock.now();
    let learning = &ctx.config.learning;
    let job_id = &seen.job.job_id;
    let is_new: bool = conn.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM learning_skip_evidence
                            WHERE job_id = ?1 AND tree = ?2)",
        params![job_id, result.tree],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO learning_skip_evidence
             (job_id, tree, reason_code, reason_text, workflow_fp, act_version,
              commit_sha, observed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (job_id, tree) DO UPDATE SET
             reason_code = excluded.reason_code,
             reason_text = excluded.reason_text,
             workflow_fp = excluded.workflow_fp,
             act_version = excluded.act_version,
             commit_sha = excluded.commit_sha,
             observed_at = excluded.observed_at",
        params![
            job_id,
            result.tree,
            seen.code,
            seen.text,
            seen.fp,
            seen.version,
            result.commit,
            now
        ],
    )?;
    match get(ctx, conn, job_id)? {
        Some(entry) if entry.reason_code == seen.code => {
            // Confirmed: straight back after a retry, and one more content
            // the entry covers otherwise.
            if entry.state == SkipState::Retrying {
                conn.execute(
                    "DELETE FROM learning_skip_variants WHERE job_id = ?1",
                    [job_id],
                )?;
            }
            conn.execute(
                "INSERT OR IGNORE INTO learning_skip_variants
                     (job_id, workflow_fp, added_at) VALUES (?1, ?2, ?3)",
                params![job_id, seen.fp, now],
            )?;
            conn.execute(
                "UPDATE learning_skips SET
                     confirmed_at = CASE WHEN state = 'retrying' THEN ?5 ELSE confirmed_at END,
                     state = 'active', retry_cause = NULL, retry_started_at = NULL,
                     name = ?2, reason_text = ?3, act_version = ?4,
                     seen_count = seen_count + ?6, last_seen_at = ?5
                 WHERE job_id = ?1",
                params![
                    job_id,
                    seen.job.name,
                    seen.text,
                    seen.version,
                    now,
                    i64::from(is_new)
                ],
            )?;
            return Ok(());
        }
        // Unknown for another reason now: the entry no longer says why.
        // Count afresh.
        Some(_) => {
            conn.execute("DELETE FROM learning_skips WHERE job_id = ?1", [job_id])?;
        }
        None => {}
    }
    let oldest = match learning.skip_retry_days {
        0 => i64::MIN,
        retry_days => now.saturating_sub(days(retry_days)),
    };
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM learning_skip_evidence
         WHERE job_id = ?1 AND reason_code = ?2 AND workflow_fp = ?3
           AND act_version = ?4 AND observed_at >= ?5",
        params![job_id, seen.code, seen.fp, seen.version, oldest],
        |row| row.get(0),
    )?;
    if count >= i64::from(learning.skip_after) {
        conn.execute(
            "INSERT INTO learning_skips
                 (job_id, name, workflow_file, reason_code, reason_text, act_version,
                  state, listed_at, confirmed_at, seen_count, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?7, ?8, ?7)",
            params![
                job_id,
                seen.job.name,
                seen.file,
                seen.code,
                seen.text,
                seen.version,
                now,
                count
            ],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO learning_skip_variants
                 (job_id, workflow_fp, added_at) VALUES (?1, ?2, ?3)",
            params![job_id, seen.fp, now],
        )?;
    }
    Ok(())
}

/// Drop what nobody will confirm any more: retries that were never
/// answered, and observations too old to count.
fn prune(conn: &Connection, retry_days: u64, now: i64) -> Result<()> {
    let period = days(retry_days.max(1));
    conn.execute(
        "DELETE FROM learning_skips
         WHERE state = 'retrying' AND retry_started_at IS NOT NULL AND retry_started_at < ?1",
        [now.saturating_sub(period)],
    )?;
    if retry_days > 0 {
        conn.execute(
            "DELETE FROM learning_skip_evidence
             WHERE observed_at < ?1
               AND job_id NOT IN (SELECT job_id FROM learning_skips)",
            [now.saturating_sub(period.saturating_mul(2))],
        )?;
    }
    Ok(())
}

/// `act --version` right now. Asked at most every two seconds per binary:
/// the hook runs once per job, and a version does not change mid-check.
pub(crate) fn current_act_version(ctx: &Context) -> Option<String> {
    static CACHE: Mutex<Option<(PathBuf, Instant, Option<String>)>> = Mutex::new(None);
    let binary = ctx.act_binary();
    let mut cache = CACHE.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((path, at, version)) = cache.as_ref() {
        if *path == binary && at.elapsed() < Duration::from_secs(2) {
            return version.clone();
        }
    }
    let version = runner::act_version(&binary);
    *cache = Some((binary, Instant::now(), version.clone()));
    version
}

/// The fingerprint of `file` in every scratch checkout this process has
/// right now; `None` for one that cannot be read (still being created, or
/// without that file).
fn scratch_fingerprints(ctx: &Context, file: &str) -> Vec<Option<String>> {
    // `w-<token>-<n>`, and the token starts with the pid of its process
    // (see `crate::worktree`).
    let prefix = format!("w-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(ctx.state().worktrees_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| {
            fingerprint(
                // Bound to the checkout: one that is half made must not
                // answer with the user's own HEAD.
                &ctx.git_in(&entry.path()),
                "HEAD",
                &ctx.config.act.workflows,
                file,
            )
        })
        .collect()
}

/// What decides how a job of workflow `file` behaves, as far as the
/// workflow files go: the object id of the file in `treeish`, followed by
/// the ids of the local files and directories it uses (`uses: ./...`,
/// reusable workflows followed [`MAX_USES_DEPTH`] deep). `None` when the
/// file is not in `treeish` or git cannot be asked.
pub(crate) fn fingerprint(
    git: &Git,
    treeish: &str,
    workflows_dir: &str,
    file: &str,
) -> Option<String> {
    let dir = workflows_dir.trim_matches('/');
    let path = if dir.is_empty() {
        file.to_string()
    } else {
        format!("{dir}/{file}")
    };
    let id = git.rev_parse(&format!("{treeish}:{path}")).ok()?;
    let mut used = BTreeSet::new();
    collect_uses(git, treeish, &id, 0, &mut used);
    used.remove(&path);
    let mut parts = vec![id];
    for path in used {
        parts.push(
            git.rev_parse(&format!("{treeish}:{path}"))
                .unwrap_or_else(|_| "missing".to_string()),
        );
    }
    Some(parts.join("+"))
}

fn collect_uses(git: &Git, treeish: &str, blob: &str, depth: usize, used: &mut BTreeSet<String>) {
    let Ok(text) = git.run(["cat-file", "blob", blob]) else {
        return;
    };
    for path in local_uses(&text) {
        if used.len() >= MAX_USES || !used.insert(path.clone()) {
            continue;
        }
        let workflow = path.ends_with(".yml") || path.ends_with(".yaml");
        if workflow && depth < MAX_USES_DEPTH {
            if let Ok(id) = git.rev_parse(&format!("{treeish}:{path}")) {
                collect_uses(git, treeish, &id, depth + 1, used);
            }
        }
    }
}

/// Repository paths of the `uses: ./...` lines of a workflow file.
fn local_uses(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("- ").unwrap_or(line).trim_start();
            let value = line.strip_prefix("uses:")?;
            let value = value.split(" #").next().unwrap_or(value).trim();
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            let path = value.strip_prefix("./")?.trim_end_matches('/');
            (!path.is_empty() && !path.split('/').any(|part| part == ".." || part.is_empty()))
                .then(|| path.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_uses_are_found_and_remote_ones_ignored() {
        let text = "jobs:\n  a:\n    uses: ./.github/workflows/build.yml\n  b:\n    steps:\n      - uses: actions/checkout@v4\n      - uses: \"./.github/actions/setup/\"  # local\n      - name: x\n        uses: './tools/act'\n      - uses: ./../outside\n      - uses: ./\n";
        assert_eq!(
            local_uses(text),
            [
                ".github/workflows/build.yml",
                ".github/actions/setup",
                "tools/act"
            ]
        );
    }

    #[test]
    fn skip_reasons_are_job_level_and_never_infrastructure() {
        for code in SKIP_REASONS {
            assert!(reason::category(code).is_some(), "{code}");
            assert!(!reason::reason_is_infrastructure(code), "{code}");
            assert!(!PREFLIGHT_REASONS.contains(code), "{code}");
        }
        for code in [
            reason::PREFLIGHT_OVERRIDE,
            reason::UPSTREAM_NOT_GREEN,
            reason::NOT_APPLICABLE,
            reason::SKIPPED_BY_CONDITION,
            reason::INFRA_DOCKER_UNAVAILABLE,
            reason::TIMEOUT,
            reason::UNRECOGNISED_OUTPUT,
            reason::UNSUPPORTED_RUNNER,
            reason::STEP_FAILED,
        ] {
            assert!(!SKIP_REASONS.contains(&code), "{code}");
        }
    }

    #[test]
    fn fingerprint_follows_local_uses_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("fp repo");
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::create_dir_all(root.join(".github/actions/setup")).unwrap();
        let git = Git::new(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
        let commit = |message: &str| {
            git.run(["add", "-A"]).unwrap();
            git.run(["commit", "--quiet", "-m", message]).unwrap();
        };
        let id = |path: &str| git.rev_parse(&format!("HEAD:{path}")).unwrap();
        let fp = |file: &str| fingerprint(&git, "HEAD", ".github/workflows/", file);
        git.run(["init", "--quiet", "--initial-branch=develop"])
            .unwrap();
        write(
            ".github/workflows/plain.yml",
            "jobs:\n  a:\n    steps:\n      - uses: actions/checkout@v4\n",
        );
        write(
            ".github/workflows/ci.yml",
            "jobs:\n  call:\n    uses: ./.github/workflows/shared.yml\n  b:\n    steps:\n      - uses: ./.github/actions/setup\n      - uses: ./gone\n",
        );
        write(
            ".github/workflows/shared.yml",
            "jobs:\n  inner:\n    uses: ./.github/workflows/deep.yml\n",
        );
        write(".github/workflows/deep.yml", "jobs: {}\n");
        write(".github/actions/setup/action.yml", "runs: {}\n");
        commit("one");

        assert_eq!(fp("plain.yml"), Some(id(".github/workflows/plain.yml")));
        assert_eq!(fp("missing.yml"), None);
        // The file, then what it uses in path order; a called workflow's
        // own calls are followed.
        let first = fp("ci.yml").unwrap();
        assert_eq!(
            first,
            [
                id(".github/workflows/ci.yml"),
                id(".github/actions/setup"),
                id(".github/workflows/deep.yml"),
                id(".github/workflows/shared.yml"),
                "missing".to_string(),
            ]
            .join("+")
        );
        // A change two calls away changes the caller's fingerprint, and
        // leaves an unrelated workflow alone.
        let plain = fp("plain.yml");
        write(".github/workflows/deep.yml", "jobs: {}\n# changed\n");
        commit("two");
        assert_ne!(fp("ci.yml").unwrap(), first);
        assert_eq!(fp("plain.yml"), plain);
        // The tree works as well as a commit: what `learn` passes.
        let tree = git.rev_parse("HEAD^{tree}").unwrap();
        assert_eq!(
            fingerprint(&git, &tree, ".github/workflows", "ci.yml"),
            fp("ci.yml")
        );
    }

    fn job(verdict: Verdict, reason: Option<&str>) -> JobResult {
        JobResult {
            job_id: "ci.yml/test".to_string(),
            name: "CI / test".to_string(),
            verdict,
            reason: reason.map(str::to_string),
            failed_step: None,
            duration_ms: 0,
        }
    }

    #[test]
    fn only_real_job_level_results_are_evidence() {
        assert!(matches!(
            evidence(&job(Verdict::Green, None)),
            Some(Evidence::Judged)
        ));
        assert!(matches!(
            evidence(&job(Verdict::Red, Some("step-failed: x"))),
            Some(Evidence::Judged)
        ));
        assert!(matches!(
            evidence(&job(Verdict::Unknown, Some("act-limitation: git in a job"))),
            Some(Evidence::Unjudgeable("act-limitation", "git in a job"))
        ));
        for reason in [
            "infra-docker-unavailable: down",
            "timeout: too long",
            "not-applicable: if false",
            "upstream-not-green: needs build",
            "preflight-override: skip list: x",
            "unsupported-runner: macos",
            "missing-secret: TOKEN",
            "unrecognised-output: garbage",
            "free text without a code",
        ] {
            assert!(
                evidence(&job(Verdict::Unknown, Some(reason))).is_none(),
                "{reason}"
            );
        }
        let mut run_level = job(Verdict::Unknown, Some("no-result: x"));
        run_level.job_id = "*".to_string();
        assert!(evidence(&run_level).is_none());
    }
}
