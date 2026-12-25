//! Plan 04, bisect: a red final run is narrowed down to the branch whose
//! addition turns the merge red, the culprit is dropped and the rest of
//! the batch survives. Nobody is blamed on evidence that is unknown, flaky
//! or about the target itself.
//!
//! The scripted checker (`batch_support::Script`) decides from the merged
//! content, so "green alone, red together" is a property of the files.

mod batch_support;
mod common;

use std::collections::HashSet;

use batch_support::{
    job, mac_unknown_jobs, member, with_outcome, Answer, Rig, Script, Seen, T0, TRIGGERS_OFF,
};
use git_land::batch::{self, BatchState, MemberOutcome, Outcome};
use git_land::engine::Verdict;
use git_land::queue::State;

fn agent(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("agent/{name}")).collect()
}

fn pool(rig: &Rig, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| rig.pooled(name, T0 + i as i64))
        .collect()
}

/// Red when all of `files` are in the merge.
fn clash(seen: &Seen, files: &[&str]) -> bool {
    seen.has_all(files)
}

/// No tree is checked twice, except where a run is deliberately repeated
/// without cache (the retry of an unknown, the confirmation of a red).
fn assert_no_tree_rechecked(script: &Script) {
    let mut seen = HashSet::new();
    for call in script.calls() {
        if !call.no_cache {
            assert!(
                seen.insert(call.tree.clone()),
                "tree of {:?} was checked twice",
                call.files
            );
        }
    }
}

fn phases(rig: &Rig, batch_id: i64) -> Vec<(String, Vec<String>, Verdict, bool)> {
    let queue = rig.queue(T0);
    batch::checks(queue.conn(), batch_id)
        .unwrap()
        .into_iter()
        .map(|check| {
            let names = check
                .branches
                .iter()
                .map(|name| name.trim_start_matches("agent/").to_string())
                .collect();
            (check.phase, names, check.verdict, check.reused)
        })
        .collect()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
}

#[test]
fn two_branches_green_alone_and_red_together_the_later_one_is_named() {
    let rig = Rig::new(TRIGGERS_OFF);
    let shas = pool(&rig, &["a", "b"]);
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);

    // The batch continues without the culprit.
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.outcome, Some(Outcome::Ready));
    assert_eq!(batch.verdict, Some(Verdict::Green));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["b"])
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![shas[0].clone()]);
    assert_eq!(rig.state("agent/a"), State::Batched);

    // The later branch in pool order is the culprit; the reason names its
    // partner, and the red run is what `status agent/b` shows.
    let entry = rig.entry("agent/b");
    assert_eq!(entry.state, State::Red);
    assert_eq!(entry.commit, shas[1]);
    assert_eq!(
        entry.verdict,
        Some(Verdict::Green),
        "its own verdict is kept"
    );
    let reason = entry.reason.unwrap();
    assert!(
        reason.starts_with("fails in combination with agent/a (batch 1)"),
        "{reason}"
    );
    assert_eq!(entry.failing_job.as_deref(), Some("ci.yml/test"));
    assert_eq!(entry.failing_step.as_deref(), Some("Run tests"));
    assert!(entry.jobs.iter().any(|job| job.verdict == Verdict::Red));
    let dropped = member(&assembly.members, "agent/b");
    assert!(dropped.detail.as_ref().unwrap().contains("job `test`"));

    // final [a,b] red, bisect [a] green, confirm [a,b] red again; the
    // merge without b is [a], which was already checked.
    assert_eq!(script.count(), 3);
    assert_eq!(script.count_of(&["a.txt"]), 1);
    assert_eq!(script.count_of(&["a.txt", "b.txt"]), 2);
    assert!(
        script.calls()[2].no_cache,
        "the confirmation bypasses caches"
    );
    assert_no_tree_rechecked(&script);
    assert_eq!(batch.rounds, 2);
    assert_eq!(
        phases(&rig, 1),
        vec![
            ("final".to_string(), names(&["a", "b"]), Verdict::Red, false),
            ("bisect".to_string(), names(&["a"]), Verdict::Green, false),
            (
                "confirm".to_string(),
                names(&["a", "b"]),
                Verdict::Red,
                false
            ),
            (
                "reassemble".to_string(),
                names(&["a"]),
                Verdict::Green,
                true
            ),
        ]
    );
}

#[test]
fn a_clash_in_the_middle_of_five_branches_is_found_by_halving() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b", "c", "d", "e"]);
    let script = Script::new(|seen| {
        if clash(seen, &["b.txt", "d.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b", "c", "e"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["d"])
    );
    let reason = rig.entry("agent/d").reason.unwrap();
    assert!(
        reason.contains("fails in combination with agent/a, agent/b, agent/c"),
        "{reason}"
    );
    assert!(!reason.contains("agent/e"), "{reason}");
    for name in ["a", "b", "c", "e"] {
        assert_eq!(rig.state(&format!("agent/{name}")), State::Batched);
    }
    // First half [a,b] green, grow to [a,b,c] green, [a,b,c,d] red,
    // confirmed; then the merge without d.
    let order: Vec<(String, Vec<String>)> = phases(&rig, 1)
        .into_iter()
        .map(|(phase, names, _, _)| (phase, names))
        .collect();
    assert_eq!(
        order,
        vec![
            ("final".to_string(), names(&["a", "b", "c", "d", "e"])),
            ("bisect".to_string(), names(&["a", "b"])),
            ("bisect".to_string(), names(&["a", "b", "c"])),
            ("bisect".to_string(), names(&["a", "b", "c", "d"])),
            ("confirm".to_string(), names(&["a", "b", "c", "d"])),
            ("reassemble".to_string(), names(&["a", "b", "c", "e"])),
        ]
    );
    assert_eq!(script.count(), 6);
    assert_eq!(assembly.batch.unwrap().rounds, 5);
    assert_no_tree_rechecked(&script);
}

#[test]
fn two_independent_culprits_are_both_found() {
    let rig = Rig::new(TRIGGERS_OFF);
    let shas = pool(&rig, &["a", "b", "c", "d"]);
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt"]) || clash(seen, &["c.txt", "d.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "c"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["b", "d"])
    );
    let b = rig.entry("agent/b").reason.unwrap();
    assert!(
        b.starts_with("fails in combination with agent/a (batch 1)"),
        "{b}"
    );
    let d = rig.entry("agent/d").reason.unwrap();
    assert!(
        d.starts_with("fails in combination with agent/a, agent/c (batch 1)"),
        "{d}"
    );
    assert_eq!(rig.state("agent/b"), State::Red);
    assert_eq!(rig.state("agent/d"), State::Red);
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![shas[2].clone(), shas[0].clone()]);

    // The second bisect reuses what the first learned: [a] is not checked
    // again, and the final merge [a,c] was a bisect step already.
    assert_no_tree_rechecked(&script);
    assert_eq!(script.count_of(&["a.txt"]), 1);
    assert_eq!(script.count_of(&["a.txt", "c.txt"]), 1);
    let log = phases(&rig, 1);
    let reused: Vec<(String, Vec<String>)> = log
        .iter()
        .filter(|(_, _, _, reused)| *reused)
        .map(|(phase, names, _, _)| (phase.clone(), names.clone()))
        .collect();
    assert_eq!(
        reused,
        vec![
            ("bisect".to_string(), names(&["a"])),
            ("reassemble".to_string(), names(&["a", "c"])),
        ]
    );
    assert_eq!(batch.rounds, 6);
    assert_eq!(script.count(), 7);
}

#[test]
fn a_three_way_clash_blames_the_branch_that_completes_it() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b", "c"]);
    // Red only when all three are merged; every pair is green.
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt", "c.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b"])
    );
    let reason = rig.entry("agent/c").reason.unwrap();
    assert!(
        reason.starts_with("fails in combination with agent/a, agent/b (batch 1)"),
        "{reason}"
    );
    assert_eq!(rig.state("agent/c"), State::Red);
    assert_eq!(rig.state("agent/a"), State::Batched);
    assert_eq!(rig.state("agent/b"), State::Batched);
    // [a,b,c] red, [a] green, [a,b] green, [a,b,c] confirmed; [a,b] is
    // the batch and needs no new run.
    assert_eq!(script.count(), 4);
    assert_no_tree_rechecked(&script);
}

/// Push a commit with `upstream.txt` to origin's develop.
fn move_target(rig: &Rig) -> String {
    let up = rig.branch("tmp/up", "upstream.txt");
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{up}:refs/heads/develop"),
    ]);
    up
}

#[test]
fn a_branch_that_is_red_against_the_new_target_alone_is_the_culprit() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b"]);
    let up = move_target(&rig);
    // a was green on its own commit; it breaks with what landed since.
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "upstream.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["b"])
    );
    let entry = rig.entry("agent/a");
    assert_eq!(entry.state, State::Red);
    let reason = entry.reason.unwrap();
    assert!(
        reason.starts_with(&format!(
            "fails in combination with the new origin/develop ({}) alone, without any other branch",
            &up[..7]
        )),
        "{reason}"
    );
    // The target alone was checked (and is green) before a was blamed.
    let log = phases(&rig, 1);
    assert!(
        log.contains(&("target".to_string(), vec![], Verdict::Green, false)),
        "{log:?}"
    );
    assert_eq!(script.count_of(&["upstream.txt"]), 1);
    assert_no_tree_rechecked(&script);
}

#[test]
fn a_single_branch_that_breaks_against_the_target_leaves_no_batch_but_is_marked() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a"]);
    move_target(&rig);
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "upstream.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::NothingLeft));
    assert_eq!(batch.state, BatchState::FailedLocal);
    assert_eq!(
        rig.state("agent/a"),
        State::Red,
        "or it would be bisected forever"
    );
    assert!(!rig.has_branch("land/batch-1"));
    // final [a], target alone, [a] confirmed.
    assert_eq!(script.count(), 3);
    assert_eq!(batch.rounds, 2);
}

#[test]
fn a_red_target_is_nobodys_fault() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b", "c"]);
    let before = rig.queue(T0).list(None).unwrap();
    // Red even without any branch.
    let script = Script::new(|_| Answer::Red);
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::TargetRed));
    assert_eq!(batch.state, BatchState::FailedLocal);
    let note = batch.note.unwrap();
    assert!(note.contains("origin/develop"), "{note}");
    assert!(note.contains("is red on its own"), "{note}");
    assert!(note.contains("job `test`"), "{note}");

    // Pool intact, nothing blamed, no integration branch.
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    assert_eq!(rig.pool(), agent(&["a", "b", "c"]));
    assert!(!rig.has_branch("land/batch-1"));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::LeftInPool),
        agent(&["a", "b", "c"])
    );
    // final [a,b,c], [a], the target alone.
    assert_eq!(script.count(), 3);
    assert_eq!(script.count_of(&[]), 1);
}

#[test]
fn an_unknown_run_in_the_middle_of_a_bisect_blames_nobody() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b", "c", "d"]);
    let before = rig.queue(T0).list(None).unwrap();
    let script = Script::new(|seen| {
        if seen.has_all(&["a.txt", "b.txt", "c.txt", "d.txt"]) {
            Answer::Red
        } else {
            // Docker went away after the final run.
            Answer::Unknown
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert_eq!(batch.state, BatchState::FailedLocal);
    let note = batch.note.unwrap();
    assert!(note.contains("agent/a + agent/b"), "{note}");
    assert!(note.contains("nobody is blamed"), "{note}");
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    assert!(!rig.has_branch("land/batch-1"));
    assert_eq!(script.count(), 2, "the bisect stops at the first unknown");
}

#[test]
fn an_unknown_target_blames_nobody() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a"]);
    let script = Script::new(|seen| {
        if seen.has("a.txt") {
            Answer::Red
        } else {
            Answer::Unknown
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert!(batch.note.unwrap().contains("alone could not be judged"));
    assert_eq!(rig.state("agent/a"), State::Green);
}

#[test]
fn a_red_that_does_not_repeat_blames_nobody() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b"]);
    let before = rig.queue(T0).list(None).unwrap();
    // The full merge is red the first time only: a flaky job.
    let script = Script::new(|seen| {
        if seen.has_all(&["a.txt", "b.txt"]) && seen.nth_of_tree == 0 {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Inconsistent));
    assert_eq!(batch.state, BatchState::FailedLocal);
    assert!(batch.note.unwrap().contains("red and then green"));
    assert_eq!(
        rig.queue(T0).list(None).unwrap(),
        before,
        "no blame, pool intact"
    );
    assert!(!rig.has_branch("land/batch-1"));
    // final red, first half green, the full set again: green. Stop.
    assert_eq!(script.count(), 3);
}

#[test]
fn at_the_round_limit_the_largest_green_subset_is_handed_off_and_the_rest_is_held() {
    let rig = Rig::new(&format!("{TRIGGERS_OFF}max_bisect_rounds = 2\n"));
    let shas = pool(&rig, &["a", "b", "c", "d", "e", "f"]);
    let script = Script::new(|seen| {
        if clash(seen, &["e.txt", "f.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);

    // [a..f] red, [a,b,c] green, [a,b,c,d] green, limit.
    assert_eq!(script.count(), 3);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::ReadyPartial));
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.rounds, 2);
    assert_eq!(batch.verdict, Some(Verdict::Green));
    assert!(batch
        .note
        .as_ref()
        .unwrap()
        .contains("bisect limit of 2 rounds"));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b", "c", "d"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedLimit),
        agent(&["e", "f"])
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(
        merged,
        vec![
            shas[3].clone(),
            shas[2].clone(),
            shas[1].clone(),
            shas[0].clone()
        ]
    );
    assert_eq!(
        batch.head_commit.as_deref(),
        Some(rig.repo.sha("land/batch-1").as_str())
    );

    // The rest is not blamed: green, but held out of the pool.
    for name in ["e", "f"] {
        let entry = rig.entry(&format!("agent/{name}"));
        assert_eq!(entry.state, State::Green);
        assert!(entry.held);
        let reason = entry.hold_reason.unwrap();
        assert!(
            reason.contains("bisect limit reached while assembling batch 1"),
            "{reason}"
        );
    }
    assert!(rig.pool().is_empty());
    assert_eq!(rig.go(T0 + 150, &script).status, batch::Status::EmptyPool);

    // While the batch is on its way the hold stays.
    let ctx = rig.ctx(T0 + 200);
    assert!(batch::release_limit_holds(&ctx).unwrap().is_empty());
    let queue = rig.queue(T0 + 200);
    batch::set_state(queue.conn(), 1, BatchState::HandedOff, None, T0 + 200).unwrap();
    assert!(batch::release_limit_holds(&ctx).unwrap().is_empty());
    assert!(rig.entry("agent/e").held);

    // Once it has landed the held branches are back in the pool.
    batch::set_state(queue.conn(), 1, BatchState::Landed, None, T0 + 300).unwrap();
    assert_eq!(
        batch::release_limit_holds(&ctx).unwrap(),
        agent(&["e", "f"])
    );
    assert_eq!(rig.pool(), agent(&["e", "f"]));
    assert!(!rig.entry("agent/e").held);
    assert!(
        batch::release_limit_holds(&ctx).unwrap().is_empty(),
        "idempotent"
    );
}

#[test]
fn a_hold_somebody_else_set_is_not_released() {
    let rig = Rig::new(&format!("{TRIGGERS_OFF}max_bisect_rounds = 1\n"));
    let shas = pool(&rig, &["a", "b"]);
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    // [a,b] red, [a] green, no round left to confirm: b is held, not blamed.
    let assembly = rig.go(T0 + 100, &script);
    assert_eq!(assembly.batch.unwrap().outcome, Some(Outcome::ReadyPartial));
    assert_eq!(rig.state("agent/b"), State::Green);
    assert!(rig.entry("agent/b").held);

    // Plan 05 holds it for its own reasons meanwhile.
    let queue = rig.queue(T0 + 200);
    queue
        .set_hold("agent/b", &shas[1], true, Some("batch 9 failed on GitHub"))
        .unwrap()
        .require()
        .unwrap();
    batch::set_state(queue.conn(), 1, BatchState::Discarded, None, T0 + 200).unwrap();
    assert!(batch::release_limit_holds(&rig.ctx(T0 + 300))
        .unwrap()
        .is_empty());
    assert!(rig.entry("agent/b").held);
}

#[test]
fn at_the_round_limit_without_a_green_subset_there_is_no_batch_and_no_hold() {
    let rig = Rig::new(&format!("{TRIGGERS_OFF}max_bisect_rounds = 0\n"));
    pool(&rig, &["a", "b"]);
    let before = rig.queue(T0).list(None).unwrap();
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::BisectLimit));
    assert_eq!(batch.state, BatchState::FailedLocal);
    assert_eq!(script.count(), 1, "only the final run");
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    assert!(!rig.has_branch("land/batch-1"));
}

#[test]
fn a_culprit_is_marked_even_when_a_later_run_stays_unknown() {
    let rig = Rig::new(TRIGGERS_OFF);
    pool(&rig, &["a", "b", "c"]);
    // a+b clash; the merge without b cannot be judged.
    let script = Script::new(|seen| {
        if clash(seen, &["a.txt", "b.txt"]) {
            Answer::Red
        } else if clash(seen, &["a.txt", "c.txt"]) {
            Answer::Unknown
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    // The evidence against b stands; a and c stay pooled.
    assert_eq!(rig.state("agent/b"), State::Red);
    assert_eq!(rig.pool(), agent(&["a", "c"]));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["b"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::LeftInPool),
        agent(&["a", "c"])
    );
    assert!(!rig.has_branch("land/batch-1"));
}

#[test]
fn bisect_terminates_when_every_branch_is_a_culprit() {
    let rig = Rig::new(&format!("{TRIGGERS_OFF}max_bisect_rounds = 50\n"));
    pool(&rig, &["a", "b", "c", "d"]);
    // Every branch is red with the first one; a alone is green.
    let script = Script::new(|seen| {
        let others = ["b.txt", "c.txt", "d.txt"].iter().any(|f| seen.has(f));
        if seen.has("a.txt") && others {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["b", "c", "d"])
    );
    for name in ["b", "c", "d"] {
        let reason = rig.entry(&format!("agent/{name}")).reason.unwrap();
        assert!(
            reason.starts_with("fails in combination with agent/a (batch 1)"),
            "{reason}"
        );
    }
    assert_no_tree_rechecked(&script);
}

#[test]
fn a_branch_that_only_conflicts_with_the_culprit_joins_the_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    // b clashes with a; c changes the same file as b and nothing else.
    rig.repo.branch("agent/a", &[("a.txt", "a\n")]);
    rig.repo
        .branch("agent/b", &[("b.txt", "b\n"), ("shared.txt", "from b\n")]);
    rig.repo
        .branch("agent/c", &[("c.txt", "c\n"), ("shared.txt", "from c\n")]);
    // d conflicts with a, which does land: that one is a conflict.
    rig.repo.branch("agent/d", &[("a.txt", "from d\n")]);
    for (at, name) in ["a", "b", "c", "d"].iter().enumerate() {
        rig.green(&format!("agent/{name}"), T0 + at as i64);
    }
    let script = Script::new(|seen| {
        if seen.has_all(&["a.txt", "b.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let done = rig.go(T0 + 100, &script);
    assert!(done.is_ready(), "{done:?}");
    assert_eq!(
        with_outcome(&done.members, MemberOutcome::Included),
        agent(&["a", "c"])
    );
    assert_eq!(
        with_outcome(&done.members, MemberOutcome::DroppedClash),
        agent(&["b"])
    );
    assert_eq!(
        with_outcome(&done.members, MemberOutcome::DroppedConflict),
        agent(&["d"])
    );
    assert_eq!(rig.state("agent/c"), State::Batched);
    assert_eq!(rig.state("agent/d"), State::Conflict);
}

#[test]
fn without_a_batch_a_conflict_between_pooled_branches_blames_nobody() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.repo.branch("agent/a", &[("shared.txt", "from a\n")]);
    rig.repo.branch("agent/b", &[("shared.txt", "from b\n")]);
    rig.green("agent/a", T0);
    rig.green("agent/b", T0 + 1);
    // a may still turn out not to land; then b has nothing to rebase on.
    let done = rig.go(T0 + 100, &Script::new(|_| Answer::Unknown));
    assert!(!done.is_ready());
    assert_eq!(rig.pool(), agent(&["a", "b"]));
}

/// A job nobody can judge here is unknown in every run, the one on the
/// target included. That says nothing about the job that failed.
#[test]
fn a_job_that_is_always_unknown_does_not_hide_the_culprit() {
    let config =
        "[batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true\n";
    let rig = Rig::new(config);
    for (at, name) in ["a", "bad", "c"].iter().enumerate() {
        let branch = format!("agent/{name}");
        rig.branch(&branch, &format!("{name}.txt"));
        rig.checked(&branch, T0 + at as i64, mac_unknown_jobs());
    }
    let script = Script::new(|seen| {
        let mut jobs = mac_unknown_jobs();
        if seen.has("bad.txt") {
            jobs[1] = job("test", Verdict::Red, Some("step-failed: no"));
        }
        Answer::Jobs(jobs)
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready(), "{:?}", assembly.batch);
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "c"])
    );
    assert_eq!(rig.state("agent/bad"), State::Red);
}

/// It does count when it is the failing job that cannot be judged on the
/// target, or when the machine is the reason.
#[test]
fn an_unknown_that_could_be_the_failure_still_blames_nobody() {
    for on_target in [
        job(
            "test",
            Verdict::Unknown,
            Some("missing-secret: secrets.X is not there"),
        ),
        job(
            "other",
            Verdict::Unknown,
            Some("infra-docker-unavailable: gone"),
        ),
    ] {
        let rig = Rig::new(TRIGGERS_OFF);
        pool(&rig, &["bad"]);
        let script = Script::new(move |seen| {
            if seen.has("bad.txt") {
                Answer::Jobs(vec![
                    job("lint", Verdict::Green, None),
                    job("test", Verdict::Red, Some("step-failed: no")),
                ])
            } else {
                Answer::Jobs(vec![job("lint", Verdict::Green, None), on_target.clone()])
            }
        });
        let assembly = rig.go(T0 + 100, &script);
        assert!(!assembly.is_ready());
        assert_eq!(rig.state("agent/bad"), State::Green, "still in the pool");
    }
}
