//! `git land doctor`, with fake tools on a PATH the test controls.

mod common;

use std::path::{Path, PathBuf};

use common::{toml_str, write_script, Run, TestRepo};

const FAKE_DOCKER: &str = r#"case "$1" in
  --version) echo "Docker version 99.1.2, build fake" ;;
  info) echo "99.1.0" ;;
  *) exit 64 ;;
esac"#;

const FAKE_DOCKER_DAEMON_DOWN: &str = r#"case "$1" in
  --version) echo "Docker version 99.1.2, build fake" ;;
  *) echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock." >&2
     echo "Is the docker daemon running?" >&2
     exit 1 ;;
esac"#;

const FAKE_ACT: &str = r#"[ "$1" = "--version" ] && echo "act version 0.2.99" || exit 64"#;

/// A PATH directory with git only; the caller adds the fakes it wants.
fn path_dir(repo: &TestRepo) -> PathBuf {
    common::isolated_path_dir(&repo.root().join("fake bin"))
}

fn doctor(repo: &TestRepo, path: &Path) -> Run {
    repo.land_with(
        repo.path(),
        &["doctor"],
        &[("PATH", path.to_str().unwrap())],
    )
}

fn line<'a>(run: &'a Run, name: &str) -> &'a str {
    run.stdout
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some(name))
        .unwrap_or_else(|| panic!("no line for {name} in:\n{}", run.stdout))
}

#[test]
fn all_tools_present_prints_versions_and_exits_zero() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);
    write_script(&path, "act", FAKE_ACT);

    let run = doctor(&repo, &path);
    run.assert_success();
    assert!(line(&run, "git").starts_with("ok"), "{}", run.stdout);
    assert!(line(&run, "git").contains("git version "), "{}", run.stdout);
    assert!(line(&run, "docker").starts_with("ok"), "{}", run.stdout);
    assert!(
        line(&run, "docker").contains("Docker version 99.1.2"),
        "{}",
        run.stdout
    );
    assert!(
        line(&run, "docker").contains("daemon 99.1.0"),
        "{}",
        run.stdout
    );
    assert!(line(&run, "act").starts_with("ok"), "{}", run.stdout);
    assert!(
        line(&run, "act").contains("act version 0.2.99"),
        "{}",
        run.stdout
    );
    assert_eq!(run.stderr, "");
}

#[test]
fn missing_docker_fails_but_still_reports_the_rest() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "act", FAKE_ACT);

    let run = doctor(&repo, &path);
    run.assert_status(1);
    assert!(line(&run, "docker").starts_with("FAIL"), "{}", run.stdout);
    assert!(
        line(&run, "docker").contains("not found on PATH"),
        "{}",
        run.stdout
    );
    assert!(line(&run, "git").starts_with("ok"), "{}", run.stdout);
    assert!(line(&run, "act").starts_with("ok"), "{}", run.stdout);
    assert_eq!(run.stderr.trim_end(), "git-land: doctor found 1 problem(s)");
}

#[test]
fn docker_without_a_running_daemon_fails() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER_DAEMON_DOWN);
    write_script(&path, "act", FAKE_ACT);

    let run = doctor(&repo, &path);
    run.assert_status(1);
    let docker = line(&run, "docker");
    assert!(docker.starts_with("FAIL"), "{}", run.stdout);
    assert!(docker.contains("daemon is not reachable"), "{}", run.stdout);
    assert!(
        docker.contains("Cannot connect to the Docker daemon"),
        "{}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("Is the docker daemon running?"),
        "one line per tool"
    );
}

#[test]
fn missing_act_fails() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);

    let run = doctor(&repo, &path);
    run.assert_status(1);
    assert!(line(&run, "act").starts_with("FAIL"), "{}", run.stdout);
    assert!(
        line(&run, "act").contains("set act.binary"),
        "{}",
        run.stdout
    );
    assert!(line(&run, "docker").starts_with("ok"), "{}", run.stdout);
}

#[test]
fn everything_missing_counts_every_problem() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    let run = doctor(&repo, &path);
    run.assert_status(1);
    assert!(line(&run, "git").starts_with("ok"));
    assert_eq!(run.stderr.trim_end(), "git-land: doctor found 2 problem(s)");
}

#[test]
fn configured_act_binary_is_used_even_with_spaces_in_its_path() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);
    // Not on PATH: only reachable through act.binary.
    let act = write_script(
        &repo.root().join("my tools"),
        "act stand-in",
        r#"echo "act version 7.7.7""#,
    );
    repo.write_config(&format!("[act]\nbinary = {}\n", toml_str(&act)));

    let run = doctor(&repo, &path);
    run.assert_success();
    assert!(
        line(&run, "act").contains("act version 7.7.7"),
        "{}",
        run.stdout
    );
    assert!(line(&run, "act").contains("act stand-in"), "{}", run.stdout);
}

#[test]
fn act_binary_from_the_local_override_and_relative_to_the_repo() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);
    write_script(
        &repo.path().join("tools"),
        "act",
        r#"echo "act version 1.2.3""#,
    );
    repo.write_config("[act]\nbinary = \"/nonexistent/act\"\n");
    repo.write_local_config("[act]\nbinary = \"tools/act\"\n");

    // Relative paths resolve against the worktree root, also from a subdirectory.
    let sub = repo.path().join("sub dir");
    std::fs::create_dir_all(&sub).unwrap();
    let run = repo.land_with(&sub, &["doctor"], &[("PATH", path.to_str().unwrap())]);
    run.assert_success();
    assert!(
        line(&run, "act").contains("act version 1.2.3"),
        "{}",
        run.stdout
    );
}

#[test]
fn configured_act_binary_that_does_not_exist_fails() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);
    write_script(&path, "act", FAKE_ACT); // on PATH, but the config points elsewhere
    repo.write_config("[act]\nbinary = \"/nonexistent/dir/act\"\n");

    let run = doctor(&repo, &path);
    run.assert_status(1);
    assert!(line(&run, "act").starts_with("FAIL"), "{}", run.stdout);
    assert!(
        line(&run, "act").contains("/nonexistent/dir/act"),
        "{}",
        run.stdout
    );
}

#[test]
fn act_that_exists_but_is_broken_fails() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(&path, "docker", FAKE_DOCKER);
    write_script(&path, "act", "echo 'boom' >&2; exit 5");

    let run = doctor(&repo, &path);
    run.assert_status(1);
    assert!(line(&run, "act").starts_with("FAIL"), "{}", run.stdout);
    assert!(line(&run, "act").contains("exit 5: boom"), "{}", run.stdout);
}

#[test]
fn missing_git_is_a_clear_error() {
    let repo = TestRepo::new();
    let empty = repo.root().join("empty bin");
    std::fs::create_dir_all(&empty).unwrap();
    let run = repo.land_with(
        repo.path(),
        &["doctor"],
        &[("PATH", empty.to_str().unwrap())],
    );
    run.assert_status(4);
    assert_eq!(
        run.stderr.trim_end(),
        "git-land: error: `git` was not found on PATH"
    );
}
