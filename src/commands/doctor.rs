//! `git land doctor` — check that the tools the flow depends on are present
//! and usable, and print their versions. Exits non-zero when a required
//! one is missing or broken.
//!
//! A check is a function `fn(&Context) -> Vec<Finding>`. The core checks
//! are listed in [`CORE_CHECKS`]; plan 05 appends its own to
//! [`crate::handoff::DOCTOR_CHECKS`], which is already run from here.

use std::ffi::OsStr;
use std::process::{Command, ExitCode, Stdio};

use crate::context::Context;
use crate::error::{one_line, Result};
use crate::exit;
use crate::worktree;

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Present and usable.
    Ok,
    /// Works, but something deserves attention. Does not fail the command.
    Warn,
    /// A required thing is missing or unusable. Fails the command.
    Fail,
}

/// One line of doctor output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// What was checked, e.g. `docker`.
    pub name: String,
    pub level: Level,
    /// Version on success, otherwise what is wrong and how to fix it.
    pub detail: String,
}

impl Finding {
    pub fn ok(name: &str, detail: impl Into<String>) -> Self {
        Finding::new(name, Level::Ok, detail)
    }

    pub fn warn(name: &str, detail: impl Into<String>) -> Self {
        Finding::new(name, Level::Warn, detail)
    }

    pub fn fail(name: &str, detail: impl Into<String>) -> Self {
        Finding::new(name, Level::Fail, detail)
    }

    fn new(name: &str, level: Level, detail: impl Into<String>) -> Self {
        Finding {
            name: name.to_string(),
            level,
            detail: one_line(&detail.into()),
        }
    }
}

/// A doctor check. Returns one finding or several.
pub type DoctorCheck = fn(&Context) -> Vec<Finding>;

/// The checks of plan 01, in output order.
pub const CORE_CHECKS: &[DoctorCheck] = &[
    check_git,
    check_clone,
    check_docker,
    check_act,
    check_engine,
];

pub fn run(ctx: &Context) -> Result<ExitCode> {
    let findings: Vec<Finding> = CORE_CHECKS
        .iter()
        .chain(crate::handoff::DOCTOR_CHECKS)
        .flat_map(|check| check(ctx))
        .collect();

    let width = findings.iter().map(|f| f.name.len()).max().unwrap_or(0);
    for finding in &findings {
        let tag = match finding.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        println!("{tag}  {:width$}  {}", finding.name, finding.detail);
    }

    let failed = findings.iter().filter(|f| f.level == Level::Fail).count();
    if failed > 0 {
        eprintln!("git-land: doctor found {failed} problem(s)");
        Ok(ExitCode::from(exit::FAILED))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

/// The verdict engine's own notes (platform map, runner images, actrc, secrets
/// files). A problem here means checks come back unknown, not that the
/// toolchain is broken, so the worst level shown is a warning.
fn check_engine(ctx: &Context) -> Vec<Finding> {
    use crate::engine::doctor::Level as EngineLevel;
    crate::engine::doctor::notes(ctx)
        .into_iter()
        .map(|note| match note.level {
            EngineLevel::Ok => Finding::ok(&note.name, note.detail),
            EngineLevel::Warn | EngineLevel::Fail => Finding::warn(&note.name, note.detail),
        })
        .collect()
}

/// The outcome of starting a tool once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Ran and exited 0; the first line of its output.
    Ok(String),
    /// The program does not exist (not on PATH, or no file at the path).
    NotFound,
    /// It exists but did not work; one line saying why.
    Failed(String),
}

/// Run `program args...` and report what happened. Never fails; the caller
/// turns the [`Probe`] into a [`Finding`].
pub fn probe<S: AsRef<OsStr>>(program: impl AsRef<OsStr>, args: &[S]) -> Probe {
    let output = Command::new(program.as_ref())
        .args(args)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let stdout = one_line(&String::from_utf8_lossy(&output.stdout));
            if stdout.is_empty() {
                // Some tools print their version on stderr.
                Probe::Ok(one_line(&String::from_utf8_lossy(&output.stderr)))
            } else {
                Probe::Ok(stdout)
            }
        }
        Ok(output) => {
            let stderr = one_line(&String::from_utf8_lossy(&output.stderr));
            let status = match output.status.code() {
                Some(code) => format!("exit {code}"),
                None => "killed by a signal".to_string(),
            };
            if stderr.is_empty() {
                Probe::Failed(status)
            } else {
                Probe::Failed(format!("{status}: {stderr}"))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Probe::NotFound,
        Err(err) => Probe::Failed(err.to_string()),
    }
}

fn check_git(ctx: &Context) -> Vec<Finding> {
    vec![match ctx.git().version() {
        Ok(version) => Finding::ok("git", version),
        Err(err) => Finding::fail("git", err.to_string()),
    }]
}

/// Kinds of clones in which checks or batches lack something. Silent for an
/// ordinary one.
fn check_clone(ctx: &Context) -> Vec<Finding> {
    let git = ctx.shared_git();
    let mut findings = Vec::new();
    if worktree::is_partial_clone(&git) {
        findings.push(Finding::warn(
            "partial clone",
            format!(
                "files that are not on this machine cannot be checked or merged; {}",
                worktree::PARTIAL_CLONE_HELP
            ),
        ));
    }
    if ctx.repo.common_dir.join("shallow").is_file() {
        findings.push(Finding::warn(
            "shallow clone",
            "checks work, but a branch whose common history with the target is cut off cannot be merged into a batch; `git fetch --unshallow` completes it",
        ));
    }
    let tracked = |pattern: &str| {
        git.run(["ls-tree", "-r", "HEAD"])
            .is_ok_and(|text| text.lines().any(|line| line.starts_with(pattern)))
    };
    if tracked("160000 ") {
        findings.push(Finding::warn(
            "submodules",
            "local checks do not fill submodules in: a commit whose workflows or scripts mention submodules is unknown and goes to GitHub on its own",
        ));
    }
    let uses_lfs = git
        .run_unchecked([
            "grep",
            "--quiet",
            "filter=lfs",
            "HEAD",
            "--",
            "*.gitattributes",
        ])
        .is_ok_and(|output| output.success());
    if uses_lfs && !matches!(probe("git", &["lfs", "version"]), Probe::Ok(_)) {
        findings.push(Finding::warn(
            "git lfs",
            "the repository uses Git LFS and `git lfs` is not installed: checks see pointer files instead of the content",
        ));
    }
    findings
}

fn check_docker(_ctx: &Context) -> Vec<Finding> {
    let client = match probe("docker", &["--version"]) {
        Probe::Ok(version) => version,
        Probe::NotFound => {
            return vec![Finding::fail(
                "docker",
                "`docker` was not found on PATH; act needs Docker to run jobs",
            )]
        }
        Probe::Failed(why) => {
            return vec![Finding::fail(
                "docker",
                format!("`docker --version` failed ({why})"),
            )]
        }
    };
    // The client being installed is not enough: act needs a running daemon.
    vec![
        match probe("docker", &["info", "--format", "{{.ServerVersion}}"]) {
            Probe::Ok(server) => Finding::ok("docker", format!("{client}; daemon {server}")),
            Probe::NotFound => Finding::fail("docker", "`docker` disappeared from PATH"),
            Probe::Failed(why) => Finding::fail(
                "docker",
                format!("{client}; the daemon is not reachable ({why}); start Docker"),
            ),
        },
    ]
}

fn check_act(ctx: &Context) -> Vec<Finding> {
    let binary = ctx.act_binary();
    let shown = binary.display();
    vec![match probe(&binary, &["--version"]) {
        Probe::Ok(version) => Finding::ok("act", format!("{version} ({shown})")),
        Probe::NotFound => Finding::fail(
            "act",
            format!("`{shown}` was not found; install act or set act.binary"),
        ),
        Probe::Failed(why) => Finding::fail("act", format!("`{shown} --version` failed ({why})")),
    }]
}
