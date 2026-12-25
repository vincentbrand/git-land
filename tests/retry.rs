//! `git land retry <batch>`: a batch that failed on GitHub is given up and
//! its branches are assembled into a new batch.

mod common;
mod handoff_support;
mod orchestrate_support;

use git_land::handoff::{self, HandoffStatus};
use orchestrate_support::{script, Land, Opts};
use serde_json::json;

/// A batch of `agent/a` and `agent/b` that GitHub turned down; later
/// batches are still running.
fn failed_batch() -> Land {
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [
            {"head": "land/batch-1", "checks": [{"test": "FAILURE"}]},
            {"head": "*", "checks": [{"test": "IN_PROGRESS"}]}
        ]}),
    ));
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "github-failed");
    land
}

#[test]
fn retry_after_a_fix_sends_a_new_batch_and_closes_the_old_pr() {
    let land = failed_batch();
    let old_head = land.remote_sha("land/batch-1").unwrap();
    // The agent commits the fix; nobody runs `git land add`.
    let fixed = land.repo.branch("agent/a", &[("fix.txt", "fixed\n")]);
    let b = land.local_sha("agent/b").unwrap();

    let run = land.land(&["retry", "1"]);
    run.assert_success();
    assert!(
        run.stdout
            .starts_with("batch 1: given up; 2 branches are back in the pool\n"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("assembly:  batch 2 is ready"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("handoff:   sent batch 2 at "),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("handoff:   closed https://github.com/standin/repo/pull/1"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("result:    batch 2 replaces batch 1"),
        "{}",
        run.stdout
    );

    // The new batch: a fresh merge with the fix, its own branch and PR.
    let new_head = land.remote_sha("land/batch-2").unwrap();
    assert_ne!(new_head, old_head);
    let merged = land.repo.git(&[
        "log",
        "--first-parent",
        "--merges",
        "--format=%P",
        "land/batch-2",
    ]);
    let merged: Vec<&str> = merged
        .lines()
        .filter_map(|line| line.split(' ').nth(1))
        .collect();
    assert!(
        merged.contains(&fixed.as_str()) && merged.contains(&b.as_str()),
        "{merged:?}"
    );
    let pr = land.pr(2);
    assert_eq!(pr["head"], "land/batch-2");
    assert_eq!(pr["state"], "OPEN");
    let body = pr["body"].as_str().unwrap();
    assert!(
        body.contains("- **Closed by:** `git land retry` of batch `1`"),
        "{body}"
    );
    let new = land.batch(2);
    assert_eq!(new["state"], "handed-off");
    assert_eq!(new["pr_number"], 2);
    for branch in ["agent/a", "agent/b"] {
        let entry = land.entry(branch);
        assert_eq!(entry["state"], "batched");
        assert_eq!(entry["batch_id"], 2);
        assert_eq!(entry["held"], false);
    }
    assert_eq!(land.entry("agent/a")["commit"], fixed.as_str());

    // The old one: closed with a pointer, given up, its branch left on
    // the remote.
    let old = land.pr(1);
    assert_eq!(old["state"], "CLOSED");
    let comment = old["comments"][0].as_str().unwrap();
    assert!(
        comment.contains("Superseded by batch 2 (https://github.com/standin/repo/pull/2)"),
        "{comment}"
    );
    let batch = land.batch(1);
    assert_eq!(batch["state"], "discarded");
    assert_eq!(batch["handoff"], "abandoned");
    assert_eq!(land.remote_sha("land/batch-1").unwrap(), old_head);
    assert_eq!(land.local_sha("land/batch-1"), None);
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert_eq!(land.gh.count(&["pr", "close"]), 1);
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    assert_eq!(
        handoff::handoffs_for_batch(&conn, "1").unwrap()[0].status,
        HandoffStatus::Abandoned
    );
    assert_eq!(handoff::open_handoffs(&conn).unwrap().len(), 1);

    // Retrying the retried batch is refused.
    let again = land.land(&["retry", "1"]);
    again.assert_status(4);
    assert!(
        again.stderr.contains("batch 1 is discarded"),
        "{}",
        again.stderr
    );
}

#[test]
fn retry_with_gh_down_loses_nothing_and_finishes_later() {
    let land = failed_batch();
    land.gh
        .script(json!({"remote": land.origin, "auth": {"ok": false}}));
    let run = land.land(&["retry", "1"]);
    run.assert_status(1);
    assert!(run.stdout.contains("is not logged in"), "{}", run.stdout);
    assert!(
        run.stdout
            .contains("result:    batch 2 is ready but was not sent"),
        "{}",
        run.stdout
    );
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.batch(2)["state"], "ready");
    assert_eq!(land.pr(1)["state"], "OPEN");
    assert_eq!(land.entry("agent/a")["state"], "batched");

    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    let report = land.step();
    assert_eq!(report["submitted"][0]["branch"], "land/batch-2");
    assert_eq!(
        report["closed_prs"],
        json!(["https://github.com/standin/repo/pull/1"])
    );
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert!(land.pr(1)["comments"][0]
        .as_str()
        .unwrap()
        .contains("/pull/2"));
    assert_eq!(land.batch(2)["state"], "handed-off");
}

#[test]
fn retry_says_clearly_what_it_cannot_do() {
    let land = Land::new(Opts::default());
    let fresh = land.land(&["retry", "1"]);
    fresh.assert_status(4);
    assert!(
        fresh.stderr.contains("there is no batch 1"),
        "{}",
        fresh.stderr
    );

    land.ready_batch(&["a"]);
    for (arg, message) in [
        ("9", "there is no batch 9"),
        ("land/batch-9", "there is no batch 9"),
        ("nope", "`nope` is not a batch id"),
    ] {
        let run = land.land(&["retry", arg]);
        run.assert_status(4);
        assert!(run.stderr.contains(message), "{arg}: {}", run.stderr);
        assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
        assert_eq!(run.stdout, "");
    }
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(land.entry("agent/a")["state"], "batched");
    assert!(land.gh.count(&["pr"]) == 0);
}

#[test]
fn retry_pulls_back_a_batch_that_is_handed_off_and_closes_its_pr() {
    // GitHub has not turned the batch down; a person decides not to wait.
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "handed-off");

    let run = land.land(&["retry", "1"]);
    run.assert_success();
    assert!(
        run.stdout.contains("result:    batch 2 replaces batch 1"),
        "{}",
        run.stdout
    );
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.batch(2)["state"], "handed-off");
    let old = land.pr(1);
    assert_eq!(old["state"], "CLOSED");
    assert!(old["comments"][0]
        .as_str()
        .unwrap()
        .contains("Superseded by batch 2"));
    assert_eq!(land.pr(2)["state"], "OPEN");
    for branch in ["agent/a", "agent/b"] {
        let entry = land.entry(branch);
        assert_eq!(entry["state"], "batched");
        assert_eq!(entry["batch_id"], 2);
        assert_eq!(entry["held"], false);
    }
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
}

#[test]
fn retry_frees_a_ready_batch_that_could_not_be_sent() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a"]);
    // gh keeps failing: the batch stays `ready` and says why.
    land.gh.script(script(
        &land.origin,
        json!({"fail": [{"command": "pr create", "stderr": "HTTP 500"}]}),
    ));
    land.land(&["go"]).assert_status(1);
    let stuck = land.batch(1);
    assert_eq!(stuck["state"], "ready");
    assert!(
        stuck["handoff_error"]
            .as_str()
            .unwrap()
            .contains("HTTP 500"),
        "{stuck}"
    );
    let text = land.land(&["status"]);
    assert!(text.stdout.contains("HTTP 500"), "{}", text.stdout);

    land.gh.script(json!({"remote": land.origin}));
    let run = land.land(&["retry", "1"]);
    run.assert_success();
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.batch(2)["state"], "handed-off");
    assert_eq!(land.entry("agent/a")["batch_id"], 2);
    assert_eq!(land.pr(1)["head"], "land/batch-2");
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    assert_eq!(
        handoff::handoffs_for_batch(&conn, "1").unwrap()[0].status,
        HandoffStatus::Abandoned
    );
}

#[test]
fn retry_reports_the_batch_a_trigger_assembled_while_the_fix_was_checked() {
    let land = failed_batch();
    land.repo.branch("agent/a", &[("fix.txt", "fixed\n")]);
    // From now on every green commit closes a batch.
    land.configure(Opts {
        batch: Some("max_commits = 1\nmax_lines = 0\nmax_age_hours = 0"),
        ..Opts::default()
    });
    let run = land.land(&["retry", "1"]);
    run.assert_success();
    assert!(!run.stdout.contains("no new batch"), "{}", run.stdout);
    assert!(run.stdout.contains("replaces batch 1"), "{}", run.stdout);
    assert_eq!(land.entry("agent/a")["state"], "batched");
    assert_eq!(land.entry("agent/b")["state"], "batched");
}
