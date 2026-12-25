//! Handoff to GitHub — owned by **plan 05**.
//!
//! The building blocks, each usable on its own:
//!
//! | Module | Purpose |
//! |---|---|
//! | [`records`] | the `handoffs` and `pr_checks` tables: what may be pushed, and what GitHub answered |
//! | [`github`] | `git push` of one exact commit, and `gh` for PRs, checks and merges |
//! | [`body`] | title and Markdown body of the batch PR and of a regular-path PR |
//! | [`flow`] | the steps above in one call each: [`submit`] and [`follow`] |
//! | [`orchestrate`] | the glue: [`step`] (ready batch → PR, unknown → regular PR, GitHub's answer → queue), [`retry`], [`split`] |
//! | [`gate`] | the decision of the pre-push hook: is this push a recorded handoff |
//! | [`hook`] | the `pre-push` script and its installation |
//! | [`workflows`] | which GitHub workflow triggers a batch would start |
//! | [`doctor`] | the `git land doctor` checks of this plan |
//!
//! # Order of a handoff
//!
//! The orchestration (ready batch → PR → poll → merge, the regular path,
//! `retry`, `split`) is thin glue over these and must keep this order:
//!
//! 1. [`record_handoff`] — remote, branch, exact commit. Nothing passes the
//!    gate without it.
//! 2. [`GitHub::push`] — an ordinary push, checked by the gate.
//! 3. [`GitHub::ensure_pr`] with [`body::batch_pr`] or
//!    [`body::regular_pr`], then [`set_pr`].
//! 4. [`GitHub::checks`] until [`github::Checks::rollup`] is decided;
//!    [`record_checks`] stores the per-job answers.
//! 5. [`GitHub::merge`], then [`set_status`].
//!
//! Every step can be repeated after a crash without doing anything twice.
//! [`submit`] does steps 1 to 3 and [`follow`] steps 4 and 5.
//!
//! Two seams are wired into plan 01's commands: [`install_hook`] is called
//! by `git land init`, [`DOCTOR_CHECKS`] is run by `git land doctor`.

pub mod body;
pub mod doctor;
pub mod flow;
pub mod gate;
pub mod github;
pub mod hook;
pub mod orchestrate;
pub mod records;
pub mod workflows;

use crate::commands::doctor::DoctorCheck;
use crate::context::Context;
use crate::error::Result;
use crate::state::db::Migration;

pub use flow::{follow, submit, Progress};
pub use github::{
    CheckRun, CheckStatus, Checks, EnsuredPr, ExpectedCheck, GhError, GitHub, MergeOptions,
    MergeOutcome, NewPr, PrFilter, PrState, PullRequest, PushOutcome, Rollup,
};
pub use orchestrate::{
    has_open_work, open_work, retry, split, step, step_paced, step_with, undecided_batch, OpenWork,
    RetryReport, SplitReport, StepReport, Undecided,
};
pub use records::{
    average_run_seconds, checks_for, checks_for_batch, find_handoff, get_handoff,
    handoffs_for_batch, handoffs_for_ref, handoffs_with_status, open_handoffs, record_checks,
    record_handoff, set_pr, set_status, Handoff, HandoffKind, HandoffStatus, NewHandoff,
    StoredCheck,
};

/// Tables owned by this module. Registered in
/// [`crate::state::db::REGISTRY`].
pub const MIGRATIONS: &[Migration] = records::MIGRATIONS;

/// Extra `git land doctor` checks: gh present and authenticated, hook
/// installed and current, workflow double-run warning.
pub const DOCTOR_CHECKS: &[DoctorCheck] = &[
    doctor::check_gh,
    doctor::check_hook,
    doctor::check_workflows,
];

/// What [`install_hook`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookInstall {
    /// The hook was written or updated.
    Installed,
    /// The hook was already in place, exactly as this binary writes it.
    AlreadyInstalled,
    /// Hook installation does not exist. Kept for the callers that match
    /// on it; not returned any more.
    NotAvailable,
}

/// Install the pre-push hook. Idempotent. Coarse form of
/// [`hook::install`], which also says where the hook is and what happened
/// to a hook that was already there.
pub fn install_hook(ctx: &Context) -> Result<HookInstall> {
    hook::install(ctx).map(|done| done.outcome())
}
