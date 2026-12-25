//! The classifier: `act --json` output plus the planned jobs in, one
//! status per job out. Rules R1–R7 and J1–J10 of `notes/act-findings.md`.
//!
//! **Unknown is the default.** A job is green only when every one of its
//! legs has exactly one `jobResult: success` line (not a dry run), nothing
//! in the run contradicts it, and the number of legs is the number the
//! workflow file promises. Everything unexpected lands in an unknown.
//!
//! The patterns live in `rules.json`, which is compiled into the binary.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::Value;

use crate::config::IfSkipped;

use super::plan::{Leaf, Legs, PlannedJob, Reason};
use super::reason;

/// The rule data, as text. Part of the cache key.
pub const RULES_JSON: &str = include_str!("rules.json");

#[derive(Debug, Deserialize)]
struct Pattern {
    #[serde(default)]
    contains: String,
    #[serde(default)]
    starts_with: String,
    reason: String,
    /// Does not count in what a job printed.
    #[serde(default)]
    act_only: bool,
}

#[derive(Debug, Deserialize)]
struct Rules {
    version: u32,
    stderr_fatal: Vec<Pattern>,
    stderr_errors: Vec<Pattern>,
    skip_marker: String,
    continue_marker: String,
    job_skip_prefix: String,
    demote_step_failure: Vec<Pattern>,
    setup_failure: Vec<Pattern>,
    pre_stage_failure: Vec<Pattern>,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        serde_json::from_str(RULES_JSON)
            .expect("src/engine/rules.json is valid (checked by a unit test)")
    })
}

/// Version of the embedded rule data.
pub fn rules_version() -> u32 {
    rules().version
}

/// First pattern contained in `text`, as a known reason code. A code the
/// engine does not know degrades to `unrecognised-output`.
fn first_match(patterns: &[Pattern], text: &str) -> Option<&'static str> {
    patterns
        .iter()
        .find(|pattern| text.contains(pattern.contains.as_str()))
        .map(|pattern| reason::intern(&pattern.reason).unwrap_or(reason::UNRECOGNISED_OUTPUT))
}

/// What `act` left behind.
#[derive(Debug, Clone, Copy)]
pub struct RunOutput<'a> {
    pub stdout: &'a str,
    pub stderr: &'a str,
    /// `None` when act was ended by a signal.
    pub exit_code: Option<i32>,
    /// The engine killed act because the timeout fired.
    pub timed_out: bool,
}

/// The four per-job states. `Skipped` only exists with
/// `act.if_skipped = "not-applicable"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Green,
    Red,
    Unknown,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// [`PlannedJob::key`], or `?/<jobID>` for a job nobody planned.
    pub key: String,
    pub display: String,
    pub status: Status,
    /// Present for everything but green.
    pub reason: Option<Reason>,
    pub failed_step: Option<String>,
    pub duration_ms: u64,
}

struct Line {
    job: String,
    job_id: String,
    /// Canonical JSON of `matrix`.
    matrix: String,
    level: String,
    msg: String,
    stage: Option<String>,
    step_id: Option<String>,
    setup: bool,
    step: Option<String>,
    step_result: Option<String>,
    job_result: Option<String>,
    dryrun: Option<bool>,
    exec_ns: u64,
    /// Printed by the job, not said by act.
    raw: bool,
}

fn parse_line(text: &str) -> Option<Line> {
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let string = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
    Some(Line {
        job: string("job")?.trim().to_string(),
        job_id: string("jobID")?,
        matrix: object
            .get("matrix")
            .map(Value::to_string)
            .unwrap_or_else(|| "null".to_string()),
        level: string("level").unwrap_or_default(),
        msg: string("msg").unwrap_or_default(),
        stage: string("stage"),
        step_id: object.get("stepID").map(Value::to_string),
        setup: object
            .get("stepid")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|id| id == "--setup-job")),
        step: string("step"),
        step_result: string("stepResult"),
        // A result that is not a string must not vanish: it is a result
        // nobody recognises.
        job_result: object.get("jobResult").map(|v| {
            v.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
        }),
        dryrun: object.get("dryrun").and_then(Value::as_bool),
        exec_ns: object
            .get("executionTime")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        raw: object.get("raw_output").and_then(Value::as_bool) == Some(true),
    })
}

/// One leg (one `matrix` value) of one job.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Leg {
    Green,
    Red {
        step: String,
    },
    Unknown {
        reason: Reason,
        step: Option<String>,
    },
    /// `jobResult: skipped` (only printed with `-v`), with the expression.
    Skipped {
        expr: Option<String>,
    },
    /// `jobResult: failure` without a failed step of its own: the sibling
    /// legs of a failed matrix leg look like this.
    FailedWithoutStep,
    NoResult,
}

fn one_line(text: &str) -> String {
    let line = crate::error::one_line(text);
    if line.chars().count() > 200 {
        let cut: String = line.chars().take(200).collect();
        format!("{cut}…")
    } else {
        line
    }
}

fn classify_leg(lines: &[&Line]) -> Leg {
    let rules = rules();
    let unknown = |code, text: String| Leg::Unknown {
        reason: Reason::new(code, text),
        step: None,
    };
    if let Some(skip) = lines
        .iter()
        .find(|line| !line.raw && line.msg.contains(&rules.skip_marker))
    {
        return unknown(
            reason::UNSUPPORTED_RUNNER,
            format!(
                "act has no runner for it ({})",
                one_line(
                    skip.msg
                        .trim_start_matches(|c: char| !c.is_ascii_alphabetic())
                )
            ),
        );
    }
    let results: Vec<(usize, &Line)> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.job_result.is_some())
        .map(|(index, line)| (index, *line))
        .collect();
    let (result_index, result) = match results.as_slice() {
        [] => return Leg::NoResult,
        [one] => *one,
        _ => {
            return unknown(
                reason::AMBIGUOUS_JOB,
                format!("act printed {} results for one job", results.len()),
            )
        }
    };

    // A step that failed with continue-on-error is announced first.
    let failed_step = lines.iter().enumerate().find(|(index, line)| {
        line.step_result.as_deref() == Some("failure")
            && line.stage.as_deref() == Some("Main")
            && !lines[..*index].iter().any(|earlier| {
                !earlier.raw
                    && earlier.msg == rules.continue_marker
                    && earlier.step_id == line.step_id
            })
    });
    let setup_failed = lines
        .iter()
        .any(|line| line.step_result.as_deref() == Some("failure") && line.setup);

    match result.job_result.as_deref().unwrap_or_default() {
        "success" => {
            // The evidence must be complete and uncontradicted.
            if result.dryrun != Some(false) {
                unknown(
                    reason::DRY_RUN,
                    "the success line is not from a real run".to_string(),
                )
            } else if result.level == "debug" {
                unknown(
                    reason::UNRECOGNISED_OUTPUT,
                    "a success line at debug level".to_string(),
                )
            } else if failed_step.is_some() || setup_failed {
                unknown(
                    reason::UNRECOGNISED_OUTPUT,
                    "act reported success although a step failed".to_string(),
                )
            } else if result_index + 1 != lines.len()
                && lines[result_index + 1..]
                    .iter()
                    .any(|line| line.level != "debug")
            {
                unknown(
                    reason::UNRECOGNISED_OUTPUT,
                    "output continues after the job's result".to_string(),
                )
            } else {
                Leg::Green
            }
        }
        "skipped" => Leg::Skipped {
            expr: result
                .msg
                .strip_prefix(rules.job_skip_prefix.as_str())
                .and_then(|rest| rest.split_once("' due to '"))
                .filter(|(id, _)| *id == result.job_id)
                .and_then(|(_, rest)| rest.trim_end().strip_suffix('\''))
                .map(str::to_string),
        },
        "failure" => {
            if let Some((_, failed)) = failed_step {
                let step = failed.step.clone().unwrap_or_else(|| "?".to_string());
                let text = |by_act: bool| {
                    lines
                        .iter()
                        .filter(|line| {
                            line.step_id == failed.step_id
                                && line.stage.as_deref() == Some("Main")
                                && line.level != "debug"
                                && !(by_act && line.raw)
                        })
                        .map(|line| line.msg.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let (all, by_act) = (text(false), text(true));
                return match rules.demote_step_failure.iter().find(|pattern| {
                    let text = if pattern.act_only { &by_act } else { &all };
                    text.contains(pattern.contains.as_str())
                }) {
                    Some(pattern) => Leg::Unknown {
                        reason: Reason::new(
                            reason::intern(&pattern.reason).unwrap_or(reason::UNRECOGNISED_OUTPUT),
                            format!(
                                "step \"{step}\" failed with `{}`, which is not the code's doing",
                                pattern.contains
                            ),
                        ),
                        step: Some(step),
                    },
                    None => Leg::Red { step },
                };
            }
            let errors: Vec<&str> = lines
                .iter()
                .filter(|line| line.level == "error")
                .map(|line| line.msg.as_str())
                .collect();
            let all_errors = errors.join("\n");
            let first_error = errors.first().copied().unwrap_or("no error message");
            if setup_failed {
                let code = first_match(&rules.setup_failure, &all_errors)
                    .unwrap_or(reason::INFRA_SETUP_FAILED);
                return unknown(
                    code,
                    format!(
                        "the job's container could not be set up: {}",
                        one_line(first_error)
                    ),
                );
            }
            if lines
                .iter()
                .any(|line| line.stage.as_deref() == Some("Pre") && line.level == "error")
            {
                let code = first_match(&rules.pre_stage_failure, &all_errors)
                    .unwrap_or(reason::ACTION_DOWNLOAD_FAILED);
                return unknown(
                    code,
                    format!("an action could not be prepared: {}", one_line(first_error)),
                );
            }
            Leg::FailedWithoutStep
        }
        other => unknown(
            reason::UNRECOGNISED_OUTPUT,
            format!("unknown job result `{}`", one_line(other)),
        ),
    }
}

/// All legs of one leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LeafOutcome {
    Green,
    Red {
        step: String,
    },
    Unknown {
        reason: Reason,
        step: Option<String>,
    },
    /// Every leg was skipped; the expressions act named.
    Skipped {
        exprs: Vec<Option<String>>,
    },
    NoLines,
}

fn classify_leaf(leaf: &Leaf, lines: &[Line]) -> (LeafOutcome, u64) {
    let mut groups: BTreeMap<&str, Vec<&Line>> = BTreeMap::new();
    let mut nanos = 0u64;
    for line in lines
        .iter()
        .filter(|line| leaf.matches(&line.job, &line.job_id))
    {
        groups.entry(line.matrix.as_str()).or_default().push(line);
        nanos = nanos.saturating_add(line.exec_ns);
    }
    let duration_ms = nanos / 1_000_000;
    if groups.is_empty() {
        return (LeafOutcome::NoLines, duration_ms);
    }
    let legs: Vec<Leg> = groups.values().map(|lines| classify_leg(lines)).collect();
    let unknown = |code, text: String| LeafOutcome::Unknown {
        reason: Reason::new(code, text),
        step: None,
    };
    // Red first: with a matrix, a failed leg wins over a skipped one.
    for leg in &legs {
        if let Leg::Red { step } = leg {
            return (LeafOutcome::Red { step: step.clone() }, duration_ms);
        }
    }
    for leg in &legs {
        if let Leg::Unknown { reason, step } = leg {
            return (
                LeafOutcome::Unknown {
                    reason: reason.clone(),
                    step: step.clone(),
                },
                duration_ms,
            );
        }
    }
    let expected = match leaf.legs {
        Legs::One => Some(1),
        Legs::Count(count) => Some(count),
        Legs::Unknown => None,
    };
    let outcome = if expected.is_some_and(|count| count != legs.len()) {
        unknown(
            reason::PARTIAL_MATRIX,
            format!(
                "act reported {} of {} legs of this job",
                legs.len(),
                expected.unwrap_or(0)
            ),
        )
    } else if leaf.legs == Legs::One && !groups.contains_key("{}") {
        unknown(
            reason::UNRECOGNISED_OUTPUT,
            "a matrix leg for a job without a matrix".to_string(),
        )
    } else if legs.iter().all(|leg| *leg == Leg::Green) {
        LeafOutcome::Green
    } else if legs.iter().all(|leg| matches!(leg, Leg::Skipped { .. })) {
        LeafOutcome::Skipped {
            exprs: legs
                .iter()
                .map(|leg| match leg {
                    Leg::Skipped { expr } => expr.clone(),
                    _ => None,
                })
                .collect(),
        }
    } else if legs.contains(&Leg::NoResult) {
        unknown(
            reason::NO_RESULT,
            "the job started but act printed no result for it".to_string(),
        )
    } else {
        unknown(
            reason::FAILURE_UNCLASSIFIED,
            "act reported the job failed without a failed step".to_string(),
        )
    };
    (outcome, duration_ms)
}

/// Is this job of a called workflow flagged by preflight, or does it need
/// (directly or not) one that is?
fn tainted(leaf: &Leaf, all: &[Leaf], depth: usize) -> bool {
    leaf.flagged
        || depth > all.len()
        || leaf.needs.iter().any(|need| {
            all.iter()
                .find(|other| &other.job_id == need)
                .is_none_or(|other| tainted(other, all, depth + 1))
        })
}

fn normalize(expression: &str) -> String {
    expression.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Classifier<'a> {
    plan: &'a [PlannedJob],
    lines: &'a [Line],
    mode: IfSkipped,
    done: BTreeMap<String, Outcome>,
    in_progress: BTreeSet<String>,
}

impl Classifier<'_> {
    /// The status of the job `key`, classifying it (and what it needs)
    /// on first use. A job nobody planned, or a cycle, is not green.
    fn status(&mut self, key: &str) -> Status {
        if let Some(outcome) = self.done.get(key) {
            return outcome.status;
        }
        let Some(job) = self.plan.iter().find(|job| job.key == key) else {
            return Status::Unknown;
        };
        if !self.in_progress.insert(key.to_string()) {
            return Status::Unknown;
        }
        let outcome = self.classify_job(job);
        self.in_progress.remove(key);
        let status = outcome.status;
        self.done.insert(key.to_string(), outcome);
        status
    }

    fn classify_job(&mut self, job: &PlannedJob) -> Outcome {
        let blocked_by: Option<String> = job
            .needs
            .clone()
            .iter()
            .find(|need| self.status(need) != Status::Green)
            .map(|need| need.rsplit('/').next().unwrap_or(need).to_string());
        let (own, mut duration_ms) = classify_leaf(&job.own, self.lines);
        let outcome =
            |status, reason: Option<Reason>, failed_step: Option<String>, duration_ms| Outcome {
                key: job.key.clone(),
                display: job.display.clone(),
                status,
                reason,
                failed_step,
                duration_ms,
            };
        let unknown = |code, text: String, duration_ms| {
            outcome(
                Status::Unknown,
                Some(Reason::new(code, text)),
                None,
                duration_ms,
            )
        };
        let upstream = |need: &str, duration_ms| {
            unknown(
                reason::UPSTREAM_NOT_GREEN,
                format!("needs `{need}`, which is not green"),
                duration_ms,
            )
        };

        // Neutral only with positive evidence: act named the job's own
        // `if:` as the reason, everything it needs is green (so the
        // implicit `success()` held), and the expression reads nothing
        // that differs between this machine and GitHub.
        let mut skip_note = "";
        if let (LeafOutcome::Skipped { exprs }, Some(own_if)) = (&own, &job.if_expr) {
            let named = exprs.iter().all(|expr| {
                expr.as_deref()
                    .is_some_and(|expr| normalize(expr) == normalize(own_if))
            });
            if self.mode != IfSkipped::NotApplicable {
                skip_note = "";
            } else if !named {
                skip_note = "; act did not name the job's own `if:` as the cause";
            } else if blocked_by.is_none() && job.if_untrusted.is_none() {
                return outcome(
                    Status::Skipped,
                    Some(Reason::new(
                        reason::NOT_APPLICABLE,
                        format!("its `if:` ({}) is false for this commit", normalize(own_if)),
                    )),
                    None,
                    duration_ms,
                );
            }
        }
        // A called workflow in which only some jobs are flagged: a step
        // that really failed in a job that is not flagged, and needs none
        // that is, is still a failure of the code.
        let mut inner: BTreeMap<&str, LeafOutcome> = BTreeMap::new();
        if job.reusable {
            for leaf in &job.leaves {
                let (leaf_outcome, leaf_ms) = classify_leaf(leaf, self.lines);
                duration_ms = duration_ms.saturating_add(leaf_ms);
                inner.insert(leaf.job_id.as_str(), leaf_outcome);
            }
        }
        let called_step_failed = |step: &str, duration_ms| {
            outcome(
                Status::Red,
                Some(Reason::new(
                    reason::STEP_FAILED,
                    format!("step \"{step}\" of the called workflow failed"),
                )),
                Some(step.to_string()),
                duration_ms,
            )
        };
        if let Some(preflight) = &job.preflight {
            if !job.own_flagged && own == LeafOutcome::NoLines {
                for leaf in &job.leaves {
                    if let (LeafOutcome::Red { step }, false) =
                        (&inner[leaf.job_id.as_str()], tainted(leaf, &job.leaves, 0))
                    {
                        return called_step_failed(step, duration_ms);
                    }
                }
            }
            return outcome(Status::Unknown, Some(preflight.clone()), None, duration_ms);
        }
        let not_run =
            |has_if: bool, what: &str, note: &str, duration_ms| match (&blocked_by, has_if) {
                (Some(need), _) => upstream(need, duration_ms),
                (None, true) => {
                    let why = job
                        .if_untrusted
                        .as_deref()
                        .map(|why| format!("; not counted as not applicable because {why}"))
                        .unwrap_or_default();
                    unknown(
                        reason::SKIPPED_BY_CONDITION,
                        format!("{what} did not run because of its `if:`{note}{why}"),
                        duration_ms,
                    )
                }
                (None, false) => unknown(
                    reason::NO_RESULT,
                    format!("act printed nothing for {what}"),
                    duration_ms,
                ),
            };

        if !job.reusable {
            return match own {
                LeafOutcome::Green => outcome(Status::Green, None, None, duration_ms),
                LeafOutcome::Red { step } => outcome(
                    Status::Red,
                    Some(Reason::new(
                        reason::STEP_FAILED,
                        format!("step \"{step}\" failed"),
                    )),
                    Some(step),
                    duration_ms,
                ),
                LeafOutcome::Unknown { reason, step } => {
                    outcome(Status::Unknown, Some(reason), step, duration_ms)
                }
                LeafOutcome::Skipped { .. } | LeafOutcome::NoLines => {
                    not_run(job.if_expr.is_some(), "the job", skip_note, duration_ms)
                }
            };
        }

        // A reusable-workflow call: act prints the called file's jobs and
        // never a result for the call itself.
        if matches!(
            own,
            LeafOutcome::Unknown { .. } | LeafOutcome::Red { .. } | LeafOutcome::Green
        ) {
            return unknown(
                reason::UNRECOGNISED_OUTPUT,
                "act printed a result for the calling job itself".to_string(),
                duration_ms,
            );
        }
        if inner.values().all(|leaf| *leaf == LeafOutcome::NoLines) {
            return not_run(
                job.if_expr.is_some(),
                "the called workflow",
                skip_note,
                duration_ms,
            );
        }
        if let Some(LeafOutcome::Red { step }) = inner
            .values()
            .find(|leaf| matches!(leaf, LeafOutcome::Red { .. }))
        {
            return called_step_failed(step, duration_ms);
        }
        for leaf in &job.leaves {
            let within = format!("job `{}` of the called workflow", leaf.job_id);
            match &inner[leaf.job_id.as_str()] {
                LeafOutcome::Green => {}
                LeafOutcome::Unknown { reason, step } => {
                    return outcome(
                        Status::Unknown,
                        Some(Reason::new(
                            reason.code,
                            format!("{within}: {}", reason.text),
                        )),
                        step.clone(),
                        duration_ms,
                    )
                }
                LeafOutcome::Skipped { .. } | LeafOutcome::NoLines => {
                    let blocked = leaf
                        .needs
                        .iter()
                        .find(|need| inner.get(need.as_str()) != Some(&LeafOutcome::Green));
                    return match blocked {
                        Some(need) => upstream(need, duration_ms),
                        None if leaf.has_if => unknown(
                            reason::SKIPPED_BY_CONDITION,
                            format!("{within} did not run because of its `if:`"),
                            duration_ms,
                        ),
                        None => unknown(
                            reason::NO_RESULT,
                            format!("act printed nothing for {within}"),
                            duration_ms,
                        ),
                    };
                }
                LeafOutcome::Red { .. } => unreachable!("handled above"),
            }
        }
        outcome(Status::Green, None, None, duration_ms)
    }
}

/// A reason that applies to the run as a whole (R2–R7), if any.
fn run_rule(lines: &[Line], unparsable: Option<&str>, out: &RunOutput) -> Option<Reason> {
    let rules = rules();
    if lines.iter().any(|line| line.dryrun == Some(true)) {
        return Some(Reason::new(
            reason::DRY_RUN,
            "act ran in dry-run mode, which reports success for every job",
        ));
    }
    let mut plain_error = None;
    for line in out.stderr.lines() {
        let fatal = match serde_json::from_str::<Value>(line) {
            Ok(value) => matches!(
                value.get("level").and_then(Value::as_str),
                Some("fatal" | "panic")
            )
            .then(|| {
                value
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            }),
            Err(_) => (line.starts_with("level=fatal") || line.starts_with("panic:"))
                .then(|| line.to_string()),
        };
        if let Some(msg) = fatal {
            let code = first_match(&rules.stderr_fatal, &msg).unwrap_or(reason::ACT_FATAL);
            return Some(Reason::new(
                code,
                format!("act stopped: {}", one_line(&msg)),
            ));
        }
        if let Some(pattern) = rules
            .stderr_errors
            .iter()
            .find(|pattern| line.starts_with(pattern.starts_with.as_str()))
        {
            let code = reason::intern(&pattern.reason).unwrap_or(reason::UNRECOGNISED_OUTPUT);
            return Some(Reason::new(
                code,
                one_line(line.trim_start_matches("Error: ")),
            ));
        }
        if line.starts_with("Error: ") && plain_error.is_none() {
            plain_error = Some(line);
        }
    }
    if let Some(bad) = unparsable {
        return Some(Reason::new(
            reason::UNRECOGNISED_OUTPUT,
            format!(
                "act printed something that is not its JSON log: {}",
                one_line(bad)
            ),
        ));
    }
    match out.exit_code {
        None => Some(Reason::new(
            reason::ACT_CRASHED,
            "act was ended by a signal",
        )),
        // act could not start at all and said why.
        Some(code) if code != 0 && lines.is_empty() => plain_error.map(|line| {
            Reason::new(
                reason::ACT_FATAL,
                format!(
                    "act stopped: {}",
                    one_line(line.trim_start_matches("Error: "))
                ),
            )
        }),
        Some(_) => None,
    }
}

/// True when act's one and only error is that its cleanup failed. act wraps
/// it as `Error occurred running finally: … (original error: <nil>)`; an
/// original error other than `<nil>` is an error of the job itself.
/// Only act's own stderr is read, never the output of a job.
fn only_cleanup_failed(stderr: &str) -> bool {
    let mut errors = stderr
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Error: "));
    let Some(error) = errors.next() else {
        return false;
    };
    const FINALLY: &str = "Error occurred running finally: ";
    const NO_ERROR: &str = " (original error: <nil>)";
    // Exactly two layers around one message of the Docker client.
    let cause = error
        .trim_end()
        .strip_prefix(FINALLY)
        .and_then(|rest| rest.strip_prefix(FINALLY))
        .and_then(|rest| rest.strip_suffix(NO_ERROR))
        .and_then(|rest| rest.strip_suffix(NO_ERROR));
    // "in use" and "Conflict": another act run had its hands on the same
    // containers or volumes, and may have swapped the files under test.
    errors.next().is_none()
        && cause.is_some_and(|cause| {
            let lower = cause.to_ascii_lowercase();
            lower.contains("docker.sock")
                && !lower.contains("original error")
                && !lower.contains("in use")
                && !lower.contains("conflict")
        })
}

/// Classify one run. The result has one entry per planned job, in plan
/// order, followed by one entry per job that act ran although nobody
/// planned it.
pub fn classify(plan: &[PlannedJob], out: &RunOutput, mode: IfSkipped) -> Vec<Outcome> {
    let mut lines = Vec::new();
    let mut unparsable = None;
    for text in out.stdout.lines().filter(|line| !line.trim().is_empty()) {
        match parse_line(text) {
            Some(line) => lines.push(line),
            None => {
                unparsable.get_or_insert(text);
            }
        }
    }

    let mut classifier = Classifier {
        plan,
        lines: &lines,
        mode,
        done: BTreeMap::new(),
        in_progress: BTreeSet::new(),
    };
    for job in plan {
        classifier.status(&job.key);
    }
    let mut outcomes: Vec<Outcome> = plan
        .iter()
        .filter_map(|job| classifier.done.remove(&job.key))
        .collect();
    let demote = |outcome: &mut Outcome, reason: &Reason| {
        outcome.status = Status::Unknown;
        outcome.reason = Some(reason.clone());
        outcome.failed_step = None;
    };

    // R1: a run the engine killed is never judged by what it printed
    // (act turns the kill into a failed step). Only complete success
    // evidence survives, and only where the number of legs is known.
    if out.timed_out {
        let timeout = Reason::new(
            reason::TIMEOUT,
            "act was stopped because the check ran into its timeout",
        );
        for (job, outcome) in plan.iter().zip(&mut outcomes) {
            let complete = outcome.status == Status::Green
                && job.leaves.iter().all(|leaf| leaf.legs != Legs::Unknown);
            if !complete {
                demote(outcome, &timeout);
            }
        }
        return outcomes;
    }
    // R2–R7.
    if let Some(run_reason) = run_rule(&lines, unparsable, out) {
        outcomes
            .iter_mut()
            .for_each(|outcome| demote(outcome, &run_reason));
        return outcomes;
    }
    // act runs no later stage once a job failed. When the job that failed
    // is one that is not judged here anyway, the silence of the later ones
    // comes from that and will be the same next time.
    let stopped_by = plan.iter().find(|job| {
        job.preflight.is_some()
            && lines.iter().any(|line| {
                line.job_result.as_deref() == Some("failure")
                    && job
                        .leaves
                        .iter()
                        .any(|leaf| leaf.matches(&line.job, &line.job_id))
            })
    });
    if let Some(stopped_by) = stopped_by {
        let silent = Reason::new(
            reason::UPSTREAM_NOT_GREEN,
            format!(
                "act did not get to it: it stops after a failure, and `{}`, which is not judged here, failed",
                stopped_by.key
            ),
        );
        for (job, outcome) in plan.iter().zip(&mut outcomes) {
            let quiet = !lines.iter().any(|line| {
                job.leaves
                    .iter()
                    .any(|leaf| leaf.matches(&line.job, &line.job_id))
            });
            let no_result = outcome
                .reason
                .as_ref()
                .is_some_and(|reason| reason.code == reason::NO_RESULT);
            if quiet && no_result {
                outcome.reason = Some(silent.clone());
            }
        }
    }
    // act's exit status and its result lines must tell the same story.
    let failure_printed = lines
        .iter()
        .any(|line| line.job_result.as_deref() == Some("failure"));
    let exit_ok = out.exit_code == Some(0);
    // A step that failed in any stage, a `post:` step too, is more than a
    // failed cleanup.
    let step_failed = lines
        .iter()
        .any(|line| line.step_result.as_deref() == Some("failure"));
    if !exit_ok && !failure_printed && !step_failed && only_cleanup_failed(out.stderr) {
        // Every job was over and act says none had an error; Docker was
        // too slow or unwilling to remove a container. As with a timeout,
        // complete success evidence survives and nothing else does.
        let cleanup = Reason::new(
            reason::INFRA_CLEANUP_FAILED,
            "act could not remove its containers after the jobs ended (Docker is slow or unreachable)",
        );
        for (job, outcome) in plan.iter().zip(&mut outcomes) {
            let complete = outcome.status == Status::Green
                && job.leaves.iter().all(|leaf| leaf.legs != Legs::Unknown);
            if !complete && outcome.status == Status::Green {
                demote(outcome, &cleanup);
            }
        }
    } else if exit_ok == failure_printed {
        let mismatch = Reason::new(
            reason::EXIT_CODE_MISMATCH,
            if exit_ok {
                "act exited 0 although it printed a failed job".to_string()
            } else {
                format!(
                    "act exited {} without reporting a failed job",
                    out.exit_code.unwrap_or(-1)
                )
            },
        );
        for outcome in outcomes
            .iter_mut()
            .filter(|outcome| outcome.status != Status::Unknown)
        {
            demote(outcome, &mismatch);
        }
    }
    // A job that ran although the plan does not know it means the plan is
    // wrong, and then a failure could go unnoticed.
    let mut strangers: BTreeSet<(&str, &str)> = BTreeSet::new();
    for line in &lines {
        let known = plan.iter().any(|job| {
            job.leaves
                .iter()
                .chain([&job.own])
                .any(|leaf| leaf.matches(&line.job, &line.job_id))
        });
        if !known && strangers.insert((line.job_id.as_str(), line.job.as_str())) {
            outcomes.push(Outcome {
                key: format!("?/{}", line.job_id),
                display: line.job.clone(),
                status: Status::Unknown,
                reason: Some(Reason::new(
                    reason::UNEXPECTED_JOB,
                    "act ran this job although the workflow files do not plan it for the event",
                )),
                failed_step: None,
                duration_ms: 0,
            });
        }
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_data_is_valid() {
        let rules = rules();
        assert_eq!(rules.version, 3);
        let all = rules
            .stderr_fatal
            .iter()
            .chain(&rules.stderr_errors)
            .chain(&rules.demote_step_failure)
            .chain(&rules.setup_failure)
            .chain(&rules.pre_stage_failure);
        for pattern in all {
            let category = reason::category(&pattern.reason)
                .unwrap_or_else(|| panic!("unknown reason code {}", pattern.reason));
            // No pattern may ever produce red or a neutral skip.
            assert_ne!(category.code, reason::STEP_FAILED);
            assert_ne!(category.code, reason::NOT_APPLICABLE);
        }
        for list in [
            &rules.stderr_fatal,
            &rules.setup_failure,
            &rules.pre_stage_failure,
        ] {
            assert_eq!(
                list.last().unwrap().contains,
                "",
                "the last pattern is the catch-all"
            );
        }
        assert!(
            !rules.skip_marker.is_empty()
                && !rules.continue_marker.is_empty()
                && !rules.job_skip_prefix.is_empty()
        );
        assert!(rules
            .demote_step_failure
            .iter()
            .all(|pattern| !pattern.contains.is_empty()));
        assert!(rules
            .stderr_errors
            .iter()
            .all(|pattern| !pattern.starts_with.is_empty()));
    }
}
