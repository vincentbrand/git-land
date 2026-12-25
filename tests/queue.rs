//! The queue as a library: state machine, add / remove, claims, verdicts,
//! pool order, stale detection and crash recovery. No git and no `act`
//! here; a database in a temp directory is all it takes.

use std::collections::HashMap;
use std::path::PathBuf;

use git_land::clock::Clock;
use git_land::engine::{CheckResult, JobResult, Verdict};
use git_land::queue::{
    force_transition, AddOutcome, Claim, Queue, Rejection, Release, RemoveOutcome, StaleEvent,
    State, Transition, WorkerId, MAX_CHECK_ATTEMPTS,
};
use git_land::state::StateDir;

const T0: i64 = 1_767_225_600;

struct Fixture {
    _tmp: tempfile::TempDir,
    state: StateDir,
}

impl Fixture {
    fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("common dir")).unwrap();
        let state = StateDir::new(tmp.path().join("common dir").join("land"));
        Fixture { _tmp: tmp, state }
    }

    /// A queue handle with its own connection and a clock pinned to `now`.
    fn queue_at(&self, now: i64) -> Queue {
        Queue::new(self.state.open_db().unwrap(), Clock::fixed(now))
    }

    fn queue(&self) -> Queue {
        self.queue_at(T0)
    }
}

fn worker() -> WorkerId {
    WorkerId {
        token: "1-abc-0".to_string(),
        pid: 1,
    }
}

fn job(name: &str, verdict: Verdict) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{name}"),
        name: name.to_string(),
        verdict,
        reason: match verdict {
            Verdict::Green => None,
            Verdict::Red => Some("exit code 1".to_string()),
            Verdict::Unknown => Some("runner macos-latest is not available locally".to_string()),
        },
        failed_step: (verdict == Verdict::Red).then(|| "Run tests".to_string()),
        duration_ms: 1200,
    }
}

fn result(commit: &str, verdict: Verdict) -> CheckResult {
    let mut jobs = vec![job("lint", Verdict::Green)];
    if verdict != Verdict::Green {
        jobs.push(job("test", verdict));
    }
    CheckResult {
        commit: commit.to_string(),
        tree: format!("tree-of-{commit}"),
        verdict,
        jobs,
        log_path: PathBuf::from(format!("/state dir/logs/{commit}.log")),
        cached: false,
        duration_ms: 2400,
    }
}

fn claim(queue: &Queue) -> Claim {
    queue
        .next_queued(&worker())
        .unwrap()
        .expect("an entry to claim")
}

/// Bring a fresh entry for `branch` at `commit` into `state` along a legal
/// path.
fn put(queue: &Queue, branch: &str, commit: &str, state: State) {
    assert!(matches!(
        queue.add(branch, commit).unwrap(),
        AddOutcome::Added(_)
    ));
    if state == State::Queued {
        return;
    }
    // Claim exactly this entry: everything else is past `queued` already.
    let claim = claim(queue);
    assert_eq!(claim.branch, branch);
    let checked = |verdict| {
        queue
            .record_verdict(&claim, &result(commit, verdict))
            .unwrap()
            .require()
            .unwrap();
    };
    match state {
        State::Queued => unreachable!(),
        State::Checking => {}
        State::Green => checked(Verdict::Green),
        State::Red => checked(Verdict::Red),
        State::Unknown => checked(Verdict::Unknown),
        State::Conflict => {
            checked(Verdict::Green);
            queue
                .mark_conflict(branch, commit, "conflicts with agent/other in src/lib.rs")
                .unwrap()
                .require()
                .unwrap();
        }
        State::Batched | State::Landed => {
            checked(Verdict::Green);
            queue
                .set_batched(branch, commit, 7)
                .unwrap()
                .require()
                .unwrap();
            if state == State::Landed {
                queue.set_landed(branch, commit).unwrap().require().unwrap();
            }
        }
        State::Regular => {
            checked(Verdict::Unknown);
            queue
                .set_regular(branch, commit)
                .unwrap()
                .require()
                .unwrap();
        }
    }
    assert_eq!(queue.get(branch).unwrap().unwrap().state, state);
}

// ---- state machine ---------------------------------------------------------

/// The table, written out by hand so a change to `can_transition` has to
/// be made twice on purpose.
fn allowed(from: State) -> &'static [State] {
    use State::*;
    match from {
        Queued => &[Checking],
        Checking => &[Green, Red, Unknown, Queued],
        Green => &[Batched, Conflict, Red, Regular, Queued],
        Unknown => &[Regular, Batched, Conflict, Red, Queued],
        Red => &[Queued],
        Conflict => &[Queued],
        Batched => &[Landed, Green, Unknown],
        Regular => &[Landed, Queued],
        Landed => &[Queued],
    }
}

#[test]
fn can_transition_matches_the_table() {
    for from in State::ALL {
        for to in State::ALL {
            assert_eq!(
                from.can_transition(to),
                allowed(from).contains(&to),
                "{from} -> {to}"
            );
        }
        assert!(!from.can_transition(from), "{from} -> itself");
    }
}

#[test]
fn every_transition_is_enforced_by_the_queue() {
    // All 81 pairs against a real database: legal ones apply, illegal
    // ones are rejected and leave the row exactly as it was.
    let fixture = Fixture::new();
    let queue = fixture.queue();
    for from in State::ALL {
        for to in State::ALL {
            queue
                .conn()
                .execute("DELETE FROM queue_entries", [])
                .unwrap();
            put(&queue, "agent/x", "c1", from);
            let before = queue.get("agent/x").unwrap().unwrap();
            let outcome = force_transition(&queue, "agent/x", to).unwrap();
            let after = queue.get("agent/x").unwrap().unwrap();

            // An entry returns from a batch only to the state its own
            // verdict justifies; `put` batches a green entry.
            let legal =
                allowed(from).contains(&to) && !(from == State::Batched && to == State::Unknown);
            if legal {
                assert!(outcome.applied(), "{from} -> {to} must be applied");
                assert_eq!(after.state, to, "{from} -> {to}");
            } else {
                assert_eq!(
                    outcome,
                    Transition::Rejected(Rejection::Illegal { from, to }),
                    "{from} -> {to} must be rejected"
                );
                assert_eq!(after, before, "{from} -> {to} must change nothing");
            }
        }
    }
}

#[test]
fn illegal_calls_of_the_public_api_are_rejected() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let illegal = |from, to| Transition::Rejected(Rejection::Illegal { from, to });

    put(&queue, "agent/q", "c1", State::Queued);
    for outcome in [
        queue.set_batched("agent/q", "c1", 1).unwrap(),
        queue.mark_conflict("agent/q", "c1", "x").unwrap(),
        queue
            .mark_red_in_combination("agent/q", "c1", "x", None)
            .unwrap(),
        queue.set_landed("agent/q", "c1").unwrap(),
        queue.set_regular("agent/q", "c1").unwrap(),
        queue.return_to_green("agent/q", "c1", true, None).unwrap(),
        queue.set_hold("agent/q", "c1", true, None).unwrap(),
    ] {
        assert!(
            matches!(
                outcome,
                Transition::Rejected(Rejection::Illegal {
                    from: State::Queued,
                    ..
                })
            ),
            "{outcome:?}"
        );
    }
    queue.remove("agent/q").unwrap();

    put(&queue, "agent/red", "c1", State::Red);
    assert_eq!(
        queue.set_batched("agent/red", "c1", 1).unwrap(),
        illegal(State::Red, State::Batched)
    );
    assert_eq!(
        queue.set_regular("agent/red", "c1").unwrap(),
        illegal(State::Red, State::Regular)
    );
    assert_eq!(
        queue.set_landed("agent/red", "c1").unwrap(),
        illegal(State::Red, State::Landed)
    );

    put(&queue, "agent/green", "c1", State::Green);
    assert_eq!(
        queue.set_landed("agent/green", "c1").unwrap(),
        illegal(State::Green, State::Landed)
    );
    assert_eq!(
        queue
            .return_to_green("agent/green", "c1", false, None)
            .unwrap(),
        illegal(State::Green, State::Green)
    );

    put(&queue, "agent/landed", "c1", State::Landed);
    assert_eq!(
        queue.set_batched("agent/landed", "c1", 2).unwrap(),
        illegal(State::Landed, State::Batched)
    );

    // Wrong commit and missing branch are rejections too, not errors.
    assert_eq!(
        queue.set_batched("agent/green", "c0", 1).unwrap(),
        Transition::Rejected(Rejection::Moved {
            current: "c1".to_string()
        })
    );
    assert_eq!(
        queue.set_batched("agent/nobody", "c1", 1).unwrap(),
        Transition::Rejected(Rejection::NotFound)
    );
    let err = queue
        .set_batched("agent/nobody", "c1", 1)
        .unwrap()
        .require()
        .unwrap_err()
        .to_string();
    assert!(err.contains("not in the queue"), "{err}");
    assert_eq!(err.lines().count(), 1);
}

#[test]
fn states_parse_print_and_serialize_in_lowercase() {
    for state in State::ALL {
        assert_eq!(state.as_str().parse::<State>().unwrap(), state);
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!(state.as_str())
        );
    }
    assert!("Green".parse::<State>().is_err());
    assert_eq!(State::ALL.len(), 9);
}

// ---- add / remove ------------------------------------------------------------

#[test]
fn add_records_a_new_entry_and_same_commit_is_a_no_op_in_every_state() {
    for state in State::ALL {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        put(&queue, "agent/x", "c1", state);
        let before = queue.get("agent/x").unwrap().unwrap();
        assert_eq!(before.added_at, T0);

        let later = fixture.queue_at(T0 + 500);
        match later.add("agent/x", "c1").unwrap() {
            AddOutcome::Unchanged(entry) => assert_eq!(entry, before, "{state}"),
            other => panic!("{state}: expected Unchanged, got {other:?}"),
        }
        assert_eq!(later.get("agent/x").unwrap().unwrap(), before, "{state}");
        assert_eq!(later.list(None).unwrap().len(), 1);
    }
}

#[test]
fn add_at_a_new_commit_requeues_and_clears_the_old_verdict() {
    for state in State::ALL {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        put(&queue, "agent/x", "c1", state);
        if matches!(state, State::Green) {
            queue
                .set_hold("agent/x", "c1", true, Some("batch 3 failed"))
                .unwrap()
                .require()
                .unwrap();
        }
        let before = queue.get("agent/x").unwrap().unwrap();
        let later = fixture.queue_at(T0 + 60);
        let outcome = later.add("agent/x", "c2").unwrap();
        let after = later.get("agent/x").unwrap().unwrap();

        match state {
            State::Batched => {
                assert!(matches!(outcome, AddOutcome::InBatch(_)), "{outcome:?}");
                assert_eq!(after, before, "a batched entry is left alone");
                continue;
            }
            State::Queued => {
                assert!(
                    matches!(&outcome, AddOutcome::Updated { previous_commit, .. } if previous_commit == "c1"),
                    "{outcome:?}"
                );
                assert_eq!(after.queued_at, T0, "keeps its place in line");
            }
            _ => {
                assert!(
                    matches!(
                        &outcome,
                        AddOutcome::Requeued { previous_state, previous_commit, .. }
                            if *previous_state == state && previous_commit == "c1"
                    ),
                    "{state}: {outcome:?}"
                );
                assert_eq!(after.queued_at, T0 + 60);
                assert_eq!(after.state_changed_at, T0 + 60);
            }
        }
        assert_eq!(after.id, before.id);
        assert_eq!(after.added_at, T0);
        assert_eq!(after.commit, "c2");
        assert_eq!(after.state, State::Queued);
        assert_eq!(after.verdict, None);
        assert_eq!(after.reason, None);
        assert!(after.jobs.is_empty());
        assert_eq!(after.failing_job, None);
        assert_eq!(after.failing_step, None);
        assert_eq!(after.log_path, None);
        assert_eq!(after.green_at, None);
        assert_eq!(after.batch_id, None);
        assert!(!after.held);
        assert_eq!(after.hold_reason, None);
        assert_eq!(after.worker_token, None);
        assert_eq!(after.attempts, 0);
    }
}

#[test]
fn a_red_entry_stays_red_until_the_branch_moves() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    put(&queue, "agent/x", "c1", State::Red);
    for _ in 0..3 {
        assert!(matches!(
            queue.add("agent/x", "c1").unwrap(),
            AddOutcome::Unchanged(_)
        ));
        assert!(queue.next_queued(&worker()).unwrap().is_none());
    }
    assert!(matches!(
        queue.add("agent/x", "c2").unwrap(),
        AddOutcome::Requeued {
            previous_state: State::Red,
            ..
        }
    ));
    assert_eq!(claim(&queue).commit, "c2");
}

#[test]
fn remove_takes_an_entry_out_in_every_state_but_batched() {
    for state in State::ALL {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        put(&queue, "agent/x", "c1", state);
        put(&queue, "agent/other", "c9", State::Queued);
        let outcome = queue.remove("agent/x").unwrap();
        if state == State::Batched {
            assert!(matches!(outcome, RemoveOutcome::InBatch(_)));
            assert!(queue.get("agent/x").unwrap().is_some());
        } else {
            assert!(
                matches!(&outcome, RemoveOutcome::Removed(entry) if entry.state == state),
                "{state}: {outcome:?}"
            );
            assert!(queue.get("agent/x").unwrap().is_none());
            assert_eq!(queue.remove("agent/x").unwrap(), RemoveOutcome::NotFound);
        }
        assert!(queue.get("agent/other").unwrap().is_some());
    }
}

#[test]
fn remove_then_add_gives_a_fresh_entry_that_is_checked_again() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    put(&queue, "agent/x", "c1", State::Red);
    let old_id = queue.get("agent/x").unwrap().unwrap().id;
    queue.remove("agent/x").unwrap();
    assert!(matches!(
        queue.add("agent/x", "c1").unwrap(),
        AddOutcome::Added(_)
    ));
    let entry = queue.get("agent/x").unwrap().unwrap();
    assert_ne!(entry.id, old_id, "ids are never reused");
    assert_eq!(entry.state, State::Queued);
}

// ---- claims and verdicts ---------------------------------------------------------

#[test]
fn claims_go_oldest_first_and_record_the_worker() {
    let fixture = Fixture::new();
    fixture.queue_at(T0 + 20).add("agent/b", "cb").unwrap();
    fixture.queue_at(T0 + 10).add("agent/a", "ca").unwrap();
    fixture.queue_at(T0 + 30).add("agent/c", "cc").unwrap();

    let queue = fixture.queue_at(T0 + 100);
    let first = claim(&queue);
    assert_eq!((first.branch.as_str(), first.attempt), ("agent/a", 1));
    let entry = queue.get("agent/a").unwrap().unwrap();
    assert_eq!(entry.state, State::Checking);
    assert_eq!(entry.worker_token.as_deref(), Some("1-abc-0"));
    assert_eq!(entry.worker_pid, Some(1));
    assert_eq!(entry.check_started_at, Some(T0 + 100));
    assert_eq!(entry.state_changed_at, T0 + 100);

    assert_eq!(claim(&queue).branch, "agent/b");
    assert_eq!(claim(&queue).branch, "agent/c");
    assert!(queue.next_queued(&worker()).unwrap().is_none());
}

#[test]
fn a_red_verdict_stores_the_report() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    let claim = claim(&queue);
    let later = fixture.queue_at(T0 + 90);
    let entry = later
        .record_verdict(&claim, &result("c1", Verdict::Red))
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(entry.state, State::Red);
    assert_eq!(entry.verdict, Some(Verdict::Red));
    assert_eq!(
        entry.reason.as_deref(),
        Some("job `test` failed at step `Run tests`: exit code 1")
    );
    assert_eq!(entry.failing_job.as_deref(), Some("ci.yml/test"));
    assert_eq!(entry.failing_step.as_deref(), Some("Run tests"));
    assert_eq!(
        entry.log_path,
        Some(PathBuf::from("/state dir/logs/c1.log"))
    );
    assert_eq!(entry.tree.as_deref(), Some("tree-of-c1"));
    assert_eq!(entry.jobs.len(), 2);
    assert_eq!(entry.green_at, None);
    assert_eq!(entry.worker_token, None);
    assert_eq!(entry.check_started_at, None);
    assert_eq!(entry.state_changed_at, T0 + 90);
    // What is stored is what is read back.
    assert_eq!(later.get("agent/x").unwrap().unwrap(), entry);

    let history = later.check_history(None).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].branch, "agent/x");
    assert_eq!(history[0].verdict, Verdict::Red);
    assert_eq!(history[0].duration_ms, 2400);
    assert_eq!(history[0].started_at, Some(T0));
    assert_eq!(history[0].finished_at, T0 + 90);
    assert!(later.check_history(Some(T0 + 91)).unwrap().is_empty());
}

#[test]
fn unknown_and_green_verdicts() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    put(&queue, "agent/u", "c1", State::Unknown);
    let unknown = queue.get("agent/u").unwrap().unwrap();
    assert_eq!(unknown.verdict, Some(Verdict::Unknown));
    assert_eq!(
        unknown.reason.as_deref(),
        Some("job `test`: runner macos-latest is not available locally")
    );
    assert_eq!(unknown.failing_job, None);

    put(&queue, "agent/g", "c2", State::Green);
    let green = queue.get("agent/g").unwrap().unwrap();
    assert_eq!(green.verdict, Some(Verdict::Green));
    assert_eq!(green.reason, None);
    assert_eq!(green.green_at, Some(T0));
    assert!(green.in_pool());
}

#[test]
fn a_result_for_another_commit_is_an_error() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    let claim = claim(&queue);
    let err = queue
        .record_verdict(&claim, &result("c2", Verdict::Green))
        .unwrap_err()
        .to_string();
    assert!(err.contains("check result is for commit"), "{err}");
    assert_eq!(
        queue.get("agent/x").unwrap().unwrap().state,
        State::Checking
    );
}

#[test]
fn a_claim_dies_when_the_entry_changes_under_it() {
    // Each of these must make the finishing call a rejection that changes
    // nothing: the result of the running check is thrown away.
    type Disturb = fn(&Queue);
    let disturbances: [(&str, Disturb); 4] = [
        ("removed", |queue| {
            queue.remove("agent/x").unwrap();
        }),
        ("re-added at a new commit", |queue| {
            queue.add("agent/x", "c2").unwrap();
        }),
        ("removed and added again at the same commit", |queue| {
            queue.remove("agent/x").unwrap();
            queue.add("agent/x", "c1").unwrap();
        }),
        ("re-queued and claimed again", |queue| {
            queue.add("agent/x", "c2").unwrap();
            queue.add("agent/x", "c1").unwrap();
            queue.next_queued(&worker()).unwrap().unwrap();
        }),
    ];
    for (what, disturb) in disturbances {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        queue.add("agent/x", "c1").unwrap();
        let claim = claim(&queue);
        disturb(&queue);
        let before = queue.get("agent/x").unwrap();
        let lost = Transition::Rejected(Rejection::ClaimLost);
        assert_eq!(
            queue
                .record_verdict(&claim, &result("c1", Verdict::Green))
                .unwrap(),
            lost,
            "{what}"
        );
        assert_eq!(queue.record_unknown(&claim, "x").unwrap(), lost, "{what}");
        assert_eq!(
            queue.release(&claim, Release::Retry, "x").unwrap(),
            lost,
            "{what}"
        );
        assert_eq!(
            queue.release(&claim, Release::Moved("c3"), "x").unwrap(),
            lost,
            "{what}"
        );
        assert_eq!(queue.get("agent/x").unwrap(), before, "{what}");
        assert!(queue.check_history(None).unwrap().is_empty(), "{what}");
    }
}

#[test]
fn release_moved_requeues_at_the_new_commit() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    let first = claim(&queue);
    let entry = queue
        .release(&first, Release::Moved("c2"), "branch moved")
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(
        (entry.state, entry.commit.as_str(), entry.attempts),
        (State::Queued, "c2", 0)
    );
    let second = claim(&queue);
    assert_eq!((second.commit.as_str(), second.attempt), ("c2", 1));
    assert!(second.claim_no > first.claim_no);
}

#[test]
fn a_check_that_never_runs_becomes_unknown_after_the_last_attempt() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    for attempt in 1..=MAX_CHECK_ATTEMPTS {
        let claim = claim(&queue);
        assert_eq!(claim.attempt, attempt);
        let entry = queue
            .release(&claim, Release::Retry, "docker is not running\nmore detail")
            .unwrap()
            .require()
            .unwrap();
        if attempt < MAX_CHECK_ATTEMPTS {
            assert_eq!(entry.state, State::Queued);
            assert_eq!(entry.attempts, attempt);
        } else {
            assert_eq!(entry.state, State::Unknown);
            assert_eq!(entry.verdict, Some(Verdict::Unknown));
            assert_eq!(
                entry.reason.as_deref(),
                Some("docker is not running (gave up after 3 attempts)")
            );
        }
    }
    assert!(queue.next_queued(&worker()).unwrap().is_none());
}

#[test]
fn concurrent_claims_never_hand_out_an_entry_twice() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    for n in 0..40 {
        queue
            .add(&format!("agent/{n:02}"), &format!("c{n}"))
            .unwrap();
    }
    let threads: Vec<_> = (0..8)
        .map(|thread| {
            let state = fixture.state.clone();
            std::thread::spawn(move || {
                let queue = Queue::new(state.open_db().unwrap(), Clock::fixed(T0));
                let worker = WorkerId {
                    token: format!("{thread}-t-0"),
                    pid: thread,
                };
                let mut mine = Vec::new();
                while let Some(claim) = queue.next_queued(&worker).unwrap() {
                    queue
                        .record_verdict(&claim, &result(&claim.commit, Verdict::Green))
                        .unwrap()
                        .require()
                        .unwrap();
                    mine.push(claim.branch);
                }
                mine
            })
        })
        .collect();
    let mut all: Vec<String> = threads
        .into_iter()
        .flat_map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(all.len(), 40, "every entry claimed exactly once");
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 40);

    let pool = queue.pool().unwrap();
    assert_eq!(pool.len(), 40);
    let mut seqs: Vec<i64> = pool.iter().map(|entry| entry.green_seq.unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "pool order");
    seqs.dedup();
    assert_eq!(seqs.len(), 40, "green_seq is unique");
    assert_eq!(queue.check_history(None).unwrap().len(), 40);
}

// ---- pool, batches, holds ----------------------------------------------------------

/// Add and check `branch` green with the clock at `now`.
fn green_at(fixture: &Fixture, branch: &str, commit: &str, now: i64) {
    let queue = fixture.queue_at(now);
    queue.add(branch, commit).unwrap();
    let claim = claim(&queue);
    queue
        .record_verdict(&claim, &result(commit, Verdict::Green))
        .unwrap()
        .require()
        .unwrap();
}

fn pool_names(queue: &Queue) -> Vec<String> {
    queue
        .pool()
        .unwrap()
        .into_iter()
        .map(|entry| entry.branch)
        .collect()
}

#[test]
fn the_pool_is_green_not_held_and_ordered_by_turned_green() {
    let fixture = Fixture::new();
    // Added in one order, turned green in another.
    let early = fixture.queue_at(T0);
    for (branch, commit) in [("agent/a", "ca"), ("agent/b", "cb"), ("agent/c", "cc")] {
        early.add(branch, commit).unwrap();
    }
    let turn_green = |now: i64, expect: &str| {
        let queue = fixture.queue_at(now);
        let claim = claim(&queue);
        assert_eq!(claim.branch, expect);
        claim
    };
    let a = turn_green(T0 + 1, "agent/a");
    let b = turn_green(T0 + 1, "agent/b");
    let c = turn_green(T0 + 1, "agent/c");
    for (claim, now) in [(&c, T0 + 10), (&a, T0 + 20), (&b, T0 + 20)] {
        fixture
            .queue_at(now)
            .record_verdict(claim, &result(&claim.commit, Verdict::Green))
            .unwrap()
            .require()
            .unwrap();
    }
    let queue = fixture.queue_at(T0 + 100);
    // c first (oldest green); a and b in the same second, in the order
    // their verdicts were stored.
    assert_eq!(pool_names(&queue), ["agent/c", "agent/a", "agent/b"]);

    // Not in the pool: red, unknown, queued, held.
    put(&queue, "agent/red", "c1", State::Red);
    put(&queue, "agent/unknown", "c2", State::Unknown);
    put(&queue, "agent/queued", "c3", State::Queued);
    queue
        .set_hold("agent/a", "ca", true, Some("waiting for a decision"))
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(pool_names(&queue), ["agent/c", "agent/b"]);
    let held = queue.get("agent/a").unwrap().unwrap();
    assert!(held.held && !held.in_pool());
    assert_eq!(held.state, State::Green);
    assert_eq!(held.hold_reason.as_deref(), Some("waiting for a decision"));

    queue
        .set_hold("agent/a", "ca", false, Some("ignored when releasing"))
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(pool_names(&queue), ["agent/c", "agent/a", "agent/b"]);
    assert_eq!(queue.get("agent/a").unwrap().unwrap().hold_reason, None);
}

#[test]
fn a_batch_lands_or_comes_back_held_in_its_old_place() {
    let fixture = Fixture::new();
    green_at(&fixture, "agent/a", "ca", T0 + 10);
    green_at(&fixture, "agent/b", "cb", T0 + 20);
    green_at(&fixture, "agent/c", "cc", T0 + 30);
    let queue = fixture.queue_at(T0 + 100);

    // All members in one transaction.
    queue
        .atomic(|| {
            for entry in queue.pool()? {
                queue
                    .set_batched(&entry.branch, &entry.commit, 7)?
                    .require()?;
            }
            Ok(())
        })
        .unwrap();
    assert!(queue.pool().unwrap().is_empty());
    let members = queue.batch_members(7).unwrap();
    assert_eq!(members.len(), 3);
    assert!(members
        .iter()
        .all(|entry| entry.state == State::Batched && entry.batch_id == Some(7)));

    // Batch failed on GitHub: back to green, held.
    for entry in &members {
        let back = queue
            .return_to_green(
                &entry.branch,
                &entry.commit,
                true,
                Some("batch 7 failed on GitHub"),
            )
            .unwrap()
            .require()
            .unwrap();
        assert_eq!(back.state, State::Green);
        assert!(back.held);
        assert_eq!(back.batch_id, Some(7), "still findable by batch");
        assert_eq!(back.green_at, entry.green_at, "keeps its green time");
    }
    assert!(
        queue.pool().unwrap().is_empty(),
        "held entries are not pooled"
    );
    assert_eq!(queue.batch_members(7).unwrap().len(), 3);

    // retry: release two, batch them again, land them.
    for (branch, commit) in [("agent/a", "ca"), ("agent/b", "cb")] {
        queue
            .set_hold(branch, commit, false, None)
            .unwrap()
            .require()
            .unwrap();
    }
    assert_eq!(pool_names(&queue), ["agent/a", "agent/b"]);
    for (branch, commit) in [("agent/a", "ca"), ("agent/b", "cb")] {
        queue
            .set_batched(branch, commit, 8)
            .unwrap()
            .require()
            .unwrap();
        let landed = queue.set_landed(branch, commit).unwrap().require().unwrap();
        assert_eq!(landed.state, State::Landed);
        assert_eq!(landed.batch_id, Some(8));
    }
    // split: the third goes out as a regular PR and lands that way.
    let regular = queue
        .set_regular("agent/c", "cc")
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(regular.state, State::Regular);
    assert!(!regular.held);
    assert_eq!(
        queue
            .set_landed("agent/c", "cc")
            .unwrap()
            .require()
            .unwrap()
            .state,
        State::Landed
    );
}

#[test]
fn a_failed_transaction_rolls_everything_back() {
    let fixture = Fixture::new();
    green_at(&fixture, "agent/a", "ca", T0 + 10);
    green_at(&fixture, "agent/b", "cb", T0 + 20);
    let queue = fixture.queue();
    let err = queue
        .atomic(|| {
            queue.set_batched("agent/a", "ca", 7)?.require()?;
            // Stale commit: rejected, and `require` turns that into an error.
            queue.set_batched("agent/b", "old", 7)?.require()?;
            Ok(())
        })
        .unwrap_err()
        .to_string();
    assert!(err.contains("moved to commit"), "{err}");
    assert_eq!(pool_names(&queue), ["agent/a", "agent/b"]);
    assert!(queue.batch_members(7).unwrap().is_empty());
}

#[test]
fn an_unknown_entry_never_returns_from_a_batch_as_green() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    put(&queue, "agent/u", "c1", State::Unknown);
    queue
        .set_batched("agent/u", "c1", 3)
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(
        force_transition(&queue, "agent/u", State::Green).unwrap(),
        Transition::Rejected(Rejection::Illegal {
            from: State::Batched,
            to: State::Green
        })
    );
    let back = queue
        .return_to_green("agent/u", "c1", true, Some("batch 3 failed"))
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(back.state, State::Unknown);
    assert_eq!(back.verdict, Some(Verdict::Unknown));
    assert!(back.held);
    assert!(queue.pool().unwrap().is_empty());
}

#[test]
fn conflict_and_red_in_combination_hold_the_branch_with_a_report() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    put(&queue, "agent/a", "ca", State::Green);
    put(&queue, "agent/b", "cb", State::Green);

    let conflict = queue
        .mark_conflict(
            "agent/a",
            "ca",
            "conflicts with agent/b in src/lib.rs\ndetails",
        )
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(conflict.state, State::Conflict);
    assert_eq!(
        conflict.reason.as_deref(),
        Some("conflicts with agent/b in src/lib.rs")
    );
    assert_eq!(
        conflict.verdict,
        Some(Verdict::Green),
        "its own check stays"
    );

    let mut combined = result("merged", Verdict::Red);
    combined.log_path = PathBuf::from("/state dir/logs/batch 7.log");
    let red = queue
        .mark_red_in_combination(
            "agent/b",
            "cb",
            "fails in combination with agent/c, agent/d",
            Some(&combined),
        )
        .unwrap()
        .require()
        .unwrap();
    assert_eq!(red.state, State::Red);
    assert_eq!(red.verdict, Some(Verdict::Green), "green alone");
    assert_eq!(
        red.reason.as_deref(),
        Some("fails in combination with agent/c, agent/d")
    );
    assert_eq!(red.failing_job.as_deref(), Some("ci.yml/test"));
    assert_eq!(red.failing_step.as_deref(), Some("Run tests"));
    assert_eq!(
        red.log_path,
        Some(PathBuf::from("/state dir/logs/batch 7.log"))
    );
    assert_eq!(
        red.tree.as_deref(),
        Some("tree-of-cb"),
        "the branch's own tree"
    );
    assert!(queue.pool().unwrap().is_empty());

    // Both are re-checked once the agent pushed a new commit.
    assert!(matches!(
        queue.add("agent/a", "ca2").unwrap(),
        AddOutcome::Requeued {
            previous_state: State::Conflict,
            ..
        }
    ));
    assert!(matches!(
        queue.add("agent/b", "cb2").unwrap(),
        AddOutcome::Requeued {
            previous_state: State::Red,
            ..
        }
    ));
}

// ---- stale detection -----------------------------------------------------------------

fn tips(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(branch, commit)| (branch.to_string(), commit.to_string()))
        .collect()
}

#[test]
fn moved_branches_go_back_to_queued_and_deleted_ones_are_dropped() {
    for state in State::ALL {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        put(&queue, "agent/x", "c1", state);
        let before = queue.get("agent/x").unwrap().unwrap();
        let follows = !matches!(state, State::Batched | State::Regular | State::Landed);
        assert_eq!(state.follows_branch(), follows);

        // Unmoved: nothing happens.
        assert!(queue
            .apply_tips(&tips(&[("agent/x", "c1")]))
            .unwrap()
            .is_empty());
        assert_eq!(queue.get("agent/x").unwrap().unwrap(), before);

        // Moved.
        let later = fixture.queue_at(T0 + 60);
        let events = later.apply_tips(&tips(&[("agent/x", "c2")])).unwrap();
        let after = later.get("agent/x").unwrap().unwrap();
        if follows {
            assert_eq!(
                events,
                [StaleEvent::Requeued {
                    branch: "agent/x".to_string(),
                    previous_state: state,
                    previous_commit: "c1".to_string(),
                    commit: "c2".to_string(),
                }]
            );
            assert_eq!(after.state, State::Queued);
            assert_eq!(after.commit, "c2");
            assert_eq!(after.verdict, None);
            assert_eq!(after.worker_token, None);
            assert_eq!(after.attempts, 0);
        } else {
            assert!(events.is_empty(), "{state}");
            assert_eq!(after, before, "{state} entries are left alone");
        }

        // Deleted.
        let events = later.apply_tips(&tips(&[("agent/other", "c9")])).unwrap();
        if follows {
            assert!(
                matches!(&events[..], [StaleEvent::Dropped { branch, .. }] if branch == "agent/x"),
                "{events:?}"
            );
            assert!(later.get("agent/x").unwrap().is_none());
        } else {
            assert!(events.is_empty());
            assert_eq!(later.get("agent/x").unwrap().unwrap(), before);
        }
    }
}

#[test]
fn a_stale_sweep_kills_the_claim_of_a_running_check() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    let claim = claim(&queue);
    queue.apply_tips(&tips(&[("agent/x", "c2")])).unwrap();
    assert_eq!(
        queue
            .record_verdict(&claim, &result("c1", Verdict::Green))
            .unwrap(),
        Transition::Rejected(Rejection::ClaimLost)
    );
    let entry = queue.get("agent/x").unwrap().unwrap();
    assert_eq!((entry.state, entry.commit.as_str()), (State::Queued, "c2"));
    assert!(queue.pool().unwrap().is_empty());
}

// ---- crash recovery --------------------------------------------------------------------

#[test]
fn entries_of_dead_workers_are_requeued_and_live_ones_left_alone() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    for branch in ["agent/dead", "agent/alive", "agent/waiting"] {
        queue.add(branch, "c1").unwrap();
    }
    let dead = WorkerId {
        token: "10-dead-0".to_string(),
        pid: 10,
    };
    let alive = WorkerId {
        token: "11-alive-0".to_string(),
        pid: 11,
    };
    let dead_claim = queue.next_queued(&dead).unwrap().unwrap();
    queue.next_queued(&alive).unwrap().unwrap();

    let later = fixture.queue_at(T0 + 300);
    let recovered = later
        .recover_dead(|entry| entry.worker_token.as_deref() == Some("11-alive-0"))
        .unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].entry.branch, "agent/dead");
    assert!(recovered[0].requeued);

    let entry = later.get("agent/dead").unwrap().unwrap();
    assert_eq!(entry.state, State::Queued);
    assert_eq!(entry.worker_token, None);
    assert_eq!(entry.attempts, 1, "the interrupted attempt stays counted");
    assert_eq!(entry.queued_at, T0 + 300);
    assert_eq!(
        later.get("agent/alive").unwrap().unwrap().state,
        State::Checking
    );
    assert_eq!(
        later.get("agent/waiting").unwrap().unwrap().state,
        State::Queued
    );

    // The dead worker's claim is void, should it turn out to be a zombie.
    assert_eq!(
        later
            .record_verdict(&dead_claim, &result("c1", Verdict::Green))
            .unwrap(),
        Transition::Rejected(Rejection::ClaimLost)
    );
    // Nothing more to recover.
    assert!(later
        .recover_dead(|entry| entry.worker_token.as_deref() == Some("11-alive-0"))
        .unwrap()
        .is_empty());
}

#[test]
fn a_commit_that_kills_every_worker_ends_as_unknown() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue.add("agent/x", "c1").unwrap();
    for attempt in 1..=MAX_CHECK_ATTEMPTS {
        claim(&queue);
        let recovered = queue.recover_dead(|_| false).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].requeued, attempt < MAX_CHECK_ATTEMPTS);
    }
    let entry = queue.get("agent/x").unwrap().unwrap();
    assert_eq!(entry.state, State::Unknown);
    assert_eq!(entry.verdict, Some(Verdict::Unknown));
    assert_eq!(
        entry.reason.as_deref(),
        Some("the check was interrupted 3 times and never finished")
    );
    assert!(queue.next_queued(&worker()).unwrap().is_none());
}

// ---- reading -----------------------------------------------------------------------------

#[test]
fn list_filters_by_state_and_counts_add_up() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    // The queued one last: `put` claims the oldest queued entry.
    for (index, state) in State::ALL.into_iter().enumerate().skip(1) {
        put(
            &queue,
            &format!("agent/{state}"),
            &format!("c{index}"),
            state,
        );
    }
    put(&queue, "agent/green-2", "cg", State::Green);
    put(&queue, "agent/queued", "c0", State::Queued);

    assert_eq!(queue.list(None).unwrap().len(), 10);
    for state in State::ALL {
        let listed = queue.list(Some(state)).unwrap();
        assert!(listed.iter().all(|entry| entry.state == state));
        let expected = if state == State::Green { 2 } else { 1 };
        assert_eq!(listed.len(), expected, "{state}");
        assert_eq!(queue.counts().unwrap()[&state], expected);
    }
    let entry = queue.get("agent/red").unwrap().unwrap();
    assert_eq!(queue.get_by_id(entry.id).unwrap().unwrap(), entry);
    assert!(queue.get("agent/nobody").unwrap().is_none());
    assert_eq!(entry.short_commit(), "c3");
}
