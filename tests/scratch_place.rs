//! Where scratch checkouts are: outside every `.git`, and never shared
//! between a repository and a copy of it. Through the binary, whose cache
//! directory is in the throwaway directory of the test.

mod common;

use std::path::{Path, PathBuf};

use common::{act_standin, toml_str, TestRepo};

const WORKFLOW: &str = "name: CI\non: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: x\n";

fn repo() -> TestRepo {
    let repo = TestRepo::new();
    repo.commit_file(
        repo.path(),
        ".github/workflows/ci.yml",
        WORKFLOW,
        "workflow",
    );
    repo.write_local_config(&format!(
        "[act]\nbinary = {}\nmachine_lock = false\n[act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
        toml_str(act_standin())
    ));
    repo
}

/// The directory `act` was started in by a check of the repository at `at`.
fn checked_in(repo: &TestRepo, at: &Path) -> PathBuf {
    let run = repo.land_with(
        at,
        &["check", "--json"],
        &[
            ("ACT_STANDIN_SCENARIO", "auto-pass"),
            ("GIT_LAND_NO_CACHE", "1"),
        ],
    );
    run.assert_success();
    let result: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let log = std::fs::read_to_string(result["log_path"].as_str().unwrap()).unwrap();
    let cwd = log.lines().find_map(|line| line.strip_prefix("# cwd: "));
    PathBuf::from(cwd.expect("a cwd line"))
}

#[test]
fn a_check_runs_outside_every_git_directory() {
    let repo = repo();
    let cwd = checked_in(&repo, repo.path());
    assert!(
        cwd.iter().all(|part| part != ".git"),
        "Vite refuses to serve files below a .git: {}",
        cwd.display()
    );
    assert!(cwd.starts_with(repo.root().join("cache dir")), "{cwd:?}");
    assert!(!cwd.exists(), "removed after the check");
    // The old name leads there.
    assert_eq!(cwd.parent().unwrap(), repo.scratch_root());
}

#[test]
fn a_copied_repository_does_not_share_the_checkouts_of_the_original() {
    let repo = repo();
    let original = checked_in(&repo, repo.path());
    // A checkout of the original that is in use; to the copy its owner
    // looks dead, and dead owners' checkouts are deleted.
    let live = original.parent().unwrap().join("w-1-2-3-0");
    std::fs::create_dir_all(&live).unwrap();
    let copy = repo.root().join("copy");
    let status = std::process::Command::new("cp")
        .args(["-R".as_ref(), repo.path().as_os_str(), copy.as_os_str()])
        .status()
        .unwrap();
    assert!(status.success());
    let in_copy = checked_in(&repo, &copy);
    assert_ne!(in_copy.parent(), original.parent());
    repo.land_in(&copy, &["work"]).assert_success();
    assert!(live.is_dir(), "the copy deleted a checkout of the original");
}

#[test]
fn a_directory_of_an_older_version_is_used_until_it_is_empty() {
    let repo = repo();
    let old = repo.state_dir().join("worktrees");
    std::fs::create_dir_all(old.join("something")).unwrap();
    let cwd = checked_in(&repo, repo.path());
    assert_eq!(cwd.parent().unwrap(), old);
    std::fs::remove_dir(old.join("something")).unwrap();
    let cwd = checked_in(&repo, repo.path());
    assert!(!cwd.starts_with(repo.state_dir()), "{cwd:?}");
}
