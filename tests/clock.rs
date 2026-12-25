//! The clock override, as seen through the binary and the library.

mod common;

use common::TestRepo;
use git_land::clock::Clock;
use git_land::Context;

#[test]
fn binary_accepts_unix_seconds_and_rfc3339() {
    let repo = TestRepo::new();
    repo.land_at(common::BASE_TIME, &["config"])
        .assert_success();
    for value in [
        "1767225600",
        "2026-01-01T00:00:00Z",
        "2026-01-01T01:00:00+01:00",
        "",
    ] {
        repo.land_with(repo.path(), &["config"], &[("GIT_LAND_NOW", value)])
            .assert_success();
    }
}

#[test]
fn binary_rejects_an_invalid_override_for_every_command() {
    let repo = TestRepo::new();
    for command in ["config", "init", "doctor", "status"] {
        let run = repo.land_with(repo.path(), &[command], &[("GIT_LAND_NOW", "next tuesday")]);
        run.assert_status(4);
        assert!(
            run.stderr
                .contains("invalid GIT_LAND_NOW value \"next tuesday\""),
            "{}",
            run.stderr
        );
        assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
    }
    assert!(!repo.state_dir().exists());
}

#[test]
fn context_carries_the_clock_it_is_given() {
    let repo = TestRepo::new();
    let ctx = Context::discover(repo.path(), Clock::fixed(common::BASE_TIME)).unwrap();
    assert_eq!(ctx.clock.now(), common::BASE_TIME);
    assert_eq!(ctx.clock.now_rfc3339(), "2026-01-01T00:00:00Z");
    assert_eq!(ctx.repo.state_dir, repo.state_dir());
    assert_eq!(ctx.repo.worktree_root, repo.path());

    let later = Context::discover(repo.path(), Clock::fixed(common::BASE_TIME + 6 * 3600)).unwrap();
    assert_eq!(later.clock.now() - ctx.clock.now(), 6 * 3600);
}
