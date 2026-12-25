//! The background runner (`git land run`) up to the point where GitHub
//! comes in: pickup and the settle time, checks, the triggers on a timer,
//! the single instance, shutdown, and what other commands see while it
//! runs. Stand-in for `act`, throwaway repositories, a clock file.
//!
//! The handoff side is in `daemon_handoff.rs`, kill and restart in
//! `daemon_kill.rs`.

mod common;
mod daemon_support;
mod handoff_support;

use std::time::Duration;

use common::BASE_TIME;
use daemon_support::{pid_alive, Rig, Settings, RED};
use git_land::batch::BatchState;
use git_land::queue::State;
use serde_json::Value;

/// Triggers off: checks happen, no batch is closed.
fn no_triggers() -> Settings {
    Settings {
        max_commits: 0,
        ..Settings::default()
    }
}

#[test]
fn a_commit_on_a_watched_branch_is_picked_up_and_checked() {
    let rig = Rig::new(&no_triggers());
    let a = rig.branch("agent/a", None);
    let red = rig.branch("agent/red", Some(RED));
    // Not watched, the target, an integration branch: never picked up.
    rig.branch("feature/x", None);
    rig.branch("land/batch-99", None);

    rig.run_iterations(1);

    let entry = rig.entry("agent/a").expect("agent/a was picked up");
    assert_eq!(
        (entry.state, entry.commit.as_str()),
        (State::Green, a.as_str())
    );
    let entry = rig.entry("agent/red").expect("agent/red was picked up");
    assert_eq!(
        (entry.state, entry.commit.as_str()),
        (State::Red, red.as_str())
    );
    assert_eq!(rig.entries().len(), 2, "{}", rig.dump());
    assert_eq!(rig.act_runs().len(), 2);

    // One log file, one line per event.
    let log = rig.log();
    assert_eq!(rig.log_events("start").len(), 1, "{log}");
    assert_eq!(rig.log_events("pickup").len(), 2, "{log}");
    assert!(
        log.contains(" pickup branch=agent/a commit=") && log.contains(" how=added"),
        "{log}"
    );
    assert!(
        log.contains(" entry branch=agent/a ") && log.contains(" state=green "),
        "{log}"
    );
    assert!(
        log.contains(" entry branch=agent/red ") && log.contains(" state=red "),
        "{log}"
    );
    assert!(
        log.contains(" stop reason=\"iteration limit\" iterations=1"),
        "{log}"
    );
    for line in log.lines() {
        assert!(line.starts_with("2026-01-01T00:00:00Z "), "{line}");
    }

    // Handled at this commit: nothing is added or checked again.
    rig.run_iterations(3);
    assert_eq!(rig.act_runs().len(), 2, "{}", rig.dump());
    assert_eq!(rig.log_events("pickup").len(), 2);
    assert!(rig.scratch_dirs().is_empty());
}

#[test]
fn a_branch_that_holds_nothing_new_is_not_picked_up() {
    let rig = Rig::new(&no_triggers());
    // Created from develop, no commit of its own yet.
    rig.repo.git(&["branch", "agent/fresh", "develop"]);
    rig.run_iterations(2);
    assert!(rig.entries().is_empty(), "{}", rig.dump());
    assert!(rig.act_runs().is_empty());

    // Its first commit is picked up.
    let sha = rig.commit_on("agent/fresh", "work");
    rig.run_iterations(1);
    assert_eq!(rig.entry("agent/fresh").unwrap().commit, sha);
    assert_eq!(rig.state_of("agent/fresh"), Some(State::Green));
}

#[test]
fn settle_time_a_branch_that_keeps_moving_is_not_picked_up() {
    let rig = Rig::new(&Settings {
        settle_seconds: 30,
        ..no_triggers()
    });
    rig.branch("agent/busy", None);

    // Seen for the first time: the wait starts.
    rig.run_iterations(1);
    assert!(rig.entries().is_empty(), "{}", rig.dump());

    // It keeps moving, each time before the 30 seconds are over.
    for round in 1..=4 {
        rig.advance(20);
        rig.commit_on("agent/busy", &format!("round {round}"));
        rig.run_iterations(1);
        assert!(rig.entries().is_empty(), "round {round}\n{}", rig.dump());
    }
    // Quiet, but not yet for long enough (29 s since the last move was seen).
    rig.advance(29);
    rig.run_iterations(1);
    assert!(rig.entries().is_empty(), "{}", rig.dump());
    assert!(rig.act_runs().is_empty());

    // Quiet for 30 s: picked up at the last commit. The memory of when it
    // was first seen survived six separate runner processes.
    rig.advance(1);
    rig.run_iterations(1);
    let entry = rig.entry("agent/busy").expect("picked up once quiet");
    assert_eq!(entry.commit, rig.repo.sha("agent/busy"));
    assert_eq!(entry.state, State::Green);
    assert_eq!(rig.act_runs().len(), 1);
}

#[test]
fn settle_time_zero_picks_up_at_once_and_a_settings_edit_applies_without_restart() {
    let settings = Settings {
        settle_seconds: 3600,
        ..no_triggers()
    };
    let rig = Rig::new(&settings);
    rig.branch("agent/a", None);
    let mut runner = rig.spawn();
    rig.wait_for("the runner to see the branch", || {
        std::fs::read_to_string(rig.repo.state_dir().join("runner-seen.json"))
            .is_ok_and(|text| text.contains("agent/a"))
    });
    assert!(rig.entries().is_empty());

    // Edit the settings while it runs.
    rig.configure(&Settings {
        settle_seconds: 0,
        ..settings
    });
    rig.wait_for("the pickup after the settings edit", || {
        rig.state_of("agent/a") == Some(State::Green)
    });

    // A broken config is logged and the last good one stays in use.
    rig.repo.write_config("this is not toml = = =\n");
    rig.wait_for("the config error in the log", || {
        rig.log().contains(" error stage=config ")
    });
    rig.branch("agent/b", None);
    rig.wait_for("work to go on with the last good settings", || {
        rig.state_of("agent/b") == Some(State::Green)
    });
    std::fs::remove_file(rig.repo.path().join(".git-land.toml")).unwrap();
    rig.wait_for("the recovery in the log", || {
        rig.log().contains(" recovered stage=config ")
    });
    // Hundreds of iterations saw the broken file; the log has the error
    // at its 1st, 2nd, 4th, 8th ... occurrence, not at every one.
    let errors = rig.log_events("error");
    assert!(
        // `config-file`: the file is gone, its last settings stay in use.
        errors
            .iter()
            .all(|line| line.contains(" stage=config ") || line.contains(" stage=config-file ")),
        "{}",
        rig.log()
    );
    assert!(errors.len() <= 16, "{}", rig.log());
    assert!(errors[0].contains(" count=1 "), "{}", errors[0]);
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
}

#[test]
fn a_moved_branch_is_checked_again_and_a_deleted_one_leaves_the_queue() {
    let rig = Rig::new(&no_triggers());
    rig.branch("agent/a", Some(RED));
    rig.branch("agent/gone", None);
    rig.run_iterations(1);
    assert_eq!(rig.state_of("agent/a"), Some(State::Red));
    assert_eq!(rig.state_of("agent/gone"), Some(State::Green));

    // The agent fixes its branch; the other one is deleted.
    let fixed = rig.repo.branch_from(
        "agent/a",
        "develop",
        &[(".act-scenario.json", "\"auto-pass\"")],
    );
    rig.repo.git(&["branch", "-D", "agent/gone"]);
    rig.run_iterations(1);
    let entry = rig.entry("agent/a").unwrap();
    assert_eq!((entry.state, entry.commit), (State::Green, fixed));
    assert_eq!(rig.entry("agent/gone"), None, "{}", rig.dump());
    let log = rig.log();
    assert!(
        log.contains(" entry branch=agent/gone ") && log.contains(" state=removed "),
        "{log}"
    );
}

#[test]
fn the_time_trigger_fires_with_no_activity() {
    let rig = Rig::new(&Settings {
        max_commits: 0,
        max_age_hours: 2,
        // The handoff is not the subject here.
        watch: vec!["agent/*".to_string()],
        ..Settings::default()
    });
    rig.branch("agent/a", None);
    rig.branch("agent/b", None);
    let mut runner = rig.spawn();
    // Green in the queue and in the log: the log is written by the
    // runner's next look at the queue, so it can lag behind the state.
    let logged_green = |branch: &str| {
        rig.log_events("entry").iter().any(|line| {
            line.contains(&format!(" branch={branch} ")) && line.contains(" state=green ")
        })
    };
    rig.wait_for("both branches to be green, and logged as green", || {
        rig.state_of("agent/a") == Some(State::Green)
            && rig.state_of("agent/b") == Some(State::Green)
            && logged_green("agent/a")
            && logged_green("agent/b")
    });

    // Time passes below the threshold: nothing happens, however many
    // iterations go by. Every entry line so far is the way to green, and
    // nothing comes after it.
    rig.advance(2 * 3600 - 1);
    let before = rig.log_events("entry");
    std::thread::sleep(Duration::from_millis(400));
    assert!(rig.batches().is_empty(), "{}", rig.dump());
    assert!(rig.log_events("batch").is_empty(), "{}", rig.log());
    let after = rig.log_events("entry");
    assert_eq!(after, before, "{}", rig.log());
    assert!(
        after.iter().all(|line| {
            [" state=queued ", " state=checking ", " state=green "]
                .iter()
                .any(|state| line.contains(state))
        }),
        "{}",
        rig.log()
    );

    // One more second and the trigger fires by itself: no add, no commit,
    // no command.
    rig.advance(1);
    rig.wait_for("the batch closed by the time trigger", || {
        rig.batches()
            .iter()
            .any(|batch| batch.trigger.kind.as_str() == "time")
    });
    rig.wait_for("the batch to leave assembly", || {
        rig.batches()
            .iter()
            .all(|batch| batch.state != BatchState::Assembling)
    });
    let batches = rig.batches();
    assert_eq!(batches.len(), 1, "{}", rig.dump());
    assert!(
        rig.log().contains(" batch id=1 ") && rig.log().contains(" trigger=time "),
        "{}",
        rig.log()
    );
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
}

#[test]
fn a_second_runner_refuses_to_start() {
    let rig = Rig::new(&no_triggers());
    let mut first = rig.spawn();
    rig.wait_for("the first runner to be up", || {
        !rig.log_events("start").is_empty()
    });

    let second = rig.land(&["run", "--once"]);
    second.assert_status(4);
    assert!(
        second.stderr.contains("a runner is already running")
            && second.stderr.contains(&format!("pid {}", first.pid())),
        "{}",
        second.stderr
    );
    assert_eq!(
        second.stderr.trim_end().lines().count(),
        1,
        "{}",
        second.stderr
    );
    // The loser wrote nothing into the log and did not disturb the winner.
    assert_eq!(rig.log_events("start").len(), 1);
    assert!(first.alive());

    // The library's view of it, for `status`.
    let status = git_land::daemon::runner_status(&rig.ctx())
        .unwrap()
        .expect("a live runner");
    assert_eq!(status.pid, first.pid());
    assert_eq!(status.since, BASE_TIME);
    assert_eq!(status.log_path, rig.log_path());

    // The lock dies with the process, however it dies.
    first.kill9();
    assert_eq!(git_land::daemon::runner_status(&rig.ctx()).unwrap(), None);
    rig.run_iterations(1);
    assert_eq!(git_land::daemon::runner_status(&rig.ctx()).unwrap(), None);
}

#[test]
fn sigterm_while_idle_exits_zero_quickly() {
    let rig = Rig::new(&no_triggers());
    let mut runner = rig.spawn();
    rig.wait_for("the runner to be up", || {
        !rig.log_events("start").is_empty()
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    let log = rig.log();
    assert!(log.contains(" stopping signal=SIGTERM"), "{log}");
    assert!(
        log.contains(" stop reason=SIGTERM act_stopped=0 requeued=0"),
        "{log}"
    );
    assert_eq!(git_land::daemon::runner_status(&rig.ctx()).unwrap(), None);
}

#[test]
fn sigterm_mid_check_stops_act_requeues_the_entry_and_leaves_nothing_behind() {
    let rig = Rig::new(&no_triggers());
    let sha = rig.branch("agent/slow", None);
    let mut runner = rig.spawn_env(&[("ACT_STANDIN_SLEEP", "300")]);
    rig.wait_for("the check to be running", || {
        rig.state_of("agent/slow") == Some(State::Checking) && !rig.live_act_pids().is_empty()
    });
    let act = rig.live_act_pids();
    assert_eq!(act.len(), 1);
    assert_eq!(rig.scratch_dirs().len(), 1);

    let (code, took) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    // Bounded: far below the stand-in's 300 s.
    assert!(took < Duration::from_secs(120), "shutdown took {took:?}");

    // No stand-in process, no scratch directory, and the entry is back in
    // line with no attempt used up and no verdict invented.
    assert!(!pid_alive(act[0]), "act is still running");
    assert!(rig.scratch_dirs().is_empty(), "{:?}", rig.scratch_dirs());
    let entry = rig.entry("agent/slow").unwrap();
    assert_eq!(entry.state, State::Queued, "{}", rig.dump());
    assert_eq!(entry.attempts, 0);
    assert_eq!(entry.verdict, None);
    let log = rig.log();
    assert!(log.contains(" requeue branch=agent/slow "), "{log}");
    assert!(
        log.contains(" stop reason=SIGTERM act_stopped=1 requeued=1"),
        "{log}"
    );

    // The next start checks it for real.
    rig.run_iterations(1);
    let entry = rig.entry("agent/slow").unwrap();
    assert_eq!((entry.state, entry.commit), (State::Green, sha));
    assert_eq!(entry.attempts, 1);
}

#[test]
fn status_and_add_work_while_the_runner_is_mid_check() {
    let rig = Rig::new(&Settings {
        concurrency: 1,
        ..no_triggers()
    });
    rig.branch("agent/slow", None);
    // Not watched: only `git land add` can queue it.
    let manual = rig.branch("feature/manual", None);
    let mut runner = rig.spawn_env(&[("ACT_STANDIN_SLEEP", "300")]);
    rig.wait_for("the check to be running", || {
        rig.state_of("agent/slow") == Some(State::Checking) && !rig.live_act_pids().is_empty()
    });

    let begun = std::time::Instant::now();
    let status = rig.land(&["status", "--json"]);
    status.assert_success();
    let json: Value = serde_json::from_str(&status.stdout).unwrap();
    let states: Vec<(&str, &str)> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["branch"].as_str().unwrap(),
                entry["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(states, vec![("agent/slow", "checking")]);

    let add = rig.land(&["add", "feature/manual"]);
    add.assert_success();
    assert!(
        add.stdout.contains("queued feature/manual"),
        "{}",
        add.stdout
    );
    rig.land(&["status"]).assert_success();
    // None of the three waited for the check (the state lock's own
    // timeout is 30 s; a blocked command would have hit it).
    assert!(
        begun.elapsed() < Duration::from_secs(25),
        "{:?}",
        begun.elapsed()
    );
    let entry = rig.entry("feature/manual").unwrap();
    assert_eq!((entry.state, entry.commit), (State::Queued, manual));
    // The check is still the same one.
    assert_eq!(rig.live_act_pids().len(), 1);
    assert_eq!(rig.state_of("agent/slow"), Some(State::Checking));

    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    assert!(rig.live_act_pids().is_empty());
}

#[test]
fn the_log_is_rotated_by_size() {
    let rig = Rig::new(&no_triggers());
    for n in 0..6 {
        rig.branch(&format!("agent/n{n}"), None);
    }
    rig.run_iterations_env(1, &[("GIT_LAND_RUNNER_LOG_MAX_BYTES", "600")]);
    let current = rig.log();
    let rotated =
        std::fs::read_to_string(rig.log_path().with_file_name("runner.log.1")).expect("rotated");
    assert!(current.len() <= 600 && rotated.len() <= 600);
    assert!(
        current
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .contains(" stop "),
        "{current}"
    );
    let logs: Vec<String> = std::fs::read_dir(rig.repo.state_dir().join("logs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("runner"))
        .collect();
    assert_eq!(logs.len(), 2, "{logs:?}");
}

#[test]
fn a_removed_branch_stays_out_until_it_moves_or_is_added_by_hand() {
    let rig = Rig::new(&no_triggers());
    let first = rig.branch("agent/a", None);
    rig.branch("agent/b", None);
    rig.run_iterations(1).assert_success();
    assert_eq!(rig.state_of("agent/a"), Some(State::Green));
    assert_eq!(rig.state_of("agent/b"), Some(State::Green));

    // Taken out by hand: the runner leaves it out, now and after a
    // restart, however often it looks.
    rig.land(&["remove", "agent/a"]).assert_success();
    rig.land(&["remove", "agent/b"]).assert_success();
    rig.run_iterations(3).assert_success();
    rig.run_iterations(2).assert_success();
    assert_eq!(rig.entry("agent/a"), None, "{}", rig.log());
    assert_eq!(rig.entry("agent/b"), None, "{}", rig.log());
    let pickups = |branch: &str| {
        rig.log_events("pickup")
            .iter()
            .filter(|line| line.contains(&format!(" branch={branch} ")))
            .count()
    };
    assert_eq!(pickups("agent/a"), 1, "{}", rig.log());

    // It moves: picked up again, at the new commit.
    let second = rig.commit_on("agent/a", "more\n");
    assert_ne!(first, second);
    rig.run_iterations(1).assert_success();
    let entry = rig.entry("agent/a").expect("picked up after it moved");
    assert_eq!(entry.commit, second);
    assert_eq!(pickups("agent/a"), 2, "{}", rig.log());

    // An explicit add at the commit it was removed at brings it back,
    // and the runner checks it like any other.
    rig.land(&["add", "agent/b"]).assert_success();
    rig.run_iterations(2).assert_success();
    assert_eq!(rig.state_of("agent/b"), Some(State::Green), "{}", rig.log());
    assert_eq!(pickups("agent/b"), 1, "{}", rig.log());
    // The dismissals are spent: nothing is remembered any more.
    let left = std::fs::read_to_string(rig.repo.state_dir().join("runner-dismissed.json"))
        .unwrap_or_default();
    assert!(!left.contains("agent/"), "{left}");
}

#[test]
fn a_check_that_waits_for_the_machine_lock_is_named_in_the_log() {
    let rig = Rig::new(&Settings {
        machine_lock: true,
        ..no_triggers()
    });
    // Held from outside, like the leftover act of a git-land that was
    // killed in another repository.
    let lock_path = rig.repo.root().join("machine act.lock");
    let held = std::fs::File::create(&lock_path).unwrap();
    held.lock().unwrap();
    let lock_env = lock_path.to_string_lossy().into_owned();
    let env = [
        ("GIT_LAND_MACHINE_LOCK", lock_env.as_str()),
        ("GIT_LAND_CHECK_STALL_SECONDS", "1"),
    ];
    rig.branch("agent/a", None);
    let mut runner = rig.spawn_env(&env);
    rig.wait_for("the waiting line in the log", || {
        rig.log().contains(" waiting stage=check ")
    });
    let line = rig
        .log_events("waiting")
        .into_iter()
        .find(|line| line.contains(" stage=check "))
        .unwrap();
    assert!(line.contains(" for=agent/a "), "{line}");
    assert!(line.contains("no act process"), "{line}");
    assert!(line.contains("machine act.lock"), "{line}");
    assert_eq!(rig.state_of("agent/a"), Some(State::Checking));
    assert!(rig.act_runs().is_empty());

    // The lock is given up: the check runs.
    held.unlock().unwrap();
    rig.wait_for("the check to finish", || {
        rig.state_of("agent/a") == Some(State::Green)
    });
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    // Said at 1 s, 2 s, 4 s ...: a few lines, not one per tick.
    assert!(rig.log_events("waiting").len() <= 8, "{}", rig.log());
}
