//! Everything a command needs: where the repository is, the effective
//! config and the clock.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::clock::Clock;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::repo::Repo;
use crate::state::{StateDir, StateLock, DEFAULT_LOCK_TIMEOUT};

#[derive(Debug, Clone)]
pub struct Context {
    /// Worktree root, common git dir and state dir.
    pub repo: Repo,
    /// Defaults, then `.git-land.toml`, then the local override.
    pub config: Config,
    /// The only source of time. See [`crate::clock`].
    pub clock: Clock,
}

impl Context {
    /// Context for the current directory with the clock from the environment.
    pub fn from_env() -> Result<Context> {
        let cwd = std::env::current_dir()
            .map_err(|err| Error::io("cannot read the current directory", err))?;
        Context::discover(&cwd, Clock::from_env()?)
    }

    /// Context for the repository containing `cwd`. Reads the config but
    /// creates nothing on disk.
    pub fn discover(cwd: &Path, clock: Clock) -> Result<Context> {
        let repo = Repo::discover(cwd)?;
        let config = Config::load(&repo.worktree_root, &repo.state_dir)?;
        Ok(Context {
            repo,
            config,
            clock,
        })
    }

    /// git in the root of the worktree the tool was started in.
    pub fn git(&self) -> Git {
        Git::new(&self.repo.worktree_root)
    }

    /// git in another directory. In a scratch checkout (anything below
    /// [`StateDir::worktrees_dir`]) it is bound to that checkout and cannot
    /// reach the repository around it, see [`Git::scratch`].
    pub fn git_in(&self, dir: &Path) -> Git {
        let scratches = self.state().worktrees_dir();
        match dir.strip_prefix(&scratches).map(|rest| rest.iter().next()) {
            Ok(Some(name)) => Git::scratch(&scratches.join(name), &self.repo.common_dir).at(dir),
            _ => Git::new(dir),
        }
    }

    /// git in the shared git directory: works whatever is checked out, and
    /// also when the worktree the tool was started in has been removed.
    pub fn shared_git(&self) -> Git {
        Git::new(&self.repo.common_dir)
    }

    /// The state directory `<common-dir>/land`. Call
    /// [`StateDir::ensure`] before writing into it.
    pub fn state(&self) -> StateDir {
        StateDir::new(&self.repo.state_dir)
    }

    /// Create the state directory if needed, open `state.db` and apply
    /// pending migrations.
    pub fn open_db(&self) -> Result<Connection> {
        self.state().open_db()
    }

    /// Take the exclusive writer lock with the default timeout. Released
    /// when the returned guard is dropped.
    pub fn lock(&self) -> Result<StateLock> {
        self.state().lock(DEFAULT_LOCK_TIMEOUT)
    }

    /// The `act` program to run: `act.binary`, with a relative path that
    /// contains a directory resolved against the worktree root. A bare name
    /// is looked up on PATH.
    pub fn act_binary(&self) -> PathBuf {
        resolve_binary(&self.repo.worktree_root, &self.config.act.binary)
    }

    /// The `gh` program to run, resolved like [`Context::act_binary`].
    pub fn gh_binary(&self) -> PathBuf {
        resolve_binary(&self.repo.worktree_root, &self.config.handoff.gh_binary)
    }
}

fn resolve_binary(root: &Path, configured: &str) -> PathBuf {
    let path = Path::new(configured);
    if path.is_relative() && path.components().count() > 1 {
        root.join(path)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_resolution() {
        let root = Path::new("/repo root");
        assert_eq!(resolve_binary(root, "act"), PathBuf::from("act"));
        assert_eq!(resolve_binary(root, "/opt/act"), PathBuf::from("/opt/act"));
        assert_eq!(
            resolve_binary(root, "tests/standins/act"),
            PathBuf::from("/repo root/tests/standins/act")
        );
        assert_eq!(
            resolve_binary(root, "./act"),
            PathBuf::from("/repo root/./act")
        );
    }
}
