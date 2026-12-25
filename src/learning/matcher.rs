//! Which local job is a GitHub check about?
//!
//! Locally a job is `<workflow file>/<job key>` with the name
//! `<workflow name> / <job name>`. GitHub reports a check by the job's
//! display name (`Unit tests`), one per matrix leg (`test (ubuntu, 18)`),
//! one per job of a called workflow (`build / compile`), and sometimes
//! with the workflow in front (`CI / Unit tests`); the workflow name
//! arrives separately and may be missing.
//!
//! The matcher is conservative: a check is matched only when exactly one
//! local job fits the strongest rule that fits at all. Anything else is
//! [`Match::None`] or [`Match::Ambiguous`], and the caller files it under
//! "unmatched" instead of guessing.
//!
//! Rules, strongest first. With a workflow name on the check, only jobs of
//! that workflow are considered (the local workflow name, or for a
//! workflow without `name:` its file name, which GitHub shows as
//! `.github/workflows/<file>`).
//!
//! | # | [`Rule`] | The check name is |
//! |---|---|---|
//! | 1 | `Name` | the job name |
//! | 2 | `Qualified` | `<workflow name> / <job name>` |
//! | 3 | `Key` | the job key |
//! | 4 | `MatrixLeg` | the job name (plain or qualified) followed by ` (...)` |
//! | 5 | `CalledJob` | the job name (plain or qualified) followed by ` / ...`: a job of the reusable workflow the local job calls |
//!
//! A local job whose name holds an expression (`test ${{ matrix.os }}`)
//! never matches by name: GitHub shows the expanded text.

use serde::Serialize;

/// A job of the local run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalJob<'a> {
    /// `<workflow file>/<job key>`.
    pub job_id: &'a str,
    /// `<workflow name> / <job name>`.
    pub name: &'a str,
}

/// How a check was matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rule {
    Name,
    Qualified,
    Key,
    MatrixLeg,
    CalledJob,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Name => "name",
            Rule::Qualified => "qualified",
            Rule::Key => "key",
            Rule::MatrixLeg => "matrix-leg",
            Rule::CalledJob => "called-job",
        }
    }

    const ALL: [Rule; 5] = [
        Rule::Name,
        Rule::Qualified,
        Rule::Key,
        Rule::MatrixLeg,
        Rule::CalledJob,
    ];
}

/// The answer of [`match_check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// Index into the jobs, and the rule that found it.
    One(usize, Rule),
    /// Several jobs fit the strongest rule: not matched.
    Ambiguous(Vec<usize>),
    None,
}

struct Parts<'a> {
    file: &'a str,
    key: &'a str,
    workflow: &'a str,
    job: &'a str,
    display: &'a str,
}

fn parts<'a>(job: &LocalJob<'a>) -> Parts<'a> {
    let (file, key) = job.job_id.split_once('/').unwrap_or(("", job.job_id));
    let display = job.name.trim();
    let (workflow, name) = display.split_once(" / ").unwrap_or(("", display));
    Parts {
        file,
        key,
        workflow: workflow.trim(),
        job: name.trim(),
        display,
    }
}

fn same_workflow(check_workflow: &str, job: &Parts<'_>) -> bool {
    if check_workflow.is_empty() {
        return true;
    }
    if !job.workflow.is_empty() && check_workflow == job.workflow {
        return true;
    }
    // A workflow without `name:` is called by its file name locally and by
    // its path on GitHub.
    job.workflow == job.file
        && !job.file.is_empty()
        && (check_workflow == job.file
            || check_workflow
                .strip_suffix(job.file)
                .is_some_and(|dir| dir.ends_with('/')))
}

fn followed_by(check: &str, name: &str, opens: &str) -> bool {
    !name.is_empty()
        && check
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(opens))
            .is_some_and(|rest| !rest.trim().is_empty())
}

fn fits(rule: Rule, check: &str, job: &Parts<'_>) -> bool {
    match rule {
        Rule::Name => !job.job.is_empty() && check == job.job,
        Rule::Qualified => !job.workflow.is_empty() && check == job.display,
        Rule::Key => !job.key.is_empty() && check == job.key,
        Rule::MatrixLeg => {
            check.ends_with(')')
                && (followed_by(check, job.job, " (")
                    || (!job.workflow.is_empty() && followed_by(check, job.display, " (")))
        }
        Rule::CalledJob => {
            followed_by(check, job.job, " / ")
                || (!job.workflow.is_empty() && followed_by(check, job.display, " / "))
        }
    }
}

/// The local job a GitHub check with this name and workflow name (may be
/// empty) is about. See the module documentation for the rules.
pub fn match_check(check_name: &str, check_workflow: &str, jobs: &[LocalJob<'_>]) -> Match {
    let check = check_name.trim();
    let check_workflow = check_workflow.trim();
    if check.is_empty() {
        return Match::None;
    }
    let candidates: Vec<(usize, Parts<'_>)> = jobs
        .iter()
        .map(parts)
        .enumerate()
        .filter(|(_, job)| same_workflow(check_workflow, job))
        .collect();
    for rule in Rule::ALL {
        let hits: Vec<usize> = candidates
            .iter()
            .filter(|(_, job)| fits(rule, check, job))
            .map(|(index, _)| *index)
            .collect();
        match hits.as_slice() {
            [] => continue,
            [one] => return Match::One(*one, rule),
            _ => return Match::Ambiguous(hits),
        }
    }
    Match::None
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOBS: &[LocalJob<'static>] = &[
        LocalJob {
            job_id: "ci.yml/lint",
            name: "CI / lint",
        },
        LocalJob {
            job_id: "ci.yml/test",
            name: "CI / Unit tests",
        },
        LocalJob {
            job_id: "ci.yml/matrix",
            name: "CI / test",
        },
        LocalJob {
            job_id: "ci.yml/call",
            name: "CI / build",
        },
        LocalJob {
            job_id: "release.yml/lint",
            name: "Release / lint",
        },
        LocalJob {
            job_id: "nightly.yml/e2e",
            name: "nightly.yml / e2e",
        },
        LocalJob {
            job_id: "ci.yml/dyn",
            name: "CI / run ${{ matrix.os }}",
        },
    ];

    fn found(name: &str, workflow: &str) -> Option<(&'static str, Rule)> {
        match match_check(name, workflow, JOBS) {
            Match::One(index, rule) => Some((JOBS[index].job_id, rule)),
            _ => None,
        }
    }

    #[test]
    fn exact_names() {
        assert_eq!(found("Unit tests", "CI"), Some(("ci.yml/test", Rule::Name)));
        assert_eq!(found("Unit tests", ""), Some(("ci.yml/test", Rule::Name)));
        assert_eq!(
            found("  Unit tests ", " CI "),
            Some(("ci.yml/test", Rule::Name))
        );
        // The same job name in two workflows: the workflow decides.
        assert_eq!(found("lint", "CI"), Some(("ci.yml/lint", Rule::Name)));
        assert_eq!(
            found("lint", "Release"),
            Some(("release.yml/lint", Rule::Name))
        );
    }

    #[test]
    fn without_a_workflow_a_shared_name_is_ambiguous() {
        assert_eq!(match_check("lint", "", JOBS), Match::Ambiguous(vec![0, 4]));
        // A workflow nobody has locally matches nothing.
        assert_eq!(match_check("lint", "Deploy", JOBS), Match::None);
    }

    #[test]
    fn workflow_qualified_names() {
        assert_eq!(
            found("CI / Unit tests", ""),
            Some(("ci.yml/test", Rule::Qualified))
        );
        assert_eq!(
            found("Release / lint", ""),
            Some(("release.yml/lint", Rule::Qualified))
        );
        assert_eq!(
            found("CI / lint", "CI"),
            Some(("ci.yml/lint", Rule::Qualified))
        );
    }

    #[test]
    fn job_keys() {
        // The job is called `Unit tests`; a check named by its key still
        // finds it, after the name rules.
        assert_eq!(found("call", "CI"), Some(("ci.yml/call", Rule::Key)));
        // `test` is the *name* of ci.yml/matrix and the *key* of
        // ci.yml/test: the name wins.
        assert_eq!(found("test", "CI"), Some(("ci.yml/matrix", Rule::Name)));
    }

    #[test]
    fn matrix_legs() {
        assert_eq!(
            found("test (ubuntu, 18)", "CI"),
            Some(("ci.yml/matrix", Rule::MatrixLeg))
        );
        assert_eq!(
            found("CI / test (ubuntu, 18)", ""),
            Some(("ci.yml/matrix", Rule::MatrixLeg))
        );
        assert_eq!(
            found("Unit tests (3.12)", "CI"),
            Some(("ci.yml/test", Rule::MatrixLeg))
        );
        // Not a leg: no closing bracket, nothing in front of it, another name.
        assert_eq!(found("test (ubuntu", "CI"), None);
        assert_eq!(found("tests (ubuntu)", "CI"), None);
        assert_eq!(found("testing", "CI"), None);
        assert_eq!(found("test-python", "CI"), None);
    }

    #[test]
    fn jobs_of_a_called_workflow() {
        assert_eq!(
            found("build / compile", "CI"),
            Some(("ci.yml/call", Rule::CalledJob))
        );
        assert_eq!(
            found("build / compile (arm64)", "CI"),
            Some(("ci.yml/call", Rule::CalledJob))
        );
        assert_eq!(found("build / ", "CI"), None);
    }

    #[test]
    fn workflow_without_a_name() {
        for workflow in ["nightly.yml", ".github/workflows/nightly.yml", ""] {
            assert_eq!(
                found("e2e", workflow),
                Some(("nightly.yml/e2e", Rule::Name)),
                "{workflow:?}"
            );
        }
        assert_eq!(found("e2e", "not-nightly.yml"), None);
        assert_eq!(found("e2e", "CI"), None);
    }

    #[test]
    fn never_a_guess() {
        assert_eq!(found("", "CI"), None);
        assert_eq!(found("unit tests", "CI"), None, "case matters");
        assert_eq!(found("deploy", "CI"), None);
        // An expression in the local name: GitHub shows the expanded text.
        assert_eq!(found("run ubuntu-latest", "CI"), None);
        assert_eq!(match_check("lint", "CI", &[]), Match::None);
        // A leg-shaped name that fits two jobs is nobody's.
        let twins = [
            LocalJob {
                job_id: "a.yml/x",
                name: "A / test",
            },
            LocalJob {
                job_id: "b.yml/y",
                name: "B / test",
            },
        ];
        assert_eq!(
            match_check("test (1)", "", &twins),
            Match::Ambiguous(vec![0, 1])
        );
        assert_eq!(
            match_check("test (1)", "B", &twins),
            Match::One(1, Rule::MatrixLeg)
        );
    }
}
