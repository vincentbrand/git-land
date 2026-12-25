//! `git land report` (plan 06): every number against a scripted history
//! whose expected values are worked out by hand in the comments.
//!
//! The history is written through the real APIs: queue verdicts as the
//! worker stores them, batches assembled by plan 04 (with a scripted
//! checker), handoffs and GitHub's check results through plan 05, and
//! the learning hooks.

mod batch_support;
mod common;
mod learning_support;

use std::cell::Cell;
use std::path::Path;

use batch_support::{Rig, TRIGGERS_OFF};
use git_land::batch::{self, Batch, Fired, Request, TriggerKind};
use git_land::engine::{aggregate, CheckOptions, CheckResult, JobResult, Verdict};
use git_land::git::Git;
use git_land::handoff::{self, CheckRun, CheckStatus, Handoff, NewHandoff};
use git_land::queue::WorkerId;
use git_land::{learning, report, Context};
use learning_support::{rfc3339, skip, Lab, DAY, E2E_UNJUDGEABLE, ONE_JOB, T0};
use serde_json::{json, Value};

fn job(key: &str, verdict: Verdict, reason: Option<&str>) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{key}"),
        name: format!("CI / {key}"),
        verdict,
        reason: reason.map(str::to_string),
        failed_step: None,
        duration_ms: 1,
    }
}

/// The three kinds of branch of the history. Every check has the jobs
/// `lint`, `test` and `e2e`.
fn green() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job("test", Verdict::Green, None),
        job("e2e", Verdict::Green, None),
    ]
}

fn red() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job(
            "test",
            Verdict::Red,
            Some("step-failed: step \"Run tests\" failed"),
        ),
        job("e2e", Verdict::Green, None),
    ]
}

fn unknown() -> Vec<JobResult> {
    vec![
        job("lint", Verdict::Green, None),
        job("test", Verdict::Green, None),
        job(
            "e2e",
            Verdict::Unknown,
            Some("no-result: act printed nothing for the job"),
        ),
    ]
}

struct History {
    rig: Rig,
    prs: Cell<u64>,
}

impl History {
    fn new(config: &str) -> History {
        History {
            rig: Rig::new(&format!("{TRIGGERS_OFF}{config}")),
            prs: Cell::new(0),
        }
    }

    /// Queue `branch` (created when missing) and store the verdict of its
    /// check the way the worker does, learning hook included.
    fn checked(&self, branch: &str, at: i64, jobs: Vec<JobResult>, seconds: u64, cached: bool) {
        let repo = &self.rig.repo;
        let exists = repo
            .try_git_in(
                repo.path(),
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
            )
            .success();
        if !exists {
            let file = format!("{}.txt", branch.replace('/', "-"));
            repo.branch(branch, &[(&file, branch)]);
        }
        let ctx = self.rig.ctx(at);
        let queue = self.rig.queue(at);
        let commit = repo.sha(&format!("refs/heads/{branch}"));
        queue.add(branch, &commit).unwrap();
        let worker = WorkerId {
            token: "1-test-0".to_string(),
            pid: 1,
        };
        let claim = queue.next_queued(&worker).unwrap().expect("a queued entry");
        assert_eq!(claim.branch, branch);
        let result = CheckResult {
            commit: commit.clone(),
            tree: repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]),
            verdict: aggregate(&jobs),
            jobs,
            log_path: repo.state_dir().join("logs").join("own check.log"),
            cached,
            duration_ms: seconds * 1000,
        };
        queue
            .record_verdict(&claim, &result)
            .unwrap()
            .require()
            .unwrap();
        learning::observe_check(&ctx, &result).unwrap();
    }

    /// Close a batch from the pool with `trigger`; its final run is green
    /// and takes `seconds`.
    fn batch(&self, at: i64, trigger: Fired, seconds: u64) -> Batch {
        let checker = move |_: &Context, dir: &Path, commit: &str, _: &CheckOptions| {
            let jobs = green();
            Ok(CheckResult {
                commit: commit.to_string(),
                tree: Git::new(dir).tree_of(commit)?,
                verdict: aggregate(&jobs),
                jobs,
                log_path: "/logs/final.log".into(),
                cached: false,
                duration_ms: seconds * 1000,
            })
        };
        let request = Request {
            trigger,
            dry_run: false,
        };
        let assembly = batch::assemble_with(&self.rig.ctx(at), &request, &checker).unwrap();
        assert!(assembly.is_ready(), "{:?}", assembly.status);
        assembly.batch.unwrap()
    }

    /// A handoff with a pull request, created at `at`.
    fn sent(&self, new: &NewHandoff, at: i64) -> Handoff {
        let conn = self.rig.ctx(at).open_db().unwrap();
        let handoff = handoff::record_handoff(&conn, new, at).unwrap();
        let pr = self.prs.get() + 1;
        self.prs.set(pr);
        handoff::set_pr(&conn, handoff.id, pr, "https://github.invalid/pull", at).unwrap();
        handoff
    }

    fn batch_sent(&self, batch: &Batch, at: i64) -> Handoff {
        self.sent(
            &NewHandoff::batch(
                "origin",
                &batch.branch,
                batch.head_commit.as_deref().unwrap(),
                "develop",
                &batch.id.to_string(),
            ),
            at,
        )
    }

    /// GitHub's answer: `(check, status, runner seconds)`.
    fn github(&self, handoff: &Handoff, at: i64, checks: &[(&str, CheckStatus, i64)]) {
        let runs: Vec<CheckRun> = checks
            .iter()
            .map(|(name, status, seconds)| CheckRun {
                name: name.to_string(),
                workflow: "CI".to_string(),
                event: "pull_request".to_string(),
                status: *status,
                state: status.as_str().to_uppercase(),
                link: None,
                started_at: Some(rfc3339(at)),
                completed_at: Some(rfc3339(at + seconds)),
            })
            .collect();
        let conn = self.rig.ctx(at).open_db().unwrap();
        handoff::record_checks(&conn, handoff.id, &runs, at).unwrap();
    }

    fn report(&self, at: i64, since: Option<i64>) -> Value {
        serde_json::to_value(report::build(&self.rig.ctx(at), since).unwrap()).unwrap()
    }
}

const T1: i64 = T0 + 10 * DAY;
const NOW: i64 = T0 + 20 * DAY;

/// Two periods, ten days apart.
///
/// Day 0: `a`, `b`, `c` green (60 s, 30 s, 30 s), `r` red (20 s), `u`
/// unknown (10 s). `b` is removed and added again: answered from the
/// cache. Batch 1 (`go`) merges a, c, b; its final run takes 7 s. One
/// batch PR (GitHub: lint 60 s + test 120 s, all green) and one regular
/// PR for `u` (60 s + 60 s).
///
/// Day 10: `d`, `e` green (40 s each), `r2` red (5 s). Batch 2 (commit
/// trigger) merges d, e; final run 9 s. One batch PR (lint 60 s green,
/// test 180 s **red**).
fn history(config: &str) -> History {
    let h = History::new(config);
    use CheckStatus::{Failure, Success};

    h.checked("agent/a", T0, green(), 60, false);
    h.checked("agent/b", T0 + 1, green(), 30, false);
    h.checked("agent/c", T0 + 2, green(), 30, false);
    h.checked("agent/r", T0 + 3, red(), 20, false);
    h.checked("agent/u", T0 + 4, unknown(), 10, false);
    h.rig.queue(T0 + 5).remove("agent/b").unwrap();
    h.checked("agent/b", T0 + 6, green(), 30, true);

    let first = h.batch(T0 + 100, Fired::manual(3), 7);
    assert_eq!(
        batch::included(&h.rig.ctx(T0).open_db().unwrap(), first.id)
            .unwrap()
            .len(),
        3
    );
    let pr = h.batch_sent(&first, T0 + 200);
    h.github(
        &pr,
        T0 + 300,
        &[("lint", Success, 60), ("test", Success, 120)],
    );
    let u = h.rig.repo.sha("refs/heads/agent/u");
    let regular = h.sent(
        &NewHandoff::regular("origin", "agent/u", &u, "develop"),
        T0 + 200,
    );
    h.github(
        &regular,
        T0 + 300,
        &[("lint", Success, 60), ("test", Success, 60)],
    );
    assert_eq!(
        learning::compare_batch(&h.rig.ctx(T0 + 300), first.id).unwrap(),
        []
    );

    h.checked("agent/d", T1, green(), 40, false);
    h.checked("agent/e", T1 + 1, green(), 40, false);
    h.checked("agent/r2", T1 + 2, red(), 5, false);
    let trigger = Fired {
        kind: TriggerKind::Commits,
        count: 2,
        limit: 2,
    };
    let second = h.batch(T1 + 100, trigger, 9);
    let pr = h.batch_sent(&second, T1 + 200);
    h.github(
        &pr,
        T1 + 300,
        &[("lint", Success, 60), ("test", Failure, 180)],
    );
    let events = learning::compare_batch(&h.rig.ctx(T1 + 300), second.id).unwrap();
    assert_eq!(events.len(), 1);
    // Following the PR again must not change a number.
    learning::compare_batch(&h.rig.ctx(T1 + 400), second.id).unwrap();
    h
}

fn close(value: &Value, expected: f64) -> bool {
    (value.as_f64().expect("a number") - expected).abs() < 1e-9
}

#[test]
fn every_number_matches_the_scripted_history() {
    let h = history("");
    let r = h.report(NOW, None);

    assert_eq!(r["since"], Value::Null);
    assert_eq!(r["generated_at"], rfc3339(NOW));

    // 9 stored verdicts, one of them cached; b counts once: 8 branches.
    // green a b c d e = 5, red r r2 = 2, unknown u = 1.
    let b = &r["branches"];
    assert_eq!(b["checks"], 9);
    assert_eq!(b["cached_checks"], 1);
    assert_eq!(b["processed"], 8);
    assert_eq!(
        (
            b["green"].as_u64(),
            b["red"].as_u64(),
            b["unknown"].as_u64()
        ),
        (Some(5), Some(2), Some(1))
    );
    assert!(close(&b["green_share"], 0.625));
    assert!(close(&b["red_share"], 0.25));
    assert!(close(&b["unknown_share"], 0.125));

    // Two batches with 3 and 2 branches.
    assert_eq!(
        r["batches"],
        json!({"sent": 2, "recorded": 2, "branches": 5, "average_size": 2.5,
               "triggers": {"commits": 1, "lines": 0, "manual": 1, "time": 0}})
    );

    // 8 branches would have started 8 runs; 2 batch PRs + 1 regular PR did.
    assert_eq!(
        r["github_runs"],
        json!({"would_have_started": 8, "started": 3, "batch_prs": 2, "regular_prs": 1, "avoided": 5})
    );

    // Measured runs: 180 s, 120 s and 240 s of runner time: 180 s = 3 min
    // on average. 5 runs avoided x 3 min = 15 min; x 0.008 = 0.12.
    let s = &r["savings"];
    assert_eq!(s["avg_run_source"], "measured");
    assert!(close(&s["avg_run_minutes"], 3.0));
    assert!(close(&s["minutes_saved"], 15.0));
    assert!(close(&s["price_per_minute"], 0.008));
    assert!(close(&s["cost_saved"], 0.12));

    // Branch checks that ran: 60+30+30+20+10 + 40+40+5 = 235 s (the cached
    // 30 s are not spent twice). Batch final runs: 7 + 9 = 16 s.
    let l = &r["local"];
    assert!(close(&l["branch_check_seconds"], 235.0));
    assert!(close(&l["batch_check_seconds"], 16.0));
    assert!(close(&l["compute_seconds"], 251.0));
    assert!(close(&l["direct_check_seconds"], 0.0));
    assert_eq!(l["direct_checks"], 0);
    assert_eq!(l["batch_runs"], 2);
    assert_eq!(l["untimed_batch_runs"], 0);

    assert_eq!(r["reds"], json!({"caught_locally": 2, "in_combination": 0}));

    // Per job over the 9 stored verdicts and the 2 final runs of the
    // batches (all green; a batch run is a check of the job, not a branch
    // processed): lint always green; test red on r and r2; e2e unknown on
    // u.
    assert_eq!(
        r["jobs"],
        json!([
            {"job_id": "ci.yml/e2e", "name": "CI / e2e", "checks": 11, "green": 10, "red": 0,
             "unknown": 1, "skipped": 0, "unknown_rate": 1.0 / 11.0, "top_reason": "no-result"},
            {"job_id": "ci.yml/lint", "name": "CI / lint", "checks": 11, "green": 11, "red": 0,
             "unknown": 0, "skipped": 0, "unknown_rate": 0.0, "top_reason": null},
            {"job_id": "ci.yml/test", "name": "CI / test", "checks": 11, "green": 9, "red": 2,
             "unknown": 0, "skipped": 0, "unknown_rate": 0.0, "top_reason": null},
        ])
    );

    // One observation of e2e is below skip_after: nothing listed.
    assert_eq!(r["skip_list"], json!({"size": 0, "retrying": 0}));
    // Batch 1: lint and test agree. Batch 2: lint agrees, test drifted.
    // (GitHub has no e2e check: nothing to compare.) One event is below
    // the limit: nobody is demoted.
    assert_eq!(
        r["drift"],
        json!({"events": 1, "unmatched": 0, "agreements": 3, "false_reds": 0,
               "red_samples": 0, "demoted_jobs": []})
    );
}

#[test]
fn since_counts_only_the_second_period() {
    let h = history("[learning]\ndrift_limit = 1\n");
    let since = T0 + 5 * DAY;
    let r = h.report(NOW, Some(since));
    assert_eq!(r["since"], rfc3339(since));

    // d, e green and r2 red.
    let b = &r["branches"];
    assert_eq!(
        (b["checks"].as_u64(), b["cached_checks"].as_u64()),
        (Some(3), Some(0))
    );
    assert_eq!(b["processed"], 3);
    assert_eq!(
        (
            b["green"].as_u64(),
            b["red"].as_u64(),
            b["unknown"].as_u64()
        ),
        (Some(2), Some(1), Some(0))
    );
    assert!(close(&b["green_share"], 2.0 / 3.0));
    assert_eq!(
        r["batches"],
        json!({"sent": 1, "recorded": 1, "branches": 2, "average_size": 2.0,
               "triggers": {"commits": 1, "lines": 0, "manual": 0, "time": 0}})
    );
    assert_eq!(
        r["github_runs"],
        json!({"would_have_started": 3, "started": 1, "batch_prs": 1, "regular_prs": 0, "avoided": 2})
    );
    // The one run of the period took 240 s = 4 min; 2 x 4 = 8; x 0.008.
    let s = &r["savings"];
    assert_eq!(s["avg_run_source"], "measured");
    assert!(close(&s["avg_run_minutes"], 4.0));
    assert!(close(&s["minutes_saved"], 8.0));
    assert!(close(&s["cost_saved"], 0.064));
    let l = &r["local"];
    assert!(close(&l["branch_check_seconds"], 85.0));
    assert!(close(&l["batch_check_seconds"], 9.0));
    assert!(close(&l["compute_seconds"], 94.0));
    assert_eq!(l["batch_runs"], 1);
    assert_eq!(r["reds"]["caught_locally"], 1);
    let jobs = r["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 3);
    assert!(jobs
        .iter()
        .all(|job| job["checks"] == 4 && job["unknown"] == 0));
    assert_eq!(jobs[2]["red"], 1);
    // With a limit of 1 the drift of batch 2 demoted the job; the list of
    // demoted jobs is the list now, whatever the period.
    assert_eq!(
        r["drift"],
        json!({"events": 1, "unmatched": 0, "agreements": 1, "false_reds": 0,
               "red_samples": 0, "demoted_jobs": ["ci.yml/test"]})
    );

    // The boundary is inclusive: from the very second of d's check.
    assert_eq!(h.report(NOW, Some(T1))["branches"]["processed"], 3);
    assert_eq!(h.report(NOW, Some(T1 + 1))["branches"]["processed"], 2);

    // A period after everything: zeros, and no division by zero. The run
    // length falls back to what was measured in all history.
    let later = h.report(NOW, Some(NOW));
    assert_eq!(later["branches"]["processed"], 0);
    assert!(close(&later["branches"]["green_share"], 0.0));
    assert_eq!(later["batches"]["sent"], 0);
    assert!(close(&later["batches"]["average_size"], 0.0));
    assert_eq!(later["github_runs"]["avoided"], 0);
    assert_eq!(later["savings"]["avg_run_source"], "measured-all-time");
    assert!(close(&later["savings"]["avg_run_minutes"], 3.0));
    assert!(close(&later["savings"]["minutes_saved"], 0.0));
    assert!(close(&later["local"]["compute_seconds"], 0.0));
    assert_eq!(later["jobs"], json!([]));
    assert_eq!(later["drift"]["events"], 0);
}

#[test]
fn a_configured_run_length_wins_over_the_measured_one() {
    let h = history("[report]\navg_run_minutes = 10\nprice_per_minute = 0.5\n");
    let r = h.report(NOW, None);
    // 5 avoided runs x 10 min = 50 min; x 0.5 = 25.
    let s = &r["savings"];
    assert_eq!(s["avg_run_source"], "configured");
    assert!(close(&s["avg_run_minutes"], 10.0));
    assert!(close(&s["minutes_saved"], 50.0));
    assert!(close(&s["cost_saved"], 25.0));
}

#[test]
fn more_runs_started_than_branches_processed_is_a_negative_saving() {
    // A period that only sees the PRs of earlier work.
    let h = history("");
    let since = T1 + 150;
    let r = h.report(NOW, Some(since));
    assert_eq!(
        r["github_runs"],
        json!({"would_have_started": 0, "started": 1, "batch_prs": 1, "regular_prs": 0, "avoided": -1})
    );
    assert!(close(&r["savings"]["minutes_saved"], -4.0));
    assert!(close(&r["savings"]["cost_saved"], -0.032));
}

#[test]
fn the_command_prints_the_same_numbers_as_text_and_json() {
    let h = history("");
    let run = |args: &[&str]| {
        let run = h.rig.repo.land_with(
            h.rig.repo.path(),
            args,
            &[("GIT_LAND_NOW", &NOW.to_string())],
        );
        run.assert_success();
        run.stdout
    };
    // The very text: every number as the library computes it.
    let pretty = |since: Option<i64>| {
        let report = report::build(&h.rig.ctx(NOW), since).unwrap();
        format!("{}\n", serde_json::to_string_pretty(&report).unwrap())
    };
    assert_eq!(run(&["report", "--json"]), pretty(None));

    let text = run(&["report"]);
    for line in [
        "git land report: all recorded history",
        "Branches",
        "  processed                   8",
        "  green                       5   62.5%",
        "  red                         2   25.0%",
        "  unknown                     1   12.5%",
        "  checks                      9   1 answered from the cache",
        "  sent                        2",
        "  average size              2.5   5 branches in 2 batches",
        "  closed by                       commits 1, lines 0, manual 1, time 0",
        "  would have started          8   one per branch processed",
        "  started                     3   2 batch PRs + 1 regular PRs",
        "  avoided                     5",
        "  minutes per run           3.0   measured on this repository's GitHub runs",
        "  runner minutes           15.0   avoided runs x minutes per run",
        "  cost saved               0.12   at 0.008 per minute",
        "  compute time           4m 11s   branch checks 3m 55s, batch runs 16s, direct checks 0s",
        "  reds caught                 2   failed runs that never reached GitHub; 0 more failed only in combination",
        "  JOB          CHECKS  UNKNOWN    RATE  MOST COMMON REASON",
        "  ci.yml/e2e       11        1    9.1%  no-result",
        "  ci.yml/lint      11        0    0.0%",
        "  skip list                   0   jobs not tried locally; 0 being retried",
        "  drift events                1   green locally, red on GitHub; 3 agreements, 0 unmatched GitHub failures",
        "  demoted jobs                0",
        "  false reds                  0   of 0 red branches sampled on GitHub",
    ] {
        assert!(
            text.lines().any(|have| have == line),
            "missing line {line:?} in:\n{text}"
        );
    }

    // --since: a date, an RFC 3339 time and unix seconds mean the same.
    let since = T0 + 5 * DAY;
    let by_unix = run(&["report", "--json", "--since", &since.to_string()]);
    let by_time = run(&["report", "--json", "--since", &rfc3339(since)]);
    assert_eq!(by_unix, by_time);
    let filtered: Value = serde_json::from_str(&by_unix).unwrap();
    assert_eq!(by_unix, pretty(Some(since)));
    assert_eq!(filtered["branches"]["processed"], 3);
    let date = &rfc3339(since)[..10];
    let by_date: Value =
        serde_json::from_str(&run(&["report", "--json", "--since", date])).unwrap();
    assert_eq!(by_date["since"], format!("{date}T00:00:00Z"));
    assert!(run(&["report", "--since", date])
        .starts_with(&format!("git land report: since {date}T00:00:00Z\n")));

    let bad = h.rig.repo.land(&["report", "--since", "last week"]);
    bad.assert_status(4);
    assert!(
        bad.stderr.contains("invalid --since `last week`"),
        "{}",
        bad.stderr
    );
    assert_eq!(bad.stderr.trim_end().lines().count(), 1);
}

#[test]
fn an_empty_history_is_all_zeros() {
    // No state at all, and state without history.
    let repo = common::TestRepo::new();
    let bare: Value = serde_json::from_str(&repo.land(&["report", "--json"]).stdout).unwrap();
    assert!(!repo.state_dir().exists());
    repo.land(&["init"]).assert_success();
    let run = repo.land_at(T0, &["report", "--json"]);
    run.assert_success();
    let mut empty: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(empty["generated_at"], rfc3339(T0));
    empty["generated_at"] = bare["generated_at"].clone();
    assert_eq!(empty, bare, "no state and no history report the same");

    assert_eq!(
        empty["branches"],
        json!({"processed": 0, "green": 0, "red": 0, "unknown": 0, "green_share": 0.0,
               "red_share": 0.0, "unknown_share": 0.0, "checks": 0, "cached_checks": 0})
    );
    assert_eq!(
        empty["batches"],
        json!({"sent": 0, "recorded": 0, "branches": 0, "average_size": 0.0,
               "triggers": {"commits": 0, "lines": 0, "manual": 0, "time": 0}})
    );
    assert_eq!(
        empty["github_runs"],
        json!({"would_have_started": 0, "started": 0, "batch_prs": 0, "regular_prs": 0, "avoided": 0})
    );
    assert_eq!(
        empty["savings"],
        json!({"avg_run_minutes": 0.0, "avg_run_source": "none", "minutes_saved": 0.0,
               "price_per_minute": 0.008, "cost_saved": 0.0})
    );
    assert_eq!(
        empty["local"],
        json!({"compute_seconds": 0.0, "branch_check_seconds": 0.0, "batch_check_seconds": 0.0,
               "direct_check_seconds": 0.0, "direct_checks": 0,
               "batch_runs": 0, "untimed_batch_runs": 0})
    );
    assert_eq!(
        empty["reds"],
        json!({"caught_locally": 0, "in_combination": 0})
    );
    assert_eq!(empty["jobs"], json!([]));
    assert_eq!(empty["skip_list"], json!({"size": 0, "retrying": 0}));
    assert_eq!(
        empty["drift"],
        json!({"events": 0, "unmatched": 0, "agreements": 0, "false_reds": 0,
               "red_samples": 0, "demoted_jobs": []})
    );

    let text = repo.land(&["report"]);
    text.assert_success();
    assert!(
        text.stdout.contains("  processed                   0"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.contains("no job has been checked"),
        "{}",
        text.stdout
    );
    assert!(
        !text.stdout.contains("NaN") && !text.stdout.contains("inf"),
        "{}",
        text.stdout
    );
}

#[test]
fn the_skip_list_and_real_checks_show_up_in_the_report() {
    // Through the worker and the stand-in: two branches whose only job
    // cannot be judged, and a third that is skipped without a run.
    let lab = Lab::new(&[("ci.yml", ONE_JOB)]);
    lab.check_new(T0, "agent/a", E2E_UNJUDGEABLE);
    lab.check_new(T0 + 60, "agent/b", E2E_UNJUDGEABLE);
    lab.check_new(T0 + 120, "agent/c", E2E_UNJUDGEABLE);
    assert_eq!(lab.runs(), 2);
    assert!(skip(&lab.skips(T0 + 120), "ci.yml/e2e").is_some());

    let run = lab.land(T0 + 180, &[], &["report", "--json"]);
    run.assert_success();
    let r: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(r["branches"]["processed"], 3);
    assert_eq!(r["branches"]["unknown"], 3);
    assert_eq!(r["skip_list"], json!({"size": 1, "retrying": 0}));
    // Three checks ended unknown; twice act said so, once the skip list.
    assert_eq!(
        r["jobs"],
        json!([{"job_id": "ci.yml/e2e", "name": "CI / e2e", "checks": 3, "green": 0, "red": 0,
                "unknown": 3, "skipped": 0, "unknown_rate": 1.0, "top_reason": "no-result"}])
    );
    assert_eq!(r["github_runs"]["avoided"], 3);
    assert_eq!(r["savings"]["avg_run_source"], "none");
    assert!(r["local"]["compute_seconds"].as_f64().unwrap() > 0.0);
}
