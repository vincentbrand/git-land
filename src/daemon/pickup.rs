//! Pickup: local branches matching `watch.branches` enter the queue once
//! they have been quiet for `watch.settle_seconds`.
//!
//! # Rules
//!
//! - Patterns are git ref globs under `refs/heads/` (`agent/*`). The
//!   target branch, `land/*` and the integration branches
//!   (`handoff.batch_branch_prefix`) are never picked up, whatever the
//!   patterns say.
//! - **Handled at this commit**: a branch whose queue entry is at the
//!   branch's commit is left alone, whatever the entry's state (`landed`,
//!   `regular` and `red` included). Nothing is checked twice.
//! - **Moved while in the queue** (`queued`, `checking`, `green`, `red`,
//!   `unknown`, `conflict`): the queue's own stale sweep re-queues it at
//!   the new commit (it runs with every check pass); pickup does not
//!   touch it. The settle time therefore applies to the first pickup of a
//!   commit series, not to every later move of a branch that is already
//!   queued.
//! - **New**, or moved after it was `landed` / `regular`: added once the
//!   tip has been the same commit for `watch.settle_seconds` (0: at
//!   once). The time a commit was first seen is kept in
//!   `<state-dir>/runner-seen.json`, so a restart does not start the wait
//!   again and does not shorten it either.
//! - **Nothing to land**: a branch whose tip is already contained in the
//!   target (a branch just created from `develop`, or one that was merged)
//!   is not picked up. It is looked at again when it or the target moves.
//! - **Removed by hand** (`git land remove`): the commit the branch is at
//!   is remembered in `<state-dir>/runner-dismissed.json` and not picked
//!   up again. The branch comes back when it moves to another commit or
//!   with an explicit `git land add`.
//! - **Deleted**: nothing to do here; the queue's stale sweep drops the
//!   entry.
//! - **Refused by the queue** (`InBatch`: the branch moved while its old
//!   commit is part of a batch in flight): tried again every iteration,
//!   logged once per commit.
//!
//! The add itself happens under the state lock with the branch resolved
//! again, exactly like `git land add`, so a branch that moved between the
//! listing and the add is not recorded at the old commit.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::batch;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::git::{Git, GitError};
use crate::queue::{short, AddOutcome, Entry, Queue};

/// File in the state directory that remembers when each candidate commit
/// was first seen.
pub const SEEN_FILE: &str = "runner-seen.json";

/// What the watcher remembers about one branch that is not handled yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenBranch {
    /// The tip the branch had when it was last looked at.
    pub sha: String,
    /// When that tip was first seen (unix seconds of the tool's clock).
    pub first_seen: i64,
    /// The target commit this tip was found to be contained in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contained_in: Option<String>,
    /// The refusal that was already logged for this tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// Branch → what is remembered. Persisted as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    #[serde(default)]
    pub branches: BTreeMap<String, SeenBranch>,
}

impl Seen {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(SEEN_FILE)
    }

    /// Read the file; a missing or unreadable file is an empty memory
    /// (the settle time simply starts again).
    pub fn load(state_dir: &Path) -> Seen {
        std::fs::read_to_string(Seen::path(state_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the file atomically (temporary file, then rename).
    pub fn save(&self, state_dir: &Path) -> Result<()> {
        let path = Seen::path(state_dir);
        let tmp = state_dir.join(format!("{SEEN_FILE}.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| Error::other(format!("cannot encode {SEEN_FILE}: {err}")))?;
        std::fs::write(&tmp, text).map_err(|err| Error::path("write", &tmp, err))?;
        std::fs::rename(&tmp, &path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            Error::path("write", &path, err)
        })
    }
}

/// File in the state directory that remembers what `git land remove` took
/// out of the queue: branch → the commit it was at.
pub const DISMISSED_FILE: &str = "runner-dismissed.json";

/// Branch → the commit at which a person removed it from the queue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dismissed {
    #[serde(default)]
    pub branches: BTreeMap<String, String>,
}

impl Dismissed {
    pub fn load(state_dir: &Path) -> Dismissed {
        std::fs::read_to_string(state_dir.join(DISMISSED_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, state_dir: &Path) -> Result<()> {
        let path = state_dir.join(DISMISSED_FILE);
        let tmp = state_dir.join(format!("{DISMISSED_FILE}.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(self)
            .map_err(|err| Error::other(format!("cannot encode {DISMISSED_FILE}: {err}")))?;
        std::fs::write(&tmp, text).map_err(|err| Error::path("write", &tmp, err))?;
        std::fs::rename(&tmp, &path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            Error::path("write", &path, err)
        })
    }
}

/// Remember that a person took `branch` out of the queue, so the watcher
/// does not put it back at the commit it is at now (`queued_commit`, the
/// commit of the removed entry, when the branch cannot be resolved). The
/// caller holds the state lock.
pub fn dismiss(ctx: &Context, branch: &str, queued_commit: &str) -> Result<()> {
    let git = ctx.git_in(&ctx.repo.common_dir);
    let commit = git
        .resolve_branch(branch)
        .unwrap_or_else(|_| queued_commit.to_string());
    let state = ctx.state();
    let mut dismissed = Dismissed::load(state.root());
    dismissed.branches.insert(branch.to_string(), commit);
    dismissed.save(state.root())
}

/// Drop the dismissals in `stale` (branch, commit as it was read), under
/// the state lock and against the file as it is then.
fn forget_dismissals(ctx: &Context, stale: &[(String, String)]) -> Result<()> {
    if stale.is_empty() {
        return Ok(());
    }
    let _lock = ctx.lock()?;
    let state = ctx.state();
    let mut dismissed = Dismissed::load(state.root());
    let before = dismissed.branches.len();
    for (branch, commit) in stale {
        if dismissed.branches.get(branch) == Some(commit) {
            dismissed.branches.remove(branch);
        }
    }
    if dismissed.branches.len() != before {
        dismissed.save(state.root())?;
    }
    Ok(())
}

/// One thing pickup did, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The branch entered the queue (or went back to `queued`) at `commit`.
    PickedUp {
        branch: String,
        commit: String,
        /// `added`, `updated` or `requeued`.
        how: &'static str,
    },
    /// The queue refused the branch for now; tried again later.
    Waiting {
        branch: String,
        commit: String,
        reason: String,
    },
}

/// True for branches that are never queued: the target and the tool's own
/// integration branches. The same rule as `git land add`.
pub fn is_special(ctx: &Context, branch: &str) -> bool {
    let prefix = &ctx.config.handoff.batch_branch_prefix;
    branch == ctx.config.target.branch
        || branch.starts_with("land/")
        || (!prefix.is_empty() && branch.starts_with(prefix.as_str()))
}

/// One pickup pass. `seen` is updated in memory; the caller saves it when
/// the result says it changed.
pub fn run(ctx: &Context, seen: &mut Seen) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    let patterns = &ctx.config.watch.branches;
    if patterns.is_empty() {
        seen.branches.clear();
        return Ok(events);
    }
    // In the shared git directory: independent of what is checked out
    // where the runner was started.
    let git = ctx.git_in(&ctx.repo.common_dir);
    let branches = git.list_branches(patterns)?;
    let queue = Queue::open(ctx)?;
    let entries: HashMap<String, Entry> = queue
        .list(None)?
        .into_iter()
        .map(|entry| (entry.branch.clone(), entry))
        .collect();
    let dismissed = Dismissed::load(ctx.state().root());
    // Dismissals that no longer apply: the branch is queued again, moved
    // or is gone.
    let mut stale: Vec<(String, String)> = Vec::new();
    for (name, commit) in &dismissed.branches {
        let listed = branches.iter().find(|branch| branch.name == *name);
        let over = match listed {
            Some(branch) => entries.contains_key(name) || branch.sha != *commit,
            // Not watched any more, or deleted?
            None => {
                entries.contains_key(name)
                    || matches!(git.resolve_branch(name), Err(GitError::BranchNotFound(_)))
            }
        };
        if over {
            stale.push((name.clone(), commit.clone()));
        }
    }
    let now = ctx.clock.now();
    let settle = i64::try_from(ctx.config.watch.settle_seconds).unwrap_or(i64::MAX);
    // Read at most once per pass, and only when a candidate needs it.
    let mut target: Option<Option<String>> = None;

    for branch in &branches {
        let name = branch.name.as_str();
        if is_special(ctx, name) {
            seen.branches.remove(name);
            continue;
        }
        match entries.get(name) {
            // Handled at this commit, or the stale sweep's business.
            Some(entry) if entry.commit == branch.sha || entry.state.follows_branch() => {
                seen.branches.remove(name);
                continue;
            }
            // Taken out by a person at this commit: left alone until it
            // moves or is added by hand.
            None if dismissed.branches.get(name) == Some(&branch.sha) => {
                seen.branches.remove(name);
                continue;
            }
            _ => {}
        }

        let memory = seen
            .branches
            .entry(name.to_string())
            .or_insert_with(|| SeenBranch::new(&branch.sha, now));
        if memory.sha != branch.sha {
            *memory = SeenBranch::new(&branch.sha, now);
        }
        // A clock that went backwards must not make the wait endless.
        if memory.first_seen > now {
            memory.first_seen = now;
        }
        if now - memory.first_seen < settle {
            continue;
        }

        let target_commit = match &target {
            Some(known) => known.clone(),
            None => {
                let found = batch::target_ref(ctx)?.map(|target| target.commit);
                target = Some(found.clone());
                found
            }
        };
        if let Some(target_commit) = &target_commit {
            if memory.contained_in.as_deref() == Some(target_commit.as_str()) {
                continue;
            }
            if is_ancestor(&git, &branch.sha, target_commit)? {
                memory.contained_in = Some(target_commit.clone());
                continue;
            }
            memory.contained_in = None;
        }

        let outcome = {
            let _lock = ctx.lock()?;
            let tip = match git.resolve_branch(name) {
                Ok(tip) => tip,
                Err(GitError::BranchNotFound(_)) => {
                    seen.branches.remove(name);
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            if tip != branch.sha {
                // Moved since the listing: the wait starts again.
                *memory = SeenBranch::new(&tip, now);
                continue;
            }
            queue.add(name, &tip)?
        };
        let how = match &outcome {
            AddOutcome::Added(_) => Some("added"),
            AddOutcome::Updated { .. } => Some("updated"),
            AddOutcome::Requeued { .. } => Some("requeued"),
            AddOutcome::Unchanged(_) => None,
            AddOutcome::InBatch(entry) => {
                let reason = format!(
                    "part of batch {} at {}, which is being handed off",
                    entry
                        .batch_id
                        .map_or_else(|| "?".to_string(), |id| id.to_string()),
                    short(&entry.commit)
                );
                if memory.refused.as_deref() != Some(reason.as_str()) {
                    memory.refused = Some(reason.clone());
                    events.push(Event::Waiting {
                        branch: name.to_string(),
                        commit: branch.sha.clone(),
                        reason,
                    });
                }
                continue;
            }
        };
        seen.branches.remove(name);
        if let Some(how) = how {
            events.push(Event::PickedUp {
                branch: name.to_string(),
                commit: branch.sha.clone(),
                how,
            });
        }
    }

    forget_dismissals(ctx, &stale)?;
    // Forget branches that are gone or no longer watched.
    seen.branches
        .retain(|name, _| branches.iter().any(|branch| branch.name == *name));
    Ok(events)
}

impl SeenBranch {
    fn new(sha: &str, now: i64) -> SeenBranch {
        SeenBranch {
            sha: sha.to_string(),
            first_seen: now,
            contained_in: None,
            refused: None,
        }
    }
}

/// True when `commit` is contained in `target`.
fn is_ancestor(git: &Git, commit: &str, target: &str) -> Result<bool> {
    let args = ["merge-base", "--is-ancestor", commit, target];
    let output = git.run_unchecked(args)?;
    match output.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        code => Err(GitError::Failed {
            command: args.join(" "),
            code,
            stderr: output.stderr,
        }
        .into()),
    }
}
