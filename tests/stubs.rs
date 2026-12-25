//! The command surface of the later plans: everything parses, and what is
//! not built yet says so with its own exit code.

mod common;

use common::TestRepo;

#[test]
fn the_last_former_stub_works_from_a_linked_worktree() {
    // `report` was the last stub (exit 3); it is built now (plan 06).
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    let run = repo.land_in(&worktree, &["report"]);
    run.assert_success();
}

#[test]
fn usage_errors_exit_64_and_stay_clear_of_the_verdict_codes() {
    let repo = TestRepo::new();
    for args in [
        &["remove"][..],
        &["retry"],
        &["split"],
        &["skips", "clear"],
        &["check", "--nope"],
        &["frobnicate"],
        &["report", "--since"],
        &[],
    ] {
        let run = repo.land(args);
        assert_eq!(run.status, 64, "{args:?}: {}", run.stderr);
        assert!(!run.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn help_lists_the_public_commands_and_hides_the_internal_ones() {
    let repo = TestRepo::new();
    let run = repo.land(&["--help"]);
    run.assert_success();
    for command in [
        "init", "doctor", "config", "check", "add", "remove", "status", "go", "run", "report",
        "skips", "retry", "split",
    ] {
        assert!(
            run.stdout
                .lines()
                .any(|line| line.trim_start().starts_with(command)),
            "{command} missing from help:\n{}",
            run.stdout
        );
    }
    for hidden in ["work", "hook"] {
        assert!(
            !run.stdout
                .lines()
                .any(|line| line.trim_start().starts_with(hidden)),
            "{hidden} should be hidden:\n{}",
            run.stdout
        );
    }
    assert!(run.stdout.contains("Usage: git land"), "{}", run.stdout);
}

#[test]
fn help_and_version_work_outside_a_repository() {
    let repo = TestRepo::new();
    let outside = repo.root().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    repo.land_in(&outside, &["--version"]).assert_success();
    repo.land_in(&outside, &["check", "--help"])
        .assert_success();
    let hidden = repo.land_in(&outside, &["hook", "pre-push", "--help"]);
    hidden.assert_success();
}

#[test]
fn works_as_a_git_subcommand() {
    // `git land` is git finding `git-land` on the PATH.
    let repo = TestRepo::new();
    let bin_dir = common::bin().parent().unwrap().to_path_buf();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = repo
        .git_command(repo.path())
        .args(["land", "config"])
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("[target]"));
}
