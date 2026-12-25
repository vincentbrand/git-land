//! Shared by the plan-04 tests (`batch*.rs`, `bisect*.rs`, `triggers*.rs`):
//! a throwaway repository with a local bare `origin`, a way to put
//! branches into the pool with a stored verdict (exactly as the worker
//! would), and a scripted checker to pass to `batch::assemble_with`.
//!
//! The scripted checker decides from the **merged content** of the
//! checkout it is given (the tracked files), the way the stand-in for
//! `act` does with a rules file, so "green alone, red together" is a
//! property of the content and not of the order of calls.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::Duration;

use git_land::batch::{self, Assembly, Batch, Fired, Member, MemberOutcome, Request};
use git_land::clock::Clock;
use git_land::engine::{aggregate, CheckOptions, CheckResult, JobResult, Verdict};
use git_land::git::Git;
use git_land::queue::{Entry, Queue, State, WorkerId};
use git_land::{Context, Error, Result};

use crate::common::{TestRepo, BASE_TIME};

/// A moment well after every commit date of a test repository.
pub const T0: i64 = BASE_TIME + 1_000_000;

/// Library code run inside the test process starts git with the test
/// process's environment; keep the user's git config out of it.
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

/// All triggers off: tests that assemble by hand must not be surprised
/// by one.
pub const TRIGGERS_OFF: &str = "[batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\n";

pub struct Rig {
    pub repo: TestRepo,
    /// The bare repository behind `origin`; `None` without a remote.
    pub origin: Option<PathBuf>,
}

impl Rig {
    /// A repository with `origin` and the local config `config`.
    pub fn new(config: &str) -> Rig {
        isolate_git_env();
        let repo = TestRepo::new();
        let origin = repo.add_origin();
        repo.write_local_config(config);
        Rig {
            repo,
            origin: Some(origin),
        }
    }

    /// A repository without any remote.
    pub fn without_origin(config: &str) -> Rig {
        isolate_git_env();
        let repo = TestRepo::new();
        repo.write_local_config(config);
        Rig { repo, origin: None }
    }

    /// The tool's context for the main checkout with the clock at `now`.
    pub fn ctx(&self, now: i64) -> Context {
        ctx_at(self.repo.path(), now)
    }

    pub fn queue(&self, now: i64) -> Queue {
        Queue::open(&self.ctx(now)).expect("open the queue")
    }

    /// A branch from `develop` with one commit that adds `<file>` with
    /// one line.
    pub fn branch(&self, name: &str, file: &str) -> String {
        self.repo.branch(name, &[(file, &format!("{name}\n"))])
    }

    /// Queue `branch` at its tip and store the result of its own check at
    /// time `at`, as the worker would.
    pub fn checked(&self, branch: &str, at: i64, jobs: Vec<JobResult>) -> Entry {
        let queue = self.queue(at);
        let commit = self.repo.sha(&format!("refs/heads/{branch}"));
        queue.add(branch, &commit).unwrap();
        let worker = WorkerId {
            token: "1-test-0".to_string(),
            pid: 1,
        };
        let claim = queue.next_queued(&worker).unwrap().expect("a queued entry");
        assert_eq!(claim.branch, branch, "one entry is queued at a time");
        let result = CheckResult {
            commit: commit.clone(),
            tree: self.repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]),
            verdict: aggregate(&jobs),
            jobs,
            log_path: self.repo.state_dir().join("logs").join("own check.log"),
            cached: false,
            duration_ms: 10,
        };
        queue
            .record_verdict(&claim, &result)
            .unwrap()
            .require()
            .unwrap()
    }

    /// [`Rig::checked`] with a green verdict.
    pub fn green(&self, branch: &str, at: i64) -> Entry {
        self.checked(branch, at, green_jobs())
    }

    /// Create `agent/<name>` adding `<name>.txt` and pool it green at `at`.
    pub fn pooled(&self, name: &str, at: i64) -> String {
        let branch = format!("agent/{name}");
        let sha = self.branch(&branch, &format!("{name}.txt"));
        self.green(&branch, at);
        sha
    }

    pub fn entry(&self, branch: &str) -> Entry {
        self.queue(T0)
            .get(branch)
            .unwrap()
            .unwrap_or_else(|| panic!("{branch} is not in the queue"))
    }

    pub fn state(&self, branch: &str) -> State {
        self.entry(branch).state
    }

    /// Branches in the pool, in order.
    pub fn pool(&self) -> Vec<String> {
        self.queue(T0)
            .pool()
            .unwrap()
            .into_iter()
            .map(|entry| entry.branch)
            .collect()
    }

    pub fn batches(&self) -> Vec<Batch> {
        batch::list(self.queue(T0).conn(), None).unwrap()
    }

    pub fn members(&self, batch_id: i64) -> Vec<Member> {
        batch::members(self.queue(T0).conn(), batch_id).unwrap()
    }

    /// `git land go` through the library with `script` as the checker.
    pub fn go(&self, now: i64, script: &Script) -> Assembly {
        self.go_with(now, script, false)
    }

    pub fn go_with(&self, now: i64, script: &Script, dry_run: bool) -> Assembly {
        go_at(self.repo.path(), now, script, dry_run)
    }

    /// True when the local branch exists.
    pub fn has_branch(&self, name: &str) -> bool {
        self.repo
            .try_git_in(
                self.repo.path(),
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ],
            )
            .success()
    }

    /// Every ref of the bare origin.
    pub fn origin_refs(&self) -> String {
        let origin = self.origin.as_ref().expect("a rig with origin");
        self.repo.git_in(
            origin,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }

    /// The agents' branches: any that was created, moved or deleted shows.
    pub fn agent_refs(&self) -> String {
        self.repo.git(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads/agent/",
        ])
    }

    /// Second parents of the first-parent chain of `rev`, newest first,
    /// and the commit the chain starts from: `(merged commits, base)`.
    pub fn merge_chain(&self, rev: &str) -> (Vec<String>, String) {
        let mut merged = Vec::new();
        let mut at = self.repo.sha(rev);
        loop {
            let parents = self.repo.git(&["rev-list", "--parents", "-n", "1", &at]);
            let parents: Vec<&str> = parents.split(' ').skip(1).collect();
            if parents.len() != 2 {
                return (merged, at);
            }
            merged.push(parents[1].to_string());
            at = parents[0].to_string();
        }
    }
}

/// The tool's context for the checkout at `dir` with the clock at `now`.
/// (A `Rig` cannot cross threads; its path can.)
pub fn ctx_at(dir: &Path, now: i64) -> Context {
    isolate_git_env();
    Context::discover(dir, Clock::fixed(now)).expect("discover the test repo")
}

/// `git land go` through the library, in the checkout at `dir`.
pub fn go_at(dir: &Path, now: i64, script: &Script, dry_run: bool) -> Assembly {
    let request = Request {
        trigger: Fired::manual(0),
        dry_run,
    };
    batch::assemble_with(&ctx_at(dir, now), &request, &|ctx, dir, commit, opts| {
        script.check(ctx, dir, commit, opts)
    })
    .expect("the assembly runs")
}

/// The names of the members with `outcome`, in pool order.
pub fn with_outcome(members: &[Member], outcome: MemberOutcome) -> Vec<String> {
    members
        .iter()
        .filter(|member| member.outcome == outcome)
        .map(|member| member.branch.clone())
        .collect()
}

pub fn member<'a>(members: &'a [Member], branch: &str) -> &'a Member {
    members
        .iter()
        .find(|member| member.branch == branch)
        .unwrap_or_else(|| panic!("{branch} is not a member"))
}

pub fn job(name: &str, verdict: Verdict, reason: Option<&str>) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{name}"),
        name: name.to_string(),
        verdict,
        reason: reason.map(str::to_string),
        failed_step: (verdict == Verdict::Red).then(|| "Run tests".to_string()),
        duration_ms: 5,
    }
}

pub fn green_jobs() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job("test", Verdict::Green, None),
    ]
}

pub fn red_jobs() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job("test", Verdict::Red, Some("step-failed: exit code 1")),
    ]
}

/// `test` green, `mac` unknown because the runner does not exist locally:
/// the kind of unknown `batch.unknown_joins_batch` is about.
pub fn mac_unknown_jobs() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job("test", Verdict::Green, None),
        job(
            "mac",
            Verdict::Unknown,
            Some("unsupported-runner: macos-latest cannot run locally"),
        ),
    ]
}

/// Unknown because Docker was down: never a reason to join a batch.
pub fn infra_unknown_jobs() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job(
            "test",
            Verdict::Unknown,
            Some("infra-docker-unavailable: cannot connect to the Docker daemon"),
        ),
    ]
}

/// What the scripted checker answers.
pub enum Answer {
    Green,
    Red,
    /// Unknown for an infrastructure reason.
    Unknown,
    /// The check cannot run at all.
    Error,
    Jobs(Vec<JobResult>),
}

/// What the scripted checker saw on one call.
#[derive(Debug, Clone)]
pub struct Seen {
    pub commit: String,
    pub tree: String,
    /// Tracked files of the checkout: the merged content.
    pub files: Vec<String>,
    pub no_cache: bool,
    /// 0 for the first call of the script.
    pub nth: usize,
    /// 0 for the first call with this tree.
    pub nth_of_tree: usize,
    pub workdir: PathBuf,
}

impl Seen {
    pub fn has(&self, file: &str) -> bool {
        self.files.iter().any(|name| name == file)
    }

    /// True when every one of `files` is in the merged content.
    pub fn has_all(&self, files: &[&str]) -> bool {
        files.iter().all(|file| self.has(file))
    }
}

type Decide = Box<dyn Fn(&Seen) -> Answer + Send + Sync>;
type Hook = Box<dyn Fn(&Seen) + Send + Sync>;

/// The scripted checker.
pub struct Script {
    decide: Decide,
    hook: Option<Hook>,
    delay: Duration,
    pub calls: Mutex<Vec<Seen>>,
}

impl Script {
    pub fn new(decide: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Script {
        Script {
            decide: Box::new(decide),
            hook: None,
            delay: Duration::ZERO,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Everything is green.
    pub fn green() -> Script {
        Script::new(|_| Answer::Green)
    }

    /// Run `hook` in the middle of every check.
    pub fn hook(mut self, hook: impl Fn(&Seen) + Send + Sync + 'static) -> Script {
        self.hook = Some(Box::new(hook));
        self
    }

    pub fn delay(mut self, delay: Duration) -> Script {
        self.delay = delay;
        self
    }

    pub fn calls(&self) -> Vec<Seen> {
        self.calls.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    /// How many calls saw exactly these tracked files besides `README.md`.
    pub fn count_of(&self, files: &[&str]) -> usize {
        let mut wanted: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        wanted.sort();
        self.calls()
            .iter()
            .filter(|seen| {
                let mut have: Vec<String> = seen
                    .files
                    .iter()
                    .filter(|name| *name != "README.md")
                    .cloned()
                    .collect();
                have.sort();
                have == wanted
            })
            .count()
    }

    /// Same signature as `engine::check_commit`, and as strict about its
    /// input: a clean checkout of exactly `commit`.
    pub fn check(
        &self,
        _ctx: &Context,
        workdir: &Path,
        commit: &str,
        opts: &CheckOptions,
    ) -> Result<CheckResult> {
        let git = Git::new(workdir);
        let head = git.rev_parse("HEAD")?;
        assert_eq!(head, commit, "the checkout must be at the commit to check");
        assert!(
            git.current_branch()?.is_none(),
            "the scratch checkout must be detached"
        );
        let dirty = git.run([
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignored",
        ])?;
        assert_eq!(dirty, "", "the checkout must be clean before a check");
        let tree = git.tree_of(commit)?;
        let files: Vec<String> = git.run(["ls-files"])?.lines().map(str::to_string).collect();
        let seen = {
            let mut calls = self.calls.lock().unwrap();
            let seen = Seen {
                commit: commit.to_string(),
                tree: tree.clone(),
                files,
                no_cache: opts.no_cache,
                nth: calls.len(),
                nth_of_tree: calls.iter().filter(|call| call.tree == tree).count(),
                workdir: workdir.to_path_buf(),
            };
            calls.push(seen.clone());
            seen
        };

        // What a real check leaves behind.
        std::fs::create_dir_all(workdir.join("target dir")).unwrap();
        std::fs::write(workdir.join("target dir").join("out.bin"), "junk").unwrap();
        std::fs::write(workdir.join("README.md"), "changed by the check\n").unwrap();

        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        if let Some(hook) = &self.hook {
            hook(&seen);
        }
        let jobs = match (self.decide)(&seen) {
            Answer::Green => green_jobs(),
            Answer::Red => red_jobs(),
            Answer::Unknown => infra_unknown_jobs(),
            Answer::Error => return Err(Error::other("docker is not running")),
            Answer::Jobs(jobs) => jobs,
        };
        Ok(CheckResult {
            commit: commit.to_string(),
            tree,
            verdict: aggregate(&jobs),
            jobs,
            log_path: PathBuf::from(format!("/logs/{commit}.log")),
            cached: false,
            duration_ms: 12,
        })
    }
}
