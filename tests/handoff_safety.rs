//! What must never reach the target branch, and whose pull request the
//! tool acts on: regressions of the review of the GitHub side, through the
//! binary with the stand-ins (see `orchestrate.rs`).

mod common;
mod handoff_support;
mod orchestrate_support;

use git_land::engine::Verdict;
use git_land::handoff::orchestrate::EXPECT_LOCAL_JOBS_SECONDS;
use orchestrate_support::{job, script, Land, Opts, NOW, RED, UNKNOWN};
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

/// GitHub is green on the batches with these ids and still checks every
/// other one.
fn green_on(land: &Land, ids: &[i64]) {
    let mut rules: Vec<Value> = ids
        .iter()
        .map(|id| json!({"head": format!("land/batch-{id}"), "checks": [{"test": "SUCCESS"}]}))
        .collect();
    rules.push(json!({"head": "*", "checks": [{"test": "IN_PROGRESS"}]}));
    land.gh
        .script(script(&land.origin, json!({"rules": rules})));
}

#[test]
fn a_green_batch_whose_target_moved_is_built_again_and_lands() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let develop = land.target_gains(&[("theirs.txt", "theirs\n")]);
    green_on(&land, &[1]);

    // Never merged as it is; the new batch is on GitHub in the same step.
    let run = land.land(&["go"]);
    assert!(
        run.stdout
            .contains("batch 1: it was green on GitHub, but develop had moved")
            && run.stdout.contains("time 1 of at most 3 in a row"),
        "{}",
        run.stdout
    );
    assert_eq!(merges(&land), 0);
    assert_eq!(land.remote_sha("develop").unwrap(), develop);
    let old = land.batch(1);
    assert_eq!(old["state"], "discarded");
    assert!(
        old["note"].as_str().unwrap().contains("develop had moved"),
        "{old}"
    );
    assert_eq!(land.pr(1)["state"], "CLOSED");
    assert_eq!(land.batch(2)["state"], "handed-off");
    assert_eq!(land.batch(2)["base_commit"], develop.as_str());
    assert_eq!(land.entry("agent/a")["batch_id"], 2);
    green_on(&land, &[2]);
    assert_eq!(land.step()["landed"], json!(["agent/a"]));
}

#[test]
fn after_three_rebuilds_in_a_row_a_person_decides_and_retry_starts_over() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    let gain = |id: i64| {
        let file = format!("theirs-{id}.txt");
        let base = land.remote_sha("develop").unwrap();
        let sha = land
            .repo
            .branch_from(&format!("elsewhere-{id}"), &base, &[(&file, "x\n")]);
        land.repo.git(&[
            "push",
            "--quiet",
            "--no-verify",
            "origin",
            &format!("{sha}:develop"),
        ]);
    };
    for id in 1..=3 {
        gain(id);
        green_on(&land, &[id]);
        let report = land.step();
        assert_eq!(report["rebuilt"].as_array().unwrap().len(), 2, "{report}");
        assert_eq!(land.batch(id + 1)["state"], "handed-off");
    }
    gain(4);
    green_on(&land, &[4]);
    let report = land.step();
    assert_eq!(report["rebuilt"], json!([]), "{report}");
    let first = assert_warns(&report, "develop has moved since the batch was built");
    assert!(
        first.contains("after each of 3 rebuilds in a row") && first.contains("git land retry 4"),
        "{first}"
    );
    assert_eq!(assert_warns(&land.step(), "develop has moved"), first);
    assert_eq!(merges(&land), 0);
    let batch = land.batch(4);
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
        run.stdout.contains("waiting for batch 4") && run.stdout.contains("develop has moved"),
        "{}",
        run.stdout
    );
    land.land(&["retry", "4"]).assert_success();
    gain(5);
    green_on(&land, &[5]);
    let report = land.step();
    assert!(
        report["rebuilt"][0]
            .as_str()
            .unwrap()
            .contains("time 1 of at most 3"),
        "{report}"
    );
}

#[test]
fn a_regular_pr_is_not_merged_while_a_batch_is_undecided() {
    let land = auto_merging();
    // GitHub is quick with the regular PR and slow with the batch.
    let rules = |batch: &str| {
        json!({"rules": [
            {"head": "land/*", "checks": [{"test": batch}]},
            {"head": "agent/*", "checks": [{"test": "SUCCESS"}]}
        ]})
    };
    land.gh.script(script(&land.origin, rules("IN_PROGRESS")));
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let develop = land.remote_sha("develop").unwrap();
    for _ in 0..2 {
        let report = land.step();
        assert_warns(&report, "it waits for batch 1");
    }
    assert!(
        land.entry("agent/u")["github"]
            .as_str()
            .unwrap()
            .contains("it waits for batch 1"),
        "{}",
        land.entry("agent/u")
    );
    assert_eq!(land.remote_sha("develop").unwrap(), develop);
    // The batch lands on the target it was tested on, then the other.
    land.gh.script(script(&land.origin, rules("SUCCESS")));
    let report = land.step();
    assert_eq!(report["landed"], json!(["agent/a", "agent/u"]), "{report}");
    assert_eq!(report["rebuilt"], json!([]));
}

// ---- a pull request somebody else opened ---------------------------------------

/// `agent/u`, unknown locally, with a PR a person opened for it.
fn persons_pr(land: &Land) {
    land.branch("u", Some(UNKNOWN));
    land.repo
        .git(&["push", "--quiet", "--no-verify", "origin", "agent/u"]);
    land.gh
        .run(&[
            "pr", "create", "--base", "develop", "--head", "agent/u", "--title", "mine", "--body",
            "by hand",
        ])
        .assert_success();
    assert_eq!(land.check("agent/u")["state"], "unknown");
}

#[test]
fn a_pr_a_person_opened_is_followed_and_never_merged_closed_or_changed() {
    let land = auto_merging();
    answers(&land, json!({"test": "SUCCESS"}));
    persons_pr(&land);
    let before = land.pr(1);
    for _ in 0..2 {
        let report = land.step();
        assert_eq!(outcomes(&report), ["green"], "{report}");
        assert_warns(&report, "opened by @land-bot, not by git land");
    }
    let github = land.entry("agent/u")["github"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        github.contains("not by git land") && github.contains("it waits for them"),
        "{github}"
    );

    // The agent commits again and the new commit goes to GitHub too: that
    // would change the PR.
    let pushed = land.remote_sha("agent/u").unwrap();
    land.repo.branch(
        "agent/u",
        &[("more.txt", "more\n"), (".act-scenario.json", UNKNOWN)],
    );
    land.check("agent/u");
    let report = land.step();
    assert_warns(&report, "a push would change it, so nothing was pushed");
    assert_eq!(land.remote_sha("agent/u").unwrap(), pushed);

    // Red now: ours would be closed.
    land.repo.branch("agent/u", &[(".act-scenario.json", RED)]);
    assert_eq!(land.check("agent/u")["state"], "red");
    land.step();
    land.step();
    let after = land.pr(1);
    for key in ["title", "body", "labels", "state", "base"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    assert_eq!(land.gh.count(&["pr", "create"]), 1, "only the person's");
    for command in ["merge", "close", "edit"] {
        assert_eq!(land.gh.count(&["pr", command]), 0, "{command}");
    }
}

#[test]
fn a_batch_pr_a_person_opened_survives_retry() {
    let land = auto_merging();
    // The push arrived, `pr create` did not; a person helps out.
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"fail": [{"command": "pr create", "stderr": "HTTP 502"}]}),
    );
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    answers(&land, json!({"test": "SUCCESS"}));
    land.gh
        .run(&[
            "pr",
            "create",
            "--base",
            "develop",
            "--head",
            "land/batch-1",
            "--title",
            "mine",
            "--body",
            "by hand",
        ])
        .assert_success();
    let report = land.step();
    assert_eq!(outcomes(&report), ["green"], "{report}");
    assert_eq!(merges(&land), 0);
    let run = land.land(&["retry", "1"]);
    assert!(run.stdout.contains("is left open"), "{}", run.stdout);
    assert_eq!(land.pr(1)["state"], "OPEN");
    assert_eq!(land.pr(1).get("comments"), None);
    // The branch goes its own way, in a PR of git land.
    assert_eq!(land.entry("agent/a")["state"], "landed", "{}", run.stdout);
    assert_eq!(land.pr(2)["state"], "MERGED");
}

/// Finding: the mark in our text is public. A person who copied it had
/// their pull request pushed to and merged.
#[test]
fn a_persons_pr_with_the_text_of_ours_is_not_ours() {
    let land = auto_merging();
    answers(&land, json!({"test": "IN_PROGRESS"}));
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    let body = land.pr(1)["body"].as_str().unwrap().to_string();
    assert!(body.contains("<!-- git-land:pr:"), "{body}");
    land.gh.run(&["pr", "close", "1"]).assert_success();
    land.step();
    let closes = land.gh.count(&["pr", "close"]);
    land.gh
        .run(&[
            "pr", "create", "--base", "develop", "--head", "agent/u", "--title", "mine", "--body",
            &body,
        ])
        .assert_success();
    let pushed = land.remote_sha("agent/u").unwrap();
    land.repo.branch(
        "agent/u",
        &[("more.txt", "more\n"), (".act-scenario.json", UNKNOWN)],
    );
    land.check("agent/u");
    answers(&land, json!({"test": "SUCCESS"}));
    let mut said = String::new();
    for _ in 0..3 {
        said = assert_warns(&land.step(), "not by git land");
    }
    assert!(said.contains("so nothing was pushed"), "{said}");
    assert_eq!(land.remote_sha("agent/u").unwrap(), pushed);
    assert_eq!(land.pr(2)["state"], "OPEN");
    assert_eq!(merges(&land), 0);
    assert_eq!(land.gh.count(&["pr", "close"]), closes);
}

/// Finding: a batch that only a person can merge held back every green
/// regular PR, for ever.
#[test]
fn a_regular_pr_does_not_wait_for_a_batch_that_waits_for_a_person() {
    let land = auto_merging();
    answers_with(
        &land,
        json!({"test": "SUCCESS"}),
        json!({"fail": [{"command": "pr create", "stderr": "HTTP 502"}]}),
    );
    land.pooled(&["a"]);
    land.land(&["go"]).assert_success();
    answers(&land, json!({"test": "SUCCESS"}));
    land.gh
        .run(&[
            "pr",
            "create",
            "--base",
            "develop",
            "--head",
            "land/batch-1",
            "--title",
            "mine",
            "--body",
            "by hand",
        ])
        .assert_success();
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    land.step();
    land.step();
    assert_eq!(land.entry("agent/u")["state"], "landed");
    assert_eq!(land.pr(1)["state"], "OPEN", "the person's");
    assert_eq!(land.batch(1)["state"], "handed-off");
}

#[test]
fn a_pr_of_our_own_is_known_after_a_lost_answer_and_after_its_text_was_edited() {
    let land = auto_merging();
    // GitHub opened it, the answer was lost, and so was the next one.
    let lost =
        json!({"command": "pr create", "times": 1, "stderr": "HTTP 502", "after_effect": true});
    answers_with(
        &land,
        json!({"test": "IN_PROGRESS"}),
        json!({"fail": [lost]}),
    );
    land.branch("u", Some(UNKNOWN));
    land.check("agent/u");
    let report = land.step();
    assert_eq!(land.gh.prs().len(), 1);
    assert_eq!(report["warnings"], json!([]), "{report}");
    // A person tidies the text, the agent commits again: still ours.
    land.gh
        .run(&["pr", "edit", "1", "--body", "nicer words"])
        .assert_success();
    let new = land.repo.branch(
        "agent/u",
        &[("more.txt", "more\n"), (".act-scenario.json", UNKNOWN)],
    );
    land.check("agent/u");
    let report = land.step();
    assert_eq!(report["warnings"], json!([]), "{report}");
    assert_eq!(land.remote_sha("agent/u").unwrap(), new);
    answers(&land, json!({"test": "SUCCESS"}));
    assert_eq!(land.step()["landed"], json!(["agent/u"]));
}

#[test]
fn trouble_on_the_way_to_github_never_fails_a_green_batch() {
    let land = auto_merging();
    for (index, trouble) in [
        "HTTP 502: Bad Gateway",
        "GraphQL: API rate limit already exceeded for user ID 1",
        "error connecting to api.github.com",
        "HTTP 502: Bad Gateway",
    ]
    .into_iter()
    .enumerate()
    {
        answers_with(
            &land,
            json!({"test": "SUCCESS"}),
            json!({"fail": [{"command": "pr merge", "stderr": trouble}]}),
        );
        if index == 0 {
            land.pooled(&["a"]);
            land.land(&["go"]).assert_success();
        } else {
            assert_warns(&land.step(), "got no answer from GitHub");
        }
        assert_eq!(land.batch(1)["state"], "handed-off", "{trouble}");
    }
    answers(&land, json!({"test": "SUCCESS"}));
    assert_eq!(land.step()["landed"], json!(["agent/a"]));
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
