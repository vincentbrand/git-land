//! The decision of the pre-push gate.
//!
//! git calls the hook with the remote's name and URL as arguments and one
//! line per ref on stdin: `<local ref> <local sha> <remote ref> <remote
//! sha>`. [`check_push`] judges every line; if a single one is not allowed
//! the whole push is blocked (git has no way to let part of a push pass).
//!
//! # Policy
//!
//! **Pushes to the target remote** (`target.remote`, recognised by name or
//! by URL, so `git push <url>` and a second remote with the same URL are
//! the target remote too):
//!
//! - A branch update passes only if a handoff is recorded for the same
//!   remote ref at exactly the pushed commit and that handoff is still
//!   open for pushing (`recorded`, `pushed`, `pr_open`). The *local* name
//!   is irrelevant: `HEAD:refs/heads/land/batch-1` is judged by the commit
//!   it sends and the ref it writes.
//! - The target branch itself (`develop`) is never pushed, recorded or not.
//! - Deleting a ref is blocked. Branches the tool pushed are deleted on
//!   GitHub (`gh pr merge --delete-branch`), not with `git push`.
//! - A tag passes only if it is new on the remote and its commit is
//!   already there (reachable from one of the remote's branches as last
//!   fetched). Tagging a release of landed code works; a tag cannot carry
//!   unchecked commits to GitHub. Moving or deleting a tag is blocked.
//! - Any other ref (`refs/notes/*`, `refs/pull/*`, ...) is blocked.
//!
//! **Pushes to any other remote** are blocked as well, because a second
//! remote is often another road to the same GitHub repository. A remote
//! that really is something else (a backup, a personal mirror) is exempted
//! with `git config --add land.allowRemote <name>`; pushes to it are not
//! gated at all. The target remote cannot be exempted.
//!
//! Every error (unreadable state, a line that does not parse) blocks the
//! push; the caller turns `Err` into a refusal.

use rusqlite::Connection;

use crate::context::Context;
use crate::error::{Error, Result};
use crate::git::Git;

use super::records::{find_handoff, handoffs_for_ref, is_full_sha};

/// git config key (multi-valued) naming remotes the gate leaves alone.
pub const ALLOW_REMOTE_KEY: &str = "land.allowRemote";

/// One line of the hook's stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    /// What was named locally (`refs/heads/x`, `HEAD`, `(delete)`, ...).
    pub local_ref: String,
    /// Commit (or tag object) being sent; all zeros for a delete.
    pub local_sha: String,
    /// The ref written on the remote.
    pub remote_ref: String,
    /// What the remote ref is at now; all zeros when it does not exist.
    pub remote_sha: String,
}

impl RefUpdate {
    pub fn is_delete(&self) -> bool {
        is_zero(&self.local_sha)
    }

    /// The remote ref without `refs/heads/` or `refs/tags/`.
    pub fn short_name(&self) -> &str {
        self.remote_ref
            .strip_prefix("refs/heads/")
            .or_else(|| self.remote_ref.strip_prefix("refs/tags/"))
            .unwrap_or(&self.remote_ref)
    }
}

fn is_zero(sha: &str) -> bool {
    sha.bytes().all(|b| b == b'0')
}

/// A ref update that is not allowed, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub update: RefUpdate,
    /// One line, for the person or agent who pushed.
    pub reason: String,
}

/// The outcome for a whole push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReport {
    /// The remote as the gate understood it: the target remote's name when
    /// the push goes there under another name or by URL.
    pub remote: String,
    pub allowed: Vec<RefUpdate>,
    pub blocked: Vec<Blocked>,
}

impl GateReport {
    /// True when every ref may be pushed (also when there is none).
    pub fn passes(&self) -> bool {
        self.blocked.is_empty()
    }
}

/// Parse the hook's stdin. A line that is not four fields with two object
/// ids is an error, never skipped.
pub fn parse_updates(stdin: &str) -> Result<Vec<RefUpdate>> {
    let mut updates = Vec::new();
    for line in stdin.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        // The local side is an expression and may hold spaces
        // (`main@{1 day ago}`); the other three fields cannot.
        let mut fields = line.rsplitn(4, ' ');
        let parsed = (|| {
            let remote_sha = fields.next()?;
            let remote_ref = fields.next()?;
            let local_sha = fields.next()?;
            let local_ref = fields.next()?;
            let ids_ok = [local_sha, remote_sha].iter().all(|sha| is_full_sha(sha));
            (ids_ok && !remote_ref.is_empty() && !local_ref.is_empty()).then(|| RefUpdate {
                local_ref: local_ref.to_string(),
                local_sha: local_sha.to_ascii_lowercase(),
                remote_ref: remote_ref.to_string(),
                remote_sha: remote_sha.to_ascii_lowercase(),
            })
        })();
        match parsed {
            Some(update) => updates.push(update),
            None => {
                return Err(Error::other(format!(
                    "cannot read the push description from git: {line:?}"
                )))
            }
        }
    }
    Ok(updates)
}

/// A remote URL reduced to `host/path` so the common spellings of one
/// repository compare equal: scheme, user, port-less `host:path` form,
/// trailing slash and `.git` do not matter. Local paths are made canonical
/// when they exist.
pub fn normal_url(url: &str) -> String {
    let url = url.trim();
    if let Some(path) = url.strip_prefix("file://") {
        return normal_path(path);
    }
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.to_string(),
        None => {
            // `user@host:path` (scp style), unless it is a local path.
            let scp = url
                .split_once(':')
                .filter(|(host, _)| !host.contains('/') && !host.is_empty());
            match scp {
                Some((host, path)) if !url.starts_with('/') && !url.starts_with('.') => {
                    format!("{host}/{}", path.trim_start_matches('/'))
                }
                _ => return normal_path(url),
            }
        }
    };
    let rest = rest.rsplit_once('@').map_or(rest.as_str(), |(_, r)| r);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{host}/{path}")
}

fn normal_path(path: &str) -> String {
    let real = std::path::Path::new(path)
        .canonicalize()
        .map(|real| real.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    let trimmed = real.trim_end_matches('/');
    trimmed.strip_suffix("/.git").unwrap_or(trimmed).to_string()
}

fn config_values(git: &Git, args: &[&str]) -> Vec<String> {
    // Exit 1 means "not set"; anything else that fails yields nothing,
    // which only ever makes the gate stricter.
    match git.run_unchecked(args) {
        Ok(output) if output.success() => output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Is a push to `remote` / `url` a push to the target remote?
fn is_target(git: &Git, target: &str, remote: &str, url: &str) -> bool {
    if remote == target {
        return true;
    }
    let mut urls = config_values(git, &["remote", "get-url", "--all", target]);
    urls.extend(config_values(
        git,
        &["remote", "get-url", "--push", "--all", target],
    ));
    let pushed = [normal_url(url), normal_url(remote)];
    urls.iter()
        .map(|known| normal_url(known))
        .any(|known| pushed.contains(&known))
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn judge_branch(
    conn: &Connection,
    target: &str,
    target_branch: &str,
    update: &RefUpdate,
) -> Result<Option<String>> {
    let name = update.short_name();
    if name == target_branch {
        return Ok(Some(format!(
            "`{name}` is the target branch; changes reach it through a PR, never by a push"
        )));
    }
    if update.is_delete() {
        return Ok(Some(
            "deleting a branch on the remote is not allowed from here; \
             branches of merged PRs are removed on GitHub"
                .to_string(),
        ));
    }
    if let Some(handoff) = find_handoff(conn, target, &update.remote_ref, &update.local_sha)? {
        return Ok(if handoff.status.allows_push() {
            None
        } else {
            Some(format!(
                "the handoff of this commit is over (status: {}); \
                 run `git land add {name}` to hand it off again",
                handoff.status
            ))
        });
    }
    let other = handoffs_for_ref(conn, target, &update.remote_ref)?
        .into_iter()
        .find(|handoff| handoff.status.allows_push());
    Ok(Some(match other {
        Some(handoff) => format!(
            "a handoff is recorded for commit {}, but this push sends {}: the branch moved \
             after it was checked; run `git land add {name}` again",
            short(&handoff.sha),
            short(&update.local_sha)
        ),
        None => format!(
            "no handoff is recorded for this branch; run `git land add {name}` and let \
             git land check and send it"
        ),
    }))
}

fn judge_tag(git: &Git, target: &str, update: &RefUpdate) -> Option<String> {
    if update.is_delete() {
        return Some("deleting a tag on the remote is not allowed from here".to_string());
    }
    if !is_zero(&update.remote_sha) {
        return Some(
            "the tag already exists on the remote; moving a tag is not allowed".to_string(),
        );
    }
    let unlanded = || {
        Some(format!(
            "the tagged commit is not on `{target}` yet (as last fetched); a tag can only \
             mark code that has already landed. `git fetch {target}` if it has"
        ))
    };
    let Ok(commit) = git.rev_parse(&format!("{}^{{commit}}", update.local_sha)) else {
        return Some("the tag does not point at a commit".to_string());
    };
    let pattern = format!("refs/remotes/{target}/");
    let contains = format!("--contains={commit}");
    match git.run([
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        contains.as_str(),
        pattern.as_str(),
    ]) {
        Ok(found) if !found.trim().is_empty() => None,
        _ => unlanded(),
    }
}

/// Judge a push. `remote` and `url` are the hook's two arguments,
/// `updates` its parsed stdin. Reads the handoff records through `conn`
/// and never writes.
pub fn check_push(
    ctx: &Context,
    conn: &Connection,
    remote: &str,
    url: &str,
    updates: &[RefUpdate],
) -> Result<GateReport> {
    let git = ctx.git();
    let target = ctx.config.target.remote.as_str();
    let target_branch = ctx.config.target.branch.as_str();

    if !is_target(&git, target, remote, url) {
        let exempt = config_values(&git, &["config", "--get-all", ALLOW_REMOTE_KEY]);
        let mut report = GateReport {
            remote: remote.to_string(),
            allowed: Vec::new(),
            blocked: Vec::new(),
        };
        if exempt.iter().any(|name| name == remote) {
            report.allowed = updates.to_vec();
        } else {
            let reason = format!(
                "`{remote}` is not the target remote `{target}`, and pushes to other remotes \
                 are blocked too; if it is not a road to GitHub, exempt it with \
                 `git config --add {ALLOW_REMOTE_KEY} {remote}`"
            );
            report.blocked = updates
                .iter()
                .map(|update| Blocked {
                    update: update.clone(),
                    reason: reason.clone(),
                })
                .collect();
        }
        return Ok(report);
    }

    let mut report = GateReport {
        remote: target.to_string(),
        allowed: Vec::new(),
        blocked: Vec::new(),
    };
    for update in updates {
        let verdict = if update.remote_ref.starts_with("refs/heads/") {
            judge_branch(conn, target, target_branch, update)?
        } else if update.remote_ref.starts_with("refs/tags/") {
            judge_tag(&git, target, update)
        } else {
            Some(
                "only branches handed off by git land and tags of landed commits can be pushed"
                    .to_string(),
            )
        };
        match verdict {
            None => report.allowed.push(update.clone()),
            Some(reason) => report.blocked.push(Blocked {
                update: update.clone(),
                reason,
            }),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const Z: &str = "0000000000000000000000000000000000000000";

    #[test]
    fn parses_git_lines() {
        let text = format!(
            "refs/heads/agent/x {A} refs/heads/agent/x {Z}\n\
             HEAD {A} refs/heads/land/batch-1 {A}\n\
             (delete) {Z} refs/heads/gone {A}\n\
             main@{{1 day ago}} {A} refs/heads/old {Z}\n\n"
        );
        let updates = parse_updates(&text).unwrap();
        assert_eq!(updates.len(), 4);
        assert_eq!(updates[0].short_name(), "agent/x");
        assert!(!updates[0].is_delete());
        assert_eq!(updates[1].local_ref, "HEAD");
        assert_eq!(updates[1].remote_ref, "refs/heads/land/batch-1");
        assert!(updates[2].is_delete());
        assert_eq!(updates[3].local_ref, "main@{1 day ago}");
        assert_eq!(parse_updates("").unwrap(), vec![]);
    }

    #[test]
    fn malformed_lines_are_errors() {
        for text in [
            "refs/heads/x abc refs/heads/x def\n".to_string(),
            format!("refs/heads/x {A} refs/heads/x\n"),
            format!("{A} refs/heads/x {A}\n"),
            "garbage\n".to_string(),
        ] {
            let err = parse_updates(&text).unwrap_err().to_string();
            assert_eq!(err.lines().count(), 1, "{err}");
        }
    }

    #[test]
    fn url_spellings_compare_equal() {
        let same = [
            "https://github.com/acme/widgets.git",
            "https://github.com/acme/widgets",
            "https://GitHub.com/acme/widgets/",
            "git@github.com:acme/widgets.git",
            "ssh://git@github.com/acme/widgets.git",
            "https://token@github.com/acme/widgets.git",
        ];
        for url in same {
            assert_eq!(normal_url(url), "github.com/acme/widgets", "{url}");
        }
        assert_ne!(
            normal_url("git@github.com:acme/other.git"),
            normal_url(same[0])
        );
        assert_eq!(normal_url("/srv/git/repo.git"), "/srv/git/repo.git");
        assert_eq!(normal_url("file:///srv/git/repo.git/"), "/srv/git/repo.git");
        assert_eq!(normal_url("../origin.git"), "../origin.git");
    }
}
