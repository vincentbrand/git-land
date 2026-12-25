//! The plan 05 checks of `git land doctor`: gh, the hook, and the
//! workflow double-run warning. Run on a PATH the test controls, so the
//! real `gh` is never started.

mod common;
mod handoff_support;

use std::path::PathBuf;

use common::{write_script, Run, TestRepo};
use handoff_support::Gh;
use serde_json::json;

const FAKE_DOCKER: &str = r#"case "$1" in
  --version) echo "Docker version 99.1.2, build fake" ;;
  info) echo "99.1.0" ;;
  *) exit 64 ;;
esac"#;
const FAKE_ACT: &str = r#"[ "$1" = "--version" ] && echo "act version 0.2.99" || exit 64"#;

const GOOD_WORKFLOW: &str = "\
name: ci
on:
  pull_request:
  push:
    branches: [develop, staging, main]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: true
";

/// PATH with git, docker and act, and nothing else (no gh).
fn path_dir(repo: &TestRepo) -> PathBuf {
    let path = common::isolated_path_dir(&repo.root().join("fake bin"));
    write_script(&path, "docker", FAKE_DOCKER);
    write_script(&path, "act", FAKE_ACT);
    path
}

fn doctor(repo: &TestRepo, gh: Option<&Gh>) -> Run {
    let path = path_dir(repo);
    let mut env = vec![("PATH", path.to_str().unwrap().to_string())];
    if let Some(gh) = gh {
        env.push(("GH_STANDIN_DIR", gh.dir.to_str().unwrap().to_string()));
    }
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    repo.land_with(repo.path(), &["doctor"], &env)
}

/// The output lines for one check name.
fn lines<'a>(run: &'a Run, name: &str) -> Vec<&'a str> {
    run.stdout
        .lines()
        .filter(|line| {
            // `<status>  <name padded>  <detail>`: the name is the text
            // between the status word and the next run of two spaces
            // (names such as `act version` hold a single space).
            let rest = line
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest);
            rest.trim_start().split("  ").next().map(str::trim) == Some(name)
        })
        .collect()
}

fn line<'a>(run: &'a Run, name: &str) -> &'a str {
    let found = lines(run, name);
    assert_eq!(
        found.len(),
        1,
        "expected one `{name}` line in:\n{}",
        run.stdout
    );
    found[0]
}

fn workflow(repo: &TestRepo, name: &str, text: &str) {
    repo.write_files(repo.path(), &[(&format!(".github/workflows/{name}"), text)]);
}

#[test]
fn a_fresh_repo_gets_warnings_not_failures() {
    let repo = TestRepo::new();
    let run = doctor(&repo, None);
    run.assert_success();
    assert_eq!(run.stderr, "");
    let gh = line(&run, "gh");
    assert!(gh.starts_with("warn"), "{gh}");
    assert!(gh.contains("`gh` was not found"), "{gh}");
    assert!(gh.contains("handoff.gh_binary"), "{gh}");
    let hook = line(&run, "hook");
    assert!(hook.starts_with("warn"), "{hook}");
    assert!(hook.contains("run `git land init`"), "{hook}");
    let workflows = line(&run, "workflows");
    assert!(workflows.starts_with("warn"), "{workflows}");
    assert!(workflows.contains("no workflow files"), "{workflows}");
    assert!(!repo.state_dir().exists(), "doctor creates nothing");
}

#[test]
fn everything_in_place_is_all_ok() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    // Everything in place includes a runner image for the workflow's label.
    repo.write_config(&format!(
        "[handoff]\ngh_binary = {}\n[act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
        common::toml_str(&gh.bin)
    ));
    workflow(&repo, "ci.yml", GOOD_WORKFLOW);
    repo.land(&["init"]).assert_success();

    let run = doctor(&repo, Some(&gh));
    run.assert_success();
    for name in ["git", "docker", "act", "gh", "hook", "workflows"] {
        assert!(
            line(&run, name).starts_with("ok"),
            "{name}:\n{}",
            run.stdout
        );
    }
    let gh_line = line(&run, "gh");
    assert!(gh_line.contains("gh version"), "{gh_line}");
    assert!(gh_line.contains("logged in"), "{gh_line}");
    assert!(
        !gh_line.contains("gho_"),
        "the token is never printed: {gh_line}"
    );
    assert!(line(&run, "hook").contains("pre-push gate installed"));
    assert!(line(&run, "workflows").contains("1 workflow file(s)"));
    // Only local questions were asked of gh.
    assert_eq!(gh.calls(), [vec!["--version"], vec!["auth", "token"]]);
}

#[test]
fn gh_not_logged_in_is_visible_but_does_not_fail() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.configure(&repo);
    gh.script(json!({"auth": {"ok": false}}));
    let run = doctor(&repo, Some(&gh));
    run.assert_success();
    let gh_line = line(&run, "gh");
    assert!(gh_line.starts_with("warn"), "{gh_line}");
    assert!(gh_line.contains("not logged in"), "{gh_line}");
    assert!(gh_line.contains("gh auth login"), "{gh_line}");
}

#[test]
fn a_broken_gh_is_a_warning() {
    let repo = TestRepo::new();
    let broken = write_script(
        &repo.root().join("broken gh"),
        "gh",
        "echo boom >&2; exit 3",
    );
    repo.write_config(&format!(
        "[handoff]\ngh_binary = {}\n",
        common::toml_str(&broken)
    ));
    let run = doctor(&repo, None);
    run.assert_success();
    let gh_line = line(&run, "gh");
    assert!(gh_line.starts_with("warn"), "{gh_line}");
    assert!(gh_line.contains("exit 3: boom"), "{gh_line}");
}

#[test]
fn hook_states_are_reported() {
    let repo = TestRepo::new();
    let hook_path = repo.common_dir().join("hooks").join("pre-push");
    repo.land(&["init"]).assert_success();
    let ok = doctor(&repo, None);
    assert!(line(&ok, "hook").starts_with("ok"), "{}", ok.stdout);
    assert!(line(&ok, "hook").contains(hook_path.to_str().unwrap()));

    // The same from a linked worktree: one hook for all.
    let worktree = repo.add_worktree("agent one", "agent/one");
    let path = path_dir(&repo);
    let from_worktree = repo.land_with(&worktree, &["doctor"], &[("PATH", path.to_str().unwrap())]);
    assert!(
        line(&from_worktree, "hook").starts_with("ok"),
        "{}",
        from_worktree.stdout
    );

    // Written by another build.
    let script = std::fs::read_to_string(&hook_path).unwrap();
    std::fs::write(
        &hook_path,
        script.replace("GIT_LAND_BIN='", "GIT_LAND_BIN='/old"),
    )
    .unwrap();
    let outdated = doctor(&repo, None);
    outdated.assert_success();
    let hook = line(&outdated, "hook");
    assert!(
        hook.starts_with("warn") && hook.contains("run `git land init` to update"),
        "{hook}"
    );

    // Somebody else's hook, with or without a call to the gate: neither
    // is verified, so neither counts.
    for body in [
        "#!/bin/sh\nexit 0\n",
        "#!/bin/sh\ngit-land hook pre-push \"$@\" || exit 1\nexit 0\n",
    ] {
        std::fs::write(&hook_path, body).unwrap();
        let foreign = doctor(&repo, None);
        let hook = line(&foreign, "hook");
        assert!(
            hook.starts_with("warn") && hook.contains("the push gate is not in place"),
            "{hook}"
        );
        assert!(hook.contains("pre-push.local"), "{hook}");
    }

    // Ours, but git will not run it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&hook_path, &script).unwrap();
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dead = doctor(&repo, None);
        let hook = line(&dead, "hook");
        assert!(
            hook.starts_with("warn") && hook.contains("not executable"),
            "{hook}"
        );
    }
}

#[test]
fn a_relative_hooks_path_covers_one_worktree_only() {
    let repo = TestRepo::new();
    repo.git(&["config", "core.hooksPath", ".githooks"]);
    repo.land(&["init"]).assert_success();
    assert!(repo.path().join(".githooks/pre-push").is_file());
    let run = doctor(&repo, None);
    let hook = line(&run, "hook");
    assert!(hook.starts_with("warn"), "{hook}");
    assert!(hook.contains("covers this worktree only"), "{hook}");
}

#[test]
fn double_runs_are_detected_across_trigger_shapes() {
    let doubles = [
        ("list.yml", "on: [push, pull_request]\njobs: {}\n"),
        ("bare-map.yml", "on:\n  push:\n  pull_request:\njobs: {}\n"),
        (
            "matching-filter.yaml",
            "on:\n  push:\n    branches: [main, 'land/**']\n  pull_request:\n    branches: [develop]\njobs: {}\n",
        ),
        (
            "ignore-filter.yml",
            "on:\n  push:\n    branches-ignore: ['wip/**']\n  pull_request:\njobs: {}\n",
        ),
        ("quoted-on.yml", "\"on\":\n  push: {}\n  pull_request: {}\njobs: {}\n"),
        ("yaml11-on.yml", "true: [push, pull_request]\njobs: {}\n"),
    ];
    let singles = [
        ("good.yml", GOOD_WORKFLOW),
        ("pr-only.yml", "on: pull_request\njobs: {}\n"),
        ("push-only.yml", "on: push\njobs: {}\n"),
        (
            "excluded.yml",
            "on:\n  push:\n    branches: ['**', '!land/**']\n  pull_request:\njobs: {}\n",
        ),
        (
            "tags.yml",
            "on:\n  push:\n    tags: ['v*']\n  pull_request:\njobs: {}\n",
        ),
        (
            "other-base.yml",
            "on:\n  push:\n  pull_request:\n    branches: [main]\njobs: {}\n",
        ),
        (
            "nightly.yml",
            "on:\n  schedule:\n    - cron: '0 3 * * *'\njobs: {}\n",
        ),
    ];
    let repo = TestRepo::new();
    for (name, text) in doubles.iter().chain(&singles) {
        workflow(&repo, name, text);
    }
    workflow(&repo, "broken.yml", "on: [push\n");
    workflow(&repo, "notes.txt", "on: [push, pull_request]\n");

    let run = doctor(&repo, None);
    run.assert_success();
    let found = lines(&run, "workflows");
    for (name, _) in &doubles {
        let hit = found.iter().find(|line| line.contains(&format!("{name}:")));
        let hit = hit.unwrap_or_else(|| panic!("{name} not reported:\n{}", run.stdout));
        assert!(hit.starts_with("warn"), "{hit}");
        assert!(hit.contains("two runs for the same commit"), "{hit}");
        assert!(
            hit.contains("`land/batch-*`") && hit.contains("`develop`"),
            "{hit}"
        );
    }
    // Runs for the batch, but only on push: a local check never sees it.
    let push_only = ["push-only.yml", "other-base.yml"];
    for name in push_only {
        let hit = found.iter().find(|line| line.contains(&format!("{name}:")));
        let hit = hit.unwrap_or_else(|| panic!("{name} not reported:\n{}", run.stdout));
        assert!(hit.contains("a local check does not"), "{hit}");
    }
    for (name, _) in singles.iter().filter(|(name, _)| !push_only.contains(name)) {
        assert!(
            !found.iter().any(|line| line.contains(&format!("{name}:"))),
            "{name} wrongly reported:\n{}",
            run.stdout
        );
    }
    let broken = found
        .iter()
        .find(|line| line.contains("broken.yml:"))
        .unwrap();
    assert!(broken.contains("cannot read the triggers"), "{broken}");
    assert!(!run.stdout.contains("notes.txt"));
    assert_eq!(found.len(), doubles.len() + push_only.len() + 1);
}

#[test]
fn configured_prefix_target_and_directory_are_used() {
    let repo = TestRepo::new();
    repo.write_config(
        "[target]\nbranch = \"main\"\n[handoff]\nbatch_branch_prefix = \"queue/\"\n[act]\nworkflows = \"ci files\"\n",
    );
    repo.write_files(
        repo.path(),
        &[
            (
                "ci files/a.yml",
                "on:\n  push:\n    branches: ['queue/*']\n  pull_request:\n    branches: [main]\n",
            ),
            (
                ".github/workflows/ignored.yml",
                "on: [push, pull_request]\n",
            ),
        ],
    );
    let run = doctor(&repo, None);
    let found = lines(&run, "workflows");
    assert_eq!(found.len(), 1, "{}", run.stdout);
    assert!(
        found[0].contains("a.yml:") && found[0].contains("`queue/*`"),
        "{}",
        found[0]
    );
    assert!(found[0].contains("`main`"), "{}", found[0]);
}

#[test]
fn workflows_that_never_run_for_a_batch_are_a_warning() {
    let repo = TestRepo::new();
    workflow(
        &repo,
        "main-only.yml",
        "on:\n  push:\n    branches: [main]\n  pull_request:\n    branches: [main]\njobs: {}\n",
    );
    let run = doctor(&repo, None);
    let workflows = line(&run, "workflows");
    assert!(workflows.starts_with("warn"), "{workflows}");
    assert!(
        workflows.contains("GitHub would never check a batch"),
        "{workflows}"
    );
}

/// The network can go away in the middle of a call.
#[test]
fn a_gh_that_never_answers_is_stopped() {
    let repo = TestRepo::new();
    let path = path_dir(&repo);
    write_script(
        &path,
        "gh",
        r#"[ "$1" = "--version" ] && echo "gh version 9.9.9" && exit 0
exec sleep 600"#,
    );
    let sleep = common::find_on_path("sleep").unwrap();
    std::os::unix::fs::symlink(sleep, path.join("sleep")).unwrap();
    let started = std::time::Instant::now();
    let run = repo.land_with(
        repo.path(),
        &["doctor"],
        &[
            ("PATH", path.to_str().unwrap()),
            ("GIT_LAND_GH_TIMEOUT_SECONDS", "1"),
        ],
    );
    assert!(started.elapsed().as_secs() < 300, "{:?}", started.elapsed());
    let found = lines(&run, "gh");
    assert!(
        found
            .iter()
            .any(|line| line.contains("no answer within 1 s")),
        "{}",
        run.stdout
    );
}
