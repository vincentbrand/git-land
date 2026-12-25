//! SIGINT and SIGTERM to `git land check`, `work` and `go` while `act`
//! runs: act (which has its own process group) is stopped with them, the
//! scratch checkouts are removed, nothing half-done is left in the queue
//! or the batch store, and the exit status is 128 plus the signal number.
//! With the scripted stand-in for `act`.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, Run, TestRepo};
use serde_json::Value;

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
";

/// Every job passes, after ten minutes.
const HANG: &str = r#"{"default": "success", "sleep_seconds": 600}"#;

struct Setup {
    repo: TestRepo,
    log: PathBuf,
}

impl Setup {
    fn new() -> Setup {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        repo.add_origin();
        repo.write_local_config(&format!(
            "[act]\nbinary = {}\nconcurrency = 2\nmachine_lock = false\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n\
             [batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\n",
            toml_str(act_standin())
        ));
        Setup {
            log: repo.root().join("act calls.jsonl"),
            repo,
        }
    }

    fn env(&self, scenario: &str) -> Vec<(String, String)> {
        vec![
            ("ACT_STANDIN_SCENARIO".to_string(), scenario.to_string()),
            (
                "ACT_STANDIN_LOG".to_string(),
                self.log.to_str().unwrap().to_string(),
            ),
            // The stand-in ends on SIGTERM at once; a short grace keeps
            // the tests quick should it not.
            (
                "GIT_LAND_ACT_KILL_GRACE_SECONDS".to_string(),
                "3".to_string(),
            ),
        ]
    }

    fn land(&self, args: &[&str]) -> Run {
        let env = self.env("auto-pass");
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.repo.land_with(self.repo.path(), args, &env)
    }

    fn spawn(&self, scenario: &str, args: &[&str]) -> Child {
        self.repo
            .land_command(self.repo.path())
            .args(args)
            .envs(self.env(scenario))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git-land")
    }

    fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["kind"] == "run")
            .collect()
    }

    fn status(&self) -> Value {
        let run = self.land(&["status", "--json"]);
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

    fn scratch_dirs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.repo.state_dir().join("worktrees"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    }

    /// No stand-in this setup started is alive, and no scratch checkout
    /// is left.
    fn assert_nothing_left(&self, what: &str) {
        for run in self.runs() {
            let pid = run["pid"].as_i64().unwrap();
            assert!(gone(pid), "{what}: act (pid {pid}) is still running");
        }
        assert_eq!(self.scratch_dirs(), Vec::<PathBuf>::new(), "{what}");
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

fn send(signal: &str, pid: u32) {
    let status = Command::new("/bin/kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -{signal} {pid}");
}

fn alive(pid: i64) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The process is gone (it gets a moment: a killed process is reaped by
/// whoever adopted it).
fn gone(pid: i64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Wait for the child, at most `limit`.
fn finish(mut child: Child, limit: Duration) -> Run {
    let begun = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if begun.elapsed() > limit {
            let _ = child.kill();
            panic!("git-land did not end within {limit:?} of the signal");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().unwrap();
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

const SIGNALS: [(&str, i32); 2] = [("INT", 130), ("TERM", 143)];

#[test]
fn a_signal_during_check_stops_act_and_removes_the_scratch_checkout() {
    for (signal, status) in SIGNALS {
        let setup = Setup::new();
        let child = setup.spawn(HANG, &["check", "--json"]);
        wait_for("act to start", || !setup.runs().is_empty());
        assert_eq!(setup.scratch_dirs().len(), 1);
        send(signal, child.id());
        let run = finish(child, Duration::from_secs(60));
        assert_eq!(run.status, status, "SIG{signal}: {}", run.stderr);
        assert_eq!(run.stdout, "", "no verdict is printed");
        assert!(
            run.stderr
                .contains(&format!("interrupted by SIG{signal}; act was stopped")),
            "{}",
            run.stderr
        );
        setup.assert_nothing_left(signal);
        // The log says what happened, and nothing was stored: the next
        // check runs.
        let logs = setup.repo.state_dir().join("logs");
        let log = std::fs::read_dir(&logs)
            .unwrap()
            .flatten()
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .next()
            .expect("a log");
        assert!(
            log.contains(&format!("stopped by git-land, which got SIG{signal}")),
            "{log}"
        );
        let again = setup.land(&["check", "--json"]);
        again.assert_status(0);
        let result: Value = serde_json::from_str(&again.stdout).unwrap();
        assert_eq!(result["cached"], false);
        assert_eq!(setup.runs().len(), 2);
    }
}

#[test]
fn a_second_signal_does_not_wait_for_the_grace_period() {
    // An act that ignores SIGTERM, with a grace period far longer than
    // the test: only the second signal can end this quickly.
    let setup = Setup::new();
    let pids = setup.repo.root().join("pids of the fake");
    let fake = common::write_script(
        &setup.repo.root().join("fake bin"),
        "act",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then echo 'act version 9.9.9'; exit 0; fi\n\
             trap '' TERM\n\
             sleep 600 &\n\
             echo \"$$ $!\" > '{}'\n\
             wait\n",
            pids.display()
        ),
    );
    setup.repo.write_local_config(&format!(
        "[act]\nbinary = {}\nmachine_lock = false\n[act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
        toml_str(&fake)
    ));
    let child = setup
        .repo
        .land_command(setup.repo.path())
        .args(["check"])
        .env("GIT_LAND_ACT_KILL_GRACE_SECONDS", "300")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for("the fake act to start", || pids.is_file());
    let text = loop {
        let text = std::fs::read_to_string(&pids).unwrap();
        if text.split_whitespace().count() == 2 {
            break text;
        }
    };
    send("INT", child.id());
    std::thread::sleep(Duration::from_millis(1500));
    for pid in text.split_whitespace() {
        assert!(
            alive(pid.parse().unwrap()),
            "act ignores SIGTERM: still there"
        );
    }
    send("INT", child.id());
    let run = finish(child, Duration::from_secs(60));
    assert_eq!(run.status, 130, "{}", run.stderr);
    for pid in text.split_whitespace() {
        assert!(gone(pid.parse().unwrap()), "process {pid} survived");
    }
    assert_eq!(setup.scratch_dirs(), Vec::<PathBuf>::new());
}

#[test]
fn a_signal_during_work_gives_the_entries_back() {
    for (signal, status) in SIGNALS {
        let setup = Setup::new();
        for name in ["a", "b", "c"] {
            setup
                .repo
                .branch(&format!("agent/{name}"), &[(&format!("{name}.txt"), name)]);
            setup
                .land(&["add", &format!("agent/{name}")])
                .assert_success();
        }
        // Two checks at a time (`concurrency = 2`), both hanging.
        let child = setup.spawn(HANG, &["work"]);
        wait_for("two checks to start", || setup.runs().len() == 2);
        let checking = setup.status()["counts"]["checking"].clone();
        assert_eq!(checking, 2);
        send(signal, child.id());
        let run = finish(child, Duration::from_secs(60));
        assert_eq!(
            run.status, status,
            "SIG{signal}: {}\n{}",
            run.stdout, run.stderr
        );
        assert!(
            run.stderr.contains(&format!("interrupted by SIG{signal}")),
            "{}",
            run.stderr
        );
        setup.assert_nothing_left(signal);
        // The third check was never started; every entry is queued again,
        // with no attempt used up.
        assert_eq!(setup.runs().len(), 2);
        let status_now = setup.status();
        assert_eq!(status_now["counts"]["queued"], 3, "{status_now}");
        assert_eq!(status_now["counts"]["checking"], 0, "{status_now}");
        for name in ["a", "b", "c"] {
            let entry = setup.entry(&format!("agent/{name}"));
            assert_eq!(entry["state"], "queued", "{entry}");
            assert_eq!(entry["attempts"], 0, "{entry}");
        }
        // A later worker has nothing to recover and checks all three.
        let work = setup.land(&["work"]);
        work.assert_success();
        assert!(!work.stdout.contains("recovered"), "{}", work.stdout);
        assert_eq!(setup.status()["counts"]["green"], 3);
    }
}

#[test]
fn a_signal_during_go_leaves_no_batch_behind() {
    for (signal, status) in SIGNALS {
        let setup = Setup::new();
        let mut shas = Vec::new();
        for name in ["a", "b"] {
            let branch = format!("agent/{name}");
            shas.push(
                setup
                    .repo
                    .branch(&branch, &[(&format!("{name}.txt"), name)]),
            );
            setup.land(&["add", &branch]).assert_success();
            setup.land(&["work", "--once"]).assert_success();
            assert_eq!(setup.entry(&branch)["state"], "green");
        }
        let before = setup.status();
        let refs_before = setup
            .repo
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"]);

        // `go` hangs in the run of the merged result.
        let child = setup.spawn(HANG, &["go"]);
        wait_for("the final run to start", || {
            setup
                .runs()
                .iter()
                .any(|run| !shas.iter().any(|sha| run["head"] == sha.as_str()))
        });
        assert_eq!(setup.status()["batches"][0]["state"], "assembling");
        send(signal, child.id());
        let run = finish(child, Duration::from_secs(60));
        assert_eq!(
            run.status, status,
            "SIG{signal}: {}\n{}",
            run.stdout, run.stderr
        );
        assert!(
            run.stderr.contains(&format!("interrupted by SIG{signal}"))
                && run.stderr.contains("no batch was made"),
            "{}",
            run.stderr
        );
        setup.assert_nothing_left(signal);

        // No batch in `assembling`, no integration branch, the pool as
        // it was.
        let after = setup.status();
        assert_eq!(after["batches"][0]["state"], "discarded", "{after}");
        assert_eq!(after["batches"][0]["outcome"], "interrupted", "{after}");
        assert_eq!(after["counts"], before["counts"]);
        assert_eq!(after["pool"], before["pool"]);
        assert_eq!(
            setup
                .repo
                .git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
            refs_before,
            "no ref was created or moved"
        );
        // The next `go` makes the batch.
        let next = setup.land(&["go"]);
        next.assert_success();
        assert!(
            next.stdout.starts_with("batch 2: land/batch-2"),
            "{}",
            next.stdout
        );
        assert_eq!(setup.status()["batches"][0]["state"], "ready");
    }
}
