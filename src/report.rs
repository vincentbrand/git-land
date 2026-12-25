//! Savings report — owned by **plan 06**.
//!
//! `git land report [--since <date>] [--json]` answers "what did this
//! save". [`build`] computes a [`Report`] from stored rows only (queue
//! check history, batches, handoffs, GitHub's check results and the
//! learning tables); nothing is estimated from memory and nothing asks
//! GitHub. `--since` is parsed with [`crate::clock::parse_timestamp`];
//! every number then counts rows at or after that moment.
//!
//! # Definitions
//!
//! | Number | Definition |
//! |---|---|
//! | `branches.processed` | distinct `(branch, commit)` pairs with a stored verdict (`queue_checks`). A branch checked twice at one commit is one; a branch at a new commit is another: on GitHub each would have been a push to a PR. |
//! | `branches.green/red/unknown` | those pairs by their **newest** verdict in the period; shares are of `processed` |
//! | `branches.checks`, `cached_checks` | stored verdicts, and how many of them were answered from the result cache |
//! | `batches.sent` | distinct batches with a handoff of kind `batch` that has a pull request, the handoff created in the period |
//! | `batches.average_size` | merged branches per sent batch (members with outcome `included`), over the sent batches the batch table knows (`batches.recorded`) |
//! | `batches.triggers` | the trigger that closed each of those batches |
//! | `github_runs.would_have_started` | `branches.processed`: without the tool every one of them is a PR push that starts a run |
//! | `github_runs.batch_prs`, `regular_prs` | handoffs with a pull request created in the period, by kind (a batch sent again at a new commit is a new handoff and a new run) |
//! | `github_runs.started` | `batch_prs + regular_prs` |
//! | `github_runs.avoided` | `would_have_started - started`; negative when the period paid for more runs than it saved |
//! | `savings.avg_run_minutes` | `report.avg_run_minutes` when it is above 0 (`source: "configured"`); otherwise the measured runner time of this repository's own GitHub runs ([`crate::handoff::average_run_seconds`]): of the period (`"measured"`), or of all history when the period has none (`"measured-all-time"`); otherwise 0 (`"none"`) |
//! | `savings.minutes_saved` | `avoided * avg_run_minutes` |
//! | `savings.cost_saved` | `minutes_saved * report.price_per_minute` |
//! | `local.branch_check_seconds` | sum of the durations of the branch checks that really ran (cached ones cost nothing and carry the duration of the run they replay) |
//! | `local.batch_check_seconds` | sum of the durations of the batch runs observed in the period that really ran: final runs, bisect steps and confirmations ([`crate::learning::observe_run`]). For a batch from before those were recorded, the duration of its final run |
//! | `local.direct_check_seconds`, `direct_checks` | the same for `git land check` run by hand, and how many of those really ran |
//! | `local.compute_seconds` | the three together. A batch run or a direct check is never a branch processed: it only costs time |
//! | `local.batch_runs`, `untimed_batch_runs` | engine runs made for the batches created in the period (final, bisect, confirmation), and how many of them have no stored duration and are therefore **not** in `compute_seconds` |
//! | `reds.caught_locally` | `branches.red`: each a failed paid run that never happened |
//! | `reds.in_combination` | branches a batch dropped because they fail only when merged with others |
//! | `jobs[]` | per job, over the checks observed in the period (every verdict stored for a branch, plus the batch runs and direct checks that really ran): `unknown / (green + red + unknown)` and the most frequent unknown reason |
//! | `skip_list.size`, `retrying` | entries on the skip list **now** (not per period) |
//! | `drift.*` | comparisons detected in the period by kind; `demoted_jobs` is the list now |
//!
//! An empty history gives zeros everywhere; nothing divides by zero.
//!
//! # `--json`
//!
//! [`Report`] as serde writes it; keys are only ever added:
//!
//! ```json
//! {
//!   "since": "2026-01-01T00:00:00Z",        // null: all recorded history
//!   "generated_at": "2026-02-01T00:00:00Z",
//!   "branches": { "processed": 12, "green": 8, "red": 2, "unknown": 2,
//!                 "green_share": 0.667, "red_share": 0.167, "unknown_share": 0.167,
//!                 "checks": 14, "cached_checks": 3 },
//!   "batches": { "sent": 2, "recorded": 2, "branches": 8, "average_size": 4.0,
//!                "triggers": { "commits": 1, "lines": 0, "time": 1, "manual": 0 } },
//!   "github_runs": { "would_have_started": 12, "started": 4, "batch_prs": 2,
//!                    "regular_prs": 2, "avoided": 8 },
//!   "savings": { "avg_run_minutes": 6.5, "avg_run_source": "measured",
//!                "minutes_saved": 52.0, "price_per_minute": 0.006, "cost_saved": 0.312 },
//!   "local": { "compute_seconds": 750.0, "branch_check_seconds": 600.0,
//!              "batch_check_seconds": 140.0, "direct_check_seconds": 10.0, "direct_checks": 1,
//!              "batch_runs": 3, "untimed_batch_runs": 0 },
//!   "reds": { "caught_locally": 2, "in_combination": 1 },
//!   "jobs": [ { "job_id": "ci.yml/test", "name": "CI / test", "checks": 12, "green": 9,
//!               "red": 1, "unknown": 2, "skipped": 0, "unknown_rate": 0.167,
//!               "top_reason": "act-limitation" } ],
//!   "skip_list": { "size": 1, "retrying": 0 },
//!   "drift": { "events": 1, "unmatched": 0, "agreements": 5, "false_reds": 0,
//!              "red_samples": 0, "demoted_jobs": ["ci.yml/e2e"] }
//! }
//! ```
//!
//! Shares and rates are fractions (0 to 1), not percentages.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;

use crate::batch::{self, MemberOutcome, TriggerKind};
use crate::clock::format_rfc3339;
use crate::context::Context;
use crate::engine::Verdict;
use crate::error::Result;
use crate::handoff::{self, HandoffKind, HandoffStatus};
use crate::learning::{self, JobStats, SkipState};
use crate::queue::Queue;
use crate::state::db::Migration;

/// Tables owned by this module: none. The report reads what the other
/// modules store.
pub const MIGRATIONS: &[Migration] = &[];

/// Everything `git land report` shows. See the module documentation for
/// the definition of every field.
#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Report {
    /// Start of the period, RFC 3339; `None` for all recorded history.
    pub since: Option<String>,
    pub generated_at: String,
    pub branches: Branches,
    pub batches: Batches,
    pub github_runs: GithubRuns,
    pub savings: Savings,
    pub local: Local,
    pub reds: Reds,
    pub jobs: Vec<JobStats>,
    pub skip_list: SkipList,
    pub drift: Drift,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Branches {
    pub processed: u64,
    pub green: u64,
    pub red: u64,
    pub unknown: u64,
    pub green_share: f64,
    pub red_share: f64,
    pub unknown_share: f64,
    pub checks: u64,
    pub cached_checks: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Batches {
    pub sent: u64,
    /// Sent batches found in the batch table (normally all of them).
    pub recorded: u64,
    /// Branches merged into those batches.
    pub branches: u64,
    pub average_size: f64,
    /// `commits`, `lines`, `time`, `manual` → batches closed by it.
    pub triggers: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct GithubRuns {
    pub would_have_started: u64,
    pub started: u64,
    pub batch_prs: u64,
    pub regular_prs: u64,
    pub avoided: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Savings {
    pub avg_run_minutes: f64,
    /// `configured`, `measured`, `measured-all-time` or `none`.
    pub avg_run_source: String,
    pub minutes_saved: f64,
    pub price_per_minute: f64,
    pub cost_saved: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
pub struct Local {
    pub compute_seconds: f64,
    pub branch_check_seconds: f64,
    pub batch_check_seconds: f64,
    pub direct_check_seconds: f64,
    pub direct_checks: u64,
    pub batch_runs: u64,
    pub untimed_batch_runs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct Reds {
    pub caught_locally: u64,
    pub in_combination: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct SkipList {
    pub size: u64,
    pub retrying: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct Drift {
    /// Green locally, red on GitHub.
    pub events: u64,
    /// GitHub failures no local job could be matched to.
    pub unmatched: u64,
    pub agreements: u64,
    pub false_reds: u64,
    pub red_samples: u64,
    pub demoted_jobs: Vec<String>,
}

fn triggers() -> BTreeMap<String, u64> {
    [
        TriggerKind::Commits,
        TriggerKind::Lines,
        TriggerKind::Time,
        TriggerKind::Manual,
    ]
    .into_iter()
    .map(|kind| (kind.as_str().to_string(), 0))
    .collect()
}

fn seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}

/// The report for everything at or after `since` (unix seconds), or for
/// all recorded history. Reads only; a repository without state gives a
/// report of zeros and stays without state.
pub fn build(ctx: &Context, since: Option<i64>) -> Result<Report> {
    let config = &ctx.config.report;
    let mut report = Report {
        since: since.map(format_rfc3339),
        generated_at: ctx.clock.now_rfc3339(),
        batches: Batches {
            triggers: triggers(),
            ..Batches::default()
        },
        savings: Savings {
            avg_run_source: "none".to_string(),
            price_per_minute: config.price_per_minute,
            ..Savings::default()
        },
        ..Report::default()
    };
    if config.avg_run_minutes > 0.0 {
        report.savings.avg_run_minutes = config.avg_run_minutes;
        report.savings.avg_run_source = "configured".to_string();
    }
    let Some(conn) = learning::open_existing(ctx)? else {
        return Ok(report);
    };
    let queue = Queue::new(conn, ctx.clock.clone());
    let conn = queue.conn();
    let from = since.unwrap_or(i64::MIN);

    // Branches: the newest verdict per (branch, commit).
    let history = queue.check_history(since)?;
    let mut newest: HashMap<(&str, &str), Verdict> = HashMap::new();
    let mut branch_ms: u64 = 0;
    for check in &history {
        newest.insert((&check.branch, &check.commit), check.verdict);
        if check.cached {
            report.branches.cached_checks += 1;
        } else {
            branch_ms = branch_ms.saturating_add(check.duration_ms);
        }
    }
    let count = |verdict| newest.values().filter(|v| **v == verdict).count() as u64;
    let branches = &mut report.branches;
    branches.checks = history.len() as u64;
    branches.processed = newest.len() as u64;
    branches.green = count(Verdict::Green);
    branches.red = count(Verdict::Red);
    branches.unknown = count(Verdict::Unknown);
    branches.green_share = learning::ratio(branches.green, branches.processed);
    branches.red_share = learning::ratio(branches.red, branches.processed);
    branches.unknown_share = learning::ratio(branches.unknown, branches.processed);

    // What actually went to GitHub: handoffs that got a pull request.
    let mut sent: BTreeSet<String> = BTreeSet::new();
    for handoff in handoff::handoffs_with_status(conn, &HandoffStatus::ALL)? {
        if handoff.pr_number.is_none() || handoff.created_at < from {
            continue;
        }
        match handoff.kind {
            HandoffKind::Batch => {
                report.github_runs.batch_prs += 1;
                sent.insert(
                    handoff
                        .batch_id
                        .unwrap_or_else(|| format!("handoff {}", handoff.id)),
                );
            }
            HandoffKind::Regular => report.github_runs.regular_prs += 1,
        }
    }
    report.batches.sent = sent.len() as u64;
    for id in &sent {
        let Some(batch) = id
            .parse::<i64>()
            .ok()
            .map(|id| batch::get(conn, id))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        report.batches.recorded += 1;
        report.batches.branches += batch::included(conn, batch.id)?.len() as u64;
        *report
            .batches
            .triggers
            .entry(batch.trigger.kind.as_str().to_string())
            .or_insert(0) += 1;
    }
    report.batches.average_size = if report.batches.recorded == 0 {
        0.0
    } else {
        report.batches.branches as f64 / report.batches.recorded as f64
    };

    let runs = &mut report.github_runs;
    runs.would_have_started = report.branches.processed;
    runs.started = runs.batch_prs + runs.regular_prs;
    runs.avoided = i64::try_from(runs.would_have_started).unwrap_or(i64::MAX)
        - i64::try_from(runs.started).unwrap_or(i64::MAX);

    if report.savings.avg_run_source == "none" {
        let measured = match handoff::average_run_seconds(conn, since)? {
            Some(average) => Some((average, "measured")),
            None if since.is_some() => handoff::average_run_seconds(conn, None)?
                .map(|average| (average, "measured-all-time")),
            None => None,
        };
        if let Some((average, source)) = measured {
            report.savings.avg_run_minutes = average / 60.0;
            report.savings.avg_run_source = source.to_string();
        }
    }
    report.savings.minutes_saved =
        report.github_runs.avoided as f64 * report.savings.avg_run_minutes;
    report.savings.cost_saved = report.savings.minutes_saved * report.savings.price_per_minute;

    // Local compute: branch checks from the queue's history; batch runs
    // and direct checks as the learning store observed them. A batch from
    // before its runs were observed still has the time of its final run.
    let batch_time = learning::run_time(conn, learning::Source::Batch, since)?;
    let direct_time = learning::run_time(conn, learning::Source::Direct, since)?;
    let mut batch_ms: u64 = batch_time.duration_ms;
    let mut timed_runs: u64 = batch_time.runs;
    for batch in batch::list(conn, None)? {
        if batch.created_at < from {
            continue;
        }
        let runs = batch::checks(conn, batch.id)?
            .iter()
            .filter(|check| !check.reused)
            .count() as u64;
        report.local.batch_runs += runs;
        if let Some(result) = batch.result.as_ref() {
            if !learning::batch_run_observed(conn, &result.commit)? {
                timed_runs += 1;
                if !result.cached {
                    batch_ms = batch_ms.saturating_add(result.duration_ms);
                }
            }
        }
        if !batch.dry_run {
            report.reds.in_combination += batch::members(conn, batch.id)?
                .iter()
                .filter(|member| member.outcome == MemberOutcome::DroppedClash && member.applied)
                .count() as u64;
        }
    }
    report.local.untimed_batch_runs = report.local.batch_runs.saturating_sub(timed_runs);
    report.local.branch_check_seconds = seconds(branch_ms);
    report.local.batch_check_seconds = seconds(batch_ms);
    report.local.direct_check_seconds = seconds(direct_time.duration_ms);
    report.local.direct_checks = direct_time.ran;
    report.local.compute_seconds = seconds(
        branch_ms
            .saturating_add(batch_ms)
            .saturating_add(direct_time.duration_ms),
    );
    report.reds.caught_locally = report.branches.red;

    report.jobs = learning::job_stats(conn, since)?;
    for entry in learning::skip_entries(ctx)? {
        match entry.state {
            SkipState::Active => report.skip_list.size += 1,
            SkipState::Retrying => report.skip_list.retrying += 1,
        }
    }
    let comparisons = learning::comparison_counts(conn, since)?;
    report.drift = Drift {
        events: comparisons.drift,
        unmatched: comparisons.unmatched,
        agreements: comparisons.agree,
        false_reds: comparisons.false_red,
        red_samples: learning::red_sample_counts(conn, since)?.sampled,
        demoted_jobs: learning::demotions(ctx)?
            .into_iter()
            .map(|demotion| demotion.job_id)
            .collect(),
    };
    Ok(report)
}

fn percent(share: f64) -> String {
    format!("{:.1}%", share * 100.0)
}

fn duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let (hours, minutes, secs) = (total / 3600, total % 3600 / 60, total % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m {secs}s")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

/// The report for people: aligned `label  value  note` lines in sections.
pub fn render_text(report: &Report) -> String {
    const LABEL: usize = 20;
    const VALUE: usize = 9;
    let mut out = String::new();
    let section = |out: &mut String, title: &str| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(title);
        out.push('\n');
    };
    let line = |out: &mut String, label: &str, value: String, note: String| {
        let text = format!("  {label:<LABEL$}{value:>VALUE$}   {note}");
        out.push_str(text.trim_end());
        out.push('\n');
    };
    let none = String::new;

    out.push_str(&match &report.since {
        Some(since) => format!("git land report: since {since}\n"),
        None => "git land report: all recorded history\n".to_string(),
    });

    let b = &report.branches;
    section(&mut out, "Branches");
    line(&mut out, "processed", b.processed.to_string(), none());
    line(
        &mut out,
        "green",
        b.green.to_string(),
        percent(b.green_share),
    );
    line(&mut out, "red", b.red.to_string(), percent(b.red_share));
    line(
        &mut out,
        "unknown",
        b.unknown.to_string(),
        percent(b.unknown_share),
    );
    line(
        &mut out,
        "checks",
        b.checks.to_string(),
        format!("{} answered from the cache", b.cached_checks),
    );

    let batches = &report.batches;
    section(&mut out, "Batches");
    line(&mut out, "sent", batches.sent.to_string(), none());
    line(
        &mut out,
        "average size",
        format!("{:.1}", batches.average_size),
        format!(
            "{} branches in {} batches",
            batches.branches, batches.recorded
        ),
    );
    let closed_by = batches
        .triggers
        .iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    line(&mut out, "closed by", none(), closed_by);

    let runs = &report.github_runs;
    section(&mut out, "GitHub runs");
    line(
        &mut out,
        "would have started",
        runs.would_have_started.to_string(),
        "one per branch processed".to_string(),
    );
    line(
        &mut out,
        "started",
        runs.started.to_string(),
        format!(
            "{} batch PRs + {} regular PRs",
            runs.batch_prs, runs.regular_prs
        ),
    );
    line(&mut out, "avoided", runs.avoided.to_string(), none());

    let savings = &report.savings;
    section(&mut out, "Savings (estimate)");
    line(
        &mut out,
        "minutes per run",
        format!("{:.1}", savings.avg_run_minutes),
        match savings.avg_run_source.as_str() {
            "configured" => "report.avg_run_minutes".to_string(),
            "measured" => "measured on this repository's GitHub runs".to_string(),
            "measured-all-time" => {
                "measured on this repository's GitHub runs, all history".to_string()
            }
            _ => "no GitHub run measured yet; set report.avg_run_minutes".to_string(),
        },
    );
    line(
        &mut out,
        "runner minutes",
        format!("{:.1}", savings.minutes_saved),
        "avoided runs x minutes per run".to_string(),
    );
    line(
        &mut out,
        "cost saved",
        format!("{:.2}", savings.cost_saved),
        format!("at {} per minute", savings.price_per_minute),
    );

    let local = &report.local;
    section(&mut out, "Local");
    line(
        &mut out,
        "compute time",
        duration(local.compute_seconds),
        format!(
            "branch checks {}, batch runs {}, direct checks {}",
            duration(local.branch_check_seconds),
            duration(local.batch_check_seconds),
            duration(local.direct_check_seconds)
        ),
    );
    if local.untimed_batch_runs > 0 {
        line(
            &mut out,
            "",
            none(),
            format!(
                "plus {} batch runs (bisect, retries) without a stored duration",
                local.untimed_batch_runs
            ),
        );
    }
    line(
        &mut out,
        "reds caught",
        report.reds.caught_locally.to_string(),
        format!(
            "failed runs that never reached GitHub; {} more failed only in combination",
            report.reds.in_combination
        ),
    );

    section(&mut out, "Jobs");
    if report.jobs.is_empty() {
        out.push_str("  no job has been checked\n");
    } else {
        let width = report
            .jobs
            .iter()
            .map(|job| job.job_id.chars().count())
            .chain(["JOB".len()])
            .max()
            .unwrap_or(3);
        out.push_str(&format!(
            "  {:<width$}  {:>6}  {:>7}  {:>6}  MOST COMMON REASON\n",
            "JOB", "CHECKS", "UNKNOWN", "RATE"
        ));
        for job in &report.jobs {
            let text = format!(
                "  {:<width$}  {:>6}  {:>7}  {:>6}  {}",
                job.job_id,
                job.checks,
                job.unknown,
                percent(job.unknown_rate),
                job.top_reason.as_deref().unwrap_or("")
            );
            out.push_str(text.trim_end());
            out.push('\n');
        }
    }

    let drift = &report.drift;
    section(&mut out, "Learning");
    line(
        &mut out,
        "skip list",
        report.skip_list.size.to_string(),
        format!(
            "jobs not tried locally; {} being retried",
            report.skip_list.retrying
        ),
    );
    line(
        &mut out,
        "drift events",
        drift.events.to_string(),
        format!(
            "green locally, red on GitHub; {} agreements, {} unmatched GitHub failures",
            drift.agreements, drift.unmatched
        ),
    );
    line(
        &mut out,
        "demoted jobs",
        drift.demoted_jobs.len().to_string(),
        drift.demoted_jobs.join(", "),
    );
    line(
        &mut out,
        "false reds",
        drift.false_reds.to_string(),
        format!("of {} red branches sampled on GitHub", drift.red_samples),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_percentages() {
        assert_eq!(duration(0.0), "0s");
        assert_eq!(duration(59.4), "59s");
        assert_eq!(duration(750.0), "12m 30s");
        assert_eq!(duration(3_725.0), "1h 2m 5s");
        assert_eq!(percent(0.0), "0.0%");
        assert_eq!(percent(2.0 / 3.0), "66.7%");
    }

    #[test]
    fn an_empty_report_renders_zeros() {
        let report = Report {
            generated_at: "2026-01-01T00:00:00Z".to_string(),
            batches: Batches {
                triggers: triggers(),
                ..Batches::default()
            },
            ..Report::default()
        };
        let text = render_text(&report);
        assert!(
            text.starts_with("git land report: all recorded history\n"),
            "{text}"
        );
        assert!(
            text.contains("commits 0, lines 0, manual 0, time 0"),
            "{text}"
        );
        assert!(!text.contains("NaN") && !text.contains("inf"), "{text}");
        for line in text.lines() {
            assert_eq!(line, line.trim_end(), "trailing space in {line:?}");
        }
    }
}
