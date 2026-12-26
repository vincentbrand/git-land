//! The result store: verdicts of real `act` runs, keyed by everything
//! that changes the answer.
//!
//! # The key
//!
//! The commit's **tree** (so a combination merged twice, or a commit with
//! the same content, is not run again), plus what is outside the tree:
//! the `act` version, the event, the target branch and the repository
//! name of the event payload, the runner image map, the names and content
//! hashes of the secret and variable files, the token, `pull` and
//! `if_skipped` settings, the user's actrc, the version of the classifier
//! and the **local image id** of every image a job can run in: the runner
//! images and the `container:`, `services:` and `docker://` images the
//! workflow files of the tree name. The workflow files are part of the
//! tree; their tree id is in the key as well.
//!
//! When an image id cannot be determined (Docker does not answer, or the
//! image name is an expression) there is **no key**: nothing is looked up
//! and nothing is stored. An image Docker does not have is `absent` in
//! the key; a job cannot have run in it, and once it is pulled the key is
//! another one. The key under which a result is stored is computed after
//! the run, so an image the run pulled is in it with its id.
//!
//! # Limit: the result belongs to the tree, not the commit
//!
//! Two commits with the same tree share one result. A job whose outcome
//! depends on commit history or metadata (commit-message lint, DCO,
//! `git describe`, a diff against the base, anything reading
//! `pull_request.head.sha` or `base.sha`) is therefore **not run again**
//! for a merge commit or a rebased commit with the same content. A
//! repository with such jobs sets `[act] cache = false`: then nothing is
//! looked up or stored at all.
//!
//! # What is stored
//!
//! Only results in which every job's reason is deterministic
//! ([`super::reason::reason_is_deterministic`]). A timeout or a Docker
//! hiccup is never stored. The skip list and drift demotion (plan 06) are
//! **not** part of the key: they are applied to a result after it is read
//! from the cache, so a job that was demoted after its green was stored
//! does not come back green.
//!
//! # Contradicting runs
//!
//! A fresh run (`no_cache`, or after the entry was dropped) can disagree
//! with what is on record for the same key: a job red there and green
//! now, or the other way round. Nothing outside the key changed, so the
//! job is flaky, and last-writer-wins would let one lucky run turn a tree
//! with a red on record into a cached green. Instead ([`record`]):
//!
//! - the stored entry is deleted and the key is remembered as flaky, with
//!   the jobs that flipped, for good;
//! - no result is ever stored for a flaky key again: every check of that
//!   tree really runs;
//! - the fresh result is returned as it is (it is a real run), and each
//!   flipped job that is green in it carries the reason `flaky: ...`, so
//!   the green is not silent.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;
use serde_json::json;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::state::db::Migration;

use super::{classify, plan, reason, workflow, CheckResult, Verdict};

/// Bump when the engine's logic changes what a stored result would be.
pub const ENGINE_VERSION: u32 = 6;

pub const MIGRATIONS: &[Migration] = &[
    (
        "engine-001-results",
        "CREATE TABLE engine_results (
         key        TEXT PRIMARY KEY,
         tree       TEXT NOT NULL,
         result     TEXT NOT NULL,
         created_at INTEGER NOT NULL
     ) WITHOUT ROWID;",
    ),
    (
        "engine-002-flaky",
        "CREATE TABLE engine_flaky (
         key      TEXT PRIMARY KEY,
         tree     TEXT NOT NULL,
         jobs     TEXT NOT NULL,
         noted_at INTEGER NOT NULL
     ) WITHOUT ROWID;",
    ),
];

/// FNV-1a; only to notice an edit of the rule file that forgot to bump
/// its version. Not what keeps two keys apart: the key is stored whole.
fn fnv64(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn file_identity(ctx: &Context, configured: &str) -> Result<serde_json::Value> {
    let Some(path) = plan::configured_path(ctx, configured) else {
        return Ok(serde_json::Value::Null);
    };
    // The content matters (a changed variable changes the answer) but must
    // not be stored: git's object hash of the file stands in for it.
    let hash = ctx
        .git()
        .run([
            std::ffi::OsStr::new("hash-object"),
            std::ffi::OsStr::new("--no-filters"),
            std::ffi::OsStr::new("--"),
            path.as_os_str(),
        ])
        .unwrap_or_else(|_| "unreadable".to_string());
    Ok(json!({"path": path, "hash": hash}))
}

/// An image Docker does not have.
const ABSENT: &str = "absent";

/// Run a `docker` query, giving up after a while.
fn docker(args: &[&str]) -> Option<std::process::Output> {
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < Duration::from_secs(20) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    child.wait_with_output().ok()
}

/// The workflow files of `tree`, as text.
fn workflow_texts(ctx: &Context, git: &Git, tree: &str) -> Vec<String> {
    let dir = ctx.config.act.workflows.trim_end_matches('/');
    let Ok(names) = git.run(["ls-tree", "--name-only", &format!("{tree}:{dir}")]) else {
        return Vec::new();
    };
    names
        .lines()
        .filter(|name| name.ends_with(".yml") || name.ends_with(".yaml"))
        .filter_map(|name| {
            git.run(["cat-file", "-p", &format!("{tree}:{dir}/{name}")])
                .ok()
        })
        .collect()
}

/// The local image id behind every image a job of `tree` can run in:
/// the runner images of the effective platform map and the `container:`,
/// `services:` and `docker://` images of the workflow files. `None` when
/// one of them cannot be determined.
fn image_ids(ctx: &Context, git: &Git, tree: &str) -> Option<BTreeMap<String, String>> {
    let mut platforms = BTreeMap::new();
    let _ = plan::parse_actrc(&plan::user_actrc_text().unwrap_or_default(), &mut platforms);
    if let Ok(repo_actrc) = git.run(["cat-file", "-p", &format!("{tree}:.actrc")]) {
        let _ = plan::parse_actrc(&repo_actrc, &mut platforms);
    }
    let mut names: BTreeSet<String> = platforms
        .into_values()
        .chain(ctx.config.act.platforms.values().cloned())
        .collect();
    for text in workflow_texts(ctx, git, tree) {
        names.extend(workflow::images(&text));
    }
    let mut images = BTreeMap::new();
    for name in names {
        // Which image an expression names is not known here.
        if name.contains("${{") {
            return None;
        }
        let output = docker(&["image", "inspect", "--format", "{{.Id}}", &name])?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !id.is_empty() {
            images.insert(name, id);
        } else if String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("no such image")
        {
            images.insert(name, ABSENT.to_string());
        } else {
            // The daemon does not answer, or says something else.
            return None;
        }
    }
    Some(images)
}

/// The cache key for checking `tree` with `act_version` under the current
/// config and machine settings. `git` works in the checkout that is
/// tested: the tree of a merge that was made there exists nowhere else.
/// `None` when there cannot be one (see the
/// module documentation) or `act.cache` is off.
pub fn key(ctx: &Context, git: &Git, tree: &str, act_version: &str) -> Result<Option<String>> {
    let act = &ctx.config.act;
    if !act.cache {
        return Ok(None);
    }
    // Without the workflow files nobody knows which images are used.
    let Ok(workflows) = git.rev_parse(&format!("{tree}:{}", act.workflows.trim_end_matches('/')))
    else {
        return Ok(None);
    };
    let Some(images) = image_ids(ctx, git, tree) else {
        return Ok(None);
    };
    Ok(Some(
        json!({
            "engine": ENGINE_VERSION,
            "rules": [classify::rules_version(), fnv64(classify::RULES_JSON)],
            "tree": tree,
            "workflows": workflows,
            "act": act_version,
            "event": act.event,
            "base_ref": ctx.config.target.branch,
            "repository": plan::repository_slug(ctx),
            "workflows_dir": act.workflows,
            "platforms": act.platforms,
            "pull": act.pull,
            "pass_github_token": act.pass_github_token,
            "if_skipped": act.if_skipped.as_str(),
            "not_local": act.not_local,
            "secrets_file": file_identity(ctx, &act.secrets_file)?,
            "vars_file": file_identity(ctx, &act.vars_file)?,
            "user_actrc": plan::user_actrc_text()?,
            "images": images,
        })
        .to_string(),
    ))
}

/// Do a key taken before a run and one taken after it describe the same
/// inputs? They may differ in one way: an image that was absent is there
/// now, because the run pulled it.
pub fn same_inputs(before: &str, after: &str) -> bool {
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let (Some(mut before), Some(after)) = (parse(before), parse(after)) else {
        return false;
    };
    if let (Some(old), Some(new)) = (
        before.get_mut("images").and_then(|v| v.as_object_mut()),
        after.get("images").and_then(|v| v.as_object()),
    ) {
        for (name, id) in old.iter_mut().filter(|(_, id)| *id == ABSENT) {
            if let Some(now) = new.get(name) {
                *id = now.clone();
            }
        }
    }
    before == after
}

/// The stored result for `key`, marked as cached.
pub fn lookup(ctx: &Context, key: &str) -> Result<Option<CheckResult>> {
    if !ctx.state().db_path().is_file() {
        return Ok(None);
    }
    let db = ctx.open_db()?;
    let stored: Option<String> = db
        .query_row(
            "SELECT result FROM engine_results WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    // A row this version cannot read is as good as no row.
    Ok(stored
        .and_then(|text| serde_json::from_str::<CheckResult>(&text).ok())
        .map(|mut result| {
            result.cached = true;
            result
        }))
}

/// Put the result of a fresh run on record under `key`, or refuse to:
/// see "Contradicting runs" in the module documentation. `storable` says
/// whether the result may be kept at all (every reason deterministic).
/// Jobs that are green now but were red before get the `flaky` reason.
pub fn record(ctx: &Context, key: &str, result: &mut CheckResult, storable: bool) -> Result<()> {
    let db = ctx.open_db()?;
    let stored: Option<CheckResult> = db
        .query_row(
            "SELECT result FROM engine_results WHERE key = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|text| serde_json::from_str(&text).ok());
    let known: Option<String> = db
        .query_row(
            "SELECT jobs FROM engine_flaky WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let was_flaky = known.is_some();
    let mut flaky: BTreeSet<String> = known
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    for old in stored.iter().flat_map(|stored| &stored.jobs) {
        let flipped = result.jobs.iter().any(|new| {
            new.job_id == old.job_id
                && matches!(
                    (old.verdict, new.verdict),
                    (Verdict::Red, Verdict::Green) | (Verdict::Green, Verdict::Red)
                )
        });
        if flipped {
            flaky.insert(old.job_id.clone());
        }
    }
    if flaky.is_empty() && !was_flaky {
        if storable {
            let text = serde_json::to_string(result)
                .map_err(|err| Error::other(format!("cannot store the check result: {err}")))?;
            db.execute(
                "INSERT INTO engine_results (key, tree, result, created_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (key) DO UPDATE SET result = excluded.result, created_at = excluded.created_at",
                rusqlite::params![key, result.tree, text, ctx.clock.now()],
            )?;
        }
        return Ok(());
    }
    db.execute("DELETE FROM engine_results WHERE key = ?1", [key])?;
    let jobs = serde_json::to_string(&flaky)
        .map_err(|err| Error::other(format!("cannot store the flaky jobs: {err}")))?;
    db.execute(
        "INSERT INTO engine_flaky (key, tree, jobs, noted_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (key) DO UPDATE SET jobs = excluded.jobs",
        rusqlite::params![key, result.tree, jobs, ctx.clock.now()],
    )?;
    for job in &mut result.jobs {
        if job.verdict == Verdict::Green && flaky.contains(&job.job_id) {
            job.reason = Some(reason::format(
                reason::FLAKY,
                "an earlier run of this tree was red here; this result is not kept and the next check runs again",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::same_inputs;

    #[test]
    fn only_a_pulled_image_may_change_during_a_run() {
        let key = |id: &str, hash: &str| {
            serde_json::json!({"images": {"node:22": id}, "secrets_file": hash}).to_string()
        };
        assert!(same_inputs(&key("sha256:1", "a"), &key("sha256:1", "a")));
        assert!(same_inputs(&key("absent", "a"), &key("sha256:1", "a")));
        assert!(!same_inputs(&key("sha256:1", "a"), &key("sha256:2", "a")));
        assert!(!same_inputs(&key("sha256:1", "a"), &key("absent", "a")));
        assert!(!same_inputs(&key("absent", "a"), &key("sha256:1", "b")));
        assert!(!same_inputs("not json", "not json"));
    }
}
