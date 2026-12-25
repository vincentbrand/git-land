//! What the background runner does when something around it goes away or
//! misbehaves: it is stopped while it creates a checkout, an old branch is
//! checked out, its worktree is removed, the network hangs, Docker is
//! down, a branch keeps moving, GitHub refuses requests.

mod common;
mod daemon_support;
mod handoff_support;

use std::path::PathBuf;

use common::write_script;
use daemon_support::{Rig, Settings};
use git_land::queue::State;
use serde_json::json;

/// Long enough that no batch closes by itself.
fn no_triggers() -> Settings {
    Settings {
        max_commits: 0,
        ..Settings::default()
    }
}

/// `PATH` with `dir` in front.
fn path_with(dir: &std::path::Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// Run a new script once: macOS assesses every new executable file on its
/// first run, and under load that takes longer than what is tested here.
fn warm_up(script: &std::path::Path) {
    let _ = std::process::Command::new(script)
        .arg("--version")
        .output()
        .unwrap();
}

/// Everything in the user's repository that a lost git command would hit.
fn user_repository(rig: &Rig) -> String {
    format!(
        "{}\n{}",
        rig.repo
            .git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        std::fs::read_to_string(rig.repo.common_dir().join("config")).unwrap()
    )
}

/// The dangerous moment, forced: the runner is stopped while a thread is
/// between two git commands in a new scratch checkout, and that command
/// starts when the checkout's `.git` is already deleted. (It takes no
/// notice of SIGTERM, like a process that has not got to it yet.)
#[test]
fn stopping_the_runner_while_it_creates_a_checkout_leaves_the_users_repository_alone() {
    let rig = Rig::new(&no_triggers());
    // Enough files that deleting the checkout takes a moment after its
    // `.git` is gone.
    let names: Vec<String> = (0..6)
        .flat_map(|dir| (0..150).map(move |file| format!("dir{dir}/file{file}")))
        .collect();
    let files: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "x\n")).collect();
    rig.repo.write_files(rig.repo.path(), &files);
    rig.repo.git(&["add", "-A"]);
    rig.repo.git(&["commit", "--quiet", "-m", "many files"]);
    for n in 0..10 {
        rig.repo.git(&["branch", &format!("keep/{n}")]);
    }
    rig.branch("agent/a", None);

    let reached = rig.repo.root().join("reached");
    let git = common::find_on_path("git").unwrap();
    let shim = rig.repo.root().join("shim");
    write_script(
        &shim,
        "git",
        &format!(
            "case \"$PWD/$*\" in */land/worktrees/w-*refs/*)\n\
             trap '' TERM\n\
             : > '{reached}'\n\
             n=0; while [ -e .git/HEAD ] && [ $n -lt 1000 ]; do sleep 0.01; n=$((n+1)); done;; esac\n\
             exec '{git}' \"$@\"",
            reached = reached.display(),
            git = git.display()
        ),
    );
    warm_up(&shim.join("git"));
    let before = user_repository(&rig);
    let path = path_with(&shim);
    let mut runner = rig.spawn_env(&[("PATH", path.as_str())]);
    rig.wait_for("a git command in a scratch checkout", || reached.exists());
    let (code, _) = runner.terminate();
    assert_eq!(code, 0, "{}", runner.stderr());
    // What the runner left running gets its chance to do damage.
    std::thread::sleep(std::time::Duration::from_secs(12));
    assert_eq!(user_repository(&rig), before);

    // Nothing is lost: the next start checks the branch and cleans up.
    rig.run_iterations(1);
    assert_eq!(
        rig.state_of("agent/a"),
        Some(State::Green),
        "{}",
        rig.dump()
    );
    assert!(rig.scratch_dirs().is_empty(), "{:?}", rig.scratch_dirs());
}

#[test]
fn an_old_branch_in_the_checkout_does_not_reset_the_settings() {
    let rig = Rig::new(&no_triggers());
    rig.repo.git(&["branch", "old"]);
    // The committed file says what is watched, the local one does not.
    let local = rig.repo.state_dir().join("config.local.toml");
    let text = std::fs::read_to_string(&local).unwrap();
    std::fs::write(&local, text.replace("branches = [\"agent/*\"]\n", "")).unwrap();
    rig.repo.commit_file(
        rig.repo.path(),
        ".git-land.toml",
        "[watch]\nbranches = [\"feature/*\"]\n",
        "adopt git-land",
    );
    rig.run_iterations(1);
    rig.repo.git(&["checkout", "--quiet", "old"]);
    assert!(!rig.repo.path().join(".git-land.toml").exists());

    rig.branch("feature/x", None);
    rig.branch("agent/not-watched", None);
    rig.run_iterations(2);
    assert_eq!(
        rig.state_of("feature/x"),
        Some(State::Green),
        "{}",
        rig.dump()
    );
    assert_eq!(rig.state_of("agent/not-watched"), None, "{}", rig.dump());
    let errors = rig.log_events("error");
    assert!(errors[0].contains("stage=config-file"), "{}", errors[0]);
    assert!(errors[0].contains("stay in use"), "{}", errors[0]);

    // Back again: over, and an edit applies.
    rig.repo.git(&["checkout", "--quiet", "develop"]);
    rig.repo.write_config("[watch]\nbranches = [\"agent/*\"]\n");
    rig.run_iterations(1);
    assert_eq!(rig.state_of("agent/not-watched"), Some(State::Green));
}

#[test]
fn a_runner_goes_on_when_the_worktree_it_was_started_in_is_removed() {
    let rig = Rig::new(&no_triggers());
    let worktree = rig.repo.add_worktree("short lived", "side");
    let log = std::fs::File::create(rig.repo.root().join("linked.err")).unwrap();
    let child = rig
        .command(&["run", "--poll-ms", "25"])
        .current_dir(&worktree)
        .stdout(std::process::Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _child = Kill(child);
    rig.branch("agent/a", None);
    rig.wait_for("the first check", || {
        rig.state_of("agent/a") == Some(State::Green)
    });
    rig.repo
        .git(&["worktree", "remove", "--force", worktree.to_str().unwrap()]);
    rig.branch("agent/b", None);
    rig.wait_for("a check after the worktree is gone", || {
        rig.state_of("agent/b") == Some(State::Green)
    });
    assert!(rig.log().contains("stage=checkout"), "{}", rig.log());
}

#[test]
fn a_fetch_that_hangs_ends_and_the_batch_is_built_on_what_is_known() {
    let rig = Rig::new(&Settings::default());
    // `ssh` that never answers, and is not git's child to clean up.
    let ssh = write_script(
        &rig.repo.root().join("ssh dir"),
        "ssh",
        "[ \"$1\" = --version ] || exec sleep 600",
    );
    warm_up(&ssh);
    rig.repo
        .git(&["config", "core.sshCommand", &format!("'{}'", ssh.display())]);
    rig.repo.git(&[
        "remote",
        "set-url",
        "origin",
        "ssh://git@example.invalid/x.git",
    ]);
    // Without the gate nothing is pushed: this is about the assembly.
    std::fs::remove_file(rig.repo.common_dir().join("hooks/pre-push")).unwrap();
    rig.branch("agent/a", None);
    let run = rig.run_iterations_env(1, &[("GIT_LAND_NETWORK_TIMEOUT_SECONDS", "1")]);
    let batches = rig.batches();
    assert_eq!(batches.len(), 1, "{}\n{}", run.stderr, rig.dump());
    assert_eq!(batches[0].state.as_str(), "ready", "{}", rig.dump());
    let warning = batches[0].warnings.join("\n");
    assert!(warning.contains("did not finish within 1s"), "{warning}");
    assert!(warning.contains("using what is known locally"), "{warning}");
    // The log says what it is doing before it does it.
    let log = rig.log();
    let fetching = log.find("fetching origin/develop").expect(&log);
    assert!(fetching < log.find("state=ready").unwrap(), "{log}");
}

/// A `docker` whose daemon is up while `up` exists.
fn fake_docker(rig: &Rig) -> (PathBuf, PathBuf) {
    let up = rig.repo.root().join("docker is up");
    let dir = rig.repo.root().join("docker dir");
    write_script(
        &dir,
        "docker",
        &format!(
            "[ -e '{}' ] || {{ echo 'Cannot connect to the Docker daemon at unix:///x. Is the docker daemon running?' >&2; exit 1; }}\n\
             case \"$1\" in version) echo 29.0.0;; image) echo 'Error: No such image' >&2; exit 1;; esac",
            up.display()
        ),
    );
    warm_up(&dir.join("docker"));
    (dir, up)
}

#[test]
fn while_docker_is_down_nothing_is_used_up_and_everything_goes_on_when_it_is_back() {
    let rig = Rig::new(&no_triggers());
    let (dir, up) = fake_docker(&rig);
    let path = path_with(&dir);
    let down = [
        ("PATH", path.as_str()),
        ("ACT_STANDIN_SCENARIO", "auto-docker-down"),
    ];
    for name in ["a", "b", "c"] {
        rig.branch(&format!("agent/{name}"), None);
    }
    for _ in 0..6 {
        rig.run_iterations_env(1, &down);
        rig.advance(20 * 60);
    }
    for name in ["a", "b", "c"] {
        let entry = rig.entry(&format!("agent/{name}")).unwrap();
        assert_eq!(entry.state, State::Queued, "{}", rig.dump());
        assert!(!entry.held && entry.attempts == 0, "{}", rig.dump());
    }
    // Two threads may each have run into it; after that nobody tries.
    assert!(rig.act_runs().len() <= 2, "{:?}", rig.act_runs());
    let status = rig.land(&["status"]);
    assert!(
        status.stdout.contains("docker:    not running"),
        "{}",
        status.stdout
    );
    assert!(rig.log().contains("stage=docker"), "{}", rig.log());

    std::fs::write(&up, "").unwrap();
    rig.run_iterations_env(1, &[("PATH", path.as_str())]);
    for name in ["a", "b", "c"] {
        assert_eq!(
            rig.state_of(&format!("agent/{name}")),
            Some(State::Green),
            "{}",
            rig.dump()
        );
    }
    let status = rig.land(&["status", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&status.stdout).unwrap();
    assert!(json["docker_down"].is_null(), "{json}");
}

#[test]
fn a_branch_held_for_lack_of_docker_is_checked_again_when_docker_answers() {
    let rig = Rig::new(&no_triggers());
    let (dir, up) = fake_docker(&rig);
    let path = path_with(&dir);
    // The daemon answers the client, but act does not reach it: that is
    // not an outage, so the branch is tried and in the end held.
    std::fs::write(&up, "").unwrap();
    rig.branch("agent/a", None);
    let down = [
        ("PATH", path.as_str()),
        ("ACT_STANDIN_SCENARIO", "auto-docker-down"),
    ];
    for _ in 0..4 {
        rig.run_iterations_env(1, &down);
        rig.advance(301);
        if rig.entry("agent/a").unwrap().held {
            break;
        }
    }
    assert!(rig.entry("agent/a").unwrap().held, "{}", rig.dump());
    rig.advance(601);
    rig.run_iterations_env(1, &[("PATH", path.as_str())]);
    assert_eq!(
        rig.state_of("agent/a"),
        Some(State::Green),
        "{}",
        rig.dump()
    );
}

#[test]
fn a_queued_branch_that_keeps_moving_is_checked_once_it_is_quiet() {
    let rig = Rig::new(&Settings {
        settle_seconds: 30,
        ..no_triggers()
    });
    rig.branch("agent/busy", None);
    rig.run_iterations(1);
    rig.advance(30);
    rig.run_iterations(1);
    assert_eq!(rig.state_of("agent/busy"), Some(State::Green));
    assert_eq!(rig.act_runs().len(), 1);

    for round in 1..=4 {
        rig.commit_on("agent/busy", &format!("round {round}"));
        rig.run_iterations(1);
        assert_eq!(
            rig.state_of("agent/busy"),
            Some(State::Queued),
            "{}",
            rig.dump()
        );
        rig.advance(20);
    }
    assert_eq!(rig.act_runs().len(), 1, "no commit in between was checked");
    rig.advance(10);
    rig.run_iterations(1);
    let entry = rig.entry("agent/busy").unwrap();
    assert_eq!(entry.state, State::Green, "{}", rig.dump());
    assert_eq!(entry.commit, rig.repo.sha("agent/busy"));
    assert_eq!(rig.act_runs().len(), 2);

    // Asked for by hand, it does not wait.
    rig.commit_on("agent/busy", "by hand");
    rig.land(&["add", "agent/busy"]).assert_success();
    rig.run_iterations(1);
    assert_eq!(rig.state_of("agent/busy"), Some(State::Green));
}

fn looks(rig: &Rig) -> usize {
    rig.gh.count(&["pr", "checks"]) + rig.gh.count(&["pr", "view"])
}

#[test]
fn an_open_pr_is_not_asked_about_on_every_step() {
    // Without auto_merge: with it the second batch waits for the first.
    let rig = Rig::new(&Settings {
        auto_merge: false,
        ..Settings::default()
    });
    rig.gh_script(json!({
        "rules": [{"head": "land/batch-*", "checks": [{"test": "PENDING"}]}]
    }));
    rig.branch("agent/a", None);
    let _runner = rig.spawn_env(&[("GIT_LAND_FOLLOW_SECONDS", "3600")]);
    rig.wait_for("the first look at the PR", || {
        rig.gh.count(&["pr", "checks"]) > 0
    });
    rig.branch("agent/b", None);
    rig.wait_for("a second PR, so many steps have run", || {
        rig.prs().len() == 2 && rig.gh.count(&["pr", "checks"]) >= 2
    });
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(rig.gh.count(&["pr", "checks"]), 2, "{}", rig.dump());
}

#[test]
fn a_rate_limit_stops_the_requests_for_a_while() {
    let rig = Rig::new(&Settings::default());
    rig.gh_script(json!({
        "fail": [{"command": "pr checks", "times": 1000, "exit": 1,
                  "stderr": "GraphQL: API rate limit already exceeded for user ID 1."}]
    }));
    rig.branch("agent/a", None);
    let _runner = rig.spawn();
    rig.wait_for("the refusal to be logged", || {
        rig.log().contains("stage=github-rate-limit")
    });
    let before = looks(&rig);
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert_eq!(looks(&rig), before, "{}", rig.dump());
    assert!(
        rig.log().contains("left alone for 15 minutes"),
        "{}",
        rig.log()
    );
}

#[test]
fn status_says_whether_a_runner_is_alive() {
    let rig = Rig::new(&no_triggers());
    rig.run_iterations(1);
    let status = rig.land(&["status"]);
    assert!(
        status.stdout.contains("runner:    not running"),
        "{}",
        status.stdout
    );
    let runner = rig.spawn();
    rig.wait_for("the runner to be seen", || {
        rig.land(&["status"])
            .stdout
            .contains("runner:    running for")
    });
    let json: serde_json::Value =
        serde_json::from_str(&rig.land(&["status", "--json"]).stdout).unwrap();
    assert_eq!(json["runner"]["pid"], runner.pid());
}

#[test]
fn a_runner_whose_repository_is_moved_ends_and_does_not_build_it_again() {
    let rig = Rig::new(&no_triggers());
    let mut runner = rig.spawn();
    rig.wait_for("the runner to start", || {
        !rig.log_events("start").is_empty()
    });
    let moved = rig.repo.root().join("moved repo");
    std::fs::rename(rig.repo.path(), &moved).unwrap();
    let code = runner.wait_exit();
    assert_eq!(code, 4, "{}", runner.stderr());
    assert!(!rig.repo.path().exists(), "the old place was built again");
}
