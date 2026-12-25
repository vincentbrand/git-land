//! Every recorded `act` run under `tests/fixtures/act/` through the real
//! planner and classifier, compared with its `expected.json`: per-job
//! verdict, reason category, failed step, and the overall verdict.
//!
//! Each fixture is asserted twice: with preflight (the final verdict) and
//! from the output alone (`from_output` in `expected.json`, where the two
//! differ). Deliberate differences from the spike's reference classifier
//! are listed in [`OUTPUT_ONLY_DIFFERENCES`]; nothing is excluded.

mod engine_support;

use engine_support::{all_fixtures, code, overall, status_str, strict, without_preflight, Fixture};
use git_land::engine::classify::Outcome;
use serde_json::Value;

/// `(fixture, job, verdict, reason)` where this classifier, given only the
/// output and the job list, says something else than the reference did —
/// always the more cautious answer.
const OUTPUT_ONLY_DIFFERENCES: &[(&str, &str, &str, &str)] = &[
    // `--matrix version:18` ran one leg of three. The reference classifier
    // saw one success and said green; this one counts the legs the
    // workflow file promises (hazard 10).
    ("matrix-leg", "ci.yml:test", "unknown", "partial-matrix"),
];

fn find<'a>(outcomes: &'a [Outcome], key: &str) -> Option<&'a Outcome> {
    let key = key.replacen(':', "/", 1);
    outcomes.iter().find(|outcome| outcome.key == key)
}

fn check_job(
    problems: &mut Vec<String>,
    fixture: &str,
    mode: &str,
    key: &str,
    want: (&str, &str, Option<&str>),
    outcomes: &[Outcome],
) {
    let Some(got) = find(outcomes, key) else {
        problems.push(format!("{fixture} [{mode}] {key}: not in the result"));
        return;
    };
    let (verdict, reason, step) = want;
    if status_str(got.status) != verdict || reason != code(got) {
        problems.push(format!(
            "{fixture} [{mode}] {key}: got {} / {} ({}), want {verdict} / {reason}",
            status_str(got.status),
            code(got),
            got.reason.as_ref().map_or("", |r| r.text.as_str()),
        ));
    }
    if let Some(step) = step {
        if got.failed_step.as_deref() != Some(step) {
            problems.push(format!(
                "{fixture} [{mode}] {key}: failed step {:?}, want {step:?}",
                got.failed_step
            ));
        }
    }
}

fn check_fixture(fixture: &Fixture, problems: &mut Vec<String>) -> usize {
    let name = fixture.name.as_str();
    let expected = &fixture.expected;
    let plan = fixture.plan();
    let jobs = expected["jobs"].as_object().expect("jobs");
    let filtered = !expected["inputs"]["job_filter"].is_null();
    let run_reason = expected["run_reason"].as_str();
    let mut asserted = 0;

    // Nothing to run at all: the plan says why, without act.
    if plan.jobs.is_empty() {
        let why = plan.empty_reason.as_ref().map(|reason| reason.code);
        if !jobs.is_empty() || why != run_reason || expected["overall"] != "unknown" {
            problems.push(format!(
                "{name}: empty plan ({why:?}), expected {run_reason:?} with jobs {:?}",
                jobs.keys().collect::<Vec<_>>()
            ));
        }
        return 1;
    }

    let with_preflight = strict(&plan.jobs, &fixture.output(fixture.killed_by_engine()));
    let output_only = strict(&without_preflight(&plan.jobs), &fixture.output(false));

    let mut expected_keys = Vec::new();
    for (key, want) in jobs {
        let text = |value: &Value, field: &str| value[field].as_str().map(str::to_string);
        let verdict = text(want, "verdict").unwrap();
        let reason = text(want, "reason").unwrap();
        let step = text(want, "failed_step");

        // `-j` reached a job the event does not trigger. The engine never
        // uses `-j`; what matters is that such a job is not planned and
        // that its lines do not go unnoticed.
        if reason == "not-expected-for-event" {
            let job_id = key.split(':').nth(1).unwrap();
            let stranger = with_preflight.iter().any(|outcome| {
                outcome.key == format!("?/{job_id}") && code(outcome) == "unexpected-job"
            });
            if find(&with_preflight, key).is_some()
                || !stranger
                || overall(&with_preflight) != "unknown"
            {
                problems.push(format!(
                    "{name} {key}: a job outside the plan must show up as unexpected-job"
                ));
            }
            asserted += 1;
            continue;
        }
        expected_keys.push(key.replacen(':', "/", 1));

        // Final verdict: preflight and output together.
        let by_preflight = want["decided_by"] == "preflight";
        check_job(
            problems,
            name,
            "final",
            key,
            (
                &verdict,
                &reason,
                if by_preflight { None } else { step.as_deref() },
            ),
            &with_preflight,
        );

        // From the output alone.
        let from_output = &want["from_output"];
        let (out_verdict, out_reason, out_step) = if from_output.is_object() {
            (
                text(from_output, "verdict").unwrap(),
                text(from_output, "reason").unwrap(),
                text(from_output, "failed_step"),
            )
        } else {
            (verdict.clone(), reason.clone(), step.clone())
        };
        let want_output = match OUTPUT_ONLY_DIFFERENCES
            .iter()
            .find(|(f, k, _, _)| *f == name && k == key)
        {
            Some((_, _, verdict, reason)) => (*verdict, *reason, None),
            // A run-level reason of a killed run is the engine's knowledge,
            // not the output's; `from_output` says what the output shows.
            None => (
                out_verdict.as_str(),
                out_reason.as_str(),
                out_step.as_deref(),
            ),
        };
        check_job(problems, name, "output", key, want_output, &output_only);
        asserted += 1;
    }

    // Overall, over the jobs the recording was about.
    let relevant: Vec<&Outcome> = with_preflight
        .iter()
        .filter(|outcome| {
            !filtered || expected_keys.contains(&outcome.key) || outcome.key.starts_with("?/")
        })
        .collect();
    let got_overall = overall(relevant.iter().copied());
    if expected["overall"] != got_overall {
        problems.push(format!(
            "{name}: overall {got_overall}, want {}",
            expected["overall"]
        ));
    }
    // Without `-j` the result has exactly the expected jobs.
    if !filtered {
        let got_keys: Vec<&str> = with_preflight
            .iter()
            .map(|outcome| outcome.key.as_str())
            .collect();
        let mut want_keys: Vec<&str> = expected_keys.iter().map(String::as_str).collect();
        let mut sorted = got_keys.clone();
        sorted.sort_unstable();
        want_keys.sort_unstable();
        if sorted != want_keys {
            problems.push(format!("{name}: jobs {got_keys:?}, want {want_keys:?}"));
        }
    }
    asserted.max(1)
}

#[test]
fn every_run_fixture_classifies_as_expected() {
    let fixtures = all_fixtures();
    let mut problems = Vec::new();
    let (mut runs, mut others, mut jobs) = (0, 0, 0);
    for fixture in &fixtures {
        if !fixture.is_run() {
            others += 1;
            continue;
        }
        runs += 1;
        jobs += check_fixture(fixture, &mut problems);
    }
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
    // 95 recorded scenarios: 82 runs, 13 that are not runs (--list,
    // --validate, --graph, --version) and have nothing to classify.
    assert_eq!((fixtures.len(), runs, others), (95, 82, 13));
    assert_eq!(jobs, 140, "job expectations asserted");
}

#[test]
fn non_run_fixtures_are_never_green() {
    // Fed to the classifier anyway (a table, nothing, a version string):
    // whatever the workflow files plan stays unknown.
    for fixture in all_fixtures().iter().filter(|fixture| !fixture.is_run()) {
        let plan = fixture.plan();
        let jobs = if plan.jobs.is_empty() {
            engine_support::plan_one(
                "on: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n",
                &engine_support::settings(),
            )
        } else {
            without_preflight(&plan.jobs)
        };
        for outcome in strict(&jobs, &fixture.output(false)) {
            assert_ne!(
                status_str(outcome.status),
                "green",
                "{} {}",
                fixture.name,
                outcome.key
            );
        }
    }
}
