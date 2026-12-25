//! Shared by the background runner tests (`daemon_*.rs`): a throwaway
//! repository with a local bare `origin`, the stand-ins for `act` and
//! `gh`, a clock file, and `git land run` as a child process.
//!
//! Nothing here sleeps for a fixed time: everything waits for a condition
//! with a generous timeout ([`WAIT`]), so the tests hold on a loaded
//! machine.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use git_land::batch::{self, Batch};
use git_land::handoff::{self, Handoff, HandoffStatus};
use git_land::queue::{Entry, Queue, State};
use git_land::Context;
use serde_json::{json, Value};

use crate::common::{act_standin, toml_str, Run, TestRepo, BASE_TIME};
use crate::handoff_support::{self, Gh};

/// How long a condition may take before a test gives up.
pub const WAIT: Duration = Duration::from_secs(180);

/// One job, so one check is one `act` run.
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

pub const RED: &str = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
pub const UNKNOWN: &str = r#"{"jobs": {"test": "skipped-unsupported-runner"}}"#;

/// The settings a test may vary; everything else is the default.
#[derive(Debug, Clone)]
pub struct Settings {
    pub watch: Vec<String>,
    pub settle_seconds: u64,
    pub max_commits: u64,
    pub max_lines: u64,
    pub max_age_hours: u64,
    pub auto_merge: bool,
    pub concurrency: u32,
    /// `act.machine_lock`: one `act` at a time on the whole machine.
    pub machine_lock: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            watch: vec!["agent/*".to_string()],
            settle_seconds: 0,
            max_commits: 1,
            max_lines: 0,
            max_age_hours: 0,
            auto_merge: true,
            concurrency: 2,
            machine_lock: false,
        }
    }
}

pub struct Rig {
    pub repo: TestRepo,
    /// The bare repository that plays GitHub's copy.
    pub origin: PathBuf,
    pub gh: Gh,
    /// `GIT_LAND_NOW_FILE`.
    pub clock: PathBuf,
    /// `ACT_STANDIN_LOG`.
    pub act_log: PathBuf,
    /// `ACT_STANDIN_RULES`; absent until a test writes it.
    pub act_rules: PathBuf,
    /// `GIT_LAND_SERVICE_DIR`, so nothing can ever reach the user's
    /// service directories.
    pub service_dir: PathBuf,
}

impl Rig {
    pub fn new(settings: &Settings) -> Rig {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        let origin = repo.add_origin();
        let gh = Gh::new(&repo);
        let rig = Rig {
            clock: repo.root().join("clock file"),
            act_log: repo.root().join("act calls.jsonl"),
            act_rules: repo.root().join("act rules.json"),
            service_dir: repo.root().join("service dir"),
            origin,
            gh,
            repo,
        };
        rig.configure(settings);
        rig.set_time(BASE_TIME);
        rig.gh_script(json!({}));
        // The push gate: without it the handoff sends nothing.
        rig.land(&["init"]).assert_success();
        rig
    }

    /// Write the machine-local config (read again by a running runner).
    pub fn configure(&self, settings: &Settings) {
        let watch: Vec<String> = settings.watch.iter().map(toml_str).collect();
        self.repo.write_local_config(&format!(
            "[act]\nbinary = {act}\nconcurrency = {concurrency}\nmachine_lock = {machine_lock}\n\
             [act.platforms]\n\"ubuntu-latest\" = \"node:22-trixie-slim\"\n\
             [batch]\nmax_commits = {commits}\nmax_lines = {lines}\nmax_age_hours = {hours}\n\
             [handoff]\ngh_binary = {gh}\nauto_merge = {merge}\n\
             [watch]\nbranches = [{watch}]\nsettle_seconds = {settle}\npoll_seconds = 1\n",
            act = toml_str(act_standin()),
            concurrency = settings.concurrency,
            machine_lock = settings.machine_lock,
            commits = settings.max_commits,
            lines = settings.max_lines,
            hours = settings.max_age_hours,
            // The stand-in where it lives, not the rig's copy: macOS
            // assesses every new executable file on its first run, and
            // under load that can take longer than a test should.
            gh = toml_str(crate::common::gh_standin()),
            merge = settings.auto_merge,
            watch = watch.join(", "),
            settle = settings.settle_seconds,
        ));
    }

    /// `script.json` of the gh stand-in; `remote` is filled in. Without
    /// rules every PR's checks are green at the first look.
    pub fn gh_script(&self, mut script: Value) {
        let map = script.as_object_mut().expect("a JSON object");
        map.entry("remote")
            .or_insert_with(|| json!(self.origin.to_str().unwrap()));
        map.entry("checks")
            .or_insert_with(|| json!([green_checks()]));
        self.gh.script(script);
    }

    // ---- time ------------------------------------------------------------

    pub fn set_time(&self, unix_seconds: i64) {
        // Atomic, so the runner never reads half a number.
        let tmp = self.clock.with_extension("tmp");
        std::fs::write(&tmp, unix_seconds.to_string()).unwrap();
        std::fs::rename(&tmp, &self.clock).unwrap();
    }

    pub fn time(&self) -> i64 {
        std::fs::read_to_string(&self.clock)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    pub fn advance(&self, seconds: i64) {
        self.set_time(self.time() + seconds);
    }

    // ---- processes ---------------------------------------------------------

    /// The environment of every `git-land` process of the rig.
    pub fn env(&self) -> Vec<(String, String)> {
        let path = |path: &Path| path.to_str().unwrap().to_string();
        let mut env = vec![
            ("ACT_STANDIN_SCENARIO".to_string(), "auto-pass".to_string()),
            ("ACT_STANDIN_LOG".to_string(), path(&self.act_log)),
            ("GH_STANDIN_DIR".to_string(), path(&self.gh.dir)),
            ("GIT_LAND_NOW_FILE".to_string(), path(&self.clock)),
            ("GIT_LAND_NOW".to_string(), self.time().to_string()),
            ("GIT_LAND_SERVICE_DIR".to_string(), path(&self.service_dir)),
            ("GIT_LAND_SERVICE_NO_LOAD".to_string(), "1".to_string()),
            // Look at open PRs on every step, not once a minute.
            ("GIT_LAND_FOLLOW_SECONDS".to_string(), "0".to_string()),
            (
                "GIT_LAND_ACT_KILL_GRACE_SECONDS".to_string(),
                "5".to_string(),
            ),
        ];
        if self.act_rules.is_file() {
            env.push(("ACT_STANDIN_RULES".to_string(), path(&self.act_rules)));
        }
        env
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = self.repo.land_command(self.repo.path());
        command.args(args).envs(self.env());
        command
    }

    /// Run `git-land <args>` to its end.
    pub fn land(&self, args: &[&str]) -> Run {
        self.land_env(args, &[])
    }

    pub fn land_env(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let output = self
            .command(args)
            .envs(env.iter().copied())
            .output()
            .expect("run git-land");
        handoff_support::run_of(output)
    }

    /// `git land run --max-iterations <n>` to its end, with a short poll.
    pub fn run_iterations(&self, n: u32) -> Run {
        self.run_iterations_env(n, &[])
    }

    pub fn run_iterations_env(&self, n: u32, env: &[(&str, &str)]) -> Run {
        let run = self.land_env(
            &["run", "--max-iterations", &n.to_string(), "--poll-ms", "10"],
            env,
        );
        assert_eq!(
            run.status,
            0,
            "the runner failed\n--- stdout ---\n{}\n--- stderr ---\n{}\n--- log ---\n{}",
            run.stdout,
            run.stderr,
            self.log()
        );
        run
    }

    /// Start `git land run` (until stopped) in the background.
    pub fn spawn(&self) -> Runner {
        self.spawn_env(&[])
    }

    pub fn spawn_env(&self, env: &[(&str, &str)]) -> Runner {
        let n = std::fs::read_dir(self.repo.root()).unwrap().count();
        let out = self.repo.root().join(format!("runner {n}.out"));
        let err = self.repo.root().join(format!("runner {n}.err"));
        let child = self
            .command(&["run", "--poll-ms", "25"])
            .envs(env.iter().copied())
            .stdout(std::fs::File::create(&out).unwrap())
            .stderr(std::fs::File::create(&err).unwrap())
            .spawn()
            .expect("spawn git-land run");
        Runner {
            child: Some(child),
            out,
            err,
        }
    }

    // ---- the repository ----------------------------------------------------

    /// A branch from `develop` with one commit of its own file;
    /// `scenario` becomes its `.act-scenario.json`.
    pub fn branch(&self, name: &str, scenario: Option<&str>) -> String {
        let file = format!("{}.txt", name.replace('/', "-"));
        let mut files = vec![(file.as_str(), name)];
        if let Some(scenario) = scenario {
            files.push((".act-scenario.json", scenario));
        }
        self.repo.branch(name, &files)
    }

    /// One more commit on an existing branch.
    pub fn commit_on(&self, name: &str, content: &str) -> String {
        let file = format!("{}.txt", name.replace('/', "-"));
        self.repo
            .branch_from(name, "develop", &[(file.as_str(), content)])
    }

    // ---- looking at the state ----------------------------------------------

    /// A context for reading the state. Default settings: it must work
    /// while a test has broken the config on purpose.
    pub fn ctx(&self) -> Context {
        Context {
            repo: git_land::repo::Repo::discover(self.repo.path()).expect("discover the repo"),
            config: git_land::config::Config::default(),
            clock: git_land::clock::Clock::fixed(self.time()),
        }
    }

    pub fn has_state(&self) -> bool {
        self.repo.state_dir().join("state.db").is_file()
    }

    pub fn entries(&self) -> Vec<Entry> {
        if !self.has_state() {
            return Vec::new();
        }
        Queue::open(&self.ctx()).unwrap().list(None).unwrap()
    }

    pub fn entry(&self, branch: &str) -> Option<Entry> {
        self.entries()
            .into_iter()
            .find(|entry| entry.branch == branch)
    }

    pub fn state_of(&self, branch: &str) -> Option<State> {
        self.entry(branch).map(|entry| entry.state)
    }

    pub fn batches(&self) -> Vec<Batch> {
        if !self.has_state() {
            return Vec::new();
        }
        let conn = self.ctx().open_db().unwrap();
        let mut batches = batch::recent(&conn, 100).unwrap();
        batches.sort_by_key(|batch| batch.id);
        batches
    }

    pub fn handoffs(&self) -> Vec<Handoff> {
        if !self.has_state() {
            return Vec::new();
        }
        let conn = self.ctx().open_db().unwrap();
        handoff::handoffs_with_status(&conn, &HandoffStatus::ALL).unwrap()
    }

    /// The `run` lines of the act stand-in's log.
    pub fn act_runs(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.act_log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a JSON log line"))
            .filter(|line| line["kind"] == "run")
            .collect()
    }

    /// Pids of act stand-in processes that are still alive.
    pub fn live_act_pids(&self) -> Vec<u32> {
        self.act_runs()
            .iter()
            .filter_map(|run| run["pid"].as_u64())
            .map(|pid| pid as u32)
            .filter(|pid| pid_alive(*pid))
            .collect()
    }

    /// Names in `<state>/worktrees/`.
    pub fn scratch_dirs(&self) -> Vec<String> {
        let mut names: Vec<String> =
            match std::fs::read_dir(self.repo.state_dir().join("worktrees")) {
                Ok(entries) => entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect(),
                Err(_) => Vec::new(),
            };
        names.sort();
        names
    }

    pub fn log_path(&self) -> PathBuf {
        self.repo.state_dir().join("logs").join("runner.log")
    }

    /// The runner's log, empty when there is none yet.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    /// Log lines of one event.
    pub fn log_events(&self, event: &str) -> Vec<String> {
        self.log()
            .lines()
            .filter(|line| line.split(' ').nth(1) == Some(event))
            .map(str::to_string)
            .collect()
    }

    /// True when `commit` is contained in `branch` of the bare origin.
    pub fn origin_contains(&self, branch: &str, commit: &str) -> bool {
        self.repo
            .try_git_in(
                &self.origin,
                &["merge-base", "--is-ancestor", commit, branch],
            )
            .success()
    }

    pub fn origin_branches(&self) -> Vec<String> {
        self.repo
            .git_in(
                &self.origin,
                &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
            )
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The stand-in's pull requests as `(head, state)`.
    pub fn prs(&self) -> Vec<(String, String)> {
        self.gh
            .prs()
            .iter()
            .map(|pr| {
                (
                    pr["head"].as_str().unwrap_or("?").to_string(),
                    pr["state"].as_str().unwrap_or("?").to_string(),
                )
            })
            .collect()
    }

    /// The end every flow test wants: each branch `landed` at its tip, the
    /// tip in `develop` of the origin, and nothing left running or lying
    /// around.
    #[track_caller]
    pub fn assert_landed(&self, branches: &[&str]) {
        for branch in branches {
            let tip = self.repo.sha(branch);
            let entry = self
                .entry(branch)
                .unwrap_or_else(|| panic!("{branch} was lost\n{}", self.dump()));
            assert_eq!(entry.state, State::Landed, "{branch}\n{}", self.dump());
            assert_eq!(entry.commit, tip, "{branch}\n{}", self.dump());
            assert!(
                self.origin_contains("develop", &tip),
                "{branch} is not in origin/develop\n{}",
                self.dump()
            );
        }
        assert!(
            self.live_act_pids().is_empty(),
            "act is still running\n{}",
            self.dump()
        );
        assert!(self.scratch_dirs().is_empty(), "{:?}", self.scratch_dirs());
    }

    /// Everything a failed assertion should show.
    pub fn dump(&self) -> String {
        let entries: Vec<String> = self
            .entries()
            .iter()
            .map(|entry| {
                format!(
                    "{} {} {} held={} reason={:?}",
                    entry.branch,
                    &entry.commit[..7],
                    entry.state,
                    entry.held,
                    entry.reason
                )
            })
            .collect();
        let batches: Vec<String> = self
            .batches()
            .iter()
            .map(|batch| {
                format!(
                    "batch {} {} note={:?}",
                    batch.id,
                    batch.state.as_str(),
                    batch.note
                )
            })
            .collect();
        let handoffs: Vec<String> = self
            .handoffs()
            .iter()
            .map(|handoff| {
                format!(
                    "handoff {} {} {} pr={:?}",
                    handoff.id,
                    handoff.head_branch(),
                    handoff.status.as_str(),
                    handoff.pr_number
                )
            })
            .collect();
        format!(
            "--- entries ---\n{}\n--- batches ---\n{}\n--- handoffs ---\n{}\n--- gh calls ---\n{}\n--- runner.log ---\n{}",
            entries.join("\n"),
            batches.join("\n"),
            handoffs.join("\n"),
            self.gh
                .calls()
                .iter()
                .map(|argv| argv.join(" "))
                .collect::<Vec<_>>()
                .join("\n"),
            self.log()
        )
    }

    /// Wait until `done` answers true; panics with the state after
    /// [`WAIT`].
    #[track_caller]
    pub fn wait_for(&self, what: &str, mut done: impl FnMut() -> bool) {
        let begun = Instant::now();
        while !done() {
            assert!(
                begun.elapsed() < WAIT,
                "timed out waiting for: {what}\n{}",
                self.dump()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// One poll of the gh stand-in in which GitHub's run of the workflow is
/// green. The job is reported under both names in use: `test`, what
/// GitHub calls the check, and `CI / test`, the name the verdict engine
/// gives the job and the handoff waits for (for the first 15 minutes of a
/// PR) before it believes a green.
pub fn green_checks() -> Value {
    json!({"test": "SUCCESS", "CI / test": "SUCCESS"})
}

impl Drop for Rig {
    fn drop(&mut self) {
        // A failed test must not leave sleeping stand-ins behind.
        for pid in self.live_act_pids() {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &pid.to_string()])
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// `kill -0`.
pub fn pid_alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn send_signal(pid: u32, signal: &str) {
    let status = Command::new("/bin/kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} {pid} failed");
}

/// A `git land run` child. Killed when dropped, so a failing test leaves
/// nothing behind.
pub struct Runner {
    child: Option<Child>,
    pub out: PathBuf,
    pub err: PathBuf,
}

impl Runner {
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("the runner is running").id()
    }

    /// True while the process has not exited.
    pub fn alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => child.try_wait().expect("wait for the runner").is_none(),
            None => false,
        }
    }

    /// SIGKILL, and wait for the process to be gone.
    pub fn kill9(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// SIGTERM, then wait for the exit. Returns the exit code (-1 when it
    /// died from a signal) and how long it took.
    #[track_caller]
    pub fn terminate(&mut self) -> (i32, Duration) {
        let pid = self.pid();
        send_signal(pid, "TERM");
        let begun = Instant::now();
        let code = self.wait_exit();
        (code, begun.elapsed())
    }

    /// Wait for the process to exit by itself.
    #[track_caller]
    pub fn wait_exit(&mut self) -> i32 {
        let mut child = self.child.take().expect("the runner is running");
        let begun = Instant::now();
        loop {
            if let Some(status) = child.try_wait().expect("wait for the runner") {
                return status.code().unwrap_or(-1);
            }
            if begun.elapsed() > WAIT {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the runner did not exit\n--- stderr ---\n{}", self.stderr());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn stdout(&self) -> String {
        std::fs::read_to_string(&self.out).unwrap_or_default()
    }

    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.kill9();
    }
}
