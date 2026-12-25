//! What `git land doctor` should say about the verdict engine's setup.
//! Plain data, so `commands/doctor.rs` can turn each note into one of its
//! findings without the engine depending on the command.

use std::process::{Command, Stdio};

use crate::context::Context;

use super::{plan, runner};

/// The `act` release the classifier's rules were recorded against.
pub const TESTED_ACT_VERSION: &str = "0.2.89";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    /// Works, but checks may come back unknown or behave unexpectedly.
    Warn,
    /// No check can give a verdict until this is fixed.
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// What was looked at, e.g. `act version`.
    pub name: String,
    pub level: Level,
    pub detail: String,
}

fn note(name: &str, level: Level, detail: impl Into<String>) -> Note {
    Note {
        name: name.to_string(),
        level,
        detail: detail.into(),
    }
}

/// The engine's view of the machine, for the current worktree.
pub fn notes(ctx: &Context) -> Vec<Note> {
    let mut out = Vec::new();
    match runner::act_version(&ctx.act_binary()) {
        Some(version) if version.ends_with(TESTED_ACT_VERSION) => out.push(note("act version", Level::Ok, version)),
        Some(version) => out.push(note(
            "act version",
            Level::Warn,
            format!("{version}; the verdict rules were recorded with act {TESTED_ACT_VERSION}, output this version words differently comes back unknown"),
        )),
        None => out.push(note("act version", Level::Fail, format!("cannot run `{} --version`", ctx.act_binary().display()))),
    }

    let settings = match plan::Settings::resolve(ctx, &ctx.repo.worktree_root) {
        Ok(settings) => settings,
        Err(err) => {
            out.push(note("act settings", Level::Fail, err.to_string()));
            return out;
        }
    };
    if let Some(problem) = &settings.actrc_problem {
        out.push(note(
            "actrc",
            Level::Fail,
            format!("{problem}; every job is unknown until it is removed"),
        ));
    }
    if settings.platforms.is_empty() {
        out.push(note(
            "runner images",
            Level::Fail,
            "no runner image is configured: add [act.platforms] to the config or `-P <label>=<image>` lines to .actrc; until then every job is unknown",
        ));
    }
    for (label, image) in &settings.platforms {
        let present = Command::new("docker")
            .args(["image", "inspect", "--format", "{{.Id}}", image])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let name = format!("runner image {label}");
        if present {
            out.push(note(&name, Level::Ok, image.clone()));
        } else if settings.pull {
            out.push(note(
                &name,
                Level::Warn,
                format!("{image} is not present locally; act will pull it on the first check"),
            ));
        } else {
            out.push(note(
                &name,
                Level::Warn,
                format!("{image} is not present locally (act.pull = false): `docker pull {image}` first, or the first check waits for the download"),
            ));
        }
    }
    if settings.pass_github_token {
        out.push(note(
            "GitHub token",
            Level::Warn,
            "act.pass_github_token = true: every job gets the token of the logged-in `gh` user, with that user's rights",
        ));
    } else {
        out.push(note(
            "GitHub token",
            Level::Ok,
            "blanked for local runs; jobs that use it are unknown",
        ));
    }
    for (key, file) in [
        ("act.secrets_file", &settings.secrets_file),
        ("act.vars_file", &settings.vars_file),
    ] {
        if let Some(file) = file {
            out.push(note(
                key,
                Level::Ok,
                format!(
                    "{} ({} names)",
                    file.display(),
                    if key.contains("secrets") {
                        settings.secrets.len()
                    } else {
                        settings.vars.len()
                    }
                ),
            ));
        }
    }
    match &settings.repository {
        Some(repository) => out.push(note("repository name", Level::Ok, repository.clone())),
        None => out.push(note(
            "repository name",
            Level::Warn,
            format!(
                "the URL of remote `{}` does not name a repository (owner/name): jobs that read github.repository in a condition are unknown",
                ctx.config.target.remote
            ),
        )),
    }
    if !ctx.config.act.cache {
        out.push(note(
            "result cache",
            Level::Warn,
            "act.cache = false: every check runs act again, also for a tree that was checked before",
        ));
    }
    match super::containers::leftovers(ctx) {
        Ok(names) if names.is_empty() => {}
        Ok(names) => out.push(note(
            "leftover containers",
            Level::Warn,
            format!(
                "{} leftover act container(s) from this repository: {} (a stopped check left them; the next check removes them, or `docker rm -f` them)",
                names.len(),
                names.join(", ")
            ),
        )),
        // Docker itself is another check's business.
        Err(_) => {}
    }
    if !ctx.config.act.machine_lock {
        out.push(note(
            "machine lock",
            Level::Warn,
            "act.machine_lock = false: two checks of workflows with the same name at the same time destroy each other's containers",
        ));
    }
    out
}
