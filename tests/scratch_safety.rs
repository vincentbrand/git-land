//! Scratch checkouts lie inside the user's git directory. Whatever happens
//! to one, git must not fall back to the repository around it; and kinds
//! of repositories a plain `git clone` trips over must work, or say
//! plainly why they do not.

mod common;
mod worker_support;

use common::{act_standin, find_on_path, toml_str, TestRepo};
use git_land::worktree::Scratch;
use worker_support::{context, context_in, repo_fingerprint, scratch_dirs};

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Run tests
        run: ./run-tests.sh
";

fn act_config() -> String {
    format!(
        "[act]\nbinary = {}\nmachine_lock = false\n[act.platforms]\n\"ubuntu-latest\" = \"node:22-trixie-slim\"\n",
        toml_str(act_standin())
    )
}

#[test]
fn git_in_a_broken_scratch_checkout_never_reaches_the_users_repository() {
    let repo = TestRepo::new();
    repo.add_origin();
    let sha = repo.branch("agent/a", &[("a.txt", "a\n")]);
    let ctx = context(&repo);
    let scratch = Scratch::create(&ctx, &sha).unwrap();
    let before = repo_fingerprint(&repo);

    // As when it is being deleted: `.git` is gone or not a repository any
    // more, the directory is still there.
    std::fs::remove_dir_all(scratch.path().join(".git")).unwrap();
    for half in [false, true] {
        if half {
            std::fs::create_dir_all(scratch.path().join(".git/objects")).unwrap();
        }
        for git in [scratch.git(), ctx.git_in(scratch.path())] {
            for args in [
                &["for-each-ref", "refs/heads/"][..],
                &["update-ref", "-d", "refs/heads/agent/a"],
                &["remote", "remove", "origin"],
                &["config", "--local", "user.name", "git-land"],
                &["rev-parse", "HEAD"],
            ] {
                assert!(git.run(args).is_err(), "{args:?} found a repository");
            }
        }
    }
    assert_eq!(repo_fingerprint(&repo), before);
    scratch.remove().unwrap();

    // In a subdirectory as well; and elsewhere `git_in` is an ordinary git.
    let scratch = Scratch::create(&ctx, &sha).unwrap();
    std::fs::create_dir_all(scratch.path().join("sub")).unwrap();
    let inside = ctx.git_in(&scratch.path().join("sub"));
    assert_eq!(inside.rev_parse("HEAD").unwrap(), sha);
    assert_eq!(
        ctx.git_in(repo.path()).rev_parse("HEAD").unwrap(),
        repo.sha("develop")
    );
}

#[test]
fn a_scratch_checkout_does_not_depend_on_the_users_clone_settings() {
    let repo = TestRepo::new();
    repo.commit_file(
        repo.path(),
        ".github/workflows/ci.yml",
        WORKFLOW,
        "workflow",
    );
    repo.write_local_config(&act_config());
    let run = repo.land_with(
        repo.path(),
        &["check", "develop"],
        &[
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "clone.defaultRemoteName"),
            ("GIT_CONFIG_VALUE_0", "upstream"),
            ("GIT_CONFIG_KEY_1", "clone.rejectShallow"),
            ("GIT_CONFIG_VALUE_1", "true"),
            ("ACT_STANDIN_SCENARIO", "auto-pass"),
        ],
    );
    run.assert_success();
}

#[test]
fn a_shallow_clone_can_check_out_a_target_no_local_branch_leads_to() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let shallow = repo.root().join("shallow clone");
    repo.git(&[
        "clone",
        "--quiet",
        "--depth",
        "1",
        &format!("file://{}", origin.display()),
        shallow.to_str().unwrap(),
    ]);
    // The target moves on, and only the remote-tracking ref knows.
    let ahead = repo.commit_file(repo.path(), "new.txt", "new\n", "ahead");
    repo.git(&["push", "--quiet", "origin", "develop"]);
    repo.git_in(&shallow, &["fetch", "--quiet"]);

    let ctx = context_in(&shallow);
    let scratch = Scratch::create(&ctx, &ahead).unwrap();
    assert_eq!(scratch.git().rev_parse("HEAD").unwrap(), ahead);
    assert!(scratch.path().join("new.txt").is_file());
    scratch.git().run(["fsck", "--connectivity-only"]).unwrap();
    scratch.remove().unwrap();

    let run = repo.land_in(&shallow, &["doctor"]);
    assert!(run.stdout.contains("shallow clone"), "{}", run.stdout);
}

#[test]
fn a_partial_clone_says_what_is_missing_and_how_to_complete_it() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    repo.git_in(&origin, &["config", "uploadpack.allowFilter", "true"]);
    let partial = repo.root().join("partial clone");
    repo.git(&[
        "clone",
        "--quiet",
        "--filter=blob:none",
        &format!("file://{}", origin.display()),
        partial.to_str().unwrap(),
    ]);
    let here = repo.sha("develop");
    let ahead = repo.commit_file(repo.path(), "new.txt", "new\n", "ahead");
    repo.git(&["push", "--quiet", "origin", "develop"]);
    repo.git_in(&partial, &["fetch", "--quiet"]);

    let ctx = context_in(&partial);
    // What is here works.
    Scratch::create(&ctx, &here).unwrap().remove().unwrap();
    let err = Scratch::create(&ctx, &ahead).unwrap_err().to_string();
    assert!(err.contains("1 files of"), "{err}");
    assert!(err.contains("partial clone"), "{err}");
    let state = partial.join(".git/land/worktrees");
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
    let run = repo.land_in(&partial, &["doctor"]);
    assert!(run.stdout.contains("partial clone"), "{}", run.stdout);

    // The advice works.
    repo.git_in(
        &partial,
        &["config", "--unset-all", "remote.origin.partialclonefilter"],
    );
    repo.git_in(&partial, &["fetch", "--quiet", "--refetch", "origin"]);
    Scratch::create(&ctx, &ahead).unwrap().remove().unwrap();
}

#[test]
fn git_lfs_files_have_their_content_in_a_scratch_checkout() {
    if find_on_path("git-lfs").is_none() {
        eprintln!("git-lfs is not installed: skipped");
        return;
    }
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let global = repo.root().join("global gitconfig");
    std::fs::write(
        &global,
        "[filter \"lfs\"]\n clean = git-lfs clean -- %f\n smudge = git-lfs smudge -- %f\n process = git-lfs filter-process\n required = true\n[user]\n name = T\n email = t@example.invalid\n",
    )
    .unwrap();
    let env = [("GIT_CONFIG_GLOBAL", global.to_str().unwrap())];
    let git = |args: &[&str]| {
        let output = repo
            .git_command(repo.path())
            .envs(env)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    repo.write_files(
        repo.path(),
        &[
            (
                ".gitattributes",
                "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            ),
            ("model.bin", "the real content\n"),
            (".github/workflows/ci.yml", WORKFLOW),
        ],
    );
    git(&["add", "-A"]);
    git(&["commit", "--quiet", "-m", "lfs"]);
    let pointer = repo.git(&["cat-file", "-p", "HEAD:model.bin"]);
    assert!(pointer.contains("git-lfs"), "{pointer}");
    git(&["push", "--quiet", "origin", "develop"]);
    git(&["lfs", "push", "origin", "develop"]);

    // Green only with the content, red with a pointer.
    let rules = repo.root().join("rules.json");
    std::fs::write(
        &rules,
        r#"{"rules": [{"when": {"file_contains": {"path": "model.bin", "text": "the real content"}}, "scenario": "auto-pass"}], "default": "auto-fail"}"#,
    )
    .unwrap();
    repo.write_local_config(
        &act_config().replace("[act.platforms]", "cache = false\n[act.platforms]"),
    );
    let check = || {
        repo.land_with(
            repo.path(),
            &["check", "develop"],
            &[env[0], ("ACT_STANDIN_RULES", rules.to_str().unwrap())],
        )
    };
    check().assert_success();
    // The content is only on the remote, as after `git fetch`.
    std::fs::remove_dir_all(repo.common_dir().join("lfs/objects")).unwrap();
    check().assert_success();
    // And nowhere at all: said plainly, with what to do.
    std::fs::remove_dir_all(repo.common_dir().join("lfs/objects")).unwrap();
    std::fs::remove_dir_all(origin.join("lfs")).unwrap();
    let run = check();
    run.assert_status(4);
    assert!(run.stderr.contains("git lfs fetch"), "{}", run.stderr);
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_commit_that_uses_submodules_is_unknown_and_not_red_or_green() {
    let repo = TestRepo::new();
    let sub = TestRepo::new();
    repo.write_local_config(&act_config());
    repo.commit_file(
        repo.path(),
        ".github/workflows/ci.yml",
        WORKFLOW,
        "workflow",
    );
    repo.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        sub.path().to_str().unwrap(),
        "vendor/sub",
    ]);
    repo.git(&["commit", "--quiet", "-m", "add a submodule"]);

    let check = |scenario: &str| {
        repo.land_with(
            repo.path(),
            &["check", "develop", "--json"],
            &[
                ("ACT_STANDIN_SCENARIO", scenario),
                ("GIT_LAND_NO_CACHE", "1"),
            ],
        )
    };
    // Nothing asks for the submodule: GitHub's checkout leaves it empty as
    // well, and the verdict counts.
    check("auto-pass").assert_status(0);
    check("auto-fail").assert_status(1);

    repo.commit_file(
        repo.path(),
        ".github/workflows/ci.yml",
        &WORKFLOW.replace(
            "      - uses: actions/checkout@v4\n",
            "      - uses: actions/checkout@v4\n        with:\n          submodules: true\n",
        ),
        "use the submodule",
    );
    for scenario in ["auto-pass", "auto-fail"] {
        let run = check(scenario);
        run.assert_status(2);
        assert!(run.stdout.contains("submodules-missing"), "{}", run.stdout);
        assert!(run.stdout.contains("vendor/sub"), "{}", run.stdout);
    }
}
