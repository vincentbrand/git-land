//! "Unknown is the default", as properties: whatever is done to `act`'s
//! output, a job is green only when the complete success evidence for it
//! is there. Plus one named regression test per false-green hazard of
//! `notes/act-findings.md` ("Every way a job could be read as green by
//! mistake").
//!
//! The checks run on the output alone (preflight switched off), which is
//! the harshest setting: nothing but the classifier stands between the
//! mutated output and a green.

mod engine_support;

use engine_support::{
    all_fixtures, code, overall, plan_one, plan_texts, settings, status_str, strict,
    without_preflight, Fixture,
};
use git_land::config::IfSkipped;
use git_land::engine::classify::{classify, Outcome, RunOutput, Status};
use git_land::engine::plan::PlannedJob;
use serde_json::Value;

const ONE_JOB: &str = "name: Spike CI\non: [pull_request]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";

fn out<'a>(stdout: &'a str, stderr: &'a str, exit_code: i32) -> RunOutput<'a> {
    RunOutput {
        stdout,
        stderr,
        exit_code: Some(exit_code),
        timed_out: false,
    }
}

fn greens(outcomes: &[Outcome]) -> Vec<&str> {
    outcomes
        .iter()
        .filter(|outcome| outcome.status == Status::Green)
        .map(|outcome| outcome.key.as_str())
        .collect()
}

fn assert_none_green(what: &str, jobs: &[PlannedJob], output: &RunOutput) {
    let outcomes = strict(jobs, output);
    assert!(
        greens(&outcomes).is_empty(),
        "{what}: green {:?}",
        greens(&outcomes)
    );
    assert_ne!(overall(&outcomes), "green", "{what}");
    assert!(
        outcomes.iter().all(|outcome| outcome.reason.is_some()),
        "{what}: an unknown without a reason"
    );
}

/// A small deterministic generator; the tests must not depend on luck.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit.max(1) as u64) as usize
    }
}

/// The success lines of `job` in `stdout`: (line index, line).
fn success_lines<'a>(job: &PlannedJob, stdout: &'a str) -> Vec<(usize, &'a str)> {
    stdout
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            value["jobResult"] == "success"
                && job.leaves.iter().any(|leaf| {
                    leaf.matches(
                        value["job"].as_str().unwrap_or(""),
                        value["jobID"].as_str().unwrap_or(""),
                    )
                })
        })
        .collect()
}

/// Run fixtures with their output-only plan and full classification.
fn run_fixtures() -> Vec<(Fixture, Vec<PlannedJob>, Vec<Outcome>)> {
    all_fixtures()
        .into_iter()
        .filter(Fixture::is_run)
        .filter_map(|fixture| {
            let jobs = without_preflight(&fixture.plan().jobs);
            if jobs.is_empty() {
                return None;
            }
            let full = strict(&jobs, &fixture.output(false));
            Some((fixture, jobs, full))
        })
        .collect()
}

fn was_green(full: &[Outcome], key: &str) -> bool {
    full.iter()
        .any(|outcome| outcome.key == key && outcome.status == Status::Green)
}

#[test]
fn random_garbage_is_never_green() {
    let jobs = plan_one(ONE_JOB, &settings());
    let pass = Fixture::load("pass");
    let real_lines: Vec<&str> = pass.stdout.lines().collect();
    let pieces = [
        "🏁  Job succeeded",
        "\"jobResult\":\"success\"",
        "{\"jobResult\":\"success\"}",
        "{\"job\":\"Spike CI/build\",\"jobResult\":\"success\"}",
        "{\"jobID\":\"build\",\"jobResult\":\"success\"}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":true,\"dryrun\":false}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":\"SUCCESS\",\"dryrun\":false,\"matrix\":{}}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":\"success\",\"dryrun\":true,\"matrix\":{}}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":\"success\",\"matrix\":{}}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":\"success\",\"dryrun\":false,\"level\":\"debug\",\"matrix\":{}}",
        "{\"job\":\"Spike CI/build\",\"jobID\":\"build\",\"jobResult\":\"success\",\"dryrun\":false,\"matrix\":{\"v\":1}}",
        "{\"job\":\"Other/build\",\"jobID\":\"build\",\"jobResult\":\"success\",\"dryrun\":false,\"matrix\":{}}",
        "[\"jobResult\",\"success\"]",
        "null",
        "42",
        "success",
        "ok",
        "PASS",
        "All checks passed ✅",
        "level=info msg=done",
        "{",
        "}{",
        "\u{0}\u{1}\u{fffd}",
    ];
    let mut random = Lcg(7);
    for round in 0..3000 {
        let mut stdout = String::new();
        for _ in 0..random.below(8) {
            match random.below(4) {
                0 => stdout.push_str(pieces[random.below(pieces.len())]),
                1 => {
                    // A real line, cut somewhere.
                    let line = real_lines[random.below(real_lines.len())];
                    let mut cut = random.below(line.len());
                    while !line.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    stdout.push_str(&line[..cut]);
                }
                2 => {
                    // A real line that is not a result.
                    let line = real_lines[random.below(real_lines.len())];
                    if !line.contains("jobResult") {
                        stdout.push_str(line);
                    }
                }
                _ => (0..random.below(40))
                    .for_each(|_| stdout.push(char::from(32 + random.below(95) as u8))),
            }
            stdout.push('\n');
        }
        for exit in [0, 1, 2, 137] {
            assert_none_green(
                &format!("round {round}, exit {exit}: {stdout:?}"),
                &jobs,
                &out(&stdout, "", exit),
            );
        }
    }
}

#[test]
fn truncation_at_every_line_never_invents_green() {
    let mut cuts = 0;
    for (fixture, jobs, full) in run_fixtures() {
        let lines: Vec<&str> = fixture.stdout.lines().collect();
        for keep in 0..lines.len() {
            let truncated = lines[..keep].join("\n");
            for exit in [fixture.exit_code, 0] {
                let outcomes = strict(&jobs, &out(&truncated, &fixture.stderr, exit));
                for job in &jobs {
                    if !was_green(&outcomes, &job.key) {
                        continue;
                    }
                    // Green after the cut: only when it was green in full
                    // and every one of its success lines survived.
                    let all = success_lines(job, &fixture.stdout);
                    let kept = all.iter().filter(|(index, _)| *index < keep).count();
                    assert!(
                        was_green(&full, &job.key) && kept == all.len() && kept > 0,
                        "{} cut at line {keep} (exit {exit}): {} is green with {kept} of {} success lines",
                        fixture.name,
                        job.key,
                        all.len()
                    );
                }
                cuts += 1;
            }
        }
        // Nothing at all, exit 0: what `act -j <skipped job>` prints.
        assert_none_green(&format!("{} emptied", fixture.name), &jobs, &out("", "", 0));
        assert_none_green(
            &format!("{} emptied, exit 1", fixture.name),
            &jobs,
            &out("", &fixture.stderr, 1),
        );
    }
    assert!(cuts > 4000, "only {cuts} truncations tried");
}

#[test]
fn a_line_cut_in_the_middle_is_never_green() {
    for (fixture, jobs, _) in run_fixtures() {
        let Some(at) = fixture.stdout.rfind("\"jobResult\":\"success\"") else {
            continue;
        };
        // The last success line loses its tail: not a JSON object any more.
        for cut in [at + 10, at + 22, fixture.stdout.len().saturating_sub(3)] {
            let cut = (cut..fixture.stdout.len())
                .find(|index| fixture.stdout.is_char_boundary(*index))
                .unwrap_or(fixture.stdout.len());
            let line_end = fixture.stdout[at..]
                .find('\n')
                .map_or(fixture.stdout.len(), |offset| at + offset);
            if cut >= line_end {
                continue;
            }
            assert_none_green(
                &format!("{} cut inside its last success line", fixture.name),
                &jobs,
                &out(&fixture.stdout[..cut], &fixture.stderr, 0),
            );
        }
    }
}

#[test]
fn dropped_duplicated_and_reordered_lines_never_invent_green() {
    let mut random = Lcg(11);
    let mut mutations = 0;
    for (fixture, jobs, full) in run_fixtures() {
        let lines: Vec<&str> = fixture.stdout.lines().collect();
        let check = |what: &str, mutated: &[&str], touched: Option<usize>, exit: i32| {
            let text = mutated.join("\n");
            let outcomes = strict(&jobs, &out(&text, &fixture.stderr, exit));
            for job in &jobs {
                if !was_green(&outcomes, &job.key) {
                    continue;
                }
                assert!(
                    was_green(&full, &job.key),
                    "{} {what}: {} became green",
                    fixture.name,
                    job.key
                );
                // The touched line was not part of this job's evidence.
                if let Some(touched) = touched {
                    assert!(
                        !success_lines(job, &fixture.stdout)
                            .iter()
                            .any(|(index, _)| *index == touched),
                        "{} {what}: {} is green although its success line was touched",
                        fixture.name,
                        job.key
                    );
                }
            }
        };
        for index in 0..lines.len() {
            let mut dropped = lines.clone();
            dropped.remove(index);
            let mut doubled = lines.clone();
            doubled.insert(index, lines[index]);
            for exit in [fixture.exit_code, 0] {
                check(
                    &format!("without line {index}"),
                    &dropped,
                    Some(index),
                    exit,
                );
                check(
                    &format!("with line {index} twice"),
                    &doubled,
                    Some(index),
                    exit,
                );
            }
            mutations += 2;
        }
        // Reversed: every result comes before the job's other lines.
        let mut reversed = lines.clone();
        reversed.reverse();
        if lines.len() > 1 {
            let text = reversed.join("\n");
            for exit in [fixture.exit_code, 0] {
                let outcomes = strict(&jobs, &out(&text, &fixture.stderr, exit));
                let multi: Vec<&str> = greens(&outcomes)
                    .into_iter()
                    .filter(|key| {
                        let job = jobs.iter().find(|job| job.key == *key).unwrap();
                        // A job that printed nothing but its result has nothing to reorder.
                        lines
                            .iter()
                            .filter(|line| line.contains(&format!("\"jobID\":\"{}\"", job.id)))
                            .count()
                            > 1
                    })
                    .collect();
                assert!(
                    multi.is_empty(),
                    "{} reversed: green {multi:?}",
                    fixture.name
                );
            }
        }
        // Shuffled: never more green than the real output.
        for _ in 0..20 {
            let mut shuffled = lines.clone();
            for index in (1..shuffled.len()).rev() {
                shuffled.swap(index, random.below(index + 1));
            }
            check("shuffled", &shuffled, None, fixture.exit_code);
            check("shuffled", &shuffled, None, 0);
            mutations += 1;
        }
    }
    assert!(mutations > 5000, "only {mutations} mutations tried");
}

#[test]
fn a_success_line_swapped_between_jobs_is_not_credited() {
    // Every success line of every fixture, re-labelled as another job of
    // the same run: nobody may turn green by a line that is not theirs.
    for (fixture, jobs, full) in run_fixtures() {
        for job in &jobs {
            if was_green(&full, &job.key) || job.reusable {
                continue;
            }
            let donor = jobs.iter().find(|other| {
                was_green(&full, &other.key) && !other.reusable && other.id != job.id
            });
            let Some(donor) = donor else { continue };
            // The donor's lines, with the donor's jobID but appended after
            // the victim's own (non-green) lines.
            let extra: Vec<&str> = success_lines(donor, &fixture.stdout)
                .iter()
                .map(|(_, line)| *line)
                .collect();
            let text = format!("{}\n{}", fixture.stdout.trim_end(), extra.join("\n"));
            let outcomes = strict(&jobs, &out(&text, &fixture.stderr, fixture.exit_code));
            assert!(
                !was_green(&outcomes, &job.key),
                "{}: {} green by {}'s line",
                fixture.name,
                job.key,
                donor.key
            );
            assert!(
                !was_green(&outcomes, &donor.key),
                "{}: {} green with two results",
                fixture.name,
                donor.key
            );
        }
    }
}

#[test]
fn dry_run_output_is_never_green() {
    let dry = Fixture::load("dryrun-mixed");
    assert!(dry.stdout.contains("\"jobResult\":\"success\""));
    assert_none_green(
        "dryrun-mixed",
        &without_preflight(&dry.plan().jobs),
        &dry.output(false),
    );

    let pass = Fixture::load("pass");
    let jobs = without_preflight(&pass.plan().jobs);
    assert_eq!(
        greens(&strict(&jobs, &pass.output(false))),
        ["ci.yml/build"],
        "the unchanged recording is green"
    );
    // Every line a dry-run line.
    let all = pass.stdout.replace("\"dryrun\":false", "\"dryrun\":true");
    assert_none_green("pass as a dry run", &jobs, &out(&all, &pass.stderr, 0));
    // Only the result line, only one other line, or the field missing.
    let lines: Vec<&str> = pass.stdout.lines().collect();
    for index in 0..lines.len() {
        for replacement in [
            "\"dryrun\":true",
            "\"dryrun\":\"false\"",
            "\"dryrun\":null",
            "\"dry\":false",
        ] {
            let mut changed: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            changed[index] = changed[index].replace("\"dryrun\":false", replacement);
            let outcomes = strict(&jobs, &out(&changed.join("\n"), &pass.stderr, 0));
            let result_line = lines[index].contains("jobResult");
            if replacement == "\"dryrun\":true" || result_line {
                assert!(
                    greens(&outcomes).is_empty(),
                    "line {index} with {replacement}: still green"
                );
            }
        }
    }
}

#[test]
fn unknown_result_values_are_never_green() {
    let pass = Fixture::load("pass");
    let jobs = without_preflight(&pass.plan().jobs);
    for value in [
        "\"Success\"",
        "\"succeeded\"",
        "\"ok\"",
        "\"\"",
        "true",
        "1",
        "null",
        "[\"success\"]",
        "{\"is\":\"success\"}",
        "\"cancelled\"",
        "\"neutral\"",
    ] {
        let changed = pass.stdout.replace(
            "\"jobResult\":\"success\"",
            &format!("\"jobResult\":{value}"),
        );
        assert_ne!(changed, pass.stdout);
        let outcomes = strict(&jobs, &out(&changed, &pass.stderr, 0));
        assert!(greens(&outcomes).is_empty(), "jobResult {value}");
        assert_eq!(
            code(&outcomes[0]),
            "unrecognised-output",
            "jobResult {value}"
        );
    }
}

#[test]
fn a_success_for_a_job_outside_the_plan_makes_nothing_green() {
    let pass = Fixture::load("pass");
    // The plan knows `lint` of another workflow; act printed `Spike CI/build`.
    let jobs = plan_one(
        "name: Other\non: [pull_request]\njobs:\n  lint:\n    runs-on: ubuntu-latest\n",
        &settings(),
    );
    let outcomes = strict(&jobs, &pass.output(false));
    assert_eq!(outcomes.len(), 2);
    assert_eq!(
        (status_str(outcomes[0].status), code(&outcomes[0])),
        ("unknown", "no-result")
    );
    assert_eq!(
        (outcomes[1].key.as_str(), code(&outcomes[1])),
        ("?/build", "unexpected-job")
    );
    assert_eq!(overall(&outcomes), "unknown");

    // Even when the planned job is green, a stranger keeps the check from
    // being green: the plan is wrong, so a failure could be missing too.
    let two = plan_one(ONE_JOB, &settings());
    let stranger = pass
        .stdout
        .replace("Spike CI/build", "Spike CI/deploy")
        .replace("\"jobID\":\"build\"", "\"jobID\":\"deploy\"");
    let both = format!("{}{}", pass.stdout, stranger);
    let outcomes = strict(&two, &out(&both, "", 0));
    assert_eq!(greens(&outcomes), ["ci.yml/build"]);
    assert_eq!(overall(&outcomes), "unknown");
}

#[test]
fn success_for_only_some_matrix_legs_is_never_green() {
    let matrix = Fixture::load("matrix-pass");
    let jobs = without_preflight(&matrix.plan().jobs);
    assert_eq!(
        greens(&strict(&jobs, &matrix.output(false))),
        ["ci.yml/test"]
    );
    let legs: Vec<String> = {
        let mut seen = Vec::new();
        for line in matrix.stdout.lines() {
            let value: Value = serde_json::from_str(line).unwrap();
            let leg = value["matrix"].to_string();
            if !seen.contains(&leg) {
                seen.push(leg);
            }
        }
        seen
    };
    assert!(legs.len() >= 3);
    for missing in &legs {
        // One leg gone entirely, and one leg present without its result.
        let without: String = matrix
            .stdout
            .lines()
            .filter(|line| {
                &serde_json::from_str::<Value>(line).unwrap()["matrix"].to_string() != missing
            })
            .map(|line| format!("{line}\n"))
            .collect();
        let outcomes = strict(&jobs, &out(&without, &matrix.stderr, 0));
        assert_eq!(
            (status_str(outcomes[0].status), code(&outcomes[0])),
            ("unknown", "partial-matrix"),
            "without leg {missing}"
        );
        let unfinished: String = matrix
            .stdout
            .lines()
            .filter(|line| {
                let value: Value = serde_json::from_str(line).unwrap();
                !(&value["matrix"].to_string() == missing && value.get("jobResult").is_some())
            })
            .map(|line| format!("{line}\n"))
            .collect();
        let outcomes = strict(&jobs, &out(&unfinished, &matrix.stderr, 0));
        assert_eq!(
            (status_str(outcomes[0].status), code(&outcomes[0])),
            ("unknown", "no-result"),
            "leg {missing} unfinished"
        );
    }
}

#[test]
fn a_killed_run_is_never_red_and_green_only_with_complete_evidence() {
    for (fixture, jobs, full) in run_fixtures() {
        let killed = RunOutput {
            timed_out: true,
            exit_code: None,
            ..fixture.output(true)
        };
        let outcomes = classify(&jobs, &killed, IfSkipped::Unknown);
        for (outcome, job) in outcomes.iter().zip(&jobs) {
            assert_ne!(
                outcome.status,
                Status::Red,
                "{} {}: red from a killed run",
                fixture.name,
                outcome.key
            );
            match outcome.status {
                Status::Green => {
                    assert!(
                        was_green(&full, &outcome.key),
                        "{} {}",
                        fixture.name,
                        outcome.key
                    );
                    assert!(job
                        .leaves
                        .iter()
                        .all(|leaf| leaf.legs != git_land::engine::plan::Legs::Unknown));
                }
                _ => assert_eq!(code(outcome), "timeout", "{} {}", fixture.name, outcome.key),
            }
        }
    }
    // A matrix whose size the file does not tell: legs that did not start
    // before the kill would be missing without a trace.
    let dynamic = "name: Spike CI\non: [pull_request]\njobs:\n  test:\n    name: Test (${{ matrix.version }})\n    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        version: ${{ fromJSON(needs.x.outputs.v) }}\n";
    let matrix = Fixture::load("matrix-pass");
    let jobs = without_preflight(&plan_one(dynamic, &settings()));
    assert_eq!(
        greens(&strict(&jobs, &matrix.output(false))),
        ["ci.yml/test"],
        "a normal exit is trusted"
    );
    let killed = RunOutput {
        timed_out: true,
        ..matrix.output(true)
    };
    let outcomes = classify(&jobs, &killed, IfSkipped::Unknown);
    assert_eq!(
        (status_str(outcomes[0].status), code(&outcomes[0])),
        ("unknown", "timeout")
    );
}

#[test]
fn exit_status_and_result_lines_must_agree() {
    let pass = Fixture::load("pass");
    let jobs = without_preflight(&pass.plan().jobs);
    // Success printed, but act exited 1: something failed that is not shown.
    let outcomes = strict(&jobs, &out(&pass.stdout, &pass.stderr, 1));
    assert_eq!(
        (status_str(outcomes[0].status), code(&outcomes[0])),
        ("unknown", "exit-code-mismatch")
    );
    // act ended by a signal the engine did not send (R7).
    let crashed = RunOutput {
        exit_code: None,
        ..pass.output(false)
    };
    let outcomes = strict(&jobs, &crashed);
    assert_eq!(
        (status_str(outcomes[0].status), code(&outcomes[0])),
        ("unknown", "act-crashed")
    );
    // A failure printed, but exit 0: no red from a story that does not add up.
    let fails = Fixture::load("test-fails");
    let jobs = without_preflight(&fails.plan().jobs);
    assert_eq!(
        status_str(strict(&jobs, &fails.output(false))[0].status),
        "red"
    );
    let outcomes = strict(&jobs, &out(&fails.stdout, "", 0));
    assert_eq!(
        (status_str(outcomes[0].status), code(&outcomes[0])),
        ("unknown", "exit-code-mismatch")
    );
}

/// Seen on a real repository: every job succeeded, then Docker took more
/// than a minute to answer act's cleanup and act exited 1.
#[test]
fn a_failed_cleanup_does_not_take_a_proven_success_away() {
    const CLEANUP: &str = "Error: Error occurred running finally: Error occurred running finally: Get \"http://%2Fvar%2Frun%2Fdocker.sock/v1.54/volumes\": context deadline exceeded (original error: <nil>) (original error: <nil>)\n";
    let pass = Fixture::load("pass");
    let jobs = without_preflight(&pass.plan().jobs);
    let judge = |jobs: &[PlannedJob], stdout: &str, stderr: &str| {
        let outcomes = strict(jobs, &out(stdout, stderr, 1));
        (
            status_str(outcomes[0].status),
            code(&outcomes[0]).to_string(),
        )
    };
    let outcomes = strict(&jobs, &out(&pass.stdout, CLEANUP, 1));
    assert_eq!(greens(&outcomes).len(), jobs.len());

    // Anything that is not exactly that stays unknown.
    let mismatch = ("unknown", "exit-code-mismatch".to_string());
    let original = CLEANUP.replacen("<nil>", "exit status 3", 1);
    assert_eq!(judge(&jobs, &pass.stdout, &original), mismatch);
    let two = format!("{CLEANUP}Error: something else\n");
    assert_eq!(judge(&jobs, &pass.stdout, &two), mismatch);
    // Another act run on the same volumes: the wrong files may have been
    // tested. This is what the recorded collision printed.
    let collision = Fixture::load("collide-first").stderr;
    assert!(collision.contains("(original error: <nil>)"));
    assert_ne!(judge(&jobs, &pass.stdout, &collision).0, "green");
    let trailing = CLEANUP.replace("<nil>)\n", "<nil>) and more\n");
    assert_eq!(judge(&jobs, &pass.stdout, &trailing), mismatch);
    // A `post:` step that failed is not a cleanup.
    let post = pass.stdout.replacen(
        "\"stepResult\":\"success\"",
        "\"stage\":\"Post\",\"stepResult\":\"failure\"",
        1,
    );
    assert_ne!(post, pass.stdout);
    assert_ne!(judge(&jobs, &post, CLEANUP).0, "green");
    let bare = "Error: Error occurred running finally: gone\n";
    assert_eq!(judge(&jobs, &pass.stdout, bare), mismatch);
    // A job cannot fake it: only act's own stderr is read.
    let printed = format!(
        "{}{}\n",
        pass.stdout,
        serde_json::json!({"job": "Spike CI/build", "jobID": "build", "level": "debug",
            "matrix": {}, "raw_output": true, "msg": CLEANUP})
    );
    assert_eq!(judge(&jobs, &printed, ""), mismatch);
    // No proof of success, no green: the last line of the job is missing.
    let cut: String = pass
        .stdout
        .lines()
        .filter(|line| !line.contains("jobResult"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(judge(&jobs, &cut, CLEANUP).0, "green");
    // A red job stays red.
    let fails = Fixture::load("test-fails");
    let jobs = without_preflight(&fails.plan().jobs);
    assert_eq!(judge(&jobs, &fails.stdout, CLEANUP).0, "red");
}

#[test]
fn stderr_errors_make_the_whole_run_unknown() {
    let pass = Fixture::load("pass");
    let jobs = without_preflight(&pass.plan().jobs);
    for (stderr, exit, expected) in [
        ("{\"level\":\"fatal\",\"msg\":\"EOF\"}\n", 1, "act-fatal"),
        ("{\"level\":\"fatal\",\"msg\":\"listen tcp 1.2.3.4:34567: bind: address already in use\"}\n", 1, "act-fatal"),
        ("level=fatal msg=\"boom\"\n", 1, "act-fatal"),
        ("Error: workflow is not valid. 'ci.yml': yaml: line 4\n", 1, "workflow-invalid"),
        ("Error: Could not find any stages to run. View the valid jobs with `act --list`.\n", 1, "no-jobs-for-event"),
        // Even with exit 0 and a success line on stdout.
        ("{\"level\":\"fatal\",\"msg\":\"late\"}\n", 0, "act-fatal"),
    ] {
        let outcomes = strict(&jobs, &out(&pass.stdout, stderr, exit));
        assert_eq!((status_str(outcomes[0].status), code(&outcomes[0])), ("unknown", expected), "{stderr}");
    }
    // act could not start and said why in plain text.
    let outcomes = strict(&jobs, &out("", "Error: unknown flag: --frobnicate\n", 1));
    assert_eq!(code(&outcomes[0]), "act-fatal");
    assert!(outcomes[0]
        .reason
        .as_ref()
        .unwrap()
        .text
        .contains("unknown flag"));
    // The line act prints for an ordinary failed job is not such an error.
    let fails = Fixture::load("test-fails");
    assert!(fails.stderr.contains("Error: Job 'test' failed"));
    assert_eq!(
        status_str(strict(&without_preflight(&fails.plan().jobs), &fails.output(false))[0].status),
        "red"
    );
}

// ---- one test per false-green hazard of the findings note ----------------

fn final_outcomes(name: &str) -> Vec<Outcome> {
    let fixture = Fixture::load(name);
    strict(
        &fixture.plan().jobs,
        &fixture.output(fixture.killed_by_engine()),
    )
}

fn output_only(name: &str) -> Vec<Outcome> {
    let fixture = Fixture::load(name);
    strict(
        &without_preflight(&fixture.plan().jobs),
        &fixture.output(false),
    )
}

fn of(outcomes: &[Outcome], key: &str) -> (&'static str, &'static str) {
    let outcome = outcomes
        .iter()
        .find(|outcome| outcome.key == key)
        .unwrap_or_else(|| panic!("no job {key}"));
    (status_str(outcome.status), code(outcome))
}

#[test]
fn hazard_01_exit_code_zero_is_not_green() {
    for name in [
        "runs-on-macos",
        "runs-on-windows",
        "needs-skipped",
        "mixed-j-skipped",
        "dryrun-mixed",
        "if-skipped",
    ] {
        let fixture = Fixture::load(name);
        assert_eq!(fixture.exit_code, 0, "{name} is an exit-0 recording");
        let outcomes = output_only(name);
        assert_ne!(overall(&outcomes), "green", "{name}");
    }
    assert_eq!(
        of(&output_only("runs-on-macos"), "ci.yml/mac"),
        ("unknown", "unsupported-runner")
    );
    assert!(greens(&output_only("needs-skipped")).is_empty());
    assert!(greens(&output_only("mixed-j-skipped")).is_empty());
}

#[test]
fn hazard_02_no_failure_line_is_not_success() {
    // Skipped and never-started jobs print nothing at all.
    let outcomes = output_only("if-skipped");
    assert_eq!(
        of(&outcomes, "ci.yml/always-false"),
        ("unknown", "skipped-by-condition")
    );
    assert_eq!(
        of(&outcomes, "ci.yml/push-only"),
        ("unknown", "skipped-by-condition")
    );
    let outcomes = output_only("needs-upstream-fails");
    assert_eq!(of(&outcomes, "ci.yml/b"), ("unknown", "upstream-not-green"));
    assert_eq!(of(&outcomes, "ci.yml/c"), ("unknown", "upstream-not-green"));
    // A job without `if:` and without upstream that simply is not there.
    let pass = Fixture::load("pass");
    let two = plan_one(
        &format!("{ONE_JOB}  other:\n    runs-on: ubuntu-latest\n"),
        &settings(),
    );
    let outcomes = strict(&two, &pass.output(false));
    assert_eq!(of(&outcomes, "ci.yml/build"), ("green", "passed"));
    assert_eq!(of(&outcomes, "ci.yml/other"), ("unknown", "no-result"));
    assert_eq!(overall(&outcomes), "unknown");
}

#[test]
fn hazard_03_dry_run_success_lines_do_not_count() {
    let outcomes = output_only("dryrun-mixed");
    assert!(outcomes
        .iter()
        .all(|outcome| (status_str(outcome.status), code(outcome)) == ("unknown", "dry-run")));
}

#[test]
fn hazard_04_tolerated_missing_secret_and_unchecked_oidc() {
    // The output alone says green; preflight must not let that through.
    assert_eq!(
        of(&output_only("secret-missing-silent"), "ci.yml/notify"),
        ("green", "passed")
    );
    assert_eq!(
        of(&final_outcomes("secret-missing-silent"), "ci.yml/notify"),
        ("unknown", "missing-secret")
    );
    assert_eq!(
        of(&output_only("oidc"), "ci.yml/oidc-silent"),
        ("green", "passed")
    );
    assert_eq!(
        of(&final_outcomes("oidc"), "ci.yml/oidc-silent"),
        ("unknown", "oidc")
    );
    // And the false red of the same kind.
    assert_eq!(
        of(&output_only("secret-missing-fails"), "ci.yml/deploy"),
        ("red", "step-failed")
    );
    assert_eq!(
        of(&final_outcomes("secret-missing-fails"), "ci.yml/deploy"),
        ("unknown", "missing-secret")
    );
    assert_eq!(
        of(&final_outcomes("oidc"), "ci.yml/oidc-required"),
        ("unknown", "oidc")
    );
}

#[test]
fn hazard_05_unlisted_ubuntu_label_on_a_substitute_image() {
    assert_eq!(
        of(&output_only("runs-on-unmapped"), "ci.yml/other-ubuntu"),
        ("green", "passed")
    );
    assert_eq!(
        of(&final_outcomes("runs-on-unmapped"), "ci.yml/other-ubuntu"),
        ("unknown", "unsupported-runner")
    );
}

#[test]
fn hazard_06_same_job_id_in_two_workflows() {
    let outcomes = output_only("multi-workflow");
    assert_eq!(of(&outcomes, "ci.yml/build"), ("green", "passed"));
    assert_eq!(of(&outcomes, "lint.yml/build"), ("red", "step-failed"));
    // Only one of the two ran and passed: the other gets no credit.
    let pass = Fixture::load("pass");
    let files = [
        ("a.yml".to_string(), ONE_JOB.to_string()),
        ("b.yml".to_string(), ONE_JOB.replace("Spike CI", "Other CI")),
    ];
    let jobs = plan_texts(&files, &settings()).jobs;
    let outcomes = strict(&jobs, &pass.output(false));
    assert_eq!(of(&outcomes, "a.yml/build"), ("green", "passed"));
    assert_eq!(of(&outcomes, "b.yml/build"), ("unknown", "no-result"));
    // Same workflow name too: nobody can tell them apart.
    let outcomes = final_outcomes("same-workflow-name-two-files");
    assert!(
        outcomes
            .iter()
            .all(|outcome| (status_str(outcome.status), code(outcome))
                == ("unknown", "ambiguous-job"))
    );
    let outcomes = output_only("same-workflow-name-two-files");
    assert!(greens(&outcomes).is_empty());
}

#[test]
fn hazard_07_matrix_with_a_leg_skipped_for_its_runner() {
    assert_eq!(
        of(&output_only("runs-on-unmapped"), "ci.yml/expr"),
        ("unknown", "unsupported-runner")
    );
    assert_eq!(
        of(&final_outcomes("runs-on-unmapped"), "ci.yml/expr"),
        ("unknown", "unsupported-runner")
    );
}

#[test]
fn hazard_08_reusable_caller_with_an_inner_job_that_did_not_run() {
    // reusable-fails: `inner` failed, `inner-mac` was skipped.
    let outcomes = output_only("reusable-fails");
    assert_eq!(of(&outcomes, "caller.yml/call"), ("red", "step-failed"));
    // Without the failing job's lines only the skipped one is left.
    let fixture = Fixture::load("reusable-fails");
    let jobs = without_preflight(&fixture.plan().jobs);
    let only_mac: String = fixture
        .stdout
        .lines()
        .filter(|line| line.contains("inner-mac"))
        .map(|line| format!("{line}\n"))
        .collect();
    let outcomes = strict(&jobs, &out(&only_mac, "", 0));
    // (`inner` comes first in the file and has no result at all.)
    assert_eq!(of(&outcomes, "caller.yml/call"), ("unknown", "no-result"));
    // reusable-pass, but the called file has one more job than printed.
    let pass = Fixture::load("reusable-pass");
    let mut files = pass.files.clone();
    let callee = files
        .iter_mut()
        .find(|(name, _)| name == "reusable.yml")
        .unwrap();
    callee
        .1
        .push_str("  inner3:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo three\n");
    let jobs = plan_texts(&files, &settings()).jobs;
    let outcomes = strict(&jobs, &pass.output(false));
    assert_eq!(of(&outcomes, "caller.yml/call"), ("unknown", "no-result"));
    assert_eq!(
        of(&outcomes, "caller.yml/after"),
        ("green", "passed"),
        "judged by its own evidence"
    );
    assert_eq!(overall(&outcomes), "unknown");
    assert_eq!(
        of(&output_only("reusable-pass"), "caller.yml/call"),
        ("green", "passed")
    );
}

#[test]
fn hazard_09_single_job_invocations() {
    // The engine never passes -j (asserted on the argv in engine::runner).
    // What -j prints for a skipped job is empty and exits 0: not green.
    let fixture = Fixture::load("mixed-j-skipped");
    assert_eq!((fixture.stdout.as_str(), fixture.exit_code), ("", 0));
    assert!(greens(&output_only("mixed-j-skipped")).is_empty());
    // A job run although the event does not trigger its workflow.
    let outcomes = final_outcomes("multi-workflow-j-publish");
    assert!(outcomes
        .iter()
        .any(|outcome| outcome.key == "?/publish" && code(outcome) == "unexpected-job"));
    assert_eq!(overall(&outcomes), "unknown");
}

#[test]
fn hazard_10_matrix_subset_is_not_the_job() {
    assert_eq!(
        of(&output_only("matrix-leg"), "ci.yml/test"),
        ("unknown", "partial-matrix")
    );
    assert_eq!(
        of(&final_outcomes("matrix-leg"), "ci.yml/test"),
        ("unknown", "partial-matrix")
    );
}

#[test]
fn hazard_11_job_level_timeout_minutes_is_ignored_by_act() {
    // Not detectable and not a wrong result of the code under test: the
    // job ran to the end and passed; GitHub would have cancelled it after
    // a minute. Recorded here so a change of this behaviour is noticed.
    assert_eq!(
        of(&final_outcomes("step-timeout"), "ci.yml/job-timeout"),
        ("green", "passed")
    );
    assert_eq!(
        of(&final_outcomes("step-timeout"), "ci.yml/step-timeout"),
        ("unknown", "step-timeout")
    );
}

#[test]
fn hazard_12_two_runs_sharing_container_names() {
    // The victim looks red (exit code 137) and must not be: unknown.
    assert_eq!(
        of(&final_outcomes("collide-first"), "ci.yml/slow"),
        ("unknown", "container-killed")
    );
    // The survivor's output is clean; nothing here can catch it. It is
    // prevented by the machine-wide lock (tests/engine_check.rs,
    // `machine_lock_serialises_concurrent_checks`).
    assert_eq!(
        of(&final_outcomes("collide-second"), "ci.yml/slow"),
        ("green", "passed")
    );
    assert_eq!(
        of(
            &final_outcomes("artifact-port-collision-second"),
            "ci.yml/slow"
        ),
        ("unknown", "act-fatal")
    );
}

#[test]
fn hazard_13_leftovers_of_a_killed_run() {
    // A killed run is never judged by its output, whatever it printed.
    assert_eq!(
        of(&final_outcomes("hang-sigterm"), "ci.yml/hang"),
        ("unknown", "timeout")
    );
    assert_eq!(
        of(&final_outcomes("hang-sigkill"), "ci.yml/hang"),
        ("unknown", "timeout")
    );
    // Without knowing about the kill the SIGTERM output reads as a failed
    // step; the `context canceled` rule keeps it from being red.
    assert_eq!(
        of(&output_only("hang-sigterm"), "ci.yml/hang"),
        ("unknown", "cancelled")
    );
    // The container conflict a stale container causes is infrastructure.
    let conflict = Fixture::load("docker-down");
    let jobs = without_preflight(&conflict.plan().jobs);
    let stdout = conflict.stdout.replace("failed to connect to the docker API", "Conflict. The container name \\\"/act-x\\\" is already in use; was: failed to connect to the docker API");
    let outcomes = strict(&jobs, &out(&stdout, &conflict.stderr, 1));
    assert_eq!(
        of(&outcomes, "ci.yml/build"),
        ("unknown", "infra-docker-unavailable")
    );
}

#[test]
fn hazard_14_files_that_are_not_in_the_commit() {
    // act copies modified and untracked files into the job, and nothing in
    // its output says so (context-worktree-detached is green). The engine
    // refuses such a directory before running:
    // tests/engine_api.rs, `a_dirty_checkout_is_an_error_not_a_verdict`.
    assert_eq!(
        of(&output_only("context-worktree-detached"), "ci.yml/ctx"),
        ("green", "passed")
    );
}

#[test]
fn hazard_15_steps_skipped_by_their_own_if() {
    // The job is green like on GitHub; the difference could only come from
    // the event payload, which the engine always writes (base branch).
    assert_eq!(
        of(&final_outcomes("if-skipped"), "ci.yml/runs"),
        ("green", "passed")
    );
    // Without a payload a job is skipped that GitHub would run: unknown.
    assert_eq!(
        of(
            &final_outcomes("if-skipped-no-event"),
            "ci.yml/base-develop"
        ),
        ("unknown", "skipped-by-condition")
    );
}

// ---- false reds: a branch held back for nothing ---------------------------

#[test]
fn known_act_limitations_are_unknown_not_red() {
    for (name, key, expected) in [
        ("artifacts-no-server", "ci.yml/produce", "act-limitation"),
        ("artifact-port-zero", "ci.yml/produce", "act-limitation"),
        ("git-in-detached-worktree", "ci.yml/git", "act-limitation"),
        ("collide-first", "ci.yml/slow", "container-killed"),
        ("step-timeout", "ci.yml/step-timeout", "step-timeout"),
        ("docker-down", "ci.yml/build", "infra-docker-unavailable"),
        (
            "image-pull-fails-dns",
            "ci.yml/build",
            "infra-image-pull-failed",
        ),
        (
            "image-pull-fails-notfound",
            "ci.yml/build",
            "infra-image-pull-failed",
        ),
        (
            "service-image-missing",
            "ci.yml/svc-bad-image",
            "infra-image-pull-failed",
        ),
        (
            "action-not-downloadable",
            "ci.yml/build",
            "action-download-failed",
        ),
    ] {
        assert_eq!(of(&output_only(name), key), ("unknown", expected), "{name}");
    }
    // A real failure with continue-on-error on the step is green, on the
    // job it is red.
    let outcomes = output_only("continue-on-error");
    assert_eq!(of(&outcomes, "ci.yml/step-coe"), ("green", "passed"));
    assert_eq!(of(&outcomes, "ci.yml/job-coe"), ("red", "step-failed"));
}

// ---- if_skipped = "not-applicable" ----------------------------------------

mod not_applicable {
    use super::*;

    const GATED: &str = "name: Spike CI\non: [pull_request]\njobs:\n  detect:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo detect\n  gated:\n    needs: detect\n    if: needs.detect.outputs.macos == 'true'\n    runs-on: macos-latest\n    steps:\n      - run: echo mac\n";

    fn success(job: &str) -> String {
        format!("{{\"dryrun\":false,\"job\":\"Spike CI/{job}\",\"jobID\":\"{job}\",\"jobResult\":\"success\",\"level\":\"info\",\"matrix\":{{}},\"msg\":\"🏁  Job succeeded\"}}\n")
    }

    fn failure(job: &str) -> String {
        format!(
            "{{\"dryrun\":false,\"job\":\"Spike CI/{job}\",\"jobID\":\"{job}\",\"level\":\"info\",\"matrix\":{{}},\"msg\":\"❌  Failure\",\"stage\":\"Main\",\"step\":\"s\",\"stepID\":[\"0\"],\"stepResult\":\"failure\"}}\n{{\"dryrun\":false,\"job\":\"Spike CI/{job}\",\"jobID\":\"{job}\",\"jobResult\":\"failure\",\"level\":\"info\",\"matrix\":{{}},\"msg\":\"🏁  Job failed\"}}\n"
        )
    }

    fn skip(job: &str, expression: &str) -> String {
        serde_json::json!({
            "dryrun": false, "job": format!("Spike CI/{job}"), "jobID": job, "jobResult": "skipped",
            "level": "debug", "matrix": {}, "msg": format!("Skipping job '{job}' due to '{expression}'"),
        })
        .to_string()
            + "\n"
    }

    fn run(workflow: &str, stdout: &str, exit: i32, mode: IfSkipped) -> Vec<Outcome> {
        classify(
            &plan_one(workflow, &settings()),
            &out(stdout, "", exit),
            mode,
        )
    }

    const OWN_IF: &str = "needs.detect.outputs.macos == 'true'";

    #[test]
    fn positive_evidence_makes_the_job_neutral() {
        let stdout = success("detect") + &skip("gated", OWN_IF);
        let outcomes = run(GATED, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/detect"), ("green", "passed"));
        // Preflight would flag macos-latest; the positive skip wins.
        assert_eq!(of(&outcomes, "ci.yml/gated"), ("skipped", "not-applicable"));
        assert_eq!(overall(&outcomes), "green");
    }

    #[test]
    fn strict_mode_never_skips() {
        let stdout = success("detect") + &skip("gated", OWN_IF);
        let outcomes = run(GATED, &stdout, 0, IfSkipped::Unknown);
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "unsupported-runner")
        );
        let no_runner_issue = GATED.replace("macos-latest", "ubuntu-latest");
        let outcomes = run(&no_runner_issue, &stdout, 0, IfSkipped::Unknown);
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "skipped-by-condition")
        );
        assert_eq!(overall(&outcomes), "unknown");
    }

    #[test]
    fn no_trace_is_not_evidence() {
        // What act prints without -v: nothing for the gated job.
        let outcomes = run(GATED, &success("detect"), 0, IfSkipped::NotApplicable);
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "unsupported-runner")
        );
        let plain = GATED.replace("macos-latest", "ubuntu-latest");
        let outcomes = run(&plain, &success("detect"), 0, IfSkipped::NotApplicable);
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "skipped-by-condition")
        );
    }

    #[test]
    fn an_upstream_that_is_not_green_keeps_it_unknown() {
        let plain = GATED.replace("macos-latest", "ubuntu-latest");
        // Upstream failed: act names the job's own `if:` all the same.
        let stdout = failure("detect") + &skip("gated", OWN_IF);
        let outcomes = run(&plain, &stdout, 1, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/detect"), ("red", "step-failed"));
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "upstream-not-green")
        );
        // Upstream never reported.
        let outcomes = run(&plain, &skip("gated", OWN_IF), 0, IfSkipped::NotApplicable);
        assert_eq!(
            of(&outcomes, "ci.yml/gated"),
            ("unknown", "upstream-not-green")
        );
        // Upstream itself skipped: not green either.
        let chain = "name: Spike CI\non: [pull_request]\njobs:\n  first:\n    if: github.event_name == 'push'\n    runs-on: ubuntu-latest\n  second:\n    needs: first\n    runs-on: ubuntu-latest\n  third:\n    needs: first\n    if: github.event_name == 'push'\n    runs-on: ubuntu-latest\n";
        let stdout = skip("first", "github.event_name == 'push'")
            + &skip("second", "success()")
            + &skip("third", "github.event_name == 'push'");
        let outcomes = run(chain, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/first"), ("skipped", "not-applicable"));
        assert_eq!(
            of(&outcomes, "ci.yml/second"),
            ("unknown", "upstream-not-green")
        );
        assert_eq!(
            of(&outcomes, "ci.yml/third"),
            ("unknown", "upstream-not-green")
        );
        // Nothing ran and passed: not green.
        assert_eq!(overall(&outcomes), "unknown");
    }

    #[test]
    fn the_named_expression_must_be_the_jobs_own() {
        let plain = GATED.replace("macos-latest", "ubuntu-latest");
        for other in [
            "success()",
            "needs.detect.outputs.macos == 'false'",
            "",
            "false",
        ] {
            let stdout = success("detect") + &skip("gated", other);
            let outcomes = run(&plain, &stdout, 0, IfSkipped::NotApplicable);
            assert_eq!(
                of(&outcomes, "ci.yml/gated"),
                ("unknown", "skipped-by-condition"),
                "{other:?}"
            );
        }
        // A skip line that names another job, or is not act's sentence.
        for msg in [
            "Skipping job 'detect' due to 'needs.detect.outputs.macos == 'true''",
            "skipped",
            "Skipping job 'gated'",
        ] {
            let line = skip("gated", OWN_IF)
                .replace(&format!("Skipping job 'gated' due to '{OWN_IF}'"), msg);
            let outcomes = run(
                &plain,
                &(success("detect") + &line),
                0,
                IfSkipped::NotApplicable,
            );
            assert_eq!(
                of(&outcomes, "ci.yml/gated"),
                ("unknown", "skipped-by-condition"),
                "{msg}"
            );
        }
        // Whitespace and the ${{ }} wrapper are compared as written.
        let wrapped = plain.replace(
            "if: needs.detect.outputs.macos == 'true'",
            "if: |\n      ${{ needs.detect.outputs.macos\n        == 'true' }}",
        );
        let stdout =
            success("detect") + &skip("gated", "${{ needs.detect.outputs.macos\n  == 'true' }}\n");
        let outcomes = run(&wrapped, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/gated"), ("skipped", "not-applicable"));
    }

    #[test]
    fn a_condition_that_differs_locally_is_not_trusted() {
        for condition in [
            "github.event.pull_request.user.login == 'me'",
            "vars.RUN_MAC == 'true'",
            "github.actor == 'me'",
            "startsWith(github.head_ref, 'x')",
        ] {
            let workflow = format!("name: Spike CI\non: [pull_request]\njobs:\n  ok:\n    runs-on: ubuntu-latest\n  gated:\n    if: {condition}\n    runs-on: ubuntu-latest\n");
            let stdout = success("ok") + &skip("gated", condition);
            let outcomes = run(&workflow, &stdout, 0, IfSkipped::NotApplicable);
            assert_eq!(status_str(outcomes[1].status), "unknown", "{condition}");
            assert!(
                matches!(
                    code(&outcomes[1]),
                    "skipped-by-condition" | "missing-secret"
                ),
                "{condition}: {}",
                code(&outcomes[1])
            );
            assert_eq!(overall(&outcomes), "unknown", "{condition}");
        }
    }

    #[test]
    fn hazard_16_a_step_guarded_by_context_that_differs_locally() {
        // act evaluates the step's `if:` on its own idea of the context,
        // skips the step and reports the job as passed.
        for condition in [
            "github.actor != 'dependabot[bot]'",
            "github.event.pull_request.user.login != 'x'",
            "github.head_ref != 'skip-tests'",
        ] {
            let workflow = format!("name: Spike CI\non: [pull_request]\njobs:\n  guarded:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Run tests\n        if: {condition}\n        run: exit 1\n");
            for mode in [IfSkipped::Unknown, IfSkipped::NotApplicable] {
                let outcomes = run(&workflow, &success("guarded"), 0, mode);
                assert_eq!(
                    of(&outcomes, "ci.yml/guarded"),
                    ("unknown", "untrusted-context"),
                    "{condition}"
                );
                assert_eq!(overall(&outcomes), "unknown");
            }
        }
    }

    #[test]
    fn hazard_17_a_gate_computed_from_context_that_differs_locally() {
        let workflow = "name: Spike CI\non: [pull_request]\njobs:\n  changes:\n    runs-on: ubuntu-latest\n    outputs:\n      run: ${{ steps.d.outputs.run }}\n    steps:\n      - id: d\n        run: echo \"run=${{ github.actor == 'me' }}\" >> \"$GITHUB_OUTPUT\"\n  gated:\n    needs: changes\n    if: needs.changes.outputs.run == 'true'\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n";
        let stdout = success("changes") + &skip("gated", "needs.changes.outputs.run == 'true'");
        let outcomes = run(workflow, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(status_str(outcomes[1].status), "unknown");
        assert_eq!(overall(&outcomes), "unknown");
    }

    #[test]
    fn a_skip_line_next_to_a_result_is_not_a_skip() {
        let plain = GATED.replace("macos-latest", "ubuntu-latest");
        let stdout = success("detect") + &skip("gated", OWN_IF) + &success("gated");
        let outcomes = run(&plain, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/gated"), ("unknown", "ambiguous-job"));
        let stdout = success("detect") + &skip("gated", OWN_IF) + &skip("gated", OWN_IF);
        let outcomes = run(&plain, &stdout, 0, IfSkipped::NotApplicable);
        assert_eq!(of(&outcomes, "ci.yml/gated"), ("unknown", "ambiguous-job"));
    }

    #[test]
    fn a_matrix_job_is_skipped_only_when_every_leg_is() {
        let matrix = "name: Spike CI\non: [pull_request]\njobs:\n  ok:\n    runs-on: ubuntu-latest\n  mx:\n    if: github.event_name == 'push'\n    strategy:\n      matrix:\n        v: [1, 2]\n    runs-on: ubuntu-latest\n";
        let leg = |v: u8| {
            skip("mx", "github.event_name == 'push'")
                .replace("\"matrix\":{}", &format!("\"matrix\":{{\"v\":{v}}}"))
                .replace("Spike CI/mx", &format!("Spike CI/mx-{v}"))
        };
        let outcomes = run(
            matrix,
            &(success("ok") + &leg(1) + &leg(2)),
            0,
            IfSkipped::NotApplicable,
        );
        assert_eq!(of(&outcomes, "ci.yml/mx"), ("skipped", "not-applicable"));
        let outcomes = run(
            matrix,
            &(success("ok") + &leg(1)),
            0,
            IfSkipped::NotApplicable,
        );
        assert_eq!(of(&outcomes, "ci.yml/mx"), ("unknown", "partial-matrix"));
    }

    #[test]
    fn the_real_verbose_recording() {
        // mixed-verbose is `mixed` recorded with -v.
        let fixture = Fixture::load("mixed-verbose");
        let outcomes = classify(
            &fixture.plan().jobs,
            &fixture.output(false),
            IfSkipped::NotApplicable,
        );
        assert_eq!(
            of(&outcomes, "ci.yml/skipped"),
            ("skipped", "not-applicable")
        );
        assert_eq!(
            of(&outcomes, "ci.yml/after-test"),
            ("unknown", "upstream-not-green")
        );
        assert_eq!(of(&outcomes, "ci.yml/lint"), ("green", "passed"));
        assert_eq!(of(&outcomes, "ci.yml/test"), ("red", "step-failed"));
        assert_eq!(
            of(&outcomes, "ci.yml/mac"),
            ("unknown", "unsupported-runner")
        );
        assert_eq!(
            of(&outcomes, "ci.yml/deploy"),
            ("unknown", "missing-secret")
        );
        // The same output in strict mode.
        let outcomes = strict(&fixture.plan().jobs, &fixture.output(false));
        assert_eq!(
            of(&outcomes, "ci.yml/skipped"),
            ("unknown", "skipped-by-condition")
        );
    }
}
