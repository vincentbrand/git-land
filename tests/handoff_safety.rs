//! What must never reach the target branch, and whose pull request the
//! tool acts on: regressions of the review of the GitHub side, through the
//! binary with the stand-ins (see `orchestrate.rs`).

mod common;
mod handoff_support;
mod orchestrate_support;

use git_land::engine::Verdict;
use git_land::handoff::orchestrate::EXPECT_LOCAL_JOBS_SECONDS;
use orchestrate_support::{job, script, Land, Opts, NOW, UNKNOWN};
use serde_json::{json, Value};

const AUTO: &str = "auto_merge = true";

fn auto_merging() -> Land {
    Land::new(Opts {
        handoff: AUTO,
        ..Opts::default()
    })
}

/// GitHub answers `checks` for every head, from now on.
fn answers(land: &Land, checks: Value) {
    answers_with(land, checks, json!({}));
}

fn answers_with(land: &Land, checks: Value, more: Value) {
    let mut value = script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [checks]}]}),
    );
    for (key, item) in more.as_object().unwrap() {
        value[key] = item.clone();
    }
    land.gh.script(value);
}

fn outcomes(report: &Value) -> Vec<&str> {
    report["followed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["outcome"].as_str().unwrap())
        .collect()
}

#[track_caller]
fn assert_warns(report: &Value, needle: &str) -> String {
    report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|warning| warning.contains(needle))
        .unwrap_or_else(|| panic!("no warning with {needle:?} in {report}"))
        .to_string()
}

fn merges(land: &Land) -> usize {
    land.gh.count(&["pr", "merge"])
}

// ---- checks of another commit ----------------------------------------------

#[test]
fn green_checks_of_the_commit_before_never_merge_the_new_one() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    let old = land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    // The PR turns green while the agent commits again and adds that.
    // GitHub needs a moment to take in the push: the PR still shows the
    // old commit and its green checks.
    answers_with(&land, json!({"test": "SUCCESS"}), json!({"head_lag": true}));
    let new = land.repo.branch(
        "agent/u",
        &[("more.txt", "more\n"), (".act-scenario.json", UNKNOWN)],
    );
    land.check("agent/u");
    let report = land.step();
    assert_eq!(land.remote_sha("agent/u").unwrap(), new, "{report}");
    assert_eq!(land.pr(1)["headRefOid"], old.as_str());
    assert_eq!(outcomes(&report), ["waiting"], "{report}");
    assert_eq!(merges(&land), 0);

    // It does not become silent when it stays that way.
    let late = land.step_at(NOW + EXPECT_LOCAL_JOBS_SECONDS + 1);
    assert_warns(&late, "not at the commit git land sent");
    assert_eq!(merges(&land), 0);
    assert!(
        land.entry("agent/u")["github"]
            .as_str()
            .unwrap()
            .contains("not at the commit git land sent"),
        "{}",
        land.entry("agent/u")
    );

    // GitHub catches up; the new commit's own checks decide.
    answers(&land, json!({"test": "IN_PROGRESS"}));
    assert_eq!(outcomes(&land.step()), ["waiting"]);
    assert_eq!(merges(&land), 0);
    answers(&land, json!({"test": "SUCCESS"}));
    assert_eq!(land.step()["landed"], json!(["agent/u"]));
}

#[test]
fn red_checks_of_the_commit_before_do_not_fail_the_new_one() {
    let land = Land::new(Opts::default());
    answers(&land, json!({"test": "FAILURE"}));
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    assert_eq!(land.entry("agent/u")["handoff"], "failed");
    answers_with(&land, json!({"test": "FAILURE"}), json!({"head_lag": true}));
    land.repo.branch(
        "agent/u",
        &[("fix.txt", "fix\n"), (".act-scenario.json", UNKNOWN)],
    );
    land.check("agent/u");
    let report = land.step();
    assert_eq!(outcomes(&report), ["waiting"], "{report}");
    assert_eq!(land.entry("agent/u")["handoff"], "pr_open");
}

// ---- whose pull request ------------------------------------------------------

#[test]
fn a_pr_from_a_fork_with_the_same_branch_name_is_not_ours() {
    let land = Land::new(Opts::default());
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"prs": [{"number": 1, "fork": true, "head": "land/batch-1",
                        "headRefOid": "1".repeat(40)}]}),
    );
    land.pooled(&["a"]);
    let run = land.land(&["go"]);
    run.assert_success();
    assert_eq!(land.gh.count(&["pr", "create"]), 1, "{}", run.stdout);
    assert_eq!(land.batch(1)["pr_number"], 2);
    assert!(!run.stdout.contains("/pull/1"), "{}", run.stdout);
    assert!(
        run.stdout
            .contains("waiting for a person to merge https://github.com/standin/repo/pull/2"),
        "{}",
        run.stdout
    );
}

#[test]
fn every_gh_call_names_the_repository_behind_the_push_url() {
    let land = auto_merging();
    land.with_github_url();
    // gh by itself would choose the `upstream` remote.
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"default_repo": "upstream/repo"}),
    );
    land.pooled(&["a"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let run = land.repo.land_with(
        land.repo.path(),
        &["go", "--json"],
        &[
            ("GH_STANDIN_DIR", land.gh.dir.to_str().unwrap()),
            ("ACT_STANDIN_SCENARIO", "auto-pass"),
            ("GIT_LAND_NOW", &NOW.to_string()),
            ("GH_REPO", "upstream/repo"),
        ],
    );
    run.assert_success();
    let report: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        report["handoff"]["landed"],
        json!(["agent/a", "agent/u"]),
        "{report}"
    );
    for call in land.gh.calls() {
        match call[0].as_str() {
            "pr" | "label" => assert!(
                call.windows(2)
                    .any(|pair| pair == ["--repo", "github.com/standin/repo"]),
                "{call:?}"
            ),
            "auth" => assert!(
                call.windows(2)
                    .any(|pair| pair == ["--hostname", "github.com"]),
                "{call:?}"
            ),
            _ => {}
        }
    }
}

#[test]
fn a_recorded_number_that_means_another_pr_now_is_left_alone() {
    let land = Land::new(Opts {
        handoff: "delete_landed_branches = true",
        ..Opts::default()
    });
    answers(&land, json!({"test": "IN_PROGRESS"}));
    let shas = land.pooled(&["a"]);
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    assert_eq!(land.batch(1)["pr_number"], 1);
    assert_eq!(land.entry("agent/u")["pr_number"], 2);

    // The URL is a path, so gh chooses, and it chooses another repository
    // from now on. There #1 is merged and #2 is somebody's open work.
    let theirs = |number: u64, state: &str| {
        json!({"repo": "upstream/repo", "number": number, "state": state,
               "head": "someone/feature", "headRefOid": "2".repeat(40)})
    };
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"default_repo": "upstream/repo", "prs": [theirs(1, "MERGED"), theirs(2, "OPEN")]}),
    );
    let report = land.step();
    assert_eq!(report["landed"], json!([]), "{report}");
    assert_warns(
        &report,
        "pull request #1 is https://github.com/upstream/repo/pull/1",
    );
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.local_sha("agent/a").as_ref(), Some(&shas[0]));

    // Nor is it closed when the entry goes away.
    land.land(&["remove", "agent/u"]).assert_success();
    let report = land.step();
    assert_eq!(report["closed_prs"], json!([]), "{report}");
    assert_eq!(land.gh.count(&["pr", "close"]), 0);
}

#[test]
fn a_pr_merged_at_another_commit_lands_but_deletes_no_source_branch() {
    let land = Land::new(Opts {
        handoff: "delete_landed_branches = true",
        ..Opts::default()
    });
    answers(&land, json!({"test": "IN_PROGRESS"}));
    let shas = land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    // Somebody pushes to the batch branch and merges.
    let head = land.local_sha("land/batch-1").unwrap();
    let theirs = land
        .repo
        .branch_from("elsewhere", &head, &[("extra.txt", "extra\n")]);
    land.repo.git(&[
        "push",
        "--quiet",
        "--no-verify",
        "origin",
        &format!("{theirs}:refs/heads/land/batch-1"),
    ]);
    land.gh
        .run(&["pr", "merge", "1", "--merge"])
        .assert_success();
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a"]), "{report}");
    assert_eq!(report["deleted_branches"], json!([]));
    assert_warns(&report, "Local source branches are kept");
    assert_eq!(land.local_sha("agent/a").as_ref(), Some(&shas[0]));
}

// ---- one tested batch at a time ------------------------------------------------

#[test]
fn with_auto_merge_the_next_batch_waits_in_the_pool_until_the_first_is_decided() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    land.pooled(&["b"]);

    let run = land.land(&["go"]);
    run.assert_status(1);
    assert!(
        run.stdout.starts_with(
            "no batch now, the branches stay in the pool: waiting for batch 1 (https://github.com/standin/repo/pull/1)"
        ),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("git land retry 1"), "{}", run.stdout);
    let json: Value = serde_json::from_str(&land.land(&["go", "--json"]).stdout).unwrap();
    assert_eq!(json["status"], "waiting");
    assert!(json["waiting"].as_str().unwrap().contains("batch 1"));
    assert_eq!(outcomes(&json["handoff"]), ["waiting"]);
    assert_eq!(land.pool(), ["agent/b"]);
    assert_eq!(land.status()["batches"].as_array().unwrap().len(), 1);
    // A dry run sends nothing and does not wait.
    land.land(&["go", "--dry-run"]).assert_success();

    // Decided: one `go` lands the first, builds the second on the result
    // and lands that.
    answers(&land, json!({"test": "SUCCESS"}));
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a", "agent/b"]), "{report}");
    let first = land.pr(1)["mergeCommit"].as_str().unwrap().to_string();
    assert_eq!(land.batch(3)["base_commit"], first.as_str());
}

#[test]
fn a_batch_a_trigger_assembled_meanwhile_is_not_sent_and_is_built_again() {
    let land = Land::new(Opts {
        handoff: AUTO,
        batch: Some("max_commits = 1\nmax_lines = 0\nmax_age_hours = 0"),
        ..Opts::default()
    });
    answers(&land, json!({"test": "IN_PROGRESS"}));
    for name in ["a", "b"] {
        land.branch(name, None);
        assert_eq!(land.check(&format!("agent/{name}"))["state"], "batched");
        land.step();
    }
    let waiting = land.batch(2);
    assert_eq!(waiting["state"], "ready");
    assert_eq!(waiting["handoff"], "waiting");
    assert!(
        waiting["handoff_error"]
            .as_str()
            .unwrap()
            .contains("waiting for batch 1"),
        "{waiting}"
    );
    // Said on every step, in the same words: the runner logs it once.
    let first = assert_warns(&land.step(), "batch 2 is ready and not sent");
    assert_eq!(assert_warns(&land.step(), "batch 2 is ready"), first);
    assert_eq!(land.gh.count(&["pr", "create"]), 1);

    answers(&land, json!({"test": "SUCCESS"}));
    assert_eq!(land.step()["landed"], json!(["agent/a"]));
    // Its base is outdated now: back to the pool, not to GitHub.
    let report = land.step();
    assert_warns(&report, "has moved since batch 2 was built");
    assert_eq!(land.remote_sha("land/batch-2"), None);
    assert_eq!(land.batch(2)["state"], "discarded");
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/b"]), "{report}");
}

#[test]
fn a_green_batch_whose_target_moved_is_not_merged_and_retry_builds_it_again() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let develop = land.target_gains(&[("theirs.txt", "theirs\n")]);
    answers(&land, json!({"test": "SUCCESS"}));

    let report = land.step();
    assert_eq!(outcomes(&report), ["green"], "{report}");
    let first = assert_warns(&report, "develop has moved since the batch was built");
    assert!(first.contains("git land retry 1"), "{first}");
    assert_eq!(assert_warns(&land.step(), "develop has moved"), first);
    assert_eq!(merges(&land), 0);
    assert_eq!(land.remote_sha("develop").unwrap(), develop);
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert!(
        batch["github"]
            .as_str()
            .unwrap()
            .starts_with("green, but not merged from here: develop has moved"),
        "{batch}"
    );
    // What waits behind it names the cause as well.
    land.pooled(&["b"]);
    let run = land.land(&["go"]);
    assert!(
        run.stdout.contains("waiting for batch 1") && run.stdout.contains("develop has moved"),
        "{}",
        run.stdout
    );

    let run = land.land(&["retry", "1"]);
    run.assert_success();
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.batch(2)["base_commit"], develop.as_str());
    assert_eq!(land.batch(2)["state"], "landed", "{}", run.stdout);
}

#[test]
fn a_regular_pr_needs_no_tested_base_and_goes_after_the_batches() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    land.pooled(&["a"]);
    land.step();
    answers(&land, json!({"test": "SUCCESS"}));
    // The regular PR is older, yet the batch is merged first; the other
    // way round the batch would be left to a person.
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a", "agent/u"]), "{report}");
}

// ---- which checks count ------------------------------------------------------

#[test]
fn the_same_job_name_in_another_workflow_does_not_stand_in() {
    let land = auto_merging();
    let ci = json!({"name": "test", "workflow": "CI", "state": "SUCCESS"});
    answers(&land, json!([ci]));
    land.branch("w", None);
    land.seed(
        "agent/w",
        NOW - 10,
        vec![
            job("CI / test", Verdict::Green, None),
            job(
                "Integration / test",
                Verdict::Unknown,
                Some("unsupported-runner: macos-latest cannot run locally"),
            ),
        ],
    );
    assert_eq!(outcomes(&land.step()), ["waiting"]);
    let late = land.step_at(NOW + EXPECT_LOCAL_JOBS_SECONDS + 1);
    assert_warns(&late, "expected checks are missing: Integration / test");
    assert_eq!(merges(&land), 0);
    let other = json!({"name": "test", "workflow": "Integration", "state": "SUCCESS"});
    answers(&land, json!([ci, other]));
    assert_eq!(land.step()["landed"], json!(["agent/w"]));
}

#[test]
fn a_job_that_ran_here_and_was_skipped_there_is_not_green() {
    let land = auto_merging();
    answers(&land, json!({"test": "SKIPPED", "lint": "SUCCESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let late = land.step_at(NOW + EXPECT_LOCAL_JOBS_SECONDS + 1);
    assert_eq!(outcomes(&late), ["waiting"], "{late}");
    assert_warns(
        &late,
        "expected checks are missing: test (skipped on GitHub)",
    );
    assert_eq!(merges(&land), 0);
    assert_eq!(land.batch(1)["state"], "handed-off");
}

#[test]
fn a_job_its_own_condition_skipped_here_may_be_skipped_there() {
    let land = auto_merging();
    answers(&land, json!({"test": "SUCCESS", "deploy": "SKIPPED"}));
    land.branch("w", None);
    land.seed(
        "agent/w",
        NOW - 10,
        vec![
            job("CI / test", Verdict::Green, None),
            job(
                "CI / deploy",
                Verdict::Unknown,
                Some("skipped-by-condition: its if: was false"),
            ),
        ],
    );
    assert_eq!(land.step()["landed"], json!(["agent/w"]));
}

// ---- merged meanwhile --------------------------------------------------------

#[test]
fn retry_and_split_of_a_batch_that_was_just_merged_land_it_and_stop() {
    for command in ["split", "retry"] {
        let land = Land::new(Opts::default());
        answers(&land, json!({"test": "SUCCESS"}));
        land.pooled(&["a", "b"]);
        land.land(&["go"]).assert_success();
        land.gh
            .run(&["pr", "merge", "1", "--merge"])
            .assert_success();
        let run = land.land(&[command, "1"]);
        run.assert_success();
        assert!(
            run.stdout
                .starts_with("batch 1: its pull request was merged on GitHub; it has landed"),
            "{}",
            run.stdout
        );
        assert_eq!(land.batch(1)["state"], "landed", "{command}");
        for branch in ["agent/a", "agent/b"] {
            assert_eq!(land.entry(branch)["state"], "landed", "{command}");
            assert_eq!(land.remote_sha(branch), None, "{command}");
        }
        assert_eq!(land.gh.count(&["pr", "create"]), 1, "{command}");
        assert_eq!(land.status()["batches"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn split_changes_nothing_while_github_cannot_be_asked() {
    let land = Land::new(Opts::default());
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    land.gh
        .script(json!({"remote": land.origin, "auth": {"ok": false}}));
    let run = land.land(&["split", "1"]);
    run.assert_status(4);
    assert!(
        run.stderr.contains("so nothing was changed"),
        "{}",
        run.stderr
    );
    assert_eq!(land.batch(1)["state"], "handed-off");
    assert_eq!(land.entry("agent/a")["state"], "batched");
}

// ---- repositories without merge commits, labels --------------------------------

#[test]
fn a_squash_only_repository_leaves_the_green_pr_to_a_person() {
    let land = auto_merging();
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"merge_commits": false}),
    );
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let mut said = Vec::new();
    for _ in 0..4 {
        let report = land.step();
        assert_eq!(outcomes(&report), ["green"], "{report}");
        said.push(assert_warns(&report, "does not allow merge commits"));
    }
    said.dedup();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(!said[0].contains("git land retry"), "{said:?}");
    assert_eq!(merges(&land), 1, "asked once");
    let batch = land.batch(1);
    assert_eq!(batch["state"], "handed-off");
    assert!(
        batch["github"].as_str().unwrap().contains("merge commits"),
        "{batch}"
    );
    land.gh
        .run(&["pr", "merge", "1", "--squash"])
        .assert_success();
    assert_eq!(land.step()["landed"], json!(["agent/a"]));
}

#[test]
fn an_existing_label_keeps_its_looks_and_a_refused_one_does_not_stop_the_pr() {
    let label = "land:unverified-locally";
    let land = Land::new(Opts::default());
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.gh
        .run(&[
            "label",
            "create",
            label,
            "--color",
            "ff0000",
            "--description",
            "ours",
        ])
        .assert_success();
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    assert_eq!(land.pr(1)["labels"], json!([label]));
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(land.gh.dir.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["labels"][label],
        json!({"color": "ff0000", "description": "ours"})
    );

    let land = Land::new(Opts::default());
    answers_with(
        &land,
        json!({"test": "IN_PROGRESS"}),
        json!({"fail": [{"command": "label create",
                         "stderr": "HTTP 403: Resource not accessible by personal access token"}]}),
    );
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let report = land.step();
    assert_eq!(land.entry("agent/u")["pr_number"], 1, "{report}");
    assert_eq!(land.pr(1)["labels"], json!([]));
    assert_warns(&report, "goes without the label");
}
