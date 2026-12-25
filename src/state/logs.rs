//! Keeps `<state-dir>/logs/` from growing without bound: every `act` run
//! leaves its complete output there, one file per run.
//!
//! [`prune`] deletes the check logs older than [`KEEP_DAYS`], and the
//! oldest ones beyond [`KEEP_BYTES`], except those somebody is still
//! pointed to: the logs of the queue's entries and of the batches that are
//! not over. It also deletes what killed runs left behind (temporary
//! output, event files, artifact directories). The runner's own log
//! rotates by itself and is not touched.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use rusqlite::Connection;

use crate::batch::BatchState;
use crate::context::Context;
use crate::error::Result;
use crate::state::db::{meta_get, meta_set};

/// Check logs are kept this long.
pub const KEEP_DAYS: u64 = 14;

/// The check logs together may take this much, whatever their age.
pub const KEEP_BYTES: u64 = 1024 * 1024 * 1024;

/// Leftovers of a run are deleted after a day: longer than any run takes.
const LEFTOVERS_AFTER: Duration = Duration::from_secs(24 * 3600);

/// `meta` key: when [`prune_daily`] last did its work, unix seconds.
const PRUNED_KEY: &str = "logs.pruned_at";

/// [`prune`], at most once a day. Returns how many files were deleted.
pub fn prune_daily(ctx: &Context, conn: &Connection) -> Result<usize> {
    let now = ctx.clock.now();
    let last = meta_get(conn, PRUNED_KEY)?.and_then(|text| text.parse::<i64>().ok());
    if last.is_some_and(|last| (0..24 * 3600).contains(&(now - last))) {
        return Ok(0);
    }
    meta_set(conn, PRUNED_KEY, &now.to_string())?;
    prune(ctx, conn, KEEP_BYTES)
}

/// See the module documentation. Ages are compared with the file system's
/// clock, which is the one that dated the files.
pub fn prune(ctx: &Context, conn: &Connection, keep_bytes: u64) -> Result<usize> {
    let state = ctx.state();
    let now = SystemTime::now();
    let age = |modified: SystemTime| now.duration_since(modified).unwrap_or_default();
    let needed = needed(conn)?;
    let mut deleted = 0;

    // (modified, size, path), newest first.
    let mut logs: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for (path, meta) in files(state.logs_dir()) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if !name.starts_with("check-") {
            continue;
        }
        if name.ends_with(".tmp") {
            if age(modified) > LEFTOVERS_AFTER && std::fs::remove_file(&path).is_ok() {
                deleted += 1;
            }
        } else if name.ends_with(".log") {
            logs.push((modified, meta.len(), path));
        }
    }
    logs.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
    let mut total = 0u64;
    for (modified, size, path) in logs {
        total = total.saturating_add(size);
        let too_old = age(modified) > Duration::from_secs(KEEP_DAYS * 24 * 3600);
        let too_much = total > keep_bytes && age(modified) > LEFTOVERS_AFTER;
        if !(too_old || too_much) || needed.contains(&path.to_string_lossy().into_owned()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            deleted += 1;
        }
    }

    let act = state.root().join("act").join("artifacts");
    for (path, meta) in files(state.root().join("events"))
        .into_iter()
        .chain(files(act))
    {
        if !meta.modified().is_ok_and(|at| age(at) > LEFTOVERS_AFTER) {
            continue;
        }
        let removed = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        deleted += usize::from(removed.is_ok());
    }
    Ok(deleted)
}

/// The logs `status` still points people to.
fn needed(conn: &Connection) -> Result<BTreeSet<String>> {
    let live: Vec<String> = BatchState::ALL
        .into_iter()
        .filter(|state| *state == BatchState::Assembling || state.owns_members())
        .map(|state| format!("'{}'", state.as_str()))
        .collect();
    let live = live.join(", ");
    let mut statement = conn.prepare(&format!(
        "SELECT log_path FROM queue_entries WHERE log_path IS NOT NULL
         UNION
         SELECT c.log_path FROM batch_checks c JOIN batches b ON b.id = c.batch_id
         WHERE c.log_path IS NOT NULL AND b.state IN ({live})"
    ))?;
    let paths = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?;
    Ok(paths)
}

fn files(dir: PathBuf) -> Vec<(PathBuf, std::fs::Metadata)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?)))
        .collect()
}
