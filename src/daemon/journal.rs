//! The journal: what changed in the state since the last look, as log
//! events.
//!
//! Checks, assemblies and handoffs happen in several places (the runner's
//! own threads, but also `git land add`, `go`, `retry`, `split` typed by
//! someone while the runner is up). Instead of every caller reporting what
//! it did, the runner compares three tables with what it saw last and logs
//! the differences. Whoever caused a change, it appears once:
//!
//! | Event | Line | Fields |
//! |---|---|---|
//! | queue entry changed | `entry` | `branch`, `commit`, `state`, `was` (previous state, `-` when new), `reason`, `batch` |
//! | queue entry gone | `entry` | `branch`, `commit`, `state=removed`, `was` |
//! | batch new or changed | `batch` | `id`, `state`, `was`, `trigger`, `branch`, `head`, `outcome`, `note` |
//! | handoff new or changed | `handoff` | `id`, `kind`, `head`, `commit`, `status`, `was`, `pr`, `url`, `batch` |
//!
//! So "check result" is an `entry` line with `state=green|red|unknown`,
//! "batch assembled" a `batch` line with `state=ready`, "PR opened" a
//! `handoff` line with `status=pr_open` and "landed" an `entry` line with
//! `state=landed`.
//!
//! The comparison is by sampling: a state an entry passed through between
//! two looks (`checking`, for a fast check) is not logged.

use std::collections::BTreeMap;

use crate::batch::{self, Batch, BatchState};
use crate::context::Context;
use crate::error::Result;
use crate::handoff::{self, Handoff, HandoffStatus};
use crate::queue::{short, Entry, Queue, State};

/// How many of the newest batches are compared.
const WATCHED_BATCHES: usize = 100;

/// One log line: the event word and its fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub event: &'static str,
    pub fields: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryView {
    commit: String,
    state: State,
    held: bool,
}

/// The state as it was at the last look.
#[derive(Debug, Default)]
pub struct Journal {
    entries: BTreeMap<String, EntryView>,
    batches: BTreeMap<i64, BatchState>,
    handoffs: BTreeMap<i64, (HandoffStatus, Option<u64>)>,
}

impl Journal {
    /// Compare the state with the last look and return what changed. The
    /// first call on an empty journal reports everything as new; call
    /// [`Journal::baseline`] first to start from "now".
    pub fn sweep(&mut self, ctx: &Context) -> Result<Vec<Line>> {
        let mut lines = Vec::new();
        if !ctx.state().db_path().is_file() {
            return Ok(lines);
        }
        let queue = Queue::open(ctx)?;
        let conn = queue.conn();

        let entries = queue.list(None)?;
        let mut current = BTreeMap::new();
        for entry in &entries {
            let view = EntryView {
                commit: entry.commit.clone(),
                state: entry.state,
                held: entry.held,
            };
            let before = self.entries.get(&entry.branch);
            if before != Some(&view) {
                lines.push(entry_line(entry, before));
            }
            current.insert(entry.branch.clone(), view);
        }
        for (branch, before) in &self.entries {
            if !current.contains_key(branch) {
                lines.push(Line {
                    event: "entry",
                    fields: vec![
                        ("branch", branch.clone()),
                        ("commit", short(&before.commit).to_string()),
                        ("state", "removed".to_string()),
                        ("was", before.state.to_string()),
                    ],
                });
            }
        }
        self.entries = current;

        let mut batches = batch::recent(conn, WATCHED_BATCHES)?;
        batches.sort_by_key(|batch| batch.id);
        for batch in &batches {
            let before = self.batches.insert(batch.id, batch.state);
            if before != Some(batch.state) {
                lines.push(batch_line(batch, before));
            }
        }

        for handoff in handoff::handoffs_with_status(conn, &HandoffStatus::ALL)? {
            let now = (handoff.status, handoff.pr_number);
            let before = self.handoffs.insert(handoff.id, now);
            if before != Some(now) {
                lines.push(handoff_line(&handoff, before.map(|(status, _)| status)));
            }
        }
        Ok(lines)
    }

    /// Take the current state as the starting point without reporting it.
    pub fn baseline(&mut self, ctx: &Context) -> Result<()> {
        self.sweep(ctx).map(|_| ())
    }
}

fn entry_line(entry: &Entry, before: Option<&EntryView>) -> Line {
    let mut fields = vec![
        ("branch", entry.branch.clone()),
        ("commit", short(&entry.commit).to_string()),
        ("state", entry.state.to_string()),
        (
            "was",
            before.map_or_else(|| "-".to_string(), |view| view.state.to_string()),
        ),
    ];
    if entry.held {
        fields.push(("held", entry.hold_reason.clone().unwrap_or_default()));
    }
    if matches!(entry.state, State::Red | State::Unknown | State::Conflict) {
        if let Some(reason) = &entry.reason {
            fields.push(("reason", reason.clone()));
        }
        if let Some(job) = &entry.failing_job {
            fields.push(("job", job.clone()));
        }
    }
    if matches!(entry.state, State::Batched | State::Landed) {
        if let Some(id) = entry.batch_id {
            fields.push(("batch", id.to_string()));
        }
    }
    Line {
        event: "entry",
        fields,
    }
}

fn batch_line(batch: &Batch, before: Option<BatchState>) -> Line {
    let mut fields = vec![
        ("id", batch.id.to_string()),
        ("state", batch.state.as_str().to_string()),
        (
            "was",
            before.map_or_else(|| "-".to_string(), |state| state.as_str().to_string()),
        ),
        ("trigger", batch.trigger.kind.as_str().to_string()),
        ("branch", batch.branch.clone()),
    ];
    if let Some(head) = &batch.head_commit {
        fields.push(("head", short(head).to_string()));
    }
    if let Some(outcome) = batch.outcome {
        fields.push(("outcome", outcome.as_str().to_string()));
    }
    if batch.dry_run {
        fields.push(("dry_run", "true".to_string()));
    }
    if let Some(note) = &batch.note {
        fields.push(("note", note.clone()));
    }
    Line {
        event: "batch",
        fields,
    }
}

fn handoff_line(handoff: &Handoff, before: Option<HandoffStatus>) -> Line {
    let mut fields = vec![
        ("id", handoff.id.to_string()),
        ("kind", handoff.kind.as_str().to_string()),
        ("head", handoff.head_branch().to_string()),
        ("commit", short(&handoff.sha).to_string()),
        ("status", handoff.status.as_str().to_string()),
        (
            "was",
            before.map_or_else(|| "-".to_string(), |status| status.as_str().to_string()),
        ),
    ];
    if let Some(number) = handoff.pr_number {
        fields.push(("pr", number.to_string()));
    }
    if let Some(url) = &handoff.pr_url {
        fields.push(("url", url.clone()));
    }
    if let Some(batch) = &handoff.batch_id {
        fields.push(("batch", batch.clone()));
    }
    Line {
        event: "handoff",
        fields,
    }
}
