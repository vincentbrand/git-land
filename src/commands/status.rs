//! `git land status [<branch>] [--json]` — show the queue. Owned by
//! **plan 03 (queue)** and **04 (pool, triggers)**.
//!
//! Without a branch: one line per entry with state, verdict, age (time in
//! the current state) and reason. With a branch: everything stored about
//! it, which for a red branch is the report its agent needs: failing job,
//! failing step, reason and the path of the full log.
//!
//! Before printing, entries whose branch moved are re-queued at the new
//! commit, so what is shown is never a verdict for a commit the branch
//! has left.
//!
//! # JSON
//!
//! `status --json`:
//!
//! ```json
//! { "now": "2026-01-01T00:00:00Z",
//!   "counts": { "queued": 1, "checking": 0, "green": 2, "...": 0 },
//!   "entries": [ { ...entry... } ] }
//! ```
//!
//! `status <branch> --json` prints one entry object with two more keys,
//! `jobs` and `hint` (what to do next). Each job has `job_id`, `name`,
//! `verdict`, `reason`, `failed_step`, `duration_ms` and, derived from
//! the reason, `status` (`green`, `red`, `unknown`, `skipped`),
//! `reason_code`, `reason_text` and `infrastructure`. Entry keys:
//! `branch`, `commit`, `state`, `verdict`, `reason`, `failing_job`,
//! `failing_step`, `log_path`, `held`, `hold_reason`, `batch_id`,
//! `attempts`, `added_at`, `state_changed_at`, `green_at` (RFC 3339 or
//! null) and `age_seconds` (time in the current state). Keys are only
//! ever added, never renamed.
//!
//! Plan 04 adds three keys to `status --json`:
//!
//! - `pool`: the candidates for the next batch in pool order, each with
//!   `branch`, `commit`, `verdict`, `pooled_at`;
//! - `triggers`: `commits` and `lines` (`count`, `limit`), `age`
//!   (`seconds`, `limit_seconds`), `target` (the ref the pool is compared
//!   with), `fired` (the trigger that fires right now, or null), `summary`
//!   (the line the text output shows) and `notes`. A limit of 0 means off;
//!   a count of null means it could not be counted;
//! - `batches`: the newest ten batches, newest first, each with `id`,
//!   `state`, `outcome`, `dry_run`, `branch`, `base_commit`, `head_commit`,
//!   `trigger`, `verdict`, `branches` (merged), `note`, `created_at`,
//!   `updated_at`, `age_seconds`.
//!
//! The text output shows the same below the table:
//! `triggers:  commits 7/20, lines 215/500, age 1h12m/6h`.
//!
//! `runner` says whether a background runner is alive for this repository:
//! `pid`, `since`, `version`, or null. `docker_down` is null, or `since`
//! and `reason` while nothing is checked because Docker is not running.
//!
//! Plan 05 adds the GitHub side. Every entry and every batch has four more
//! keys, all `null` while nothing was handed off for it: `pr_number`,
//! `pr_url`, `handoff` (the handoff's status: `recorded`, `pushed`,
//! `pr_open`, `failed`, `merged`, `closed`, `abandoned`, `superseded`) and
//! `github` (the same for people: `checks running`, `green, waiting for a
//! merge`, `failed: test`, ...), plus `handoff_error` when the last attempt
//! to send it failed. The text output shows the PR behind each batch, a
//! `pull requests:` list for the branches that travel alone, and the PR in
//! the detail view of a branch.

use std::process::ExitCode;

use serde_json::{json, Value};

use crate::batch::{self, Batch, MemberOutcome, Progress};
use crate::cli::StatusArgs;
use crate::clock::format_rfc3339;
use crate::context::Context;
use crate::daemon::{self, RunnerStatus};
use crate::docker;
use crate::error::{Error, Result};
use crate::handoff::orchestrate::{self, PrView};
use crate::queue::{Entry, Queue, State};

pub fn run(ctx: &Context, args: &StatusArgs) -> Result<ExitCode> {
    let now = ctx.clock.now();
    // Looking at a repository that has no queue yet must not create one.
    let mut prs = PrViews::default();
    let mut outage = None;
    let (entries, pool) = if ctx.state().db_path().is_file() {
        let queue = Queue::open(ctx)?;
        let stale = {
            let _lock = ctx.lock()?;
            queue.requeue_stale(&ctx.shared_git())?
        };
        super::add::report_stale(&stale, None);
        outage = docker::outage(queue.conn())?;
        // Plan 04: the pool, the triggers and the batches. Only read when
        // the whole queue is shown.
        let pool = match &args.branch {
            Some(_) => None,
            None => Some(PoolView {
                progress: batch::progress(ctx, &queue)?,
                batches: batch::recent(queue.conn(), SHOWN_BATCHES)?,
                members: batch_sizes(&queue)?,
                last_failure: batch::last_failure(ctx, &queue)?,
            }),
        };
        let entries = queue.list(None)?;
        // Plan 05: the PR behind each entry and each batch.
        for entry in &entries {
            if let Some(view) = orchestrate::entry_pr_view(ctx, queue.conn(), entry)? {
                prs.entries.insert(entry.branch.clone(), view);
            }
        }
        for item in pool.iter().flat_map(|pool| pool.batches.iter()) {
            if let Some(view) = orchestrate::batch_pr_view(queue.conn(), item)? {
                prs.batches.insert(item.id, view);
            }
        }
        (entries, pool)
    } else {
        (Vec::new(), None)
    };

    match &args.branch {
        Some(name) => {
            let branch = name.strip_prefix("refs/heads/").unwrap_or(name);
            let entry = entries
                .iter()
                .find(|entry| entry.branch == branch)
                .ok_or_else(|| {
                    Error::other(format!(
                        "{branch} is not in the queue (add it with `git land add {branch}`)"
                    ))
                })?;
            if args.json {
                let mut value = entry_json(entry, now);
                add_pr(&mut value, prs.entries.get(&entry.branch));
                value["jobs"] = json!(entry.jobs.iter().map(job_json).collect::<Vec<_>>());
                value["hint"] = json!(hint(entry));
                print_json(&value)?;
            } else {
                print_detail(entry, now, prs.entries.get(&entry.branch));
            }
        }
        None => {
            if args.json {
                let mut counts = serde_json::Map::new();
                for state in State::ALL {
                    let count = entries.iter().filter(|entry| entry.state == state).count();
                    counts.insert(state.as_str().to_string(), json!(count));
                }
                let mut value = json!({
                    "now": format_rfc3339(now),
                    "counts": counts,
                    "entries": entries
                        .iter()
                        .map(|entry| {
                            let mut value = entry_json(entry, now);
                            add_pr(&mut value, prs.entries.get(&entry.branch));
                            value
                        })
                        .collect::<Vec<_>>(),
                });
                let (pool, triggers, mut batches) = pool_json(pool.as_ref(), ctx, now);
                for value in batches.as_array_mut().into_iter().flatten() {
                    let view = value["id"].as_i64().and_then(|id| prs.batches.get(&id));
                    add_pr(value, view);
                }
                value["pool"] = pool;
                value["triggers"] = triggers;
                value["batches"] = batches;
                value["runner"] = json!(daemon::runner_status(ctx)?.map(|runner| {
                    json!({
                        "pid": runner.pid,
                        "since": format_rfc3339(runner.since),
                        "version": runner.version,
                    })
                }));
                value["docker_down"] = json!(outage.as_ref().map(|outage| {
                    json!({"since": format_rfc3339(outage.since), "reason": outage.why})
                }));
                print_json(&value)?;
            } else {
                print_table(&entries, now);
                if let Some(pool) = &pool {
                    print_pool(pool, now, &prs);
                }
                print_pull_requests(&entries, &prs);
                println!("{}", runner_line(daemon::runner_status(ctx)?.as_ref(), now));
                if let Some(outage) = &outage {
                    println!(
                        "docker:    not running for {}; nothing is checked until it is ({})",
                        age(now - outage.since),
                        outage.why
                    );
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Is anybody working on the queue?
fn runner_line(runner: Option<&RunnerStatus>, now: i64) -> String {
    let Some(runner) = runner else {
        return "runner:    not running (`git land run` starts one)".to_string();
    };
    let mut line = format!(
        "runner:    running for {} (pid {})",
        age(now - runner.since),
        runner.pid
    );
    let own = env!("CARGO_PKG_VERSION");
    if !runner.version.is_empty() && runner.version != own {
        line.push_str(&format!(
            "; it is version {} and this is {own}: restart it",
            runner.version
        ));
    }
    line
}

/// How many batches `status` lists (the newest).
const SHOWN_BATCHES: usize = 10;

/// Plan 05: the PRs behind entries (by branch) and batches (by id).
#[derive(Default)]
struct PrViews {
    entries: std::collections::HashMap<String, PrView>,
    batches: std::collections::HashMap<i64, PrView>,
}

/// The plan-05 keys of an entry or a batch; all null without a handoff.
fn add_pr(value: &mut Value, view: Option<&PrView>) {
    value["pr_number"] = json!(view.and_then(|view| view.pr_number));
    value["pr_url"] = json!(view.and_then(|view| view.pr_url.as_deref()));
    value["handoff"] = json!(view.map(|view| view.handoff.as_str()));
    value["github"] = json!(view.map(|view| view.github.as_str()));
    value["handoff_error"] = json!(view.and_then(|view| view.last_error.as_deref()));
}

/// `PR <url> (<what GitHub says>)`, for one line of text.
fn pr_text(view: &PrView) -> String {
    let mut text = match &view.pr_url {
        Some(url) => format!("PR {url} ({})", view.github),
        None => view.github.clone(),
    };
    if let Some(error) = &view.last_error {
        text.push_str(&format!("; last attempt: {error}"));
    }
    text
}

/// The branches that travel alone, below the batches.
fn print_pull_requests(entries: &[Entry], prs: &PrViews) {
    let rows: Vec<(&Entry, &PrView)> = entries
        .iter()
        .filter_map(|entry| Some((entry, prs.entries.get(&entry.branch)?)))
        .collect();
    if rows.is_empty() {
        return;
    }
    let width = rows
        .iter()
        .map(|(entry, _)| entry.branch.chars().count())
        .max()
        .unwrap_or(0);
    println!("pull requests:");
    for (entry, view) in rows {
        println!("  {:<width$}  {}", entry.branch, pr_text(view));
    }
}

/// What plan 04 adds to the overview.
struct PoolView {
    progress: Progress,
    /// Newest first.
    batches: Vec<Batch>,
    /// Batch id → number of merged branches.
    members: std::collections::HashMap<i64, usize>,
    /// The assembly the pool is waiting behind, if it is.
    last_failure: Option<batch::LastFailure>,
}

fn batch_sizes(queue: &Queue) -> Result<std::collections::HashMap<i64, usize>> {
    let mut sizes = std::collections::HashMap::new();
    for item in batch::recent(queue.conn(), SHOWN_BATCHES)? {
        let merged = batch::members(queue.conn(), item.id)?
            .iter()
            .filter(|member| member.outcome == MemberOutcome::Included)
            .count();
        sizes.insert(item.id, merged);
    }
    Ok(sizes)
}

/// The `pool`, `triggers` and `batches` values of `status --json`.
fn pool_json(pool: Option<&PoolView>, ctx: &Context, now: i64) -> (Value, Value, Value) {
    let config = &ctx.config.batch;
    let Some(view) = pool else {
        // No state yet: an empty pool against the configured thresholds.
        return (
            json!([]),
            json!({
                "commits": {"count": 0, "limit": config.max_commits},
                "lines": {"count": 0, "limit": config.max_lines},
                "age": {"seconds": null, "limit_seconds": config.max_age_hours.saturating_mul(3600)},
                "target": null,
                "fired": null,
                "summary": null,
                "notes": [],
                "last_failure": null,
            }),
            json!([]),
        );
    };
    let progress = &view.progress;
    let pool: Vec<Value> = progress
        .pool
        .iter()
        .map(|entry| {
            json!({
                "branch": entry.branch,
                "commit": entry.commit,
                "verdict": entry.verdict,
                "pooled_at": format_rfc3339(batch::pooled_at(entry)),
            })
        })
        .collect();
    let triggers = json!({
        "commits": {"count": progress.commits, "limit": progress.max_commits},
        "lines": {"count": progress.lines, "limit": progress.max_lines},
        "age": {"seconds": progress.age_seconds, "limit_seconds": progress.max_age_seconds},
        "target": progress.target,
        "fired": progress.fired.map(|fired| fired.kind),
        "summary": progress.summary(),
        "notes": progress.notes,
        "last_failure": view.last_failure.as_ref().map(|last| {
            json!({
                "batch_id": last.batch.as_ref().map(|item| item.id),
                "outcome": last.batch.as_ref().and_then(|item| item.outcome),
                "reason": last.batch.as_ref().and_then(|item| item.note.clone()),
                "at": format_rfc3339(last.at),
                "retry_at": format_rfc3339(last.retry_at),
                "retry_in_seconds": (last.retry_at - now).max(0),
            })
        }),
    });
    let batches: Vec<Value> = view
        .batches
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "state": item.state,
                "outcome": item.outcome,
                "dry_run": item.dry_run,
                "branch": item.branch,
                "base_commit": item.base_commit,
                "head_commit": item.head_commit,
                "trigger": item.trigger.kind,
                "verdict": item.verdict,
                "branches": view.members.get(&item.id).copied().unwrap_or(0),
                "note": item.note,
                "created_at": format_rfc3339(item.created_at),
                "updated_at": format_rfc3339(item.updated_at),
                "age_seconds": (now - item.updated_at).max(0),
            })
        })
        .collect();
    (json!(pool), triggers, json!(batches))
}

/// Pool, trigger progress and batches below the queue table.
fn print_pool(view: &PoolView, now: i64, prs: &PrViews) {
    let progress = &view.progress;
    println!();
    if progress.pool.is_empty() {
        println!("pool:      empty");
    } else {
        let names: Vec<&str> = progress
            .pool
            .iter()
            .map(|entry| entry.branch.as_str())
            .collect();
        println!(
            "pool:      {} {}, oldest first: {}",
            names.len(),
            if names.len() == 1 {
                "branch"
            } else {
                "branches"
            },
            names.join(", ")
        );
    }
    let against = progress
        .target
        .as_ref()
        .map(|target| format!(" (against {})", target.short()))
        .unwrap_or_default();
    println!("triggers:  {}{against}", progress.summary());
    for note in &progress.notes {
        println!("note:      {note}");
    }
    if let Some(last) = &view.last_failure {
        let what = match &last.batch {
            Some(item) => format!(
                "batch {} ended without a batch {} ago ({}): {}",
                item.id,
                age(now - last.at),
                item.outcome.map_or("unknown", batch::Outcome::as_str),
                item.note.as_deref().unwrap_or("no reason recorded"),
            ),
            None => format!(
                "the last assembly ended without a batch {} ago",
                age(now - last.at)
            ),
        };
        let next = if last.retry_at > now {
            format!(
                "the next automatic attempt is due in {}",
                age(last.retry_at - now)
            )
        } else {
            "the next automatic attempt is due".to_string()
        };
        println!("waiting:   {what}; {next}, or when the pool or the target changes (`git land go` tries now)");
    }
    if view.batches.is_empty() {
        return;
    }
    println!("batches:");
    for item in &view.batches {
        let merged = view.members.get(&item.id).copied().unwrap_or(0);
        let mut line = format!(
            "  {:<4} {:<13}  {}  {} {}  {} trigger  {} ago",
            item.id,
            item.state.as_str(),
            item.branch,
            merged,
            if merged == 1 { "branch" } else { "branches" },
            item.trigger.kind,
            age(now - item.updated_at),
        );
        if !item.state.owns_members() {
            if let Some(note) = &item.note {
                line.push_str(&format!("  {note}"));
            }
        }
        if let Some(pr) = prs.batches.get(&item.id) {
            line.push_str(&format!("  {}", pr_text(pr)));
        }
        println!("{line}");
    }
}

/// One job of the detail view: the stored result plus what an agent
/// would otherwise have to parse out of `reason` (`"<code>: <text>"`).
/// `status` is `green`, `red`, `unknown` or `skipped`; `infrastructure`
/// says the reason describes the machine or the moment, not the job.
fn job_json(job: &crate::engine::JobResult) -> Value {
    let mut value = serde_json::to_value(job).unwrap_or_else(|_| json!({}));
    value["status"] = json!(job.status());
    value["reason_code"] = json!(job.reason_code());
    value["reason_text"] = json!(job.reason_text());
    value["infrastructure"] = json!(job.is_infrastructure());
    value
}

fn print_json(value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| Error::other(format!("cannot encode the status as JSON: {err}")))?;
    println!("{text}");
    Ok(())
}

/// The JSON form of one entry (see the module documentation).
pub fn entry_json(entry: &Entry, now: i64) -> Value {
    json!({
        "branch": entry.branch,
        "commit": entry.commit,
        "state": entry.state,
        "verdict": entry.verdict,
        "reason": entry.reason,
        "failing_job": entry.failing_job,
        "failing_step": entry.failing_step,
        "log_path": entry.log_path,
        "held": entry.held,
        "hold_reason": entry.hold_reason,
        "batch_id": entry.batch_id,
        "attempts": entry.attempts,
        "added_at": format_rfc3339(entry.added_at),
        "state_changed_at": format_rfc3339(entry.state_changed_at),
        "green_at": entry.green_at.map(format_rfc3339),
        "age_seconds": (now - entry.state_changed_at).max(0),
    })
}

/// What the owner of the branch should do next.
fn hint(entry: &Entry) -> String {
    let branch = &entry.branch;
    match entry.state {
        State::Queued => "waiting for a worker; nothing to do".to_string(),
        State::Checking => "being checked right now; nothing to do".to_string(),
        State::Green | State::Unknown if entry.held => {
            // The hold reason names what holds it and the way out; only a
            // hold set for a batch GitHub turned down is decided with
            // retry or split.
            let way_out = entry
                .hold_reason
                .as_deref()
                .filter(|reason| reason.contains("git land retry"))
                .map_or(
                    "held; see the hold reason for what releases it",
                    |_| "held; waiting for a decision on its batch (`git land retry` or `git land split`)",
                );
            format!("{} but {way_out}", entry.state)
        }
        State::Green => "green; waiting in the batch pool".to_string(),
        State::Red => format!(
            "fix the failure, commit to {branch} and run `git land add {branch}`; \
             the branch is not pushed while it is red"
        ),
        State::Conflict => {
            format!("rebase {branch} onto the target branch, then run `git land add {branch}`")
        }
        State::Unknown => "could not be judged locally; goes to GitHub as a regular PR".to_string(),
        State::Batched => "part of a batch that is being handed off".to_string(),
        State::Regular => "handed to GitHub as a regular PR".to_string(),
        State::Landed => "landed; nothing to do".to_string(),
    }
}

fn state_label(entry: &Entry) -> String {
    if entry.held {
        format!("{} (held)", entry.state)
    } else {
        entry.state.to_string()
    }
}

/// `42s`, `3m`, `2h`, `5d`.
fn age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn print_table(entries: &[Entry], now: i64) {
    if entries.is_empty() {
        println!("the queue is empty");
        return;
    }
    let rows: Vec<[String; 6]> = entries
        .iter()
        .map(|entry| {
            // For a held entry the hold is what matters now.
            let reason = match (&entry.reason, &entry.hold_reason) {
                (_, Some(hold)) if entry.held => hold.clone(),
                (Some(reason), _) => reason.clone(),
                (None, Some(hold)) => hold.clone(),
                (None, None) => String::new(),
            };
            [
                entry.branch.clone(),
                entry.short_commit().to_string(),
                state_label(entry),
                entry
                    .verdict
                    .map_or_else(|| "-".to_string(), |verdict| verdict.to_string()),
                age(now - entry.state_changed_at),
                reason,
            ]
        })
        .collect();
    let header = ["BRANCH", "COMMIT", "STATE", "VERDICT", "AGE", "REASON"];
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let print_row = |cells: [&str; 6]| {
        let mut line = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index + 1 == cells.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}  ", width = widths[index]));
            }
        }
        println!("{}", line.trim_end());
    };
    print_row(header);
    for row in &rows {
        print_row([&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]]);
    }
}

fn print_detail(entry: &Entry, now: i64, pr: Option<&PrView>) {
    println!("branch:        {}", entry.branch);
    println!("commit:        {}", entry.commit);
    println!(
        "state:         {} (for {})",
        state_label(entry),
        age(now - entry.state_changed_at)
    );
    println!(
        "verdict:       {}",
        entry
            .verdict
            .map_or_else(|| "-".to_string(), |verdict| verdict.to_string())
    );
    if let Some(reason) = &entry.reason {
        println!("reason:        {reason}");
    }
    if let Some(reason) = &entry.hold_reason {
        println!("held because:  {reason}");
    }
    if let Some(batch) = entry.batch_id {
        println!("batch:         {batch}");
    }
    if let Some(pr) = pr {
        println!("pull request:  {}", pr_text(pr));
    }
    if let Some(job) = &entry.failing_job {
        println!("failing job:   {job}");
    }
    if let Some(step) = &entry.failing_step {
        println!("failing step:  {step}");
    }
    if let Some(log) = &entry.log_path {
        println!("log:           {}", log.display());
    }
    if !entry.jobs.is_empty() {
        println!("jobs:");
        let width = entry
            .jobs
            .iter()
            .map(|job| job.name.chars().count())
            .max()
            .unwrap_or(0);
        for job in &entry.jobs {
            let mut line = format!("  {:<width$}  {:<7}", job.name, job.status().as_str());
            if let Some(step) = &job.failed_step {
                line.push_str(&format!("  step `{step}`"));
            }
            if let Some(reason) = &job.reason {
                line.push_str(&format!("  {}", crate::error::one_line(reason)));
            }
            println!("{}", line.trim_end());
        }
    }
    println!("next:          {}", hint(entry));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_short() {
        assert_eq!(age(-5), "0s");
        assert_eq!(age(59), "59s");
        assert_eq!(age(60), "1m");
        assert_eq!(age(3599), "59m");
        assert_eq!(age(7200), "2h");
        assert_eq!(age(86_400 * 3 + 5), "3d");
    }
}
