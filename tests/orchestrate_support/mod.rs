//! Shared by the plan 05 orchestration tests (`orchestrate*.rs`,
//! `retry*.rs`, `split*.rs`, `handoff_e2e*.rs`): a throwaway repository
//! with a local bare `origin`, the stand-ins for `act` and `gh`, the
//! pre-push gate installed, and the `git-land` binary to drive it all.
//!
//! Nothing leaves the machine: the remote is a bare repository in the
//! temp dir and `gh` is always `tests/standins/gh`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};

use git_land::clock::Clock;
use git_land::engine::{aggregate, CheckResult, JobResult, Verdict};
use git_land::queue::{Entry, Queue, WorkerId};
use git_land::Context;
use serde_json::{json, Value};

use crate::common::{act_standin, toml_str, write_script, Run, TestRepo, BASE_TIME};
use crate::handoff_support::Gh;

/// One job, as in the other binary tests.
pub const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
      - name: Run tests
        run: ./run-tests.sh
";

/// `test` runs locally, `mac` cannot: every branch is unknown for a
/// reason that is about the job.
pub const WORKFLOW_WITH_MAC: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
      - name: Run tests
        run: ./run-tests.sh
  mac:
    runs-on: macos-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
      - name: Build
        run: ./build.sh
";

/// `.act-scenario.json` of a branch whose check is red.
pub const RED: &str = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
/// `.act-scenario.json` of a branch whose check is unknown.
pub const UNKNOWN: &str = r#"{"jobs": {"test": "skipped-unsupported-runner"}}"#;

/// A moment well after every commit date of a test repository.
pub const NOW: i64 = BASE_TIME + 1_000_000;

/// Extra configuration of a [`Land`].
#[derive(Default, Clone, Copy)]
pub struct Opts<'a> {
    /// Lines for `[handoff]` (`auto_merge = true`).
    pub handoff: &'a str,
    /// Lines for `[batch]`, replacing "all triggers off".
    pub batch: Option<&'a str>,
    /// The workflow on `develop`; [`WORKFLOW`] when `None`.
    pub workflow: Option<&'a str>,
    /// Do not run `git land init` (no gate).
    pub no_init: bool,
    /// `handoff.gh_binary`; the stand-in when `None`.
    pub gh: Option<&'a str>,
    /// More lines for `[act]`.
    pub act: &'a str,
}

pub struct Land {
    pub repo: TestRepo,
    /// The bare repository behind `origin`.
    pub origin: PathBuf,
    pub gh: Gh,
    pub act_log: PathBuf,
}

impl Land {
    pub fn new(opts: Opts<'_>) -> Land {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            opts.workflow.unwrap_or(WORKFLOW),
            "add the workflow",
        );
        let origin = repo.add_origin();
        // One reflog line per update of a ref: how the tests count pushes.
        repo.git_in(&origin, &["config", "core.logAllRefUpdates", "always"]);
        let gh = Gh::new(&repo);
        gh.script(json!({"remote": origin}));
        let land = Land {
            act_log: repo.root().join("act calls.jsonl"),
            repo,
            origin,
            gh,
        };
        land.configure(opts);
        if !opts.no_init {
            land.land(&["init"]).assert_success();
        }
        land
    }

    /// Give `origin` the URL a clone from GitHub has. git still reaches the
    /// bare repository: its ssh command is a script that runs the other
    /// side there.
    pub fn with_github_url(&self) {
        let ssh = write_script(
            &self.repo.root().join("ssh stand-in"),
            "ssh",
            &format!(
                "service=${{2%% *}}\nexec git \"${{service#git-}}\" '{}'",
                self.origin.display()
            ),
        );
        let command = format!("'{}'", ssh.display());
        for (key, value) in [
            ("core.sshCommand", command.as_str()),
            ("ssh.variant", "simple"),
            ("remote.origin.url", "git@github.com:standin/repo.git"),
        ] {
            self.repo.git(&["config", key, value]);
        }
    }

    /// Write the local configuration (again).
    pub fn configure(&self, opts: Opts<'_>) {
        self.repo.write_local_config(&format!(
            "[act]\nbinary = {}\nconcurrency = 1\nmachine_lock = false\n{}\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n\
             [batch]\n{}\n\
             [handoff]\ngh_binary = {}\n{}\n",
            toml_str(act_standin()),
            opts.act,
            opts.batch
                .unwrap_or("max_commits = 0\nmax_lines = 0\nmax_age_hours = 0"),
            toml_str(opts.gh.map(Path::new).unwrap_or(&self.gh.bin)),
            opts.handoff,
        ));
    }

    fn env(&self, now: i64) -> Vec<(String, String)> {
        vec![
            ("ACT_STANDIN_SCENARIO".to_string(), "auto-pass".to_string()),
            (
                "ACT_STANDIN_LOG".to_string(),
                self.act_log.to_str().unwrap().to_string(),
            ),
            (
                "GH_STANDIN_DIR".to_string(),
                self.gh.dir.to_str().unwrap().to_string(),
            ),
            ("GIT_LAND_NOW".to_string(), now.to_string()),
            // Absent until a test writes it with [`Land::act_rules`].
            (
                "ACT_STANDIN_RULES".to_string(),
                self.act_rules_path().to_str().unwrap().to_string(),
            ),
        ]
        .into_iter()
        .filter(|(key, _)| key != "ACT_STANDIN_RULES" || self.act_rules_path().is_file())
        .collect()
    }

    fn act_rules_path(&self) -> PathBuf {
        self.repo.root().join("act rules.json")
    }

    /// Rules for the `act` stand-in, keyed on the content of the tree it
    /// is run on (see `tests/standins/act`).
    pub fn act_rules(&self, rules: Value) {
        std::fs::write(self.act_rules_path(), rules.to_string()).unwrap();
    }

    /// Somebody else's work lands on the remote's target: one commit with
    /// these files, pushed to `origin/develop` and fetched. Returns it.
    pub fn target_gains(&self, files: &[(&str, &str)]) -> String {
        let sha = self.repo.branch_from("elsewhere", "develop", files);
        self.repo.git(&[
            "push",
            "--quiet",
            "--no-verify",
            "origin",
            "elsewhere:develop",
        ]);
        self.repo.git(&["fetch", "--quiet", "origin"]);
        sha
    }

    /// `git land <args>` in the main checkout at [`NOW`].
    pub fn land(&self, args: &[&str]) -> Run {
        self.land_at(NOW, args)
    }

    pub fn land_at(&self, now: i64, args: &[&str]) -> Run {
        let env = self.env(now);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.repo.land_with(self.repo.path(), args, &env)
    }

    /// Start `git land <args>` without waiting for it.
    pub fn spawn(&self, args: &[&str]) -> Child {
        self.repo
            .land_command(self.repo.path())
            .args(args)
            .envs(self.env(NOW))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git-land")
    }

    /// One handoff step through the binary: `git land go --json` (with an
    /// empty pool it assembles nothing and still steps). Returns the
    /// `handoff` object, a [`git_land::handoff::StepReport`].
    pub fn step(&self) -> Value {
        self.step_at(NOW)
    }

    pub fn step_at(&self, now: i64) -> Value {
        let run = self.land_at(now, &["go", "--json"]);
        assert!(
            run.status == 0 || run.status == 1,
            "go failed\n--- stdout ---\n{}\n--- stderr ---\n{}",
            run.stdout,
            run.stderr
        );
        let value: Value = serde_json::from_str(&run.stdout)
            .unwrap_or_else(|err| panic!("go --json: {err}\n{}", run.stdout));
        value["handoff"].clone()
    }

    /// `agent/<name>` from `develop` with one commit adding `<name>.txt`,
    /// and `.act-scenario.json` when the check should not simply pass.
    pub fn branch(&self, name: &str, scenario: Option<&str>) -> String {
        let branch = format!("agent/{name}");
        let file = format!("{name}.txt");
        let mut files = vec![(file.as_str(), name)];
        if let Some(scenario) = scenario {
            files.push((".act-scenario.json", scenario));
        }
        self.repo.branch(&branch, &files)
    }

    /// Queue a branch and let the worker check it.
    pub fn check(&self, branch: &str) -> Value {
        self.land(&["add", branch]).assert_success();
        self.land(&["work", "--once"]).assert_success();
        self.entry(branch)
    }

    /// Create `agent/<name>` for every name, queue and check them one by
    /// one (so pool order is the order given). Returns the commits.
    pub fn pooled(&self, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .map(|name| {
                let sha = self.branch(name, None);
                let entry = self.check(&format!("agent/{name}"));
                assert_eq!(entry["state"], "green", "{entry}");
                sha
            })
            .collect()
    }

    /// A ready batch of `agent/<name>` for every name, not handed off.
    pub fn ready_batch(&self, names: &[&str]) -> Vec<String> {
        let shas = self.pooled(names);
        // `go` assembles and steps; with the handoff blocked for the
        // moment the batch stays `ready`.
        self.gh
            .script(json!({"remote": self.origin, "auth": {"ok": false}}));
        let report = self.step();
        assert!(report["blocked"].is_string(), "{report}");
        self.gh.script(json!({"remote": self.origin}));
        shas
    }

    pub fn status(&self) -> Value {
        let run = self.land(&["status", "--json"]);
        run.assert_success();
        serde_json::from_str(&run.stdout).unwrap()
    }

    pub fn entry(&self, branch: &str) -> Value {
        self.status()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["branch"] == branch)
            .cloned()
            .unwrap_or_else(|| panic!("{branch} is not in the queue"))
    }

    /// The batch with this id as `status --json` shows it.
    pub fn batch(&self, id: i64) -> Value {
        self.status()["batches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|batch| batch["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("there is no batch {id}"))
    }

    /// Branches in the pool, in order.
    pub fn pool(&self) -> Vec<String> {
        self.status()["pool"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["branch"].as_str().unwrap().to_string())
            .collect()
    }

    /// Every ref of the bare origin, sorted.
    pub fn remote_refs(&self) -> Vec<String> {
        self.repo
            .git_in(&self.origin, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The commit a branch of the bare origin is at.
    pub fn remote_sha(&self, branch: &str) -> Option<String> {
        let run = self.repo.try_git_in(
            &self.origin,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        );
        run.success().then(|| run.stdout.trim().to_string())
    }

    /// How often a branch of the bare origin was written (pushes, and the
    /// stand-in's merges into the target).
    pub fn remote_updates(&self, branch: &str) -> usize {
        let log = self.origin.join("logs/refs/heads").join(branch);
        std::fs::read_to_string(log)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    pub fn local_sha(&self, branch: &str) -> Option<String> {
        let run = self.repo.try_git_in(
            self.repo.path(),
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        );
        run.success().then(|| run.stdout.trim().to_string())
    }

    /// The stand-in's PR with this number.
    pub fn pr(&self, number: u64) -> Value {
        self.gh
            .prs()
            .into_iter()
            .find(|pr| pr["number"] == number)
            .unwrap_or_else(|| panic!("there is no PR #{number}"))
    }

    /// The tool's context for the main checkout, for looking at (or
    /// preparing) state through the library.
    pub fn ctx(&self) -> Context {
        isolate_git_env();
        Context::discover(self.repo.path(), Clock::fixed(NOW)).expect("discover the test repo")
    }

    pub fn queue(&self) -> Queue {
        Queue::open(&self.ctx()).expect("open the queue")
    }

    /// Queue `branch` at its tip and store `jobs` as the result of its
    /// check at time `at`, exactly as the worker would.
    pub fn seed(&self, branch: &str, at: i64, jobs: Vec<JobResult>) -> Entry {
        isolate_git_env();
        let ctx = Context::discover(self.repo.path(), Clock::fixed(at)).unwrap();
        let queue = Queue::open(&ctx).unwrap();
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
}

/// Library code run inside the test process starts git with the test
/// process's environment; keep the user's git config out of it.
pub fn isolate_git_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_TERMINAL_PROMPT", "0");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_LAND_NOW"] {
            std::env::remove_var(name);
        }
    });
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

/// A finished child as a [`Run`].
pub fn finish(child: Child) -> Run {
    let output = child.wait_with_output().unwrap();
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A gh script: the bare origin plus rules.
pub fn script(origin: &Path, rest: Value) -> Value {
    let mut value = json!({"remote": origin});
    if let (Some(target), Some(extra)) = (value.as_object_mut(), rest.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    value
}
