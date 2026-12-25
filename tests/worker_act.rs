//! The whole of plan 03 through the binary: `git land add`, `git land
//! work`, the verdict engine and the scripted stand-in for `act`
//! (`tests/standins/README.md`).
//!
//! `tests/worker.rs` and `tests/isolation.rs` cover the same behaviour
//! with a scripted checker in place of the engine; these tests add the
//! real engine and real processes.
//!
//! Scenarios: the baseline is `ACT_STANDIN_SCENARIO=auto-pass`; a branch
//! that should be red or unknown commits its own `.act-scenario.json`,
//! which the stand-in finds in the scratch worktree.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, TestRepo};
use serde_json::Value;

/// One job, so one check is one `act` run whatever way the engine slices
/// its invocations.
const WORKFLOW: &str = "name: CI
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

const RED: &str = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
const UNKNOWN: &str = r#"{"jobs": {"test": "skipped-unsupported-runner"}}"#;

struct Setup {
    repo: TestRepo,
    log: PathBuf,
}

impl Setup {
    /// A repository whose `develop` has the workflow, configured to use
    /// the stand-in with `concurrency` parallel checks.
    fn new(concurrency: u32) -> Setup {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        // `machine_lock = false`: these tests run next to each other and
        // some assert real overlap. The test that is about the lock turns
        // it back on with a lock file of its own.
        repo.write_local_config(&format!(
            "[act]\nbinary = {}\nconcurrency = {concurrency}\nmachine_lock = false\n\
             [act.platforms]\n\"ubuntu-latest\" = \"node:22-trixie-slim\"\n",
            toml_str(act_standin())
        ));
        let log = repo.root().join("act calls.jsonl");
        Setup { repo, log }
    }

    fn env(&self, scenario: &str) -> Vec<(String, String)> {
        vec![
            ("ACT_STANDIN_SCENARIO".to_string(), scenario.to_string()),
            (
                "ACT_STANDIN_LOG".to_string(),
                self.log.to_str().unwrap().to_string(),
            ),
        ]
    }

    /// `git land <args>` with the stand-in's baseline scenario.
    fn land(&self, scenario: &str, args: &[&str]) -> common::Run {
        let env = self.env(scenario);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.repo.land_with(self.repo.path(), args, &env)
    }

    /// `git land work` in the background.
    fn spawn_work(&self, scenario: &str) -> Child {
        self.repo
            .land_command(self.repo.path())
            .arg("work")
            .envs(self.env(scenario))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git-land work")
    }

    /// A branch from `develop` with one commit; `scenario` becomes its
    /// `.act-scenario.json`.
    fn branch(&self, name: &str, scenario: Option<&str>) -> String {
        let mut files = vec![("file.txt", name)];
        if let Some(scenario) = scenario {
            files.push((".act-scenario.json", scenario));
        }
        let sha = self.repo.branch(name, &files);
        self.repo.land(&["add", name]).assert_success();
        sha
    }

    /// The stand-in's invocation log: the `run` lines.
    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a JSON log line"))
            .filter(|line| line["kind"] == "run")
            .collect()
    }

    fn runs_of(&self, head: &str) -> Vec<Value> {
        self.runs()
            .into_iter()
            .filter(|run| run["head"] == head)
            .collect()
    }

    fn status(&self) -> Value {
        let run = self.repo.land(&["status", "--json"]);
        run.assert_success();
        serde_json::from_str(&run.stdout).unwrap()
    }

    fn entry(&self, branch: &str) -> Value {
        self.status()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["branch"] == branch)
            .cloned()
            .unwrap_or_else(|| panic!("{branch} is not in the queue"))
    }

    fn scratch_dirs(&self) -> Vec<String> {
        std::fs::read_dir(self.repo.state_dir().join("worktrees"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn worktree_count(&self) -> usize {
        self.repo
            .git(&["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let begun = Instant::now();
    while !condition() {
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn finish(child: Child) -> common::Run {
    let output = child.wait_with_output().unwrap();
    common::Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A scenario in which every job passes after `seconds`.
fn slow(seconds: u32) -> String {
    format!(r#"{{"default": "success", "sleep_seconds": {seconds}}}"#)
}

/// End a sleeping stand-in that outlived its (killed) worker.
fn kill_standins(setup: &Setup) {
    for run in setup.runs() {
        if let Some(pid) = run["pid"].as_u64() {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[test]
fn ten_branches_with_mixed_scenarios_each_end_in_the_expected_state() {
    let setup = Setup::new(3);
    let plan = [
        ("agent/ok-1", None, "green"),
        ("agent/broken-1", Some(RED), "red"),
        ("agent/ok-2", None, "green"),
        ("agent/needs-github-1", Some(UNKNOWN), "unknown"),
        ("agent/ok-3", None, "green"),
        ("agent/broken-2", Some(RED), "red"),
        ("agent/needs-github-2", Some(UNKNOWN), "unknown"),
        ("agent/ok-4", None, "green"),
        ("agent/broken-3", Some(RED), "red"),
        ("agent/needs-github-3", Some(UNKNOWN), "unknown"),
    ];
    let mut commits = Vec::new();
    for (branch, scenario, _) in plan {
        commits.push(setup.branch(branch, scenario));
    }
    let refs = setup
        .repo
        .git(&["for-each-ref", "--format=%(refname) %(objectname)"]);

    let run = setup.land("auto-pass", &["work"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("4 green, 3 red, 3 unknown, 0 discarded"),
        "{}",
        run.stdout
    );

    let status = setup.status();
    assert_eq!(status["counts"]["green"], 4);
    assert_eq!(status["counts"]["red"], 3);
    assert_eq!(status["counts"]["unknown"], 3);
    for ((branch, _, expected), commit) in plan.iter().zip(&commits) {
        let entry = setup.entry(branch);
        assert_eq!(entry["state"], *expected, "{branch}");
        assert_eq!(entry["verdict"], *expected, "{branch}");
        assert_eq!(entry["commit"], commit.as_str(), "{branch}");
        // Each commit was run exactly once, in a scratch worktree.
        let runs = setup.runs_of(commit);
        assert_eq!(runs.len(), 1, "{branch}: {runs:?}");
        let workdir = PathBuf::from(runs[0]["workdir"].as_str().unwrap());
        assert!(
            workdir.starts_with(setup.repo.state_dir().join("worktrees")),
            "{branch} ran in {}",
            workdir.display()
        );
    }

    // The red report.
    let run = setup.repo.land(&["status", "agent/broken-1", "--json"]);
    run.assert_success();
    let report: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(report["state"], "red");
    assert_eq!(report["failing_step"], "Run tests");
    assert!(
        report["failing_job"].as_str().unwrap().contains("test"),
        "{report}"
    );
    let log = Path::new(report["log_path"].as_str().unwrap());
    assert!(log.is_file(), "the log {} exists", log.display());
    assert!(report["reason"].as_str().unwrap().contains("Run tests"));
    // Per job, what an agent needs without parsing the reason text.
    let failing = report["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == report["failing_job"])
        .expect("the failing job is in the job list");
    assert_eq!(failing["status"], "red");
    assert!(failing["reason_code"].is_string(), "{failing}");
    assert_eq!(failing["infrastructure"], false);
    let run = setup
        .repo
        .land(&["status", "agent/needs-github-1", "--json"]);
    run.assert_success();
    let unknown: Value = serde_json::from_str(&run.stdout).unwrap();
    let job = &unknown["jobs"][0];
    assert_eq!(job["status"], "unknown");
    assert!(job["reason_code"].is_string(), "{job}");
    assert!(job["reason_text"].is_string(), "{job}");
    // Unknown carries its reason.
    assert!(setup.entry("agent/needs-github-1")["reason"].is_string());

    assert!(setup.scratch_dirs().is_empty());
    assert_eq!(setup.worktree_count(), 1);
    assert_eq!(
        setup
            .repo
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        refs
    );
}

#[test]
fn an_agent_worktree_is_untouched_by_the_check_of_its_branch() {
    let setup = Setup::new(2);
    let repo = &setup.repo;
    let worktree = repo.add_worktree("agent one", "agent/one");
    let commit = repo.commit_files(
        &worktree,
        &[
            ("tracked.txt", "committed\n"),
            ("staged.txt", "committed\n"),
        ],
        "agent work",
    );
    repo.write_files(
        &worktree,
        &[
            ("tracked.txt", "edited, not committed\n"),
            ("staged.txt", "staged, not committed\n"),
            ("untracked file.txt", "nobody knows me\n"),
        ],
    );
    repo.git_in(&worktree, &["add", "staged.txt"]);
    let observe = || {
        (
            repo.git_in(
                &worktree,
                &[
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--untracked-files=all",
                ],
            ),
            repo.git_in(&worktree, &["rev-parse", "HEAD"]),
            repo.git_in(&worktree, &["symbolic-ref", "HEAD"]),
            repo.git_in(&worktree, &["diff"]),
            repo.git_in(&worktree, &["diff", "--cached"]),
            repo.git_in(&worktree, &["stash", "list"]),
            repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            std::fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
            std::fs::read_to_string(worktree.join("untracked file.txt")).unwrap(),
        )
    };
    let before = observe();

    repo.land_in(&worktree, &["add"]).assert_success();
    setup.land("auto-pass", &["work"]).assert_success();

    assert_eq!(observe(), before);
    let entry = setup.entry("agent/one");
    assert_eq!(entry["state"], "green");
    assert_eq!(entry["commit"], commit.as_str());
    // The check ran on the commit, somewhere else.
    let runs = setup.runs_of(&commit);
    assert_eq!(runs.len(), 1);
    assert_ne!(
        PathBuf::from(runs[0]["workdir"].as_str().unwrap()),
        worktree
    );
}

#[test]
fn a_branch_that_moves_during_its_check_is_discarded_and_checked_again() {
    let setup = Setup::new(1);
    // The first commit is slow and red; the second is fast and green.
    let slow_red =
        r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}, "sleep_seconds": 3}"#;
    let first = setup.branch("agent/x", Some(slow_red));

    let work = setup.spawn_work("auto-pass");
    wait_for("the check of the first commit to start", || {
        !setup.runs_of(&first).is_empty()
    });
    // The agent pushes a fix while the check is running.
    let second = setup.repo.branch(
        "agent/x",
        &[(".act-scenario.json", r#"{"default": "success"}"#)],
    );
    let run = finish(work);
    run.assert_success();
    assert!(
        run.stdout.contains("result discarded"),
        "{}\n{}",
        run.stdout,
        run.stderr
    );

    let entry = setup.entry("agent/x");
    assert_eq!(entry["commit"], second.as_str());
    assert_eq!(
        entry["state"], "green",
        "the red result of the old commit is gone"
    );
    assert_eq!(entry["failing_step"], Value::Null);
    assert_eq!(setup.runs_of(&first).len(), 1);
    assert_eq!(setup.runs_of(&second).len(), 1);
    assert!(setup.scratch_dirs().is_empty());
}

fn process_runs(pid: u64) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn killing_the_worker_mid_check_is_recovered_by_the_next_start() {
    let setup = Setup::new(2);
    let a = setup.branch("agent/a", None);
    let b = setup.branch("agent/b", None);

    let mut work = setup.spawn_work(&slow(600));
    wait_for("both checks to start", || {
        !setup.runs_of(&a).is_empty() && !setup.runs_of(&b).is_empty()
    });
    work.kill().unwrap();
    work.wait().unwrap();

    // Stuck: two entries in `checking`, two scratch checkouts, and the
    // two `act` processes, which outlive the worker (the engine starts
    // them in their own process groups).
    assert_eq!(setup.status()["counts"]["checking"], 2);
    assert_eq!(setup.scratch_dirs().len(), 2);
    let orphans: Vec<u64> = setup
        .runs()
        .iter()
        .map(|run| run["pid"].as_u64().unwrap())
        .collect();
    assert_eq!(orphans.len(), 2);
    assert!(
        orphans.iter().all(|pid| process_runs(*pid)),
        "act survives the worker"
    );

    // The next start stops them, cleans up, re-queues and checks.
    let begun = Instant::now();
    let run = setup.land("auto-pass", &["work"]);
    run.assert_success();
    assert!(begun.elapsed() < Duration::from_secs(120));
    for branch in ["agent/a", "agent/b"] {
        assert!(
            run.stdout.contains(&format!(
                "recovered {branch}: its check was interrupted, queued again"
            )),
            "{}",
            run.stdout
        );
        assert_eq!(setup.entry(branch)["state"], "green");
    }
    assert_eq!(
        run.stdout.matches("stopped leftover act process").count(),
        2,
        "{}",
        run.stdout
    );
    assert_eq!(
        run.stdout
            .matches("removed leftover scratch worktree")
            .count(),
        2,
        "{}",
        run.stdout
    );
    wait_for("the orphaned act processes to be gone", || {
        !orphans.iter().any(|pid| process_runs(*pid))
    });
    assert!(setup.scratch_dirs().is_empty());
    assert_eq!(setup.worktree_count(), 1);
    assert_eq!(setup.runs_of(&a).len(), 2, "interrupted once, then checked");
    kill_standins(&setup);
}

#[test]
fn an_act_that_outlives_its_killed_worker_does_not_block_the_machine_lock() {
    // With the machine lock on, the surviving `act` of a killed worker
    // holds the lock until it exits. Recovery has to end it, or the next
    // check waits for as long as that act lives.
    let setup = Setup::new(1);
    setup.repo.write_local_config(&format!(
        "[act]\nbinary = {}\nconcurrency = 1\nmachine_lock = true\n\
         [act.platforms]\n\"ubuntu-latest\" = \"node:22-trixie-slim\"\n",
        toml_str(act_standin())
    ));
    let lock = setup.repo.root().join("machine lock");
    let a = setup.branch("agent/a", None);

    let with_lock = |scenario: &str| {
        let mut env = setup.env(scenario);
        env.push((
            "GIT_LAND_MACHINE_LOCK".to_string(),
            lock.to_str().unwrap().to_string(),
        ));
        env
    };
    let mut work = setup
        .repo
        .land_command(setup.repo.path())
        .arg("work")
        .envs(with_lock(&slow(600)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the check to start", || !setup.runs_of(&a).is_empty());
    work.kill().unwrap();
    work.wait().unwrap();
    let orphan = setup.runs()[0]["pid"].as_u64().unwrap();
    assert!(process_runs(orphan));

    let begun = Instant::now();
    let env = with_lock("auto-pass");
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let run = setup.repo.land_with(setup.repo.path(), &["work"], &env);
    run.assert_success();
    assert!(
        begun.elapsed() < Duration::from_secs(120),
        "the check waited for the orphaned act: {:?}",
        begun.elapsed()
    );
    assert!(
        run.stdout.contains("stopped leftover act process"),
        "{}",
        run.stdout
    );
    assert_eq!(setup.entry("agent/a")["state"], "green");
    assert!(!process_runs(orphan));
    kill_standins(&setup);
}

#[test]
fn the_concurrency_limit_is_respected() {
    let setup = Setup::new(2);
    let commits: Vec<String> = (0..5)
        .map(|n| setup.branch(&format!("agent/b{n}"), None))
        .collect();
    let begun = Instant::now();
    setup.land(&slow(2), &["work"]).assert_success();
    let elapsed = begun.elapsed();

    // Every run sleeps two seconds from its logged start: count how many
    // of those intervals overlap at any start.
    let runs = setup.runs();
    assert_eq!(runs.len(), commits.len());
    let starts: Vec<f64> = runs
        .iter()
        .map(|run| run["epoch"].as_f64().unwrap())
        .collect();
    let most_at_once = starts
        .iter()
        .map(|at| {
            starts
                .iter()
                .filter(|other| **other <= *at && *at < **other + 2.0)
                .count()
        })
        .max()
        .unwrap();
    assert_eq!(most_at_once, 2, "starts: {starts:?}");
    // Five two-second checks, two at a time: three rounds, not five.
    assert!(elapsed >= Duration::from_secs(6), "{elapsed:?}");
    for commit in &commits {
        assert_eq!(setup.runs_of(commit).len(), 1);
    }
    assert_eq!(setup.status()["counts"]["green"], 5);
}

#[test]
fn two_worker_processes_never_check_an_entry_twice() {
    let setup = Setup::new(2);
    let commits: Vec<String> = (0..8)
        .map(|n| setup.branch(&format!("agent/b{n}"), None))
        .collect();
    let scenario = r#"{"default": "success", "sleep_seconds": 0.3}"#;
    let workers: Vec<Child> = (0..2).map(|_| setup.spawn_work(scenario)).collect();
    let outputs: Vec<common::Run> = workers.into_iter().map(finish).collect();
    for output in &outputs {
        output.assert_success();
    }
    for commit in &commits {
        assert_eq!(setup.runs_of(commit).len(), 1, "{commit} checked once");
    }
    assert_eq!(setup.status()["counts"]["green"], 8);
    // Both processes found work.
    let green_lines = |run: &common::Run| run.stdout.matches(": green").count();
    assert_eq!(green_lines(&outputs[0]) + green_lines(&outputs[1]), 8);
    assert!(setup.scratch_dirs().is_empty());
    assert_eq!(setup.worktree_count(), 1);
}

#[test]
fn add_is_not_blocked_by_a_running_check() {
    let setup = Setup::new(1);
    let slow_commit = setup.branch("agent/slow", None);
    let work = setup.spawn_work(&slow(4));
    wait_for("the check to start", || {
        !setup.runs_of(&slow_commit).is_empty()
    });
    let begun = Instant::now();
    setup.repo.branch("agent/other", &[("file.txt", "other")]);
    setup.repo.land(&["add", "agent/other"]).assert_success();
    assert_eq!(setup.entry("agent/slow")["state"], "checking");
    assert!(
        begun.elapsed() < Duration::from_secs(3),
        "add and status waited for the check: {:?}",
        begun.elapsed()
    );
    finish(work).assert_success();
    assert_eq!(setup.status()["counts"]["green"], 2);
}
