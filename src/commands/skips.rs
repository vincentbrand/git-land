//! `git land skips` — list the jobs that are not judged locally, or clear
//! one. Owned by **plan 06**.
//!
//! - `git land skips [list] [--json]` shows the skip list (jobs that kept
//!   coming back unknown and are no longer tried), the jobs demoted for
//!   drift (green locally, red on GitHub), and for completeness the jobs
//!   preflight marks unknown before every run.
//! - `git land skips clear <job>` takes one job off the skip list and
//!   lifts its drift demotion, whichever it has: the job is tried and
//!   trusted locally again. `<job>` is the full id (`ci.yml/test`) or the
//!   job key (`test`) when that is unambiguous. `git land skips clear
//!   --all` clears every listed job.
//!
//! Listing is read-only and creates no state.
//!
//! # `--json`
//!
//! ```json
//! {
//!   "skips": [{
//!     "job_id": "ci.yml/e2e", "name": "CI / e2e", "workflow_file": "ci.yml",
//!     "state": "active",                    // or "retrying": tried for real right now
//!     "reason_code": "act-limitation", "reason_text": "...", "reason": "act-limitation: ...",
//!     "since": "2026-01-01T00:00:00Z",      // first listed
//!     "seen": 2,                            // real runs that ended this way
//!     "last_seen": "2026-01-02T00:00:00Z",
//!     "retry_at": "2026-01-15T00:00:00Z",   // null: no retry by time, or retrying now
//!     "retry_cause": null,                  // why a retry started
//!     "act_version": "act version 0.2.89",
//!     "workflow_fingerprints": ["<git object id>[+<id of a local file it uses>...]"]
//!   }],
//!   "demoted": [{
//!     "job_id": "ci.yml/test", "name": "CI / test",
//!     "since": "2026-01-03T00:00:00Z", "events": 2,
//!     "reason": "green locally but red on GitHub 2 times (batches 3, 5)"
//!   }],
//!   "preflight": [{ "job_id": "ci.yml/mac", "name": "CI / mac", "reason_code": "unsupported-runner",
//!                   "last_seen": "2026-01-04T00:00:00Z" }]
//! }
//! ```
//!
//! `clear --json` prints `{"cleared": [{"job_id", "skip", "demotion"}]}`.
//! Keys are only ever added.

use std::process::ExitCode;

use serde_json::{json, Value};

use crate::cli::{SkipsAction, SkipsArgs};
use crate::clock::format_rfc3339;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::exit;
use crate::learning::{self, Cleared, Demotion, PreflightUnknown, SkipEntry, SkipState};

pub fn run(ctx: &Context, args: &SkipsArgs) -> Result<ExitCode> {
    match &args.action {
        None | Some(SkipsAction::List) => list(ctx, args.json),
        Some(SkipsAction::Clear { job, all }) => {
            let cleared = match (job, all) {
                (Some(job), _) => vec![learning::clear(ctx, job)?],
                (None, true) => learning::clear_all(ctx)?,
                (None, false) => {
                    return Err(Error::other("name a job to clear, or pass --all"));
                }
            };
            if args.json {
                println!("{}", json!({ "cleared": cleared }));
            } else {
                print!("{}", cleared_text(&cleared));
            }
            Ok(ExitCode::from(exit::OK))
        }
    }
}

fn list(ctx: &Context, as_json: bool) -> Result<ExitCode> {
    let skips = learning::skip_entries(ctx)?;
    let demoted = learning::demotions(ctx)?;
    let preflight = learning::preflight_unknowns(ctx)?;
    if as_json {
        println!("{}", to_json(&skips, &demoted, &preflight));
    } else {
        print!("{}", to_text(&skips, &demoted, &preflight));
    }
    Ok(ExitCode::from(exit::OK))
}

/// The documented `--json` object of the listing.
pub fn to_json(skips: &[SkipEntry], demoted: &[Demotion], preflight: &[PreflightUnknown]) -> Value {
    json!({
        "skips": skips.iter().map(|entry| json!({
            "job_id": entry.job_id,
            "name": entry.name,
            "workflow_file": entry.workflow_file,
            "state": entry.state.as_str(),
            "reason_code": entry.reason_code,
            "reason_text": entry.reason_text,
            "reason": entry.reason(),
            "since": format_rfc3339(entry.listed_at),
            "seen": entry.seen_count,
            "last_seen": format_rfc3339(entry.last_seen_at),
            "retry_at": entry.retry_at.map(format_rfc3339),
            "retry_cause": entry.retry_cause,
            "act_version": entry.act_version,
            "workflow_fingerprints": entry.workflow_fingerprints,
        })).collect::<Vec<_>>(),
        "demoted": demoted.iter().map(|demotion| json!({
            "job_id": demotion.job_id,
            "name": demotion.name,
            "since": format_rfc3339(demotion.demoted_at),
            "events": demotion.events,
            "reason": demotion.reason(),
        })).collect::<Vec<_>>(),
        "preflight": preflight.iter().map(|job| json!({
            "job_id": job.job_id,
            "name": job.name,
            "reason_code": job.reason_code,
            "last_seen": format_rfc3339(job.last_seen_at),
        })).collect::<Vec<_>>(),
    })
}

/// The listing for people: one table for the skip list and the demoted
/// jobs, then the preflight jobs.
pub fn to_text(
    skips: &[SkipEntry],
    demoted: &[Demotion],
    preflight: &[PreflightUnknown],
) -> String {
    // job, state, reason, since, seen, next try
    let mut rows: Vec<[String; 6]> = Vec::new();
    for entry in skips {
        let (state, next) = match entry.state {
            SkipState::Active => (
                "skipped",
                entry
                    .retry_at
                    .map_or_else(|| "on workflow or act change".to_string(), format_rfc3339),
            ),
            SkipState::Retrying => (
                "retrying",
                format!("now ({})", entry.retry_cause.as_deref().unwrap_or("retry")),
            ),
        };
        rows.push([
            entry.job_id.clone(),
            state.to_string(),
            entry.reason(),
            format_rfc3339(entry.listed_at),
            entry.seen_count.to_string(),
            next,
        ]);
    }
    for demotion in demoted {
        rows.push([
            demotion.job_id.clone(),
            "drift".to_string(),
            demotion.reason(),
            format_rfc3339(demotion.demoted_at),
            demotion.events.to_string(),
            "when cleared".to_string(),
        ]);
    }
    rows.sort();

    let mut out = String::new();
    if rows.is_empty() {
        out.push_str("No job is on the skip list and none is demoted for drift.\n");
    } else {
        let header = ["JOB", "STATE", "REASON", "SINCE", "SEEN", "NEXT TRY"];
        let width = |column: usize| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .chain([header[column].len()])
                .max()
                .unwrap_or(0)
        };
        let widths: Vec<usize> = (0..6).map(width).collect();
        let mut push = |cells: [&str; 6]| {
            let line = cells
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect::<Vec<_>>()
                .join("  ");
            out.push_str(line.trim_end());
            out.push('\n');
        };
        push(header);
        for row in &rows {
            push([&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]]);
        }
        out.push_str("\nTry a job locally again: git land skips clear <job>\n");
    }
    if !preflight.is_empty() {
        out.push_str(
            "\nAlways unknown (preflight: decided from the current workflow files, no Docker time):\n",
        );
        let width = preflight
            .iter()
            .map(|job| job.job_id.chars().count())
            .max()
            .unwrap_or(0);
        for job in preflight {
            out.push_str(&format!("  {:<width$}  {}\n", job.job_id, job.reason_code));
        }
    }
    out
}

fn cleared_text(cleared: &[Cleared]) -> String {
    if cleared.is_empty() {
        return "Nothing to clear.\n".to_string();
    }
    cleared
        .iter()
        .map(|one| {
            let what = match (one.skip, one.demotion) {
                (true, true) => "taken off the skip list and trusted again (drift demotion lifted)",
                (true, false) => "taken off the skip list; it is tried locally again",
                (false, _) => "trusted locally again (drift demotion lifted)",
            };
            format!("{}: {what}\n", one.job_id)
        })
        .collect()
}
