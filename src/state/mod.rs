//! The state directory `<git-common-dir>/land/`, shared by every worktree:
//!
//! - `state.db` — queue, verdicts, batches, learning data (SQLite, see [`db`])
//! - `logs/` — full `act` output per check
//! - `worktrees` — scratch checkouts (plan 03): a link to a directory in the
//!   user's cache, see [`StateDir::worktrees_dir`]
//! - `lock` — one writer at a time
//! - `config.local.toml` — optional machine-local config override
//!
//! The writer lock is an advisory file lock on `lock`. It works across
//! processes, is released when the guard is dropped and also when the
//! process dies, so a crash never leaves a stale lock behind.

pub mod db;
pub mod logs;

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::config::LOCAL_FILE_NAME;
use crate::error::{Error, Result};

/// How long [`crate::Context::lock`] waits for another writer.
pub const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

const LOCK_POLL: Duration = Duration::from_millis(20);

/// The user's cache directory for git-land.
pub fn cache_dir() -> PathBuf {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    set("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            let home = PathBuf::from(set("HOME")?);
            Some(if cfg!(target_os = "macos") {
                home.join("Library/Caches")
            } else {
                home.join(".cache")
            })
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("git-land")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        StateDir { root: root.into() }
    }

    /// `<git-common-dir>/land`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("state.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Where the scratch checkouts are: `<cache>/git-land/worktrees/<id>`,
    /// which `<state>/worktrees` links to.
    ///
    /// Not inside the git directory: jobs run at the path of the checkout,
    /// and there are tools that treat everything below a `.git` as private
    /// (Vite's server refuses to read it, so the tests of a Nuxt or
    /// SvelteKit project fail).
    ///
    /// The id belongs to the place of this state directory. A link that
    /// came along when the repository was copied or moved has another one
    /// and does not count: the checkouts there are somebody else's.
    pub fn worktrees_dir(&self) -> PathBuf {
        let link = self.root.join("worktrees");
        match std::fs::read_link(&link) {
            Ok(target) if target.file_name() == Some(self.place_id().as_ref()) => target,
            Ok(_) => self.cache_place(),
            Err(_) => link,
        }
    }

    /// A name for the place of this state directory.
    fn place_id(&self) -> String {
        let root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let hash = root
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        format!("{hash:016x}")
    }

    fn cache_place(&self) -> PathBuf {
        cache_dir().join("worktrees").join(self.place_id())
    }

    /// Create the directory of the scratch checkouts and the link to it.
    /// A real directory of an older version is used until it is empty.
    fn ensure_worktrees(&self) -> Result<()> {
        let link = self.root.join("worktrees");
        let current = self.worktrees_dir();
        if current != link && std::fs::read_link(&link).is_ok_and(|target| target == current) {
            return std::fs::create_dir_all(&current)
                .map_err(|err| Error::path("create", &current, err));
        }
        match std::fs::symlink_metadata(&link) {
            Ok(meta) if meta.is_dir() => {
                if std::fs::remove_dir(&link).is_err() {
                    return Ok(());
                }
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&link);
            }
            Err(_) => {}
        }
        let place = self.cache_place();
        std::fs::create_dir_all(&place).map_err(|err| Error::path("create", &place, err))?;
        // Without links in it: Docker and git report the real path.
        let place = place
            .canonicalize()
            .map_err(|err| Error::path("resolve", &place, err))?;
        match std::os::unix::fs::symlink(&place, &link) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => {
                Err(Error::path("create", &link, err))
            }
            _ => Ok(()),
        }
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("lock")
    }

    pub fn local_config_path(&self) -> PathBuf {
        self.root.join(LOCAL_FILE_NAME)
    }

    /// True once the directory has been created (by `init` or any command
    /// that writes state).
    pub fn exists(&self) -> bool {
        self.root.is_dir()
    }

    /// Create the directory, `logs/`, `worktrees/` and the `lock` file.
    /// Safe to call any number of times and from several processes at once.
    pub fn ensure(&self) -> Result<()> {
        self.repository_exists()?;
        for dir in [self.root.clone(), self.logs_dir()] {
            std::fs::create_dir_all(&dir).map_err(|err| Error::path("create", &dir, err))?;
        }
        self.ensure_worktrees()?;
        self.open_lock_file().map(|_| ())
    }

    /// Create everything if needed, open `state.db` and apply pending
    /// migrations.
    pub fn open_db(&self) -> Result<Connection> {
        self.ensure()?;
        db::open(&self.db_path())
    }

    /// Take the exclusive writer lock, waiting up to `timeout` for another
    /// process to release it. Hold the guard for the whole read-modify-write
    /// and keep that short: checks themselves must not run under the lock.
    pub fn lock(&self, timeout: Duration) -> Result<StateLock> {
        let file = self.open_lock_file()?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(StateLock { file }),
                Err(TryLockError::WouldBlock) => {
                    if started.elapsed() >= timeout {
                        return Err(Error::State(format!(
                            "another git-land process holds the lock {} (waited {:.1}s)",
                            self.lock_path().display(),
                            timeout.as_secs_f64()
                        )));
                    }
                    std::thread::sleep(LOCK_POLL);
                }
                Err(TryLockError::Error(err)) => {
                    return Err(Error::path("lock", &self.lock_path(), err))
                }
            }
        }
    }

    /// Take the writer lock only if it is free right now.
    pub fn try_lock(&self) -> Result<Option<StateLock>> {
        let file = self.open_lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(StateLock { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(Error::path("lock", &self.lock_path(), err)),
        }
    }

    /// The state directory is made in a repository, never the other way
    /// round: when the repository was moved or deleted under a running
    /// process, nothing of it is built again in the old place.
    fn repository_exists(&self) -> Result<()> {
        match self.root.parent() {
            Some(parent) if !parent.is_dir() => Err(Error::State(format!(
                "the repository {} is gone",
                parent.display()
            ))),
            _ => Ok(()),
        }
    }

    fn open_lock_file(&self) -> Result<File> {
        self.repository_exists()?;
        std::fs::create_dir_all(&self.root)
            .map_err(|err| Error::path("create", &self.root, err))?;
        let path = self.lock_path();
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|err| Error::path("open", &path, err))
    }
}

/// Guard for the exclusive writer lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct StateLock {
    file: File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // Closing the file releases the lock as well; this makes it explicit.
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (tempfile::TempDir, StateDir) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("common dir")).unwrap();
        let state = StateDir::new(tmp.path().join("common dir").join("land"));
        (tmp, state)
    }

    #[test]
    fn nothing_is_built_where_the_repository_is_gone() {
        let (tmp, state) = state();
        std::fs::remove_dir(tmp.path().join("common dir")).unwrap();
        let err = state.ensure().unwrap_err().to_string();
        assert!(err.contains("is gone"), "{err}");
        assert!(state.open_db().is_err() && state.try_lock().is_err());
        assert!(!tmp.path().join("common dir").exists());
    }

    #[test]
    fn ensure_creates_the_layout_and_is_idempotent() {
        let (_tmp, state) = state();
        assert!(!state.exists());
        state.ensure().unwrap();
        state.ensure().unwrap();
        assert!(state.logs_dir().is_dir());
        assert!(state.worktrees_dir().is_dir());
        assert!(state.lock_path().is_file());
        let _db = state.open_db().unwrap();
        assert!(state.db_path().is_file());
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let (_tmp, state) = state();
        let guard = state.lock(Duration::from_secs(1)).unwrap();
        assert!(state.try_lock().unwrap().is_none());
        let err = state
            .lock(Duration::from_millis(60))
            .unwrap_err()
            .to_string();
        assert!(err.contains("holds the lock"), "{err}");
        assert_eq!(err.lines().count(), 1);
        drop(guard);
        assert!(state.try_lock().unwrap().is_some());
    }

    #[test]
    fn lock_waits_for_the_other_holder() {
        let (_tmp, state) = state();
        let guard = state.lock(Duration::from_secs(1)).unwrap();
        let other = state.clone();
        let waiter = std::thread::spawn(move || other.lock(Duration::from_secs(10)).map(|_| ()));
        std::thread::sleep(Duration::from_millis(100));
        drop(guard);
        waiter.join().unwrap().unwrap();
    }

    #[test]
    fn lock_serialises_a_read_modify_write() {
        let (_tmp, state) = state();
        state.ensure().unwrap();
        let counter = state.root().join("counter");
        std::fs::write(&counter, "0").unwrap();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let state = state.clone();
                let counter = counter.clone();
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        let _guard = state.lock(Duration::from_secs(30)).unwrap();
                        let n: u32 = std::fs::read_to_string(&counter).unwrap().parse().unwrap();
                        std::fs::write(&counter, (n + 1).to_string()).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(std::fs::read_to_string(&counter).unwrap(), "40");
    }
}
