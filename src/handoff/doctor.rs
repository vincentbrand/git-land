//! The `git land doctor` checks of plan 05.
//!
//! None of them fails the command: checking branches and assembling
//! batches works without `gh`, without a hook and without workflow files.
//! What is missing for the handoff is shown as a warning.
//!
//! Nothing here uses the network. Whether `gh` is logged in is answered
//! from its local configuration (`gh auth token`); that a token exists does
//! not prove GitHub still accepts it, and the finding says so.

use crate::commands::doctor::{probe, Finding, Probe};
use crate::context::Context;

use super::github::GitHub;
use super::hook::{self, HookScope, HookState, LOCAL_HOOK_NAME};
use super::workflows;

/// `gh` present and logged in.
pub fn check_gh(ctx: &Context) -> Vec<Finding> {
    let binary = ctx.gh_binary();
    let shown = binary.display();
    let version = match probe(&binary, &["--version"]) {
        Probe::Ok(version) => version,
        Probe::NotFound => {
            return vec![Finding::warn(
                "gh",
                format!(
                    "`{shown}` was not found; local checks work, but nothing can be handed to \
                     GitHub. Install the GitHub CLI or set handoff.gh_binary"
                ),
            )]
        }
        Probe::Failed(why) => {
            return vec![Finding::warn(
                "gh",
                format!("`{shown} --version` failed ({why}); nothing can be handed to GitHub"),
            )]
        }
    };
    vec![match GitHub::new(ctx).has_token() {
        Ok(true) => Finding::ok(
            "gh",
            format!("{version}; logged in (token present, not verified with GitHub)"),
        ),
        Ok(false) => Finding::warn(
            "gh",
            format!(
                "{version}; not logged in, so nothing can be handed to GitHub. Run `gh auth login`"
            ),
        ),
        Err(err) => Finding::warn("gh", format!("{version}; cannot ask for its login: {err}")),
    }]
}

/// The pre-push hook is installed and is the one this build writes.
pub fn check_hook(ctx: &Context) -> Vec<Finding> {
    let status = match hook::status(ctx) {
        Ok(status) => status,
        Err(err) => {
            return vec![Finding::warn(
                "hook",
                format!("cannot inspect the hooks: {err}"),
            )]
        }
    };
    let path = status.path.display();
    let mut findings = vec![match status.state {
        HookState::Current if status.scope == HookScope::External => Finding::warn(
            "hook",
            format!(
                "pre-push gate installed ({path}), but core.hooksPath points outside this \
                 repository: the hook runs for every repository using that directory (it does \
                 nothing in those without git-land state)"
            ),
        ),
        HookState::Current if status.shared => {
            Finding::ok("hook", format!("pre-push gate installed ({path})"))
        }
        HookState::Current => Finding::warn(
            "hook",
            format!(
                "pre-push gate installed ({path}), but core.hooksPath is relative: it covers \
                 this worktree only. Run `git land init` in every worktree"
            ),
        ),
        HookState::Missing if status.not_executable => Finding::warn(
            "hook",
            format!(
                "the pre-push gate at {path} is not executable, so git does not run it and \
                 pushes are not checked; run `git land init` to repair it"
            ),
        ),
        HookState::Missing => Finding::warn(
            "hook",
            format!("no pre-push gate ({path} does not exist); run `git land init`"),
        ),
        HookState::Outdated => Finding::warn(
            "hook",
            format!(
                "the pre-push gate at {path} was written by another git-land build; run \
                 `git land init` to update it"
            ),
        ),
        // `Chained` is no longer reported; a hook that only mentions the
        // gate is somebody else's hook.
        HookState::Chained | HookState::Foreign => Finding::warn(
            "hook",
            format!(
                "{path} is not the hook git-land installs, so the push gate is not in place \
                 (a hook that calls the gate itself is not verified and does not count). Run \
                 `git land init`: it keeps this hook as {LOCAL_HOOK_NAME} and runs it after \
                 the gate"
            ),
        ),
    }];
    if let Some(local) = &status.local_hook {
        if status.state == HookState::Current {
            findings.push(Finding::ok(
                "hook",
                format!("{} runs after the gate", local.display()),
            ));
        }
    }
    findings
}

/// Workflow triggers: a batch should start exactly one run per workflow.
pub fn check_workflows(ctx: &Context) -> Vec<Finding> {
    let dir = ctx.repo.worktree_root.join(&ctx.config.act.workflows);
    let prefix = &ctx.config.handoff.batch_branch_prefix;
    let target = &ctx.config.target.branch;

    let mut files: Vec<_> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext == "yml" || ext == "yaml")
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    if files.is_empty() {
        return vec![Finding::warn(
            "workflows",
            format!(
                "no workflow files in {}; GitHub would run nothing for a batch PR",
                dir.display()
            ),
        )];
    }

    let mut findings = Vec::new();
    let mut checked_by_github = false;
    for path in &files {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let analysed = std::fs::read_to_string(path)
            .map_err(|err| err.to_string())
            .and_then(|text| workflows::analyse(&text, prefix, target));
        match analysed {
            Ok(runs) => {
                checked_by_github |= runs.any();
                if runs.double() {
                    findings.push(Finding::warn(
                        "workflows",
                        format!(
                            "{name}: a batch would start two runs for the same commit, one for \
                             the push of `{prefix}*` and one for its PR into `{target}`. Limit \
                             `on.push.branches` to the long-lived branches"
                        ),
                    ));
                } else if runs.on_push && ctx.config.act.event == "pull_request" {
                    findings.push(Finding::warn(
                        "workflows",
                        format!(
                            "{name}: runs for the push of `{prefix}*` but not for a pull request into `{target}`, \
                             so GitHub runs it for a batch and a local check does not: green \
                             here says nothing about it. Add `pull_request` to its triggers"
                        ),
                    ));
                }
            }
            Err(why) => findings.push(Finding::warn(
                "workflows",
                format!("{name}: cannot read the triggers ({why})"),
            )),
        }
    }
    if !checked_by_github {
        findings.push(Finding::warn(
            "workflows",
            format!(
                "no workflow runs for a PR into `{target}` or a push of `{prefix}*`; GitHub \
                 would never check a batch"
            ),
        ));
    }
    if findings.is_empty() {
        findings.push(Finding::ok(
            "workflows",
            format!(
                "{} workflow file(s); a batch starts at most one run per workflow",
                files.len()
            ),
        ));
    }
    findings
}
