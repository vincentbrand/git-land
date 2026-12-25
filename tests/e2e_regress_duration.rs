//! Regression test from the end-to-end validation (plan 07, run 9).
//!
//! With `act.concurrency = 2` and the machine lock, the second of two
//! checks waits for the first. That wait was part of the check's
//! `duration_ms`, so `git land report` showed 89 s of "local compute" for
//! eight checks whose `act` runs took 35 s together.

mod common;

use std::fs::OpenOptions;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, TestRepo};
use serde_json::Value;

const WORKFLOW: &str = "name: CI
on: [pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
";

#[test]
fn time_spent_waiting_for_the_machine_lock_is_not_part_of_the_check_duration() {
    let repo = TestRepo::new();
    repo.commit_files(
        repo.path(),
        &[(".github/workflows/ci.yml", WORKFLOW)],
        "add the workflow",
    );
    repo.write_local_config(&format!(
        "[act]\nbinary = {}\nmachine_lock = true\n[act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
        toml_str(act_standin())
    ));
    // A freshly built binary can take long to start the first time.
    repo.land(&["--version"]).assert_success();

    // Another check on this machine "runs act": the lock is held.
    let lock_dir = tempfile::tempdir().unwrap();
    let lock_path = lock_dir.path().join("act.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock.lock().unwrap();

    let started = Instant::now();
    let child = repo
        .land_command(repo.path())
        .args(["check", "--json"])
        .env("ACT_STANDIN_SCENARIO", "auto-pass")
        .env("GIT_LAND_MACHINE_LOCK", &lock_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn git-land");
    // Long enough that work done before the lock is even asked for (start-up,
    // the leftover-container sweep) cannot blur the result on a busy machine.
    std::thread::sleep(Duration::from_secs(10));
    lock.unlock().unwrap();
    let output = child.wait_with_output().unwrap();
    let wall = started.elapsed();

    assert_eq!(output.status.code(), Some(0));
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(result["verdict"], "green");
    assert_eq!(result["cached"], false);
    let duration = Duration::from_millis(result["duration_ms"].as_u64().unwrap());
    assert!(
        wall >= Duration::from_secs(10),
        "the check did not wait for the lock (wall time {wall:?})"
    );
    // The stand-in answers at once; everything above that was the wait.
    assert!(
        duration + Duration::from_secs(5) < wall,
        "duration_ms is {duration:?} of {wall:?} wall time: the wait for the machine lock was counted"
    );
}
