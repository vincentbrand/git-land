//! The worker around a scripted checker: claims, concurrency, stale
//! detection during a check, retries, limits, crash recovery and several
//! workers at once. The verdict engine is not involved (see
//! `worker_support`); `tests/worker_act.rs` runs the same flow through
//! the binary, the engine and the stand-in for `act`.

mod common;
mod worker_support;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::TestRepo;
use git_land::engine::Verdict;
use git_land::queue::{State, MAX_CHECK_ATTEMPTS};
use git_land::worker::{self, Limits, Outcome};
use worker_support::{context, context_in, queue, repo_fingerprint, scratch_dirs, Fake};

fn limits(concurrency: usize) -> Limits {
    Limits {
        max_checks: None,
        concurrency: Some(concurrency),
        ..Limits::default()
    }
}

fn add(repo: &TestRepo, branch: &str) {
    repo.land(&["add", branch]).assert_success();
}

/// A git command that moves things from inside a checker hook (where the
/// `TestRepo` itself cannot go: it is not `Sync`).
fn git_in_hook(dir: PathBuf, env: Vec<(String, String)>) -> impl Fn(&[&str]) + Send + Sync {
    move |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(&dir)
            .envs(env.iter().cloned())
            .args(args)
            .stdout(Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }
}

#[test]
fn ten_branches_each_end_in_the_expected_state() {
    let repo = TestRepo::new();
    let scenarios = [
        ("agent/ok-1", "green", State::Green),
        ("agent/ok-2", "green", State::Green),
        ("agent/broken-1", "red", State::Red),
        ("agent/ok-3", "green", State::Green),
        ("agent/needs-github-1", "unknown", State::Unknown),
        ("agent/broken-2", "red", State::Red),
        ("agent/ok-4", "green", State::Green),
        ("agent/no-docker", "error", State::Unknown),
        ("agent/needs-github-2", "unknown", State::Unknown),
        ("agent/broken-3", "red", State::Red),
    ];
    let mut commits = Vec::new();
    for (branch, scenario, _) in scenarios {
        let sha = repo.branch(branch, &[("scenario", scenario), ("file.txt", branch)]);
        add(&repo, branch);
        commits.push(sha);
    }
    let fingerprint = repo_fingerprint(&repo);
    let ctx = context(&repo);
    let fake = Fake::new().delay(Duration::from_millis(20));

    let summary =
        worker::run_pending_with(&ctx, &limits(3), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();

    let queue = queue(&ctx);
    for ((branch, scenario, expected), commit) in scenarios.iter().zip(&commits) {
        let entry = queue.get(branch).unwrap().unwrap();
        assert_eq!(entry.state, *expected, "{branch}");
        assert_eq!(&entry.commit, commit, "{branch}");
        match *scenario {
            "green" => {
                assert_eq!(entry.verdict, Some(Verdict::Green));
                assert_eq!(entry.reason, None);
                assert!(entry.green_at.is_some());
                assert_eq!(entry.attempts, 1);
            }
            "red" => {
                assert_eq!(entry.verdict, Some(Verdict::Red));
                assert_eq!(entry.failing_job.as_deref(), Some("ci.yml/test"));
                assert_eq!(entry.failing_step.as_deref(), Some("Run tests"));
                assert_eq!(
                    entry.log_path,
                    Some(PathBuf::from(format!("/logs/{commit}.log")))
                );
            }
            "unknown" => {
                assert_eq!(entry.verdict, Some(Verdict::Unknown));
                assert_eq!(
                    entry.reason.as_deref(),
                    Some("job `mac`: runner macos-latest is not available locally")
                );
            }
            "error" => {
                // Could not run: tried MAX_CHECK_ATTEMPTS times, then unknown.
                assert_eq!(entry.verdict, Some(Verdict::Unknown));
                assert_eq!(entry.attempts, MAX_CHECK_ATTEMPTS);
                assert_eq!(
                    entry.reason.as_deref(),
                    Some(
                        "the check could not run: docker is not running (gave up after 3 attempts)"
                    )
                );
            }
            _ => unreachable!(),
        }
        assert_eq!(entry.worker_token, None, "{branch}");
    }

    // The pool holds exactly the green ones, oldest green first.
    let pool = queue.pool().unwrap();
    assert_eq!(pool.len(), 4);
    assert!(pool
        .windows(2)
        .all(|pair| pair[0].green_seq < pair[1].green_seq));
    assert!(pool
        .iter()
        .all(|entry| entry.branch.starts_with("agent/ok-")));

    assert_eq!(summary.count(Verdict::Green), 4);
    assert_eq!(summary.count(Verdict::Red), 3);
    assert_eq!(summary.count(Verdict::Unknown), 3);
    assert_eq!(summary.discarded(), 0);
    assert_eq!(summary.checks.len(), 9 + MAX_CHECK_ATTEMPTS as usize);
    assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
    assert!(summary.recovery.is_empty());

    // Every check ran in its own detached scratch worktree at exactly the
    // queued commit, below the state directory (whose path has a space).
    let calls = fake.calls();
    assert_eq!(calls.len(), 9 + MAX_CHECK_ATTEMPTS as usize);
    let scratch_root = repo.state_dir().join("worktrees");
    assert!(scratch_root.to_str().unwrap().contains(' '));
    let mut seen_dirs = std::collections::HashSet::new();
    for call in &calls {
        assert_eq!(call.head, call.commit);
        assert!(call.detached);
        assert!(
            call.workdir.starts_with(&scratch_root),
            "{:?}",
            call.workdir
        );
        assert!(seen_dirs.insert(call.workdir.clone()), "scratch dir reused");
        assert!(commits.contains(&call.commit));
    }
    assert!(fake.max_running() <= 3);

    // Nothing is left behind and no ref was created, moved or deleted.
    assert!(scratch_dirs(&repo).is_empty(), "{:?}", scratch_dirs(&repo));
    assert_eq!(repo_fingerprint(&repo), fingerprint);
    assert_eq!(queue.check_history(None).unwrap().len(), 10);

    // A second run finds nothing to do and checks nothing.
    let again =
        worker::run_pending_with(&ctx, &limits(3), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert!(again.checks.is_empty());
    assert_eq!(fake.calls().len(), calls.len());
}

#[test]
fn the_concurrency_limit_is_respected_and_used() {
    let repo = TestRepo::new();
    for n in 0..8 {
        let branch = format!("agent/b{n}");
        repo.branch(&branch, &[("file.txt", &branch)]);
        add(&repo, &branch);
    }
    let ctx = context(&repo);

    let fake = Fake::new()
        .delay(Duration::from_millis(50))
        .expect_parallel(2);
    let summary = worker::run_pending_with(
        &ctx,
        &Limits {
            max_checks: Some(4),
            concurrency: Some(2),
            ..Limits::default()
        },
        &|c, w, s, o| fake.check(c, w, s, o),
    )
    .unwrap();
    assert_eq!(summary.checks.len(), 4);
    assert_eq!(fake.max_running(), 2, "two at a time, never more");

    // One at a time.
    let fake = Fake::new().delay(Duration::from_millis(50));
    worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(fake.calls().len(), 4);
    assert_eq!(fake.max_running(), 1);
    assert_eq!(queue(&ctx).pool().unwrap().len(), 8);
}

#[test]
fn the_default_concurrency_comes_from_the_config() {
    let repo = TestRepo::new();
    repo.write_config("[act]\nconcurrency = 3\n");
    for n in 0..9 {
        let branch = format!("agent/b{n}");
        repo.branch(&branch, &[("file.txt", &branch)]);
        add(&repo, &branch);
    }
    let ctx = context(&repo);
    let fake = Fake::new()
        .delay(Duration::from_millis(50))
        .expect_parallel(3);
    worker::run_pending_with(&ctx, &Limits::default(), &|c, w, s, o| {
        fake.check(c, w, s, o)
    })
    .unwrap();
    assert_eq!(fake.max_running(), 3);
    assert_eq!(fake.calls().len(), 9);
}

#[test]
fn once_checks_one_entry_and_leaves_the_rest_queued() {
    let repo = TestRepo::new();
    for branch in ["agent/a", "agent/b", "agent/c"] {
        repo.branch(branch, &[("file.txt", branch)]);
        add(&repo, branch);
    }
    let ctx = context(&repo);
    let fake = Fake::new();
    let once = Limits {
        max_checks: Some(1),
        concurrency: None,
        ..Limits::default()
    };
    let summary =
        worker::run_pending_with(&ctx, &once, &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(summary.checks.len(), 1);
    assert_eq!(summary.checks[0].branch, "agent/a", "oldest first");
    let queue = queue(&ctx);
    assert_eq!(queue.get("agent/a").unwrap().unwrap().state, State::Green);
    assert_eq!(queue.list(Some(State::Queued)).unwrap().len(), 2);

    // Zero checks: recovery only.
    let none = Limits {
        max_checks: Some(0),
        concurrency: None,
        ..Limits::default()
    };
    let summary =
        worker::run_pending_with(&ctx, &none, &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert!(summary.checks.is_empty());
    assert_eq!(fake.calls().len(), 1);
}

#[test]
fn a_branch_that_moves_during_its_check_is_discarded_and_queued_again() {
    let repo = TestRepo::new();
    let first = repo.branch("agent/x", &[("scenario", "red"), ("file.txt", "1")]);
    // The commit the agent pushes while the check of `first` is running.
    let second = repo.branch_from("agent/next", "agent/x", &[("scenario", "green")]);
    add(&repo, "agent/x");
    let ctx = context(&repo);

    let git = git_in_hook(repo.path().to_path_buf(), repo.env());
    let moved = AtomicBool::new(false);
    let target = second.clone();
    let fake = Fake::new().hook(move |_| {
        if !moved.swap(true, Ordering::SeqCst) {
            git(&["update-ref", "refs/heads/agent/x", &target]);
        }
    });
    let summary =
        worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();

    // The red result for the old commit was thrown away; the new commit
    // was checked in the same run.
    assert_eq!(fake.commits(), [first.clone(), second.clone()]);
    assert_eq!(summary.checks.len(), 2);
    assert_eq!(summary.checks[0].commit, first);
    assert_eq!(summary.checks[0].outcome, Outcome::Discarded);
    assert_eq!(summary.checks[1].commit, second);
    assert_eq!(summary.checks[1].outcome, Outcome::Verdict(Verdict::Green));
    assert_eq!(summary.discarded(), 1);

    let queue = queue(&ctx);
    let entry = queue.get("agent/x").unwrap().unwrap();
    assert_eq!(entry.state, State::Green);
    assert_eq!(entry.commit, second);
    assert_eq!(entry.failing_job, None, "nothing of the stale red result");
    assert_eq!(entry.attempts, 1);
    let history = queue.check_history(None).unwrap();
    assert_eq!(history.len(), 1, "the discarded result was never stored");
    assert_eq!(history[0].commit, second);
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_green_result_for_a_moved_branch_never_reaches_the_pool() {
    // The dangerous direction: the old commit is green, the new one is not
    // checked yet (the worker is limited to one check).
    let repo = TestRepo::new();
    let first = repo.branch("agent/x", &[("file.txt", "1")]);
    let second = repo.branch_from("agent/next", "agent/x", &[("scenario", "red")]);
    add(&repo, "agent/x");
    let ctx = context(&repo);
    let git = git_in_hook(repo.path().to_path_buf(), repo.env());
    let target = second.clone();
    let fake = Fake::new().hook(move |_| git(&["update-ref", "refs/heads/agent/x", &target]));
    let once = Limits {
        max_checks: Some(1),
        concurrency: None,
        ..Limits::default()
    };
    let summary =
        worker::run_pending_with(&ctx, &once, &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(summary.checks[0].outcome, Outcome::Discarded);
    assert_eq!(fake.commits(), [first]);

    let queue = queue(&ctx);
    let entry = queue.get("agent/x").unwrap().unwrap();
    assert_eq!((entry.state, &entry.commit), (State::Queued, &second));
    assert_eq!(entry.verdict, None);
    assert!(queue.pool().unwrap().is_empty());
}

#[test]
fn a_branch_that_moved_before_the_claim_is_checked_at_the_new_commit_only() {
    let repo = TestRepo::new();
    repo.branch("agent/x", &[("file.txt", "1")]);
    add(&repo, "agent/x");
    // Moved after the add, nobody told the queue.
    let second = repo.branch("agent/x", &[("file.txt", "2")]);
    let ctx = context(&repo);
    let fake = Fake::new();
    worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(fake.commits(), std::slice::from_ref(&second));
    let entry = queue(&ctx).get("agent/x").unwrap().unwrap();
    assert_eq!((entry.state, entry.commit), (State::Green, second));
}

#[test]
fn removing_or_deleting_during_a_check_throws_the_result_away() {
    let repo = TestRepo::new();
    repo.branch("agent/removed", &[("file.txt", "1")]);
    repo.branch("agent/deleted", &[("file.txt", "2")]);
    repo.branch("agent/readded", &[("file.txt", "3")]);
    for branch in ["agent/removed", "agent/deleted", "agent/readded"] {
        add(&repo, branch);
    }
    let ctx = context(&repo);
    let land = {
        let bin = common::bin();
        let dir = repo.path().to_path_buf();
        let env = repo.env();
        move |args: &[&str]| {
            let status = Command::new(&bin)
                .current_dir(&dir)
                .envs(env.iter().cloned())
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run git-land");
            assert!(status.success(), "git-land {args:?} failed");
        }
    };
    let git = git_in_hook(repo.path().to_path_buf(), repo.env());
    let step = AtomicUsize::new(0);
    let fake = Fake::new().hook(move |_| match step.fetch_add(1, Ordering::SeqCst) {
        // While agent/removed is being checked: the agent withdraws it.
        0 => land(&["remove", "agent/removed"]),
        // While agent/deleted is being checked: the branch is deleted.
        1 => git(&["branch", "-D", "agent/deleted"]),
        // While agent/readded is being checked: removed and added again
        // at the same commit, which asks for a fresh check.
        2 => {
            land(&["remove", "agent/readded"]);
            land(&["add", "agent/readded"]);
        }
        _ => {}
    });
    let summary =
        worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();

    let outcomes: Vec<(&str, &Outcome)> = summary
        .checks
        .iter()
        .map(|check| (check.branch.as_str(), &check.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("agent/removed", &Outcome::Discarded),
            ("agent/deleted", &Outcome::Discarded),
            ("agent/readded", &Outcome::Discarded),
            ("agent/readded", &Outcome::Verdict(Verdict::Green)),
        ]
    );
    let queue = queue(&ctx);
    assert!(queue.get("agent/removed").unwrap().is_none());
    assert!(queue.get("agent/deleted").unwrap().is_none());
    assert_eq!(
        queue.get("agent/readded").unwrap().unwrap().state,
        State::Green
    );
    assert_eq!(queue.list(None).unwrap().len(), 1);
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_check_that_cannot_run_is_retried_and_a_panic_does_not_take_the_worker_down() {
    let repo = TestRepo::new();
    repo.branch("agent/flaky", &[("file.txt", "1")]);
    repo.branch("agent/panics", &[("scenario", "panic")]);
    repo.branch("agent/fine", &[("file.txt", "2")]);
    for branch in ["agent/flaky", "agent/panics", "agent/fine"] {
        add(&repo, branch);
    }
    let ctx = context(&repo);

    // agent/flaky: the first attempt fails, the second works.
    let failed_once = AtomicBool::new(false);
    let flaky = |c: &git_land::Context,
                 w: &std::path::Path,
                 s: &str,
                 o: &git_land::engine::CheckOptions| {
        let fake = Fake::new();
        let is_flaky = !w.join("scenario").exists()
            && std::fs::read_to_string(w.join("file.txt")).unwrap() == "1";
        if is_flaky && !failed_once.swap(true, Ordering::SeqCst) {
            return Err(git_land::Error::other("image pull failed"));
        }
        fake.check(c, w, s, o)
    };
    let summary = worker::run_pending_with(&ctx, &limits(1), &flaky).unwrap();

    let queue = queue(&ctx);
    let entry = queue.get("agent/flaky").unwrap().unwrap();
    assert_eq!(entry.state, State::Green);
    assert_eq!(entry.attempts, 2);
    assert!(summary
        .checks
        .iter()
        .any(|check| check.branch == "agent/flaky"
            && check.outcome
                == Outcome::Retry("the check could not run: image pull failed".to_string())));

    let entry = queue.get("agent/panics").unwrap().unwrap();
    assert_eq!(entry.state, State::Unknown);
    assert_eq!(
        entry.reason.as_deref(),
        Some("the check could not run: the verdict engine panicked (gave up after 3 attempts)")
    );
    assert_eq!(
        queue.get("agent/fine").unwrap().unwrap().state,
        State::Green
    );
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_commit_that_cannot_be_checked_out_ends_as_unknown() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/x", &[("file.txt", "1")]);
    add(&repo, "agent/x");
    // Occupy the state directory's `worktrees` path so no scratch
    // worktree can be created.
    let worktrees = repo.state_dir().join("worktrees");
    std::fs::remove_dir_all(&worktrees).unwrap();
    std::fs::write(&worktrees, "not a directory").unwrap();

    let ctx = context(&repo);
    let fake = Fake::new();
    let result = worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o));
    // Either the worker reports the broken state directory, or the entry
    // ends as unknown; what must not happen is a verdict or a stuck entry.
    assert!(fake.calls().is_empty());
    std::fs::remove_file(&worktrees).unwrap();
    let entry = queue(&ctx).get("agent/x").unwrap().unwrap();
    assert_eq!(entry.commit, sha);
    match result {
        Ok(_) => {
            assert_eq!(entry.state, State::Unknown);
            assert!(
                entry
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("scratch worktree"),
                "{:?}",
                entry.reason
            );
        }
        Err(_) => assert_eq!(entry.state, State::Queued),
    }
}

#[test]
fn add_and_status_are_not_blocked_while_a_check_runs() {
    let repo = TestRepo::new();
    repo.branch("agent/slow", &[("file.txt", "1")]);
    repo.branch("agent/other", &[("file.txt", "2")]);
    add(&repo, "agent/slow");
    let ctx = context(&repo);

    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let started_tx = std::sync::Mutex::new(started_tx);
    let release_rx = std::sync::Mutex::new(release_rx);
    let fake = Fake::new().hook(move |call| {
        if call.scenario == "green" && call.workdir.join("file.txt").exists() {
            let first = std::fs::read_to_string(call.workdir.join("file.txt")).unwrap() == "1";
            if first {
                started_tx.lock().unwrap().send(()).unwrap();
                // Held until the test has run its commands (or gives up).
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(60));
            }
        }
    });

    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o))
        });
        started_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the check to start");

        // The check is running and holds no lock.
        let begun = Instant::now();
        let status = repo.land(&["status"]);
        status.assert_success();
        assert!(
            status
                .stdout
                .lines()
                .any(|line| line.starts_with("agent/slow") && line.contains("checking")),
            "{}",
            status.stdout
        );
        repo.land(&["add", "agent/other"]).assert_success();
        let detail = repo.land(&["status", "agent/slow", "--json"]);
        detail.assert_success();
        assert!(
            begun.elapsed() < Duration::from_secs(20),
            "add and status waited for the running check"
        );
        let detail: serde_json::Value = serde_json::from_str(&detail.stdout).unwrap();
        assert_eq!(detail["state"], "checking");
        // Exactly one scratch worktree exists while the check runs.
        assert_eq!(scratch_dirs(&repo).len(), 1);

        release_tx.send(()).unwrap();
        let summary = worker.join().unwrap().unwrap();
        // The branch added meanwhile was picked up by the same run.
        assert_eq!(summary.checks.len(), 2);
    });
    let queue = queue(&ctx);
    assert_eq!(queue.pool().unwrap().len(), 2);
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn two_workers_in_one_process_never_check_an_entry_twice() {
    let repo = TestRepo::new();
    let mut commits = Vec::new();
    for n in 0..12 {
        let branch = format!("agent/b{n:02}");
        commits.push(repo.branch(&branch, &[("file.txt", &branch)]));
        add(&repo, &branch);
    }
    let ctx = context(&repo);
    let fake = Fake::new().delay(Duration::from_millis(30));
    std::thread::scope(|scope| {
        let runs: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o))
                })
            })
            .collect();
        for run in runs {
            run.join().unwrap().unwrap();
        }
    });
    let mut checked = fake.commits();
    checked.sort();
    commits.sort();
    assert_eq!(checked, commits, "every commit checked exactly once");
    assert_eq!(queue(&ctx).pool().unwrap().len(), 12);
    assert!(scratch_dirs(&repo).is_empty());
}

// ---- several processes, and killing one ---------------------------------------
//
// The tests below start this test binary again as a child process that
// runs `child_worker_process` and nothing else. That gives real worker
// processes (own pid, own liveness lock, killable) without needing the
// verdict engine.

const CHILD_REPO: &str = "LAND_TEST_CHILD_REPO";
const CHILD_MODE: &str = "LAND_TEST_CHILD_MODE";
const CHILD_DIR: &str = "LAND_TEST_CHILD_DIR";

/// Not a test of its own: the body of the child processes. Does nothing
/// unless started by `spawn_child`.
#[test]
fn child_worker_process() {
    let Some(repo_dir) = std::env::var_os(CHILD_REPO) else {
        return;
    };
    let mode = std::env::var(CHILD_MODE).unwrap();
    let dir = PathBuf::from(std::env::var_os(CHILD_DIR).unwrap());
    let ctx = context_in(std::path::Path::new(&repo_dir));
    let pid = std::process::id();
    let fake = Fake::new().hook(move |call| match mode.as_str() {
        // Announce the check, then never finish: the parent kills us.
        "hang" => {
            std::fs::write(
                dir.join(format!("started-{}", call.commit)),
                pid.to_string(),
            )
            .unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        // One file per check, named after worker and commit.
        "log" => {
            std::fs::write(dir.join(format!("{}-{pid}", call.commit)), "").unwrap();
            std::thread::sleep(Duration::from_millis(40));
        }
        other => panic!("unknown child mode {other}"),
    });
    worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
}

/// A child worker that is killed when the test ends, however it ends.
struct ChildWorker(std::process::Child);

impl ChildWorker {
    fn id(&self) -> u32 {
        self.0.id()
    }

    /// `kill -9` and reap.
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }

    fn wait_success(&mut self) {
        assert!(self.0.wait().unwrap().success(), "a child worker failed");
    }
}

impl Drop for ChildWorker {
    fn drop(&mut self) {
        self.kill();
    }
}

fn spawn_child(repo: &TestRepo, mode: &str, dir: &std::path::Path) -> ChildWorker {
    std::fs::create_dir_all(dir).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["child_worker_process", "--exact", "--test-threads=1"])
        .env(CHILD_REPO, repo.path())
        .env(CHILD_MODE, mode)
        .env(CHILD_DIR, dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the child worker");
    ChildWorker(child)
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let begun = Instant::now();
    while !condition() {
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

#[test]
fn two_worker_processes_never_check_an_entry_twice() {
    let repo = TestRepo::new();
    let mut commits = Vec::new();
    for n in 0..16 {
        let branch = format!("agent/b{n:02}");
        commits.push(repo.branch(&branch, &[("file.txt", &branch)]));
        add(&repo, &branch);
    }
    let dir = repo.root().join("child log");
    let children: Vec<_> = (0..3).map(|_| spawn_child(&repo, "log", &dir)).collect();
    let mut children = children;
    let pids: Vec<u32> = children.iter().map(ChildWorker::id).collect();
    for child in &mut children {
        child.wait_success();
    }

    // One log file per (commit, worker): each commit exactly once.
    let logged = files_in(&dir);
    let mut checked: Vec<&str> = logged
        .iter()
        .map(|name| name.split_once('-').unwrap().0)
        .collect();
    checked.sort_unstable();
    commits.sort();
    assert_eq!(checked, commits, "every commit checked exactly once");
    // The work really was shared between processes.
    let workers: std::collections::HashSet<&str> = logged
        .iter()
        .map(|name| name.split_once('-').unwrap().1)
        .collect();
    assert!(
        workers.len() >= 2,
        "expected at least two of the workers {pids:?} to check something: {workers:?}"
    );

    let ctx = context(&repo);
    let queue = queue(&ctx);
    assert_eq!(queue.pool().unwrap().len(), 16);
    assert_eq!(queue.check_history(None).unwrap().len(), 16);
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_killed_worker_is_cleaned_up_by_the_next_start() {
    let repo = TestRepo::new();
    let a = repo.branch("agent/a", &[("file.txt", "a")]);
    let b = repo.branch("agent/b", &[("file.txt", "b")]);
    repo.branch("agent/c", &[("file.txt", "c")]);
    for branch in ["agent/a", "agent/b", "agent/c"] {
        add(&repo, branch);
    }
    let fingerprint = repo_fingerprint(&repo);
    let dir = repo.root().join("child marks");
    let mut child = spawn_child(&repo, "hang", &dir);
    // Concurrency 2: wait until both checks are running, then kill -9.
    wait_for("two checks to start", || files_in(&dir).len() == 2);
    child.kill();

    // What the dead worker left: two entries in `checking`, two scratch
    // worktrees, its lock file.
    let ctx = context(&repo);
    let queue = queue(&ctx);
    let stuck = queue.list(Some(State::Checking)).unwrap();
    assert_eq!(stuck.len(), 2);
    let mut stuck_commits: Vec<&str> = stuck.iter().map(|entry| entry.commit.as_str()).collect();
    stuck_commits.sort_unstable();
    let mut expected = [a.as_str(), b.as_str()];
    expected.sort_unstable();
    assert_eq!(stuck_commits, expected);
    let token = stuck[0].worker_token.clone().unwrap();
    assert_eq!(stuck[0].worker_pid, Some(child.id()));
    assert_eq!(scratch_dirs(&repo).len(), 2);
    assert!(!git_land::worktree::is_alive(&ctx.state(), &token));

    // `status` still works and shows them as checking; it does not guess.
    let status = repo.land(&["status"]);
    status.assert_success();
    assert_eq!(
        status.stdout.matches("checking").count(),
        2,
        "{}",
        status.stdout
    );

    // The next start: recover, then check everything.
    let fake = Fake::new();
    let summary =
        worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    let mut requeued = summary.recovery.requeued.clone();
    requeued.sort();
    assert_eq!(requeued, ["agent/a", "agent/b"]);
    assert_eq!(summary.recovery.removed_worktrees.len(), 2);
    assert!(summary.recovery.gave_up.is_empty());
    assert_eq!(summary.count(Verdict::Green), 3);
    assert_eq!(fake.calls().len(), 3);

    for branch in ["agent/a", "agent/b", "agent/c"] {
        let entry = queue.get(branch).unwrap().unwrap();
        assert_eq!(entry.state, State::Green, "{branch}");
        assert_eq!(entry.worker_token, None);
    }
    // The interrupted attempt is counted.
    assert_eq!(queue.get("agent/a").unwrap().unwrap().attempts, 2);
    assert_eq!(queue.get("agent/c").unwrap().unwrap().attempts, 1);
    assert!(scratch_dirs(&repo).is_empty());
    assert_eq!(repo_fingerprint(&repo), fingerprint);
    let workers = files_in(&repo.state_dir().join("workers"));
    assert!(
        !workers.iter().any(|name| name.starts_with(&token)),
        "the dead worker's lock file is gone: {workers:?}"
    );
}

#[test]
fn a_live_worker_is_left_alone_by_another_start() {
    let repo = TestRepo::new();
    repo.branch("agent/a", &[("file.txt", "a")]);
    add(&repo, "agent/a");
    let dir = repo.root().join("child marks");
    let mut child = spawn_child(&repo, "hang", &dir);
    wait_for("the check to start", || files_in(&dir).len() == 1);

    // Another worker starts while the first is busy: nothing to recover,
    // nothing to check, the scratch worktree of the live worker stays.
    let ctx = context(&repo);
    let fake = Fake::new();
    let summary =
        worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert!(summary.recovery.is_empty(), "{:?}", summary.recovery);
    assert!(summary.checks.is_empty());
    assert!(fake.calls().is_empty());
    let queue = queue(&ctx);
    assert_eq!(
        queue.get("agent/a").unwrap().unwrap().state,
        State::Checking
    );
    assert_eq!(scratch_dirs(&repo).len(), 1);

    // The binary agrees (`work --max 0` is recovery only).
    let run = repo.land(&["work", "--max", "0"]);
    run.assert_success();
    assert_eq!(run.stdout, "nothing queued\n");
    assert_eq!(scratch_dirs(&repo).len(), 1);

    child.kill();
    let run = repo.land(&["work", "--max", "0"]);
    run.assert_success();
    assert!(
        run.stdout
            .contains("recovered agent/a: its check was interrupted, queued again")
            && run.stdout.contains("removed leftover scratch worktree"),
        "{}",
        run.stdout
    );
    assert_eq!(queue.get("agent/a").unwrap().unwrap().state, State::Queued);
    assert!(scratch_dirs(&repo).is_empty());
}
