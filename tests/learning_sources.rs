//! Who feeds the learning store, and what each source may count for
//! (plan 06): the worker's verdicts are the branches processed; a direct
//! `git land check` and the runs of a batch assembly add skip-list
//! evidence, per-job history and compute time, and nothing else. Also the
//! preflight list of `git land skips`, which must not depend on which
//! branch happened to be checked last.

mod batch_support;
mod common;
mod learning_support;

use std::path::Path;

use batch_support::{Rig, TRIGGERS_OFF};
use git_land::batch::{self, Fired, Request};
use git_land::engine::{aggregate, CheckOptions, CheckResult, JobResult, Verdict};
use git_land::git::Git;
use git_land::learning::{self, Source};
use git_land::{report, Context};
use learning_support::{job, rfc3339, skip, Lab, E2E_UNJUDGEABLE, PASS, T0, TWO_JOBS};
use rusqlite::params;
use serde_json::{json, Value};

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: ./lint.sh
  mac:
    runs-on: macos-latest
    steps:
      - run: ./build.sh
";

fn outcome(key: &str, verdict: Verdict, reason: Option<&str>) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{key}"),
        name: format!("CI / {key}"),
        verdict,
        reason: reason.map(str::to_string),
        failed_step: None,
        duration_ms: 1,
    }
}

const MAC: Option<&str> = Some("unsupported-runner: macos-latest cannot run locally");

/// A repository whose `develop` (pushed) has the workflow.
fn rig() -> Rig {
    let rig = Rig::new(TRIGGERS_OFF);
    rig.repo.commit_file(
        rig.repo.path(),
        ".github/workflows/ci.yml",
        WORKFLOW,
        "add the workflow",
    );
    rig.repo.git(&["push", "--quiet", "origin", "develop"]);
    rig
}

/// A check of `rev` that said `mac` about the job `mac`, observed at `at`.
fn seen(rig: &Rig, at: i64, rev: &str, source: Source, mac: JobResult) {
    let commit = rig.repo.sha(rev);
    let jobs = vec![outcome("lint", Verdict::Green, None), mac];
    let result = CheckResult {
        tree: rig.repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]),
        commit,
        verdict: aggregate(&jobs),
        jobs,
        log_path: "/logs/check.log".into(),
        cached: false,
        duration_ms: 1000,
    };
    let ctx = rig.ctx(at);
    match source {
        Source::Queue => learning::observe_check(&ctx, &result).unwrap(),
        other => learning::observe_run(&ctx, &result, other),
    }
}

/// `(job id, reason code, last seen)` of the preflight list.
fn preflight(rig: &Rig, at: i64) -> Vec<(String, String, i64)> {
    learning::preflight_unknowns(&rig.ctx(at))
        .unwrap()
        .into_iter()
        .map(|job| (job.job_id, job.reason_code, job.last_seen_at))
        .collect()
}

#[test]
fn the_preflight_list_does_not_depend_on_the_newest_check() {
    let rig = rig();
    let mac = || outcome("mac", Verdict::Unknown, MAC);
    let listed = |at: i64| {
        vec![(
            "ci.yml/mac".to_string(),
            "unsupported-runner".to_string(),
            at,
        )]
    };
    assert_eq!(preflight(&rig, T0), []);

    rig.branch("agent/a", "a.txt");
    seen(&rig, T0, "agent/a", Source::Queue, mac());
    assert_eq!(preflight(&rig, T0), listed(T0));

    // Later checks in which the job says nothing: skipped (the reason D6
    // was filed), skipped by its condition, held up by another job, an
    // infrastructure problem, an override. The job stays, with the date
    // preflight last decided it.
    rig.branch("agent/b", "b.txt");
    for (n, reason) in [
        "not-applicable: the job's `if:` is false",
        "skipped-by-condition: the job's `if:` is false",
        "upstream-not-green: `lint` was not green",
        "infra-docker-unavailable: cannot connect to the Docker daemon",
        "infra-machine-lock-timeout: another run held the lock",
        "preflight-override: drift: green locally but red on GitHub 2 times",
        "unrecognised-output: act printed nothing that could be read",
    ]
    .into_iter()
    .enumerate()
    {
        let at = T0 + 10 + n as i64;
        seen(
            &rig,
            at,
            "agent/b",
            Source::Queue,
            outcome("mac", Verdict::Unknown, Some(reason)),
        );
        assert_eq!(preflight(&rig, at), listed(T0), "{reason}");
    }

    // A direct check and a batch run are checks like any other.
    seen(&rig, T0 + 30, "agent/b", Source::Direct, mac());
    assert_eq!(preflight(&rig, T0 + 30), listed(T0 + 30));
    seen(&rig, T0 + 31, "agent/a", Source::Batch, mac());
    assert_eq!(preflight(&rig, T0 + 31), listed(T0 + 31));

    // A branch with another version of the workflow file is not about the
    // current one, whatever it says: green there changes nothing here.
    rig.repo.branch(
        "agent/fix",
        &[(
            ".github/workflows/ci.yml",
            &WORKFLOW.replace("macos-latest", "ubuntu-latest"),
        )],
    );
    seen(
        &rig,
        T0 + 40,
        "agent/fix",
        Source::Queue,
        outcome("mac", Verdict::Green, None),
    );
    assert_eq!(preflight(&rig, T0 + 40), listed(T0 + 31));

    // Through the command, as JSON and as text.
    let land = |args: &[&str]| {
        let run = rig.repo.land_at(T0 + 41, args);
        run.assert_success();
        run.stdout
    };
    let json: Value = serde_json::from_str(&land(&["skips", "--json"])).unwrap();
    assert_eq!(
        json["preflight"],
        json!([{"job_id": "ci.yml/mac", "name": "CI / mac", "reason_code": "unsupported-runner",
                "last_seen": rfc3339(T0 + 31)}])
    );
    let text = land(&["skips"]);
    assert!(
        text.contains("Always unknown (preflight")
            && text.contains("  ci.yml/mac  unsupported-runner"),
        "{text}"
    );

    // The fix lands on develop: the workflow changed, what was decided for
    // the old file is not shown any more...
    rig.repo
        .git(&["merge", "--quiet", "--ff-only", "agent/fix"]);
    rig.repo.git(&["push", "--quiet", "origin", "develop"]);
    assert_eq!(preflight(&rig, T0 + 50), []);
    // ...and the green check of that content now counts: still nothing.
    rig.branch("agent/c", "c.txt");
    seen(
        &rig,
        T0 + 51,
        "agent/c",
        Source::Queue,
        outcome("mac", Verdict::Green, None),
    );
    assert_eq!(preflight(&rig, T0 + 51), []);
}

#[test]
fn a_job_that_ran_leaves_the_preflight_list() {
    let rig = rig();
    rig.branch("agent/a", "a.txt");
    rig.branch("agent/b", "b.txt");
    let secret = Some("missing-secret: the job needs secrets.TOKEN");
    seen(
        &rig,
        T0,
        "agent/a",
        Source::Queue,
        outcome("mac", Verdict::Unknown, secret),
    );
    assert_eq!(preflight(&rig, T0).len(), 1);
    // The secret is configured; the workflow file is the same. The job
    // runs: green, red or unknown for a reason of its own all mean that
    // preflight no longer stops it.
    for (n, (verdict, reason)) in [
        (
            Verdict::Unknown,
            Some("no-result: act printed nothing for the job"),
        ),
        (Verdict::Red, Some("step-failed: step 2 failed")),
        (Verdict::Green, None),
        (
            Verdict::Green,
            Some("flaky: an earlier run of this tree was red"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let at = T0 + 10 * (n as i64 + 1);
        seen(
            &rig,
            at,
            "agent/b",
            Source::Queue,
            outcome("mac", verdict, reason),
        );
        assert_eq!(preflight(&rig, at), [], "{verdict:?} {reason:?}");
        // And back when preflight decides it again.
        seen(
            &rig,
            at + 1,
            "agent/a",
            Source::Queue,
            outcome(
                "mac",
                Verdict::Unknown,
                Some("untrusted-context: reads github.actor"),
            ),
        );
        assert_eq!(
            preflight(&rig, at + 1),
            [(
                "ci.yml/mac".to_string(),
                "untrusted-context".to_string(),
                at + 1
            )]
        );
    }
}

#[test]
fn rows_from_before_the_workflow_content_was_recorded_are_compared_by_tree() {
    let rig = rig();
    rig.branch("agent/a", "a.txt");
    // Make the state, then write a row the way version 1 of the table did.
    seen(
        &rig,
        T0,
        "agent/a",
        Source::Queue,
        outcome("mac", Verdict::Green, None),
    );
    let conn = rig.ctx(T0).open_db().unwrap();
    conn.execute("DELETE FROM learning_job_outcomes", [])
        .unwrap();
    let old = |tree: &str, at: i64| {
        conn.execute(
            "INSERT INTO learning_job_outcomes
                 (job_id, name, commit_sha, tree, status, reason_code, observed_at)
             VALUES ('ci.yml/mac', 'CI / mac', 'c', ?1, 'unknown', 'unsupported-runner', ?2)",
            params![tree, at],
        )
        .unwrap();
    };
    old(&rig.repo.git(&["rev-parse", "agent/a^{tree}"]), T0 + 1);
    assert_eq!(preflight(&rig, T0 + 1).len(), 1);
    // A tree that is gone, or one without the workflow: not shown, no error.
    conn.execute("DELETE FROM learning_job_outcomes", [])
        .unwrap();
    old("0000000000000000000000000000000000000000", T0 + 2);
    old(&rig.repo.git(&["rev-parse", "develop~1^{tree}"]), T0 + 3);
    assert_eq!(preflight(&rig, T0 + 3), []);
}

fn report_at(lab: &Lab, at: i64) -> Value {
    let run = lab.land(at, &[], &["report", "--json"]);
    run.assert_success();
    serde_json::from_str(&run.stdout).unwrap()
}

fn check(lab: &Lab, at: i64, rev: &str, scenario: &str) -> (i32, Value) {
    let run = lab.land(
        at,
        &[("ACT_STANDIN_SCENARIO", scenario)],
        &["check", rev, "--json"],
    );
    assert!(
        !run.stderr.contains("learning from"),
        "the learning hook failed: {}",
        run.stderr
    );
    let value = serde_json::from_str(&run.stdout)
        .unwrap_or_else(|err| panic!("{err}: {} {}", run.stdout, run.stderr));
    (run.status, value)
}

#[test]
fn direct_checks_feed_the_skip_list_and_the_time_but_are_no_branches_processed() {
    let lab = Lab::new(&[("ci.yml", TWO_JOBS)]);
    for name in ["agent/a", "agent/b"] {
        lab.repo
            .branch(name, &[(&format!("{}.txt", &name[6..]), name)]);
    }

    // Twice unknown for a reason about the job, on different content.
    let (status, a) = check(&lab, T0, "agent/a", E2E_UNJUDGEABLE);
    assert_eq!(status, 2);
    assert_eq!(job(&a, "ci.yml/e2e")["reason_code"], "no-result");
    assert_eq!(lab.skips(T0)["skips"], json!([]));
    check(&lab, T0 + 1, "agent/b", E2E_UNJUDGEABLE);
    let skips = lab.skips(T0 + 1);
    let entry = skip(&skips, "ci.yml/e2e").expect("listed after two direct checks");
    assert_eq!(entry["seen"], 2);
    assert_eq!(lab.runs(), 2);

    // The same commit again without the cache is the same content: one
    // observation, but a run that cost time.
    let run = lab.land(
        T0 + 2,
        &[
            ("ACT_STANDIN_SCENARIO", E2E_UNJUDGEABLE),
            ("GIT_LAND_NO_CACHE", "1"),
        ],
        &["check", "agent/a", "--json"],
    );
    run.assert_status(2);
    assert_eq!(lab.runs(), 3);
    assert_eq!(skip(&lab.skips(T0 + 2), "ci.yml/e2e").unwrap()["seen"], 2);

    let r = report_at(&lab, T0 + 3);
    // Nothing went through the queue: no branch was processed, no GitHub
    // run was avoided, nothing is claimed as saved.
    assert_eq!(r["branches"]["processed"], 0);
    assert_eq!(r["branches"]["checks"], 0);
    assert_eq!(r["github_runs"]["would_have_started"], 0);
    assert_eq!(r["github_runs"]["avoided"], 0);
    assert_eq!(r["reds"]["caught_locally"], 0);
    // But the three runs happened: time and per-job history.
    let local = &r["local"];
    assert_eq!(local["direct_checks"], 3);
    let direct = local["direct_check_seconds"].as_f64().unwrap();
    assert!(direct > 0.0, "{local}");
    assert_eq!(local["compute_seconds"].as_f64(), Some(direct));
    assert_eq!(local["branch_check_seconds"].as_f64(), Some(0.0));
    assert_eq!(r["skip_list"], json!({"size": 1, "retrying": 0}));
    let stats = |r: &Value, id: &str| {
        let found = r["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job_id"] == id);
        found.cloned().unwrap_or(Value::Null)
    };
    let e2e = stats(&r, "ci.yml/e2e");
    assert_eq!(
        (e2e["checks"].as_u64(), e2e["unknown"].as_u64()),
        (Some(3), Some(3))
    );
    assert_eq!(e2e["top_reason"], "no-result");
    assert_eq!(stats(&r, "ci.yml/lint")["green"], 3);

    // A result from the cache ran nothing: no history, no time. (develop
    // is checked once for real, with e2e skipped by the list, then again.)
    let (_, first) = check(&lab, T0 + 4, "develop", PASS);
    assert_eq!(first["cached"], false);
    assert_eq!(
        job(&first, "ci.yml/e2e")["reason_code"],
        "preflight-override"
    );
    let before = report_at(&lab, T0 + 5);
    assert_eq!(before["local"]["direct_checks"], 4);
    let (_, again) = check(&lab, T0 + 5, "develop", PASS);
    assert_eq!(again["cached"], true);
    let after = report_at(&lab, T0 + 6);
    assert_eq!(after["local"], before["local"]);
    assert_eq!(after["jobs"], before["jobs"]);

    // `--since` applies to direct checks too.
    let later = lab.land(
        T0 + 7,
        &[],
        &["report", "--json", "--since", &(T0 + 4).to_string()],
    );
    let later: Value = serde_json::from_str(&later.stdout).unwrap();
    assert_eq!(later["local"]["direct_checks"], 1);
    assert_eq!(stats(&later, "ci.yml/lint")["checks"], 1);
}

#[test]
fn a_listed_job_that_fails_is_red_and_leaves_the_list() {
    let lab = Lab::new(&[("ci.yml", TWO_JOBS)]);
    for name in ["agent/a", "agent/b", "agent/c", "agent/d"] {
        lab.repo
            .branch(name, &[(&format!("{}.txt", &name[6..]), name)]);
    }
    check(&lab, T0, "agent/a", E2E_UNJUDGEABLE);
    check(&lab, T0 + 1, "agent/b", E2E_UNJUDGEABLE);
    assert!(skip(&lab.skips(T0 + 1), "ci.yml/e2e").is_some());

    // lint has to run, so act runs e2e with it, and this time a step
    // fails. The skip list must not hide that: red, and the entry is gone.
    let failing = r#"{"jobs": {"e2e": {"result": "failure", "step": "Run e2e"}}}"#;
    let (status, c) = check(&lab, T0 + 2, "agent/c", failing);
    assert_eq!(status, 1, "{c}");
    assert_eq!(job(&c, "ci.yml/e2e")["verdict"], "red");
    assert_eq!(lab.skips(T0 + 2)["skips"], json!([]));

    // Trusted again: the next branch is plainly green.
    let (status, d) = check(&lab, T0 + 3, "agent/d", PASS);
    assert_eq!(status, 0, "{d}");
    assert_eq!(job(&d, "ci.yml/e2e")["verdict"], "green");
}

#[test]
fn batch_runs_add_time_and_job_history_but_no_branch() {
    let rig = Rig::new(TRIGGERS_OFF);
    // a and b are green alone and red together: the batch has to bisect.
    rig.pooled("a", T0);
    rig.pooled("b", T0);
    rig.pooled("c", T0);
    let checker = |_: &Context, dir: &Path, commit: &str, _: &CheckOptions| {
        let clash = dir.join("a.txt").exists() && dir.join("b.txt").exists();
        let jobs = if clash {
            batch_support::red_jobs()
        } else {
            batch_support::green_jobs()
        };
        Ok(CheckResult {
            commit: commit.to_string(),
            tree: Git::new(dir).tree_of(commit)?,
            verdict: aggregate(&jobs),
            jobs,
            log_path: "/logs/batch.log".into(),
            cached: false,
            duration_ms: 5000,
        })
    };
    let request = Request {
        trigger: Fired::manual(0),
        dry_run: false,
    };
    let assembly = batch::assemble_with(&rig.ctx(T0 + 100), &request, &checker).unwrap();
    assert!(assembly.is_ready(), "{:?}", assembly.status);
    let batch_id = assembly.batch.as_ref().unwrap().id;

    let ctx = rig.ctx(T0 + 200);
    let conn = ctx.open_db().unwrap();
    let runs = batch::checks(&conn, batch_id)
        .unwrap()
        .iter()
        .filter(|check| !check.reused)
        .count() as u64;
    assert!(
        runs >= 3,
        "a red full run, a bisect and a final run: {runs}"
    );
    let time = learning::run_time(&conn, Source::Batch, None).unwrap();
    assert_eq!(
        (time.runs, time.ran, time.duration_ms),
        (runs, runs, runs * 5000)
    );

    let r = serde_json::to_value(report::build(&ctx, None).unwrap()).unwrap();
    // Three branches went through the queue (Rig stores their verdicts
    // without the learning hook); the batch runs are not branches.
    assert_eq!(r["branches"]["processed"], 3);
    assert_eq!(r["branches"]["checks"], 3);
    assert_eq!(r["github_runs"]["would_have_started"], 3);
    assert_eq!(r["reds"]["caught_locally"], 0);
    let local = &r["local"];
    assert_eq!(local["batch_runs"], runs);
    assert_eq!(local["untimed_batch_runs"], 0);
    assert_eq!(
        local["batch_check_seconds"].as_f64(),
        Some(runs as f64 * 5.0)
    );
    // 3 branch checks of 10 ms each.
    assert_eq!(local["branch_check_seconds"].as_f64(), Some(0.03));
    assert_eq!(
        local["compute_seconds"].as_f64(),
        Some(runs as f64 * 5.0 + 0.03)
    );
    // Per-job history is the batch runs only (the hook was not called for
    // the branch checks here): every run counted once.
    let jobs = r["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);
    for job in jobs {
        assert_eq!(job["checks"], runs, "{job}");
    }
    assert!(jobs[1]["red"].as_u64().unwrap() >= 1, "{}", jobs[1]);

    // The period: nothing of it after the assembly.
    let later = serde_json::to_value(report::build(&ctx, Some(T0 + 150)).unwrap()).unwrap();
    assert_eq!(later["local"]["batch_check_seconds"].as_f64(), Some(0.0));
    assert_eq!(later["jobs"], json!([]));

    // A batch from before its runs were observed: the time of its final
    // run is still there, the other runs are named as untimed, and nothing
    // is counted twice.
    conn.execute("DELETE FROM learning_runs", []).unwrap();
    let old = serde_json::to_value(report::build(&ctx, None).unwrap()).unwrap();
    assert_eq!(old["local"]["batch_check_seconds"].as_f64(), Some(5.0));
    assert_eq!(old["local"]["batch_runs"], runs);
    assert_eq!(old["local"]["untimed_batch_runs"], runs - 1);
}
