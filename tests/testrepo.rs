//! The test helper itself: later plans build on these guarantees.

mod common;

use common::TestRepo;

#[test]
fn starts_on_develop_with_one_deterministic_commit() {
    let a = TestRepo::new();
    let b = TestRepo::new();
    assert_eq!(a.git(&["symbolic-ref", "--short", "HEAD"]), "develop");
    assert_eq!(a.git(&["rev-list", "--count", "HEAD"]), "1");
    // Same identity, same dates, same content: same commit everywhere.
    assert_eq!(a.sha("HEAD"), b.sha("HEAD"));
    assert_eq!(
        a.git(&["log", "-1", "--format=%an <%ae> %at"]),
        format!("Test Author <author@example.invalid> {}", common::BASE_TIME)
    );
    assert!(
        a.path().to_str().unwrap().contains(' '),
        "paths have spaces"
    );
}

#[test]
fn does_not_see_the_users_git_config() {
    let repo = TestRepo::new();
    // The settings git really uses. `git config --system --list` would read
    // the system file even with GIT_CONFIG_NOSYSTEM set.
    let settings = repo.git(&["config", "--list", "--show-scope"]);
    assert!(settings.contains("local\t"), "{settings}");
    for line in settings.lines() {
        assert!(
            !line.starts_with("global\t") && !line.starts_with("system\t"),
            "user or system config leaked: {line}"
        );
    }
}

#[test]
fn branch_commits_without_touching_the_checkout() {
    let repo = TestRepo::new();
    std::fs::write(repo.path().join("uncommitted.txt"), "wip").unwrap();
    let develop = repo.sha("develop");

    let first = repo.branch("agent/one", &[("src/a.txt", "a\n"), ("b.txt", "b\n")]);
    assert_eq!(repo.sha("agent/one"), first);
    assert_eq!(repo.sha("agent/one~1"), develop);
    assert_eq!(repo.git(&["show", "agent/one:src/a.txt"]), "a");

    // A second call adds a commit on top.
    let second = repo.branch("agent/one", &[("b.txt", "b2\n")]);
    assert_eq!(repo.sha("agent/one~1"), first);
    assert_ne!(first, second);

    let stacked = repo.branch_from("agent/two", "agent/one", &[("c.txt", "c\n")]);
    assert_eq!(repo.sha("agent/two~1"), second);
    assert_eq!(repo.sha("agent/two"), stacked);

    // The main checkout did not move and kept its uncommitted file.
    assert_eq!(repo.git(&["symbolic-ref", "--short", "HEAD"]), "develop");
    assert_eq!(repo.sha("HEAD"), develop);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("uncommitted.txt")).unwrap(),
        "wip"
    );
    assert_eq!(
        repo.git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn commit_dates_advance() {
    let repo = TestRepo::new();
    repo.branch("agent/one", &[("a.txt", "a\n")]);
    repo.branch("agent/two", &[("b.txt", "b\n")]);
    let date = |rev: &str| {
        repo.git(&["log", "-1", "--format=%ct", rev])
            .parse::<i64>()
            .unwrap()
    };
    assert_eq!(date("develop"), common::BASE_TIME);
    assert_eq!(date("agent/one"), common::BASE_TIME + 60);
    assert_eq!(date("agent/two"), common::BASE_TIME + 120);
}

#[test]
fn linked_worktree_for_new_and_existing_branch() {
    let repo = TestRepo::new();
    let existing = repo.branch("agent/existing", &[("a.txt", "a\n")]);
    let one = repo.add_worktree("one", "agent/existing");
    let two = repo.add_worktree("two", "agent/new");
    assert_eq!(repo.git_in(&one, &["rev-parse", "HEAD"]), existing);
    assert_eq!(
        repo.git_in(&two, &["symbolic-ref", "--short", "HEAD"]),
        "agent/new"
    );
    assert_eq!(
        repo.git_in(&two, &["rev-parse", "HEAD"]),
        repo.sha("develop")
    );
    let sha = repo.commit_file(&two, "new.txt", "n\n", "work in the worktree");
    assert_eq!(repo.sha("agent/new"), sha);
}

#[test]
fn origin_is_a_local_bare_repo_with_develop() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    assert!(origin.starts_with(repo.root()));
    assert_eq!(
        repo.git(&["remote", "get-url", "origin"]),
        origin.to_str().unwrap()
    );
    assert_eq!(repo.sha("origin/develop"), repo.sha("develop"));
    assert_eq!(
        repo.git_in(&origin, &["rev-parse", "refs/heads/develop"]),
        repo.sha("develop")
    );
    assert_eq!(
        repo.git(&["rev-parse", "--abbrev-ref", "develop@{upstream}"]),
        "origin/develop"
    );
}

#[test]
fn standin_paths_point_into_the_crate() {
    assert!(common::act_standin().ends_with("tests/standins/act"));
    assert!(common::gh_standin().ends_with("tests/standins/gh"));
    assert!(common::act_standin().is_absolute());
    assert!(common::bin().is_file());
}
