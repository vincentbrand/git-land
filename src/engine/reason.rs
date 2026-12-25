//! Reason categories: the stable, machine-readable half of every reason.
//!
//! A [`crate::engine::JobResult`] carries its reason as one string
//! `"<code>: <text for people>"`. The code is one of [`ALL`]; read it with
//! [`crate::engine::JobResult::reason_code`]. Codes never change meaning;
//! new ones are appended.

/// One reason category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Category {
    pub code: &'static str,
    /// A condition of the machine or the moment (Docker down, timeout, a
    /// colliding run), not of the job. Such a job must never go on the
    /// skip list (plan 06), and a check containing one is not cached.
    pub infrastructure: bool,
    /// The same inputs give the same answer, so the result may be cached.
    /// Always false for infrastructure.
    pub deterministic: bool,
}

const fn det(code: &'static str) -> Category {
    Category {
        code,
        infrastructure: false,
        deterministic: true,
    }
}

const fn infra(code: &'static str) -> Category {
    Category {
        code,
        infrastructure: true,
        deterministic: false,
    }
}

/// Neither: not the machine's fault as far as anyone can tell, but not
/// trusted to repeat either. Not cached, may be skip-listed.
const fn odd(code: &'static str) -> Category {
    Category {
        code,
        infrastructure: false,
        deterministic: false,
    }
}

pub const STEP_FAILED: &str = "step-failed";
pub const NOT_APPLICABLE: &str = "not-applicable";
pub const UNSUPPORTED_RUNNER: &str = "unsupported-runner";
pub const RUNNER_UNRESOLVED: &str = "runner-unresolved";
pub const NO_PLATFORM_MAP: &str = "no-platform-map";
pub const MISSING_SECRET: &str = "missing-secret";
pub const OIDC: &str = "oidc";
pub const AMBIGUOUS_JOB: &str = "ambiguous-job";
pub const REUSABLE_REMOTE: &str = "reusable-remote";
pub const REUSABLE_UNSUPPORTED: &str = "reusable-unsupported";
pub const WORKFLOW_UNREADABLE: &str = "workflow-unreadable";
pub const UNSUPPORTED_ACTRC: &str = "unsupported-actrc";
pub const PREFLIGHT_OVERRIDE: &str = "preflight-override";
pub const WORKFLOW_INVALID: &str = "workflow-invalid";
pub const NO_JOBS_FOR_EVENT: &str = "no-jobs-for-event";
pub const DRY_RUN: &str = "dry-run";
pub const UNRECOGNISED_OUTPUT: &str = "unrecognised-output";
pub const EXIT_CODE_MISMATCH: &str = "exit-code-mismatch";
pub const UNEXPECTED_JOB: &str = "unexpected-job";
pub const UPSTREAM_NOT_GREEN: &str = "upstream-not-green";
pub const SKIPPED_BY_CONDITION: &str = "skipped-by-condition";
pub const NO_RESULT: &str = "no-result";
pub const PARTIAL_MATRIX: &str = "partial-matrix";
pub const FAILURE_UNCLASSIFIED: &str = "failure-unclassified";
pub const ACT_LIMITATION: &str = "act-limitation";
/// The job reads `github.*` context that is not the same locally as on
/// GitHub in a place where it decides what runs.
pub const UNTRUSTED_CONTEXT: &str = "untrusted-context";
/// Listed in `act.not_local`.
pub const NOT_LOCAL: &str = "not-local";
/// The commit uses submodules, and the checkout does not have them.
pub const SUBMODULES_MISSING: &str = "submodules-missing";
/// On a green job: an earlier run of the same tree was red here. The
/// result is real but is not kept (see `cache`).
pub const FLAKY: &str = "flaky";
pub const STEP_TIMEOUT: &str = "step-timeout";
pub const TIMEOUT: &str = "timeout";
pub const ACT_FATAL: &str = "act-fatal";
pub const ACT_CRASHED: &str = "act-crashed";
pub const ACT_NOT_RUNNABLE: &str = "act-not-runnable";
pub const CANCELLED: &str = "cancelled";
pub const CONTAINER_KILLED: &str = "container-killed";
pub const ACTION_DOWNLOAD_FAILED: &str = "action-download-failed";
pub const INFRA_DOCKER_UNAVAILABLE: &str = "infra-docker-unavailable";
pub const INFRA_IMAGE_PULL_FAILED: &str = "infra-image-pull-failed";
pub const INFRA_CONTAINER_CONFLICT: &str = "infra-container-conflict";
pub const INFRA_SETUP_FAILED: &str = "infra-setup-failed";
/// The jobs ended, then act could not remove its containers.
pub const INFRA_CLEANUP_FAILED: &str = "infra-cleanup-failed";
/// Another act run on this machine held the machine lock for too long.
pub const INFRA_MACHINE_LOCK_TIMEOUT: &str = "infra-machine-lock-timeout";

/// Every category the engine produces.
pub const ALL: &[Category] = &[
    // red
    det(STEP_FAILED),
    // neutral: skipped by its own `if:` with `act.if_skipped = "not-applicable"`
    det(NOT_APPLICABLE),
    // unknown, from the workflow files alone (preflight)
    det(UNSUPPORTED_RUNNER),
    det(RUNNER_UNRESOLVED),
    det(NO_PLATFORM_MAP),
    det(MISSING_SECRET),
    det(OIDC),
    det(AMBIGUOUS_JOB),
    det(REUSABLE_REMOTE),
    det(REUSABLE_UNSUPPORTED),
    det(WORKFLOW_UNREADABLE),
    det(UNSUPPORTED_ACTRC),
    // unknown, from the skip list or drift demotion (plan 06). Applied
    // after the cache, so it is never stored.
    odd(PREFLIGHT_OVERRIDE),
    // unknown, from the run as a whole
    det(WORKFLOW_INVALID),
    det(NO_JOBS_FOR_EVENT),
    odd(DRY_RUN),
    odd(UNRECOGNISED_OUTPUT),
    odd(EXIT_CODE_MISMATCH),
    odd(UNEXPECTED_JOB),
    // unknown, per job
    det(UPSTREAM_NOT_GREEN),
    det(SKIPPED_BY_CONDITION),
    odd(NO_RESULT),
    odd(PARTIAL_MATRIX),
    odd(FAILURE_UNCLASSIFIED),
    det(ACT_LIMITATION),
    det(UNTRUSTED_CONTEXT),
    det(NOT_LOCAL),
    det(SUBMODULES_MISSING),
    odd(FLAKY),
    odd(STEP_TIMEOUT),
    // infrastructure
    infra(TIMEOUT),
    infra(ACT_FATAL),
    infra(ACT_CRASHED),
    infra(ACT_NOT_RUNNABLE),
    infra(CANCELLED),
    infra(CONTAINER_KILLED),
    infra(ACTION_DOWNLOAD_FAILED),
    infra(INFRA_DOCKER_UNAVAILABLE),
    infra(INFRA_IMAGE_PULL_FAILED),
    infra(INFRA_CONTAINER_CONFLICT),
    infra(INFRA_SETUP_FAILED),
    infra(INFRA_MACHINE_LOCK_TIMEOUT),
    infra(INFRA_CLEANUP_FAILED),
];

/// The category of `code`, `None` for a code the engine does not produce.
pub fn category(code: &str) -> Option<Category> {
    ALL.iter().copied().find(|category| category.code == code)
}

/// The interned form of a known code.
pub fn intern(code: &str) -> Option<&'static str> {
    category(code).map(|category| category.code)
}

/// True for reasons that describe the machine or the moment, not the job:
/// such a job must not go on the skip list. Unknown codes are not
/// infrastructure.
pub fn reason_is_infrastructure(code: &str) -> bool {
    category(code).is_some_and(|category| category.infrastructure)
}

/// True when a result with this reason may be cached. Unknown codes are
/// not cached.
pub fn reason_is_deterministic(code: &str) -> bool {
    category(code).is_some_and(|category| category.deterministic)
}

/// Split `"<code>: <text>"`. The code is only recognised when it is one of
/// [`ALL`], so free text that happens to contain a colon has no code.
pub fn split(reason: &str) -> (Option<&'static str>, &str) {
    let (head, tail) = match reason.split_once(':') {
        Some((head, tail)) => (head, tail.trim_start()),
        None => (reason, ""),
    };
    match intern(head.trim()) {
        Some(code) => (Some(code), tail),
        None => (None, reason),
    }
}

/// `"<code>: <text>"`, or just the code when there is nothing to add.
pub fn format(code: &str, text: &str) -> String {
    let text = crate::error::one_line(text);
    if text.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_well_formed() {
        for (index, category) in ALL.iter().enumerate() {
            assert!(
                category
                    .code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{}",
                category.code
            );
            assert!(
                !(category.infrastructure && category.deterministic),
                "{}",
                category.code
            );
            assert!(
                ALL[index + 1..]
                    .iter()
                    .all(|other| other.code != category.code),
                "duplicate {}",
                category.code
            );
        }
    }

    #[test]
    fn split_and_format_round_trip() {
        let text = format(TIMEOUT, "act ran longer than 30 minutes\nsecond line");
        assert_eq!(text, "timeout: act ran longer than 30 minutes");
        assert_eq!(
            split(&text),
            (Some(TIMEOUT), "act ran longer than 30 minutes")
        );
        assert_eq!(split("timeout"), (Some(TIMEOUT), ""));
        assert_eq!(split("docker: not there"), (None, "docker: not there"));
        assert_eq!(split("free text"), (None, "free text"));
        assert_eq!(format(OIDC, ""), "oidc");
    }

    #[test]
    fn infrastructure_is_never_cached_or_skip_listed() {
        for code in [
            TIMEOUT,
            ACT_FATAL,
            INFRA_DOCKER_UNAVAILABLE,
            CONTAINER_KILLED,
        ] {
            assert!(reason_is_infrastructure(code), "{code}");
            assert!(!reason_is_deterministic(code), "{code}");
        }
        for code in [UNSUPPORTED_RUNNER, MISSING_SECRET, STEP_FAILED] {
            assert!(!reason_is_infrastructure(code), "{code}");
            assert!(reason_is_deterministic(code), "{code}");
        }
        assert!(!reason_is_infrastructure("made-up"));
        assert!(!reason_is_deterministic("made-up"));
    }
}
