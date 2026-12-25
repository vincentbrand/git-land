//! `git land config`.

mod common;

use common::TestRepo;
use git_land::config::Config;

fn effective(stdout: &str) -> Config {
    Config::from_toml_str(stdout).unwrap_or_else(|err| panic!("{err}\n{stdout}"))
}

#[test]
fn without_any_file_prints_the_defaults_and_creates_nothing() {
    let repo = TestRepo::new();
    let run = repo.land(&["config"]);
    run.assert_success();
    assert_eq!(effective(&run.stdout), Config::default());
    for section in [
        "target", "act", "batch", "handoff", "watch", "learning", "report",
    ] {
        assert!(
            run.stdout.contains(&format!("[{section}]")),
            "{}",
            run.stdout
        );
    }
    assert!(!repo.state_dir().exists(), "config must not create state");
    assert!(!repo.path().join(".git-land.toml").exists());
}

#[test]
fn file_values_replace_defaults() {
    let repo = TestRepo::new();
    repo.write_config("[target]\nbranch = \"main\"\n\n[batch]\nmax_commits = 0\n");
    let run = repo.land(&["config"]);
    run.assert_success();
    let config = effective(&run.stdout);
    assert_eq!(config.target.branch, "main");
    assert_eq!(config.target.remote, "origin");
    assert_eq!(config.batch.max_commits, 0);
    assert_eq!(config.batch.max_lines, 500);
}

#[test]
fn local_override_is_merged_key_by_key() {
    let repo = TestRepo::new();
    repo.write_config("[act]\nbinary = \"act\"\nconcurrency = 4\n");
    repo.write_local_config(
        "[act]\nbinary = \"/opt/my tools/act\"\n\n[report]\nprice_per_minute = 0.016\n",
    );
    let run = repo.land(&["config"]);
    run.assert_success();
    let config = effective(&run.stdout);
    assert_eq!(config.act.binary, "/opt/my tools/act");
    assert_eq!(config.act.concurrency, 4);
    assert_eq!(config.act.timeout_minutes, 30);
    assert_eq!(config.report.price_per_minute, 0.016);
}

#[test]
fn linked_worktree_uses_its_own_file_and_the_shared_override() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    repo.write_config("[batch]\nmax_lines = 111\n");
    std::fs::write(
        worktree.join(".git-land.toml"),
        "[batch]\nmax_lines = 222\n",
    )
    .unwrap();
    repo.write_local_config("[act]\nconcurrency = 7\n");

    let main = effective(&repo.land(&["config"]).assert_success().stdout);
    let linked = effective(&repo.land_in(&worktree, &["config"]).assert_success().stdout);
    assert_eq!(main.batch.max_lines, 111);
    assert_eq!(linked.batch.max_lines, 222);
    assert_eq!(main.act.concurrency, 7);
    assert_eq!(linked.act.concurrency, 7);
}

#[test]
fn unknown_key_is_a_one_line_error() {
    let repo = TestRepo::new();
    repo.write_config("[target]\nremote = \"origin\"\nbranhc = \"develop\"\n");
    let run = repo.land(&["config"]);
    run.assert_status(4);
    assert_eq!(run.stdout, "");
    assert!(
        run.stderr
            .starts_with("git-land: error: config: .git-land.toml:3: unknown field `branhc`"),
        "{}",
        run.stderr
    );
    assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
}

#[test]
fn unknown_key_in_the_override_names_that_file() {
    let repo = TestRepo::new();
    repo.write_local_config("[act]\nbinray = \"x\"\n");
    let run = repo.land(&["config"]);
    run.assert_status(4);
    assert!(
        run.stderr.contains("config.local.toml:2:"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("binray"), "{}", run.stderr);
    assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
}

#[test]
fn invalid_values_are_rejected() {
    let repo = TestRepo::new();
    for (text, expected) in [
        (
            "[act]\nconcurrency = 0\n",
            "act.concurrency must be at least 1",
        ),
        (
            "[target]\nbranch = \"\"\n",
            "target.branch must not be empty",
        ),
        (
            "[target]\nremote = \"\"\n",
            "target.remote must not be empty",
        ),
    ] {
        repo.write_config(text);
        let run = repo.land(&["config"]);
        run.assert_status(4);
        assert_eq!(
            run.stderr.trim_end(),
            format!("git-land: error: config: {expected}")
        );
    }
}

#[test]
fn every_command_refuses_a_broken_config() {
    let repo = TestRepo::new();
    repo.write_config("this is not toml");
    for command in ["config", "init", "doctor", "status", "add"] {
        let run = repo.land(&[command]);
        run.assert_status(4);
        assert!(
            run.stderr.contains(".git-land.toml:1:"),
            "{command}: {}",
            run.stderr
        );
        assert_eq!(
            run.stderr.trim_end().lines().count(),
            1,
            "{command}: {}",
            run.stderr
        );
    }
}
