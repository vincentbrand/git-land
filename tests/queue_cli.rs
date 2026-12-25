//! `git land add`, `remove` and `status` through the binary, against
//! throwaway repositories. No `act` involved: where a test needs an entry
//! with a verdict it writes one through the library, exactly as the
//! worker would.

mod common;

use std::path::PathBuf;
use std::process::Stdio;

use common::{TestRepo, BASE_TIME};
use git_land::clock::Clock;
use git_land::engine::{CheckResult, JobResult, Verdict};
use git_land::queue::{Queue, State, WorkerId};
use git_land::state::StateDir;
use serde_json::Value;

const NOW: i64 = BASE_TIME + 86_400;

/// The repository's queue, opened the way the tool opens it.
fn queue(repo: &TestRepo, now: i64) -> Queue {
    Queue::new(
        StateDir::new(repo.state_dir()).open_db().unwrap(),
        Clock::fixed(now),
    )
}

fn job(name: &str, verdict: Verdict, step: Option<&str>, reason: Option<&str>) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{name}"),
        name: name.to_string(),
        verdict,
        reason: reason.map(str::to_string),
        failed_step: step.map(str::to_string),
        duration_ms: 900,
    }
}

/// Give the queued entry of `branch` a verdict, as a worker would.
fn check(repo: &TestRepo, branch: &str, verdict: Verdict, now: i64) {
    let queue = queue(repo, now);
    let worker = WorkerId {
        token: "1-test-0".to_string(),
        pid: 1,
    };
    let claim = queue.next_queued(&worker).unwrap().expect("a queued entry");
    assert_eq!(claim.branch, branch);
    let mut jobs = vec![job("lint", Verdict::Green, None, None)];
    match verdict {
        Verdict::Green => {}
        Verdict::Red => jobs.push(job(
            "test",
            Verdict::Red,
            Some("Run tests"),
            Some("exit code 1"),
        )),
        Verdict::Unknown => jobs.push(job(
            "mac",
            Verdict::Unknown,
            None,
            Some("runner macos-latest is not available locally"),
        )),
    }
    let result = CheckResult {
        commit: claim.commit.clone(),
        tree: repo.git(&["rev-parse", &format!("{}^{{tree}}", claim.commit)]),
        verdict,
        jobs,
        log_path: repo.state_dir().join("logs").join("check 1.log"),
        cached: false,
        duration_ms: 1800,
    };
    queue
        .record_verdict(&claim, &result)
        .unwrap()
        .require()
        .unwrap();
}

fn status_json(repo: &TestRepo, now: i64, extra: &[&str]) -> Value {
    let mut args = vec!["status", "--json"];
    args.extend_from_slice(extra);
    let run = repo.land_at(now, &args);
    run.assert_success();
    serde_json::from_str(&run.stdout)
        .unwrap_or_else(|err| panic!("status --json is not JSON ({err}):\n{}", run.stdout))
}

fn entry<'a>(status: &'a Value, branch: &str) -> &'a Value {
    status["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["branch"] == branch)
        .unwrap_or_else(|| panic!("{branch} not in {status}"))
}

// ---- add -------------------------------------------------------------------

#[test]
fn add_queues_a_named_branch_at_its_commit() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("one.txt", "1\n")]);
    let run = repo.land_at(NOW, &["add", "agent/one"]);
    run.assert_success();
    assert_eq!(run.stdout, format!("queued agent/one at {}\n", &sha[..7]));
    assert_eq!(run.stderr, "");

    let status = status_json(&repo, NOW + 30, &[]);
    let entry = entry(&status, "agent/one");
    assert_eq!(entry["commit"], sha.as_str());
    assert_eq!(entry["state"], "queued");
    assert_eq!(entry["verdict"], Value::Null);
    assert_eq!(entry["age_seconds"], 30);
    assert_eq!(entry["added_at"], "2026-01-02T00:00:00Z");

    // `refs/heads/` is accepted and means the same branch.
    let again = repo.land_at(NOW + 60, &["add", "refs/heads/agent/one"]);
    again.assert_success();
    assert!(again.stdout.contains("nothing to do"), "{}", again.stdout);
    assert_eq!(
        status_json(&repo, NOW, &[])["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn add_without_a_branch_takes_the_current_one() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    let sha = repo.commit_file(&worktree, "one.txt", "1\n", "work");
    // From a subdirectory of a linked worktree.
    let sub = worktree.join("some dir");
    std::fs::create_dir_all(&sub).unwrap();
    let run = repo.land_in(&sub, &["add"]);
    run.assert_success();
    assert_eq!(run.stdout, format!("queued agent/one at {}\n", &sha[..7]));

    // The main checkout sees the same queue.
    let status = status_json(&repo, NOW, &[]);
    assert_eq!(entry(&status, "agent/one")["commit"], sha.as_str());
}

#[test]
fn add_refuses_what_cannot_be_queued_and_creates_no_state() {
    let repo = TestRepo::new();
    repo.branch("land/batch-3", &[("b.txt", "b\n")]);
    repo.branch("land/other", &[("o.txt", "o\n")]);
    let detached = repo.root().join("work trees").join("detached");
    repo.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        detached.to_str().unwrap(),
        "develop",
    ]);

    let cases: [(&[&str], &std::path::Path, &str); 6] = [
        (&["add", "agent/nope"], repo.path(), "does not exist"),
        (&["add", "develop"], repo.path(), "target branch"),
        // On develop, without naming a branch.
        (&["add"], repo.path(), "target branch"),
        (&["add", "land/batch-3"], repo.path(), "integration branch"),
        (&["add", "land/other"], repo.path(), "integration branch"),
        (&["add"], &detached, "HEAD is detached"),
    ];
    for (args, dir, expect) in cases {
        let run = repo.land_in(dir, args);
        assert_eq!(run.status, 4, "{args:?}: {}", run.stderr);
        assert!(run.stderr.contains(expect), "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.starts_with("git-land: error: "),
            "{}",
            run.stderr
        );
        assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
        assert_eq!(run.stdout, "");
    }
    assert!(
        !repo.state_dir().exists(),
        "a refused add must not create state"
    );
}

#[test]
fn a_tag_or_remote_branch_of_that_name_is_not_a_branch() {
    let repo = TestRepo::new();
    repo.git(&["tag", "v1"]);
    let run = repo.land(&["add", "v1"]);
    run.assert_status(4);
    assert!(
        run.stderr.contains("branch `v1` does not exist"),
        "{}",
        run.stderr
    );
}

#[test]
fn adding_the_same_commit_again_changes_nothing() {
    let repo = TestRepo::new();
    repo.branch("agent/one", &[("one.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/one"]).assert_success();
    let before = status_json(&repo, NOW + 500, &[]);

    let run = repo.land_at(NOW + 100, &["add", "agent/one"]);
    run.assert_success();
    assert!(
        run.stdout.contains("agent/one is already in the queue at")
            && run.stdout.contains("(queued); nothing to do"),
        "{}",
        run.stdout
    );
    assert_eq!(status_json(&repo, NOW + 500, &[]), before);

    // Also with a verdict: a red entry is not checked again at the same
    // commit, however often it is added.
    check(&repo, "agent/one", Verdict::Red, NOW + 200);
    let red = status_json(&repo, NOW + 500, &[]);
    assert_eq!(entry(&red, "agent/one")["state"], "red");
    let run = repo.land_at(NOW + 300, &["add", "agent/one"]);
    run.assert_success();
    assert!(
        run.stdout.contains("(red); nothing to do"),
        "{}",
        run.stdout
    );
    assert_eq!(status_json(&repo, NOW + 500, &[]), red);
}

#[test]
fn a_moved_branch_is_queued_again_at_the_new_commit() {
    let repo = TestRepo::new();
    let first = repo.branch("agent/one", &[("one.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/one"]).assert_success();

    // Moved while still queued.
    let second = repo.branch("agent/one", &[("one.txt", "2\n")]);
    let run = repo.land_at(NOW + 10, &["add", "agent/one"]);
    run.assert_success();
    assert_eq!(
        run.stdout,
        format!(
            "queued agent/one at {} (was queued at {})\n",
            &second[..7],
            &first[..7]
        )
    );

    // Red, then fixed and re-added.
    check(&repo, "agent/one", Verdict::Red, NOW + 20);
    let third = repo.branch("agent/one", &[("one.txt", "3\n")]);
    let run = repo.land_at(NOW + 30, &["add", "agent/one"]);
    run.assert_success();
    assert_eq!(
        run.stdout,
        format!(
            "queued agent/one at {} (was red at {})\n",
            &third[..7],
            &second[..7]
        )
    );
    let status = status_json(&repo, NOW + 30, &[]);
    let entry = entry(&status, "agent/one");
    assert_eq!(entry["commit"], third.as_str());
    assert_eq!(entry["state"], "queued");
    assert_eq!(entry["verdict"], Value::Null);
    assert_eq!(entry["reason"], Value::Null);
    assert_eq!(entry["failing_job"], Value::Null);
    assert_eq!(entry["log_path"], Value::Null);
    assert_eq!(status["entries"].as_array().unwrap().len(), 1);
}

#[test]
fn status_notices_a_moved_branch_without_an_add() {
    let repo = TestRepo::new();
    repo.branch("agent/green", &[("g.txt", "1\n")]);
    repo.branch("agent/red", &[("r.txt", "1\n")]);
    repo.branch("agent/still", &[("s.txt", "1\n")]);
    for branch in ["agent/green", "agent/red", "agent/still"] {
        repo.land_at(NOW, &["add", branch]).assert_success();
    }
    check(&repo, "agent/green", Verdict::Green, NOW + 1);
    check(&repo, "agent/red", Verdict::Red, NOW + 2);
    check(&repo, "agent/still", Verdict::Green, NOW + 3);

    let green = repo.branch("agent/green", &[("g.txt", "2\n")]);
    let red = repo.branch("agent/red", &[("r.txt", "2\n")]);

    let run = repo.land_at(NOW + 60, &["status", "--json"]);
    run.assert_success();
    assert!(
        run.stderr.contains("agent/green moved from")
            && run.stderr.contains("was green, queued again")
            && run.stderr.contains("agent/red moved from"),
        "{}",
        run.stderr
    );
    let status: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(entry(&status, "agent/green")["state"], "queued");
    assert_eq!(entry(&status, "agent/green")["commit"], green.as_str());
    assert_eq!(entry(&status, "agent/green")["verdict"], Value::Null);
    assert_eq!(entry(&status, "agent/red")["state"], "queued");
    assert_eq!(entry(&status, "agent/red")["commit"], red.as_str());
    assert_eq!(entry(&status, "agent/still")["state"], "green");
    assert_eq!(status["counts"]["queued"], 2);
    assert_eq!(status["counts"]["green"], 1);

    // The stale green one is out of the pool.
    let pool = queue(&repo, NOW + 60).pool().unwrap();
    assert_eq!(pool.len(), 1);
    assert_eq!(pool[0].branch, "agent/still");
}

#[test]
fn a_deleted_branch_leaves_the_queue() {
    let repo = TestRepo::new();
    repo.branch("agent/gone", &[("g.txt", "1\n")]);
    repo.branch("agent/stays", &[("s.txt", "1\n")]);
    repo.land(&["add", "agent/gone"]).assert_success();
    repo.land(&["add", "agent/stays"]).assert_success();
    repo.git(&["branch", "-D", "agent/gone"]);

    let run = repo.land(&["status"]);
    run.assert_success();
    assert!(
        run.stderr
            .contains("agent/gone no longer exists: removed from the queue (was queued)"),
        "{}",
        run.stderr
    );
    assert!(!run.stdout.contains("agent/gone"), "{}", run.stdout);
    assert!(run.stdout.contains("agent/stays"), "{}", run.stdout);
}

#[test]
fn ten_adds_at_the_same_moment_make_one_consistent_queue() {
    let repo = TestRepo::new();
    let mut expected = Vec::new();
    for n in 0..10 {
        let branch = format!("agent/b{n}");
        let sha = repo.branch(&branch, &[(&format!("f{n}.txt"), "x\n")]);
        expected.push((branch, sha));
    }
    // No state directory yet: the processes also race to create it and to
    // run the migrations. Every branch is added by two processes at once.
    assert!(!repo.state_dir().exists());
    let children: Vec<_> = (0..20)
        .map(|n| {
            repo.land_command(repo.path())
                .args(["add", &format!("agent/b{}", n % 10)])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn git-land")
        })
        .collect();
    let mut queued = 0;
    let mut unchanged = 0;
    for child in children {
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "add failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if stdout.starts_with("queued ") {
            queued += 1;
        } else if stdout.contains("nothing to do") {
            unchanged += 1;
        }
    }
    assert_eq!(
        (queued, unchanged),
        (10, 10),
        "each branch queued exactly once"
    );

    let status = status_json(&repo, NOW, &[]);
    let entries = status["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 10);
    assert_eq!(status["counts"]["queued"], 10);
    for (branch, sha) in &expected {
        let entry = entry(&status, branch);
        assert_eq!(entry["commit"], sha.as_str());
        assert_eq!(entry["state"], "queued");
    }
    // Ten distinct rows, each claimable exactly once.
    let queue = queue(&repo, NOW);
    let worker = WorkerId {
        token: "1-test-0".to_string(),
        pid: 1,
    };
    let mut claimed = Vec::new();
    while let Some(claim) = queue.next_queued(&worker).unwrap() {
        claimed.push(claim.branch);
    }
    claimed.sort();
    claimed.dedup();
    assert_eq!(claimed.len(), 10);
}

// ---- remove ------------------------------------------------------------------

#[test]
fn remove_takes_a_branch_out_and_leaves_the_branch_alone() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("one.txt", "1\n")]);
    repo.branch("agent/two", &[("two.txt", "2\n")]);

    // Nothing queued yet, no state yet: an error that creates nothing.
    let run = repo.land(&["remove", "agent/one"]);
    run.assert_status(4);
    assert_eq!(
        run.stderr,
        "git-land: error: agent/one is not in the queue\n"
    );
    assert!(!repo.state_dir().exists());

    repo.land(&["add", "agent/one"]).assert_success();
    repo.land(&["add", "agent/two"]).assert_success();
    let run = repo.land(&["remove", "agent/one"]);
    run.assert_success();
    assert_eq!(
        run.stdout,
        format!(
            "removed agent/one from the queue (was queued at {})\n",
            &sha[..7]
        )
    );
    let status = status_json(&repo, NOW, &[]);
    assert_eq!(status["entries"].as_array().unwrap().len(), 1);
    assert_eq!(status["entries"][0]["branch"], "agent/two");
    assert_eq!(repo.sha("agent/one"), sha, "the branch itself is untouched");

    repo.land(&["remove", "agent/one"]).assert_status(4);
    // And it can be queued again.
    repo.land(&["add", "agent/one"]).assert_success();
    assert_eq!(
        status_json(&repo, NOW, &[])["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn a_batched_branch_cannot_be_removed_or_re_added() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("one.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/one"]).assert_success();
    check(&repo, "agent/one", Verdict::Green, NOW + 1);
    queue(&repo, NOW + 2)
        .set_batched("agent/one", &sha, 7)
        .unwrap()
        .require()
        .unwrap();

    let run = repo.land(&["remove", "agent/one"]);
    run.assert_status(4);
    assert!(run.stderr.contains("part of batch 7"), "{}", run.stderr);

    // Same commit: a no-op as always. New commit: refused while in flight.
    repo.land(&["add", "agent/one"]).assert_success();
    repo.branch("agent/one", &[("one.txt", "2\n")]);
    let run = repo.land(&["add", "agent/one"]);
    run.assert_status(4);
    assert!(run.stderr.contains("part of batch 7"), "{}", run.stderr);
    // status leaves it alone too.
    let status = status_json(&repo, NOW + 3, &[]);
    assert_eq!(entry(&status, "agent/one")["state"], "batched");
    assert_eq!(entry(&status, "agent/one")["commit"], sha.as_str());
    assert_eq!(entry(&status, "agent/one")["batch_id"], 7);
}

// ---- status --------------------------------------------------------------------

#[test]
fn status_of_an_untouched_repository_is_empty_and_creates_nothing() {
    let repo = TestRepo::new();
    let run = repo.land(&["status"]);
    run.assert_success();
    assert_eq!(
        run.stdout,
        "the queue is empty\nrunner:    not running (`git land run` starts one)\n"
    );

    let status = status_json(&repo, NOW, &[]);
    assert_eq!(status["entries"], serde_json::json!([]));
    assert_eq!(status["now"], "2026-01-02T00:00:00Z");
    for state in State::ALL {
        assert_eq!(status["counts"][state.as_str()], 0);
    }

    let run = repo.land(&["status", "agent/x"]);
    run.assert_status(4);
    assert!(
        run.stderr.contains("agent/x is not in the queue"),
        "{}",
        run.stderr
    );
    assert!(!repo.state_dir().exists(), "status must not create state");
}

#[test]
fn status_lists_state_verdict_reason_and_age() {
    let repo = TestRepo::new();
    let shas: Vec<String> = ["agent/green", "agent/red", "agent/unknown", "agent/waiting"]
        .iter()
        .map(|branch| {
            let sha = repo.branch(branch, &[("f.txt", branch)]);
            repo.land_at(NOW, &["add", branch]).assert_success();
            sha
        })
        .collect();
    check(&repo, "agent/green", Verdict::Green, NOW + 60);
    check(&repo, "agent/red", Verdict::Red, NOW + 120);
    check(&repo, "agent/unknown", Verdict::Unknown, NOW + 180);

    let run = repo.land_at(NOW + 7200, &["status"]);
    run.assert_success();
    let lines: Vec<Vec<&str>> = run
        .stdout
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        lines[0],
        ["BRANCH", "COMMIT", "STATE", "VERDICT", "AGE", "REASON"]
    );
    assert_eq!(
        lines[1],
        ["agent/green", &shas[0][..7], "green", "green", "1h"]
    );
    assert_eq!(
        lines[2][..5],
        ["agent/red", &shas[1][..7], "red", "red", "1h"]
    );
    assert!(
        run.stdout
            .contains("job `test` failed at step `Run tests`: exit code 1"),
        "{}",
        run.stdout
    );
    assert_eq!(
        lines[3][..5],
        ["agent/unknown", &shas[2][..7], "unknown", "unknown", "1h"]
    );
    assert!(
        run.stdout
            .contains("job `mac`: runner macos-latest is not available locally"),
        "{}",
        run.stdout
    );
    assert_eq!(
        lines[4],
        ["agent/waiting", &shas[3][..7], "queued", "-", "2h"]
    );
    // Plan 04 prints its pool and trigger sections after the table; the
    // queue table itself is the header plus one line per entry.
    assert!(lines.len() >= 5);
    assert!(
        !lines[5..].iter().any(
            |line| line.first().is_some_and(|word| word.starts_with("agent/"))
                && line.len() >= 5
                && ["queued", "checking"].contains(&line[2])
        ),
        "{}",
        run.stdout
    );
}

#[test]
fn status_json_has_a_stable_shape() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/green", &[("g.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/green"]).assert_success();
    check(&repo, "agent/green", Verdict::Green, NOW + 60);

    let status = status_json(&repo, NOW + 100, &[]);
    let top: Vec<&str> = status
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    // Keys are only ever added (plan 04 adds its pool, triggers and
    // batches); these three are the queue's.
    for key in ["counts", "entries", "now"] {
        assert!(top.contains(&key), "{key} missing from {top:?}");
    }
    let mut counts: Vec<&str> = status["counts"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    counts.sort_unstable();
    assert_eq!(
        counts,
        [
            "batched", "checking", "conflict", "green", "landed", "queued", "red", "regular",
            "unknown"
        ]
    );
    assert_eq!(
        status["entries"][0],
        serde_json::json!({
            "branch": "agent/green",
            "commit": sha,
            "state": "green",
            "verdict": "green",
            "reason": null,
            "failing_job": null,
            "failing_step": null,
            "log_path": repo.state_dir().join("logs").join("check 1.log"),
            "held": false,
            "hold_reason": null,
            "batch_id": null,
            "attempts": 1,
            "added_at": "2026-01-02T00:00:00Z",
            "state_changed_at": "2026-01-02T00:01:00Z",
            "green_at": "2026-01-02T00:01:00Z",
            "age_seconds": 40,
            // Plan 05: the PR of the entry's handoff, null without one.
            "pr_number": null,
            "pr_url": null,
            "handoff": null,
            "github": null,
            "handoff_error": null,
        })
    );
}

#[test]
fn status_of_a_red_branch_is_a_report_an_agent_can_act_on() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/red", &[("r.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/red"]).assert_success();
    check(&repo, "agent/red", Verdict::Red, NOW + 60);
    let log = repo.state_dir().join("logs").join("check 1.log");
    assert!(log.to_str().unwrap().contains(' '), "log path has a space");

    let report = status_json(&repo, NOW + 90, &["agent/red"]);
    assert_eq!(report["branch"], "agent/red");
    assert_eq!(report["commit"], sha.as_str());
    assert_eq!(report["state"], "red");
    assert_eq!(report["verdict"], "red");
    assert_eq!(
        report["reason"],
        "job `test` failed at step `Run tests`: exit code 1"
    );
    assert_eq!(report["failing_job"], "ci.yml/test");
    assert_eq!(report["failing_step"], "Run tests");
    assert_eq!(PathBuf::from(report["log_path"].as_str().unwrap()), log);
    assert_eq!(report["age_seconds"], 30);
    let jobs = report["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["name"], "lint");
    assert_eq!(jobs[0]["verdict"], "green");
    assert_eq!(jobs[1]["job_id"], "ci.yml/test");
    assert_eq!(jobs[1]["verdict"], "red");
    assert_eq!(jobs[1]["failed_step"], "Run tests");
    assert_eq!(jobs[1]["reason"], "exit code 1");
    let hint = report["hint"].as_str().unwrap();
    assert!(hint.contains("git land add agent/red"), "{hint}");

    // The same for people.
    let run = repo.land_at(NOW + 90, &["status", "agent/red"]);
    run.assert_success();
    for expected in [
        "branch:        agent/red",
        &format!("commit:        {sha}"),
        "state:         red (for 30s)",
        "verdict:       red",
        "reason:        job `test` failed at step `Run tests`: exit code 1",
        "failing job:   ci.yml/test",
        "failing step:  Run tests",
        &format!("log:           {}", log.display()),
        "  lint  green",
        "  test  red      step `Run tests`  exit code 1",
        "git land add agent/red",
    ] {
        assert!(
            run.stdout.contains(expected),
            "missing {expected:?} in:\n{}",
            run.stdout
        );
    }

    // From the agent's own worktree, by its full ref name.
    let worktree = repo.add_worktree("agent red", "agent/red");
    let run = repo.land_with(
        &worktree,
        &["status", "refs/heads/agent/red", "--json"],
        &[("GIT_LAND_NOW", &(NOW + 90).to_string())],
    );
    run.assert_success();
    assert_eq!(serde_json::from_str::<Value>(&run.stdout).unwrap(), report);
}

#[test]
fn status_shows_holds() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/held", &[("h.txt", "1\n")]);
    repo.land_at(NOW, &["add", "agent/held"]).assert_success();
    check(&repo, "agent/held", Verdict::Green, NOW + 1);
    let queue = queue(&repo, NOW + 2);
    queue
        .set_batched("agent/held", &sha, 4)
        .unwrap()
        .require()
        .unwrap();
    queue
        .return_to_green("agent/held", &sha, true, Some("batch 4 failed on GitHub"))
        .unwrap()
        .require()
        .unwrap();

    let run = repo.land_at(NOW + 3, &["status"]);
    run.assert_success();
    assert!(
        run.stdout.contains("green (held)") && run.stdout.contains("batch 4 failed on GitHub"),
        "{}",
        run.stdout
    );
    let report = status_json(&repo, NOW + 3, &["agent/held"]);
    assert_eq!(report["held"], true);
    assert_eq!(report["hold_reason"], "batch 4 failed on GitHub");
    assert_eq!(report["batch_id"], 4);
    assert_eq!(report["state"], "green");
}
