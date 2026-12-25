//! `git land hook pre-push` — the push gate, called by the pre-push hook
//! script (see [`crate::handoff::hook`]) with git's two arguments and git's
//! ref lines on stdin. Owned by **plan 05**.
//!
//! Exit 0 lets the push through, anything else blocks it. The policy is in
//! [`crate::handoff::gate`].
//!
//! - In a repository git-land was never initialised in (no
//!   `<git-common-dir>/land/state.db`) the push is allowed and nothing is
//!   written: a hook that ends up shared between repositories must not
//!   affect the ones that do not use the tool.
//! - In a managed repository the command fails closed: whatever goes wrong
//!   while judging, the push is blocked and the reason is printed.
//! - It never writes. The database is opened read-only; state that needs a
//!   migration blocks the push and says how to migrate.
//! - No ref lines on stdin means git is pushing nothing; that is allowed.
//!   This is only sound when the command is the first reader of the
//!   hook's input, which the installed script guarantees.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::cli::{HookArgs, HookCommand};
use crate::context::Context;
use crate::error::{one_line, Error, Result};
use crate::exit;
use crate::handoff::gate::{self, GateReport};
use crate::state::db;

pub fn run(ctx: &Context, args: &HookArgs) -> Result<ExitCode> {
    match &args.hook {
        HookCommand::PrePush { remote, url } => {
            let mut stdin = String::new();
            let read = std::io::stdin()
                .read_to_string(&mut stdin)
                .map_err(|err| Error::io("cannot read the push description from git", err));
            let outcome =
                read.and_then(|_| pre_push(ctx, remote.as_deref(), url.as_deref(), &stdin));
            Ok(match outcome {
                Ok(report) if report.passes() => ExitCode::SUCCESS,
                Ok(report) => {
                    eprint!("{}", refusal(&report));
                    ExitCode::from(exit::FAILED)
                }
                Err(err) => {
                    eprintln!(
                        "git-land: push blocked: the pre-push gate could not verify this push: {err}"
                    );
                    eprintln!(
                        "  Nothing was sent. `git land doctor` may show what is wrong; \
                         branches reach GitHub through `git land add`."
                    );
                    ExitCode::from(exit::FAILED)
                }
            })
        }
    }
}

fn pre_push(
    ctx: &Context,
    remote: Option<&str>,
    url: Option<&str>,
    stdin: &str,
) -> Result<GateReport> {
    let updates = gate::parse_updates(stdin)?;
    let remote = remote
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Error::other("git did not name the remote being pushed to"))?;
    let url = url.unwrap_or(remote);
    if updates.is_empty() {
        // Nothing is being sent, so there is nothing to judge.
        return Ok(GateReport {
            remote: remote.to_string(),
            allowed: Vec::new(),
            blocked: Vec::new(),
        });
    }
    let Some(db_path) = managed_database(ctx)? else {
        // git-land was never initialised in the repository being pushed
        // from: the hook is inert there, and nothing is created.
        return Ok(GateReport {
            remote: remote.to_string(),
            allowed: Vec::new(),
            blocked: Vec::new(),
        });
    };
    let conn = open_read_only(&db_path)?;
    gate::check_push(ctx, &conn, remote, url, &updates)
}

/// The state database of the repository this push comes from, or `None`
/// when that repository is not managed by git-land (it has no
/// `<git-common-dir>/land/state.db`).
///
/// The tool finds its repository from the working directory. A push can
/// name another one through `GIT_DIR`; if that one is managed, the records
/// consulted would be the wrong repository's, so refuse.
fn managed_database(ctx: &Context) -> Result<Option<PathBuf>> {
    let redirected = ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if !redirected {
        let path = ctx.state().db_path();
        return Ok(path.is_file().then_some(path));
    }
    let cwd = std::env::current_dir()
        .map_err(|err| Error::io("cannot read the current directory", err))?;
    let output = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(&cwd)
        .output()
        .map_err(|err| Error::io("cannot run git", err))?;
    let answer = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let pushed_from: Option<PathBuf> = (output.status.success() && !answer.is_empty())
        .then(|| cwd.join(answer).canonicalize().ok())
        .flatten();
    match pushed_from {
        Some(dir) if dir == ctx.repo.common_dir => {
            let path = ctx.state().db_path();
            Ok(path.is_file().then_some(path))
        }
        // Another repository, and not a managed one: not ours to judge.
        Some(dir) if !dir.join("land").join("state.db").is_file() => Ok(None),
        Some(dir) => Err(Error::other(format!(
            "this push comes from the repository at {} (set through GIT_DIR), but the working \
             directory belongs to {}",
            dir.display(),
            ctx.repo.common_dir.display()
        ))),
        None => Err(Error::other(format!(
            "cannot tell which repository this push comes from ({})",
            one_line(&String::from_utf8_lossy(&output.stderr))
        ))),
    }
}

/// Open the state database for reading only. The gate never creates,
/// migrates or repairs state: a database this binary cannot read as it is
/// blocks the push with the way out.
fn open_read_only(path: &Path) -> Result<Connection> {
    let state_error = |what: &str, err: rusqlite::Error| {
        Error::State(format!(
            "cannot {what} {}: {}",
            path.display(),
            one_line(&err.to_string())
        ))
    };
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| state_error("open", err))?;
    conn.busy_timeout(Duration::from_secs(30))
        .map_err(|err| state_error("open", err))?;
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(|err| state_error("read", err))?;
    let applied: HashSet<String> = if has_table {
        db::applied_migrations(&conn)?.into_iter().collect()
    } else {
        HashSet::new()
    };
    let pending = db::REGISTRY
        .iter()
        .flat_map(|set| set.iter())
        .filter(|(id, _)| !applied.contains(*id))
        .count();
    if pending > 0 {
        return Err(Error::State(format!(
            "the state in {} is older than this git-land ({pending} update(s) pending) and the \
             hook never changes it; run `git land init` once, then push again",
            path.display()
        )));
    }
    Ok(conn)
}

/// The message for a blocked push: what, why, and what to do instead.
fn refusal(report: &GateReport) -> String {
    let mut text = format!(
        "git-land: push to `{}` blocked by the pre-push gate. Nothing was sent.\n",
        report.remote
    );
    for blocked in &report.blocked {
        let update = &blocked.update;
        let what = if update.is_delete() {
            "delete".to_string()
        } else {
            update.local_sha.chars().take(7).collect()
        };
        text.push_str(&format!(
            "  {} ({what}): {}\n",
            update.remote_ref, blocked.reason
        ));
    }
    if !report.allowed.is_empty() {
        text.push_str(&format!(
            "  ({} other ref(s) in this push would have been allowed; git sends all or nothing.)\n",
            report.allowed.len()
        ));
    }
    text.push_str(
        "Branches reach GitHub through git land: `git land add <branch>` queues a branch; it is \
         checked locally and sent in a batch, or as its own PR when it cannot be judged locally.\n",
    );
    text
}
