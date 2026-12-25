//! The background runner end to end: a commit on a watched branch ends up
//! merged into `develop` of the (local, bare) origin, or as a regular PR,
//! or held as red, with no command typed other than starting the runner.
//! Stand-ins for `act` and `gh`.

mod common;
mod daemon_support;
mod handoff_support;

use daemon_support::{Rig, Settings, RED, UNKNOWN};
use git_land::batch::BatchState;
use git_land::handoff::HandoffStatus;
use git_land::queue::State;
use serde_json::json;

fn landed(rig: &Rig, branches: &[&str]) -> bool {
    branches
        .iter()
        .all(|branch| rig.state_of(branch) == Some(State::Landed))
}

#[test]
fn a_commit_on_a_watched_branch_lands_in_develop_with_no_command_typed() {
    let rig = Rig::new(&Settings {
        max_commits: 2,
        ..Settings::default()
    });
    let develop_before = rig.repo.git_in(&rig.origin, &["rev-parse", "develop"]);
    rig.branch("agent/a", None);
    rig.branch("agent/b", None);

    // The only command: the runner, for a bounded number of iterations.
    rig.run_iterations(4);

    rig.assert_landed(&["agent/a", "agent/b"]);
    // One batch, one PR, one push of one integration branch.
    let batches = rig.batches();
    assert_eq!(batches.len(), 1, "{}", rig.dump());
    assert_eq!(batches[0].state, BatchState::Landed);
    assert_eq!(batches[0].trigger.kind.as_str(), "commits");
    assert_eq!(
        rig.prs(),
        vec![("land/batch-1".to_string(), "MERGED".to_string())]
    );
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
    assert_eq!(rig.gh.count(&["pr", "merge"]), 1);
    // GitHub's copy: develop moved by a merge commit, the agent branches
    // were never pushed.
    assert_ne!(
        rig.repo.git_in(&rig.origin, &["rev-parse", "develop"]),
        develop_before
    );
    let remote = rig.origin_branches();
    assert!(
        !remote.iter().any(|name| name.starts_with("agent/")),
        "{remote:?}"
    );
    // Three local runs: each branch, then the merged result.
    assert_eq!(rig.act_runs().len(), 3);

    // The log tells the story, one line per event.
    let log = rig.log();
    for needle in [
        " pickup branch=agent/a ",
        " pickup branch=agent/b ",
        " batch id=1 state=ready ",
        " handoff id=1 kind=batch head=land/batch-1 ",
        " status=merged ",
        " entry branch=agent/a ",
        " state=landed ",
    ] {
        assert!(log.contains(needle), "missing `{needle}` in\n{log}");
    }
    assert!(rig.log_events("error").is_empty(), "{log}");

    // Nothing more happens however long it runs.
    let calls = rig.gh.calls().len();
    rig.run_iterations(3);
    assert_eq!(rig.gh.calls().len(), calls, "{}", rig.dump());
    assert_eq!(rig.act_runs().len(), 3);
}

#[test]
fn a_long_running_runner_lands_branches_as_they_arrive() {
    let rig = Rig::new(&Settings::default());
    let mut runner = rig.spawn();
    rig.wait_for("the runner to be up", || {
        !rig.log_events("start").is_empty()
    });

    rig.branch("agent/first", None);
    rig.wait_for("the first branch to land", || {
        landed(&rig, &["agent/first"])
    });
    rig.branch("agent/second", None);
    rig.wait_for("the second branch to land", || {
        landed(&rig, &["agent/second"])
    });

    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    rig.assert_landed(&["agent/first", "agent/second"]);
    let prs = rig.prs();
    assert_eq!(prs.len(), 2, "{prs:?}");
    assert!(prs.iter().all(|(_, state)| state == "MERGED"), "{prs:?}");
}

#[test]
fn without_auto_merge_the_batch_pr_waits_for_a_person() {
    let rig = Rig::new(&Settings {
        auto_merge: false,
        ..Settings::default()
    });
    rig.branch("agent/a", None);
    rig.run_iterations(4);
    assert_eq!(rig.state_of("agent/a"), Some(State::Batched));
    assert_eq!(
        rig.prs(),
        vec![("land/batch-1".to_string(), "OPEN".to_string())]
    );
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
    assert_eq!(rig.gh.count(&["pr", "merge"]), 0);

    // A person merges; the next look notices and the entry lands.
    rig.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    rig.run_iterations(1);
    rig.assert_landed(&["agent/a"]);
}

#[test]
fn unknown_goes_the_regular_way_red_is_held_and_the_runner_keeps_going() {
    let rig = Rig::new(&Settings::default());
    // The regular PR stays open: GitHub has not decided.
    rig.gh_script(json!({
        "rules": [{"head": "agent/*", "checks": [{"test": "IN_PROGRESS"}]}]
    }));
    let unknown = rig.branch("agent/unknown", Some(UNKNOWN));
    let red = rig.branch("agent/red", Some(RED));
    let mut runner = rig.spawn();

    rig.wait_for("the regular PR of the unknown branch", || {
        rig.state_of("agent/unknown") == Some(State::Regular)
            && rig.state_of("agent/red") == Some(State::Red)
            && !rig.prs().is_empty()
    });
    // Unknown: pushed under its own name at its exact commit, an ordinary
    // labelled PR.
    assert_eq!(
        rig.repo
            .git_in(&rig.origin, &["rev-parse", "agent/unknown"]),
        unknown
    );
    assert_eq!(
        rig.prs(),
        vec![("agent/unknown".to_string(), "OPEN".to_string())]
    );
    let pr = &rig.gh.prs()[0];
    assert!(
        pr["labels"].to_string().contains("land:unverified-locally"),
        "{pr}"
    );
    // Red: held locally, reported, nothing pushed.
    let entry = rig.entry("agent/red").unwrap();
    assert_eq!(entry.commit, red);
    assert_eq!(
        entry.failing_job.as_deref(),
        Some("ci.yml/test"),
        "{entry:?}"
    );
    assert!(
        !rig.origin_branches().contains(&"agent/red".to_string()),
        "{:?}",
        rig.origin_branches()
    );
    assert!(rig.batches().is_empty(), "{}", rig.dump());

    // The runner keeps going: a green branch that arrives now lands.
    rig.branch("agent/green", None);
    rig.wait_for("the green branch to land", || {
        landed(&rig, &["agent/green"])
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    rig.assert_landed(&["agent/green"]);
    assert_eq!(rig.state_of("agent/red"), Some(State::Red));
    assert_eq!(rig.state_of("agent/unknown"), Some(State::Regular));
    assert!(!rig.origin_contains("develop", &red));
    assert!(!rig.origin_contains("develop", &unknown));
    let heads: Vec<String> = rig.prs().into_iter().map(|(head, _)| head).collect();
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(!heads.contains(&"agent/red".to_string()));
}

#[test]
fn gh_failing_for_a_few_iterations_then_recovering() {
    let rig = Rig::new(&Settings::default());
    // Three kinds of trouble in a row: the PR cannot be created, then it
    // is created but the answer is lost, then GitHub cannot be asked for
    // the checks.
    rig.gh_script(json!({
        "fail": [
            {"command": "pr create", "times": 3, "exit": 1, "stderr": "connection reset"},
            {"command": "pr create", "times": 1, "exit": 1, "stderr": "connection reset",
             "after_effect": true},
            {"command": "pr checks", "times": 3, "exit": 1, "stderr": "HTTP 502"}
        ]
    }));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the branch to land in spite of gh", || {
        landed(&rig, &["agent/a"])
    });
    // While gh was down the rest went on: a second branch is picked up
    // and lands as well.
    rig.branch("agent/b", None);
    rig.wait_for("the second branch to land", || landed(&rig, &["agent/b"]));
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());

    rig.assert_landed(&["agent/a", "agent/b"]);
    // Exactly one PR per batch, however often creating it was tried.
    assert!(rig.gh.count(&["pr", "create"]) >= 4, "{}", rig.dump());
    let prs = rig.prs();
    assert_eq!(
        prs,
        vec![
            ("land/batch-1".to_string(), "MERGED".to_string()),
            ("land/batch-2".to_string(), "MERGED".to_string())
        ]
    );
    // The trouble is in the log, and so is its end; it is not repeated on
    // every iteration.
    let errors = rig.log_events("error");
    assert!(!errors.is_empty(), "{}", rig.log());
    assert!(errors.len() <= 12, "{}", rig.log());
    assert!(!rig.log_events("recovered").is_empty(), "{}", rig.log());
}

#[test]
fn a_github_red_batch_is_held_and_the_runner_does_not_send_it_again() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({
        "rules": [{"head": "land/batch-*", "checks": [{"test": "FAILURE"}]}]
    }));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the batch to fail on GitHub", || {
        rig.batches()
            .iter()
            .any(|batch| batch.state == BatchState::GithubFailed)
    });
    rig.wait_for("the entry to be held", || {
        rig.entry("agent/a")
            .is_some_and(|entry| entry.state == State::Green && entry.held)
    });
    // Give it time to do something wrong: many more iterations.
    let before = rig.log_events("error").len();
    let iterations_seen = || rig.gh.calls().len();
    let calls = iterations_seen();
    rig.wait_for("more polls of the failed PR", || {
        iterations_seen() >= calls + 5
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());

    // Held, not re-batched, not re-sent: still one batch, one open PR.
    assert_eq!(rig.batches().len(), 1, "{}", rig.dump());
    assert_eq!(
        rig.prs(),
        vec![("land/batch-1".to_string(), "OPEN".to_string())]
    );
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
    assert_eq!(rig.gh.count(&["pr", "merge"]), 0);
    let handoffs = rig.handoffs();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].status, HandoffStatus::Failed);
    let log = rig.log();
    assert!(log.contains(" handoff-note "), "{log}");
    assert!(rig.log_events("error").len() <= before + 2, "{log}");
}

/// With `auto_merge` one batch is on GitHub at a time. The runner keeps
/// batching what arrives, says what it waits for, and goes on by itself
/// once GitHub has decided.
#[test]
fn a_batch_behind_an_undecided_one_waits_loudly_and_then_lands_by_itself() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the first PR", || rig.prs().len() == 1);
    rig.branch("agent/b", None);
    rig.wait_for("the log to say what the second batch waits for", || {
        rig.log().contains("waiting for batch 1 (https://")
    });
    assert_eq!(rig.prs().len(), 1, "{}", rig.dump());

    rig.gh_script(json!({"rules": [{"head": "*", "checks": [{"test": "SUCCESS"}]}]}));
    rig.wait_for("both branches to land", || {
        landed(&rig, &["agent/a", "agent/b"])
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    rig.assert_landed(&["agent/a", "agent/b"]);
    // Every merged batch was tested on the target it was merged into.
    let landed: Vec<_> = rig
        .batches()
        .into_iter()
        .filter(|batch| batch.state == BatchState::Landed)
        .collect();
    assert_eq!(landed.len(), 2, "{}", rig.dump());
    for batch in landed {
        let merge = rig.repo.git_in(
            &rig.origin,
            &[
                "log",
                "--merges",
                "--first-parent",
                "--format=%P",
                "develop",
            ],
        );
        let tested = format!(
            "{} {}",
            batch.base_commit.unwrap(),
            batch.head_commit.unwrap()
        );
        assert!(
            merge.lines().any(|parents| parents == tested),
            "{tested} in\n{merge}"
        );
    }
}

/// Somebody merges while a batch is on GitHub: the runner builds it again
/// by itself and says so.
#[test]
fn the_runner_builds_a_batch_again_when_the_target_moved_under_it() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({"rules": [{"head": "*", "checks": [{"test": "IN_PROGRESS"}]}]}));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the first PR", || rig.prs().len() == 1);
    let theirs = rig
        .repo
        .branch_from("elsewhere", "develop", &[("theirs.txt", "x\n")]);
    rig.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "origin",
        &format!("{theirs}:develop"),
    ]);
    rig.gh_script(json!({"rules": [{"head": "*", "checks": [{"test": "SUCCESS"}]}]}));
    rig.wait_for("the branch to land", || landed(&rig, &["agent/a"]));
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    let batches = rig.batches();
    assert_eq!(batches.len(), 2, "{}", rig.dump());
    assert!(
        batches.iter().any(|batch| batch.state == BatchState::Landed
            && batch.base_commit.as_deref() == Some(theirs.as_str())),
        "{}",
        rig.dump()
    );
    assert!(
        rig.log().contains("built again on the new develop"),
        "{}",
        rig.log()
    );
}
