//! Shared by the worker and isolation tests: a context for a throwaway
//! repository and a scripted checker to pass to
//! `worker::run_pending_with`, so everything around the verdict engine
//! (claims, scratch worktrees, stale detection, recovery, locking) is
//! tested without `act` and without the engine.
//!
//! The scripted checker reads its scenario from the file `scenario` in the
//! checkout it is given, the way the stand-in for `act` keys on content:
//! `green` (also when the file is missing), `red`, `unknown`, `error`
//! (the check cannot run) or `panic`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;

use git_land::clock::Clock;
use git_land::engine::{CheckOptions, CheckResult, JobResult, Verdict};
use git_land::git::Git;
use git_land::queue::Queue;
use git_land::{Context, Error, Result};

use crate::common::TestRepo;

/// Library code run inside the test process starts git with the test
/// process's environment; keep the user's git config out of it, as
/// `TestRepo` does for the processes it spawns.
pub fn isolate_git_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_TERMINAL_PROMPT", "0");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_LAND_NOW"] {
            std::env::remove_var(name);
        }
    });
}

/// The tool's context for the main checkout of `repo`, real clock.
pub fn context(repo: &TestRepo) -> Context {
    context_in(repo.path())
}

pub fn context_in(dir: &Path) -> Context {
    isolate_git_env();
    Context::discover(dir, Clock::system()).expect("discover the test repository")
}

pub fn queue(ctx: &Context) -> Queue {
    Queue::open(ctx).expect("open the queue")
}

/// What the scripted checker saw on one call.
#[derive(Debug, Clone)]
pub struct Call {
    pub commit: String,
    pub workdir: PathBuf,
    /// `git rev-parse HEAD` in the workdir.
    pub head: String,
    /// True when HEAD is detached there.
    pub detached: bool,
    pub scenario: String,
}

type Hook = Box<dyn Fn(&Call) + Send + Sync>;

/// The scripted checker.
pub struct Fake {
    pub calls: Mutex<Vec<Call>>,
    running: AtomicUsize,
    max_running: AtomicUsize,
    delay: Duration,
    parallel: usize,
    hook: Option<Hook>,
}

impl Fake {
    pub fn new() -> Fake {
        Fake {
            calls: Mutex::new(Vec::new()),
            running: AtomicUsize::new(0),
            max_running: AtomicUsize::new(0),
            delay: Duration::ZERO,
            parallel: 0,
            hook: None,
        }
    }

    /// Every check takes this long.
    pub fn delay(mut self, delay: Duration) -> Fake {
        self.delay = delay;
        self
    }

    /// Every check waits (up to a minute) until `count` checks have been
    /// running at the same moment. Makes "the limit is used" a fact
    /// instead of a matter of timing.
    pub fn expect_parallel(mut self, count: usize) -> Fake {
        self.parallel = count;
        self
    }

    /// Run `hook` in the middle of every check (after the checkout was
    /// inspected, before the verdict is returned).
    pub fn hook(mut self, hook: impl Fn(&Call) + Send + Sync + 'static) -> Fake {
        self.hook = Some(Box::new(hook));
        self
    }

    /// The most checks that were ever running at the same moment.
    pub fn max_running(&self) -> usize {
        self.max_running.load(Ordering::SeqCst)
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// Commits checked, in call order.
    pub fn commits(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.commit).collect()
    }

    /// Same signature as `engine::check_commit`.
    pub fn check(
        &self,
        _ctx: &Context,
        workdir: &Path,
        commit: &str,
        _opts: &CheckOptions,
    ) -> Result<CheckResult> {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_running.fetch_max(now, Ordering::SeqCst);
        let result = self.check_inner(workdir, commit);
        self.running.fetch_sub(1, Ordering::SeqCst);
        result
    }

    fn check_inner(&self, workdir: &Path, commit: &str) -> Result<CheckResult> {
        let git = Git::new(workdir);
        let scenario = std::fs::read_to_string(workdir.join("scenario"))
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|_| "green".to_string());
        let call = Call {
            commit: commit.to_string(),
            workdir: workdir.to_path_buf(),
            head: git.rev_parse("HEAD")?,
            detached: git.current_branch()?.is_none(),
            scenario: scenario.clone(),
        };
        self.calls.lock().unwrap().push(call.clone());

        // What a real check leaves behind: build output, ignored or not.
        std::fs::create_dir_all(workdir.join("target dir")).unwrap();
        std::fs::write(workdir.join("target dir").join("out.bin"), "junk").unwrap();
        std::fs::write(workdir.join("README.md"), "changed by the check\n").unwrap();

        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let begun = std::time::Instant::now();
        while self.max_running() < self.parallel && begun.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(hook) = &self.hook {
            hook(&call);
        }

        let verdict = match scenario.as_str() {
            "green" => Verdict::Green,
            "red" => Verdict::Red,
            "unknown" => Verdict::Unknown,
            "error" => return Err(Error::other("docker is not running")),
            "panic" => panic!("scripted panic in the checker"),
            other => panic!("unknown scenario `{other}`"),
        };
        Ok(result(commit, &git.tree_of(commit)?, verdict))
    }
}

/// A check result as the engine would build it.
pub fn result(commit: &str, tree: &str, verdict: Verdict) -> CheckResult {
    let mut jobs = vec![JobResult {
        job_id: "ci.yml/lint".to_string(),
        name: "lint".to_string(),
        verdict: Verdict::Green,
        reason: None,
        failed_step: None,
        duration_ms: 5,
    }];
    match verdict {
        Verdict::Green => {}
        Verdict::Red => jobs.push(JobResult {
            job_id: "ci.yml/test".to_string(),
            name: "test".to_string(),
            verdict: Verdict::Red,
            reason: Some("exit code 1".to_string()),
            failed_step: Some("Run tests".to_string()),
            duration_ms: 7,
        }),
        Verdict::Unknown => jobs.push(JobResult {
            job_id: "ci.yml/mac".to_string(),
            name: "mac".to_string(),
            verdict: Verdict::Unknown,
            reason: Some("runner macos-latest is not available locally".to_string()),
            failed_step: None,
            duration_ms: 0,
        }),
    }
    CheckResult {
        commit: commit.to_string(),
        tree: tree.to_string(),
        verdict,
        jobs,
        log_path: PathBuf::from(format!("/logs/{commit}.log")),
        cached: false,
        duration_ms: 12,
    }
}

/// Paths of all worktrees git knows, sorted.
pub fn worktree_paths(repo: &TestRepo) -> Vec<String> {
    let mut paths: Vec<String> = repo
        .git(&["worktree", "list", "--porcelain"])
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(str::to_string)
        .collect();
    paths.sort();
    paths
}

/// Names in `<state>/worktrees/`, sorted.
pub fn scratch_dirs(repo: &TestRepo) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(repo.state_dir().join("worktrees")) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// Everything about the repository's refs: any branch created, moved or
/// deleted shows up as a difference.
pub fn all_refs(repo: &TestRepo) -> String {
    repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"])
}

/// Everything about the user's repository that the tool must leave alone
/// (outside its own state directory): refs, HEAD, config, hooks, the list
/// of worktrees and the names at the top of the git directory (a
/// `FETCH_HEAD` or `ORIG_HEAD` appearing would show here).
pub fn repo_fingerprint(repo: &TestRepo) -> Vec<String> {
    let git_dir = repo.common_dir();
    let names = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|name| name != "land" && !name.ends_with(".lock"))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names.join(",")
    };
    vec![
        all_refs(repo),
        repo.git(&["worktree", "list", "--porcelain"]),
        std::fs::read_to_string(git_dir.join("config")).unwrap(),
        std::fs::read_to_string(git_dir.join("HEAD")).unwrap(),
        names(&git_dir),
        names(&git_dir.join("hooks")),
        names(&git_dir.join("worktrees")),
        repo.git(&["stash", "list"]),
    ]
}
