//! Plan 05, the orchestration, through the binary: a ready batch becomes
//! one PR, an unknown branch a regular PR, red and conflict stay local,
//! and what GitHub answers flows back into the batch and the queue.
//!
//! `act` and `gh` are the stand-ins (`tests/standins/README.md`), the
//! remote is a bare repository in the temp dir, and the pre-push gate is
//! installed, so every push of the tool passes through it.

mod common;
mod handoff_support;
mod orchestrate_support;

use git_land::engine::Verdict;
use git_land::handoff::{self, HandoffStatus, NewHandoff};
use orchestrate_support::{finish, job, script, Land, Opts, NOW, RED, UNKNOWN, WORKFLOW_WITH_MAC};
use serde_json::{json, Value};

fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item[key].as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn a_ready_batch_becomes_one_push_and_one_pr_that_tells_the_whole_story() {
    let land = Land::new(Opts::default());
    let shas = land.pooled(&["a", "b"]);
    // Two branches that cannot both be merged: the second is dropped.
    land.repo.branch("agent/first", &[("shared.txt", "one\n")]);
    land.repo.branch("agent/second", &[("shared.txt", "two\n")]);
    assert_eq!(land.check("agent/first")["state"], "green");
    assert_eq!(land.check("agent/second")["state"], "green");
    let develop = land.remote_sha("develop").unwrap();

    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout.contains("handoff:   sent batch 1 at "),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("https://github.com/standin/repo/pull/1"),
        "{}",
        run.stdout
    );
    // "Green" says what it stands on.
    assert!(
        run.stdout
            .contains("3 branches merged and verified green (1 job green"),
        "{}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("waits for the handoff"),
        "{}",
        run.stdout
    );

    // One push: the integration branch at the recorded commit, nothing else.
    let head = land.local_sha("land/batch-1").unwrap();
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/develop", "refs/heads/land/batch-1"]
    );
    assert_eq!(land.remote_sha("land/batch-1").unwrap(), head);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(land.remote_sha("develop").unwrap(), develop);

    // One PR, into the target, from the integration branch.
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.gh.count(&["label", "create"]), 0);
    let prs = land.gh.prs();
    assert_eq!(prs.len(), 1);
    let pr = &prs[0];
    assert_eq!(pr["base"], "develop");
    assert_eq!(pr["head"], "land/batch-1");
    assert_eq!(pr["state"], "OPEN");
    assert_eq!(pr["title"], "land batch 1: 3 branches, 3 commits");

    let body = pr["body"].as_str().unwrap();
    for branch in ["agent/a", "agent/b", "agent/first"] {
        assert!(body.contains(&format!("**`{branch}`** at ")), "{body}");
    }
    for sha in &shas {
        assert!(body.contains(&sha[..7]), "{body}");
    }
    assert!(body.contains("`change on agent/a`"), "{body}");
    assert!(body.contains("- **Closed by:** `git land go`"), "{body}");
    assert!(body.contains("- **Final local run:** 1 green"), "{body}");
    assert!(body.contains("| `CI / test` | green |"), "{body}");
    assert!(
        body.contains("Nothing: every job has a local verdict."),
        "{body}"
    );
    assert!(body.contains("- **Dropped:** 1 branch"), "{body}");
    assert!(
        body.contains("- `agent/second` at ") && body.contains("merge conflict with the batch"),
        "{body}"
    );
    assert!(body.contains("<!-- git-land:batch:1 -->"), "{body}");

    // The state says the same.
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert_eq!(batch["head_commit"], head.as_str());
    assert_eq!(batch["pr_number"], 1);
    assert_eq!(batch["pr_url"], "https://github.com/standin/repo/pull/1");
    assert_eq!(batch["handoff"], "pr_open");
    for branch in ["agent/a", "agent/b", "agent/first"] {
        assert_eq!(land.entry(branch)["state"], "batched");
    }
    assert_eq!(land.entry("agent/second")["state"], "conflict");
    let text = land.land(&["status"]);
    assert!(
        text.stdout
            .contains("PR https://github.com/standin/repo/pull/1 (waiting for checks)"),
        "{}",
        text.stdout
    );

    // Stepping again sends nothing twice.
    for _ in 0..3 {
        let report = land.step();
        assert_eq!(report["submitted"], json!([]), "{report}");
        assert_eq!(report["warnings"], json!([]), "{report}");
    }
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/develop", "refs/heads/land/batch-1"]
    );
}

#[test]
fn an_unknown_branch_gets_its_own_push_and_a_labelled_pr_with_the_reasons() {
    let land = Land::new(Opts::default());
    let sha = land.branch("needs-github", Some(UNKNOWN));
    let entry = land.check("agent/needs-github");
    assert_eq!(entry["state"], "unknown");
    let reason = entry["reason"].as_str().unwrap().to_string();

    let report = land.step();
    assert_eq!(report["blocked"], Value::Null, "{report}");
    assert_eq!(
        names(&report["submitted"], "branch"),
        ["agent/needs-github"]
    );
    assert_eq!(report["submitted"][0]["kind"], "regular");
    assert_eq!(report["submitted"][0]["sha"], sha.as_str());

    // Its own branch, under its own name, at the checked commit.
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/agent/needs-github", "refs/heads/develop"]
    );
    assert_eq!(land.remote_sha("agent/needs-github").unwrap(), sha);
    assert_eq!(land.remote_updates("agent/needs-github"), 1);

    // An ordinary PR to the target, labelled, with the reason.
    let prs = land.gh.prs();
    assert_eq!(prs.len(), 1);
    let pr = &prs[0];
    assert_eq!(pr["base"], "develop");
    assert_eq!(pr["head"], "agent/needs-github");
    assert_eq!(pr["labels"], json!(["land:unverified-locally"]));
    assert_eq!(land.gh.count(&["label", "create"]), 1);
    let body = pr["body"].as_str().unwrap();
    assert!(body.contains("could not judge every job"), "{body}");
    assert!(
        body.contains("local verdict unknown (1 job could not be judged)"),
        "{body}"
    );
    assert!(body.contains("## Not judged locally"), "{body}");
    assert!(body.contains("- `CI / test`: `"), "{body}");
    let text = reason
        .split_once(": ")
        .map_or(reason.as_str(), |(_, text)| text);
    assert!(
        body.contains(&text[..text.len().min(20)]),
        "{reason}\n{body}"
    );
    assert!(body.contains("| `CI / test` | unknown |"), "{body}");
    assert!(
        body.contains("- **Label:** `land:unverified-locally`"),
        "{body}"
    );

    let entry = land.entry("agent/needs-github");
    assert_eq!(entry["state"], "regular");
    assert_eq!(entry["pr_url"], "https://github.com/standin/repo/pull/1");
    assert_eq!(entry["handoff"], "pr_open");
    let detail = land.land(&["status", "agent/needs-github"]);
    assert!(
        detail
            .stdout
            .contains("pull request:  PR https://github.com/standin/repo/pull/1"),
        "{}",
        detail.stdout
    );
    let overview = land.land(&["status"]);
    assert!(
        overview.stdout.contains("pull requests:"),
        "{}",
        overview.stdout
    );

    // Again and again: still one push, one PR.
    land.step();
    land.step();
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.remote_updates("agent/needs-github"), 1);
}

#[test]
fn an_unknown_job_that_joined_a_batch_is_in_the_pr_as_not_verified_locally() {
    let land = Land::new(Opts {
        workflow: Some(WORKFLOW_WITH_MAC),
        batch: Some(
            "max_commits = 0\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true",
        ),
        ..Opts::default()
    });
    for name in ["a", "b"] {
        land.branch(name, None);
        land.land(&["add", &format!("agent/{name}")])
            .assert_success();
        land.land(&["work", "--once"]).assert_success();
    }
    let run = land.land(&["go"]);
    run.assert_success();
    assert_eq!(land.gh.count(&["pr", "create"]), 1, "{}", run.stdout);
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/develop", "refs/heads/land/batch-1"]
    );
    let pr = land.pr(1);
    assert_eq!(pr["head"], "land/batch-1");
    assert_eq!(pr["labels"], json!([]));
    let body = pr["body"].as_str().unwrap();
    assert!(body.contains("- **Not verified locally:** 1 job"), "{body}");
    assert!(
        body.contains("GitHub's run is the only check for these jobs:"),
        "{body}"
    );
    assert!(body.contains("- `CI / mac`: `"), "{body}");
    assert!(body.contains("(on `agent/a`, `agent/b`)"), "{body}");
    assert!(body.contains("locally unknown, 1 commit"), "{body}");
    for name in ["a", "b"] {
        assert_eq!(land.entry(&format!("agent/{name}"))["state"], "batched");
    }
}

#[test]
fn red_and_conflict_branches_are_never_pushed_and_gh_is_never_called() {
    let land = Land::new(Opts::default());
    // Red by its own check.
    land.branch("broken", Some(RED));
    assert_eq!(land.check("agent/broken")["state"], "red");
    // A conflict and a red "in combination", as an assembly leaves them.
    land.branch("clash", None);
    land.branch("culprit", None);
    let queue = land.queue();
    for (branch, at) in [("agent/clash", NOW - 20), ("agent/culprit", NOW - 10)] {
        let entry = land.seed(branch, at, vec![job("test", Verdict::Green, None)]);
        assert_eq!(entry.verdict, Some(Verdict::Green));
    }
    let clash = land.local_sha("agent/clash").unwrap();
    let culprit = land.local_sha("agent/culprit").unwrap();
    assert!(queue
        .mark_conflict(
            "agent/clash",
            &clash,
            "conflicts with agent/other in shared.txt"
        )
        .unwrap()
        .applied());
    assert!(queue
        .mark_red_in_combination(
            "agent/culprit",
            &culprit,
            "fails in combination with agent/other",
            None
        )
        .unwrap()
        .applied());
    drop(queue);

    for _ in 0..2 {
        let run = land.land(&["go"]);
        run.assert_status(1);
        assert!(run.stdout.starts_with("nothing to batch"), "{}", run.stdout);
        assert!(!run.stdout.contains("handoff:"), "{}", run.stdout);
    }
    // No push, and gh was not even started.
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(land.gh.calls().is_empty(), "{:?}", land.gh.calls());
    assert!(!land.gh.dir.join("calls.jsonl").exists());
    assert_eq!(land.entry("agent/broken")["state"], "red");
    assert_eq!(land.entry("agent/clash")["state"], "conflict");
    assert_eq!(land.entry("agent/culprit")["state"], "red");

    // Next to work that does go out, they still stay home.
    land.pooled(&["fine"]);
    land.land(&["go"]).assert_success();
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/develop", "refs/heads/land/batch-1"]
    );
    let body = land.pr(1)["body"].as_str().unwrap().to_string();
    for name in ["broken", "clash", "culprit"] {
        assert!(!body.contains(name), "{body}");
        assert!(land
            .gh
            .calls()
            .iter()
            .all(|argv| argv.iter().all(|arg| !arg.contains(name))));
    }
}

#[test]
fn a_recorded_handoff_of_a_red_entry_is_abandoned_instead_of_pushed() {
    // Even a record that should never exist does not open the road.
    let land = Land::new(Opts::default());
    let sha = land.branch("broken", Some(RED));
    assert_eq!(land.check("agent/broken")["state"], "red");
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let rogue = handoff::record_handoff(
        &conn,
        &NewHandoff::regular("origin", "agent/broken", &sha, "develop"),
        NOW,
    )
    .unwrap();
    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(land.gh.calls().is_empty(), "{:?}", land.gh.calls());
    assert_eq!(
        handoff::get_handoff(&conn, rogue.id).unwrap().status,
        HandoffStatus::Abandoned
    );
    assert_eq!(land.entry("agent/broken")["state"], "red");
}

#[test]
fn github_green_with_auto_merge_lands_the_batch_and_leaves_the_branches_alone() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            [],
            {"test": "IN_PROGRESS"},
            [{"name": "test", "state": "SUCCESS", "seconds": 90}]
        ]}]}),
    ));
    let shas = land.pooled(&["a", "b"]);
    let develop = land.remote_sha("develop").unwrap();

    // Sent, and GitHub has nothing to say yet.
    let run = land.land(&["go", "--json"]);
    run.assert_success();
    let first: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(names(&first["handoff"]["followed"], "outcome"), ["waiting"]);
    let head = land.local_sha("land/batch-1").unwrap();
    let second = land.step();
    assert_eq!(names(&second["followed"], "outcome"), ["waiting"]);
    assert_eq!(land.batch(1)["github"], "checks running");
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);

    // Green: merged, with a merge commit on the remote's target.
    let third = land.step();
    assert_eq!(names(&third["followed"], "outcome"), ["merged"]);
    assert_eq!(third["landed"], json!(["agent/a", "agent/b"]));
    let landed = land.remote_sha("develop").unwrap();
    assert_eq!(
        land.repo.git_in(
            &land.origin,
            &["rev-list", "--parents", "-n", "1", "develop"]
        ),
        format!("{landed} {develop} {head}")
    );
    assert_eq!(land.gh.count(&["pr", "merge"]), 1);
    assert_eq!(land.pr(1)["state"], "MERGED");

    let batch = land.batch(1);
    assert_eq!(batch["state"], "landed");
    assert_eq!(batch["handoff"], "merged");
    for (name, sha) in ["a", "b"].iter().zip(&shas) {
        let branch = format!("agent/{name}");
        assert_eq!(land.entry(&branch)["state"], "landed");
        // Source branches are left alone.
        assert_eq!(land.local_sha(&branch).as_deref(), Some(sha.as_str()));
    }
    // The tool's own local integration branch is gone.
    assert_eq!(land.local_sha("land/batch-1"), None);

    // Nothing left to do: gh is not asked again.
    let calls = land.gh.calls().len();
    let idle = land.step();
    assert_eq!(idle["followed"], json!([]), "{idle}");
    assert_eq!(land.gh.calls().len(), calls);
}

#[test]
fn delete_landed_branches_removes_only_unmoved_branches_nobody_has_checked_out() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true\ndelete_landed_branches = true",
        ..Opts::default()
    });
    land.ready_batch(&["gone", "moved", "in-use"]);
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [{"test": "SUCCESS"}]}]}),
    ));
    land.repo.add_worktree("agent in use", "agent/in-use");
    // The agent keeps working on one branch after it was batched.
    let moved = land.repo.branch("agent/moved", &[("more.txt", "more\n")]);

    let report = land.step();
    assert_eq!(
        report["landed"],
        json!(["agent/gone", "agent/moved", "agent/in-use"]),
        "{report}"
    );
    assert_eq!(
        report["deleted_branches"],
        json!(["agent/gone"]),
        "{report}"
    );
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.local_sha("agent/gone"), None);
    assert_eq!(land.local_sha("agent/moved"), Some(moved));
    assert!(land.local_sha("agent/in-use").is_some());
    assert_eq!(land.entry("agent/gone")["state"], "landed");
    // The remote keeps what GitHub keeps; nothing was deleted there by a push.
    assert!(land
        .remote_refs()
        .contains(&"refs/heads/land/batch-1".to_string()));
}

#[test]
fn without_auto_merge_the_pr_waits_for_a_person_and_lands_after_their_merge() {
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [{"test": "SUCCESS"}]}]}),
    ));
    land.pooled(&["a", "b"]);
    let develop = land.remote_sha("develop").unwrap();
    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("green on GitHub, waiting for a person to merge"),
        "{}",
        run.stdout
    );

    for _ in 0..2 {
        let report = land.step();
        assert_eq!(names(&report["followed"], "outcome"), ["green"]);
    }
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
    assert_eq!(land.remote_sha("develop").unwrap(), develop);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert_eq!(batch["github"], "green, waiting for a merge");
    assert_eq!(land.entry("agent/a")["state"], "batched");

    // A person clicks merge.
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["merged"]);
    assert_eq!(report["landed"], json!(["agent/a", "agent/b"]));
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.entry("agent/b")["state"], "landed");
    assert_ne!(land.remote_sha("develop").unwrap(), develop);
    // The tool itself never merged.
    assert_eq!(
        land.gh
            .calls()
            .iter()
            .filter(|argv| argv.starts_with(&["pr".to_string(), "merge".to_string()]))
            .count(),
        1
    );
}

#[test]
fn github_red_on_a_green_batch_fails_it_holds_the_pool_and_reports_the_drift() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            {"test": "IN_PROGRESS"},
            [{"name": "test", "state": "FAILURE", "workflow": "CI", "link": "https://github.com/standin/repo/runs/9"}]
        ]}]}),
    ));
    let shas = land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    let report = land.step();

    assert_eq!(names(&report["followed"], "outcome"), ["red"]);
    assert_eq!(report["followed"][0]["failed_jobs"], json!(["test"]));
    assert_eq!(report["failed"][0]["batch_id"], 1);
    assert_eq!(report["failed"][0]["failed_jobs"], json!(["test"]));
    // The drift: green locally, red on GitHub, same job.
    assert_eq!(
        report["drift"],
        json!([{
            "batch_id": 1,
            "job": "test",
            "pr_url": "https://github.com/standin/repo/pull/1",
            "link": "https://github.com/standin/repo/runs/9",
        }])
    );
    assert_eq!(names(&report["held"], "branch"), ["agent/a", "agent/b"]);

    // The PR stays open, the batch is failed, nothing was merged.
    assert_eq!(land.pr(1)["state"], "OPEN");
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "github-failed");
    assert_eq!(batch["handoff"], "failed");
    assert_eq!(batch["github"], "failed: test");

    // GitHub's answer is stored per job, for the learning side.
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let checks = handoff::checks_for_batch(&conn, "1").unwrap();
    assert!(
        checks
            .iter()
            .any(|check| check.job_name == "test" && check.result == handoff::CheckStatus::Failure),
        "{checks:?}"
    );
    // ... and the learning store has the drift event for the local job.
    let events = git_land::learning::drift_events(&conn, None).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, git_land::learning::DriftKind::Drift);
    assert_eq!(events[0].job_id.as_deref(), Some("ci.yml/test"));
    assert_eq!(events[0].batch_id.as_deref(), Some("1"));

    // Back in the pool's state, but held: no trigger takes them.
    for (name, sha) in ["a", "b"].iter().zip(&shas) {
        let entry = land.entry(&format!("agent/{name}"));
        assert_eq!(entry["state"], "green");
        assert_eq!(entry["commit"], sha.as_str());
        assert_eq!(entry["held"], true);
        let reason = entry["hold_reason"].as_str().unwrap();
        assert!(
            reason.starts_with("batch 1 failed on GitHub: test"),
            "{reason}"
        );
        assert!(reason.contains("git land retry 1"), "{reason}");
        assert!(reason.contains("git land split 1"), "{reason}");
        assert!(reason.contains("/pull/1"), "{reason}");
    }
    assert!(land.pool().is_empty());

    // Further steps change nothing and assemble nothing.
    for _ in 0..2 {
        let again = land.land(&["go", "--json"]);
        again.assert_status(1);
        let value: Value = serde_json::from_str(&again.stdout).unwrap();
        assert_eq!(value["status"], "empty-pool");
        assert_eq!(value["handoff"]["failed"], json!([]));
        assert_eq!(value["handoff"]["drift"], json!([]));
        assert_eq!(value["handoff"]["held"], json!([]));
    }
    assert_eq!(land.batch(1)["state"], "github-failed");
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    let text = land.land(&["status"]);
    assert!(text.stdout.contains("green (held)"), "{}", text.stdout);
    // The table says what holds the branch, the detail view how to get out.
    assert!(
        text.stdout.contains("batch 1 failed on GitHub: test"),
        "{}",
        text.stdout
    );
    let detail = land.land(&["status", "agent/a"]);
    assert!(
        detail
            .stdout
            .contains("`git land retry` or `git land split`"),
        "{}",
        detail.stdout
    );
    assert!(text.stdout.contains("(failed: test)"), "{}", text.stdout);
}

#[test]
fn a_rerun_that_turns_green_brings_a_failed_batch_back_and_lands_it() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            {"test": "FAILURE"},
            {"test": "FAILURE"},
            {"test": "SUCCESS"}
        ]}]}),
    ));
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "github-failed");
    assert_eq!(land.entry("agent/a")["held"], true);
    land.step();
    assert_eq!(land.batch(1)["state"], "github-failed");

    // Somebody re-ran the job on GitHub and it passed.
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["merged"]);
    assert_eq!(report["landed"], json!(["agent/a", "agent/b"]));
    assert_eq!(land.batch(1)["state"], "landed");
    for name in ["a", "b"] {
        let entry = land.entry(&format!("agent/{name}"));
        assert_eq!(entry["state"], "landed");
        assert_eq!(entry["held"], false);
    }
}

#[test]
fn a_batch_pr_closed_by_a_person_fails_the_batch_and_is_never_reopened() {
    let land = Land::new(Opts::default());
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    land.gh.run(&["pr", "close", "1"]).assert_success();

    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["closed"]);
    assert_eq!(report["failed"][0]["closed"], true);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "github-failed");
    assert_eq!(batch["handoff"], "closed");
    assert_eq!(batch["github"], "closed without a merge");
    for name in ["a", "b"] {
        let entry = land.entry(&format!("agent/{name}"));
        assert_eq!(entry["state"], "green");
        assert_eq!(entry["held"], true);
        let reason = entry["hold_reason"].as_str().unwrap();
        assert!(
            reason.starts_with("batch 1 was closed on GitHub without a merge"),
            "{reason}"
        );
    }
    // Nothing re-opens it, however often the tool steps.
    for _ in 0..3 {
        land.step();
    }
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
}

#[test]
fn a_regular_pr_that_fails_or_is_closed_keeps_its_entry_visible_and_is_not_sent_again() {
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [
            {"head": "agent/fails", "checks": [{"test": "FAILURE"}]},
            {"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}
        ]}),
    ));
    land.branch("fails", Some(UNKNOWN));
    land.branch("closed", Some(UNKNOWN));
    assert_eq!(land.check("agent/fails")["state"], "unknown");
    assert_eq!(land.check("agent/closed")["state"], "unknown");
    let first = land.step();
    assert_eq!(first["submitted"].as_array().unwrap().len(), 2, "{first}");
    land.gh.run(&["pr", "close", "2"]).assert_success();
    let report = land.step();
    let mut outcomes = names(&report["followed"], "outcome");
    outcomes.sort();
    assert_eq!(outcomes, ["closed", "red"]);

    // GitHub judged them. The entries stay `regular`; the handoff carries
    // the answer and status shows it with the PR.
    let fails = land.entry("agent/fails");
    assert_eq!(fails["state"], "regular");
    assert_eq!(fails["handoff"], "failed");
    assert_eq!(fails["github"], "failed: test");
    assert_eq!(fails["pr_url"], "https://github.com/standin/repo/pull/1");
    let closed = land.entry("agent/closed");
    assert_eq!(closed["state"], "regular");
    assert_eq!(closed["handoff"], "closed");
    assert_eq!(closed["github"], "closed without a merge");
    assert_eq!(land.pr(1)["state"], "OPEN");
    assert_eq!(land.pr(2)["state"], "CLOSED");

    // Checking the same commit again does not send it a second time.
    land.land(&["remove", "agent/closed"]).assert_success();
    assert_eq!(land.check("agent/closed")["state"], "unknown");
    let again = land.step();
    assert_eq!(again["submitted"], json!([]), "{again}");
    assert_eq!(names(&again["held"], "branch"), ["agent/closed"]);
    let held = land.entry("agent/closed");
    assert_eq!(held["state"], "unknown");
    assert_eq!(held["held"], true);
    assert!(
        held["hold_reason"]
            .as_str()
            .unwrap()
            .contains("was closed on GitHub without a merge"),
        "{held}"
    );
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert_eq!(land.remote_updates("agent/closed"), 1);

    // The way out: a new commit goes into the same PR of the failed one.
    let fixed = land.repo.branch("agent/fails", &[("fix.txt", "fixed\n")]);
    assert_eq!(land.check("agent/fails")["state"], "unknown");
    let sent = land.step();
    assert_eq!(names(&sent["submitted"], "branch"), ["agent/fails"]);
    assert_eq!(sent["submitted"][0]["pr_number"], 1);
    assert_eq!(land.remote_sha("agent/fails").unwrap(), fixed);
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    // (The scripted GitHub fails that one again in the same step.)
    assert_eq!(land.entry("agent/fails")["state"], "regular");
    assert_eq!(land.pr(1)["state"], "OPEN");
}

#[test]
fn a_merged_regular_pr_lands_its_entry() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/*", "checks": [{"test": "SUCCESS"}]}]}),
    ));
    let sha = land.branch("solo", Some(UNKNOWN));
    land.check("agent/solo");
    let develop = land.remote_sha("develop").unwrap();
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["merged"]);
    assert_eq!(report["landed"], json!(["agent/solo"]));
    assert_eq!(land.entry("agent/solo")["state"], "landed");
    let landed = land.remote_sha("develop").unwrap();
    assert_eq!(
        land.repo.git_in(
            &land.origin,
            &["rev-list", "--parents", "-n", "1", "develop"]
        ),
        format!("{landed} {develop} {sha}")
    );
}

#[test]
fn checks_that_all_skip_are_not_green_and_are_reported() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [{"test": "SKIPPED"}]}]}),
    ));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["nothing-ran"]);
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("GitHub ran no checks"),
        "{report}"
    );
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert_eq!(batch["github"], "no checks ran");
    assert_eq!(land.entry("agent/a")["state"], "batched");
}

#[test]
fn a_pr_whose_expected_checks_never_report_is_never_merged_from_here() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    // GitHub only ever reports `lint`; the local run had `test`.
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [{"lint": "SUCCESS"}]}]}),
    ));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let early = land.step();
    assert_eq!(names(&early["followed"], "outcome"), ["waiting"]);
    assert_eq!(early["warnings"], json!([]), "{early}");
    // However long it takes: a partial list of checks is not green.
    let late = land.step_at(NOW + handoff::orchestrate::EXPECT_LOCAL_JOBS_SECONDS + 1);
    assert_eq!(names(&late["followed"], "outcome"), ["waiting"]);
    assert!(
        late["warnings"][0]
            .as_str()
            .unwrap()
            .contains("is green but expected checks are missing: test"),
        "{late}"
    );
    land.step_at(NOW + 100 * handoff::orchestrate::EXPECT_LOCAL_JOBS_SECONDS);
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert_eq!(
        batch["github"],
        "green but expected checks missing: test; waiting for a person"
    );
    let text = land.land(&["status"]);
    assert!(
        text.stdout
            .contains("green but expected checks missing: test"),
        "{}",
        text.stdout
    );

    // A person looks and merges: that lands like any merge.
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let merged = land.step();
    assert_eq!(merged["landed"], json!(["agent/a"]));
}

#[test]
fn matrix_legs_and_qualified_names_stand_for_the_local_job() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            {"test (ubuntu-latest, 22)": "SUCCESS", "test (ubuntu-latest, 24)": "SUCCESS"}
        ]}]}),
    ));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "landed");
    for (reported, job, stands) in [
        ("test", "test", true),
        ("CI / test", "test", true),
        ("test (macos)", "test", true),
        ("test / build", "test", true),
        ("CI / test (macos)", "test", true),
        ("tests", "test", false),
        ("test2", "test", false),
        ("lint", "test", false),
        ("pretest", "test", false),
    ] {
        assert_eq!(
            git_land::handoff::github::check_stands_for(reported, job),
            stands,
            "{reported} for {job}"
        );
    }
}

#[test]
fn a_branch_that_moved_after_its_check_is_not_sent_at_the_stale_commit() {
    let land = Land::new(Opts::default());
    let old = land.branch("u", Some(UNKNOWN));
    assert_eq!(land.check("agent/u")["state"], "unknown");
    // The agent commits again; nobody ran `git land add`.
    let new = land.repo.branch("agent/u", &[("more.txt", "more\n")]);

    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(
        land.gh.calls().iter().all(|argv| argv[0] == "auth"),
        "{:?}",
        land.gh.calls()
    );
    let entry = land.entry("agent/u");
    assert_eq!(entry["state"], "queued");
    assert_eq!(entry["commit"], new.as_str());
    assert_ne!(old, new);
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    assert!(handoff::open_handoffs(&conn).unwrap().is_empty());
}

#[test]
fn an_integration_branch_that_is_not_the_recorded_commit_is_not_sent() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a", "b"]);
    assert_eq!(land.batch(1)["state"], "ready");
    // Something moved the integration branch after the final run.
    let elsewhere = land.local_sha("agent/a").unwrap();
    land.repo
        .git(&["update-ref", "refs/heads/land/batch-1", &elsewhere]);

    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("but batch 1 was verified at"),
        "{report}"
    );
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert_eq!(land.gh.count(&["pr", "create"]), 0);
    // The branches are back in the pool, not lost and not held; the next
    // `go` assembles them again.
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.pool(), ["agent/a", "agent/b"]);
    assert_eq!(land.entry("agent/a")["held"], false);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(2)["state"], "handed-off");
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.pr(1)["head"], "land/batch-2");
}

#[test]
fn a_rewritten_target_gives_the_batch_back_instead_of_sending_it() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a"]);
    // The remote's target is replaced by an unrelated history.
    let other = land.repo.git(&[
        "commit-tree",
        "-m",
        "another root",
        &format!("{}^{{tree}}", land.local_sha("develop").unwrap()),
    ]);
    land.repo
        .git(&["update-ref", "refs/heads/rewritten", &other]);
    land.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "--force",
        "origin",
        "rewritten:develop",
    ]);

    let ctx = land.ctx();
    let report = handoff::step(&ctx).unwrap();
    assert!(
        report.blocked.is_some(),
        "another binary's hook is no gate for this one"
    );
    // Through the binary that installed the gate. (`go` finds the pool
    // empty: the member is still batched when it assembles.)
    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("was rewritten")),
        "{report}"
    );
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.entry("agent/a")["state"], "green");
    assert_eq!(land.entry("agent/a")["held"], false);
    assert_eq!(land.gh.count(&["pr", "create"]), 0);
    assert!(!land
        .remote_refs()
        .contains(&"refs/heads/land/batch-1".to_string()));
}

#[test]
fn a_target_that_only_moved_forward_does_not_stop_the_batch() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a"]);
    // Somebody else's PR was merged on GitHub in the meantime.
    let ahead = land
        .repo
        .branch_from("elsewhere", "develop", &[("other.txt", "x\n")]);
    land.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "origin",
        "elsewhere:develop",
    ]);
    let report = land.step();
    assert_eq!(names(&report["submitted"], "branch"), ["land/batch-1"]);
    assert_eq!(land.remote_sha("develop").unwrap(), ahead);
    assert_eq!(land.batch(1)["state"], "handed-off");
}

#[test]
fn unauthenticated_or_missing_gh_keeps_the_batch_ready_with_a_clear_message() {
    let land = Land::new(Opts::default());
    land.pooled(&["a", "b"]);
    land.gh
        .script(json!({"remote": land.origin, "auth": {"ok": false}}));

    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout.contains("handoff:   nothing was sent: `")
            && run.stdout.contains("is not logged in; run `gh auth login`"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("next:      the batch waits for the handoff; the merge is `land/batch-1`"),
        "{}",
        run.stdout
    );
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(land.entry("agent/a")["state"], "batched");
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert_eq!(land.gh.count(&["pr"]), 0);
    let ctx = land.ctx();
    assert!(handoff::has_open_work(&ctx));

    // gh is not there at all.
    land.configure(Opts {
        gh: Some("/nowhere/at all/gh"),
        ..Opts::default()
    });
    let missing = land.land(&["go"]);
    missing.assert_status(1);
    assert!(
        missing
            .stdout
            .contains("was not found; install the GitHub CLI"),
        "{}",
        missing.stdout
    );
    assert_eq!(land.batch(1)["state"], "ready");
    land.configure(Opts::default());

    // Logged in again: the next step picks the batch up. Nothing was lost.
    land.gh.script(json!({"remote": land.origin}));
    let report = land.step();
    assert_eq!(names(&report["submitted"], "branch"), ["land/batch-1"]);
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
}

#[test]
fn without_the_gate_nothing_is_handed_off() {
    let land = Land::new(Opts {
        no_init: true,
        ..Opts::default()
    });
    land.pooled(&["a"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("the pre-push gate is not installed in this repository; run `git land init`"),
        "{}",
        run.stdout
    );
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(land.entry("agent/u")["state"], "unknown");
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(land.gh.calls().is_empty());

    land.land(&["init"]).assert_success();
    let report = land.step();
    assert_eq!(report["submitted"].as_array().unwrap().len(), 2, "{report}");
}

#[test]
fn the_gate_lets_the_tool_push_and_blocks_a_direct_push_in_the_same_repository() {
    let land = Land::new(Opts::default());
    land.pooled(&["a"]);
    let unknown = land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let hook = land.repo.path().join(".git/hooks/pre-push");
    assert!(hook.is_file(), "git land init installs the gate");

    // An agent pushes its branch itself: blocked, nothing arrives.
    for branch in ["agent/a", "agent/u"] {
        let direct = land
            .repo
            .try_git_in(land.repo.path(), &["push", "origin", branch]);
        assert!(!direct.success(), "{}", direct.stderr);
        assert!(direct.stderr.contains("git land add"), "{}", direct.stderr);
    }
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);

    // The tool's own pushes are ordinary pushes through the same hook.
    land.land(&["go"]).assert_success();
    assert_eq!(
        land.remote_refs(),
        [
            "refs/heads/agent/u",
            "refs/heads/develop",
            "refs/heads/land/batch-1"
        ]
    );
    assert_eq!(land.remote_sha("agent/u").unwrap(), unknown);

    // The record is for one commit: a moved branch is blocked again, and
    // so is anything else under the batch's name.
    land.repo.branch("agent/u", &[("later.txt", "later\n")]);
    let moved = land
        .repo
        .try_git_in(land.repo.path(), &["push", "origin", "agent/u"]);
    assert!(!moved.success(), "{}", moved.stderr);
    let other = land.repo.try_git_in(
        land.repo.path(),
        &[
            "push",
            "origin",
            "agent/a:refs/heads/land/batch-1",
            "--force",
        ],
    );
    assert!(!other.success(), "{}", other.stderr);
    assert_eq!(land.remote_sha("agent/u").unwrap(), unknown);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
}

#[test]
fn a_failed_pr_create_is_repeated_without_a_second_pr() {
    // The answer got lost: GitHub created the PR, gh failed.
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"fail": [{"command": "pr create", "times": 1, "stderr": "connection reset", "after_effect": true}]}),
    ));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.batch(1)["pr_number"], 1);
    land.step();
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(land.gh.count(&["pr", "create"]), 1);

    // gh failed and GitHub did nothing: the next step opens the PR.
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"fail": [{"command": "pr create", "times": 1, "stderr": "connection reset"}]}),
    ));
    land.pooled(&["a"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let run = land.land(&["go", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    let report = &value["handoff"];
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("batch 1 was not sent: `gh pr create` failed"),
        "{report}"
    );
    // Pushed, recorded, no PR; the other handoff of the step went through.
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(names(&report["submitted"], "branch"), ["agent/u"]);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "ready");
    assert_eq!(batch["handoff"], "pushed");
    assert!(
        batch["handoff_error"]
            .as_str()
            .unwrap()
            .contains("connection reset"),
        "{batch}"
    );
    assert_eq!(land.entry("agent/a")["state"], "batched");

    let again = land.step();
    assert_eq!(names(&again["submitted"], "branch"), ["land/batch-1"]);
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.batch(1)["handoff_error"], Value::Null);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(land.gh.prs().len(), 2);
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    assert_eq!(handoff::handoffs_for_batch(&conn, "1").unwrap().len(), 1);
}

#[test]
fn a_failed_push_leaves_a_record_the_next_step_resumes_from() {
    let land = Land::new(Opts::default());
    land.pooled(&["a"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    // The remote is unreachable.
    let away = land.repo.root().join("origin away.git");
    std::fs::rename(&land.origin, &away).unwrap();
    let run = land.land(&["go", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["handoff"]["submitted"], json!([]));
    assert_eq!(value["handoff"]["warnings"].as_array().unwrap().len(), 2);
    assert_eq!(land.gh.count(&["pr", "create"]), 0);
    assert_eq!(land.batch(1)["state"], "ready");
    // The unknown entry is recorded and waits; it is not lost.
    let entry = land.entry("agent/u");
    assert_eq!(entry["state"], "regular");
    assert_eq!(entry["handoff"], "recorded");
    assert!(entry["handoff_error"].is_string(), "{entry}");

    // Back again.
    std::fs::rename(&away, &land.origin).unwrap();
    let report = land.step();
    let mut sent = names(&report["submitted"], "branch");
    sent.sort();
    assert_eq!(sent, ["agent/u", "land/batch-1"]);
    assert_eq!(land.gh.prs().len(), 2);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(land.remote_updates("agent/u"), 1);
    assert_eq!(land.entry("agent/u")["handoff"], "pr_open");
}

#[test]
fn a_crash_after_the_record_or_after_the_push_never_duplicates_anything() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a", "b"]);
    let head = land.local_sha("land/batch-1").unwrap();
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let new = NewHandoff::batch("origin", "land/batch-1", &head, "develop", "1");

    // Killed right after the record was written.
    let recorded = handoff::record_handoff(&conn, &new, NOW).unwrap();
    assert_eq!(recorded.status, HandoffStatus::Recorded);
    assert!(handoff::has_open_work(&ctx));
    // Killed right after the push: the branch is on the remote, no PR.
    handoff::GitHub::new(&ctx)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .push(&head, "land/batch-1")
        .unwrap();
    handoff::set_status(&conn, recorded.id, HandoffStatus::Pushed, NOW).unwrap();
    assert_eq!(land.remote_updates("land/batch-1"), 1);

    let report = land.step();
    assert_eq!(names(&report["submitted"], "branch"), ["land/batch-1"]);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    let rows = handoff::handoffs_for_batch(&conn, "1").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, recorded.id);
    assert_eq!(rows[0].status, HandoffStatus::PrOpen);
    assert_eq!(land.batch(1)["state"], "handed-off");
}

#[test]
fn a_crash_between_githubs_answer_and_the_queue_heals_without_asking_again() {
    let land = Land::new(Opts::default());
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    // A person merged, the step recorded it, and died before the queue
    // was told.
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let row = handoff::handoffs_for_batch(&conn, "1").unwrap().remove(0);
    handoff::set_status(&conn, row.id, HandoffStatus::Merged, NOW).unwrap();
    assert_eq!(land.batch(1)["state"], "handed-off");
    let calls = land.gh.calls().len();

    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a", "agent/b"]));
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.entry("agent/a")["state"], "landed");
    assert_eq!(
        land.gh.calls().len(),
        calls,
        "healed from the records alone"
    );

    // The same for a batch that claims to be handed off without a record.
    let land = Land::new(Opts::default());
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    conn.execute("DELETE FROM handoffs", []).unwrap();
    let report = land.step();
    assert!(
        report["warnings"][0]
            .as_str()
            .unwrap()
            .contains("has no open handoff record"),
        "{report}"
    );
    // Sent again from the start, into the PR that is already there.
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
}

#[test]
fn a_crash_after_the_pr_opened_never_opens_a_second_pr_even_when_it_was_merged_meanwhile() {
    // The step died between "the PR is open" and "the batch knows": the
    // batch is still `ready`. Then a person merged the PR, so GitHub no
    // longer lists it as open.
    for merged in [true, false] {
        let land = Land::new(Opts::default());
        land.pooled(&["a", "b"]);
        land.land(&["go"]).assert_success();
        let ctx = land.ctx();
        let conn = ctx.open_db().unwrap();
        git_land::batch::set_state(&conn, 1, git_land::batch::BatchState::Ready, None, NOW)
            .unwrap();
        let action = if merged { "merge" } else { "close" };
        let mut args = vec!["pr", action, "1"];
        if merged {
            args.push("--merge");
        }
        land.gh.run(&args).assert_success();

        let report = land.step();
        assert_eq!(report["submitted"], json!([]), "{report}");
        assert_eq!(land.gh.count(&["pr", "create"]), 1);
        assert_eq!(land.gh.prs().len(), 1);
        assert_eq!(land.remote_updates("land/batch-1"), 1);
        let batch = land.batch(1);
        if merged {
            assert_eq!(batch["state"], "landed");
            assert_eq!(land.entry("agent/a")["state"], "landed");
        } else {
            assert_eq!(batch["state"], "github-failed");
            assert_eq!(land.entry("agent/a")["held"], true);
        }
        assert_eq!(handoff::handoffs_for_batch(&conn, "1").unwrap().len(), 1);
    }
}

/// Forget that the PR was ever opened, as when the answer to `pr create`
/// never arrived: the record is `pushed` again and has no PR.
fn forget_the_pr(land: &Land) {
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let changed = conn
        .execute(
            "UPDATE handoffs SET status = 'pushed', pr_number = NULL, pr_url = NULL",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_lost_pr_create_answer_never_opens_a_second_pr_even_when_it_was_merged_meanwhile() {
    // GitHub opened the PR, the tool never learned its number, and the PR
    // was merged or closed before the next step.
    for merged in [true, false] {
        let land = Land::new(Opts::default());
        land.pooled(&["a", "b"]);
        land.land(&["go"]).assert_success();
        forget_the_pr(&land);
        let ctx = land.ctx();
        let conn = ctx.open_db().unwrap();
        git_land::batch::set_state(&conn, 1, git_land::batch::BatchState::Ready, None, NOW)
            .unwrap();
        if merged {
            land.gh
                .run(&["pr", "merge", "1", "--merge"])
                .assert_success();
        } else {
            land.gh.run(&["pr", "close", "1"]).assert_success();
        }

        let report = land.step();
        assert_eq!(report["submitted"], json!([]), "{report}");
        assert_eq!(land.gh.count(&["pr", "create"]), 1);
        assert_eq!(land.gh.prs().len(), 1);
        let rows = handoff::handoffs_for_batch(&conn, "1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pr_number, Some(1));
        if merged {
            assert_eq!(land.batch(1)["state"], "landed");
            assert_eq!(land.entry("agent/b")["state"], "landed");
        } else {
            assert_eq!(land.batch(1)["state"], "github-failed");
            assert_eq!(land.batch(1)["handoff"], "closed");
            assert_eq!(land.entry("agent/b")["held"], true);
        }
    }
}

#[test]
fn a_regular_pr_that_exists_is_never_opened_twice_whatever_the_queue_remembers() {
    let script_for = |land: &Land| {
        land.gh.script(script(
            &land.origin,
            json!({"rules": [{"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}]}),
        ));
    };
    // 1. The answer to `pr create` was lost and a person merged the PR.
    let land = Land::new(Opts::default());
    script_for(&land);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    assert_eq!(land.entry("agent/u")["handoff"], "pr_open");
    forget_the_pr(&land);
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert_eq!(report["landed"], json!(["agent/u"]));
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.entry("agent/u")["state"], "landed");

    // 2. The entry is `unknown` again (removed and re-added at the same
    //    commit) while its PR is open, or merged, or recorded as merged.
    for case in ["open", "merged on GitHub", "recorded as merged"] {
        let land = Land::new(Opts::default());
        script_for(&land);
        let sha = land.branch("u", Some(UNKNOWN));
        land.check("agent/u");
        land.step();
        land.land(&["remove", "agent/u"]).assert_success();
        assert_eq!(land.check("agent/u")["state"], "unknown", "{case}");
        let ctx = land.ctx();
        let conn = ctx.open_db().unwrap();
        if case != "open" {
            land.gh
                .run(&["pr", "merge", "1", "--merge"])
                .assert_success();
        }
        if case == "recorded as merged" {
            let row = handoff::find_handoff(&conn, "origin", "agent/u", &sha)
                .unwrap()
                .unwrap();
            handoff::set_status(&conn, row.id, HandoffStatus::Merged, NOW).unwrap();
        }

        let report = land.step();
        assert_eq!(land.gh.count(&["pr", "create"]), 1, "{case}: {report}");
        assert_eq!(land.gh.prs().len(), 1, "{case}");
        assert_eq!(land.remote_updates("agent/u"), 1, "{case}");
        let entry = land.entry("agent/u");
        if case == "open" {
            assert_eq!(entry["state"], "regular", "{case}");
            assert_eq!(entry["pr_number"], 1, "{case}");
        } else {
            assert_eq!(entry["state"], "landed", "{case}: {report}");
        }
    }
}

#[test]
fn a_failed_merge_is_tried_again_by_the_next_step() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({
            "rules": [{"head": "land/batch-*", "checks": [{"test": "SUCCESS"}]}],
            "fail": [{"command": "pr merge", "times": 1, "stderr": "HTTP 502"}]
        }),
    ));
    land.pooled(&["a"]);
    let run = land.land(&["go", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert!(
        value["handoff"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("is green and the merge got no answer from GitHub; it is tried again"),
        "{value}"
    );
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.entry("agent/a")["state"], "batched");

    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a"]));
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.gh.count(&["pr", "merge"]), 2);
    assert_eq!(land.pr(1)["state"], "MERGED");
}

#[test]
fn concurrent_steps_open_exactly_one_pr() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a", "b"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");

    let children: Vec<_> = (0..4).map(|_| land.spawn(&["go", "--json"])).collect();
    let mut busy = 0;
    let mut submitted = 0;
    for child in children {
        let run = finish(child);
        assert!(run.status == 0 || run.status == 1, "{}", run.stderr);
        let value: Value = serde_json::from_str(&run.stdout).unwrap();
        if value["handoff"]["busy"] == true {
            busy += 1;
        }
        submitted += value["handoff"]["submitted"].as_array().unwrap().len();
    }
    assert!(busy <= 3);
    assert_eq!(submitted, 2, "the batch and the unknown branch, once each");
    assert_eq!(land.gh.prs().len(), 2);
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert_eq!(land.remote_updates("land/batch-1"), 1);
    assert_eq!(land.remote_updates("agent/u"), 1);
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    assert_eq!(handoff::open_handoffs(&conn).unwrap().len(), 2);
}

#[test]
fn an_unknown_caused_by_the_machine_is_checked_again_locally_and_then_held() {
    let land = Land::new(Opts::default());
    let sha = land.branch("flaky-machine", None);
    let infra = || {
        vec![job(
            "test",
            Verdict::Unknown,
            Some("infra-docker-unavailable: cannot connect to the Docker daemon"),
        )]
    };
    let rest = handoff::orchestrate::INFRA_RECHECK_AFTER_SECONDS;
    land.seed("agent/flaky-machine", NOW, infra());

    // Too fresh: nothing happens, but the runner is told to come back.
    let report = land.step_at(NOW + 1);
    assert!(
        report["rechecks"] == json!([]) && report["held"] == json!([]),
        "{report}"
    );
    assert_eq!(land.entry("agent/flaky-machine")["state"], "unknown");
    let ctx = land.ctx();
    assert!(handoff::has_open_work(&ctx));

    // Rested: queued again for a local check, twice, never sent.
    let mut now = NOW;
    for round in 0..2 {
        now += rest;
        let report = land.step_at(now);
        assert_eq!(
            report["rechecks"],
            json!(["agent/flaky-machine"]),
            "round {round}"
        );
        let entry = land.entry("agent/flaky-machine");
        assert_eq!(entry["state"], "queued");
        assert_eq!(entry["commit"], sha.as_str());
        // Docker is still down.
        let queue = land.queue();
        assert!(matches!(
            queue.remove("agent/flaky-machine").unwrap(),
            git_land::queue::RemoveOutcome::Removed(_)
        ));
        drop(queue);
        land.seed("agent/flaky-machine", now, infra());
    }

    // Still the machine: held, with the way out in the reason.
    now += rest;
    let report = land.step_at(now);
    assert_eq!(names(&report["held"], "branch"), ["agent/flaky-machine"]);
    let entry = land.entry("agent/flaky-machine");
    assert_eq!(entry["state"], "unknown");
    assert_eq!(entry["held"], true);
    let reason = entry["hold_reason"].as_str().unwrap();
    assert!(
        reason.starts_with("not sent to GitHub: the local check could not run"),
        "{reason}"
    );
    assert!(
        reason.contains("git land remove agent/flaky-machine"),
        "{reason}"
    );

    // Status does not promise what will not happen.
    let detail = land.land(&["status", "agent/flaky-machine"]);
    assert!(
        !detail.stdout.contains("goes to GitHub as a regular PR")
            && !detail.stdout.contains("git land retry"),
        "{}",
        detail.stdout
    );
    assert!(
        detail.stdout.contains("unknown but held"),
        "{}",
        detail.stdout
    );
    let table = land.land(&["status"]);
    assert!(
        table
            .stdout
            .contains("not sent to GitHub: the local check could not run"),
        "{}",
        table.stdout
    );

    // Nothing ever left the machine, and gh was never started.
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(land.gh.calls().is_empty(), "{:?}", land.gh.calls());
    let ctx = land.ctx();
    assert!(!handoff::has_open_work(&ctx));
}

// ---- review round: stuck batches, name collisions, rewritten branches ----------

/// Two batches in flight that change the same file: the first merges, the
/// second can never be merged.
fn two_batches_on_the_same_file() -> Land {
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    land.repo.branch("agent/first", &[("shared.txt", "one\n")]);
    assert_eq!(land.check("agent/first")["state"], "green");
    land.land(&["go"]).assert_success();
    land.repo.branch("agent/second", &[("shared.txt", "two\n")]);
    assert_eq!(land.check("agent/second")["state"], "green");
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.batch(2)["state"], "handed-off");
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "SUCCESS"}]}]}),
    ));
    land
}

#[test]
fn a_pr_github_refuses_to_merge_fails_its_batch_with_the_cause_and_a_way_out() {
    // The conflict comes from somebody else's PR in the instant before the
    // merge, so the look at the target does not see it yet.
    let land = two_batches_on_the_same_file();
    land.configure(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [
            {"head": "land/batch-1", "checks": [{"test": "IN_PROGRESS"}]},
            {"head": "land/batch-2", "checks": [{"test": "SUCCESS"}], "merge": {
                "error": "X Pull request standin/repo#2 is not mergeable: the merge commit cannot be cleanly created."
            }}
        ]}),
    ));
    let report = land.step();
    assert_eq!(report["failed"][0]["batch_id"], 2, "{report}");
    assert_eq!(names(&report["held"], "branch"), ["agent/second"]);
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    assert_eq!(land.step()["landed"], json!(["agent/first"]));

    let batch = land.batch(2);
    assert_eq!(batch["state"], "github-failed");
    assert_eq!(batch["handoff"], "failed");
    assert!(
        batch["github"]
            .as_str()
            .unwrap()
            .starts_with("cannot be merged: "),
        "{batch}"
    );
    let entry = land.entry("agent/second");
    assert_eq!(entry["state"], "green");
    assert_eq!(entry["held"], true);
    let reason = entry["hold_reason"].as_str().unwrap();
    assert!(
        reason.starts_with("batch 2 cannot be merged on GitHub: "),
        "{reason}"
    );
    assert!(reason.contains("not mergeable"), "{reason}");
    assert!(
        reason.contains("git land retry 2") && reason.contains("git land split 2"),
        "{reason}"
    );
    let text = land.land(&["status"]);
    assert!(text.stdout.contains("cannot be merged"), "{}", text.stdout);

    // It is not tried again, and it does not flap back.
    let merges = land.gh.count(&["pr", "merge"]);
    for _ in 0..3 {
        let again = land.step();
        assert_eq!(again["failed"], json!([]), "{again}");
    }
    assert_eq!(land.gh.count(&["pr", "merge"]), merges);
    assert_eq!(land.batch(2)["state"], "github-failed");
    assert_eq!(land.pr(2)["state"], "OPEN");

    // The way out works: the branch is assembled on the new target, where
    // the conflict shows locally.
    let retry = land.land(&["retry", "2"]);
    retry.assert_status(1);
    assert_eq!(land.batch(2)["state"], "discarded");
    assert_eq!(land.pr(2)["state"], "CLOSED");
    assert_eq!(land.entry("agent/second")["state"], "conflict");
}

#[test]
fn merge_failures_that_do_not_stop_turn_into_a_failed_batch() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({
            "rules": [{"head": "land/batch-*", "checks": [{"test": "SUCCESS"}]}],
            "fail": [{"command": "pr merge", "stderr": "GraphQL: Changes must be made through the merge queue"}]
        }),
    ));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    // Attempt 1 was `go`; the error is in status while it is retried.
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert!(
        batch["handoff_error"]
            .as_str()
            .unwrap()
            .contains("merge queue"),
        "{batch}"
    );
    let text = land.land(&["status"]);
    assert!(text.stdout.contains("merge queue"), "{}", text.stdout);
    land.step();
    assert_eq!(land.batch(1)["state"], "handed-off");
    let third = land.step();
    assert_eq!(third["failed"][0]["batch_id"], 1, "{third}");
    assert_eq!(land.batch(1)["state"], "github-failed");
    let reason = land.entry("agent/a")["hold_reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reason.contains("cannot be merged on GitHub"), "{reason}");
    assert!(reason.contains("merge queue"), "{reason}");
    assert_eq!(land.gh.count(&["pr", "merge"]), 3);
    land.step();
    assert_eq!(land.gh.count(&["pr", "merge"]), 3);

    // A person merges it on GitHub after all: it lands.
    land.gh.script(script(&land.origin, json!({})));
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a"]), "{report}");
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.entry("agent/a")["held"], false);
}

#[test]
fn a_handed_off_batch_nobody_can_merge_is_pulled_back_with_split() {
    // Without auto-merge the tool never tries the merge; the person who
    // sees the conflict on GitHub pulls the batch back.
    let land = two_batches_on_the_same_file();
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    land.step();
    assert_eq!(land.batch(1)["state"], "landed");
    assert_eq!(land.batch(2)["state"], "handed-off");
    let run = land.land(&["split", "2"]);
    run.assert_success();
    assert_eq!(land.batch(2)["state"], "discarded");
    assert_eq!(land.pr(2)["state"], "CLOSED");
    assert_eq!(land.entry("agent/second")["state"], "regular");
    assert_eq!(land.pr(3)["head"], "agent/second");
}

/// Put a foreign branch of this name on the remote, unknown to this clone.
fn foreign_remote_branch(land: &Land, name: &str) -> String {
    let sha = land.repo.git(&[
        "commit-tree",
        "-m",
        "somebody else's batch",
        &format!("{}^{{tree}}", land.local_sha("develop").unwrap()),
    ]);
    land.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "origin",
        &format!("{sha}:refs/heads/{name}"),
    ]);
    let _ = land.repo.try_git_in(
        land.repo.path(),
        &["update-ref", "-d", &format!("refs/remotes/origin/{name}")],
    );
    sha
}

#[test]
fn a_batch_branch_name_taken_on_the_remote_gives_the_batch_back_and_the_next_one_is_free() {
    let land = Land::new(Opts::default());
    let theirs_1 = foreign_remote_branch(&land, "land/batch-1");
    let theirs_2 = foreign_remote_branch(&land, "land/batch-2");
    land.pooled(&["a", "b"]);

    let run = land.land(&["go", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert!(
        value["handoff"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("origin/land/batch-1 already exists"),
        "{value}"
    );
    // Nothing was pushed over it, nothing is locked.
    assert_eq!(land.remote_sha("land/batch-1").unwrap(), theirs_1);
    assert_eq!(land.gh.count(&["pr", "create"]), 0);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "discarded");
    assert!(
        batch["note"].as_str().unwrap().contains("already exists"),
        "{batch}"
    );
    assert_eq!(land.pool(), ["agent/a", "agent/b"]);
    assert_eq!(land.entry("agent/a")["held"], false);

    // The next batch skips every taken name.
    land.land(&["go"]).assert_success();
    let sent = land.status()["batches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|batch| batch["state"] == "handed-off")
        .cloned()
        .expect("a batch was handed off");
    assert_eq!(sent["branch"], "land/batch-3");
    assert_eq!(land.pr(1)["head"], "land/batch-3");
    assert_eq!(land.remote_sha("land/batch-1").unwrap(), theirs_1);
    assert_eq!(land.remote_sha("land/batch-2").unwrap(), theirs_2);
    assert_eq!(land.entry("agent/a")["state"], "batched");
}

#[test]
fn a_batch_never_takes_a_name_the_last_fetch_saw_on_the_remote() {
    let land = Land::new(Opts::default());
    let theirs = foreign_remote_branch(&land, "land/batch-1");
    land.repo.git(&[
        "fetch",
        "--quiet",
        "origin",
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.pr(1)["head"], "land/batch-2");
    assert_eq!(land.remote_sha("land/batch-1").unwrap(), theirs);
    assert_eq!(land.remote_updates("land/batch-2"), 1);
}

/// `agent/u`, unknown, with an open PR; then rewritten: a new commit that
/// does not contain the pushed one.
fn rewritten_regular_branch(land: &Land) -> (String, String) {
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    let old = land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    assert_eq!(land.entry("agent/u")["handoff"], "pr_open");
    let develop = land.local_sha("develop").unwrap();
    land.repo
        .git(&["update-ref", "refs/heads/agent/u", &develop]);
    let new = land.repo.branch(
        "agent/u",
        &[("u.txt", "rewritten\n"), (".act-scenario.json", UNKNOWN)],
    );
    assert!(!land
        .repo
        .try_git_in(
            land.repo.path(),
            &["merge-base", "--is-ancestor", &old, &new]
        )
        .success());
    (old, new)
}

#[test]
fn a_rewritten_regular_branch_replaces_what_the_tool_pushed_and_keeps_its_pr() {
    let land = Land::new(Opts::default());
    let (old, new) = rewritten_regular_branch(&land);
    land.land(&["add", "agent/u"]).assert_success();
    // While the new commit waits for its check the PR stays in sight.
    let waiting = land.entry("agent/u");
    assert_eq!(waiting["state"], "queued");
    assert_eq!(waiting["pr_number"], 1);
    assert!(
        waiting["github"]
            .as_str()
            .unwrap()
            .starts_with(&format!("for the earlier commit {}", &old[..7])),
        "{waiting}"
    );
    land.step();
    assert_eq!(
        land.pr(1)["state"],
        "OPEN",
        "not closed while it may be reused"
    );

    land.land(&["work", "--once"]).assert_success();
    assert_eq!(land.entry("agent/u")["state"], "unknown");
    let report = land.step();
    assert_eq!(report["warnings"], json!([]), "{report}");
    assert_eq!(names(&report["submitted"], "branch"), ["agent/u"]);
    assert_eq!(land.remote_sha("agent/u").unwrap(), new);
    assert_eq!(land.remote_updates("agent/u"), 2);
    // The same PR, as after any force push.
    assert_eq!(land.gh.count(&["pr", "create"]), 1);
    assert_eq!(land.gh.prs().len(), 1);
    let entry = land.entry("agent/u");
    assert_eq!(entry["state"], "regular");
    assert_eq!(entry["pr_number"], 1);
    assert_eq!(entry["handoff"], "pr_open");

    // The gate still stands: nobody else may force this branch.
    let direct = land.repo.try_git_in(
        land.repo.path(),
        &[
            "push",
            "--force",
            "origin",
            &format!("{old}:refs/heads/agent/u"),
        ],
    );
    assert!(!direct.success(), "{}", direct.stderr);
    assert_eq!(land.remote_sha("agent/u").unwrap(), new);
}

#[test]
fn a_remote_branch_the_tool_did_not_push_is_never_overwritten() {
    let land = Land::new(Opts::default());
    let (_old, new) = rewritten_regular_branch(&land);
    // Meanwhile somebody else pushed to the branch.
    let theirs = foreign_remote_branch(&land, "agent/other");
    land.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "--force",
        "origin",
        &format!("{theirs}:refs/heads/agent/u"),
    ]);
    assert_eq!(land.check("agent/u")["state"], "unknown");
    let report = land.step();
    assert_eq!(report["submitted"], json!([]), "{report}");
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning
                .as_str()
                .unwrap()
                .contains("was not pushed by this tool; it is not overwritten")),
        "{report}"
    );
    assert_eq!(land.remote_sha("agent/u").unwrap(), theirs);
    let entry = land.entry("agent/u");
    assert_eq!(entry["commit"], new.as_str());
    assert!(
        entry["handoff_error"]
            .as_str()
            .unwrap()
            .contains("not overwritten"),
        "{entry}"
    );
}

#[test]
fn a_regular_pr_is_closed_not_merged_when_its_branch_moved_to_a_red_commit() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    let pushed = land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    let develop = land.remote_sha("develop").unwrap();
    // GitHub turns green ...
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/*", "checks": [{"test": "SUCCESS"}]}]}),
    ));
    // ... while the agent has committed again. Not yet added: not merged.
    land.repo.branch(
        "agent/u",
        &[("more.txt", "more\n"), (".act-scenario.json", RED)],
    );
    let moved = land.step();
    assert_eq!(names(&moved["followed"], "outcome"), ["green"], "{moved}");
    assert!(
        moved["warnings"][0]
            .as_str()
            .unwrap()
            .contains("the local branch has moved since"),
        "{moved}"
    );
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);

    // Added and checked: the new commit is red.
    assert_eq!(land.check("agent/u")["state"], "red");
    let report = land.step();
    assert_eq!(
        report["closed_prs"],
        json!(["https://github.com/standin/repo/pull/1"]),
        "{report}"
    );
    let pr = land.pr(1);
    assert_eq!(pr["state"], "CLOSED");
    let comment = pr["comments"][0].as_str().unwrap();
    assert!(comment.contains("is red locally"), "{comment}");
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
    assert_eq!(land.remote_sha("develop").unwrap(), develop);
    assert_eq!(land.remote_sha("agent/u").unwrap(), pushed);
    assert_eq!(land.entry("agent/u")["state"], "red");
    // Done: nothing is followed or closed twice.
    let calls = land.gh.calls().len();
    land.step();
    assert_eq!(land.gh.calls().len(), calls);
}

#[test]
fn a_removed_entry_takes_its_open_pr_with_it() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.branch("keep", Some(UNKNOWN));
    land.check("agent/keep");
    land.step();
    land.land(&["remove", "agent/u"]).assert_success();
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "agent/u", "checks": [{"test": "SUCCESS"}]},
                         {"head": "agent/keep", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    land.step();
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.pr(2)["state"], "OPEN");
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);
}

#[test]
fn a_hook_git_would_not_run_is_no_gate() {
    use std::os::unix::fs::PermissionsExt;
    let land = Land::new(Opts::default());
    land.pooled(&["a"]);
    let hook = land.repo.path().join(".git/hooks/pre-push");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();

    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("is not executable, so git does not run the gate; run `git land init`"),
        "{}",
        run.stdout
    );
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert!(land.gh.calls().is_empty());

    land.land(&["init"]).assert_success();
    let report = land.step();
    assert_eq!(names(&report["submitted"], "branch"), ["land/batch-1"]);
}

/// `test` and `extra`, both runnable here.
const TWO_RUNNABLE: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
  extra:
    runs-on: ubuntu-latest
    steps:
      - name: Extra
        run: ./extra.sh
";

/// `.act-scenario.json` that makes `extra` unjudgeable wherever it is in
/// the tree, for a reason that is about the job.
const EXTRA_UNKNOWN: &str = r#"{"jobs": {"extra": "skipped-unsupported-runner"}}"#;

/// `detect` runs, `deploy` is gated on one of its outputs; with `mac`,
/// a third job that cannot run here at all.
fn gated_workflow(with_mac: bool) -> String {
    let mut text = "name: CI
on: [push, pull_request]
jobs:
  detect:
    runs-on: ubuntu-latest
    steps:
      - run: ./detect.sh
  deploy:
    needs: detect
    if: needs.detect.outputs.deploy == 'true'
    runs-on: ubuntu-latest
    steps:
      - run: ./deploy.sh
"
    .to_string();
    if with_mac {
        text.push_str("  mac:\n    runs-on: macos-latest\n    steps:\n      - run: ./build.sh\n");
    }
    text
}

/// `.act-scenario.json` with what act prints (with `-v`) when `detect`
/// passes and `deploy` is skipped by its own `if:`.
fn deploy_skipped_by_its_condition() -> String {
    let line = |job: &str, result: &str, level: &str, msg: &str| {
        json!({"dryrun": false, "job": format!("CI/{job}"), "jobID": job, "jobResult": result,
               "level": level, "matrix": {}, "msg": msg})
        .to_string()
    };
    let lines = [
        line("detect", "success", "info", "🏁  Job succeeded"),
        line(
            "deploy",
            "skipped",
            "debug",
            "Skipping job 'deploy' due to 'needs.detect.outputs.deploy == 'true''",
        ),
    ];
    json!({"raw": {"stdout": lines.join("\n") + "\n", "stderr": "", "exit_code": 0}}).to_string()
}

// D3: a job its own condition skipped is neither "unknown" nor "not
// verified locally".
#[test]
fn a_job_skipped_by_its_condition_is_listed_apart_from_the_not_verified_ones() {
    let workflow = gated_workflow(false);
    let land = Land::new(Opts {
        workflow: Some(&workflow),
        act: "if_skipped = \"not-applicable\"",
        ..Opts::default()
    });
    land.branch("a", Some(&deploy_skipped_by_its_condition()));
    let entry = land.check("agent/a");
    assert_eq!(entry["state"], "green", "{entry}");

    // `status <branch>` says skipped, as `check` and `go` do.
    let run = land.land(&["status", "agent/a"]);
    run.assert_success();
    let line = run
        .stdout
        .lines()
        .find(|line| line.contains("CI / deploy"))
        .unwrap_or_else(|| panic!("{}", run.stdout));
    assert!(line.contains("  skipped  not-applicable: "), "{line}");
    assert!(!line.contains("unknown"), "{line}");

    let run = land.land(&["go"]);
    run.assert_success();
    let body = land.pr(1)["body"].as_str().unwrap().to_string();
    assert!(
        body.contains("- **Final local run:** 1 green, 1 skipped\n"),
        "{body}"
    );
    assert!(
        body.contains("- **Not verified locally:** nothing\n"),
        "{body}"
    );
    assert!(
        body.contains("Nothing: every job has a local verdict."),
        "{body}"
    );
    assert!(
        body.contains(
            "## Skipped locally by their own condition\n\nNot a gap in the local check: GitHub will evaluate the same condition.\n\n- `CI / deploy`"
        ),
        "{body}"
    );
    assert!(body.contains("| `CI / deploy` | skipped |"), "{body}");
    assert!(!body.contains("| unknown |"), "{body}");
}

// D3, the other list: a job that really cannot be judged stays "not
// verified locally" and is counted as unknown, apart from the skipped one.
#[test]
fn an_unjudgeable_job_and_a_skipped_job_are_counted_separately() {
    let workflow = gated_workflow(true);
    let land = Land::new(Opts {
        workflow: Some(&workflow),
        act: "if_skipped = \"not-applicable\"",
        batch: Some(
            "max_commits = 0\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true",
        ),
        ..Opts::default()
    });
    land.branch("a", Some(&deploy_skipped_by_its_condition()));
    let entry = land.check("agent/a");
    assert_eq!(entry["state"], "unknown", "{entry}");
    let run = land.land(&["go"]);
    run.assert_success();
    let body = land.pr(1)["body"].as_str().unwrap().to_string();
    assert!(
        body.contains("- **Final local run:** 1 green, 1 unknown, 1 skipped\n"),
        "{body}"
    );
    assert!(
        body.contains("- **Not verified locally:** 1 job\n"),
        "{body}"
    );
    let not_verified = body
        .split("GitHub's run is the only check for these jobs:")
        .nth(1)
        .unwrap_or_else(|| panic!("{body}"))
        .split("\n## ")
        .next()
        .unwrap();
    assert!(not_verified.contains("`CI / mac`"), "{body}");
    assert!(!not_verified.contains("`CI / deploy`"), "{body}");
    let skipped = body
        .split("## Skipped locally by their own condition")
        .nth(1)
        .unwrap_or_else(|| panic!("{body}"))
        .split("\n## ")
        .next()
        .unwrap();
    assert!(skipped.contains("`CI / deploy`"), "{body}");
    assert!(!skipped.contains("`CI / mac`"), "{body}");
    assert!(body.contains("| `CI / mac` | unknown |"), "{body}");
    assert!(body.contains("| `CI / deploy` | skipped |"), "{body}");
}

// D4: `status` and the step read a PR the same way.
#[test]
fn status_does_not_call_a_pr_green_while_the_step_waits_for_an_expected_check() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        handoff: "auto_merge = true",
        ..Opts::default()
    });
    // GitHub reports `test` as done and nothing at all about `extra`.
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            [{"name": "test", "state": "SUCCESS", "seconds": 90}]
        ]}]}),
    ));
    land.pooled(&["a"]);
    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout.contains("batch 1: GitHub is still checking"),
        "{}",
        run.stdout
    );
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["waiting"]);
    let batch = land.batch(1);
    assert_eq!(
        batch["github"], "checks running (not judged yet: extra)",
        "{batch}"
    );
    let run = land.land(&["status"]);
    assert!(
        !run.stdout.contains("green, waiting for a merge"),
        "{}",
        run.stdout
    );
    assert_eq!(land.gh.count(&["pr", "merge"]), 0);

    // Once every expected check is in, both say green (and it merges).
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [[
            {"name": "test", "state": "SUCCESS", "seconds": 90},
            {"name": "extra", "state": "SUCCESS", "seconds": 5}
        ]]}]}),
    ));
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["merged"]);
}

// ---- D5: green alone, the merge cannot be judged -----------------------------

/// The regular PRs the stand-in holds, as (head, body).
fn regular_prs(land: &Land) -> Vec<(String, String)> {
    land.gh
        .prs()
        .into_iter()
        .map(|pr| {
            (
                pr["head"].as_str().unwrap().to_string(),
                pr["body"].as_str().unwrap().to_string(),
            )
        })
        .filter(|(head, _)| !head.starts_with("land/"))
        .collect()
}

#[test]
fn a_green_branch_whose_merge_cannot_be_judged_travels_alone() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        ..Opts::default()
    });
    let shas = land.pooled(&["a", "b"]);
    // Merged content decides: with `macos.txt` (from the target) next to
    // a branch's own file, `extra` cannot run here. The target alone can
    // still be judged.
    land.act_rules(json!({"rules": [{
        "when": {"all": [
            {"file_exists": "macos.txt"},
            {"any": [{"file_exists": "a.txt"}, {"file_exists": "b.txt"}]}
        ]},
        "scenario": {"discover": true, "default": "success",
                     "jobs": {"extra": "skipped-unsupported-runner"}}
    }]}));
    let target = land.target_gains(&[("macos.txt", "x\n")]);

    let run = land.land(&["go"]);
    assert_eq!(run.status, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout
            .contains("the final run could not be judged, twice")
            && run
                .stdout
                .contains("the branches go to GitHub as regular PRs"),
        "{}",
        run.stdout
    );
    // The target alone is fine, so nothing claims every batch is doomed.
    assert!(
        !run.stdout.contains("unknown_joins_batch"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("handoff:   sent agent/a at ")
            && run.stdout.contains("handoff:   sent agent/b at "),
        "{}",
        run.stdout
    );

    let batch = land.batch(1);
    assert_eq!(batch["state"], "failed-local");
    assert_eq!(batch["outcome"], "merge-unknown");
    for (name, sha) in ["agent/a", "agent/b"].iter().zip(&shas) {
        let entry = land.entry(name);
        assert_eq!(entry["state"], "regular", "{entry}");
        assert_eq!(entry["verdict"], "green", "{entry}");
        assert_eq!(land.remote_sha(name).as_deref(), Some(sha.as_str()));
    }
    // Each on its own, no integration branch.
    assert!(
        !land.remote_refs().iter().any(|name| name.contains("land/")),
        "{:?}",
        land.remote_refs()
    );
    let prs = regular_prs(&land);
    assert_eq!(prs.len(), 2, "{prs:?}");
    assert_eq!(land.gh.prs().len(), 2);
    for (head, body) in &prs {
        assert!(
            body.contains(&format!(
                "this branch is green on its own; the merge with `develop` at `{}` could not be judged locally: `CI / extra` (`",
                &target[..7]
            )),
            "{head}: {body}"
        );
        assert!(
            body.contains("- **Why not in a batch:** green on its own; the merged result could not be judged locally (1 job)"),
            "{head}: {body}"
        );
        assert!(!body.contains("could not judge every job"), "{body}");
    }

    // Idempotent: nothing is sent twice, and the PRs are followed.
    let report = land.step();
    assert!(
        report["submitted"].as_array().unwrap().is_empty(),
        "{report}"
    );
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert!(land.pool().is_empty());
}

#[test]
fn a_target_that_is_unjudgeable_by_itself_is_named_as_the_cause() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        ..Opts::default()
    });
    land.pooled(&["a"]);
    // The target's own tree now makes `extra` unjudgeable: every merge
    // with it will be.
    land.target_gains(&[(".act-scenario.json", EXTRA_UNKNOWN)]);

    let run = land.land(&["go"]);
    assert_eq!(run.status, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("alone is unknown for the same jobs: every batch will be unknown until that changes; consider batch.unknown_joins_batch"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("every branch will travel alone until that changes; consider `batch.unknown_joins_batch = true`"),
        "{}",
        run.stdout
    );
    assert_eq!(land.entry("agent/a")["state"], "regular");
    assert_eq!(regular_prs(&land).len(), 1);
    // `status` keeps saying it, in the batch's line.
    let run = land.land(&["status"]);
    assert!(
        run.stdout.contains("alone is unknown for the same jobs"),
        "{}",
        run.stdout
    );
}

// With the switch on, the batch module's own rule stands untouched: a job
// that was green on every member and is unknown in the final run counts,
// the outcome is plain `unknown`, and nothing travels alone.
#[test]
fn with_unknown_joins_batch_an_unjudgeable_merge_is_not_sent_the_regular_way() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        batch: Some(
            "max_commits = 0\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true",
        ),
        ..Opts::default()
    });
    land.pooled(&["a", "b"]);
    land.target_gains(&[(".act-scenario.json", EXTRA_UNKNOWN)]);

    let run = land.land(&["go"]);
    assert_eq!(run.status, 2, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(land.batch(1)["outcome"], "unknown");
    assert_eq!(land.gh.count(&["pr"]), 0);
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert_eq!(land.pool(), ["agent/a", "agent/b"]);
    // Not silent either: the pool is reported as waiting.
    assert!(
        run.stdout
            .contains("the pool is waiting: the last assembly (batch 1) "),
        "{}",
        run.stdout
    );
}

#[test]
fn a_merge_that_is_unknown_because_of_the_machine_sends_nothing_and_says_so() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        ..Opts::default()
    });
    land.pooled(&["a", "b"]);
    // Docker goes away for every run on the merged tree.
    land.act_rules(json!({"rules": [{
        "when": {"file_exists": ["a.txt", "b.txt"]},
        "scenario": "auto-docker-down"
    }]}));

    let run = land.land(&["go"]);
    assert_eq!(run.status, 2, "{}\n{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("the pool is unchanged"),
        "{}",
        run.stdout
    );
    let batch = land.batch(1);
    assert_eq!(batch["state"], "failed-local");
    assert_eq!(batch["outcome"], "unknown");
    // Nothing left the machine and the pool is what it was.
    assert_eq!(land.remote_refs(), ["refs/heads/develop"]);
    assert_eq!(land.gh.count(&["pr"]), 0);
    assert_eq!(land.pool(), ["agent/a", "agent/b"]);
    for name in ["agent/a", "agent/b"] {
        assert_eq!(land.entry(name)["state"], "green");
    }

    // Visible: the step says it (the runner logs a step's warnings once
    // per text, and the text does not change while it lasts) ...
    // (In process: a step alone, without `go` assembling again.)
    let ctx = land.ctx();
    let first = git_land::handoff::step(&ctx).unwrap();
    let second = git_land::handoff::step(&ctx).unwrap();
    let warning = |report: &git_land::handoff::StepReport| {
        report
            .warnings
            .iter()
            .find(|text| text.starts_with("the pool is waiting: the last assembly (batch 1) "))
            .cloned()
            .unwrap_or_else(|| panic!("{report:?}"))
    };
    // `go` said it too, right after the assembly.
    assert!(
        run.stdout
            .contains("the pool is waiting: the last assembly (batch 1) "),
        "{}",
        run.stdout
    );
    assert_eq!(warning(&first), warning(&second));
    assert!(
        warning(&first).contains("ended without a batch (unknown)")
            && warning(&first).contains("The next automatic attempt is due at "),
        "{}",
        warning(&first)
    );
    // ... and so does `status`: outcome, reason, next attempt.
    let status = land.status();
    let last = &status["triggers"]["last_failure"];
    assert_eq!(last["outcome"], "unknown", "{status}");
    assert!(last["batch_id"].is_i64(), "{status}");
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .contains("could not be judged"),
        "{status}"
    );
    assert_eq!(
        last["retry_in_seconds"],
        git_land::batch::RETRY_AFTER_FAILURE_SECONDS,
        "{status}"
    );
    let run = land.land(&["status"]);
    let line = run
        .stdout
        .lines()
        .find(|line| line.starts_with("waiting:   batch "))
        .unwrap_or_else(|| panic!("{}", run.stdout));
    assert!(
        line.contains("ended without a batch")
            && line.contains("(unknown)")
            && line.contains("the next automatic attempt is due in 30m"),
        "{line}"
    );
    // Still nothing sent after all those steps.
    assert_eq!(land.gh.count(&["pr"]), 0);
}

#[test]
fn a_red_merge_is_bisected_even_when_another_job_cannot_be_judged() {
    let land = Land::new(Opts {
        workflow: Some(TWO_RUNNABLE),
        ..Opts::default()
    });
    land.pooled(&["a", "b"]);
    // Together the two are red, and `extra` cannot be judged on top.
    land.act_rules(json!({"rules": [{
        "when": {"file_exists": ["a.txt", "b.txt"]},
        "scenario": {"discover": true, "default": "success", "jobs": {
            "test": {"result": "failure", "step": "Run tests"},
            "extra": "skipped-unsupported-runner"
        }}
    }]}));

    let run = land.land(&["go"]);
    run.assert_success();
    // Bisect named the culprit; the rest went out as a batch.
    assert_eq!(land.entry("agent/b")["state"], "red");
    assert_eq!(land.entry("agent/a")["state"], "batched");
    assert_eq!(land.batch(1)["outcome"], "ready");
    // Nothing travelled alone, and the red branch never left the machine.
    assert!(regular_prs(&land).is_empty());
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(land.remote_sha("agent/a"), None);
    assert_eq!(land.remote_sha("agent/b"), None);
    land.step();
    assert!(regular_prs(&land).is_empty());
}

// A batch that was assembled earlier and only waits for the handoff: `go`
// has nothing to batch, sends it, and that is a success.
#[test]
fn go_with_an_empty_pool_that_sends_what_was_waiting_succeeds_and_says_so() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a"]);

    let run = land.land(&["go"]);
    run.assert_success();
    let mut lines = run.stdout.lines();
    assert_eq!(
        lines.next(),
        Some("nothing new to batch; sent what was waiting:"),
        "{}",
        run.stdout
    );
    assert!(
        lines
            .next()
            .unwrap()
            .starts_with("handoff:   sent batch 1 at "),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("the pool is empty"), "{}", run.stdout);
    assert_eq!(land.batch(1)["state"], "handed-off");

    // Nothing to batch and nothing moved (the PR waits for a person): 1.
    let run = land.land(&["go"]);
    run.assert_status(1);
    assert!(
        run.stdout
            .starts_with("nothing to batch: the pool is empty"),
        "{}",
        run.stdout
    );

    // `--json` says the same.
    let other = Land::new(Opts::default());
    other.ready_batch(&["a"]);
    let run = other.land(&["go", "--json"]);
    run.assert_success();
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["status"], "empty-pool");
    assert_eq!(value["advanced"], true);
    assert_eq!(names(&value["sent"], "branch"), ["land/batch-1"]);
    let run = other.land(&["go", "--json"]);
    run.assert_status(1);
    let value: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(value["advanced"], false);
    assert!(value["sent"].as_array().unwrap().is_empty());
}

// Jobs their own condition skipped are not waited for on GitHub, and the
// step and `status` read the PR the same way (D4, both directions).
#[test]
fn the_step_and_status_agree_on_a_pr_whose_local_run_had_not_applicable_jobs() {
    let workflow = gated_workflow(false);
    let land = Land::new(Opts {
        workflow: Some(&workflow),
        act: "if_skipped = \"not-applicable\"",
        ..Opts::default()
    });
    // GitHub reports the job that ran and nothing for the skipped one.
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            [{"name": "detect", "state": "SUCCESS", "seconds": 60}]
        ]}]}),
    ));
    land.branch("a", Some(&deploy_skipped_by_its_condition()));
    assert_eq!(land.check("agent/a")["state"], "green");

    let run = land.land(&["go"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("batch 1: green on GitHub, waiting for a person to merge"),
        "{}",
        run.stdout
    );
    for _ in 0..2 {
        let report = land.step();
        assert_eq!(names(&report["followed"], "outcome"), ["green"]);
        assert_eq!(land.batch(1)["github"], "green, waiting for a merge");
    }

    // The same PR while a check is still running: both say so.
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "land/batch-*", "checks": [
            [{"name": "detect", "state": "IN_PROGRESS"}]
        ]}]}),
    ));
    let report = land.step();
    assert_eq!(names(&report["followed"], "outcome"), ["waiting"]);
    assert_eq!(land.batch(1)["github"], "checks running");
}
