//! Plan 04, assembly: the pool becomes one verified integration branch.
//!
//! The checker is scripted (`batch_support::Script`) and decides from the
//! merged content, so everything around the verdict engine is tested
//! without `act`: merging in pool order, conflicts, the final run and its
//! outcomes, `unknown_joins_batch`, dry runs, moved branches, crash
//! recovery, concurrency and the promise that nothing of the agents is
//! touched. `tests/go.rs` runs the same through the binary, the engine and
//! the stand-in for `act`.

mod batch_support;
mod common;

use std::time::Duration;

use batch_support::{
    green_jobs, infra_unknown_jobs, job, mac_unknown_jobs, member, with_outcome, Answer, Rig,
    Script, T0, TRIGGERS_OFF,
};
use git_land::batch::{self, BatchState, MemberOutcome, Outcome, Status, TriggerKind};
use git_land::engine::Verdict;
use git_land::queue::State;

const JOINS: &str =
    "[batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true\n";

fn agent(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("agent/{name}")).collect()
}

#[test]
fn five_green_branches_become_one_ready_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    let names = ["a", "b", "c", "d", "e"];
    let shas: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, name)| rig.pooled(name, T0 + i as i64))
        .collect();
    let base = rig.repo.sha("refs/remotes/origin/develop");
    let origin_before = rig.origin_refs();
    let agents_before = rig.agent_refs();

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);

    assert_eq!(assembly.status, Status::Finished);
    assert!(assembly.is_ready());
    let batch = assembly.batch.clone().unwrap();
    assert_eq!(batch.id, 1);
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.outcome, Some(Outcome::Ready));
    assert!(!batch.dry_run);
    assert_eq!(batch.branch, "land/batch-1");
    assert_eq!(batch.target_branch, "develop");
    assert_eq!(
        batch.target_ref.as_deref(),
        Some("refs/remotes/origin/develop")
    );
    assert_eq!(batch.base_commit.as_deref(), Some(base.as_str()));
    assert_eq!(batch.trigger.kind, TriggerKind::Manual);
    assert_eq!(batch.trigger.count, 5);
    assert_eq!(batch.verdict, Some(Verdict::Green));
    assert_eq!(batch.rounds, 0);
    assert_eq!(batch.created_at, T0 + 100);
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);

    // The integration branch: one merge commit per branch, in pool order,
    // on top of the target.
    let head = rig.repo.sha("refs/heads/land/batch-1");
    assert_eq!(batch.head_commit.as_deref(), Some(head.as_str()));
    assert_eq!(
        batch.tree.as_deref(),
        Some(rig.repo.git(&["rev-parse", "land/batch-1^{tree}"]).as_str())
    );
    let (merged, start) = rig.merge_chain("land/batch-1");
    let mut expected = shas.clone();
    expected.reverse();
    assert_eq!(merged, expected, "second parents, newest first");
    assert_eq!(start, base);

    // Deterministic merge commits: fixed identity, the clock's time, a
    // message that names the branch.
    let top = rig.repo.git(&[
        "log",
        "-1",
        "--format=%an|%ae|%cn|%at|%ct|%s",
        "land/batch-1",
    ]);
    assert_eq!(
        top,
        format!(
            "git-land|git-land@localhost|git-land|{0}|{0}|Merge branch 'agent/e' ({1}) into land/batch-1",
            T0 + 100,
            &shas[4][..7]
        )
    );

    // Members and queue.
    assert_eq!(assembly.members.len(), 5);
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&names)
    );
    assert_eq!(rig.members(1), assembly.members);
    assert_eq!(
        member(&assembly.members, "agent/e").merge_commit.as_deref(),
        Some(head.as_str())
    );
    for (name, sha) in names.iter().zip(&shas) {
        let entry = rig.entry(&format!("agent/{name}"));
        assert_eq!(entry.state, State::Batched, "{name}");
        assert_eq!(entry.batch_id, Some(1));
        assert_eq!(&entry.commit, sha);
        assert_eq!(entry.verdict, Some(Verdict::Green));
    }
    assert!(rig.pool().is_empty());
    let queue = rig.queue(T0);
    assert_eq!(batch::ready(queue.conn()).unwrap(), vec![batch.clone()]);

    // One final run, on the merged head, and it saw all five files.
    let calls = script.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].commit, head);
    assert!(calls[0].has_all(&["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"]));
    assert!(!calls[0].no_cache);

    // Nothing left the machine, no agent branch moved, no scratch left.
    assert_eq!(rig.origin_refs(), origin_before);
    assert_eq!(rig.agent_refs(), agents_before);
    let scratch: Vec<_> = std::fs::read_dir(rig.repo.state_dir().join("worktrees"))
        .unwrap()
        .collect();
    assert!(scratch.is_empty(), "{scratch:?}");
    assert!(!rig.repo.common_dir().join("FETCH_HEAD").exists());
}

#[test]
fn the_check_log_records_the_final_run() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.pooled("b", T0 + 1);
    let assembly = rig.go(T0 + 100, &Script::green());
    let batch = assembly.batch.unwrap();
    let queue = rig.queue(T0);
    let checks = batch::checks(queue.conn(), batch.id).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].phase, "final");
    assert_eq!(checks[0].round, 0);
    assert_eq!(checks[0].branches, agent(&["a", "b"]));
    assert_eq!(Some(&checks[0].head_commit), batch.head_commit.as_ref());
    assert_eq!(Some(&checks[0].tree), batch.tree.as_ref());
    assert_eq!(checks[0].verdict, Verdict::Green);
    assert!(!checks[0].reused);
}

#[test]
fn a_conflicting_branch_is_dropped_and_the_other_four_form_the_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    let a = rig.repo.branch("agent/a", &[("shared.txt", "from a\n")]);
    rig.green("agent/a", T0);
    let x = rig.repo.branch("agent/x", &[("shared.txt", "from x\n")]);
    rig.green("agent/x", T0 + 1);
    let b = rig.pooled("b", T0 + 2);
    let c = rig.pooled("c", T0 + 3);
    let d = rig.pooled("d", T0 + 4);

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.state, BatchState::Ready);

    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b", "c", "d"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedConflict),
        agent(&["x"])
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![d, c, b, a]);
    assert!(!merged.contains(&x));

    // The conflict is held and reported like red.
    let entry = rig.entry("agent/x");
    assert_eq!(entry.state, State::Conflict);
    assert_eq!(entry.commit, x);
    let reason = entry.reason.unwrap();
    assert!(reason.contains("merge conflict"), "{reason}");
    assert!(reason.contains("agent/a"), "{reason}");
    assert!(reason.contains("origin/develop"), "{reason}");
    let dropped = member(&assembly.members, "agent/x");
    assert_eq!(dropped.detail.as_deref(), Some("shared.txt"));
    assert!(dropped.applied);
    assert!(rig.pool().is_empty());

    // The final run never saw the conflicting content.
    assert_eq!(script.count(), 1);
    let seen = &script.calls()[0];
    assert!(seen.has_all(&["shared.txt", "b.txt", "c.txt", "d.txt"]));
    let content = rig.repo.git(&["show", "land/batch-1:shared.txt"]);
    assert_eq!(content, "from a");
}

#[test]
fn a_branch_that_conflicts_with_the_target_itself_is_dropped() {
    let rig = Rig::new(TRIGGERS_OFF);
    let x = rig.repo.branch("agent/x", &[("README.md", "from x\n")]);
    rig.green("agent/x", T0);
    rig.pooled("a", T0 + 1);
    // The target moves on and touches the same file.
    let up = rig
        .repo
        .branch("tmp/up", &[("README.md", "from upstream\n")]);
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{up}:refs/heads/develop"),
    ]);

    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a"])
    );
    let entry = rig.entry("agent/x");
    assert_eq!(entry.state, State::Conflict);
    assert_eq!(entry.commit, x);
    let reason = entry.reason.unwrap();
    assert!(
        reason.starts_with("merge conflict with origin/develop ("),
        "{reason}"
    );
}

#[test]
fn every_branch_conflicting_leaves_no_batch_and_checks_nothing() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.repo.branch("agent/x", &[("README.md", "from x\n")]);
    rig.green("agent/x", T0);
    let up = rig
        .repo
        .branch("tmp/up", &[("README.md", "from upstream\n")]);
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{up}:refs/heads/develop"),
    ]);

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::NothingLeft));
    assert_eq!(batch.state, BatchState::FailedLocal);
    assert_eq!(script.count(), 0, "the bare target is not checked");
    assert_eq!(rig.state("agent/x"), State::Conflict);
    assert!(!rig.has_branch("land/batch-1"));
}

#[test]
fn a_branch_already_in_the_target_is_landed_and_not_merged() {
    let rig = Rig::new(TRIGGERS_OFF);
    let old = rig.pooled("old", T0);
    let a = rig.pooled("a", T0 + 1);
    // agent/old reaches the target some other way.
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{old}:refs/heads/develop"),
    ]);

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.base_commit.as_deref(), Some(old.as_str()));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::AlreadyLanded),
        agent(&["old"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a"])
    );
    let (merged, start) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![a], "no empty merge for agent/old");
    assert_eq!(start, old);
    assert_eq!(rig.state("agent/old"), State::Landed);
    assert_eq!(rig.state("agent/a"), State::Batched);
}

#[test]
fn a_pool_that_is_entirely_in_the_target_makes_no_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    let old = rig.pooled("old", T0);
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{old}:refs/heads/develop"),
    ]);
    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::NothingToMerge));
    assert_eq!(batch.state, BatchState::Discarded);
    assert_eq!(script.count(), 0);
    assert_eq!(rig.state("agent/old"), State::Landed);
    assert!(!rig.has_branch("land/batch-1"));
    // The pool is empty now: the next go has nothing to do.
    assert_eq!(rig.go(T0 + 200, &script).status, Status::EmptyPool);
}

#[test]
fn a_branch_stacked_on_an_earlier_member_needs_no_merge_commit() {
    let rig = Rig::new(TRIGGERS_OFF);
    let s1 = rig.branch("agent/s1", "s1.txt");
    let s2 = rig
        .repo
        .branch_from("agent/s2", "agent/s1", &[("s2.txt", "s2\n")]);
    // The upper branch turned green first.
    rig.green("agent/s2", T0);
    rig.green("agent/s1", T0 + 1);

    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["s2", "s1"])
    );
    assert!(member(&assembly.members, "agent/s2").merge_commit.is_some());
    assert_eq!(member(&assembly.members, "agent/s1").merge_commit, None);
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![s2]);
    assert_eq!(rig.state("agent/s1"), State::Batched);
    let _ = s1;
}

#[test]
fn the_target_is_fetched_before_the_merge() {
    let rig = Rig::new(TRIGGERS_OFF);
    let a = rig.pooled("a", T0);
    // Somebody else lands a commit on origin; nobody has fetched it.
    let up = rig.branch("tmp/up", "upstream.txt");
    let origin = rig.origin.clone().unwrap();
    rig.repo.git_in(
        &origin,
        &[
            "fetch",
            "--quiet",
            rig.repo.path().to_str().unwrap(),
            "refs/heads/tmp/up:refs/heads/develop",
        ],
    );
    let stale = rig.repo.sha("refs/remotes/origin/develop");
    assert_ne!(stale, up);

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.base_commit.as_deref(), Some(up.as_str()));
    assert_eq!(rig.repo.sha("refs/remotes/origin/develop"), up);
    let (merged, start) = rig.merge_chain("land/batch-1");
    assert_eq!((merged, start), (vec![a], up));
    assert!(script.calls()[0].has_all(&["a.txt", "upstream.txt"]));
    assert!(!rig.repo.common_dir().join("FETCH_HEAD").exists());
}

#[test]
fn without_a_remote_the_local_target_branch_is_used_and_the_batch_says_so() {
    let rig = Rig::without_origin(TRIGGERS_OFF);
    let a = rig.pooled("a", T0);
    let develop = rig.repo.sha("refs/heads/develop");
    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.target_ref.as_deref(), Some("refs/heads/develop"));
    assert_eq!(batch.base_commit.as_deref(), Some(develop.as_str()));
    assert_eq!(batch.warnings.len(), 1);
    assert!(
        batch.warnings[0].contains("no remote `origin`"),
        "{:?}",
        batch.warnings
    );
    let (merged, start) = rig.merge_chain("land/batch-1");
    assert_eq!((merged, start), (vec![a], develop));
}

#[test]
fn an_unreachable_remote_falls_back_to_the_last_known_target() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    let known = rig.repo.sha("refs/remotes/origin/develop");
    std::fs::rename(
        rig.origin.as_ref().unwrap(),
        rig.repo.root().join("gone.git"),
    )
    .unwrap();
    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.base_commit.as_deref(), Some(known.as_str()));
    assert!(
        batch
            .warnings
            .iter()
            .any(|w| w.contains("could not fetch origin/develop")),
        "{:?}",
        batch.warnings
    );
}

#[test]
fn an_empty_pool_never_makes_a_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    // A red and a queued entry are not a pool.
    rig.branch("agent/red", "red.txt");
    rig.checked("agent/red", T0, batch_support::red_jobs());
    let queued = rig.branch("agent/queued", "queued.txt");
    rig.queue(T0).add("agent/queued", &queued).unwrap();

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert_eq!(assembly.status, Status::EmptyPool);
    assert!(assembly.batch.is_none());
    assert!(!assembly.is_ready());
    assert!(rig.batches().is_empty());
    assert_eq!(script.count(), 0);
    assert_eq!(rig.state("agent/red"), State::Red);
    assert_eq!(rig.state("agent/queued"), State::Queued);
}

#[test]
fn final_run_unknown_twice_leaves_the_pool_intact() {
    let rig = Rig::new(TRIGGERS_OFF);
    for (i, name) in ["a", "b", "c"].iter().enumerate() {
        rig.pooled(name, T0 + i as i64);
    }
    let before = rig.queue(T0).list(None).unwrap();
    let origin_before = rig.origin_refs();

    let script = Script::new(|_| Answer::Unknown);
    let assembly = rig.go(T0 + 100, &script);
    assert_eq!(assembly.status, Status::Finished);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.state, BatchState::FailedLocal);
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert_eq!(batch.verdict, Some(Verdict::Unknown));
    let note = batch.note.unwrap();
    assert!(note.contains("twice"), "{note}");
    assert!(note.contains("infra-docker-unavailable"), "{note}");

    // Retried once, the second time without any cache.
    let calls = script.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].tree, calls[1].tree);
    assert!(!calls[0].no_cache);
    assert!(calls[1].no_cache);

    // Nothing lost: every entry exactly as before, no integration branch.
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    assert_eq!(rig.pool(), agent(&["a", "b", "c"]));
    assert!(!rig.has_branch("land/batch-1"));
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::LeftInPool),
        agent(&["a", "b", "c"])
    );
    assert_eq!(rig.origin_refs(), origin_before);
    let queue = rig.queue(T0);
    assert!(batch::ready(queue.conn()).unwrap().is_empty());
    let phases: Vec<String> = batch::checks(queue.conn(), 1)
        .unwrap()
        .into_iter()
        .map(|check| check.phase)
        .collect();
    assert_eq!(phases, ["final", "retry"]);
}

#[test]
fn a_check_that_cannot_run_counts_as_unknown() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    let script = Script::new(|_| Answer::Error);
    let assembly = rig.go(T0 + 100, &script);
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert_eq!(batch.result, None);
    assert!(batch.note.unwrap().contains("docker is not running"));
    assert_eq!(script.count(), 2);
    assert_eq!(rig.pool(), agent(&["a"]));
}

#[test]
fn unknown_then_green_on_the_retry_is_ready() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.pooled("b", T0 + 1);
    let script = Script::new(|seen| {
        if seen.nth == 0 {
            Answer::Unknown
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.verdict, Some(Verdict::Green));
    assert_eq!(
        batch.rounds, 0,
        "the retry of the final run is not a bisect round"
    );
    assert_eq!(script.count(), 2);
    assert!(script.calls()[1].no_cache);
    assert!(rig.has_branch("land/batch-1"));
    assert_eq!(rig.state("agent/a"), State::Batched);
    assert_eq!(rig.state("agent/b"), State::Batched);
}

// ---- unknown_joins_batch ---------------------------------------------------------

/// The merged result has the same unjudgeable job as the unknown member.
fn mac_script() -> Script {
    Script::new(|seen| {
        if seen.has("u.txt") {
            Answer::Jobs(mac_unknown_jobs())
        } else {
            Answer::Green
        }
    })
}

fn unknown_pool(rig: &Rig) {
    rig.pooled("a", T0);
    rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0 + 1, mac_unknown_jobs());
    rig.branch("agent/i", "i.txt");
    rig.checked("agent/i", T0 + 2, infra_unknown_jobs());
    rig.pooled("b", T0 + 3);
}

#[test]
fn with_the_switch_off_an_unknown_branch_never_enters_a_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    unknown_pool(&rig);
    let ctx = rig.ctx(T0 + 50);
    let queue = rig.queue(T0 + 50);
    assert!(!batch::joins_batch(&ctx.config, &rig.entry("agent/u")));
    let pool: Vec<String> = batch::candidates(&ctx, &queue)
        .unwrap()
        .into_iter()
        .map(|entry| entry.branch)
        .collect();
    assert_eq!(pool, agent(&["a", "b"]));

    let script = mac_script();
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b"])
    );
    assert_eq!(assembly.members.len(), 2);
    assert_eq!(rig.state("agent/u"), State::Unknown);
    assert_eq!(rig.state("agent/i"), State::Unknown);
    assert!(assembly.batch.unwrap().not_verified.is_empty());
}

#[test]
fn with_the_switch_on_a_branch_with_unjudgeable_jobs_joins_the_batch() {
    let rig = Rig::new(JOINS);
    unknown_pool(&rig);
    let ctx = rig.ctx(T0 + 50);
    assert!(batch::joins_batch(&ctx.config, &rig.entry("agent/u")));
    assert!(batch::unknown_is_eligible(&rig.entry("agent/u")));
    // Infrastructure never makes a branch eligible.
    assert!(!batch::joins_batch(&ctx.config, &rig.entry("agent/i")));
    assert!(!batch::unknown_is_eligible(&rig.entry("agent/i")));

    let script = mac_script();
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready(), "{:?}", assembly.batch);
    let batch = assembly.batch.unwrap();
    // Pool order is by the time of the verdict, green or unknown.
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "u", "b"])
    );
    assert_eq!(
        member(&assembly.members, "agent/u").own_verdict,
        Some(Verdict::Unknown)
    );
    // The final run counts as green; what the engine said is kept as is.
    assert_eq!(batch.verdict, Some(Verdict::Green));
    assert_eq!(batch.result.as_ref().unwrap().verdict, Verdict::Unknown);
    assert_eq!(batch.not_verified.len(), 1);
    let job = &batch.not_verified[0];
    assert_eq!(job.job_id, "ci.yml/mac");
    assert_eq!(job.name, "mac");
    assert!(
        job.reason.starts_with("unsupported-runner"),
        "{}",
        job.reason
    );
    assert_eq!(job.branches, agent(&["u"]));

    let entry = rig.entry("agent/u");
    assert_eq!(entry.state, State::Batched);
    assert_eq!(
        entry.verdict,
        Some(Verdict::Unknown),
        "the own verdict is kept"
    );
    assert_eq!(rig.state("agent/i"), State::Unknown);
    assert_eq!(script.count(), 1, "no retry: the run counts as green");
}

#[test]
fn a_job_that_was_green_on_every_member_and_is_unknown_in_the_final_run_counts() {
    let rig = Rig::new(JOINS);
    rig.pooled("a", T0);
    rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0 + 1, mac_unknown_jobs());
    // `mac` is known as unknown; `test` is not.
    let script = Script::new(|_| {
        let mut jobs = mac_unknown_jobs();
        jobs[1] = job(
            "test",
            Verdict::Unknown,
            Some("unsupported-runner: suddenly not runnable"),
        );
        Answer::Jobs(jobs)
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert!(batch.note.unwrap().contains("job `test`"));
    assert_eq!(script.count(), 2);
    assert_eq!(rig.state("agent/u"), State::Unknown);
    assert_eq!(rig.state("agent/a"), State::Green);
}

#[test]
fn a_known_unknown_job_that_fails_for_infrastructure_in_the_final_run_counts() {
    let rig = Rig::new(JOINS);
    rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0, mac_unknown_jobs());
    let script = Script::new(|_| {
        let mut jobs = green_jobs();
        jobs.push(job(
            "mac",
            Verdict::Unknown,
            Some("timeout: act ran too long"),
        ));
        Answer::Jobs(jobs)
    });
    let assembly = rig.go(T0 + 100, &script);
    assert_eq!(assembly.batch.unwrap().outcome, Some(Outcome::Unknown));
}

#[test]
fn a_red_job_counts_whatever_is_known_as_unknown() {
    let rig = Rig::new(JOINS);
    rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0, mac_unknown_jobs());
    // Red with the branch, green without: the branch breaks the target.
    let script = Script::new(|seen| {
        if seen.has("u.txt") {
            let mut jobs = mac_unknown_jobs();
            jobs[1] = job("test", Verdict::Red, Some("step-failed: exit code 1"));
            Answer::Jobs(jobs)
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(!assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["u"])
    );
    assert_eq!(rig.state("agent/u"), State::Red);
}

#[test]
fn an_unknown_entry_without_a_green_job_or_without_jobs_is_not_eligible() {
    let rig = Rig::new(JOINS);
    rig.branch("agent/none", "none.txt");
    rig.checked(
        "agent/none",
        T0,
        vec![job(
            "mac",
            Verdict::Unknown,
            Some("unsupported-runner: macos-latest cannot run locally"),
        )],
    );
    rig.branch("agent/odd", "odd.txt");
    rig.checked(
        "agent/odd",
        T0 + 1,
        vec![
            job("lint", Verdict::Green, None),
            job(
                "test",
                Verdict::Unknown,
                Some("free text without a category"),
            ),
        ],
    );
    let ctx = rig.ctx(T0 + 10);
    assert!(!batch::joins_batch(&ctx.config, &rig.entry("agent/none")));
    assert!(!batch::joins_batch(&ctx.config, &rig.entry("agent/odd")));
    assert_eq!(rig.go(T0 + 100, &Script::green()).status, Status::EmptyPool);
}

// ---- dry run -----------------------------------------------------------------------

#[test]
fn a_dry_run_changes_nothing_but_keeps_the_integration_branch() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.repo.branch("agent/a", &[("shared.txt", "from a\n")]);
    rig.green("agent/a", T0);
    rig.repo.branch("agent/x", &[("shared.txt", "from x\n")]);
    rig.green("agent/x", T0 + 1);
    let b = rig.pooled("b", T0 + 2);
    let clash = rig.pooled("clash", T0 + 3);

    let before = rig.queue(T0).list(None).unwrap();
    let origin_before = rig.origin_refs();
    let agents_before = rig.agent_refs();

    // b and clash are green alone and red together.
    let decide = |seen: &batch_support::Seen| {
        if seen.has_all(&["b.txt", "clash.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    };
    let script = Script::new(decide);
    let assembly = rig.go_with(T0 + 100, &script, true);

    assert!(assembly.is_ready(), "the batch would be ready");
    let dry = assembly.batch.unwrap();
    assert_eq!(dry.state, BatchState::DryRun);
    assert!(dry.dry_run);
    assert_eq!(dry.outcome, Some(Outcome::Ready));
    assert_eq!(dry.verdict, Some(Verdict::Green));
    // What the batch would contain and what would be dropped.
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedConflict),
        agent(&["x"])
    );
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::DroppedClash),
        agent(&["clash"])
    );
    assert!(assembly.members.iter().all(|member| !member.applied));
    assert!(member(&assembly.members, "agent/clash")
        .reason
        .as_ref()
        .unwrap()
        .contains("fails in combination with agent/a, agent/b"));

    // The queue is exactly as before, nothing left the machine, no agent
    // branch moved; the integration branch is there to look at.
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    assert_eq!(rig.pool(), agent(&["a", "x", "b", "clash"]));
    assert_eq!(rig.origin_refs(), origin_before);
    assert_eq!(rig.agent_refs(), agents_before);
    assert_eq!(
        dry.head_commit.as_deref(),
        Some(rig.repo.sha("refs/heads/land/batch-1").as_str())
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged.first(), Some(&b));
    assert!(!merged.contains(&clash));
    // A dry run is never something to hand off.
    let queue = rig.queue(T0);
    assert!(batch::ready(queue.conn()).unwrap().is_empty());
    assert!(BatchState::DryRun.is_final());

    // A later real run is unaffected and gets its own batch.
    let real = Script::new(decide);
    let assembly = rig.go(T0 + 200, &real);
    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.id, 2);
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.branch, "land/batch-2");
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "b"])
    );
    assert_eq!(rig.state("agent/x"), State::Conflict);
    assert_eq!(rig.state("agent/clash"), State::Red);
    assert_eq!(rig.state("agent/a"), State::Batched);
    assert!(rig.has_branch("land/batch-1"), "the dry-run branch is kept");
    assert_eq!(batch::ready(queue.conn()).unwrap().len(), 1);
}

#[test]
fn a_dry_run_that_would_fail_reports_it_and_changes_nothing() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    let before = rig.queue(T0).list(None).unwrap();
    let assembly = rig.go_with(T0 + 100, &Script::new(|_| Answer::Unknown), true);
    assert!(!assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.state, BatchState::DryRun);
    assert_eq!(batch.outcome, Some(Outcome::Unknown));
    assert_eq!(rig.queue(T0).list(None).unwrap(), before);
    // What was merged is kept for inspection even though it is no batch.
    assert!(rig.has_branch("land/batch-1"));
}

// ---- moved branches ----------------------------------------------------------------

#[test]
fn a_branch_that_moved_since_its_check_is_not_merged_at_the_stale_commit() {
    let rig = Rig::new(TRIGGERS_OFF);
    let stale = rig.pooled("a", T0);
    let b = rig.pooled("b", T0 + 1);
    // The agent commits again after the green verdict.
    let moved = rig
        .repo
        .branch_from("agent/a", "develop", &[("a2.txt", "more\n")]);
    assert_ne!(stale, moved);

    let script = Script::green();
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["b"])
    );
    assert_eq!(
        assembly.members.len(),
        1,
        "agent/a was not even a candidate"
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![b]);
    assert!(!script.calls()[0].has("a.txt"));
    let entry = rig.entry("agent/a");
    assert_eq!(entry.state, State::Queued);
    assert_eq!(entry.commit, moved);
    assert_eq!(rig.repo.sha("refs/heads/agent/a"), moved);
}

#[test]
fn a_pool_whose_only_branch_moved_makes_no_batch() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.repo
        .branch_from("agent/a", "develop", &[("a2.txt", "more\n")]);
    let assembly = rig.go(T0 + 100, &Script::green());
    assert_eq!(assembly.status, Status::EmptyPool);
    assert!(rig.batches().is_empty());
    assert_eq!(rig.state("agent/a"), State::Queued);
}

#[test]
fn a_branch_that_moves_during_the_assembly_is_left_out_and_the_rest_is_reassembled() {
    let rig = Rig::new(TRIGGERS_OFF);
    let a = rig.pooled("a", T0);
    rig.pooled("b", T0 + 1);
    let c = rig.pooled("c", T0 + 2);

    // While the final run is going, the agent of b commits again.
    let repo_path = rig.repo.path().to_path_buf();
    let env = rig.repo.env();
    let script = Script::green().hook(move |seen| {
        if seen.nth != 0 {
            return;
        }
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&repo_path)
                .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let tree = git(&["rev-parse", "refs/heads/agent/b^{tree}"]);
        let commit = git(&[
            "commit-tree",
            &tree,
            "-p",
            "refs/heads/agent/b",
            "-m",
            "more",
        ]);
        git(&["update-ref", "refs/heads/agent/b", &commit]);
    });
    let assembly = rig.go(T0 + 100, &script);

    assert!(assembly.is_ready());
    let batch = assembly.batch.unwrap();
    assert_eq!(batch.id, 1, "the same batch, assembled again");
    assert_eq!(
        with_outcome(&assembly.members, MemberOutcome::Included),
        agent(&["a", "c"])
    );
    let (merged, _) = rig.merge_chain("land/batch-1");
    assert_eq!(merged, vec![c, a]);
    assert_eq!(rig.state("agent/b"), State::Queued);
    assert_eq!(rig.entry("agent/b").batch_id, None);
    assert_eq!(rig.state("agent/a"), State::Batched);
    // Two different merges, each checked once.
    assert_eq!(script.count(), 2);
    assert_eq!(script.count_of(&["a.txt", "b.txt", "c.txt"]), 1);
    assert_eq!(script.count_of(&["a.txt", "c.txt"]), 1);
    assert_eq!(rig.batches().len(), 1);
}

// ---- crash recovery ----------------------------------------------------------------

#[test]
fn a_batch_left_assembling_by_a_dead_process_is_discarded() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.pooled("b", T0 + 1);
    let before = rig.queue(T0).list(None).unwrap();
    // What a process leaves that died after publishing the integration
    // branch and before storing the batch.
    let develop = rig.repo.sha("refs/heads/develop");
    rig.queue(T0)
        .conn()
        .execute(
            "INSERT INTO batches (state, branch, target_branch, trigger_kind, created_at, updated_at)
             VALUES ('assembling', 'land/batch-1', 'develop', 'commits', 1, 1)",
            [],
        )
        .unwrap();
    rig.repo
        .git(&["update-ref", "refs/heads/land/batch-1", &develop]);

    let recovered = batch::recover(&rig.ctx(T0 + 50)).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].id, 1);
    assert_eq!(recovered[0].state, BatchState::Discarded);
    assert_eq!(recovered[0].outcome, Some(Outcome::Interrupted));
    assert!(
        !rig.has_branch("land/batch-1"),
        "the partial branch is gone"
    );
    assert_eq!(
        rig.queue(T0).list(None).unwrap(),
        before,
        "entries are in the pool"
    );
    assert_eq!(
        batch::recover(&rig.ctx(T0 + 60)).unwrap(),
        vec![],
        "idempotent"
    );

    // The next assembly is unaffected.
    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    assert_eq!(assembly.batch.unwrap().branch, "land/batch-2");
}

#[test]
fn every_assembly_recovers_first() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.queue(T0)
        .conn()
        .execute(
            "INSERT INTO batches (state, branch, target_branch, trigger_kind, created_at, updated_at)
             VALUES ('assembling', 'land/batch-1', 'develop', 'manual', 1, 1)",
            [],
        )
        .unwrap();
    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    let batches = rig.batches();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].state, BatchState::Discarded);
    assert_eq!(batches[1].state, BatchState::Ready);
}

#[test]
fn a_taken_branch_name_is_skipped() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    // A branch from an older state database.
    let develop = rig.repo.sha("refs/heads/develop");
    rig.repo
        .git(&["update-ref", "refs/heads/land/batch-1", &develop]);
    let assembly = rig.go(T0 + 100, &Script::green());
    assert!(assembly.is_ready());
    assert_eq!(assembly.batch.unwrap().branch, "land/batch-2");
    assert_eq!(
        rig.repo.sha("refs/heads/land/batch-1"),
        develop,
        "not overwritten"
    );
}

#[test]
fn only_branches_below_land_are_ever_created() {
    let rig = Rig::new(&format!(
        "{TRIGGERS_OFF}[handoff]\nbatch_branch_prefix = \"batches/b-\"\n"
    ));
    rig.pooled("a", T0);
    let request = batch::Request {
        trigger: batch::Fired::manual(0),
        dry_run: false,
    };
    let script = Script::green();
    let err = batch::assemble_with(&rig.ctx(T0 + 100), &request, &|ctx, dir, commit, opts| {
        script.check(ctx, dir, commit, opts)
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("must start with `land/`"), "{err}");
    assert_eq!(rig.pool(), agent(&["a"]));
}

// ---- concurrency -------------------------------------------------------------------

#[test]
fn concurrent_trigger_evaluations_make_exactly_one_batch() {
    let rig = Rig::new("[batch]\nmax_commits = 3\nmax_lines = 0\nmax_age_hours = 0\n");
    for (i, name) in ["a", "b", "c"].iter().enumerate() {
        rig.pooled(name, T0 + i as i64);
    }
    let script = Script::green().delay(Duration::from_millis(400));
    let path = rig.repo.path().to_path_buf();
    let results: Vec<usize> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                scope.spawn(|| {
                    let ctx = batch_support::ctx_at(&path, T0 + 100);
                    batch::on_pool_changed_with(&ctx, &|ctx, dir, commit, opts| {
                        script.check(ctx, dir, commit, opts)
                    })
                    .unwrap()
                    .len()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().sum::<usize>(), 1, "{results:?}");
    let batches = rig.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].state, BatchState::Ready);
    assert_eq!(batches[0].trigger.kind, TriggerKind::Commits);
    assert_eq!(script.count(), 1);
    for name in ["a", "b", "c"] {
        let entry = rig.entry(&format!("agent/{name}"));
        assert_eq!((entry.state, entry.batch_id), (State::Batched, Some(1)));
    }
}

#[test]
fn go_while_another_assembly_runs_answers_busy_and_recover_keeps_its_hands_off() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    let slow = Script::green().delay(Duration::from_millis(4500));
    let path = rig.repo.path().to_path_buf();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| batch_support::go_at(&path, T0 + 100, &slow, false));
        // Wait until the first assembly is inside its final run.
        while slow.count() == 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The running batch is not "left behind".
        assert!(batch::recover(&rig.ctx(T0 + 101)).unwrap().is_empty());
        assert_eq!(rig.batches()[0].state, BatchState::Assembling);
        // `add` and `status` are not blocked: the state lock is free.
        let lock = rig.ctx(T0 + 101).state().try_lock().unwrap();
        assert!(lock.is_some(), "the state lock is not held during a check");
        drop(lock);
        let second = rig.go(T0 + 102, &Script::green());
        assert_eq!(second.status, Status::Busy);
        assert!(first.join().unwrap().is_ready());
    });
    assert_eq!(rig.batches().len(), 1);
}

// ---- nothing of the agents is touched ------------------------------------------------

#[test]
fn no_agent_worktree_or_branch_is_touched() {
    let rig = Rig::new(TRIGGERS_OFF);
    let worktree = rig.repo.add_worktree("agent one", "agent/w");
    rig.repo
        .commit_file(&worktree, "w.txt", "committed\n", "work on w");
    rig.green("agent/w", T0);
    rig.pooled("a", T0 + 1);
    rig.repo.branch("agent/x", &[("w.txt", "conflicts\n")]);
    rig.green("agent/x", T0 + 2);
    // Work in progress in the agent's worktree and in the main checkout.
    std::fs::write(worktree.join("w.txt"), "uncommitted edit\n").unwrap();
    std::fs::write(worktree.join("untracked file.txt"), "new\n").unwrap();
    std::fs::write(rig.repo.path().join("main wip.txt"), "wip\n").unwrap();

    let fingerprint = || {
        vec![
            rig.repo.git(&[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads/agent/",
                "refs/heads/develop",
                "refs/tags/",
            ]),
            rig.repo.git(&["worktree", "list", "--porcelain"]),
            rig.repo
                .git(&["status", "--porcelain", "--untracked-files=all"]),
            rig.repo.git_in(
                &worktree,
                &["status", "--porcelain", "--untracked-files=all"],
            ),
            rig.repo.git_in(&worktree, &["rev-parse", "HEAD"]),
            rig.repo.git(&["rev-parse", "HEAD"]),
            rig.repo.git(&["symbolic-ref", "HEAD"]),
            std::fs::read_to_string(worktree.join("w.txt")).unwrap(),
            std::fs::read_to_string(rig.repo.common_dir().join("config")).unwrap(),
            rig.repo.git(&["stash", "list"]),
            rig.origin_refs(),
        ]
    };
    let before = fingerprint();
    let refs_before = rig.repo.git(&["for-each-ref", "--format=%(refname)"]);

    // Final run red with a and w together: conflict, bisect, culprit.
    let script = Script::new(|seen| {
        if seen.has_all(&["a.txt", "w.txt"]) {
            Answer::Red
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready());
    assert_eq!(rig.state("agent/x"), State::Conflict);
    assert_eq!(rig.state("agent/a"), State::Red);

    assert_eq!(fingerprint(), before);
    // The only new ref is the integration branch.
    let refs_after = rig.repo.git(&["for-each-ref", "--format=%(refname)"]);
    let new: Vec<&str> = refs_after
        .lines()
        .filter(|name| !refs_before.lines().any(|old| old == *name))
        .collect();
    assert_eq!(new, ["refs/heads/land/batch-1"]);
    for seen in script.calls() {
        assert!(
            seen.workdir
                .starts_with(rig.repo.state_dir().join("worktrees")),
            "checks run in a scratch checkout: {}",
            seen.workdir.display()
        );
    }
}

// ---- the API for plans 05 and 06 -------------------------------------------------------

#[test]
fn the_batch_state_machine_is_enforced() {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.pooled("a", T0);
    rig.go(T0 + 100, &Script::green());
    let queue = rig.queue(T0);
    let conn = queue.conn();

    let err = batch::set_state(conn, 1, BatchState::Landed, None, T0 + 200)
        .unwrap_err()
        .to_string();
    assert!(err.contains("cannot go from ready to landed"), "{err}");
    assert_eq!(batch::require(conn, 1).unwrap().state, BatchState::Ready);

    let handed = batch::set_state(conn, 1, BatchState::HandedOff, None, T0 + 200).unwrap();
    assert_eq!(handed.state, BatchState::HandedOff);
    assert_eq!(handed.updated_at, T0 + 200);
    assert!(handed.note.is_some(), "the note is kept when none is given");
    assert!(batch::ready(conn).unwrap().is_empty());

    let failed = batch::set_state(
        conn,
        1,
        BatchState::GithubFailed,
        Some("job test failed on GitHub\nsecond line"),
        T0 + 300,
    )
    .unwrap();
    assert_eq!(failed.note.as_deref(), Some("job test failed on GitHub"));
    batch::set_state(conn, 1, BatchState::HandedOff, None, T0 + 400).unwrap();
    let landed = batch::set_state(conn, 1, BatchState::Landed, None, T0 + 500).unwrap();
    assert_eq!(landed.state, BatchState::Landed);
    assert!(batch::set_state(conn, 1, BatchState::Ready, None, T0 + 600).is_err());
    assert!(batch::set_state(conn, 99, BatchState::Ready, None, T0).is_err());
    assert_eq!(batch::get(conn, 99).unwrap(), None);
    assert_eq!(
        batch::list(conn, Some(BatchState::Landed)).unwrap().len(),
        1
    );
    assert_eq!(batch::recent(conn, 5).unwrap()[0].id, 1);
}

#[test]
fn details_hold_everything_the_pr_body_needs() {
    let rig = Rig::new(JOINS);
    // Two commits on a, one on u (unknown, joins), x conflicts with a,
    // clash fails together with a.
    rig.repo.branch("agent/a", &[("shared.txt", "from a\n")]);
    let a = rig
        .repo
        .branch_from("agent/a", "develop", &[("a.txt", "a\n")]);
    rig.green("agent/a", T0);
    rig.repo.branch("agent/x", &[("shared.txt", "from x\n")]);
    rig.green("agent/x", T0 + 1);
    let u = rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0 + 2, mac_unknown_jobs());
    rig.pooled("clash", T0 + 3);

    let script = Script::new(|seen| {
        if seen.has_all(&["a.txt", "clash.txt"]) {
            Answer::Red
        } else if seen.has("u.txt") {
            Answer::Jobs(mac_unknown_jobs())
        } else {
            Answer::Green
        }
    });
    let assembly = rig.go(T0 + 100, &script);
    assert!(assembly.is_ready(), "{:?}", assembly.batch);

    let ctx = rig.ctx(T0 + 200);
    let queue = rig.queue(T0 + 200);
    let details = batch::details(&ctx, queue.conn(), 1).unwrap();
    assert_eq!(details.batch.id, 1);
    assert_eq!(details.batch.trigger.kind, TriggerKind::Manual);
    assert_eq!(details.batch.branch, "land/batch-1");

    let names: Vec<&str> = details.branches.iter().map(|b| b.branch.as_str()).collect();
    assert_eq!(names, ["agent/a", "agent/u"]);
    let first = &details.branches[0];
    assert_eq!(first.commit, a);
    assert_eq!(first.own_verdict, Some(Verdict::Green));
    let subjects: Vec<&str> = first.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["change on agent/a", "change on agent/a"]);
    assert_eq!(first.commits[1].sha, a, "oldest first");
    assert_eq!(details.branches[1].commit, u);
    assert_eq!(details.branches[1].own_verdict, Some(Verdict::Unknown));
    assert_eq!(details.branches[1].commits.len(), 1);

    // Local verdict per job of the final run, and what was not verified.
    let jobs: Vec<(&str, Verdict)> = details
        .jobs
        .iter()
        .map(|job| (job.name.as_str(), job.verdict))
        .collect();
    assert_eq!(
        jobs,
        [
            ("lint", Verdict::Green),
            ("test", Verdict::Green),
            ("mac", Verdict::Unknown)
        ]
    );
    assert_eq!(details.not_verified.len(), 1);
    assert_eq!(details.not_verified[0].name, "mac");
    assert_eq!(details.not_verified[0].branches, ["agent/u"]);

    // What was dropped and why.
    let dropped: Vec<(&str, MemberOutcome)> = details
        .dropped
        .iter()
        .map(|m| (m.branch.as_str(), m.outcome))
        .collect();
    assert_eq!(
        dropped,
        [
            ("agent/x", MemberOutcome::DroppedConflict),
            ("agent/clash", MemberOutcome::DroppedClash)
        ]
    );
    assert!(details.dropped[0]
        .reason
        .as_ref()
        .unwrap()
        .contains("merge conflict"));
    assert!(details.dropped[1]
        .reason
        .as_ref()
        .unwrap()
        .contains("fails in combination with agent/a, agent/u"));
    assert_eq!(details.members.len(), 4);
    assert!(!details.checks.is_empty());
    // It serialises (for `--json` consumers).
    let json = serde_json::to_value(&details).unwrap();
    assert_eq!(json["batch"]["state"], "ready");
    assert_eq!(json["dropped"][0]["outcome"], "dropped-conflict");
}
