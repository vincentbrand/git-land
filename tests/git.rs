//! The git wrapper and repository discovery against real repositories.

mod common;

use common::TestRepo;
use git_land::git::GitError;
use git_land::repo::Repo;
use git_land::Error;

#[test]
fn rev_parse_and_resolve_branch() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("a.txt", "a\n")]);
    let git = repo.lib_git(repo.path());

    assert_eq!(git.rev_parse("agent/one").unwrap(), sha);
    assert_eq!(git.rev_parse("HEAD").unwrap(), repo.sha("develop"));
    assert_eq!(git.resolve_branch("agent/one").unwrap(), sha);
    assert_eq!(
        git.tree_of(&sha).unwrap(),
        repo.git(&["rev-parse", "agent/one^{tree}"])
    );

    assert!(matches!(git.rev_parse("nope"), Err(GitError::RevNotFound(rev)) if rev == "nope"));
    assert!(matches!(
        git.rev_parse("--all"),
        Err(GitError::RevNotFound(_))
    ));
    let err = git.resolve_branch("agent/missing").unwrap_err();
    assert!(matches!(err, GitError::BranchNotFound(_)));
    assert_eq!(err.to_string(), "branch `agent/missing` does not exist");
}

#[test]
fn resolve_branch_only_considers_local_branches() {
    let repo = TestRepo::new();
    repo.add_origin();
    repo.git(&["tag", "v1"]);
    let git = repo.lib_git(repo.path());
    assert!(git.rev_parse("v1").is_ok());
    assert!(matches!(
        git.resolve_branch("v1"),
        Err(GitError::BranchNotFound(_))
    ));
    assert!(matches!(
        git.resolve_branch("origin/develop"),
        Err(GitError::BranchNotFound(_))
    ));
    assert!(matches!(
        git.resolve_branch(&repo.sha("HEAD")),
        Err(GitError::BranchNotFound(_))
    ));
}

#[test]
fn current_branch_named_and_detached() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("one", "agent/one");
    assert_eq!(
        repo.lib_git(repo.path())
            .current_branch()
            .unwrap()
            .as_deref(),
        Some("develop")
    );
    assert_eq!(
        repo.lib_git(&worktree).current_branch().unwrap().as_deref(),
        Some("agent/one")
    );
    repo.git_in(&worktree, &["checkout", "--quiet", "--detach"]);
    assert_eq!(repo.lib_git(&worktree).current_branch().unwrap(), None);
}

#[test]
fn list_branches_by_glob() {
    let repo = TestRepo::new();
    let b = repo.branch("agent/b", &[("b.txt", "b\n")]);
    let a = repo.branch("agent/a", &[("a.txt", "a\n")]);
    repo.branch("agent/deep/c", &[("c.txt", "c\n")]);
    repo.branch("bot/x", &[("x.txt", "x\n")]);
    repo.git(&["tag", "agent/tag"]);
    let git = repo.lib_git(repo.path());

    let names = |patterns: &[&str]| -> Vec<String> {
        git.list_branches(patterns)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect()
    };
    let found = git.list_branches(&["agent/*"]).unwrap();
    assert_eq!(found.len(), 2, "* does not cross a slash: {found:?}");
    assert_eq!(
        (found[0].name.as_str(), found[0].sha.as_str()),
        ("agent/a", a.as_str())
    );
    assert_eq!(
        (found[1].name.as_str(), found[1].sha.as_str()),
        ("agent/b", b.as_str())
    );
    assert_eq!(
        names(&["agent/*", "bot/*"]),
        ["agent/a", "agent/b", "bot/x"]
    );
    assert_eq!(names(&["agent/*/*"]), ["agent/deep/c"]);
    assert_eq!(names(&["develop"]), ["develop"]);
    assert_eq!(names(&["nothing/*"]), Vec::<String>::new());
    assert_eq!(names(&[]), Vec::<String>::new());
    assert_eq!(names(&["*"]), ["develop"]);
}

#[test]
fn scratch_worktree_lifecycle() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("a.txt", "a\n")]);
    let git = repo.lib_git(repo.path());
    let scratch = repo.state_dir().join("worktrees").join("check 1");
    std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();

    git.worktree_add_detached(&scratch, &sha).unwrap();
    assert_eq!(
        std::fs::read_to_string(scratch.join("a.txt")).unwrap(),
        "a\n"
    );
    let list = git.worktree_list().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].path, repo.path());
    assert_eq!(list[0].branch.as_deref(), Some("develop"));
    assert_eq!(list[1].path, scratch);
    assert_eq!(list[1].head.as_deref(), Some(sha.as_str()));
    assert!(list[1].detached && list[1].branch.is_none());
    // The branch itself was not checked out anywhere and did not move.
    assert_eq!(repo.sha("agent/one"), sha);

    // A dirty scratch worktree needs force.
    std::fs::write(scratch.join("junk.txt"), "junk").unwrap();
    let err = git.worktree_remove(&scratch, false).unwrap_err();
    assert!(matches!(err, GitError::Failed { .. }));
    assert_eq!(err.to_string().lines().count(), 1, "{err}");
    git.worktree_remove(&scratch, true).unwrap();
    assert!(!scratch.exists());
    assert_eq!(git.worktree_list().unwrap().len(), 1);

    // A scratch worktree deleted behind git's back is pruned.
    git.worktree_add_detached(&scratch, &sha).unwrap();
    std::fs::remove_dir_all(&scratch).unwrap();
    let list = git.worktree_list().unwrap();
    assert!(list.len() == 2 && list[1].prunable, "{list:?}");
    git.worktree_prune().unwrap();
    assert_eq!(git.worktree_list().unwrap().len(), 1);
}

#[test]
fn failures_are_typed_and_one_line() {
    let repo = TestRepo::new();
    let git = repo.lib_git(repo.path());
    let err = git.run(["merge", "does-not-exist"]).unwrap_err();
    match &err {
        GitError::Failed {
            command,
            code,
            stderr,
        } => {
            assert_eq!(command, "merge does-not-exist");
            assert_eq!(*code, Some(1));
            assert!(stderr.contains("does-not-exist"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(err.to_string().lines().count(), 1);

    let output = git
        .run_unchecked(["rev-parse", "--verify", "--quiet", "nope"])
        .unwrap();
    assert!(!output.success());

    let gone = repo.lib_git(&repo.root().join("no such dir"));
    assert!(matches!(gone.run(["status"]), Err(GitError::Spawn { .. })));
}

#[test]
fn inherited_git_dir_does_not_redirect_the_wrapper() {
    // As when started from a hook, where git exports GIT_DIR.
    let repo = TestRepo::new();
    let git = repo
        .lib_git(repo.path())
        .env("GIT_CEILING_DIRECTORIES", repo.root());
    let mut command = git.command();
    command.args(["rev-parse", "--git-dir"]);
    let envs: Vec<_> = command.get_envs().collect();
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        assert!(
            envs.iter()
                .any(|(key, value)| *key == name && value.is_none()),
            "{name} must be removed for spawned git"
        );
    }
}

#[test]
fn discovery_from_main_checkout_worktree_and_subdirectory() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    let sub = worktree.join("deep dir").join("deeper");
    std::fs::create_dir_all(&sub).unwrap();

    let main = Repo::discover(repo.path()).unwrap();
    assert_eq!(main.worktree_root, repo.path());
    assert_eq!(main.common_dir, repo.common_dir());
    assert_eq!(main.state_dir, repo.common_dir().join("land"));

    for dir in [worktree.as_path(), sub.as_path()] {
        let linked = Repo::discover(dir).unwrap();
        assert_eq!(linked.worktree_root, worktree);
        assert_eq!(linked.common_dir, main.common_dir);
        assert_eq!(linked.state_dir, main.state_dir);
    }
    assert!(main.common_dir.is_absolute());
}

#[test]
fn discovery_outside_a_repository_fails_cleanly() {
    let repo = TestRepo::new();
    for dir in [repo.common_dir(), repo.root().join("missing")] {
        let err = Repo::discover(&dir).unwrap_err();
        assert_eq!(err.to_string().lines().count(), 1, "{err}");
        if dir.exists() {
            assert!(matches!(err, Error::NotARepo(_)), "{err:?}");
        } else {
            assert!(matches!(err, Error::Git(GitError::Spawn { .. })), "{err:?}");
        }
    }
}
