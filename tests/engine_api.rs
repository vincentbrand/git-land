//! The engine as the other plans call it: `check_commit` in a checkout
//! they made, the cache by tree, and the plan-06 hook (skip list, drift
//! demotion). In-process, with the stand-in for `act`; the scenario is the
//! committed `.act-scenario` file, so no environment is involved.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{act_standin, toml_str, TestRepo};
use git_land::clock::Clock;
use git_land::engine::{self, CheckOptions, JobStatus, Verdict};
use git_land::Context;

const WORKFLOW: &str = "name: CI
on: [pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: ./lint.sh
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
";

fn repo_with(scenario: &str) -> (TestRepo, Context) {
    let repo = TestRepo::new();
    repo.commit_files(
        repo.path(),
        &[
            (".github/workflows/ci.yml", WORKFLOW),
            (".act-scenario", scenario),
            (".gitignore", "build/\n"),
        ],
        "workflow and scenario",
    );
    repo.write_local_config(&format!(
        "[act]\nbinary = {}\nmachine_lock = false\n[act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
        toml_str(act_standin())
    ));
    let ctx = Context::discover(repo.path(), Clock::system()).unwrap();
    (repo, ctx)
}

/// How often act was really started: every run leaves a log with its
/// command line.
fn runs(repo: &TestRepo) -> usize {
    std::fs::read_dir(repo.state_dir().join("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains("\n# command: "))
        })
        .count()
}

fn no_override(_: &str, _: &str) -> git_land::Result<Option<String>> {
    Ok(None)
}

#[test]
fn a_dirty_checkout_is_an_error_not_a_verdict() {
    // Hazard 14: act copies modified and untracked files into the job.
    let (repo, ctx) = repo_with("auto-pass\n");
    let head = repo.sha("HEAD");
    let opts = CheckOptions::default();
    let check = |commit: &str, dir: &Path| engine::check_commit(&ctx, dir, commit, &opts);

    repo.write_files(repo.path(), &[("README.md", "# edited\n")]);
    let err = check(&head, repo.path()).unwrap_err().to_string();
    assert!(
        err.contains("not a clean checkout") && err.contains("README.md"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1);
    repo.git(&["checkout", "--quiet", "--", "README.md"]);

    repo.write_files(repo.path(), &[("new dir/untracked file.txt", "x\n")]);
    let err = check(&head, repo.path()).unwrap_err().to_string();
    assert!(
        err.contains("not a clean checkout") && err.contains("untracked file.txt"),
        "{err}"
    );
    std::fs::remove_dir_all(repo.path().join("new dir")).unwrap();

    repo.write_files(repo.path(), &[("staged.txt", "x\n")]);
    repo.git(&["add", "staged.txt"]);
    assert!(check(&head, repo.path()).is_err());
    repo.git(&["rm", "--quiet", "--cached", "staged.txt"]);
    std::fs::remove_file(repo.path().join("staged.txt")).unwrap();

    // Not the commit that is checked out.
    let err = check("HEAD~1", repo.path()).unwrap_err().to_string();
    assert!(err.contains("not at the commit to check"), "{err}");
    assert!(check("no-such-rev", repo.path()).is_err());
    // Not the root of the checkout.
    let err = check(&head, &repo.path().join(".github"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not the root of a checkout"), "{err}");
    assert_eq!(runs(&repo), 0, "nothing ran for any of these");

    // Ignored files are fine: act does not copy them.
    repo.write_files(repo.path(), &[("build/output.bin", "x\n")]);
    let result = check(&head, repo.path()).unwrap();
    assert_eq!(result.verdict, Verdict::Green);
    assert_eq!(result.commit, head);
    assert_eq!(result.tree, repo.git(&["rev-parse", "HEAD^{tree}"]));
    assert!(!result.cached);
    assert!(result.log_path.is_file());
    assert_eq!(runs(&repo), 1);
    // An abbreviated or symbolic name for the same commit works too.
    assert!(check("HEAD", repo.path()).unwrap().cached);
}

#[test]
fn lookup_by_tree() {
    let (repo, ctx) = repo_with("auto-pass\n");
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    assert_eq!(engine::cached_for_tree(&ctx, &tree).unwrap(), None);
    assert!(
        !repo.state_dir().join("state.db").exists(),
        "a lookup creates nothing"
    );
    let checked = engine::check_commit(
        &ctx,
        repo.path(),
        &repo.sha("HEAD"),
        &CheckOptions::default(),
    )
    .unwrap();
    let found = engine::cached_for_tree(&ctx, &tree)
        .unwrap()
        .expect("stored");
    assert!(found.cached);
    assert_eq!(found.verdict, Verdict::Green);
    assert_eq!(found.tree, tree);
    assert_eq!(found.jobs, checked.jobs);
    assert_eq!(found.log_path, checked.log_path);
    assert_eq!(
        engine::cached_for_tree(&ctx, "4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        None
    );
    assert_eq!(runs(&repo), 1);
    // no_cache runs again and replaces the stored result.
    let opts = CheckOptions {
        no_cache: true,
        ..CheckOptions::default()
    };
    let again = engine::check_commit(&ctx, repo.path(), "HEAD", &opts).unwrap();
    assert!(!again.cached);
    assert_eq!(runs(&repo), 2);
    assert_eq!(
        engine::cached_for_tree(&ctx, &tree)
            .unwrap()
            .unwrap()
            .log_path,
        again.log_path
    );
}

#[test]
fn a_cached_green_does_not_survive_a_later_demotion() {
    let (repo, ctx) = repo_with("auto-pass\n");
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    let opts = CheckOptions::default();
    let first = engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &no_override).unwrap();
    assert_eq!(first.verdict, Verdict::Green);
    assert_eq!(runs(&repo), 1);

    // The job is demoted afterwards (drift: green here, red on GitHub).
    let demoted = |file: &str, job: &str| -> git_land::Result<Option<String>> {
        Ok((file == "ci.yml" && job == "test")
            .then(|| "green locally, red on GitHub twice".to_string()))
    };
    let second = engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &demoted).unwrap();
    assert!(second.cached);
    assert_eq!(second.verdict, Verdict::Unknown);
    let test = second
        .jobs
        .iter()
        .find(|job| job.job_id == "ci.yml/test")
        .unwrap();
    assert_eq!(test.verdict, Verdict::Unknown);
    assert_eq!(test.reason_code(), Some("preflight-override"));
    assert_eq!(
        test.reason_text(),
        Some("green locally, red on GitHub twice")
    );
    assert!(!test.is_infrastructure());
    let lint = second
        .jobs
        .iter()
        .find(|job| job.job_id == "ci.yml/lint")
        .unwrap();
    assert_eq!(lint.verdict, Verdict::Green);
    assert_eq!(runs(&repo), 1);
    // The same by tree.
    let by_tree = engine::cached_for_tree_with(&ctx, &tree, &demoted)
        .unwrap()
        .unwrap();
    assert_eq!(by_tree.verdict, Verdict::Unknown);
    // Cleared again: the stored green is back, nothing was overwritten.
    let third = engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &no_override).unwrap();
    assert_eq!((third.cached, third.verdict), (true, Verdict::Green));
}

#[test]
fn overridden_jobs_are_unknown_and_cost_nothing_when_that_is_all_of_them() {
    let (repo, ctx) = repo_with("auto-pass\n");
    let opts = CheckOptions::default();
    let everything = |_: &str, _: &str| -> git_land::Result<Option<String>> {
        Ok(Some("on the skip list: unsupported-runner".to_string()))
    };
    let result = engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &everything).unwrap();
    assert_eq!(result.verdict, Verdict::Unknown);
    assert!(result
        .jobs
        .iter()
        .all(|job| job.reason_code() == Some("preflight-override")));
    assert_eq!(runs(&repo), 0);
    assert!(result.log_path.is_file());

    // One job on the list: act runs once for the rest. The stored result
    // is the one before the list was applied.
    let one = |_: &str, job: &str| -> git_land::Result<Option<String>> {
        Ok((job == "lint").then(|| "on the skip list".to_string()))
    };
    let result = engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &one).unwrap();
    assert_eq!(result.verdict, Verdict::Unknown);
    assert_eq!(result.jobs[0].reason_code(), Some("preflight-override"));
    assert_eq!(result.jobs[1].verdict, Verdict::Green);
    assert_eq!(runs(&repo), 1);
    let cleared =
        engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &no_override).unwrap();
    assert_eq!((cleared.cached, cleared.verdict), (true, Verdict::Green));

    // A hook that fails is an error, not a verdict.
    let broken = |_: &str, _: &str| -> git_land::Result<Option<String>> {
        Err(git_land::Error::other("skip list unreadable"))
    };
    assert!(engine::check_commit_with(&ctx, repo.path(), "HEAD", &opts, &broken).is_err());
}

#[test]
fn an_override_never_hides_a_red() {
    // The skip list and drift take trust away from a green. A step that
    // really failed here stays red: otherwise a branch that fails locally
    // would travel on as "not verified".
    let (repo, ctx) =
        repo_with("{\"jobs\": {\"test\": {\"result\": \"failure\", \"step\": \"Run tests\"}}}\n");
    repo.git(&["mv", ".act-scenario", ".act-scenario.json"]);
    repo.git(&["commit", "--quiet", "-m", "scenario as json"]);
    let all =
        |_: &str, _: &str| -> git_land::Result<Option<String>> { Ok(Some("demoted".to_string())) };
    let only_test = |_: &str, job: &str| -> git_land::Result<Option<String>> {
        Ok((job == "test").then(|| "on the skip list".to_string()))
    };
    let fresh = CheckOptions {
        no_cache: true,
        ..CheckOptions::default()
    };
    let is_red_at_test = |result: &engine::CheckResult| {
        let test = result
            .jobs
            .iter()
            .find(|job| job.job_id == "ci.yml/test")
            .unwrap();
        assert_eq!(result.verdict, Verdict::Red);
        assert_eq!(test.verdict, Verdict::Red);
        assert_eq!(test.reason_code(), Some("step-failed"));
        assert_eq!(test.failed_step.as_deref(), Some("Run tests"));
        assert_eq!(test.status(), JobStatus::Red);
    };
    // A fresh run with the failing job on the skip list.
    let first = engine::check_commit_with(&ctx, repo.path(), "HEAD", &fresh, &only_test).unwrap();
    is_red_at_test(&first);
    assert_eq!(runs(&repo), 1);
    // The stored red, read back with every job overridden: the red stays,
    // the green next to it loses its trust.
    let cached =
        engine::check_commit_with(&ctx, repo.path(), "HEAD", &CheckOptions::default(), &all)
            .unwrap();
    assert!(cached.cached);
    is_red_at_test(&cached);
    let lint = cached
        .jobs
        .iter()
        .find(|job| job.job_id == "ci.yml/lint")
        .unwrap();
    assert_eq!(lint.reason_code(), Some("preflight-override"));
    assert_eq!(lint.verdict, Verdict::Unknown);
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    is_red_at_test(
        &engine::cached_for_tree_with(&ctx, &tree, &all)
            .unwrap()
            .unwrap(),
    );
    assert_eq!(runs(&repo), 1);
}

#[test]
fn the_timeout_option() {
    let (repo, ctx) = repo_with("auto-hang\n");
    let opts = CheckOptions {
        timeout: Some(Duration::from_millis(700)),
        ..CheckOptions::default()
    };
    let started = std::time::Instant::now();
    let result = engine::check_commit(&ctx, repo.path(), "HEAD", &opts).unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(result.verdict, Verdict::Unknown);
    for job in &result.jobs {
        assert_eq!(job.reason_code(), Some("timeout"));
        assert!(job.is_infrastructure());
    }
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    assert_eq!(
        engine::cached_for_tree(&ctx, &tree).unwrap(),
        None,
        "a timeout is never stored"
    );
}

#[test]
fn doctor_notes() {
    use git_land::engine::doctor::{notes, Level};
    let (repo, ctx) = repo_with("auto-pass\n");
    let all = notes(&ctx);
    let find = |name: &str| {
        all.iter()
            .find(|note| note.name == name)
            .unwrap_or_else(|| panic!("no note {name} in {all:?}"))
    };
    assert_eq!(find("act version").level, Level::Ok);
    assert_eq!(find("act version").detail, "act version 0.2.89");
    assert!(all
        .iter()
        .any(|note| note.name == "runner image ubuntu-latest"));
    assert_eq!(find("GitHub token").level, Level::Ok);
    assert_eq!(find("machine lock").level, Level::Warn);

    // No image map, a token passed through, a broken actrc, no act.
    repo.write_local_config("[act]\nbinary = \"/nonexistent/act\"\npass_github_token = true\n");
    repo.commit_file(repo.path(), ".actrc", "--matrix a:b\n", "actrc");
    let ctx = Context::discover(repo.path(), Clock::system()).unwrap();
    let all = notes(&ctx);
    let level = |name: &str| {
        all.iter()
            .find(|note| note.name == name)
            .map(|note| note.level)
    };
    assert_eq!(level("act version"), Some(Level::Fail));
    assert_eq!(level("runner images"), Some(Level::Fail));
    assert_eq!(level("actrc"), Some(Level::Fail));
    assert_eq!(level("GitHub token"), Some(Level::Warn));
    assert_eq!(level("machine lock"), None);
}

/// The tree of a merge exists only in the checkout it was made in. Looked
/// up in the user's repository its workflow files are simply not found,
/// and the images they name were missing from the key.
#[test]
fn the_cache_key_of_a_merge_reads_the_checkout_it_was_made_in() {
    let (_repo, ctx) = repo_with("auto-pass\n");
    let head = ctx.git().rev_parse("HEAD").unwrap();
    let scratch = git_land::worktree::Scratch::create(&ctx, &head).unwrap();
    let git = scratch.git();
    let commit = |container: &str| {
        let text = format!("name: CI\non: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    container: {container}\n    steps:\n      - run: x\n");
        std::fs::write(scratch.path().join(".github/workflows/ci.yml"), text).unwrap();
        git.run(["commit", "--quiet", "-a", "-m", "only here"])
            .unwrap();
        git.tree_of("HEAD").unwrap()
    };
    let key = |git: &git_land::git::Git, tree: &str| {
        engine::cache::key(&ctx, git, tree, "act 1").unwrap()
    };

    let tree = commit("example.invalid/tool:1");
    let text = key(&git, &tree).expect("a key");
    assert!(text.contains("example.invalid/tool:1"), "{text}");
    assert_eq!(key(&ctx.git(), &tree), None, "not known there: no key");
    // An image nobody can name means no key, here as well.
    let computed = commit("${{ matrix.image }}");
    assert_eq!(key(&git, &computed), None);
}
