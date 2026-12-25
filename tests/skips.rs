//! The skip list through the binary: `git land add`, `git land work`, the
//! verdict engine, the stand-in for `act` and `git land skips` (plan 06).
//!
//! What is asserted is what really happens, stand-in log included: `act`
//! is not started when every job of a check is unknown before the run;
//! when another job still has to run, the engine starts `act` once for
//! the whole check.

mod common;
mod learning_support;

use learning_support::{
    job, rfc3339, skip, Lab, ACT_VERSION, DAY, E2E_UNJUDGEABLE, ONE_JOB, PASS, T0, TWO_JOBS,
};
use serde_json::Value;

const NO_RESULT: &str = "no-result: the job started but act printed no result for it";

fn reason(entry: &Value, job_id: &str) -> String {
    job(entry, job_id)["reason"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A lab in which `ci.yml/e2e` was unknown on two branches and is listed.
fn listed(workflow: &str) -> Lab {
    let lab = Lab::new(&[("ci.yml", workflow)]);
    for name in ["agent/a", "agent/b"] {
        let entry = lab.check_new(T0, name, E2E_UNJUDGEABLE);
        assert_eq!(entry["state"], "unknown", "{entry}");
        assert_eq!(reason(&entry, "ci.yml/e2e"), NO_RESULT);
    }
    assert_eq!(lab.runs(), 2);
    let skips = lab.skips(T0);
    let entry = skip(&skips, "ci.yml/e2e").expect("e2e is listed after two unknowns");
    assert_eq!(entry["state"], "active");
    assert_eq!(entry["seen"], 2);
    lab
}

#[test]
fn unknown_twice_then_the_third_branch_is_skipped_without_starting_act() {
    let lab = Lab::new(&[("ci.yml", ONE_JOB)]);

    // Once is not enough.
    let first = lab.check_new(T0, "agent/a", E2E_UNJUDGEABLE);
    assert_eq!(first["state"], "unknown");
    assert_eq!(lab.skips(T0)["skips"], serde_json::json!([]));

    let second = lab.check_new(T0 + 60, "agent/b", E2E_UNJUDGEABLE);
    assert_eq!(reason(&second, "ci.yml/e2e"), NO_RESULT);
    assert_eq!(lab.runs(), 2);

    let skips = lab.skips(T0 + 60);
    let entry = skip(&skips, "ci.yml/e2e").expect("listed");
    assert_eq!(entry["name"], "CI / e2e");
    assert_eq!(entry["workflow_file"], "ci.yml");
    assert_eq!(entry["state"], "active");
    assert_eq!(entry["reason_code"], "no-result");
    assert_eq!(entry["reason"], NO_RESULT);
    assert_eq!(entry["seen"], 2);
    assert_eq!(entry["since"], rfc3339(T0 + 60));
    assert_eq!(entry["retry_at"], rfc3339(T0 + 60 + 14 * DAY));
    assert_eq!(entry["act_version"], ACT_VERSION);
    assert_eq!(
        entry["workflow_fingerprints"],
        serde_json::json!([lab.blob("develop", ".github/workflows/ci.yml")])
    );

    // The third branch would pass if act ran. It does not run: the job is
    // unknown in preflight, with the stored reason.
    let third = lab.check_new(T0 + 120, "agent/c", PASS);
    assert_eq!(lab.runs(), 2, "act must not be started for a skipped job");
    assert_eq!(third["state"], "unknown");
    assert_eq!(third["verdict"], "unknown");
    let e2e = job(&third, "ci.yml/e2e");
    assert_eq!(e2e["verdict"], "unknown");
    assert_eq!(e2e["reason_code"], "preflight-override");
    let text = e2e["reason_text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("skip list: {NO_RESULT}")),
        "{text}"
    );
    assert!(text.contains("git land skips clear ci.yml/e2e"), "{text}");
    let log = std::fs::read_to_string(third["log_path"].as_str().unwrap()).unwrap();
    assert!(log.contains("act was not run"), "{log}");

    // Being skipped is not another observation.
    assert_eq!(skip(&lab.skips(T0 + 120), "ci.yml/e2e").unwrap()["seen"], 2);
}

#[test]
fn with_another_job_to_run_act_runs_once_and_a_judged_job_leaves_the_list() {
    let lab = listed(TWO_JOBS);

    // lint still has to run, so the engine starts act once for the whole
    // check, e2e included. It is unknown again: its own reason is shown
    // and the entry has one more observation.
    let third = lab.check_new(T0 + 60, "agent/c", E2E_UNJUDGEABLE);
    assert_eq!(lab.runs(), 3);
    assert_eq!(job(&third, "ci.yml/lint")["verdict"], "green");
    assert_eq!(reason(&third, "ci.yml/e2e"), NO_RESULT);
    assert_eq!(skip(&lab.skips(T0 + 60), "ci.yml/e2e").unwrap()["seen"], 3);

    // This time act judges e2e. The list still answers for this check
    // (never green because of anything the list does)...
    let fourth = lab.check_new(T0 + 120, "agent/d", PASS);
    assert_eq!(lab.runs(), 4);
    assert_eq!(fourth["state"], "unknown");
    assert_eq!(job(&fourth, "ci.yml/lint")["verdict"], "green");
    let e2e = job(&fourth, "ci.yml/e2e");
    assert_eq!(e2e["verdict"], "unknown");
    assert_eq!(e2e["reason_code"], "preflight-override");
    assert!(e2e["reason_text"]
        .as_str()
        .unwrap()
        .starts_with("skip list:"));

    // ...but act's own answer was seen: the job is off the list, and the
    // next branch is green.
    assert!(skip(&lab.skips(T0 + 120), "ci.yml/e2e").is_none());
    let fifth = lab.check_new(T0 + 180, "agent/e", PASS);
    assert_eq!(fifth["state"], "green");
    assert_eq!(lab.runs(), 5);
}

#[test]
fn the_same_content_checked_again_counts_once() {
    let lab = Lab::new(&[("ci.yml", ONE_JOB)]);
    let sha = lab.branch(T0, "agent/a", &[]);
    lab.work(T0, E2E_UNJUDGEABLE, &[]);
    assert_eq!(lab.runs(), 1);

    // The branch re-queued unchanged: a real run again (this reason is
    // not cached), but the same tree.
    lab.land(T0, &[], &["remove", "agent/a"]).assert_success();
    lab.land(T0 + 10, &[], &["add", "agent/a"]).assert_success();
    lab.work(T0 + 10, E2E_UNJUDGEABLE, &[]);
    assert_eq!(lab.runs(), 2);
    assert_eq!(lab.entry("agent/a")["state"], "unknown");

    // A second branch at the very same commit.
    lab.repo.git(&["branch", "agent/twin", &sha]);
    lab.land(T0 + 20, &[], &["add", "agent/twin"])
        .assert_success();
    lab.work(T0 + 20, E2E_UNJUDGEABLE, &[]);
    assert_eq!(lab.runs(), 3);

    assert_eq!(
        lab.skips(T0 + 20)["skips"],
        serde_json::json!([]),
        "three runs of one tree are one observation"
    );

    // Other content with the same answer is the second observation.
    lab.check_new(T0 + 30, "agent/b", E2E_UNJUDGEABLE);
    assert_eq!(skip(&lab.skips(T0 + 30), "ci.yml/e2e").unwrap()["seen"], 2);
}

#[test]
fn a_result_replayed_from_the_cache_does_not_count() {
    let lab = Lab::new(&[("ci.yml", TWO_JOBS)]);
    // A red result is stored; replaying it for a second branch with the
    // same tree runs nothing and teaches nothing.
    let red = r#"{"jobs": {"e2e": {"result": "failure", "step": "Run e2e"}}}"#;
    let sha = lab.branch(T0, "agent/a", &[]);
    lab.work(T0, red, &[]);
    lab.repo.git(&["branch", "agent/twin", &sha]);
    lab.land(T0 + 10, &[], &["add", "agent/twin"])
        .assert_success();
    lab.work(T0 + 10, red, &[]);
    assert_eq!(lab.runs(), 1, "the twin is answered from the cache");
    assert_eq!(lab.entry("agent/twin")["state"], "red");

    let report = lab.land(T0 + 10, &[], &["report", "--json"]);
    let report: Value = serde_json::from_str(&report.stdout).unwrap();
    assert_eq!(report["branches"]["checks"], 2);
    assert_eq!(report["branches"]["cached_checks"], 1);
    // Both verdicts are history; a red job is never a skip.
    let e2e = report["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == "ci.yml/e2e")
        .unwrap();
    assert_eq!(
        (e2e["checks"].as_u64(), e2e["red"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(lab.skips(T0 + 10)["skips"], serde_json::json!([]));
}

#[test]
fn infrastructure_unknowns_never_put_a_job_on_the_list() {
    let lab = Lab::new(&[("ci.yml", TWO_JOBS)]);
    for (n, name) in ["agent/a", "agent/b", "agent/c"].into_iter().enumerate() {
        lab.branch(T0 + n as i64, name, &[]);
        lab.work(T0 + n as i64, PASS, &[("ACT_STANDIN_DOCKER_DOWN", "1")]);
        let entry = lab.entry(name);
        assert_eq!(entry["state"], "unknown");
        assert_eq!(
            job(&entry, "ci.yml/e2e")["reason_code"],
            "infra-docker-unavailable"
        );
        assert_eq!(job(&entry, "ci.yml/e2e")["infrastructure"], true);
    }
    assert_eq!(lab.runs(), 3);
    let skips = lab.skips(T0 + 10);
    assert_eq!(skips["skips"], serde_json::json!([]));
    assert_eq!(skips["demoted"], serde_json::json!([]));

    // Docker is back: the next branch is simply checked.
    let entry = lab.check_new(T0 + 20, "agent/d", PASS);
    assert_eq!(entry["state"], "green");
    assert_eq!(lab.runs(), 4);
}

#[test]
fn jobs_that_did_not_run_or_are_decided_by_preflight_are_not_learned() {
    let workflow = "name: CI
on: [push, pull_request]
jobs:
  e2e:
    runs-on: ubuntu-latest
    steps:
      - name: Run e2e
        run: ./e2e.sh
  deploy:
    needs: e2e
    runs-on: ubuntu-latest
    steps:
      - name: Deploy
        run: ./deploy.sh
  mac:
    runs-on: macos-latest
    steps:
      - name: Build
        run: ./build.sh
";
    let lab = Lab::new(&[("ci.yml", workflow)]);
    for (n, name) in ["agent/a", "agent/b", "agent/c"].into_iter().enumerate() {
        let entry = lab.check_new(T0 + n as i64, name, E2E_UNJUDGEABLE);
        assert_eq!(entry["state"], "unknown");
        if n < 2 {
            assert_eq!(
                job(&entry, "ci.yml/deploy")["reason_code"],
                "upstream-not-green"
            );
            assert_eq!(
                job(&entry, "ci.yml/mac")["reason_code"],
                "unsupported-runner"
            );
        }
    }
    let skips = lab.skips(T0 + 10);
    let listed: Vec<&str> = skips["skips"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["job_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        ["ci.yml/e2e"],
        "only the job that ran and could not be judged"
    );
    // The preflight job is shown apart: it never costs Docker time.
    assert_eq!(
        skips["preflight"],
        serde_json::json!([{"job_id": "ci.yml/mac", "name": "CI / mac",
            "reason_code": "unsupported-runner",
            "last_seen": learning_support::rfc3339(T0 + 2)}])
    );
    let text = lab.land(T0 + 10, &[], &["skips"]);
    assert!(
        text.stdout.contains("Always unknown (preflight") && text.stdout.contains("ci.yml/mac"),
        "{}",
        text.stdout
    );
}

#[test]
fn a_changed_workflow_file_is_tried_again() {
    let lab = listed(ONE_JOB);
    let old = lab.blob("develop", ".github/workflows/ci.yml");
    let changed = format!("{ONE_JOB}# fixed for act\n");
    let workflow = [(".github/workflows/ci.yml", changed.as_str())];

    // A branch that changes the workflow is not covered by the entry: the
    // job runs for real there, and this time it passes.
    lab.branch(T0 + 60, "agent/fix", &workflow);
    lab.work(T0 + 60, PASS, &[]);
    assert_eq!(lab.runs(), 3, "the changed workflow is tried");
    assert_eq!(lab.entry("agent/fix")["state"], "green");

    // Branches with the old file are still skipped.
    let old_one = lab.check_new(T0 + 120, "agent/old", PASS);
    assert_eq!(lab.runs(), 3);
    assert_eq!(
        job(&old_one, "ci.yml/e2e")["reason_code"],
        "preflight-override"
    );
    let entry_now = lab.skips(T0 + 120);
    assert_eq!(
        skip(&entry_now, "ci.yml/e2e").unwrap()["workflow_fingerprints"],
        serde_json::json!([old])
    );

    // Another change that does not help: tried once, unknown for the same
    // reason, and straight back on the list for that content too.
    let other = format!("{ONE_JOB}# another try\n");
    let other_workflow = [(".github/workflows/ci.yml", other.as_str())];
    lab.branch(T0 + 180, "agent/try-1", &other_workflow);
    lab.work(T0 + 180, E2E_UNJUDGEABLE, &[]);
    assert_eq!(lab.runs(), 4);
    assert_eq!(reason(&lab.entry("agent/try-1"), "ci.yml/e2e"), NO_RESULT);
    let skips = lab.skips(T0 + 180);
    let entry = skip(&skips, "ci.yml/e2e").unwrap();
    assert_eq!(entry["seen"], 3);
    assert_eq!(entry["workflow_fingerprints"].as_array().unwrap().len(), 2);

    lab.branch(T0 + 240, "agent/try-2", &other_workflow);
    lab.work(T0 + 240, PASS, &[]);
    assert_eq!(
        lab.runs(),
        4,
        "one wasted run per changed workflow, not two"
    );
    assert_eq!(
        job(&lab.entry("agent/try-2"), "ci.yml/e2e")["reason_code"],
        "preflight-override"
    );
}

#[test]
fn a_changed_local_file_the_workflow_uses_is_tried_again() {
    let workflow = "name: CI
on: [push, pull_request]
jobs:
  e2e:
    runs-on: ubuntu-latest
    steps:
      - name: Set up
        uses: ./.github/actions/setup
      - name: Run e2e
        run: ./e2e.sh
";
    let action = "name: setup
runs:
  using: composite
  steps:
    - run: echo setup
      shell: bash
";
    let lab = Lab::new(&[("ci.yml", workflow)]);
    lab.repo.commit_file(
        lab.repo.path(),
        ".github/actions/setup/action.yml",
        action,
        "add the local action",
    );
    for name in ["agent/a", "agent/b"] {
        let entry = lab.check_new(T0, name, E2E_UNJUDGEABLE);
        assert_eq!(reason(&entry, "ci.yml/e2e"), NO_RESULT, "{entry}");
    }
    assert_eq!(lab.runs(), 2);
    let skips = lab.skips(T0);
    let entry = skip(&skips, "ci.yml/e2e").expect("listed");
    // The workflow file, then the directory of the action it uses.
    assert_eq!(
        entry["workflow_fingerprints"],
        serde_json::json!([format!(
            "{}+{}",
            lab.blob("develop", ".github/workflows/ci.yml"),
            lab.blob("develop", ".github/actions/setup")
        )])
    );
    lab.check_new(T0 + 60, "agent/c", PASS);
    assert_eq!(lab.runs(), 2, "skipped while nothing changed");

    // Only the action changes; the workflow file is byte for byte the same.
    let changed = format!("{action}# fixed\n");
    lab.branch(
        T0 + 120,
        "agent/fix",
        &[(".github/actions/setup/action.yml", changed.as_str())],
    );
    lab.work(T0 + 120, PASS, &[]);
    assert_eq!(lab.runs(), 3, "the changed action is a reason to try");
    assert_eq!(lab.entry("agent/fix")["state"], "green");
}

#[test]
fn a_new_act_version_is_tried_again() {
    let lab = listed(ONE_JOB);
    let newer = [("ACT_STANDIN_VERSION", "9.9.9")];

    // Unknown again with the new act: one real run, then straight back.
    lab.branch(T0 + 60, "agent/c", &[]);
    lab.work(T0 + 60, E2E_UNJUDGEABLE, &newer);
    assert_eq!(lab.runs(), 3, "a new act version is a reason to try");
    assert_eq!(reason(&lab.entry("agent/c"), "ci.yml/e2e"), NO_RESULT);
    let skips = lab.skips(T0 + 60);
    let entry = skip(&skips, "ci.yml/e2e").unwrap();
    assert_eq!(entry["state"], "active");
    assert_eq!(entry["act_version"], "act version 9.9.9");
    assert_eq!(entry["seen"], 3);
    assert_eq!(entry["since"], rfc3339(T0), "listed since the first time");
    assert_eq!(entry["retry_at"], rfc3339(T0 + 60 + 14 * DAY));

    lab.branch(T0 + 120, "agent/d", &[]);
    lab.work(T0 + 120, PASS, &newer);
    assert_eq!(lab.runs(), 3, "skipped again under the new version");

    // Yet another version, and this one can run the job: off the list.
    let newest = [("ACT_STANDIN_VERSION", "10.0.0")];
    lab.branch(T0 + 180, "agent/e", &[]);
    lab.work(T0 + 180, PASS, &newest);
    assert_eq!(lab.runs(), 4);
    assert_eq!(lab.entry("agent/e")["state"], "green");
    assert_eq!(lab.skips(T0 + 180)["skips"], serde_json::json!([]));
    lab.branch(T0 + 240, "agent/f", &[]);
    lab.work(T0 + 240, PASS, &newest);
    assert_eq!(lab.runs(), 5);
    assert_eq!(lab.entry("agent/f")["state"], "green");
}

#[test]
fn an_entry_is_tried_again_after_the_retry_days() {
    let lab = listed(ONE_JOB);

    // One second before the retry is due: skipped.
    let before = T0 + 14 * DAY - 1;
    lab.check_new(before, "agent/c", PASS);
    assert_eq!(lab.runs(), 2);

    // Due: the job runs for real. Still unknown: listed again from now.
    let due = T0 + 14 * DAY;
    lab.check_new(due, "agent/d", E2E_UNJUDGEABLE);
    assert_eq!(lab.runs(), 3);
    let skips = lab.skips(due);
    let entry = skip(&skips, "ci.yml/e2e").unwrap();
    assert_eq!(entry["state"], "active");
    assert_eq!(entry["seen"], 3);
    assert_eq!(entry["since"], rfc3339(T0));
    assert_eq!(entry["retry_at"], rfc3339(due + 14 * DAY));
    lab.check_new(due + 60, "agent/e", PASS);
    assert_eq!(lab.runs(), 3);

    // Due again, and Docker happens to be down: that says nothing about
    // the job. The entry keeps being retried until a run tells.
    let again = due + 14 * DAY;
    lab.branch(again, "agent/f", &[]);
    lab.work(again, PASS, &[("ACT_STANDIN_DOCKER_DOWN", "1")]);
    assert_eq!(lab.runs(), 4);
    let skips = lab.skips(again);
    let entry = skip(&skips, "ci.yml/e2e").unwrap();
    assert_eq!(entry["state"], "retrying");
    assert_eq!(entry["retry_at"], Value::Null);
    assert_eq!(entry["retry_cause"], "not tried for 14 days");
    let text = lab.land(again, &[], &["skips"]).stdout;
    assert!(
        text.contains("retrying") && text.contains("now (not tried for 14 days)"),
        "{text}"
    );

    // The retry passes: the job is off the list for good.
    let passed = lab.check_new(again + 60, "agent/g", PASS);
    assert_eq!(lab.runs(), 5);
    assert_eq!(passed["state"], "green");
    assert_eq!(lab.skips(again + 60)["skips"], serde_json::json!([]));
}

#[test]
fn retry_days_can_be_configured_and_zero_never_retries_by_time() {
    let lab = Lab::with_config(
        &[("ci.yml", ONE_JOB)],
        "[learning]\nskip_after = 1\nskip_retry_days = 0\n",
    );
    lab.check_new(T0, "agent/a", E2E_UNJUDGEABLE);
    let skips = lab.skips(T0);
    let entry = skip(&skips, "ci.yml/e2e").expect("skip_after = 1 lists at once");
    assert_eq!(entry["seen"], 1);
    assert_eq!(entry["retry_at"], Value::Null);
    lab.check_new(T0 + 1000 * DAY, "agent/b", PASS);
    assert_eq!(lab.runs(), 1, "no retry by time");
    let text = lab.land(T0, &[], &["skips"]).stdout;
    assert!(text.contains("on workflow or act change"), "{text}");
}

#[test]
fn list_and_clear() {
    let lab = listed(ONE_JOB);

    let text = lab.land(T0 + 60, &[], &["skips"]);
    text.assert_success();
    let lines: Vec<&str> = text.stdout.lines().collect();
    assert!(lines[0].starts_with("JOB "), "{}", text.stdout);
    for column in ["STATE", "REASON", "SINCE", "SEEN", "NEXT TRY"] {
        assert!(lines[0].contains(column), "{}", text.stdout);
    }
    assert!(
        lines[1].starts_with("ci.yml/e2e  skipped  no-result: "),
        "{}",
        text.stdout
    );
    assert!(lines[1].contains(&rfc3339(T0)), "{}", text.stdout);
    assert!(
        lines[1].ends_with(&rfc3339(T0 + 14 * DAY)),
        "{}",
        text.stdout
    );
    assert_eq!(lab.land(T0, &[], &["skips", "list"]).stdout, text.stdout);

    // Unknown names and usage errors.
    let missing = lab.land(T0, &[], &["skips", "clear", "ci.yml/nope"]);
    missing.assert_status(4);
    assert!(
        missing
            .stderr
            .contains("`ci.yml/nope` is not on the skip list")
            && missing.stderr.contains("ci.yml/e2e"),
        "{}",
        missing.stderr
    );
    assert_eq!(missing.stderr.trim_end().lines().count(), 1);
    lab.land(T0, &[], &["skips", "clear"]).assert_status(64);

    // By the short job key.
    let cleared = lab.land(T0 + 60, &[], &["skips", "clear", "e2e", "--json"]);
    cleared.assert_success();
    assert_eq!(
        serde_json::from_str::<Value>(&cleared.stdout).unwrap(),
        serde_json::json!({"cleared": [{"job_id": "ci.yml/e2e", "skip": true, "demotion": false}]})
    );
    assert_eq!(lab.skips(T0 + 60)["skips"], serde_json::json!([]));
    let empty = lab.land(T0 + 60, &[], &["skips"]);
    assert!(
        empty.stdout.contains("No job is on the skip list"),
        "{}",
        empty.stdout
    );
    lab.land(T0, &[], &["skips", "clear", "e2e"])
        .assert_status(4);

    // Cleared means tried for real, and the old observations are gone: it
    // takes two new ones to list the job again.
    lab.check_new(T0 + 120, "agent/c", E2E_UNJUDGEABLE);
    assert_eq!(lab.runs(), 3);
    assert_eq!(lab.skips(T0 + 120)["skips"], serde_json::json!([]));
    lab.check_new(T0 + 180, "agent/d", E2E_UNJUDGEABLE);
    assert_eq!(lab.runs(), 4);
    let skips = lab.skips(T0 + 180);
    let entry = skip(&skips, "ci.yml/e2e").unwrap();
    assert_eq!(entry["seen"], 2);
    assert_eq!(entry["since"], rfc3339(T0 + 180));

    let all = lab.land(T0 + 200, &[], &["skips", "clear", "--all"]);
    all.assert_success();
    assert!(
        all.stdout.contains("ci.yml/e2e: taken off the skip list"),
        "{}",
        all.stdout
    );
    assert_eq!(lab.skips(T0 + 200)["skips"], serde_json::json!([]));
    let nothing = lab.land(T0 + 200, &[], &["skips", "clear", "--all"]);
    nothing.assert_success();
    assert_eq!(nothing.stdout, "Nothing to clear.\n");
}

#[test]
fn a_short_job_key_must_be_unambiguous() {
    let other = ONE_JOB.replace("name: CI", "name: Nightly");
    let lab = Lab::with_config(
        &[("ci.yml", ONE_JOB), ("nightly.yml", &other)],
        "[learning]\nskip_after = 1\n",
    );
    lab.check_new(T0, "agent/a", E2E_UNJUDGEABLE);
    let skips = lab.skips(T0);
    assert!(skip(&skips, "ci.yml/e2e").is_some() && skip(&skips, "nightly.yml/e2e").is_some());

    let ambiguous = lab.land(T0, &[], &["skips", "clear", "e2e"]);
    ambiguous.assert_status(4);
    assert!(
        ambiguous
            .stderr
            .contains("`e2e` is ambiguous: ci.yml/e2e, nightly.yml/e2e"),
        "{}",
        ambiguous.stderr
    );
    lab.land(T0, &[], &["skips", "clear", "nightly.yml/e2e"])
        .assert_success();
    let skips = lab.skips(T0);
    assert!(skip(&skips, "ci.yml/e2e").is_some() && skip(&skips, "nightly.yml/e2e").is_none());
    // Now the key alone is enough.
    lab.land(T0, &[], &["skips", "clear", "e2e"])
        .assert_success();
    assert_eq!(lab.skips(T0)["skips"], serde_json::json!([]));
}

#[test]
fn listing_creates_no_state() {
    let repo = common::TestRepo::new();
    for args in [
        &["skips"][..],
        &["skips", "list", "--json"],
        &["report"],
        &["report", "--json"],
    ] {
        let run = repo.land(args);
        run.assert_success();
        assert_eq!(run.stderr, "", "{args:?}");
    }
    let json: Value = serde_json::from_str(&repo.land(&["skips", "--json"]).stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"skips": [], "demoted": [], "preflight": []})
    );
    repo.land(&["skips", "clear", "--all"]).assert_success();
    repo.land(&["skips", "clear", "ci.yml/test"])
        .assert_status(4);
    assert!(!repo.state_dir().exists(), "reading must not create state");
}
