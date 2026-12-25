//! Kill the runner (SIGKILL: no clean-up of any kind) at each stage of the
//! flow, start it again and let it finish: no entry is lost, every batch
//! has exactly one PR, the final state is the same as without the kill.
//!
//! Each test parks the flow at one stage (a sleeping `act` stand-in, a
//! `gh` stand-in that fails or reports "in progress"), kills the runner
//! there, removes the obstacle and runs a fresh runner to the end.

mod common;
mod daemon_support;
mod handoff_support;

use daemon_support::{green_checks, pid_alive, Rig, Settings};
use git_land::batch::BatchState;
use git_land::handoff::HandoffStatus;
use git_land::queue::State;
use serde_json::json;

/// Start a fresh runner and wait until `branches` have landed, then stop
/// it and check the end state.
#[track_caller]
fn finish(rig: &Rig, branches: &[&str], prs: usize) {
    let mut runner = rig.spawn();
    rig.wait_for("the branches to land after the restart", || {
        branches
            .iter()
            .all(|branch| rig.state_of(branch) == Some(State::Landed))
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    rig.assert_landed(branches);

    // No entry lost, none invented.
    let mut names: Vec<String> = rig.entries().into_iter().map(|e| e.branch).collect();
    names.sort();
    let mut expected: Vec<String> = branches.iter().map(|b| b.to_string()).collect();
    expected.sort();
    assert_eq!(names, expected, "{}", rig.dump());

    // Exactly one PR per batch that was handed off, all merged, and one
    // landed batch per PR.
    let all = rig.prs();
    assert_eq!(all.len(), prs, "{all:?}\n{}", rig.dump());
    assert!(all.iter().all(|(_, state)| state == "MERGED"), "{all:?}");
    let mut heads: Vec<&String> = all.iter().map(|(head, _)| head).collect();
    heads.dedup();
    assert_eq!(heads.len(), prs, "a branch has two PRs: {all:?}");
    let landed = rig
        .batches()
        .iter()
        .filter(|batch| batch.state == BatchState::Landed)
        .count();
    assert_eq!(landed, prs, "{}", rig.dump());
    assert!(
        rig.batches().iter().all(|batch| matches!(
            batch.state,
            BatchState::Landed | BatchState::Discarded | BatchState::FailedLocal
        )),
        "{}",
        rig.dump()
    );
    assert!(
        rig.live_act_pids().is_empty(),
        "act is still running\n{}",
        rig.dump()
    );
    assert!(rig.gh.count(&["pr", "merge"]) >= prs);
    // Nothing of the killed runner is still held.
    assert_eq!(git_land::daemon::runner_status(&rig.ctx()).unwrap(), None);
}

#[test]
fn killed_during_pickup_while_the_branch_settles() {
    let settings = Settings {
        settle_seconds: 60,
        ..Settings::default()
    };
    let rig = Rig::new(&settings);
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the runner to remember the branch", || {
        std::fs::read_to_string(rig.repo.state_dir().join("runner-seen.json"))
            .is_ok_and(|text| text.contains("agent/a"))
    });
    runner.kill9();
    assert!(rig.entries().is_empty());

    // The settle time is over when the next runner starts: the first
    // sight was remembered across the kill, so it is picked up at once
    // (with a clock that stands still, it could never be otherwise).
    rig.advance(60);
    finish(&rig, &["agent/a"], 1);
    // Checked once; a batch of one needs no second run.
    assert_eq!(rig.act_runs().len(), 1, "{}", rig.dump());
}

#[test]
fn killed_mid_check() {
    let rig = Rig::new(&Settings::default());
    rig.branch("agent/a", None);
    let mut runner = rig.spawn_env(&[("ACT_STANDIN_SLEEP", "300")]);
    rig.wait_for("the check to be running", || {
        rig.state_of("agent/a") == Some(State::Checking) && !rig.live_act_pids().is_empty()
    });
    let act = rig.live_act_pids()[0];
    runner.kill9();

    // What a SIGKILL leaves behind: `act` runs on (its own process
    // group), the entry says `checking`, the scratch checkout is there.
    assert!(pid_alive(act), "act died with the runner");
    assert_eq!(rig.state_of("agent/a"), Some(State::Checking));
    assert_eq!(rig.scratch_dirs().len(), 1);

    finish(&rig, &["agent/a"], 1);
    // The next start ended the orphan and said so.
    assert!(!pid_alive(act), "the orphaned act is still running");
    let log = rig.log();
    assert!(log.contains("leftover act process"), "{log}");
    assert!(log.contains(" requeue branch=agent/a "), "{log}");
    // The interrupted run and the real check.
    assert_eq!(rig.act_runs().len(), 2, "{}", rig.dump());
}

#[test]
fn killed_mid_assembly() {
    let rig = Rig::new(&Settings {
        max_commits: 2,
        ..Settings::default()
    });
    // Only the merged result (both files present) hangs.
    let hang = json!({
        "rules": [{
            "when": {"all": [{"file_exists": "agent-a.txt"}, {"file_exists": "agent-b.txt"}]},
            "scenario": {"default": "success", "sleep_seconds": 300}
        }],
        "default": "auto-pass"
    });
    std::fs::write(&rig.act_rules, hang.to_string()).unwrap();
    rig.branch("agent/a", None);
    rig.branch("agent/b", None);
    let mut runner = rig.spawn();
    rig.wait_for("the final run of the batch to be running", || {
        rig.batches()
            .iter()
            .any(|batch| batch.state == BatchState::Assembling)
            && rig.act_runs().len() == 3
            && rig.live_act_pids().len() == 1
    });
    let act = rig.live_act_pids()[0];
    runner.kill9();
    assert!(pid_alive(act));
    // The queue was not touched by the half-made batch.
    assert_eq!(rig.state_of("agent/a"), Some(State::Green));
    assert_eq!(rig.state_of("agent/b"), Some(State::Green));

    std::fs::write(&rig.act_rules, json!({"default": "auto-pass"}).to_string()).unwrap();
    finish(&rig, &["agent/a", "agent/b"], 1);
    assert!(!pid_alive(act), "the orphaned act is still running");
    // The half-made batch was discarded, a new one landed.
    let states: Vec<BatchState> = rig.batches().iter().map(|batch| batch.state).collect();
    assert_eq!(
        states,
        vec![BatchState::Discarded, BatchState::Landed],
        "{}",
        rig.dump()
    );
    assert!(rig.log().contains("half-assembled batch"), "{}", rig.log());
}

#[test]
fn killed_after_the_push_before_the_pr() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({
        "fail": [{"command": "pr create", "exit": 1, "stderr": "connection reset"}]
    }));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the push without a PR", || {
        rig.origin_branches().contains(&"land/batch-1".to_string())
            && rig.gh.count(&["pr", "create"]) >= 1
    });
    runner.kill9();
    assert!(rig.prs().is_empty());
    assert_eq!(rig.state_of("agent/a"), Some(State::Batched));
    let handoffs = rig.handoffs();
    assert_eq!(handoffs.len(), 1, "{}", rig.dump());
    assert!(
        matches!(
            handoffs[0].status,
            HandoffStatus::Recorded | HandoffStatus::Pushed
        ),
        "{}",
        rig.dump()
    );

    rig.gh_script(json!({}));
    finish(&rig, &["agent/a"], 1);
    assert_eq!(rig.batches().len(), 1);
    assert_eq!(rig.handoffs().len(), 1);
}

#[test]
fn killed_after_the_pr_was_created_but_before_the_runner_knew() {
    let rig = Rig::new(&Settings::default());
    // GitHub creates the PR, the answer never arrives, every time.
    rig.gh_script(json!({
        "fail": [{"command": "pr create", "exit": 1, "stderr": "connection reset",
                  "after_effect": true}]
    }));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the PR the runner does not know about", || {
        rig.prs().len() == 1
    });
    runner.kill9();

    rig.gh_script(json!({}));
    finish(&rig, &["agent/a"], 1);
    assert_eq!(rig.batches().len(), 1);
}

#[test]
fn killed_while_waiting_for_the_checks() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({"checks": [{"test": "IN_PROGRESS"}]}));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the PR to be open and polled", || {
        rig.handoffs()
            .iter()
            .any(|handoff| handoff.status == HandoffStatus::PrOpen)
            && rig.gh.count(&["pr", "checks"]) >= 2
    });
    runner.kill9();
    assert_eq!(rig.state_of("agent/a"), Some(State::Batched));

    // A restart while GitHub is still busy changes nothing ...
    let mut runner = rig.spawn();
    let polls = rig.gh.count(&["pr", "checks"]);
    rig.wait_for("the restarted runner to poll again", || {
        rig.gh.count(&["pr", "checks"]) >= polls + 2
    });
    runner.kill9();
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
    assert_eq!(rig.gh.count(&["pr", "merge"]), 0);

    // ... and when GitHub is green the next one merges.
    rig.gh_script(json!({}));
    finish(&rig, &["agent/a"], 1);
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
}

#[test]
fn killed_before_the_merge() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({
        "rules": [{"head": "land/batch-*", "checks": [green_checks()],
                   "merge": {"error": "merge is blocked right now"}}]
    }));
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("a merge attempt", || rig.gh.count(&["pr", "merge"]) >= 1);
    runner.kill9();
    assert_eq!(rig.state_of("agent/a"), Some(State::Batched));
    assert_eq!(
        rig.prs(),
        vec![("land/batch-1".to_string(), "OPEN".to_string())]
    );

    rig.gh_script(json!({}));
    finish(&rig, &["agent/a"], 1);
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
}

#[test]
fn killed_after_the_merge_before_the_queue_knew() {
    // The merge happens on GitHub while no runner is alive (the extreme
    // case of dying between "merged" and "stored").
    let rig = Rig::new(&Settings {
        auto_merge: false,
        ..Settings::default()
    });
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the PR to be open and the batch to know it", || {
        rig.handoffs()
            .iter()
            .any(|handoff| handoff.status == HandoffStatus::PrOpen)
            && rig
                .batches()
                .iter()
                .any(|batch| batch.state == BatchState::HandedOff)
    });
    runner.kill9();
    rig.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    assert_eq!(rig.state_of("agent/a"), Some(State::Batched));

    finish(&rig, &["agent/a"], 1);
    assert_eq!(rig.gh.count(&["pr", "create"]), 1);
}

#[test]
fn killed_again_and_again_at_arbitrary_moments() {
    // Not a stage but a sweep: kill a little further into the flow each
    // time, restart, and require a sound end. How the branches are spread
    // over batches depends on where the kills fall, and a branch whose
    // check was cut off three times is given up as unknown. What may
    // never happen: a branch lost, or two PRs for one head.
    let rig = Rig::new(&Settings::default());
    let all = ["agent/a", "agent/b", "agent/c"];
    for branch in all {
        rig.branch(branch, None);
    }
    for round in 0..5u64 {
        let mut runner = rig.spawn();
        std::thread::sleep(std::time::Duration::from_millis(150 + 250 * round));
        runner.kill9();
    }
    // Given up after three interrupted checks: `unknown` with that
    // reason, kept in the queue for a person (not sent anywhere).
    let given_up = |branch: &str| {
        rig.entry(branch).is_some_and(|entry| {
            entry.state == State::Unknown
                && entry
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("interrupted"))
        })
    };
    let settled = |branch: &str| {
        matches!(
            rig.state_of(branch),
            Some(State::Landed) | Some(State::Regular)
        ) || given_up(branch)
    };
    let mut runner = rig.spawn();
    rig.wait_for("every branch to land or to get its own PR", || {
        all.iter().all(|branch| settled(branch))
            && rig.batches().iter().all(|batch| {
                matches!(
                    batch.state,
                    BatchState::Landed | BatchState::Discarded | BatchState::FailedLocal
                )
            })
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    assert_eq!(rig.entries().len(), all.len(), "{}", rig.dump());

    let prs = rig.prs();
    let mut heads: Vec<&String> = prs.iter().map(|(head, _)| head).collect();
    heads.sort();
    let count = heads.len();
    heads.dedup();
    assert_eq!(heads.len(), count, "a head has two PRs: {prs:?}");
    for branch in all {
        let tip = rig.repo.sha(branch);
        if rig.state_of(branch) == Some(State::Landed) {
            assert!(rig.origin_contains("develop", &tip), "{}", rig.dump());
        } else if !given_up(branch) {
            assert!(
                prs.iter().any(|(head, _)| head == branch),
                "{branch} has no PR\n{}",
                rig.dump()
            );
        }
    }
    // One PR per landed batch.
    let landed = rig
        .batches()
        .iter()
        .filter(|batch| batch.state == BatchState::Landed)
        .count();
    let batch_prs = prs
        .iter()
        .filter(|(head, _)| head.starts_with("land/"))
        .count();
    assert_eq!(landed, batch_prs, "{}", rig.dump());
    assert!(
        rig.live_act_pids().is_empty(),
        "act is still running\n{}",
        rig.dump()
    );
    assert!(rig.scratch_dirs().is_empty(), "{:?}", rig.scratch_dirs());
}
