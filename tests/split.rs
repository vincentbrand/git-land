//! `git land split <batch>`: a batch that failed on GitHub is given up and
//! each of its branches goes to GitHub as a regular PR.

mod common;
mod handoff_support;
mod orchestrate_support;

use git_land::handoff::{self, HandoffStatus};
use orchestrate_support::{script, Land, Opts};
use serde_json::json;

/// A batch of `agent/a` and `agent/b` that GitHub turned down; every
/// other PR is still running.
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
fn split_sends_every_member_as_a_regular_pr_and_closes_the_batch_pr() {
    let land = failed_batch();
    let a = land.local_sha("agent/a").unwrap();
    let b = land.local_sha("agent/b").unwrap();

    let run = land.land(&["split", "1"]);
    run.assert_success();
    assert!(
        run.stdout
            .starts_with("batch 1: given up; 2 branches go to GitHub on their own\n"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("handoff:   sent agent/a at "),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("handoff:   sent agent/b at "),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("handoff:   closed https://github.com/standin/repo/pull/1"),
        "{}",
        run.stdout
    );

    // Each member under its own name at exactly the commit of the batch.
    assert_eq!(land.remote_sha("agent/a").unwrap(), a);
    assert_eq!(land.remote_sha("agent/b").unwrap(), b);
    assert_eq!(land.remote_updates("agent/a"), 1);
    assert_eq!(land.remote_updates("agent/b"), 1);
    for (number, branch) in [(2, "agent/a"), (3, "agent/b")] {
        let pr = land.pr(number);
        assert_eq!(pr["head"], branch);
        assert_eq!(pr["base"], "develop");
        assert_eq!(pr["state"], "OPEN");
        assert_eq!(pr["labels"], json!(["land:unverified-locally"]));
        let body = pr["body"].as_str().unwrap();
        assert!(body.contains("split from failed batch `1`"), "{body}");
        assert!(body.contains("| `CI / test` | green |"), "{body}");
        let entry = land.entry(branch);
        assert_eq!(entry["state"], "regular");
        assert_eq!(entry["held"], false);
        assert_eq!(entry["pr_number"], number);
    }

    // The batch PR is closed, with a comment that lists what replaced it.
    let old = land.pr(1);
    assert_eq!(old["state"], "CLOSED");
    let comment = old["comments"][0].as_str().unwrap();
    assert!(comment.contains("git land split"), "{comment}");
    assert!(
        comment.contains("/pull/2") && comment.contains("/pull/3"),
        "{comment}"
    );
    let batch = land.batch(1);
    assert_eq!(batch["state"], "discarded");
    assert_eq!(batch["handoff"], "abandoned");
    assert!(
        batch["note"].as_str().unwrap().contains("agent/a, agent/b"),
        "{batch}"
    );
    assert_eq!(land.local_sha("land/batch-1"), None);
    let ctx = land.ctx();
    let conn = ctx.open_db().unwrap();
    let rows = handoff::handoffs_for_batch(&conn, "1").unwrap();
    assert_eq!(
        rows.iter().map(|row| row.status).collect::<Vec<_>>(),
        [
            HandoffStatus::Abandoned,
            HandoffStatus::PrOpen,
            HandoffStatus::PrOpen
        ]
    );

    // Stepping on changes nothing; the batch PR is not touched again.
    land.step();
    assert_eq!(land.gh.count(&["pr", "create"]), 3);
    assert_eq!(land.gh.count(&["pr", "close"]), 1);
    // Splitting twice is refused.
    let again = land.land(&["split", "1"]);
    again.assert_status(4);
    assert!(
        again.stderr.contains("batch 1 is discarded"),
        "{}",
        again.stderr
    );
}

#[test]
fn split_leaves_a_member_that_moved_to_the_queue() {
    let land = failed_batch();
    // The agent of `a` already committed a fix.
    let fixed = land.repo.branch("agent/a", &[("fix.txt", "fixed\n")]);

    let run = land.land(&["split", "1"]);
    run.assert_success();
    assert!(
        run.stdout.contains("not sent:  agent/a: it moved to "),
        "{}",
        run.stdout
    );
    let a = land.entry("agent/a");
    assert_eq!(a["state"], "queued");
    assert_eq!(a["commit"], fixed.as_str());
    assert_eq!(land.remote_sha("agent/a"), None);
    assert_eq!(land.entry("agent/b")["state"], "regular");
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.batch(1)["state"], "discarded");
}

#[test]
fn split_survives_a_gh_failure_and_finishes_on_the_next_step() {
    let land = failed_batch();
    land.gh.script(script(
        &land.origin,
        json!({
            "rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}],
            "fail": [{"command": "pr create", "head": "agent/b", "times": 1, "stderr": "HTTP 502"}]
        }),
    ));
    let run = land.land(&["split", "1"]);
    run.assert_status(1);
    assert!(
        run.stdout.contains("warning: agent/b was not sent"),
        "{}",
        run.stdout
    );
    // One PR is there; the batch PR waits until all of them are.
    assert_eq!(land.entry("agent/a")["handoff"], "pr_open");
    let b = land.entry("agent/b");
    assert_eq!(b["state"], "regular");
    assert_eq!(b["handoff"], "pushed");
    assert_eq!(land.pr(1)["state"], "OPEN");
    assert_eq!(land.batch(1)["state"], "discarded");

    let report = land.step();
    assert_eq!(report["submitted"][0]["branch"], "agent/b");
    assert_eq!(
        report["closed_prs"],
        json!(["https://github.com/standin/repo/pull/1"])
    );
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.gh.prs().len(), 3);
    assert_eq!(land.remote_updates("agent/b"), 1);
}

#[test]
fn split_says_clearly_what_it_cannot_do() {
    let land = Land::new(Opts::default());
    // No state at all.
    let fresh = land.land(&["split", "1"]);
    fresh.assert_status(4);
    assert!(
        fresh.stderr.contains("there is no batch 1"),
        "{}",
        fresh.stderr
    );

    land.ready_batch(&["a"]);
    for (arg, message) in [("9", "there is no batch 9"), ("x", "`x` is not a batch id")] {
        let run = land.land(&["split", arg]);
        run.assert_status(4);
        assert!(run.stderr.contains(message), "{arg}: {}", run.stderr);
        assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
        assert_eq!(run.stdout, "");
    }
    // Nothing was changed by any of them.
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(land.entry("agent/a")["state"], "batched");
    assert_eq!(land.gh.count(&["pr", "close"]), 0);

    // A batch that is over cannot be split.
    land.land(&["go"]).assert_success();
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    land.step();
    let landed = land.land(&["split", "1"]);
    landed.assert_status(4);
    assert!(
        landed.stderr.contains("batch 1 is landed: it has landed"),
        "{}",
        landed.stderr
    );
}

#[test]
fn split_pulls_back_a_handed_off_batch_and_sends_its_branches_one_by_one() {
    let land = Land::new(Opts::default());
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    land.pooled(&["a", "b"]);
    land.land(&["go"]).assert_success();
    assert_eq!(land.batch(1)["state"], "handed-off");

    let run = land.land(&["split", "1"]);
    run.assert_success();
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.pr(1)["state"], "CLOSED");
    for (number, branch) in [(2, "agent/a"), (3, "agent/b")] {
        assert_eq!(land.pr(number)["head"], branch);
        let entry = land.entry(branch);
        assert_eq!(entry["state"], "regular");
        assert_eq!(entry["held"], false);
    }
}

#[test]
fn split_frees_a_ready_batch_that_could_not_be_sent() {
    let land = Land::new(Opts::default());
    land.ready_batch(&["a", "b"]);
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}),
    ));
    let run = land.land(&["split", "1"]);
    run.assert_success();
    assert_eq!(land.batch(1)["state"], "discarded");
    assert_eq!(land.remote_sha("land/batch-1"), None);
    assert_eq!(land.gh.prs().len(), 2);
    assert_eq!(land.entry("agent/a")["state"], "regular");
    assert_eq!(land.entry("agent/b")["state"], "regular");
}
