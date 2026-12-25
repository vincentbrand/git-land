//! Shared helper for every integration test: a throwaway git repository
//! plus a way to run the built `git-land` binary in it.
//!
//! Use it from a test file with
//!
//! ```ignore
//! mod common;
//! use common::TestRepo;
//! ```
//!
//! Guarantees:
//!
//! - Nothing reads or changes the user's git config: every spawned process
//!   gets `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1` and a
//!   throwaway `HOME`.
//! - Commits are deterministic: fixed author and committer, and dates that
//!   start at [`BASE_TIME`] and advance one minute per commit.
//! - Paths contain spaces on purpose (`main repo`, `work trees`), so code
//!   that mishandles them fails here and not at a user's desk.
//! - Nothing touches the network; `origin` is a bare repo in the temp dir.

#![allow(dead_code)]

use std::cell::Cell;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

/// Date of the first commit: 2026-01-01T00:00:00Z as unix seconds.
pub const BASE_TIME: i64 = 1_767_225_600;

/// The result of running a program to completion.
#[derive(Debug, Clone)]
pub struct Run {
    /// Exit code; -1 when killed by a signal.
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    fn from_output(output: Output) -> Run {
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    pub fn success(&self) -> bool {
        self.status == 0
    }

    /// Panic with full output unless the exit code is `expected`.
    #[track_caller]
    pub fn assert_status(&self, expected: i32) -> &Run {
        assert_eq!(
            self.status, expected,
            "unexpected exit code\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        );
        self
    }

    /// Panic with full output unless the program exited 0.
    #[track_caller]
    pub fn assert_success(&self) -> &Run {
        self.assert_status(0)
    }
}

/// A throwaway repository: main checkout on `develop` with one commit.
pub struct TestRepo {
    tmp: TempDir,
    root: PathBuf,
    path: PathBuf,
    commits: Cell<i64>,
}

impl TestRepo {
    /// A new repository with an initial commit (`README.md`) on `develop`.
    pub fn new() -> TestRepo {
        let tmp = tempfile::Builder::new()
            .prefix("git-land-test-")
            .tempdir()
            .expect("create temp dir");
        // Canonical, so paths compare equal to what the tool prints
        // (/var vs /private/var on macOS).
        let root = tmp.path().canonicalize().expect("canonicalize temp dir");
        let path = root.join("main repo");
        std::fs::create_dir_all(&path).expect("create repo dir");
        std::fs::create_dir_all(root.join("home")).expect("create home dir");
        let repo = TestRepo {
            tmp,
            root,
            path,
            commits: Cell::new(0),
        };
        repo.git(&["init", "--quiet", "--initial-branch=develop"]);
        repo.commit_file(&repo.path, "README.md", "# test repo\n", "initial commit");
        repo
    }

    // ---- paths -----------------------------------------------------------

    /// The main checkout (`<tmp>/main repo`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The temp directory that holds everything of this test.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The shared git directory (`<main checkout>/.git`).
    pub fn common_dir(&self) -> PathBuf {
        self.path.join(".git")
    }

    /// Where the tool keeps its state (`<common dir>/land`).
    pub fn state_dir(&self) -> PathBuf {
        self.common_dir().join("land")
    }

    /// Where scratch checkouts are made: what `<state dir>/worktrees` links
    /// to, once there is such a link.
    pub fn scratch_root(&self) -> PathBuf {
        let link = self.state_dir().join("worktrees");
        link.canonicalize().unwrap_or(link)
    }

    // ---- git -------------------------------------------------------------

    /// The environment every spawned process gets: isolated from the
    /// user's git config, deterministic identity.
    pub fn env(&self) -> Vec<(String, String)> {
        let home = self.root.join("home");
        // Scratch checkouts are made there; with a space, on purpose.
        let cache = self.root.join("cache dir");
        [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_AUTHOR_NAME", "Test Author"),
            ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
            ("GIT_COMMITTER_NAME", "Test Committer"),
            ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
            ("HOME", home.to_str().expect("utf-8 temp path")),
            ("XDG_CACHE_HOME", cache.to_str().expect("utf-8 temp path")),
            ("LC_ALL", "C"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    /// A `git` command in `dir` with the isolated environment and the
    /// current deterministic date. Add arguments and run it yourself.
    pub fn git_command(&self, dir: &Path) -> Command {
        let mut command = Command::new("git");
        command.current_dir(dir).stdin(Stdio::null());
        scrub(&mut command);
        command.envs(self.env());
        let date = format!("{} +0000", BASE_TIME + 60 * self.commits.get());
        command.env("GIT_AUTHOR_DATE", &date);
        command.env("GIT_COMMITTER_DATE", &date);
        command
    }

    /// Run git in `dir` without judging the result.
    pub fn try_git_in<S: AsRef<OsStr>>(&self, dir: &Path, args: &[S]) -> Run {
        let output = self
            .git_command(dir)
            .args(args)
            .output()
            .expect("git must be installed to run the tests");
        Run::from_output(output)
    }

    /// Run git in `dir`; panics if it fails. Returns trimmed stdout.
    #[track_caller]
    pub fn git_in<S: AsRef<OsStr>>(&self, dir: &Path, args: &[S]) -> String {
        let run = self.try_git_in(dir, args);
        let shown: Vec<_> = args
            .iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .collect();
        assert!(
            run.success(),
            "git {shown:?} failed in {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            dir.display(),
            run.stdout,
            run.stderr
        );
        run.stdout.trim_end().to_string()
    }

    /// Run git in the main checkout; panics if it fails.
    #[track_caller]
    pub fn git<S: AsRef<OsStr>>(&self, args: &[S]) -> String {
        self.git_in(&self.path, args)
    }

    /// The commit a revision resolves to (in the main checkout).
    #[track_caller]
    pub fn sha(&self, rev: &str) -> String {
        self.git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
    }

    /// Write files (paths relative to `dir`, parents created) without
    /// committing.
    pub fn write_files(&self, dir: &Path, files: &[(&str, &str)]) {
        for (name, content) in files {
            let file = dir.join(name);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(&file, content).expect("write file");
        }
    }

    /// Write `files` in the checkout at `dir`, stage them and commit on
    /// whatever is checked out there. Returns the new commit's SHA.
    #[track_caller]
    pub fn commit_files(&self, dir: &Path, files: &[(&str, &str)], message: &str) -> String {
        self.write_files(dir, files);
        for (name, _) in files {
            self.git_in(dir, &["add", "--", name]);
        }
        self.git_in(dir, &["commit", "--quiet", "-m", message]);
        self.commits.set(self.commits.get() + 1);
        self.git_in(dir, &["rev-parse", "HEAD"])
    }

    /// [`TestRepo::commit_files`] for one file.
    #[track_caller]
    pub fn commit_file(&self, dir: &Path, name: &str, content: &str, message: &str) -> String {
        self.commit_files(dir, &[(name, content)], message)
    }

    /// Create branch `name` from `develop` with one commit that writes
    /// `files`. The main checkout is left on the branch it was on, and no
    /// working tree is touched. Returns the commit's SHA.
    #[track_caller]
    pub fn branch(&self, name: &str, files: &[(&str, &str)]) -> String {
        self.branch_from(name, "develop", files)
    }

    /// Like [`TestRepo::branch`], starting from `base` (any revision). If
    /// the branch already exists, the commit is added on top of it.
    #[track_caller]
    pub fn branch_from(&self, name: &str, base: &str, files: &[(&str, &str)]) -> String {
        // Built in a temporary detached worktree, so the main checkout and
        // any agent worktree stay exactly as they are.
        let scratch = self
            .root
            .join("scratch")
            .join(self.commits.get().to_string());
        let full = format!("refs/heads/{name}");
        let exists = self
            .try_git_in(&self.path, &["rev-parse", "--verify", "--quiet", &full])
            .success();
        let start = if exists { full.as_str() } else { base };
        self.git(&[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--quiet"),
            OsStr::new("--detach"),
            scratch.as_os_str(),
            OsStr::new(start),
        ]);
        let sha = self.commit_files(&scratch, files, &format!("change on {name}"));
        self.git(&["update-ref", &full, &sha]);
        self.git(&[
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--force"),
            scratch.as_os_str(),
        ]);
        sha
    }

    /// Add a linked worktree at `<tmp>/work trees/<dir_name>` with `branch`
    /// checked out; the branch is created from `develop` if it does not
    /// exist. Returns the worktree's path.
    #[track_caller]
    pub fn add_worktree(&self, dir_name: &str, branch: &str) -> PathBuf {
        let path = self.root.join("work trees").join(dir_name);
        let exists = self
            .try_git_in(
                &self.path,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .success();
        let mut args = vec![
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--quiet"),
        ];
        if exists {
            args.extend([path.as_os_str(), OsStr::new(branch)]);
        } else {
            args.extend([
                OsStr::new("-b"),
                OsStr::new(branch),
                path.as_os_str(),
                OsStr::new("develop"),
            ]);
        }
        self.git(&args);
        path
    }

    /// Create a local bare repository at `<tmp>/origin.git`, add it as
    /// remote `origin` and push `develop` to it (with upstream tracking).
    /// Local path only; nothing leaves the machine. Returns the bare
    /// repo's path.
    #[track_caller]
    pub fn add_origin(&self) -> PathBuf {
        let origin = self.root.join("origin.git");
        self.git_in(
            &self.root,
            &[
                OsStr::new("init"),
                OsStr::new("--quiet"),
                OsStr::new("--bare"),
                OsStr::new("--initial-branch=develop"),
                origin.as_os_str(),
            ],
        );
        self.git(&[
            OsStr::new("remote"),
            OsStr::new("add"),
            OsStr::new("origin"),
            origin.as_os_str(),
        ]);
        self.git(&["push", "--quiet", "--set-upstream", "origin", "develop"]);
        origin
    }

    /// The crate's own git wrapper for `dir`, with the isolated environment
    /// (for testing library code directly instead of through the binary).
    pub fn lib_git(&self, dir: &Path) -> git_land::git::Git {
        let mut git = git_land::git::Git::new(dir);
        for (key, value) in self.env() {
            git = git.env(key, value);
        }
        git
    }

    // ---- config ----------------------------------------------------------

    /// Write `.git-land.toml` in the main checkout (not committed).
    pub fn write_config(&self, toml: &str) {
        std::fs::write(self.path.join(".git-land.toml"), toml).expect("write config");
    }

    /// Write the local override `<state dir>/config.local.toml`.
    pub fn write_local_config(&self, toml: &str) {
        let dir = self.state_dir();
        std::fs::create_dir_all(&dir).expect("create state dir");
        std::fs::write(dir.join("config.local.toml"), toml).expect("write local config");
    }

    // ---- the binary --------------------------------------------------------

    /// A command for the built `git-land` binary in `dir`, with the
    /// isolated environment and no inherited `GIT_LAND_*` variables. Add
    /// arguments and environment, then run it yourself (for example to
    /// spawn several at once).
    pub fn land_command(&self, dir: &Path) -> Command {
        let mut command = Command::new(bin());
        command.current_dir(dir).stdin(Stdio::null());
        scrub(&mut command);
        command.envs(self.env());
        command
    }

    /// Run `git-land <args>` in `dir` with extra environment variables
    /// (for example `("GIT_LAND_NOW", "1767225600")` or a `PATH`).
    pub fn land_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Run {
        let output = self
            .land_command(dir)
            .args(args)
            .envs(env.iter().copied())
            .output()
            .expect("run git-land");
        Run::from_output(output)
    }

    /// Run `git-land <args>` in `dir`.
    pub fn land_in(&self, dir: &Path, args: &[&str]) -> Run {
        self.land_with(dir, args, &[])
    }

    /// Run `git-land <args>` in the main checkout.
    pub fn land(&self, args: &[&str]) -> Run {
        self.land_with(&self.path, args, &[])
    }

    /// Run `git-land <args>` in the main checkout with the clock pinned to
    /// `now` (unix seconds).
    pub fn land_at(&self, now: i64, args: &[&str]) -> Run {
        self.land_with(&self.path, args, &[("GIT_LAND_NOW", &now.to_string())])
    }
}

impl Default for TestRepo {
    fn default() -> Self {
        TestRepo::new()
    }
}

/// Remove variables of the surrounding environment that would leak into a
/// test: an outer git (tests started from a hook) or an outer git-land.
fn scrub(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if (name.starts_with("GIT_") && name != "GIT_EXEC_PATH") || name == "XDG_CONFIG_HOME" {
            command.env_remove(&key);
        }
    }
}

/// Path of the built `git-land` binary.
pub fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_git-land"))
}

/// The scripted stand-in for `act` (plan 02): `tests/standins/act`.
/// Point `act.binary` at it.
pub fn act_standin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/standins/act")
}

/// The scripted stand-in for `gh` (plan 05): `tests/standins/gh`.
/// Point `handoff.gh_binary` at it.
pub fn gh_standin() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/standins/gh")
}

/// Absolute path of a program on the test process's PATH.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// A directory to use as the whole `PATH` of a `git-land` run: it holds a
/// `git` that forwards to the real one and nothing else, so tests decide
/// exactly which other tools (docker, act, gh) exist. Add fakes with
/// [`write_script`].
pub fn isolated_path_dir(dir: &Path) -> PathBuf {
    let git = find_on_path("git").expect("git must be installed to run the tests");
    let quoted = git.to_str().expect("utf-8 path").replace('\'', "'\\''");
    write_script(dir, "git", &format!("exec '{quoted}' \"$@\""));
    dir.to_path_buf()
}

/// Write an executable `#!/bin/sh` script `<dir>/<name>` and return its
/// path. For fake tools on a temporary PATH.
pub fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create script dir");
    let path = dir.join(name);
    write_executable(&path, format!("#!/bin/sh\n{body}\n").as_bytes());
    path
}

/// Write `content` to `path` and make it executable.
///
/// A child process does the writing. If this process held the file open for
/// writing, a process that another test thread spawns at that moment would
/// inherit the descriptor, and on Linux running the file would then fail
/// with "Text file busy".
pub fn write_executable(path: &Path, content: &[u8]) {
    use std::io::Write;
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("start sh to write an executable");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content)
        .expect("write executable");
    assert!(child.wait().unwrap().success(), "write {}", path.display());
}

/// A TOML basic string for `value`, quotes included; for building config
/// text from paths: `format!("[act]\nbinary = {}\n", toml_str(&path))`.
pub fn toml_str(value: impl AsRef<Path>) -> String {
    let text = value.as_ref().to_str().expect("utf-8 path").to_string();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}
