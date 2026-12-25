//! Drift detection (plan 06): the final local run of a batch compared with
//! GitHub's per-job answers, demotion of jobs that drift, and the reverse
//! sample for false reds.
//!
//! Batches are real ones (assembled by plan 04 with a scripted checker),
//! handoffs and GitHub's answers are stored through plan 05's API, and
//! the effect of a demotion is checked through the binary and the
//! stand-in for `act`.

mod batch_support;
mod common;
mod learning_support;

use std::cell::Cell;

use batch_support::{Answer, Rig, Script, TRIGGERS_OFF};
use common::{act_standin, toml_str};
use git_land::batch::Batch;
use git_land::engine::{JobResult, Verdict};
use git_land::handoff::{self, CheckRun, CheckStatus, Handoff, NewHandoff};
use git_land::learning::{self, DriftEvent, DriftKind};
use learning_support::{DAY, T0};
use serde_json::Value;

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - name: Lint
        run: ./lint.sh
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
";

fn local(key: &str, verdict: Verdict, reason: Option<&str>) -> JobResult {
    JobResult {
        job_id: format!("ci.yml/{key}"),
        name: format!("CI / {key}"),
        verdict,
        reason: reason.map(str::to_string),
        failed_step: None,
        duration_ms: 5,
    }
}

/// The final run of an ordinary batch: both jobs green.
fn green() -> Vec<JobResult> {
    vec![
        local("lint", Verdict::Green, None),
        local("test", Verdict::Green, None),
    ]
}

fn gh(name: &str, workflow: &str, status: CheckStatus) -> CheckRun {
    let state = match status {
        CheckStatus::Pending => "IN_PROGRESS",
        CheckStatus::Success => "SUCCESS",
        CheckStatus::Failure => "FAILURE",
        CheckStatus::Skipped => "SKIPPED",
        CheckStatus::Cancelled => "CANCELLED",
    };
    CheckRun {
        name: name.to_string(),
        workflow: workflow.to_string(),
        event: "pull_request".to_string(),
        status,
        state: state.to_string(),
        link: Some(format!("https://github.invalid/runs/{name}")),
        started_at: Some("2026-01-01T00:00:00Z".to_string()),
        completed_at: status
            .is_final()
            .then(|| "2026-01-01T00:02:00Z".to_string()),
    }
}

use CheckStatus::{Failure, Success};

/// A repository in which batches are assembled, handed off and answered
/// by "GitHub", all through the library.
struct Field {
    rig: Rig,
    branches: Cell<u32>,
    prs: Cell<u64>,
}

impl Field {
    fn new(config: &str) -> Field {
        Field::with("", config)
    }

    /// `batch_keys` go into `[batch]`, `config` is appended as it is.
    fn with(batch_keys: &str, config: &str) -> Field {
        let rig = Rig::new(&format!(
            "{TRIGGERS_OFF}{batch_keys}[act]\nbinary = {}\nmachine_lock = false\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n{config}",
            toml_str(act_standin())
        ));
        rig.repo.commit_file(
            rig.repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        rig.repo.git(&["push", "--quiet", "origin", "develop"]);
        Field {
            rig,
            branches: Cell::new(0),
            prs: Cell::new(0),
        }
    }

    /// A ready batch of one new branch whose final run answered `jobs`.
    fn batch(&self, at: i64, jobs: Vec<JobResult>) -> Batch {
        let n = self.branches.get() + 1;
        self.branches.set(n);
        self.rig.pooled(&format!("b{n}"), at);
        let script = Script::new(move |_| Answer::Jobs(jobs.clone()));
        let assembly = self.rig.go(at, &script);
        assert!(assembly.is_ready(), "{:?}", assembly.status);
        assembly.batch.expect("a batch")
    }

    /// The batch's own PR: a recorded handoff with a pull request.
    fn handoff(&self, batch: &Batch, at: i64) -> Handoff {
        let new = NewHandoff::batch(
            "origin",
            &batch.branch,
            batch.head_commit.as_deref().expect("a head"),
            "develop",
            &batch.id.to_string(),
        );
        self.with_pr(&new, at)
    }

    fn with_pr(&self, new: &NewHandoff, at: i64) -> Handoff {
        let conn = self.rig.ctx(at).open_db().unwrap();
        let handoff = handoff::record_handoff(&conn, new, at).unwrap();
        let pr = self.prs.get() + 1;
        self.prs.set(pr);
        handoff::set_pr(
            &conn,
            handoff.id,
            pr,
            &format!("https://github.invalid/pull/{pr}"),
            at,
        )
        .unwrap();
        handoff::get_handoff(&conn, handoff.id).unwrap()
    }

    /// What GitHub answered for a handoff, as `handoff::follow` stores it.
    fn github(&self, handoff: &Handoff, at: i64, runs: &[CheckRun]) {
        let conn = self.rig.ctx(at).open_db().unwrap();
        handoff::record_checks(&conn, handoff.id, runs, at).unwrap();
    }

    fn compare(&self, batch: &Batch, at: i64) -> Vec<DriftEvent> {
        learning::compare_batch(&self.rig.ctx(at), batch.id).unwrap()
    }

    /// One whole batch: assembled green, sent, `test` answered by GitHub
    /// with `test`, compared.
    fn round(&self, at: i64, test: CheckStatus) -> (Batch, Vec<DriftEvent>) {
        let batch = self.batch(at, green());
        let handoff = self.handoff(&batch, at);
        self.github(
            &handoff,
            at,
            &[gh("lint", "CI", Success), gh("test", "CI", test)],
        );
        let events = self.compare(&batch, at);
        (batch, events)
    }

    fn demoted(&self, at: i64) -> Vec<String> {
        learning::demotions(&self.rig.ctx(at))
            .unwrap()
            .into_iter()
            .map(|demotion| demotion.job_id)
            .collect()
    }

    fn counts(&self, at: i64) -> learning::ComparisonCounts {
        let conn = self.rig.ctx(at).open_db().unwrap();
        learning::comparison_counts(&conn, None).unwrap()
    }

    /// `git land <args>` with the stand-in passing every job.
    fn land(&self, at: i64, args: &[&str]) -> common::Run {
        let log = self.log();
        self.rig.repo.land_with(
            self.rig.repo.path(),
            args,
            &[
                ("GIT_LAND_NOW", &at.to_string()),
                ("ACT_STANDIN_SCENARIO", "auto-pass"),
                ("ACT_STANDIN_LOG", log.to_str().unwrap()),
            ],
        )
    }

    fn log(&self) -> std::path::PathBuf {
        self.rig.repo.root().join("act calls.jsonl")
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("\"kind\": \"run\""))
            .count()
    }

    /// `git land check develop --json`: exit code and object.
    fn check(&self, at: i64) -> (i32, Value) {
        let run = self.land(at, &["check", "develop", "--json"]);
        let value = serde_json::from_str(&run.stdout)
            .unwrap_or_else(|err| panic!("{err}: {} {}", run.stdout, run.stderr));
        (run.status, value)
    }
}

fn job<'a>(check: &'a Value, job_id: &str) -> &'a Value {
    learning_support::job(check, job_id)
}

#[test]
fn agreement_is_recorded_and_one_drift_event_is_still_trusted() {
    let field = Field::new("");
    let (_, events) = field.round(T0, Success);
    assert_eq!(events, [], "green on both sides is no event");
    let counts = field.counts(T0);
    assert_eq!((counts.agree, counts.drift, counts.unmatched), (2, 0, 0));

    let (batch, events) = field.round(T0 + 60, Failure);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.kind, DriftKind::Drift);
    assert!(event.new);
    assert_eq!(event.job_id.as_deref(), Some("ci.yml/test"));
    assert_eq!(event.job_name.as_deref(), Some("CI / test"));
    assert_eq!(event.batch_id, Some(batch.id.to_string()));
    assert_eq!(event.github_check, "test");
    assert_eq!(event.github_workflow, "CI");
    assert_eq!(event.github_state, "FAILURE");
    assert_eq!(
        event.github_link.as_deref(),
        Some("https://github.invalid/runs/test")
    );
    assert_eq!(event.github_checks, 1);
    assert_eq!(event.matched_by.as_deref(), Some("name"));
    assert_eq!(event.commit, batch.head_commit);
    assert_eq!(
        event.local_log,
        batch
            .result
            .as_ref()
            .map(|result| result.log_path.display().to_string()),
        "the local half of the log reference"
    );
    assert_eq!(event.detected_at, T0 + 60);
    let counts = field.counts(T0 + 60);
    assert_eq!((counts.agree, counts.drift), (3, 1));

    // One event is below the limit of two: the job is still trusted.
    assert_eq!(field.demoted(T0 + 60), Vec::<String>::new());
    let ctx = field.rig.ctx(T0 + 60);
    assert_eq!(
        learning::preflight_override(&ctx, "ci.yml", "test").unwrap(),
        None
    );
    let (status, check) = field.check(T0 + 60);
    assert_eq!(status, 0, "{check}");
    assert_eq!(check["verdict"], "green");
}

#[test]
fn two_drift_events_demote_the_job_even_for_a_cached_green_until_cleared() {
    let field = Field::new("");

    // develop is green locally, and the result is in the cache.
    let (status, first) = field.check(T0);
    assert_eq!((status, first["verdict"].as_str()), (0, Some("green")));
    assert_eq!(field.runs(), 1);
    let (status, cached) = field.check(T0);
    assert_eq!(status, 0);
    assert_eq!(cached["cached"], true);
    assert_eq!(field.runs(), 1);

    let (first_batch, _) = field.round(T0 + 60, Failure);
    assert_eq!(field.demoted(T0 + 60), Vec::<String>::new());
    let (second_batch, events) = field.round(T0 + 120, Failure);
    assert_eq!(events.len(), 1);
    assert_eq!(field.demoted(T0 + 120), ["ci.yml/test"]);

    // The hook answers for the demoted job only.
    let ctx = field.rig.ctx(T0 + 180);
    let text = learning::preflight_override(&ctx, "ci.yml", "test")
        .unwrap()
        .expect("demoted");
    assert!(
        text.starts_with("drift: green locally but red on GitHub 2 times"),
        "{text}"
    );
    assert!(
        text.contains(&format!("batches {}, {}", first_batch.id, second_batch.id)),
        "{text}"
    );
    assert!(text.contains("git land skips clear ci.yml/test"), "{text}");
    assert_eq!(
        learning::preflight_override(&ctx, "ci.yml", "lint").unwrap(),
        None
    );

    // The cached green of develop is no longer green: nothing runs, the
    // job is unknown, the other job keeps its result.
    let (status, check) = field.check(T0 + 180);
    assert_eq!(status, 2, "{check}");
    assert_eq!(check["verdict"], "unknown");
    assert_eq!(check["cached"], true);
    assert_eq!(field.runs(), 1, "still answered from the cache");
    assert_eq!(job(&check, "ci.yml/lint")["verdict"], "green");
    let test = job(&check, "ci.yml/test");
    assert_eq!(test["verdict"], "unknown");
    assert_eq!(test["reason_code"], "preflight-override");
    assert!(test["reason_text"].as_str().unwrap().starts_with("drift:"));

    // A fresh run of other content: act runs for lint, test stays unknown.
    field
        .rig
        .repo
        .branch("agent/fresh", &[("fresh.txt", "x\n")]);
    let fresh = field.land(T0 + 180, &["check", "agent/fresh", "--json"]);
    fresh.assert_status(2);
    let fresh: Value = serde_json::from_str(&fresh.stdout).unwrap();
    assert_eq!(fresh["cached"], false);
    assert_eq!(field.runs(), 2);
    assert_eq!(
        job(&fresh, "ci.yml/test")["reason_code"],
        "preflight-override"
    );

    // `git land skips` shows it, as text and as JSON.
    let listing = field.land(T0 + 180, &["skips"]);
    listing.assert_success();
    assert!(
        listing.stdout.contains("ci.yml/test  drift")
            && listing
                .stdout
                .contains("green locally but red on GitHub 2 times")
            && listing.stdout.contains("when cleared"),
        "{}",
        listing.stdout
    );
    let json: Value =
        serde_json::from_str(&field.land(T0 + 180, &["skips", "--json"]).stdout).unwrap();
    assert_eq!(json["skips"], serde_json::json!([]));
    assert_eq!(json["demoted"][0]["job_id"], "ci.yml/test");
    assert_eq!(json["demoted"][0]["events"], 2);
    assert_eq!(
        json["demoted"][0]["since"],
        learning_support::rfc3339(T0 + 120)
    );

    // A demotion does not lapse: long after the window it still holds.
    let (status, _) = field.check(T0 + 400 * DAY);
    assert_eq!(status, 2);

    // Comparing the same batches again changes nothing.
    assert_eq!(field.compare(&second_batch, T0 + 200).len(), 1);
    assert_eq!(field.counts(T0 + 200).drift, 2);

    // Cleared: trusted again, the cached green is green again.
    let cleared = field.land(T0 + 240, &["skips", "clear", "test"]);
    cleared.assert_success();
    assert_eq!(
        cleared.stdout,
        "ci.yml/test: trusted locally again (drift demotion lifted)\n"
    );
    assert_eq!(field.demoted(T0 + 240), Vec::<String>::new());
    let (status, check) = field.check(T0 + 240);
    assert_eq!(status, 0, "{check}");
    assert_eq!(check["cached"], true);

    // The old events must not undo the clear: comparing the old batches
    // again, and one new event, leave the job trusted.
    assert_eq!(field.compare(&first_batch, T0 + 300).len(), 1);
    assert_eq!(field.compare(&second_batch, T0 + 300).len(), 1);
    assert_eq!(field.demoted(T0 + 300), Vec::<String>::new());
    field.round(T0 + 360, Failure);
    assert_eq!(
        field.counts(T0 + 360).drift,
        3,
        "the events stay in the report"
    );
    assert_eq!(field.demoted(T0 + 360), Vec::<String>::new());
    assert_eq!(field.check(T0 + 360).0, 0);

    // Two new events after the clear demote it again.
    field.round(T0 + 420, Failure);
    assert_eq!(field.demoted(T0 + 420), ["ci.yml/test"]);
    assert_eq!(field.check(T0 + 420).0, 2);
}

#[test]
fn events_outside_the_window_do_not_count() {
    let field = Field::new("");
    field.round(T0, Failure);
    // 31 days later the first event is out of the 30-day window.
    field.round(T0 + 31 * DAY, Failure);
    assert_eq!(field.counts(T0 + 31 * DAY).drift, 2);
    assert_eq!(field.demoted(T0 + 31 * DAY), Vec::<String>::new());
    // A third one, 29 days after the second: two within the window.
    field.round(T0 + 60 * DAY, Failure);
    assert_eq!(field.demoted(T0 + 60 * DAY), ["ci.yml/test"]);
}

#[test]
fn limit_and_window_are_settings() {
    let field = Field::new("[learning]\ndrift_limit = 1\n");
    field.round(T0, Failure);
    assert_eq!(field.demoted(T0), ["ci.yml/test"]);

    // A window of 0 days means every event counts, however old.
    let field = Field::new("[learning]\ndrift_window_days = 0\n");
    field.round(T0, Failure);
    field.round(T0 + 1000 * DAY, Failure);
    assert_eq!(field.demoted(T0 + 1000 * DAY), ["ci.yml/test"]);
}

#[test]
fn comparing_is_idempotent_and_follows_githubs_final_answer() {
    let field = Field::new("");
    let batch = field.batch(T0, green());
    let handoff = field.handoff(&batch, T0);

    // Nothing from GitHub yet, then a failure while lint is still running.
    assert_eq!(field.compare(&batch, T0), []);
    field.github(
        &handoff,
        T0 + 10,
        &[
            gh("lint", "CI", CheckStatus::Pending),
            gh("test", "CI", Failure),
        ],
    );
    let first = field.compare(&batch, T0 + 10);
    assert_eq!(first.len(), 1);
    assert!(first[0].new);
    let counts = field.counts(T0 + 10);
    assert_eq!(
        (counts.agree, counts.drift),
        (0, 1),
        "a pending check is no agreement"
    );

    // Following the same PR again and again: one event, the same one.
    for later in [20, 30, 40] {
        let again = field.compare(&batch, T0 + later);
        assert_eq!(again.len(), 1);
        assert!(!again[0].new);
        assert_eq!(again[0].id, first[0].id);
        assert_eq!(again[0].detected_at, T0 + 10);
    }
    assert_eq!(field.counts(T0 + 40).drift, 1);

    // The job is re-run on GitHub and passes: the event is taken back.
    field.github(
        &handoff,
        T0 + 50,
        &[gh("lint", "CI", Success), gh("test", "CI", Success)],
    );
    assert_eq!(field.compare(&batch, T0 + 50), []);
    let counts = field.counts(T0 + 50);
    assert_eq!((counts.agree, counts.drift), (2, 0));
    let conn = field.rig.ctx(T0 + 50).open_db().unwrap();
    assert_eq!(learning::drift_events(&conn, None).unwrap(), []);
}

#[test]
fn matrix_legs_are_one_event_and_unmatched_failures_are_kept_apart() {
    let field = Field::new("[learning]\ndrift_limit = 1\n");
    let batch = field.batch(T0, green());
    let handoff = field.handoff(&batch, T0);
    field.github(
        &handoff,
        T0,
        &[
            // Three legs of `test`, two of them red, one qualified.
            gh("test (ubuntu, 18)", "CI", Failure),
            gh("test (ubuntu, 20)", "CI", Success),
            gh("CI / test (macos, 20)", "", Failure),
            // GitHub knows jobs nobody ran locally.
            gh("deploy-preview", "Preview", Failure),
            gh("codeql", "", Failure),
            gh("docs", "Docs", Success),
            // Not final, or not held against the PR: no comparison.
            gh("lint", "CI", CheckStatus::Skipped),
            gh("lint (extra)", "CI", CheckStatus::Cancelled),
        ],
    );
    let events = field.compare(&batch, T0);
    let drift: Vec<&DriftEvent> = events
        .iter()
        .filter(|event| event.kind == DriftKind::Drift)
        .collect();
    assert_eq!(
        drift.len(),
        1,
        "one event per job, however many legs failed"
    );
    assert_eq!(drift[0].job_id.as_deref(), Some("ci.yml/test"));
    assert_eq!(drift[0].github_checks, 2);
    assert_eq!(drift[0].matched_by.as_deref(), Some("matrix-leg"));

    let mut unmatched: Vec<(&str, &str)> = events
        .iter()
        .filter(|event| event.kind == DriftKind::Unmatched)
        .map(|event| {
            assert_eq!(event.job_id, None);
            (event.github_workflow.as_str(), event.github_check.as_str())
        })
        .collect();
    unmatched.sort();
    assert_eq!(unmatched, [("", "codeql"), ("Preview", "deploy-preview")]);
    assert_eq!(events.len(), 3);

    let counts = field.counts(T0);
    assert_eq!(
        (counts.agree, counts.drift, counts.unmatched),
        (0, 1, 2),
        "a skipped lint is not an agreement"
    );
    // Unmatched failures demote nobody; the matched one does (limit 1).
    assert_eq!(field.demoted(T0), ["ci.yml/test"]);

    // Idempotent for the unmatched bucket too.
    let again = field.compare(&batch, T0 + 10);
    assert_eq!(again.len(), 3);
    assert!(again.iter().all(|event| !event.new));
    assert_eq!(field.counts(T0 + 10).unmatched, 2);
}

#[test]
fn an_ambiguous_check_name_is_never_guessed() {
    let field = Field::new("[learning]\ndrift_limit = 1\n");
    // Two local jobs called `build` in different workflows.
    let jobs = vec![
        JobResult {
            job_id: "ci.yml/build".to_string(),
            name: "CI / build".to_string(),
            ..local("x", Verdict::Green, None)
        },
        JobResult {
            job_id: "release.yml/build".to_string(),
            name: "Release / build".to_string(),
            ..local("x", Verdict::Green, None)
        },
    ];
    let batch = field.batch(T0, jobs);
    let handoff = field.handoff(&batch, T0);
    // Without a workflow name the failed check could be either.
    field.github(&handoff, T0, &[gh("build", "", Failure)]);
    let events = field.compare(&batch, T0);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, DriftKind::Unmatched);
    assert_eq!(events[0].matched_by.as_deref(), Some("ambiguous"));
    assert_eq!(field.demoted(T0), Vec::<String>::new());

    // With the workflow name it is clear, and the stored answer follows.
    field.github(&handoff, T0 + 10, &[gh("build", "Release", Failure)]);
    let events = field.compare(&batch, T0 + 10);
    let drift: Vec<_> = events
        .iter()
        .filter(|event| event.kind == DriftKind::Drift)
        .collect();
    assert_eq!(drift.len(), 1);
    assert_eq!(drift[0].job_id.as_deref(), Some("release.yml/build"));
    assert_eq!(field.demoted(T0 + 10), ["release.yml/build"]);
}

#[test]
fn jobs_that_were_not_green_locally_are_not_compared() {
    let field = Field::with(
        "unknown_joins_batch = true\n",
        "[learning]\ndrift_limit = 1\n",
    );
    let jobs = vec![
        local("lint", Verdict::Green, None),
        local(
            "test",
            Verdict::Unknown,
            Some("unsupported-runner: macos-latest cannot run locally"),
        ),
    ];
    // The member must carry the same unknown for the batch to tolerate it.
    field.rig.branch("agent/mac", "mac.txt");
    field.rig.checked("agent/mac", T0, jobs.clone());
    let script = Script::new(move |_| Answer::Jobs(jobs.clone()));
    let assembly = field.rig.go(T0, &script);
    assert!(assembly.is_ready(), "{:?}", assembly.status);
    let batch = assembly.batch.unwrap();
    let handoff = field.handoff(&batch, T0);
    field.github(
        &handoff,
        T0,
        &[gh("lint", "CI", Success), gh("test", "CI", Failure)],
    );
    // `test` did not run locally: its failure on GitHub is not drift, and
    // it is not "unmatched" either (the job is known).
    assert_eq!(field.compare(&batch, T0), []);
    let counts = field.counts(T0);
    assert_eq!((counts.agree, counts.drift, counts.unmatched), (1, 0, 0));
    assert_eq!(field.demoted(T0), Vec::<String>::new());
}

#[test]
fn only_the_batch_pr_at_the_batch_head_is_compared() {
    let field = Field::new("[learning]\ndrift_limit = 1\n");
    let batch = field.batch(T0, green());
    let id = batch.id.to_string();
    let failed = [gh("lint", "CI", Success), gh("test", "CI", Failure)];

    // A branch split from the batch is a regular PR of its own.
    let sha = field.rig.repo.sha("refs/heads/agent/b1");
    let mut split = NewHandoff::regular("origin", "agent/b1", &sha, "develop");
    split.batch_id = Some(id.clone());
    let split = field.with_pr(&split, T0);
    field.github(&split, T0, &failed);
    assert_eq!(field.compare(&batch, T0), []);

    // The batch branch at another commit than the one that was checked.
    let other = NewHandoff::batch("origin", &batch.branch, &sha, "develop", &id);
    let other = field.with_pr(&other, T0);
    field.github(&other, T0, &failed);
    assert_eq!(field.compare(&batch, T0), []);
    let counts = field.counts(T0);
    assert_eq!((counts.agree, counts.drift, counts.unmatched), (0, 0, 0));
    assert_eq!(field.demoted(T0), Vec::<String>::new());

    // A batch that does not exist is an error, not silence.
    let err = learning::compare_batch(&field.rig.ctx(T0), 9999).unwrap_err();
    assert!(err.to_string().contains("no batch 9999"), "{err}");
}

#[test]
fn record_github_result_stores_and_compares_in_one_call() {
    let field = Field::new("");
    let batch = field.batch(T0, green());
    let handoff = field.handoff(&batch, T0);
    let ctx = field.rig.ctx(T0 + 5);
    let runs = [gh("lint", "CI", Success), gh("test", "CI", Failure)];
    let events = learning::record_github_result(&ctx, handoff.id, &runs).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, DriftKind::Drift);
    let conn = ctx.open_db().unwrap();
    assert_eq!(handoff::checks_for(&conn, handoff.id).unwrap().len(), 2);
    // Again: stored once, compared once.
    let again = learning::record_github_result(&ctx, handoff.id, &runs).unwrap();
    assert_eq!(again.len(), 1);
    assert!(!again[0].new);
    assert_eq!(field.counts(T0 + 5).drift, 1);
}

#[test]
fn the_reverse_sample_finds_false_reds() {
    let red = || {
        vec![
            local("lint", Verdict::Green, None),
            local(
                "test",
                Verdict::Red,
                Some("step-failed: step \"Run tests\" failed"),
            ),
        ]
    };

    // Off by default.
    let off = Field::new("");
    off.rig.branch("agent/r", "r.txt");
    let entry = off.rig.checked("agent/r", T0, red());
    assert!(!learning::should_sample_red(&off.rig.ctx(T0), &entry));

    let field = Field::new("[learning]\nred_sample_rate = 1.0\n");
    let ctx = field.rig.ctx(T0);
    field.rig.branch("agent/r", "r.txt");
    let entry = field.rig.checked("agent/r", T0, red());
    assert!(learning::should_sample_red(&ctx, &entry));
    // A green entry is never a red sample.
    field.rig.branch("agent/g", "g.txt");
    let green_entry = field.rig.checked("agent/g", T0, green());
    assert!(!learning::should_sample_red(&ctx, &green_entry));

    // Sent the regular way; GitHub is green.
    let handoff = field.with_pr(
        &NewHandoff::regular("origin", "agent/r", &entry.commit, "develop"),
        T0,
    );
    learning::record_red_sample(&ctx, &entry, handoff.id).unwrap();
    learning::record_red_sample(&ctx, &entry, handoff.id).unwrap();
    let conn = ctx.open_db().unwrap();
    let counts = learning::red_sample_counts(&conn, None).unwrap();
    assert_eq!((counts.sampled, counts.undecided), (1, 1));

    // Not finished on GitHub: undecided, no event.
    field.github(&handoff, T0 + 10, &[gh("test", "CI", CheckStatus::Pending)]);
    assert_eq!(learning::compare_red_sample(&ctx, handoff.id).unwrap(), []);
    assert_eq!(
        learning::red_sample_counts(&conn, None).unwrap().undecided,
        1
    );

    field.github(
        &handoff,
        T0 + 20,
        &[gh("lint", "CI", Success), gh("test", "CI", Success)],
    );
    let events = learning::compare_red_sample(&field.rig.ctx(T0 + 20), handoff.id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, DriftKind::FalseRed);
    assert_eq!(events[0].job_id.as_deref(), Some("ci.yml/test"));
    assert_eq!(events[0].branch.as_deref(), Some("agent/r"));
    assert_eq!(events[0].commit.as_deref(), Some(entry.commit.as_str()));
    assert!(events[0].new);
    let again = learning::compare_red_sample(&field.rig.ctx(T0 + 30), handoff.id).unwrap();
    assert_eq!(again.len(), 1);
    assert!(!again[0].new);
    let counts = learning::red_sample_counts(&conn, None).unwrap();
    assert_eq!(
        (
            counts.sampled,
            counts.false_red,
            counts.agreed,
            counts.undecided
        ),
        (1, 1, 0, 0)
    );
    assert_eq!(field.counts(T0 + 30).false_red, 1);
    // A false red is reported; it demotes nobody.
    assert_eq!(field.demoted(T0 + 30), Vec::<String>::new());

    // GitHub red as well: agreement, no event.
    field.rig.branch("agent/r2", "r2.txt");
    let entry = field.rig.checked("agent/r2", T0 + 40, red());
    let handoff = field.with_pr(
        &NewHandoff::regular("origin", "agent/r2", &entry.commit, "develop"),
        T0 + 40,
    );
    let ctx = field.rig.ctx(T0 + 40);
    learning::record_red_sample(&ctx, &entry, handoff.id).unwrap();
    field.github(&handoff, T0 + 40, &[gh("test", "CI", Failure)]);
    assert_eq!(learning::compare_red_sample(&ctx, handoff.id).unwrap(), []);
    let counts = learning::red_sample_counts(&conn, None).unwrap();
    assert_eq!((counts.sampled, counts.false_red, counts.agreed), (2, 1, 1));

    // A handoff that is no sample is an error.
    assert!(learning::compare_red_sample(&ctx, 9999).is_err());
}

#[test]
fn sampling_is_deterministic_and_follows_the_rate() {
    let field = Field::new("[learning]\nred_sample_rate = 0.25\n");
    let ctx = field.rig.ctx(T0);
    field.rig.branch("agent/r", "r.txt");
    let entry = field.rig.checked(
        "agent/r",
        T0,
        vec![local("test", Verdict::Red, Some("step-failed: x"))],
    );
    let mut sampled = 0;
    for n in 0..400 {
        let mut other = entry.clone();
        other.commit = format!("{n:040x}");
        let answer = learning::should_sample_red(&ctx, &other);
        assert_eq!(answer, learning::should_sample_red(&ctx, &other), "stable");
        assert_eq!(
            answer,
            learning::should_sample_red(&field.rig.ctx(T0 + 99 * DAY), &other),
            "independent of the clock"
        );
        sampled += usize::from(answer);
    }
    assert!(
        (60..140).contains(&sampled),
        "{sampled} of 400 at a rate of 0.25"
    );
}
