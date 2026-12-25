//! Wrapper around the `git` command line. The tool never links a git
//! library, so its view of the repository is exactly what the user and the
//! agents see.
//!
//! A [`Git`] value is bound to a working directory. Variables that would
//! redirect git to another repository (`GIT_DIR`, `GIT_WORK_TREE`, ...) are
//! removed for every call, because the tool is also started from hooks,
//! where git sets them, and then runs git in other worktrees.
//!
//! # Scratch checkouts
//!
//! git looks for a repository upwards, so a command started in a scratch
//! checkout whose `.git` is gone or half gone would find whatever
//! repository is around it (once, when the checkouts were kept inside the
//! user's git directory: **the user's own**) and work on that. A runner
//! made with [`Git::scratch`] cannot: it names the repository (`GIT_DIR`,
//! `GIT_WORK_TREE`), so git searches for nothing and fails when it is not
//! there, and it sets `GIT_CEILING_DIRECTORIES` for the processes git
//! starts itself without the first two (in a submodule, for example).
//! [`crate::Context::git_in`] uses it for every directory below the
//! scratch directory.
//!
//! Such commands also pass the [`gate`], which a process that is about to
//! delete its scratch checkouts closes first.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::one_line;

/// Seconds a git command that talks to a remote may take.
pub const ENV_NETWORK_TIMEOUT: &str = "GIT_LAND_NETWORK_TIMEOUT_SECONDS";
const DEFAULT_NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

/// Variables that bind a git process to a repository other than the one
/// found from its working directory.
const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("`git` was not found on PATH")]
    NotFound,

    #[error("cannot run git in {}: {source}", cwd.display())]
    Spawn {
        cwd: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// git ran and exited non-zero. `stderr` holds the full text; the
    /// message shows its first line.
    #[error("`git {command}` failed ({}){}", exit_text(*.code), detail(.stderr))]
    Failed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },

    /// A command that talks to a remote did not end in time and was
    /// stopped.
    #[error("`git {command}` did not finish within {seconds}s and was stopped")]
    TimedOut { command: String, seconds: u64 },

    #[error("branch `{0}` does not exist")]
    BranchNotFound(String),

    #[error("revision `{0}` does not exist")]
    RevNotFound(String),

    #[error("unexpected output from `git {command}`: {detail}")]
    Parse { command: String, detail: String },
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit {code}"),
        None => "killed by a signal".to_string(),
    }
}

fn detail(stderr: &str) -> String {
    let line = one_line(stderr);
    if line.is_empty() {
        String::new()
    } else {
        format!(": {line}")
    }
}

/// What a finished git process left behind.
#[derive(Debug, Clone)]
pub struct GitOutput {
    /// Exit code, `None` when killed by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// A local branch and the commit it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// Short name, e.g. `agent/foo`.
    pub name: String,
    pub sha: String,
}

/// One entry of `git worktree list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    /// Commit checked out; `None` for a bare entry.
    pub head: Option<String>,
    /// Short branch name; `None` when detached or bare.
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

#[derive(Debug, Clone)]
pub struct Git {
    cwd: PathBuf,
    env: Vec<(OsString, OsString)>,
    /// Works in a scratch checkout: every command passes the [`gate`].
    scratch: bool,
}

/// Lets commands into scratch checkouts, until the process is about to
/// delete them.
///
/// The background runner removes its scratch checkouts when it is stopped,
/// while its threads may be in the middle of creating or merging in one.
/// It closes the gate first: a thread that wants to work in a scratch
/// checkout from then on, or comes back from such a command, never goes
/// on (the process is about to exit under it), and [`gate::drained`] says
/// when nobody is inside any more.
pub mod gate {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static CLOSED: AtomicBool = AtomicBool::new(false);
    static INSIDE: AtomicUsize = AtomicUsize::new(0);

    /// Held while something works in a scratch checkout.
    #[derive(Debug)]
    pub struct Pass(());

    impl Drop for Pass {
        fn drop(&mut self) {
            INSIDE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Go in. Never returns once the gate is closed.
    pub fn enter() -> Pass {
        INSIDE.fetch_add(1, Ordering::SeqCst);
        let pass = Pass(());
        if is_closed() {
            drop(pass);
            hold_if_closed();
            unreachable!("a closed gate stays closed");
        }
        pass
    }

    pub fn is_closed() -> bool {
        CLOSED.load(Ordering::SeqCst)
    }

    /// Never returns once the gate is closed.
    pub fn hold_if_closed() {
        while is_closed() {
            std::thread::park();
        }
    }

    /// Let nobody in any more. For good: only for a process that ends.
    pub fn close() {
        CLOSED.store(true, Ordering::SeqCst);
    }

    /// Wait until everybody is out; false when that takes longer than
    /// `wait`.
    pub fn drained(wait: Duration) -> bool {
        let begun = Instant::now();
        while INSIDE.load(Ordering::SeqCst) > 0 {
            if begun.elapsed() >= wait {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

impl Git {
    /// A git runner whose commands execute in `cwd`.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Git {
            cwd: cwd.into(),
            env: Vec::new(),
            scratch: false,
        }
    }

    /// A git runner for the scratch checkout at `root` that can never
    /// reach another repository; see the module documentation.
    /// `common_dir` is the user's, for the LFS objects that are there.
    pub fn scratch(root: &Path, common_dir: &Path) -> Self {
        let mut git = Git::new(root)
            .env("GIT_DIR", root.join(".git"))
            .env("GIT_WORK_TREE", root)
            // Never the user's default (reftable): what reads the checkout
            // inside a job knows only this format.
            .env("GIT_DEFAULT_REF_FORMAT", "files");
        if let Some(parent) = root.parent() {
            git = git.env("GIT_CEILING_DIRECTORIES", parent);
        }
        // The Git LFS objects that are on this machine, whoever fetched
        // them. In the environment and not in the checkout's config: that
        // goes into the job's container, where the path means nothing.
        let lfs = common_dir.join("lfs");
        if lfs.is_dir() {
            let count = std::env::var("GIT_CONFIG_COUNT")
                .ok()
                .and_then(|text| text.parse::<u32>().ok())
                .unwrap_or(0);
            git = git
                .env("GIT_CONFIG_COUNT", (count + 1).to_string())
                .env(format!("GIT_CONFIG_KEY_{count}"), "lfs.storage")
                .env(format!("GIT_CONFIG_VALUE_{count}"), lfs);
        }
        git.scratch = true;
        git
    }

    /// Add an environment variable for every command of this runner.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// A prepared `git` command (cwd, environment, C locale) without
    /// arguments, for callers that need to stream or pipe.
    pub fn command(&self) -> Command {
        let mut command = Command::new("git");
        command.current_dir(&self.cwd);
        for name in REPO_ENV {
            command.env_remove(name);
        }
        // Stable, parseable messages whatever the user's locale is.
        command.env("LC_ALL", "C");
        command.env("GIT_TERMINAL_PROMPT", "0");
        for (key, value) in &self.env {
            command.env(key, value);
        }
        command
    }

    /// Run git and return whatever happened, without judging the exit code.
    pub fn run_unchecked<I, S>(&self, args: I) -> Result<GitOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let pass = self.scratch.then(gate::enter);
        let output = self.command().args(args).stdin(Stdio::null()).output();
        drop(pass);
        if self.scratch {
            // Whatever this command said about a checkout that is being
            // deleted must not be acted on.
            gate::hold_if_closed();
        }
        let output = output.map_err(|source| self.spawn_error(source))?;
        Ok(GitOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn spawn_error(&self, source: std::io::Error) -> GitError {
        // A missing cwd also reports NotFound, so tell them apart.
        if source.kind() == std::io::ErrorKind::NotFound && self.cwd.is_dir() {
            GitError::NotFound
        } else {
            GitError::Spawn {
                cwd: self.cwd.clone(),
                source,
            }
        }
    }

    /// [`Git::run_unchecked`] for a command that talks to a remote
    /// (`fetch`, `push`, `ls-remote`): after
    /// [`ENV_NETWORK_TIMEOUT`] seconds (default 300) git and everything it
    /// started (`ssh`, a credential helper) is stopped and the answer is
    /// [`GitError::TimedOut`]. A connection that died while the laptop
    /// slept would otherwise be waited for without end.
    pub fn run_network_unchecked<I, S>(&self, args: I) -> Result<GitOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let limit = std::env::var(ENV_NETWORK_TIMEOUT)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .map_or(DEFAULT_NETWORK_TIMEOUT, Duration::from_secs);
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        let mut child = self
            .command()
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| self.spawn_error(source))?;
        let stdout = Drain::start(child.stdout.take());
        let stderr = Drain::start(child.stderr.take());
        let begun = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if begun.elapsed() < limit => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    stop_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GitError::TimedOut {
                        command: display_args(&args),
                        seconds: limit.as_secs(),
                    });
                }
                Err(source) => return Err(self.spawn_error(source)),
            }
        };
        Ok(GitOutput {
            code: status.code(),
            stdout: stdout.text(),
            stderr: stderr.text(),
        })
    }

    /// [`Git::run`] with the time limit of [`Git::run_network_unchecked`].
    pub fn run_network<I, S>(&self, args: I) -> Result<String, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        checked(&args, self.run_network_unchecked(&args)?)
    }

    /// Run git; a non-zero exit is an error. Returns stdout without the
    /// trailing newline.
    pub fn run<I, S>(&self, args: I) -> Result<String, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect();
        checked(&args, self.run_unchecked(&args)?)
    }

    /// `git --version`, e.g. `git version 2.50.1`.
    pub fn version(&self) -> Result<String, GitError> {
        self.run(["--version"])
    }

    /// Resolve any revision expression to an object id.
    pub fn rev_parse(&self, rev: &str) -> Result<String, GitError> {
        let output =
            self.run_unchecked(["rev-parse", "--verify", "--quiet", "--end-of-options", rev])?;
        let sha = output.stdout.trim();
        if output.success() && !sha.is_empty() {
            Ok(sha.to_string())
        } else {
            Err(GitError::RevNotFound(rev.to_string()))
        }
    }

    /// The commit a local branch points at. Only local branches count:
    /// tags and remote branches of the same name are not considered.
    pub fn resolve_branch(&self, branch: &str) -> Result<String, GitError> {
        self.rev_parse(&format!("refs/heads/{branch}^{{commit}}"))
            .map_err(|_| GitError::BranchNotFound(branch.to_string()))
    }

    /// The tree id of a commit.
    pub fn tree_of(&self, commit: &str) -> Result<String, GitError> {
        self.rev_parse(&format!("{commit}^{{tree}}"))
    }

    /// The same runner (same environment and binding) in another directory.
    pub fn at(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = cwd.into();
        self
    }

    /// Bring the Git LFS objects of `commit` from `remote` into this
    /// repository's own store. False when that did not work.
    pub fn fetch_lfs(&self, remote: &str, commit: &str) -> bool {
        self.run_network_unchecked(["lfs", "fetch", remote, commit])
            .is_ok_and(|output| output.success())
    }

    /// The branch checked out in this runner's directory, `None` when HEAD
    /// is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        let args = ["symbolic-ref", "--quiet", "--short", "HEAD"];
        let output = self.run_unchecked(args)?;
        match output.code {
            Some(0) => Ok(Some(output.stdout.trim().to_string())),
            // Exit 1 with --quiet: HEAD is not a symbolic ref.
            Some(1) => Ok(None),
            code => Err(GitError::Failed {
                command: args.join(" "),
                code,
                stderr: output.stderr,
            }),
        }
    }

    /// Local branches matching any of the glob patterns (`agent/*`), sorted
    /// by name. `*` does not cross a `/`. No patterns means no branches.
    pub fn list_branches<S: AsRef<str>>(&self, patterns: &[S]) -> Result<Vec<Branch>, GitError> {
        if patterns.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec![
            "for-each-ref".to_string(),
            "--sort=refname".to_string(),
            "--format=%(objectname) %(refname)".to_string(),
        ];
        args.extend(
            patterns
                .iter()
                .map(|pattern| format!("refs/heads/{}", pattern.as_ref())),
        );
        let stdout = self.run(&args)?;
        let mut branches = Vec::new();
        for line in stdout.lines() {
            let parsed = line.split_once(' ').and_then(|(sha, refname)| {
                Some(Branch {
                    name: refname.strip_prefix("refs/heads/")?.to_string(),
                    sha: sha.to_string(),
                })
            });
            match parsed {
                Some(branch) => branches.push(branch),
                None => {
                    return Err(GitError::Parse {
                        command: "for-each-ref".to_string(),
                        detail: line.to_string(),
                    })
                }
            }
        }
        Ok(branches)
    }

    /// `git worktree add --detach <path> <commit>`.
    pub fn worktree_add_detached(&self, path: &Path, commit: &str) -> Result<(), GitError> {
        self.run([
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            path.as_os_str(),
            OsStr::new(commit),
        ])
        .map(|_| ())
    }

    /// `git worktree remove [--force] <path>`.
    pub fn worktree_remove(&self, path: &Path, force: bool) -> Result<(), GitError> {
        let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
        if force {
            args.push(OsStr::new("--force"));
        }
        args.push(path.as_os_str());
        self.run(args).map(|_| ())
    }

    /// `git worktree prune`: forget worktrees whose directory is gone.
    pub fn worktree_prune(&self) -> Result<(), GitError> {
        self.run(["worktree", "prune"]).map(|_| ())
    }

    /// All worktrees of the repository, the main one first.
    pub fn worktree_list(&self) -> Result<Vec<WorktreeInfo>, GitError> {
        let stdout = self.run(["worktree", "list", "--porcelain", "-z"])?;
        Ok(parse_worktree_list(&stdout))
    }
}

/// Stdout without the trailing newline, or the failure as an error.
fn checked(args: &[OsString], output: GitOutput) -> Result<String, GitError> {
    if output.success() {
        let mut stdout = output.stdout;
        while stdout.ends_with('\n') || stdout.ends_with('\r') {
            stdout.pop();
        }
        Ok(stdout)
    } else {
        Err(GitError::Failed {
            command: display_args(args),
            code: output.code,
            stderr: output.stderr,
        })
    }
}

/// Reads a pipe on a thread of its own.
struct Drain {
    bytes: Arc<Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Drain {
    fn start(pipe: Option<impl std::io::Read + Send + 'static>) -> Drain {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let reader = pipe.map(|mut pipe| {
            let bytes = Arc::clone(&bytes);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                while let Ok(count) = pipe.read(&mut chunk) {
                    if count == 0 {
                        break;
                    }
                    bytes
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .extend_from_slice(&chunk[..count]);
                }
            })
        });
        Drain { bytes, reader }
    }

    /// What was read. git has ended; something it left running may still
    /// hold the pipe open, so the end of it is not waited for long.
    fn text(self) -> String {
        let begun = Instant::now();
        while let Some(reader) = &self.reader {
            if reader.is_finished() || begun.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let bytes = self
            .bytes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Stop the process `root` and everything it started: SIGTERM, then
/// SIGKILL for what is left a second later. (Not by process group: the
/// background runner takes a child with a group of its own for an `act`.)
fn stop_tree(root: u32) {
    let run = |program: &str, args: &[String]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default()
    };
    let table: Vec<(u32, u32)> = run("ps", &["-axo".to_string(), "pid=,ppid=".to_string()])
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .collect();
    let mut tree = vec![root];
    let mut at = 0;
    while at < tree.len() {
        for (pid, parent) in &table {
            if *parent == tree[at] && !tree.contains(pid) {
                tree.push(*pid);
            }
        }
        at += 1;
    }
    for (signal, pause) in [("-TERM", 1000), ("-KILL", 0)] {
        let mut args = vec![signal.to_string()];
        args.extend(tree.iter().map(u32::to_string));
        run("/bin/kill", &args);
        std::thread::sleep(Duration::from_millis(pause));
    }
}

fn display_args(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse `git worktree list --porcelain -z`: NUL-terminated attributes, an
/// empty attribute ends a record.
fn parse_worktree_list(text: &str) -> Vec<WorktreeInfo> {
    let mut worktrees = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for field in text.split('\0') {
        if field.is_empty() {
            worktrees.extend(current.take());
            continue;
        }
        let (key, value) = field.split_once(' ').unwrap_or((field, ""));
        if key == "worktree" {
            worktrees.extend(current.take());
            current = Some(WorktreeInfo {
                path: PathBuf::from(value),
                head: None,
                branch: None,
                detached: false,
                bare: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        match key {
            "HEAD" => entry.head = Some(value.to_string()),
            "branch" => {
                entry.branch = Some(
                    value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(value)
                        .to_string(),
                )
            }
            "detached" => entry.detached = true,
            "bare" => entry.bare = true,
            "locked" => entry.locked = true,
            "prunable" => entry.prunable = true,
            _ => {}
        }
    }
    worktrees.extend(current);
    worktrees
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_worktree_list() {
        let text = "worktree /a/main repo\0HEAD 1111\0branch refs/heads/develop\0\0\
                    worktree /a/scratch\0HEAD 2222\0detached\0locked reason\0\0\
                    worktree /a/gone\0HEAD 3333\0branch refs/heads/agent/x\0prunable gitdir file points to non-existent location\0\0";
        let list = parse_worktree_list(text);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, PathBuf::from("/a/main repo"));
        assert_eq!(list[0].branch.as_deref(), Some("develop"));
        assert_eq!(list[0].head.as_deref(), Some("1111"));
        assert!(list[1].detached && list[1].locked && list[1].branch.is_none());
        assert!(list[2].prunable);
        assert_eq!(list[2].branch.as_deref(), Some("agent/x"));
    }

    #[test]
    fn failure_message_is_one_line() {
        let err = GitError::Failed {
            command: "merge x".to_string(),
            code: Some(1),
            stderr: "\nfatal: first\nhint: second\n".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "`git merge x` failed (exit 1): fatal: first"
        );
    }
}
