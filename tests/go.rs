//! Plan 04 through the binary: `git land add`, `work`, `go` and `status`
//! with the real verdict engine and the scripted stand-in for `act`
//! (`tests/standins/README.md`). The stand-in's rules file keys the
//! outcome on the **merged** content, which is what makes "green alone,
//! red together" testable.
//!
//! `tests/batch.rs`, `tests/bisect.rs` and `tests/triggers.rs` cover the
//! same logic with a scripted checker in place of the engine.

mod common;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, Run, TestRepo, BASE_TIME};
use serde_json::{json, Value};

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

const OFF: &str = "max_commits = 0\nmax_lines = 0\nmax_age_hours = 0\n";

/// Red when both clash files are in the working tree `act` runs in.
const CLASH_RULES: &str = r#"{
  "rules": [
    {
      "when": {"file_exists": ["clash-a.txt", "clash-b.txt"]},
      "scenario": {"jobs": {"test": {"result": "failure", "step": "Run tests"}}}
    }
  ],
  "default": "auto-pass"
}"#;

/// Docker "goes down" for the merge of a and b; each alone is fine.
const UNKNOWN_RULES: &str = r#"{
  "rules": [
    {"when": {"file_exists": ["a.txt", "b.txt"]}, "scenario": "auto-docker-down"}
  ],
  "default": "auto-pass"
}"#;

struct Setup {
    repo: TestRepo,
    origin: PathBuf,
    log: PathBuf,
    rules: PathBuf,
}

impl Setup {
    /// A repository whose `develop` has the workflow, with a bare origin,
    /// configured to use the stand-in. `batch` is the body of `[batch]`.
    fn new(batch: &str) -> Setup {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        let origin = repo.add_origin();
        let setup = Setup {
            log: repo.root().join("act calls.jsonl"),
            rules: repo.root().join("act rules.json"),
            origin,
            repo,
        };
        setup.configure(batch);
        setup
    }

    fn configure(&self, batch: &str) {
        self.repo.write_local_config(&format!(
            "[act]\nbinary = {}\nconcurrency = 2\nmachine_lock = false\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n\
             [batch]\n{batch}",
            toml_str(act_standin())
        ));
    }

    fn rules(&self, rules: &str) {
        std::fs::write(&self.rules, rules).unwrap();
    }

    fn env(&self, scenario: &str) -> Vec<(String, String)> {
        let mut env = vec![
            ("ACT_STANDIN_SCENARIO".to_string(), scenario.to_string()),
            (
                "ACT_STANDIN_LOG".to_string(),
                self.log.to_str().unwrap().to_string(),
            ),
        ];
        if self.rules.is_file() {
            env.push((
                "ACT_STANDIN_RULES".to_string(),
                self.rules.to_str().unwrap().to_string(),
            ));
        }
        env
    }

    /// `git land <args>` with every job passing unless the rules say
    /// otherwise, optionally with the clock pinned.
    fn land_at(&self, now: Option<i64>, args: &[&str]) -> Run {
        let mut env = self.env("auto-pass");
        if let Some(now) = now {
            env.push(("GIT_LAND_NOW".to_string(), now.to_string()));
        }
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.repo.land_with(self.repo.path(), args, &env)
    }

    fn land(&self, args: &[&str]) -> Run {
        self.land_at(None, args)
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

    /// `agent/<name>` from `develop` with one commit adding `<name>.txt`.
    fn branch(&self, name: &str) -> String {
        self.repo
            .branch(&format!("agent/{name}"), &[(&format!("{name}.txt"), name)])
    }

    /// Create the branches, queue them and let the worker check them, one
    /// at a time: the pool is ordered by when a branch turned green, and
    /// with `concurrency = 2` a single `work` over all of them would let
    /// two finish in either order.
    fn pooled(&self, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .map(|name| {
                let branch = format!("agent/{name}");
                let sha = self.branch(name);
                self.land(&["add", &branch]).assert_success();
                let work = self.land(&["work", "--once"]);
                work.assert_success();
                assert_eq!(
                    self.entry(&branch)["state"],
                    "green",
                    "{}\n{}",
                    work.stdout,
                    work.stderr
                );
                sha
            })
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

    /// The stand-in's invocation log: the heads of the `run` lines.
    fn run_heads(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a JSON log line"))
            .filter(|line| line["kind"] == "run")
            .map(|line| line["head"].as_str().unwrap_or("").to_string())
            .collect()
    }

    fn runs_of(&self, head: &str) -> usize {
        self.run_heads().iter().filter(|h| *h == head).count()
    }

    fn standin_pids(&self) -> Vec<u64> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["kind"] == "run")
            .filter_map(|line| line["pid"].as_u64())
            .collect()
    }

    fn origin_refs(&self) -> String {
        self.repo.git_in(
            &self.origin,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }

    fn has_branch(&self, name: &str) -> bool {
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

    /// Second parents along the first-parent chain of `rev`, newest first.
    fn merged_into(&self, rev: &str) -> Vec<String> {
        self.repo
            .git(&["log", "--first-parent", "--merges", "--format=%P", rev])
            .lines()
            .filter_map(|line| line.split(' ').nth(1).map(str::to_string))
            .collect()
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

fn finish(child: Child) -> Run {
    let output = child.wait_with_output().unwrap();
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn kill(pid: u64) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

#[test]
fn go_on_an_empty_pool_says_so_and_makes_no_batch() {
    let setup = Setup::new(OFF);
    // No state at all: nothing is created either.
    std::fs::remove_file(setup.repo.state_dir().join("config.local.toml")).unwrap();
    std::fs::remove_dir(setup.repo.state_dir()).unwrap();
    for args in [&["go"][..], &["go", "--dry-run"]] {
        let run = setup.land(args);
        run.assert_status(1);
        assert_eq!(
            run.stdout,
            "nothing to batch: the pool is empty (no branch is green and waiting)\n"
        );
        assert_eq!(run.stderr, "");
    }
    assert!(!setup.repo.state_dir().exists());

    // With a queue that has nothing green in it.
    setup.configure(OFF);
    setup.branch("a");
    setup.land(&["add", "agent/a"]).assert_success();
    let run = setup.land(&["go"]);
    run.assert_status(1);
    assert!(run.stdout.starts_with("nothing to batch"), "{}", run.stdout);
    let json = setup.land(&["go", "--json"]);
    json.assert_status(1);
    let value: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(value["status"], "empty-pool");
    assert_eq!(value["ready"], false);
    assert_eq!(value["batch"], Value::Null);
    assert_eq!(setup.status()["batches"], json!([]));
    assert!(setup.run_heads().is_empty());
}

#[test]
fn five_green_branches_go_into_one_batch() {
    let setup = Setup::new(OFF);
    let shas = setup.pooled(&["a", "b", "c", "d", "e"]);
    let origin_before = setup.origin_refs();
    assert_eq!(setup.run_heads().len(), 5);
    // The worker checks two at a time, so the pool order (by the moment
    // each turned green) is whatever the checks made it.
    let pool: Vec<String> = setup.status()["pool"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["commit"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(pool.len(), 5);

    let run = setup.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout
            .starts_with("batch 1: land/batch-1 on origin/develop ("),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("trigger:   manual"), "{}", run.stdout);
    assert!(
        run.stdout.contains("final run: green (jobs: 1 green)"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("result:    ready: 5 branches merged and verified green"),
        "{}",
        run.stdout
    );
    for (name, sha) in ["a", "b", "c", "d", "e"].iter().zip(&shas) {
        let line = format!("  merged    agent/{name}  {}", &sha[..7]);
        assert!(
            run.stdout.contains(&line),
            "{line:?} not in\n{}",
            run.stdout
        );
    }

    // In pool order on top of the target, checked once, pushed nowhere.
    let mut expected = pool.clone();
    expected.reverse();
    assert_eq!(setup.merged_into("land/batch-1"), expected);
    let head = setup.repo.sha("land/batch-1");
    assert_eq!(setup.run_heads().len(), 6);
    assert_eq!(setup.runs_of(&head), 1);
    assert_eq!(setup.origin_refs(), origin_before);

    let status = setup.status();
    assert_eq!(status["counts"]["batched"], 5);
    assert_eq!(status["pool"], json!([]));
    assert_eq!(status["batches"][0]["state"], "ready");
    assert_eq!(status["batches"][0]["branches"], 5);
    assert_eq!(setup.entry("agent/c")["batch_id"], 1);

    // Nothing is left to batch.
    setup.land(&["go"]).assert_status(1);
}

#[test]
fn a_conflict_is_dropped_and_a_clash_is_bisected() {
    let setup = Setup::new(OFF);
    setup.rules(CLASH_RULES);
    // conflict-a and conflict-b edit the same file.
    setup
        .repo
        .branch("agent/conflict-a", &[("shared.txt", "from a\n")]);
    setup
        .repo
        .branch("agent/conflict-b", &[("shared.txt", "from b\n")]);
    for name in ["conflict-a", "conflict-b"] {
        setup
            .land(&["add", &format!("agent/{name}")])
            .assert_success();
    }
    setup.land(&["work"]).assert_success();
    setup.pooled(&["ok-1", "clash-a", "ok-2", "clash-b"]);
    let pool: Vec<String> = setup.status()["pool"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["branch"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(pool.len(), 6);
    let (first, second) = if pool[0] == "agent/conflict-a" {
        ("agent/conflict-a", "agent/conflict-b")
    } else {
        ("agent/conflict-b", "agent/conflict-a")
    };
    let before = setup.run_heads().len();

    let run = setup.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout.contains("result:    ready: 4 branches"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(&format!("  conflict  {second}")),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("  culprit   agent/clash-b"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("bisect:"), "{}", run.stdout);

    // The conflicting branch is held and reported like red.
    let conflict = setup.entry(second);
    assert_eq!(conflict["state"], "conflict");
    let reason = conflict["reason"].as_str().unwrap();
    assert!(reason.contains("merge conflict"), "{reason}");
    assert!(reason.contains(first), "{reason}");

    // Bisect names the later clash branch and the ones it was merged with.
    let culprit = setup.entry("agent/clash-b");
    assert_eq!(culprit["state"], "red");
    assert_eq!(culprit["verdict"], "green", "it was green on its own");
    let reason = culprit["reason"].as_str().unwrap();
    assert!(reason.starts_with("fails in combination with "), "{reason}");
    assert!(reason.contains("agent/clash-a"), "{reason}");
    assert_eq!(culprit["failing_step"], "Run tests");
    let detail = setup.land(&["status", "agent/clash-b"]);
    assert!(
        detail.stdout.contains("failing step:  Run tests"),
        "{}",
        detail.stdout
    );

    // The rest of the batch survives.
    for name in [first, "agent/ok-1", "agent/clash-a", "agent/ok-2"] {
        assert_eq!(setup.entry(name)["state"], "batched", "{name}");
    }
    let merged = setup.merged_into("land/batch-1");
    assert_eq!(merged.len(), 4);
    assert!(!merged.contains(&setup.repo.sha("agent/clash-b")));
    assert!(!setup
        .repo
        .git(&["ls-tree", "--name-only", "land/batch-1"])
        .contains("clash-b.txt"));

    // No merged tree was run twice, except the red that was confirmed.
    let heads: Vec<String> = setup.run_heads()[before..].to_vec();
    let mut counts = std::collections::HashMap::new();
    for head in &heads {
        *counts.entry(head.clone()).or_insert(0) += 1;
    }
    let repeated: Vec<_> = counts.values().filter(|count| **count > 1).collect();
    assert_eq!(repeated, [&2], "{heads:?}");
    assert_eq!(setup.runs_of(&setup.repo.sha("land/batch-1")), 1);
}

#[test]
fn a_dry_run_leaves_the_remote_and_the_queue_untouched() {
    let setup = Setup::new(OFF);
    setup.rules(CLASH_RULES);
    setup.pooled(&["ok-1", "clash-a", "clash-b"]);
    let now = BASE_TIME + 900_000_000;
    let status = |setup: &Setup| {
        let run = setup.land_at(Some(now), &["status", "--json"]);
        run.assert_success();
        serde_json::from_str::<Value>(&run.stdout).unwrap()
    };
    let before = status(&setup);
    let origin_before = setup.origin_refs();
    let refs_before = setup
        .repo
        .git(&["for-each-ref", "refs/heads/agent/", "refs/remotes/"]);

    let run = setup.land(&["go", "--dry-run"]);
    run.assert_success();
    assert!(
        run.stdout
            .starts_with("batch 1 (dry run): land/batch-1 on origin/develop ("),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("  merged    agent/ok-1"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("  merged    agent/clash-a"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("  culprit   agent/clash-b"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("final run: green"), "{}", run.stdout);
    assert!(
        run.stdout.contains("result:    would be ready: 2 branches"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains(
            "dry run:   nothing was pushed and the queue is unchanged; look at the merge with `git log land/batch-1`"
        ),
        "{}",
        run.stdout
    );

    // Remote untouched, agents' branches untouched, queue identical.
    assert_eq!(setup.origin_refs(), origin_before);
    assert_eq!(
        setup
            .repo
            .git(&["for-each-ref", "refs/heads/agent/", "refs/remotes/"]),
        refs_before
    );
    let after = status(&setup);
    assert_eq!(after["entries"], before["entries"]);
    assert_eq!(after["counts"], before["counts"]);
    assert_eq!(after["pool"], before["pool"]);
    assert_eq!(after["batches"][0]["state"], "dry-run");
    assert_eq!(after["batches"][0]["dry_run"], true);
    // The integration branch is kept for inspection.
    assert!(setup.has_branch("land/batch-1"));
    assert_eq!(setup.merged_into("land/batch-1").len(), 2);

    // `--json` says the same, and a real run afterwards is unaffected.
    let run = setup.land(&["go", "--dry-run", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["status"], "finished");
    assert_eq!(value["ready"], true);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["batch"]["state"], "dry-run");
    assert_eq!(value["batch"]["branch"], "land/batch-2");
    assert_eq!(value["members"][2]["outcome"], "dropped-clash");
    assert_eq!(value["members"][2]["applied"], false);
    assert_eq!(status(&setup)["entries"], before["entries"]);

    let real = setup.land(&["go"]);
    real.assert_success();
    assert!(
        real.stdout.starts_with("batch 3: land/batch-3"),
        "{}",
        real.stdout
    );
    assert_eq!(setup.entry("agent/clash-b")["state"], "red");
    assert_eq!(setup.entry("agent/ok-1")["batch_id"], 3);
    assert_eq!(setup.origin_refs(), origin_before);
}

#[test]
fn a_final_run_that_stays_unknown_exits_2_and_loses_nothing() {
    let setup = Setup::new(OFF);
    setup.rules(UNKNOWN_RULES);
    setup.pooled(&["a", "b"]);
    let before = setup.run_heads().len();

    let run = setup.land(&["go"]);
    run.assert_status(2);
    assert!(run.stdout.contains("final run: unknown"), "{}", run.stdout);
    assert!(
        run.stdout.contains("result:    no batch:"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("twice"), "{}", run.stdout);
    assert!(run.stdout.contains("  in pool   agent/a"), "{}", run.stdout);

    // Run twice (the retry), then given up: pool intact, no branch.
    let heads = setup.run_heads()[before..].to_vec();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert_eq!(heads[0], heads[1]);
    let status = setup.status();
    assert_eq!(status["counts"]["green"], 2);
    assert_eq!(status["pool"].as_array().unwrap().len(), 2);
    assert_eq!(status["batches"][0]["state"], "failed-local");
    assert_eq!(status["batches"][0]["outcome"], "unknown");
    assert!(!setup.has_branch("land/batch-1"));

    // Docker is back: the same pool makes a batch.
    setup.rules(r#"{"default": "auto-pass"}"#);
    setup.land(&["go"]).assert_success();
    assert!(setup.has_branch("land/batch-2"));
}

#[test]
fn the_commit_trigger_closes_the_batch_when_the_worker_stores_a_verdict() {
    let setup = Setup::new("max_commits = 3\nmax_lines = 0\nmax_age_hours = 0\n");
    for name in ["a", "b"] {
        setup.branch(name);
        setup
            .land(&["add", &format!("agent/{name}")])
            .assert_success();
    }
    let work = setup.land(&["work"]);
    work.assert_success();
    assert!(!work.stderr.contains("trigger reached"), "{}", work.stderr);
    assert_eq!(setup.status()["batches"], json!([]), "two commits of three");
    assert_eq!(
        setup.status()["triggers"]["commits"],
        json!({"count": 2, "limit": 3})
    );

    // The third commit turns green: no `go` needed.
    setup.branch("c");
    setup.land(&["add", "agent/c"]).assert_success();
    let work = setup.land(&["work"]);
    work.assert_success();
    assert!(
        work.stderr.contains("trigger reached (commits 3/3)"),
        "{}",
        work.stderr
    );
    assert!(work.stderr.contains("batch 1 is ready"), "{}", work.stderr);
    let status = setup.status();
    assert_eq!(status["batches"][0]["state"], "ready");
    assert_eq!(status["batches"][0]["trigger"], "commits");
    assert_eq!(status["batches"][0]["branches"], 3);
    assert_eq!(status["counts"]["batched"], 3);
    assert!(setup.has_branch("land/batch-1"));
}

#[test]
fn the_time_trigger_fires_on_the_next_add_with_the_clock_past_the_age() {
    let setup = Setup::new("max_commits = 0\nmax_lines = 0\nmax_age_hours = 6\n");
    let t = BASE_TIME + 500_000;
    setup.branch("a");
    setup.land_at(Some(t), &["add", "agent/a"]).assert_success();
    setup.land_at(Some(t), &["work"]).assert_success();
    assert_eq!(setup.entry("agent/a")["state"], "green");

    // One second before the age nothing happens.
    setup.branch("b");
    let early = setup.land_at(Some(t + 6 * 3600 - 1), &["add", "agent/b"]);
    early.assert_success();
    assert!(
        !early.stderr.contains("trigger reached"),
        "{}",
        early.stderr
    );
    assert!(!setup.has_branch("land/batch-1"));

    // At the age, any add closes the batch.
    setup.branch("c");
    let run = setup.land_at(Some(t + 6 * 3600), &["add", "agent/c"]);
    run.assert_success();
    assert!(
        run.stderr.contains("trigger reached (age 6h/6h)"),
        "{}",
        run.stderr
    );
    let status = setup.status();
    assert_eq!(status["batches"][0]["state"], "ready");
    assert_eq!(status["batches"][0]["trigger"], "time");
    assert_eq!(status["batches"][0]["branches"], 1);
    assert_eq!(setup.entry("agent/a")["state"], "batched");
    assert_eq!(setup.entry("agent/b")["state"], "queued");
}

#[test]
fn several_processes_evaluating_the_triggers_make_exactly_one_batch() {
    let setup = Setup::new(OFF);
    setup.pooled(&["a", "b", "c"]);
    for i in 0..5 {
        setup.branch(&format!("new-{i}"));
    }
    // The threshold is reached; five `add`s notice at the same time.
    setup.configure("max_commits = 3\nmax_lines = 0\nmax_age_hours = 0\n");
    let slow = r#"{"default": "success", "sleep_seconds": 2}"#;
    let children: Vec<Child> = (0..5)
        .map(|i| setup.spawn(slow, &["add", &format!("agent/new-{i}")]))
        .collect();
    let runs: Vec<Run> = children.into_iter().map(finish).collect();
    for run in &runs {
        run.assert_success();
    }
    let assembled = runs
        .iter()
        .filter(|run| run.stderr.contains("trigger reached"))
        .count();
    assert_eq!(assembled, 1, "exactly one process assembles");

    let status = setup.status();
    let batches = status["batches"].as_array().unwrap();
    assert_eq!(batches.len(), 1, "{batches:?}");
    assert_eq!(batches[0]["state"], "ready");
    assert_eq!(batches[0]["branches"], 3);
    assert_eq!(status["counts"]["batched"], 3);
    assert_eq!(status["counts"]["queued"], 5);
    assert_eq!(setup.runs_of(&setup.repo.sha("land/batch-1")), 1);
}

#[test]
fn a_killed_assembly_is_recovered_by_the_next_one() {
    let setup = Setup::new(OFF);
    let shas = setup.pooled(&["a", "b"]);
    let before = setup.status();

    // `go` hangs in its final run and is killed.
    let hang = r#"{"default": "success", "sleep_seconds": 600}"#;
    let child = setup.spawn(hang, &["go"]);
    wait_for("the final run to start", || {
        setup.run_heads().iter().any(|head| !shas.contains(head))
    });
    assert_eq!(setup.status()["batches"][0]["state"], "assembling");
    kill(u64::from(child.id()));
    let dead = finish(child);
    assert_ne!(dead.status, 0);
    for pid in setup.standin_pids() {
        kill(pid);
    }

    // Nothing was lost: the entries are still pooled, no branch appeared.
    let after = setup.status();
    assert_eq!(after["counts"], before["counts"]);
    assert_eq!(after["pool"], before["pool"]);
    assert!(!setup.has_branch("land/batch-1"));

    // The next assembly discards the leftover and makes its own batch.
    let run = setup.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout.starts_with("batch 2: land/batch-2"),
        "{}",
        run.stdout
    );
    let status = setup.status();
    let batches = status["batches"].as_array().unwrap();
    assert_eq!(batches[0]["id"], 2);
    assert_eq!(batches[0]["state"], "ready");
    assert_eq!(batches[1]["id"], 1);
    assert_eq!(batches[1]["state"], "discarded");
    assert_eq!(batches[1]["outcome"], "interrupted");
    assert_eq!(status["counts"]["batched"], 2);
    let scratch: Vec<_> = std::fs::read_dir(setup.repo.state_dir().join("worktrees"))
        .unwrap()
        .collect();
    assert!(scratch.is_empty(), "{scratch:?}");
}

#[test]
fn go_works_from_an_agents_worktree_and_leaves_it_alone() {
    let setup = Setup::new(OFF);
    let worktree = setup.repo.add_worktree("agent one", "agent/w");
    setup
        .repo
        .commit_file(&worktree, "w.txt", "committed\n", "work on w");
    setup.land(&["add", "agent/w"]).assert_success();
    setup.land(&["work"]).assert_success();
    std::fs::write(worktree.join("w.txt"), "uncommitted edit\n").unwrap();
    let before = setup.repo.git_in(
        &worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    );

    let env = setup.env("auto-pass");
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let run = setup.repo.land_with(&worktree, &["go"], &env);
    run.assert_success();
    assert!(run.stdout.contains("  merged    agent/w"), "{}", run.stdout);
    assert_eq!(
        std::fs::read_to_string(worktree.join("w.txt")).unwrap(),
        "uncommitted edit\n"
    );
    assert_eq!(
        setup.repo.git_in(
            &worktree,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        before
    );
    assert_eq!(
        setup.repo.git(&["show", "land/batch-1:w.txt"]),
        "committed",
        "the commit was merged, not the working tree"
    );
}
