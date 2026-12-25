//! `git land init`.

mod common;

use std::path::{Path, PathBuf};

use common::TestRepo;
use git_land::config::{Config, DEFAULT_TEMPLATE};
use git_land::state::{db, StateDir};

/// The path printed on the `state:` line of `init`.
fn printed_state_dir(stdout: &str) -> PathBuf {
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix("state:"))
        .unwrap_or_else(|| panic!("no state line in {stdout:?}"));
    PathBuf::from(line.trim())
}

fn assert_state_layout(dir: &Path) {
    assert!(dir.join("logs").is_dir(), "logs/ missing");
    assert!(dir.join("worktrees").is_dir(), "worktrees/ missing");
    assert!(dir.join("state.db").is_file(), "state.db missing");
    assert!(dir.join("lock").is_file(), "lock missing");
}

#[test]
fn init_writes_a_valid_default_config_and_the_state_dir() {
    let repo = TestRepo::new();
    let run = repo.land(&["init"]);
    run.assert_success();

    let written = std::fs::read_to_string(repo.path().join(".git-land.toml")).unwrap();
    assert_eq!(written, DEFAULT_TEMPLATE);
    assert!(written.contains('#'), "the default config explains itself");
    assert_eq!(Config::from_toml_str(&written).unwrap(), Config::default());

    assert_eq!(printed_state_dir(&run.stdout), repo.state_dir());
    assert_state_layout(&repo.state_dir());
    repo.land(&["config"]).assert_success();
}

#[test]
fn init_never_overwrites_an_existing_config() {
    let repo = TestRepo::new();
    let mine = "# mine\n[batch]\nmax_lines = 42\n";
    repo.write_config(mine);
    let run = repo.land(&["init"]);
    run.assert_success();
    assert!(run.stdout.contains("left unchanged"), "{}", run.stdout);
    assert_eq!(
        std::fs::read_to_string(repo.path().join(".git-land.toml")).unwrap(),
        mine
    );
    assert_state_layout(&repo.state_dir());
}

#[test]
fn init_is_idempotent_and_keeps_state() {
    let repo = TestRepo::new();
    let first = repo.land(&["init"]);
    first.assert_success();
    assert!(first.stdout.contains("created"), "{}", first.stdout);

    // Something a later command stored, plus a user edit to the config.
    let conn = StateDir::new(repo.state_dir()).open_db().unwrap();
    db::meta_set(&conn, "marker", "kept").unwrap();
    let migrations = db::applied_migrations(&conn).unwrap();
    drop(conn);
    let edited = "[target]\nbranch = \"main\"\n";
    repo.write_config(edited);
    std::fs::write(repo.state_dir().join("logs").join("old.log"), "log").unwrap();

    for _ in 0..2 {
        let again = repo.land(&["init"]);
        again.assert_success();
        assert!(again.stdout.contains("left unchanged"), "{}", again.stdout);
    }

    assert_eq!(
        std::fs::read_to_string(repo.path().join(".git-land.toml")).unwrap(),
        edited
    );
    let conn = StateDir::new(repo.state_dir()).open_db().unwrap();
    assert_eq!(
        db::meta_get(&conn, "marker").unwrap().as_deref(),
        Some("kept")
    );
    assert_eq!(db::applied_migrations(&conn).unwrap(), migrations);
    assert!(repo.state_dir().join("logs").join("old.log").is_file());
}

#[test]
fn main_checkout_and_linked_worktree_share_one_state_dir() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");

    // First init from the linked worktree, then from the main checkout.
    let from_worktree = repo.land_in(&worktree, &["init"]);
    from_worktree.assert_success();
    let from_main = repo.land(&["init"]);
    from_main.assert_success();

    assert_eq!(printed_state_dir(&from_worktree.stdout), repo.state_dir());
    assert_eq!(printed_state_dir(&from_main.stdout), repo.state_dir());
    assert_state_layout(&repo.state_dir());

    // Nothing was created in the worktree's private git dir.
    let private = repo.git_in(&worktree, &["rev-parse", "--absolute-git-dir"]);
    assert_ne!(Path::new(&private), repo.common_dir());
    assert!(!Path::new(&private).join("land").exists());

    // Each worktree got its own copy of the (committed) config file.
    assert!(worktree.join(".git-land.toml").is_file());
    assert!(repo.path().join(".git-land.toml").is_file());

    // State written through one is visible through the other.
    let main_ctx = git_land::repo::Repo::discover(repo.path()).unwrap();
    let wt_ctx = git_land::repo::Repo::discover(&worktree).unwrap();
    assert_eq!(main_ctx.state_dir, wt_ctx.state_dir);
    assert_eq!(main_ctx.common_dir, wt_ctx.common_dir);
    assert_ne!(main_ctx.worktree_root, wt_ctx.worktree_root);
    assert_eq!(main_ctx.state_dir, repo.state_dir());
}

#[test]
fn init_works_from_a_subdirectory() {
    let repo = TestRepo::new();
    let sub = repo.path().join("some dir").join("deeper");
    std::fs::create_dir_all(&sub).unwrap();
    let run = repo.land_in(&sub, &["init"]);
    run.assert_success();
    assert!(
        repo.path().join(".git-land.toml").is_file(),
        "config goes to the root"
    );
    assert!(!sub.join(".git-land.toml").exists());
    assert_eq!(printed_state_dir(&run.stdout), repo.state_dir());
}

#[test]
fn concurrent_inits_from_several_worktrees_all_succeed() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    let children: Vec<_> = (0..10)
        .map(|i| {
            let dir = if i % 2 == 0 {
                repo.path()
            } else {
                worktree.as_path()
            };
            repo.land_command(dir)
                .arg("init")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_state_layout(&repo.state_dir());
    assert_eq!(
        std::fs::read_to_string(repo.path().join(".git-land.toml")).unwrap(),
        DEFAULT_TEMPLATE
    );
    let conn = StateDir::new(repo.state_dir()).open_db().unwrap();
    // Later plans register their own migrations; each must be applied exactly once.
    let applied = db::applied_migrations(&conn).unwrap();
    assert_eq!(applied.first().map(String::as_str), Some("core-001-meta"));
    let unique: std::collections::HashSet<_> = applied.iter().collect();
    assert_eq!(unique.len(), applied.len(), "a migration ran twice");
}

#[test]
fn init_waits_for_the_writer_lock() {
    let repo = TestRepo::new();
    let state = StateDir::new(repo.state_dir());
    let guard = state.lock(std::time::Duration::from_secs(1)).unwrap();
    let child = repo
        .land_command(repo.path())
        .arg("init")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert!(
        !repo.state_dir().join("state.db").exists(),
        "init must not write state while another process holds the lock"
    );
    drop(guard);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_state_layout(&repo.state_dir());
}

#[test]
fn outside_a_repository_is_a_clear_error() {
    let repo = TestRepo::new();
    let outside = repo.root().join("not a repo");
    std::fs::create_dir_all(&outside).unwrap();
    let run = repo.land_with(
        &outside,
        &["init"],
        &[("GIT_CEILING_DIRECTORIES", repo.root().to_str().unwrap())],
    );
    run.assert_status(4);
    assert!(
        run.stderr
            .starts_with("git-land: error: not inside a git work tree"),
        "{}",
        run.stderr
    );
    assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
    assert_eq!(run.stdout, "");
    assert!(!outside.join(".git-land.toml").exists());
}

#[test]
fn inside_the_git_dir_and_in_a_bare_repo_is_a_clear_error() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    for dir in [repo.common_dir(), origin] {
        let run = repo.land_in(&dir, &["init"]);
        run.assert_status(4);
        assert!(
            run.stderr.contains("not inside a git work tree"),
            "{}",
            run.stderr
        );
        assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
        assert!(!dir.join("land").exists());
    }
}

#[test]
fn a_broken_config_stops_init_before_anything_is_created() {
    let repo = TestRepo::new();
    repo.write_config("[act]\nconcurency = 3\n");
    let run = repo.land(&["init"]);
    run.assert_status(4);
    assert!(run.stderr.contains(".git-land.toml:2:"), "{}", run.stderr);
    assert!(run.stderr.contains("concurency"), "{}", run.stderr);
    assert!(!repo.state_dir().exists());
}
