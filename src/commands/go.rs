//! `git land go [--dry-run] [--json]` — close the batch now, whatever the
//! triggers say. Owned by **plan 04**.
//!
//! Merges the pool into an integration branch, runs the final check and
//! bisects if it is red, exactly as an automatic trigger would (see
//! [`crate::batch`]).
//!
//! "Go" means close the batch and send it: after the assembly one handoff
//! step runs ([`crate::handoff::step`], plan 05), which pushes a ready
//! batch and opens its PR, and also sends whatever an earlier run could
//! not (for example because `gh` was not logged in). When the handoff
//! cannot work, the batch stays `ready`, the output says why, and the next
//! `git land go` or the background runner picks it up. The exit code is
//! about the assembly only. `--dry-run` never hands anything off.
//!
//! `--dry-run` does all of that and changes nothing in the queue: no
//! entry becomes `batched`, `conflict` or `red`, so a later real run is
//! unaffected. (Entries whose branch has moved are still re-queued, as
//! every command does.) The batch is recorded in state `dry-run`, and the
//! integration branch is kept locally for inspection: the batch that
//! would be ready, or else whatever was merged last. A dry-run branch is
//! never handed off.
//!
//! With `handoff.auto_merge` one batch is on GitHub at a time. While
//! another one is undecided there, `go` first runs the handoff step (it may
//! just have been decided); if it still is, nothing is assembled, the
//! branches stay in the pool and the output says what they wait for.
//!
//! # Exit code
//!
//! | Code | Meaning |
//! |---|---|
//! | 0 | a batch is ready (dry run: would be) |
//! | 1 | no batch: the pool is empty, an earlier batch is undecided on GitHub (`auto_merge`), or the assembly ended without one (target red, nothing left after dropping, ...) |
//! | 2 | no batch because a deciding run stayed unknown |
//! | 4 | the command could not do its work (also: another assembly is running) |
//!
//! An empty pool never creates a batch. It is exit 1 with a message when
//! the handoff step moved nothing either, and exit 0 ("nothing new to
//! batch; sent what was waiting:") when the step sent a batch or a branch
//! that was waiting, or noticed a merge.
//!
//! # JSON
//!
//! `{"status": "finished" | "empty-pool" | "waiting", "ready": bool, "dry_run": bool,
//! "batch": {...} | null, "members": [...]}` with the batch and member
//! fields of [`crate::batch::Batch`] and [`crate::batch::Member`].
//! Without `--dry-run` there is one more key, `handoff`: the
//! [`crate::handoff::StepReport`] of the handoff step (`null` when there
//! is no state yet or the step could not run). With status `waiting`,
//! `waiting` holds the reason.

use std::process::ExitCode;

use serde_json::json;

use crate::batch::{self, Assembly, Fired, MemberOutcome, Outcome, Request, Status};
use crate::cli::GoArgs;
use crate::context::Context;
use crate::engine::{JobStatus, Verdict};
use crate::error::{Error, Result};
use crate::exit;
use crate::handoff::{self, StepReport};
use crate::queue::{short, Queue};

pub fn run(ctx: &Context, args: &GoArgs) -> Result<ExitCode> {
    let request = Request {
        trigger: Fired::manual(0),
        dry_run: args.dry_run,
    };
    let hand_off = || -> Option<StepReport> {
        // Never on a dry run and never in a repository without state (it
        // must not create any).
        if args.dry_run || !ctx.state().db_path().is_file() {
            return None;
        }
        match handoff::step(ctx) {
            Ok(report) => Some(report),
            Err(err) => {
                eprintln!("git-land: warning: the handoff step failed: {err}");
                None
            }
        }
    };

    // Is there a batch to wait for? Look at GitHub once before believing
    // it.
    let mut earlier: Option<StepReport> = None;
    let mut waiting = None;
    if !args.dry_run && waits_for(ctx)?.is_some() {
        earlier = hand_off();
        waiting = waits_for(ctx)?;
    }

    // Looking at a repository that has no queue yet must not create one.
    let assembly = if waiting.is_none() && ctx.state().db_path().is_file() {
        match batch::assemble(ctx, &request) {
            Ok(assembly) => assembly,
            Err(err) => {
                let Some(signal) = crate::engine::interrupted() else {
                    return Err(err);
                };
                // act was stopped, the batch is discarded and its
                // integration branch deleted; the pool is unchanged.
                eprintln!(
                    "git-land: {err}; act was stopped, no batch was made and the pool is unchanged"
                );
                return Ok(ExitCode::from(crate::engine::interrupt::exit_code(signal)));
            }
        }
    } else {
        Assembly {
            status: Status::EmptyPool,
            batch: None,
            members: Vec::new(),
        }
    };
    if assembly.status == Status::Busy {
        return Err(Error::other(
            "another git-land process is assembling a batch right now; try again when it is done",
        ));
    }

    // Plan 05: one handoff step. When the branches wait it has just run.
    let hand_off = || match (earlier, &waiting) {
        (earlier, Some(_)) => earlier,
        (None, None) => hand_off(),
        (Some(mut report), None) => {
            if let Some(later) = hand_off() {
                report.absorb(later);
            }
            Some(report)
        }
    };

    // With nothing to batch, the step can still have moved what was
    // waiting (a batch `work` assembled, a regular PR, a merge noticed):
    // that is a success, not "nothing happened".
    let advanced = |report: &Option<StepReport>| {
        report.as_ref().is_some_and(|report| {
            !report.submitted.is_empty()
                || !report.landed.is_empty()
                || report.followed.iter().any(|item| item.outcome == "merged")
        })
    };
    let moved;
    if args.json {
        let report = hand_off();
        moved = advanced(&report);
        let mut value = json!({
            "status": match assembly.status {
                _ if waiting.is_some() => "waiting",
                Status::EmptyPool => "empty-pool",
                _ => "finished",
            },
            "ready": assembly.is_ready(),
            "dry_run": args.dry_run,
            "batch": assembly.batch,
            "members": assembly.members,
        });
        if let Some(reason) = &waiting {
            value["waiting"] = json!(reason);
        }
        if !args.dry_run {
            // What this invocation sent, also when it batched nothing.
            value["sent"] = json!(report
                .as_ref()
                .map(|report| &report.submitted[..])
                .unwrap_or_default());
            value["advanced"] = json!(moved);
            value["handoff"] = json!(report);
        }
        let text = serde_json::to_string_pretty(&value)
            .map_err(|err| Error::other(format!("cannot encode the result as JSON: {err}")))?;
        println!("{text}");
    } else {
        let report = hand_off();
        moved = advanced(&report);
        if let Some(reason) = &waiting {
            println!("no batch now, the branches stay in the pool: {reason}");
        } else if assembly.batch.is_none() && moved {
            println!("nothing new to batch; sent what was waiting:");
        } else {
            print_text(ctx, &assembly, args.dry_run);
        }
        for line in report.iter().flat_map(StepReport::lines) {
            println!("handoff:   {line}");
        }
        if let Some(batch) = assembly.batch.as_ref().filter(|_| assembly.is_ready()) {
            let sent = report.as_ref().is_some_and(|report| {
                report
                    .submitted
                    .iter()
                    .any(|item| item.kind == "batch" && item.batch_id == Some(batch.id))
            });
            if !args.dry_run && !sent {
                println!(
                    "next:      the batch waits for the handoff; the merge is `{}`",
                    batch.branch
                );
            }
        }
    }

    let outcome = assembly.batch.as_ref().and_then(|batch| batch.outcome);
    Ok(ExitCode::from(match outcome {
        Some(outcome) if outcome.is_ready() => exit::OK,
        Some(Outcome::Unknown | Outcome::MergeUnknown) => exit::UNKNOWN,
        None if moved => exit::OK,
        _ => exit::FAILED,
    }))
}

/// Why the pool may not be batched now: another batch is undecided on
/// GitHub. `None` as well when the pool is empty; then that is the answer.
fn waits_for(ctx: &Context) -> Result<Option<String>> {
    if !ctx.state().db_path().is_file() {
        return Ok(None);
    }
    let queue = Queue::open(ctx)?;
    let Some(other) = handoff::undecided_batch(ctx, queue.conn(), None)? else {
        return Ok(None);
    };
    if batch::candidates(ctx, &queue)?.is_empty() {
        return Ok(None);
    }
    Ok(Some(other.reason()))
}

fn print_text(ctx: &Context, assembly: &Assembly, dry_run: bool) {
    let Some(batch) = &assembly.batch else {
        println!("nothing to batch: the pool is empty (no branch is green and waiting)");
        return;
    };
    let ready = assembly.is_ready();
    let base = batch.base_commit.as_deref().map(short).unwrap_or("?");
    let target = batch
        .target_ref
        .as_deref()
        .map(|name| {
            name.strip_prefix("refs/remotes/")
                .or_else(|| name.strip_prefix("refs/heads/"))
                .unwrap_or(name)
        })
        .unwrap_or(&batch.target_branch);
    println!(
        "batch {}{}: {} on {target} ({base})",
        batch.id,
        if dry_run { " (dry run)" } else { "" },
        batch.branch,
    );
    println!("trigger:   {}", batch.trigger);
    for warning in &batch.warnings {
        println!("note:      {warning}");
    }

    let label = |outcome: MemberOutcome| match outcome {
        MemberOutcome::Included => "merged",
        MemberOutcome::DroppedConflict => "conflict",
        MemberOutcome::DroppedClash => "culprit",
        MemberOutcome::DroppedLimit => "held",
        MemberOutcome::AlreadyLanded => "landed",
        MemberOutcome::LeftInPool => "in pool",
    };
    let width = assembly
        .members
        .iter()
        .map(|member| member.branch.chars().count())
        .max()
        .unwrap_or(0);
    println!("branches:");
    for member in &assembly.members {
        let mut line = format!(
            "  {:<8}  {:<width$}  {}",
            label(member.outcome),
            member.branch,
            short(&member.commit),
        );
        if let Some(reason) = &member.reason {
            line.push_str(&format!("  {reason}"));
        }
        if let Some(detail) = member.detail.as_deref().filter(|d| !d.is_empty()) {
            line.push_str(&format!(" [{detail}]"));
        }
        println!("{}", line.trim_end());
    }

    match (&batch.verdict, &batch.result) {
        (Some(verdict), Some(result)) => {
            let count =
                |status: JobStatus| result.jobs.iter().filter(|j| j.status() == status).count();
            let mut parts = vec![format!("{} green", count(JobStatus::Green))];
            for (status, name) in [
                (JobStatus::Red, "red"),
                (JobStatus::Unknown, "unknown"),
                (JobStatus::Skipped, "skipped"),
            ] {
                if count(status) > 0 {
                    parts.push(format!("{} {name}", count(status)));
                }
            }
            println!("final run: {verdict} (jobs: {})", parts.join(", "));
            for job in &result.jobs {
                if matches!(job.status(), JobStatus::Red | JobStatus::Unknown) {
                    let mut line = format!("  {:<7}  {}", job.verdict.as_str(), job.name);
                    if let Some(step) = &job.failed_step {
                        line.push_str(&format!("  step `{step}`"));
                    }
                    if let Some(reason) = &job.reason {
                        line.push_str(&format!("  {}", crate::error::one_line(reason)));
                    }
                    println!("{line}");
                }
            }
        }
        (Some(Verdict::Unknown), None) => println!("final run: unknown (the check could not run)"),
        _ => println!("final run: none"),
    }
    if !batch.not_verified.is_empty() {
        let names: Vec<&str> = batch
            .not_verified
            .iter()
            .map(|job| job.name.as_str())
            .collect();
        println!("not verified locally: {}", names.join(", "));
    }
    if batch.rounds > 0 {
        println!("bisect:    {} rounds", batch.rounds);
    }

    let note = batch.note.as_deref().unwrap_or("");
    let verb = match (ready, dry_run) {
        (true, false) => "ready",
        (true, true) => "would be ready",
        (false, false) => "no batch",
        (false, true) => "would not be formed",
    };
    println!("result:    {verb}: {note}");
    if dry_run {
        // The branch is kept whenever something was merged.
        if ctx.git().rev_parse(&batch.refname()).is_ok() {
            println!(
                "dry run:   nothing was pushed and the queue is unchanged; look at the merge with `git log {}`",
                batch.branch
            );
        } else {
            println!("dry run:   nothing was pushed and the queue is unchanged");
        }
    }
}
