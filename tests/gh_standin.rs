//! Self-tests of the `gh` stand-in (`tests/standins/gh`): it has to behave
//! like the real CLI where the client depends on it, or the client tests
//! prove nothing.

mod common;
mod handoff_support;

use common::TestRepo;
use handoff_support::{remote_sha, Gh};
use serde_json::{json, Value};

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|err| panic!("not JSON ({err}): {text:?}"))
}

fn create(gh: &Gh, head: &str) -> common::Run {
    gh.run(&[
        "pr", "create", "--base", "develop", "--head", head, "--title", "A title", "--body",
        "A body",
    ])
}

#[test]
fn version_works_without_a_state_directory() {
    let run = std::process::Command::new(common::gh_standin())
        .arg("--version")
        .env_remove("GH_STANDIN_DIR")
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(String::from_utf8_lossy(&run.stdout).starts_with("gh version "));

    let other = std::process::Command::new(common::gh_standin())
        .args(["pr", "list"])
        .env_remove("GH_STANDIN_DIR")
        .output()
        .unwrap();
    assert_eq!(other.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&other.stderr).contains("GH_STANDIN_DIR"));
}

#[test]
fn runs_from_a_path_with_spaces_and_without_python_on_path() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    assert!(gh.bin.to_str().unwrap().contains(' '));
    let path = common::isolated_path_dir(&repo.root().join("only git"));
    let run = std::process::Command::new(&gh.bin)
        .args(["auth", "status"])
        .env("GH_STANDIN_DIR", &gh.dir)
        .env("PATH", &path)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(String::from_utf8_lossy(&run.stdout).contains("Logged in to github.com"));
}

#[test]
fn every_call_is_logged_with_argv_and_cwd() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    assert!(gh.calls().is_empty());
    gh.run(&["auth", "status"]).assert_success();
    create(&gh, "agent/x has spaces").assert_success();
    gh.run(&["nonsense", "command"]).assert_status(2);
    let calls = gh.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0], ["auth", "status"]);
    assert_eq!(calls[1][5], "agent/x has spaces");
    assert_eq!(gh.count(&["pr", "create"]), 1);
    assert_eq!(gh.count(&["pr"]), 1);
    let raw = std::fs::read_to_string(gh.dir.join("calls.jsonl")).unwrap();
    let first = parse(raw.lines().next().unwrap());
    assert!(first["cwd"].as_str().unwrap().starts_with('/'));
    assert!(first["ts"].as_f64().unwrap() > 1.0e9);
}

#[test]
fn concurrent_calls_do_not_lose_log_lines_or_numbers() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    let threads: Vec<_> = (0..12)
        .map(|i| {
            let (bin, dir) = (gh.bin.clone(), gh.dir.clone());
            std::thread::spawn(move || {
                let head = format!("agent/{i}");
                let output = std::process::Command::new(bin)
                    .args([
                        "pr", "create", "--base", "develop", "--head", &head, "--title", "t",
                        "--body", "b",
                    ])
                    .env("GH_STANDIN_DIR", dir)
                    .output()
                    .unwrap();
                assert!(output.status.success());
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(gh.calls().len(), 12);
    let mut numbers: Vec<u64> = gh
        .prs()
        .iter()
        .map(|pr| pr["number"].as_u64().unwrap())
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, (1..=12).collect::<Vec<u64>>());
}

#[test]
fn auth_failure_is_scripted_and_blocks_api_commands() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({"auth": {"ok": false}}));
    let status = gh.run(&["auth", "status"]);
    status.assert_status(1);
    assert!(
        status.stderr.contains("not logged into any GitHub hosts"),
        "{}",
        status.stderr
    );
    gh.run(&["auth", "token"]).assert_status(1);
    let create = create(&gh, "agent/x");
    create.assert_status(4);
    assert!(create.stderr.contains("gh auth login"), "{}", create.stderr);
    assert!(gh.prs().is_empty());

    gh.script(json!({"auth": {"ok": true, "user": "octo-bot"}}));
    let status = gh.run(&["auth", "status"]);
    status.assert_success();
    assert!(status.stdout.contains("account octo-bot"));
    let token = gh.run(&["auth", "token"]);
    token.assert_success();
    assert!(token.stdout.starts_with("gho_"));
}

#[test]
fn pr_create_prints_the_url_and_refuses_a_second_pr_for_the_head() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({"repo": "acme/widgets"}));
    let first = create(&gh, "land/batch-1");
    first.assert_success();
    assert_eq!(first.stdout, "https://github.com/acme/widgets/pull/1\n");

    let again = create(&gh, "land/batch-1");
    again.assert_status(1);
    assert_eq!(
        again.stderr,
        "a pull request for branch \"land/batch-1\" into branch \"develop\" already exists:\n\
         https://github.com/acme/widgets/pull/1\n"
    );
    assert_eq!(again.stdout, "");

    let other = create(&gh, "land/batch-2");
    assert_eq!(other.stdout, "https://github.com/acme/widgets/pull/2\n");
    assert_eq!(gh.prs().len(), 2);
}

#[test]
fn pr_create_reads_the_body_from_stdin_or_a_file_and_checks_labels() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    let body = "line one\n| a | b |\n`code` @someone \"quoted\" $HOME\n";
    let args = [
        "pr",
        "create",
        "--base",
        "develop",
        "--head",
        "agent/x",
        "--title",
        "T",
        "--body-file",
        "-",
        "--label",
        "land:x",
    ];
    let missing = gh.run_with_stdin(&args, Some(body));
    missing.assert_status(1);
    assert!(
        missing
            .stderr
            .contains("could not add label: 'land:x' not found"),
        "{}",
        missing.stderr
    );
    assert!(gh.prs().is_empty());

    gh.run(&[
        "label",
        "create",
        "land:x",
        "--color",
        "ededed",
        "--description",
        "why",
    ])
    .assert_success();
    let duplicate = gh.run(&["label", "create", "land:x"]);
    duplicate.assert_status(1);
    assert!(duplicate.stderr.contains("already exists; use `--force`"));
    gh.run(&["label", "create", "land:x", "--force", "--color", "ff0000"])
        .assert_success();
    assert_eq!(gh.state()["labels"]["land:x"]["color"], "ff0000");

    gh.run_with_stdin(&args, Some(body)).assert_success();
    let file = repo.root().join("a body.md");
    std::fs::write(&file, "from a file\n").unwrap();
    gh.run(&[
        "pr",
        "create",
        "-B",
        "develop",
        "-H",
        "agent/y",
        "-t",
        "T2",
        "-F",
        file.to_str().unwrap(),
    ])
    .assert_success();
    let prs = gh.prs();
    assert_eq!(prs[0]["body"], body);
    assert_eq!(prs[0]["labels"], json!(["land:x"]));
    assert_eq!(prs[1]["body"], "from a file\n");

    let unknown = gh.run(&["pr", "create", "--base", "develop", "--frobnicate"]);
    unknown.assert_status(1);
    assert!(unknown.stderr.contains("unknown flag: --frobnicate"));
}

#[test]
fn pr_view_and_list_have_gh_json_shapes() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    create(&gh, "land/batch-1").assert_success();
    create(&gh, "agent/x").assert_success();
    gh.run(&["pr", "close", "2", "--comment", "bye"])
        .assert_success();

    let view = gh.run(&[
        "pr",
        "view",
        "1",
        "--json",
        "number,url,state,title,headRefName,headRefOid,baseRefName,mergeCommit,mergedAt",
    ]);
    view.assert_success();
    let pr = parse(&view.stdout);
    assert_eq!(pr["number"], 1);
    assert_eq!(pr["state"], "OPEN");
    assert_eq!(pr["headRefName"], "land/batch-1");
    assert_eq!(pr["baseRefName"], "develop");
    assert_eq!(pr["mergeCommit"], Value::Null);
    assert_eq!(pr["mergedAt"], Value::Null);
    assert_eq!(
        pr.as_object().unwrap().len(),
        9,
        "only the fields asked for"
    );

    // By branch and by URL too.
    let by_branch = parse(
        &gh.run(&["pr", "view", "agent/x", "--json", "number,state"])
            .stdout,
    );
    assert_eq!(by_branch, json!({"number": 2, "state": "CLOSED"}));
    let url = "https://github.com/standin/repo/pull/1";
    let by_url = parse(&gh.run(&["pr", "view", url, "--json", "number"]).stdout);
    assert_eq!(by_url["number"], 1);

    let list = |args: &[&str]| -> Vec<u64> {
        let mut full = vec!["pr", "list", "--json", "number"];
        full.extend_from_slice(args);
        parse(&gh.run(&full).stdout)
            .as_array()
            .unwrap()
            .iter()
            .map(|pr| pr["number"].as_u64().unwrap())
            .collect()
    };
    assert_eq!(list(&[]), [1], "open is the default");
    assert_eq!(list(&["--state", "all"]), [2, 1], "newest first");
    assert_eq!(list(&["--state", "closed"]), [2]);
    assert_eq!(
        list(&["--head", "agent/x", "--state", "open"]),
        [] as [u64; 0]
    );
    assert_eq!(list(&["--head", "agent/x", "--state", "all"]), [2]);
    assert_eq!(list(&["--head", "nope"]), [] as [u64; 0]);

    let bad = gh.run(&["pr", "view", "1", "--json", "number,nonsense"]);
    bad.assert_status(1);
    assert!(bad.stderr.contains("Unknown JSON field: \"nonsense\""));
    let missing = gh.run(&["pr", "view", "99", "--json", "number"]);
    missing.assert_status(1);
    assert!(missing
        .stderr
        .contains("Could not resolve to a PullRequest"));
    let none = gh.run(&["pr", "view", "no/such-branch", "--json", "number"]);
    none.assert_status(1);
    assert!(none
        .stderr
        .contains("no pull requests found for branch \"no/such-branch\""));
}

#[test]
fn checks_follow_the_script_poll_by_poll_with_gh_exit_codes() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({
        "rules": [
            {"head": "land/batch-*", "checks": [
                [],
                [{"name": "test", "state": "IN_PROGRESS"}, {"name": "lint", "state": "SUCCESS"}],
                [{"name": "test", "state": "FAILURE", "workflow": "ci", "seconds": 90},
                 {"name": "lint", "state": "SUCCESS"},
                 {"name": "mac", "state": "SKIPPED"}]
            ]},
            {"head": "*", "checks": [{"only": "SUCCESS"}]}
        ]
    }));
    create(&gh, "land/batch-1").assert_success();
    create(&gh, "agent/other").assert_success();
    let fields = "name,state,bucket,workflow,event,link,startedAt,completedAt";

    let none = gh.run(&["pr", "checks", "1", "--json", fields]);
    none.assert_status(1);
    assert_eq!(none.stdout, "");
    assert_eq!(
        none.stderr,
        "no checks reported on the 'land/batch-1' branch\n"
    );

    let pending = gh.run(&["pr", "checks", "1", "--json", fields]);
    pending.assert_status(8);
    let checks = parse(&pending.stdout);
    assert_eq!(checks[0]["name"], "test");
    assert_eq!(checks[0]["state"], "IN_PROGRESS");
    assert_eq!(checks[0]["bucket"], "pending");
    assert_eq!(checks[0]["completedAt"], "0001-01-01T00:00:00Z");
    assert_eq!(checks[1]["bucket"], "pass");

    for _ in 0..2 {
        // The last poll repeats.
        let failed = gh.run(&["pr", "checks", "1", "--json", fields]);
        failed.assert_status(1);
        let checks = parse(&failed.stdout);
        assert_eq!(checks[0]["bucket"], "fail");
        assert_eq!(checks[0]["startedAt"], "2026-01-01T00:00:00Z");
        assert_eq!(checks[0]["completedAt"], "2026-01-01T00:01:30Z");
        assert_eq!(checks[2]["bucket"], "skipping");
        assert_eq!(checks[0].as_object().unwrap().len(), 8);
    }

    // The other PR has its own rule and its own poll counter.
    let green = gh.run(&["pr", "checks", "2", "--json", "name,bucket"]);
    green.assert_success();
    assert_eq!(
        parse(&green.stdout),
        json!([{"name": "only", "bucket": "pass"}])
    );
}

#[test]
fn merge_without_a_remote_only_records() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    create(&gh, "land/batch-1").assert_success();
    let no_method = gh.run(&["pr", "merge", "1"]);
    no_method.assert_status(1);
    assert!(no_method
        .stderr
        .contains("--merge, --rebase, or --squash required"));
    gh.run(&["pr", "merge", "1", "--squash"]).assert_status(1);

    gh.run(&["pr", "merge", "1", "--merge"]).assert_success();
    let pr = parse(
        &gh.run(&["pr", "view", "1", "--json", "state,mergeCommit,mergedAt"])
            .stdout,
    );
    assert_eq!(pr["state"], "MERGED");
    assert_eq!(pr["mergeCommit"], Value::Null);
    assert!(pr["mergedAt"].is_string());

    let again = gh.run(&["pr", "merge", "1", "--merge"]);
    again.assert_success();
    assert!(again.stderr.contains("was already merged"));
    let close = gh.run(&["pr", "close", "1"]);
    close.assert_status(1);
    assert!(close.stderr.contains("already merged"));
}

#[test]
fn merge_makes_a_real_merge_commit_in_the_bare_remote() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let gh = Gh::new(&repo);
    gh.script(json!({"remote": origin}));
    let develop_before = repo.sha("develop");

    // gh refuses a PR whose head is not on GitHub.
    let early = create(&gh, "agent/x");
    early.assert_status(1);
    assert!(
        early.stderr.contains("Head ref must be a branch"),
        "{}",
        early.stderr
    );

    let head = repo.branch("agent/x", &[("x.txt", "x\n")]);
    repo.git(&["push", "--quiet", "origin", "agent/x"]);
    create(&gh, "agent/x").assert_success();
    let view = parse(&gh.run(&["pr", "view", "1", "--json", "headRefOid"]).stdout);
    assert_eq!(view["headRefOid"], head.as_str());

    let wrong = gh.run(&[
        "pr",
        "merge",
        "1",
        "--merge",
        "--match-head-commit",
        &develop_before,
    ]);
    wrong.assert_status(1);
    assert!(wrong.stderr.contains("Head branch was modified"));
    assert_eq!(
        remote_sha(&repo, &origin, "develop").unwrap(),
        develop_before
    );

    gh.run(&[
        "pr",
        "merge",
        "1",
        "--merge",
        "--match-head-commit",
        &head,
        "--delete-branch",
    ])
    .assert_success();
    let merged = remote_sha(&repo, &origin, "develop").unwrap();
    let parents = repo.git_in(&origin, &["rev-list", "--parents", "-n", "1", "develop"]);
    assert_eq!(parents, format!("{merged} {develop_before} {head}"));
    let subject = repo.git_in(&origin, &["log", "-1", "--format=%s", "develop"]);
    assert_eq!(subject, "Merge pull request #1 from standin/agent/x");
    assert_eq!(
        repo.git_in(&origin, &["show", "develop:x.txt"]),
        "x",
        "the branch's content landed"
    );
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    let pr = parse(
        &gh.run(&["pr", "view", "1", "--json", "state,mergeCommit"])
            .stdout,
    );
    assert_eq!(pr["mergeCommit"]["oid"], merged.as_str());
}

#[test]
fn merge_conflicts_and_scripted_merge_behaviour() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let gh = Gh::new(&repo);
    gh.script(json!({
        "remote": origin,
        "rules": [
            {"head": "agent/protected", "merge": {"require_green": true},
             "checks": [{"ci": "PENDING"}, {"ci": "SUCCESS"}]},
            {"head": "agent/broken", "merge": {"error": "GraphQL: boom (mergePullRequest)"}}
        ]
    }));
    // Two branches that change the same line.
    repo.branch("agent/a", &[("README.md", "a\n")]);
    repo.branch("agent/b", &[("README.md", "b\n")]);
    repo.branch("agent/protected", &[("p.txt", "p\n")]);
    repo.branch("agent/broken", &[("q.txt", "q\n")]);
    repo.git(&[
        "push",
        "--quiet",
        "origin",
        "agent/a",
        "agent/b",
        "agent/protected",
        "agent/broken",
    ]);
    for head in ["agent/a", "agent/b", "agent/protected", "agent/broken"] {
        create(&gh, head).assert_success();
    }
    gh.run(&["pr", "merge", "1", "--merge"]).assert_success();
    let conflict = gh.run(&["pr", "merge", "2", "--merge"]);
    conflict.assert_status(1);
    assert!(
        conflict.stderr.contains("is not mergeable"),
        "{}",
        conflict.stderr
    );

    // Branch protection: no merge before green, auto-merge waits for it.
    let early = gh.run(&["pr", "merge", "3", "--merge"]);
    early.assert_status(1);
    assert!(early
        .stderr
        .contains("base branch policy prohibits the merge"));
    let auto = gh.run(&["pr", "merge", "3", "--merge", "--auto"]);
    auto.assert_success();
    assert!(auto.stderr.contains("will be automatically merged"));
    let state = |n: &str| {
        parse(
            &gh.run(&["pr", "view", n, "--json", "state,autoMergeRequest"])
                .stdout,
        )
    };
    assert_eq!(state("3")["state"], "OPEN");
    assert!(state("3")["autoMergeRequest"].is_object());
    gh.run(&["pr", "checks", "3", "--json", "name"])
        .assert_status(8);
    assert_eq!(state("3")["state"], "OPEN");
    gh.run(&["pr", "checks", "3", "--json", "name"])
        .assert_success();
    assert_eq!(state("3")["state"], "MERGED", "auto-merge fired on green");
    assert_eq!(repo.git_in(&origin, &["show", "develop:p.txt"]), "p");

    let broken = gh.run(&["pr", "merge", "4", "--merge"]);
    broken.assert_status(1);
    assert_eq!(broken.stderr, "GraphQL: boom (mergePullRequest)\n");
}

#[test]
fn failures_can_be_injected_before_or_after_the_effect() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({
        "fail": [
            {"command": "pr create", "head": "agent/lost", "times": 1, "after_effect": true,
             "stderr": "connection reset"},
            {"command": "pr create", "head": "agent/never", "stderr": "nope", "exit": 3},
            {"command": "pr checks", "times": 2, "stderr": "HTTP 502"}
        ]
    }));
    // The PR is created, but the caller is told it failed.
    let lost = create(&gh, "agent/lost");
    lost.assert_status(1);
    assert_eq!(lost.stderr, "connection reset\n");
    assert_eq!(lost.stdout, "");
    assert_eq!(gh.prs().len(), 1);
    let retry = create(&gh, "agent/lost");
    retry.assert_status(1);
    assert!(retry.stderr.contains("already exists"));

    for _ in 0..3 {
        create(&gh, "agent/never").assert_status(3);
    }
    assert_eq!(gh.prs().len(), 1);

    for _ in 0..2 {
        let checks = gh.run(&["pr", "checks", "1", "--json", "name"]);
        checks.assert_status(1);
        assert_eq!(checks.stderr, "HTTP 502\n");
    }
    let after = gh.run(&["pr", "checks", "1", "--json", "name"]);
    assert!(after.stderr.contains("no checks reported"));
}

#[test]
fn edit_adds_labels_and_close_closes() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({"labels": ["existing"]}));
    create(&gh, "agent/x").assert_success();
    gh.run(&["pr", "edit", "1", "--add-label", "existing"])
        .assert_success();
    gh.run(&["pr", "edit", "1", "--add-label", "existing"])
        .assert_success();
    let unknown = gh.run(&["pr", "edit", "1", "--add-label", "nope"]);
    unknown.assert_status(1);
    assert!(unknown.stderr.contains("'nope' not found"));
    let labels = parse(&gh.run(&["pr", "view", "1", "--json", "labels"]).stdout);
    assert_eq!(labels, json!({"labels": [{"name": "existing"}]}));

    gh.run(&["pr", "close", "1"]).assert_success();
    let merge = gh.run(&["pr", "merge", "1", "--merge"]);
    merge.assert_status(1);
    assert!(merge.stderr.contains("is closed"));
    // A closed PR does not stop a new one for the same head.
    create(&gh, "agent/x").assert_success();
}

#[test]
fn run_list_replays_scripted_runs() {
    let repo = TestRepo::new();
    let gh = Gh::new(&repo);
    gh.script(json!({"runs": [
        {"headBranch": "land/batch-1", "startedAt": "2026-01-01T00:00:00Z",
         "updatedAt": "2026-01-01T00:07:00Z"},
        {"headBranch": "develop", "event": "push"}
    ]}));
    let runs = parse(
        &gh.run(&[
            "run",
            "list",
            "--branch",
            "land/batch-1",
            "--json",
            "headBranch,startedAt,updatedAt,conclusion,status",
        ])
        .stdout,
    );
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(runs[0]["updatedAt"], "2026-01-01T00:07:00Z");
    assert_eq!(runs[0]["conclusion"], "success");
}
