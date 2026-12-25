//! Finding the repository from wherever the tool is started.
//!
//! State lives under the *common* git directory, which every worktree of a
//! repository shares, so the main checkout and all linked worktrees see the
//! same queue.

use std::path::{Path, PathBuf};

use crate::error::{one_line, Error, Result};
use crate::git::{Git, GitError};

/// Directory under the common git directory that holds all tool state.
pub const STATE_DIR_NAME: &str = "land";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// Top of the worktree the tool was started in (absolute, canonical).
    pub worktree_root: PathBuf,
    /// `git rev-parse --git-common-dir` (absolute, canonical). The same for
    /// every worktree of the repository.
    pub common_dir: PathBuf,
    /// `<common_dir>/land`.
    pub state_dir: PathBuf,
}

impl Repo {
    /// Discover the repository that contains `cwd`.
    pub fn discover(cwd: &Path) -> Result<Repo> {
        let git = Git::new(cwd);
        let top = git
            .run(["rev-parse", "--show-toplevel"])
            .map_err(|err| match err {
                GitError::Failed { stderr, .. } => {
                    let reason = one_line(&stderr);
                    let reason = reason.strip_prefix("fatal: ").unwrap_or(&reason);
                    Error::NotARepo(format!("{} ({reason})", cwd.display()))
                }
                other => Error::Git(other),
            })?;
        if top.is_empty() {
            return Err(Error::NotARepo(format!(
                "{} (no work tree here)",
                cwd.display()
            )));
        }
        let common = git.run(["rev-parse", "--git-common-dir"])?;

        let worktree_root = canonical(Path::new(&top))?;
        // Relative answers are relative to the directory git ran in.
        let common_dir = canonical(&cwd.join(common))?;
        let state_dir = common_dir.join(STATE_DIR_NAME);
        Ok(Repo {
            worktree_root,
            common_dir,
            state_dir,
        })
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|err| Error::path("resolve", path, err))
}
