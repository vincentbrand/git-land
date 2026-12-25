//! Old check logs are deleted; the ones somebody is pointed to stay.

mod common;
mod worker_support;

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use common::TestRepo;
use git_land::engine::Verdict;
use git_land::queue::WorkerId;
use git_land::state::logs::{prune, prune_daily, KEEP_BYTES};
use worker_support::{context, queue, result};

const DAY: u64 = 24 * 3600;

#[test]
fn old_logs_go_and_the_ones_the_queue_points_to_stay() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/a", &[("a.txt", "a\n")]);
    let ctx = context(&repo);
    let queue = queue(&ctx);
    let logs = ctx.state().logs_dir();
    let write = |name: &str, days: u64, bytes: usize| -> PathBuf {
        let path = logs.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(days * DAY))
            .unwrap();
        path
    };
    let old = write("check-old.log", 15, 10);
    let young = write("check-young.log", 13, 10);
    let needed = write("check-needed.log", 400, 10);
    let killed = write("check-killed.stdout.tmp", 2, 10);
    let running = write("check-running.stdout.tmp", 0, 10);
    let runner = write("runner.log", 400, 10);

    queue.add("agent/a", &sha).unwrap();
    let worker = WorkerId {
        token: "1-test-0".to_string(),
        pid: 1,
    };
    let claim = queue.next_queued(&worker).unwrap().unwrap();
    let mut red = result(&sha, "tree", Verdict::Red);
    red.log_path = needed.clone();
    queue
        .record_verdict(&claim, &red)
        .unwrap()
        .require()
        .unwrap();

    assert_eq!(prune(&ctx, queue.conn(), KEEP_BYTES).unwrap(), 2);
    assert!(!old.exists() && !killed.exists());
    for kept in [&young, &needed, &running, &runner] {
        assert!(kept.exists(), "{}", kept.display());
    }

    // By size: the oldest go first, today's stay.
    let today = write("check-today.log", 0, 1000);
    let week = write("check-week.log", 7, 1000);
    prune(&ctx, queue.conn(), 1500).unwrap();
    assert!(today.exists() && needed.exists());
    assert!(!week.exists());
}

#[test]
fn a_worker_prunes_once_a_day() {
    let repo = TestRepo::new();
    let ctx = context(&repo);
    let queue = queue(&ctx);
    prune_daily(&ctx, queue.conn()).unwrap();
    let old = ctx.state().logs_dir().join("check-old.log");
    std::fs::write(&old, "x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(15 * DAY))
        .unwrap();
    assert_eq!(prune_daily(&ctx, queue.conn()).unwrap(), 0);
    let tomorrow = git_land::Context {
        clock: git_land::clock::Clock::fixed(ctx.clock.now() + DAY as i64),
        ..ctx.clone()
    };
    git_land::worker::run_pending_with(&tomorrow, &Default::default(), &|_, _, _, _| {
        unreachable!("nothing is queued")
    })
    .unwrap();
    assert!(!old.exists());
}
