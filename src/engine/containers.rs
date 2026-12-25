//! Containers `act` left behind.
//!
//! A run that ends normally removes its containers itself (`--rm`). A
//! run that is stopped (timeout, signal, a killed git-land) may not: act
//! is told to stop while a container is being created or started, or is
//! killed outright, and the container lives on with nothing that would
//! ever end it. Two lines of defence:
//!
//! 1. [`sweep_run`], after every stopped run: look for the containers of
//!    exactly this run, repeatedly for a bounded time, because one that
//!    was being created when act went away appears late.
//! 2. [`sweep_repository`], before every run and at worker recovery:
//!    remove the containers of earlier runs of this repository whose
//!    scratch checkout is gone or whose git-land process is dead.
//!    [`leftovers`] lists them without removing (for `git land doctor`).
//!
//! # What proves that a container is ours
//!
//! act names containers after workflow and job only, so the name proves
//! nothing: another repository on this machine may run a workflow of the
//! same name right now. What ties a container to one run is the directory
//! act ran in, which is unique per run (a scratch checkout): act mounts
//! the workspace volume at that host path and makes it the container's
//! working directory. A container is taken for a run only when one of
//! its mount destinations or its working directory **is** that directory;
//! a service container only when its name extends the name of a job
//! container proven that way. Nothing else is ever removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::context::Context;

/// How long a stopped run is swept for, in seconds (default 25).
pub const ENV_SWEEP_SECONDS: &str = "GIT_LAND_ACT_SWEEP_SECONDS";
const DEFAULT_SWEEP: Duration = Duration::from_secs(25);
/// Pause between two passes.
const PASS_INTERVAL: Duration = Duration::from_millis(750);
/// Consecutive passes that find nothing before the run counts as clean
/// (with the pauses: about three seconds in which nothing appeared).
const CLEAN_PASSES: usize = 4;
/// The same after a timeout, while no container has been seen at all: they
/// may still be on their way. On a cold Docker they took more than three
/// seconds after act was gone.
const PATIENT_PASSES: usize = 12;
/// One `docker` call gets this long.
const DOCKER_TIMEOUT: Duration = Duration::from_secs(10);

/// One `act-*` container and the paths that say whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    /// Mount destinations and the working directory.
    pub paths: Vec<String>,
}

/// Run `docker` with `args`; `Err` with one line on any failure.
fn docker(args: &[&str]) -> Result<String, String> {
    let mut child = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("cannot run docker: {err}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < DOCKER_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`docker {}` did not answer within {}s",
                    args.first().copied().unwrap_or(""),
                    DOCKER_TIMEOUT.as_secs()
                ));
            }
            Err(err) => return Err(format!("cannot wait for docker: {err}")),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("cannot read docker's output: {err}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "`docker {}` failed: {}",
            args.first().copied().unwrap_or(""),
            crate::error::one_line(&String::from_utf8_lossy(&output.stderr))
        ))
    }
}

/// Every `act-*` container, running or not, with its paths. `Err` when
/// the list itself cannot be had; a container that vanishes between the
/// list and its inspection is simply not in the result.
pub fn list() -> Result<Vec<Container>, String> {
    let names = docker(&[
        "ps",
        "-a",
        "--filter",
        "name=^act-",
        "--format",
        "{{.Names}}",
    ])?;
    let mut found = Vec::new();
    for name in names
        .lines()
        .map(str::trim)
        .filter(|name| name.starts_with("act-"))
    {
        let Ok(text) = docker(&[
            "inspect",
            "--type",
            "container",
            "--format",
            "{{.Config.WorkingDir}}\n{{range .Mounts}}{{.Destination}}\n{{end}}",
            name,
        ]) else {
            continue;
        };
        found.push(Container {
            name: name.to_string(),
            paths: text
                .lines()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect(),
        });
    }
    Ok(found)
}

/// macOS shows `/tmp/x` and `/private/tmp/x` for the same directory.
fn plain(path: &str) -> &str {
    let path = path.strip_prefix("/private").unwrap_or(path);
    path.strip_suffix('/').unwrap_or(path)
}

/// The containers of `all` that belong to the run in `workdir`: the job
/// containers proven by a path, and the service containers named after
/// one of those.
fn of_run<'a>(all: &'a [Container], workdir: &str) -> Vec<&'a Container> {
    let jobs: Vec<&Container> = all
        .iter()
        .filter(|container| {
            container
                .paths
                .iter()
                .any(|path| plain(path) == plain(workdir))
        })
        .collect();
    all.iter()
        .filter(|container| {
            jobs.iter().any(|job| {
                job.name == container.name
                    || container
                        .name
                        .strip_prefix(job.name.as_str())
                        .is_some_and(|rest| rest.starts_with('-'))
            })
        })
        .collect()
}

/// Remove one container with its volumes. act's two named volumes (the
/// container's name, and that plus `-env`) go too; they may not exist.
fn remove(name: &str) -> Result<(), String> {
    docker(&["rm", "-f", "-v", name])?;
    let _ = docker(&["volume", "rm", "-f", name, &format!("{name}-env")]);
    Ok(())
}

/// What [`sweep_run`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Names of the containers that were removed.
    pub removed: Vec<String>,
    /// Enough consecutive passes found nothing: the run left nothing.
    pub confirmed_clean: bool,
    /// The last thing Docker refused, when the state is not confirmed.
    pub problem: Option<String>,
    pub passes: usize,
}

impl Sweep {
    /// One line for the check's log.
    pub fn describe(&self) -> String {
        let removed = if self.removed.is_empty() {
            "no container was left".to_string()
        } else {
            format!(
                "removed {} leftover container(s): {}",
                self.removed.len(),
                self.removed.join(", ")
            )
        };
        if self.confirmed_clean {
            format!("{removed} ({} passes)", self.passes)
        } else {
            format!(
                "{removed}; NOT CONFIRMED CLEAN after {} passes: {}",
                self.passes,
                self.problem
                    .as_deref()
                    .unwrap_or("containers kept appearing")
            )
        }
    }
}

fn sweep_budget() -> Duration {
    std::env::var(ENV_SWEEP_SECONDS)
        .ok()
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map_or(DEFAULT_SWEEP, Duration::from_secs_f64)
}

/// After a run in `workdir` was stopped: remove its containers, looking
/// again and again until [`CLEAN_PASSES`] passes in a row found none, at
/// most for the sweep budget. A pass that Docker fails does not count as
/// clean. Call it when act and its process group are gone, so nothing
/// creates a container any more except a request already under way.
/// `patient`: nobody is waiting at the keyboard, look longer
/// ([`PATIENT_PASSES`]).
pub fn sweep_run(workdir: &Path, patient: bool) -> Sweep {
    let mut sweep = Sweep::default();
    let Some(workdir) = workdir.to_str() else {
        sweep.problem = Some("the checkout's path is not valid UTF-8".to_string());
        return sweep;
    };
    let budget = sweep_budget();
    let started = Instant::now();
    let mut clean = 0;
    let mut failures_in_a_row = 0;
    loop {
        sweep.passes += 1;
        match list() {
            Ok(all) => {
                failures_in_a_row = 0;
                let mut found = false;
                for container in of_run(&all, workdir) {
                    found = true;
                    match remove(&container.name) {
                        Ok(()) => sweep.removed.push(container.name.clone()),
                        Err(problem) => sweep.problem = Some(problem),
                    }
                }
                if found {
                    clean = 0;
                } else {
                    clean += 1;
                }
            }
            Err(problem) => {
                clean = 0;
                failures_in_a_row += 1;
                sweep.problem = Some(problem);
            }
        }
        let enough = if patient && sweep.removed.is_empty() {
            PATIENT_PASSES
        } else {
            CLEAN_PASSES
        };
        if clean >= enough {
            sweep.confirmed_clean = true;
            sweep.problem = None;
            break;
        }
        // Docker is not there at all: waiting changes nothing.
        if failures_in_a_row >= CLEAN_PASSES || started.elapsed() >= budget {
            break;
        }
        std::thread::sleep(PASS_INTERVAL);
    }
    sweep.removed.sort();
    sweep.removed.dedup();
    sweep
}

/// The scratch checkout a container path points into, when it is one of
/// this repository's: `<state>/worktrees/<name>`.
fn scratch_of(path: &str, worktrees: &str) -> Option<PathBuf> {
    let rest = plain(path).strip_prefix(plain(worktrees))?;
    let name = rest.strip_prefix('/')?.split('/').next()?;
    (!name.is_empty() && name != "." && name != "..").then(|| Path::new(worktrees).join(name))
}

/// Is the run that used this scratch checkout over for good? Yes when the
/// directory is gone, or when the git-land process that made it is dead
/// (the name is `w-<owner token>-<n>`). A directory whose owner cannot be
/// told is left alone.
fn abandoned(ctx: &Context, scratch: &Path) -> bool {
    if !scratch.exists() {
        return true;
    }
    let token = scratch
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("w-"))
        .and_then(|rest| rest.rsplit_once('-'))
        .map(|(token, _)| token);
    match token {
        Some(token) => !crate::worktree::is_alive(&ctx.state(), token),
        None => false,
    }
}

fn abandoned_containers(ctx: &Context, all: &[Container]) -> Vec<String> {
    let worktrees = ctx.state().worktrees_dir();
    let Some(worktrees) = worktrees.to_str() else {
        return Vec::new();
    };
    let mut workdirs: Vec<String> = all
        .iter()
        .flat_map(|container| &container.paths)
        .filter_map(|path| scratch_of(path, worktrees))
        .filter(|scratch| abandoned(ctx, scratch))
        .filter_map(|scratch| scratch.to_str().map(str::to_string))
        .collect();
    workdirs.sort();
    workdirs.dedup();
    let mut names: Vec<String> = workdirs
        .iter()
        .flat_map(|workdir| of_run(all, workdir))
        .map(|container| container.name.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Containers of earlier runs of this repository that nothing will ever
/// stop: their workspace is a scratch checkout below this repository's
/// state directory that is gone or whose owner is dead. `Err` when Docker
/// cannot be asked.
pub fn leftovers(ctx: &Context) -> Result<Vec<String>, String> {
    if !ctx.state().exists() {
        return Ok(Vec::new());
    }
    Ok(abandoned_containers(ctx, &list()?))
}

/// Remove what [`leftovers`] lists; the names that were removed. One
/// pass, bounded by the docker timeout; `Err` when Docker cannot be asked
/// (the caller goes on: this is a second line of defence, not a
/// precondition).
pub fn sweep_repository(ctx: &Context) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    for name in leftovers(ctx)? {
        if remove(&name).is_ok() {
            removed.push(name);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(name: &str, paths: &[&str]) -> Container {
        Container {
            name: name.to_string(),
            paths: paths.iter().map(|path| path.to_string()).collect(),
        }
    }

    #[test]
    fn only_containers_proven_by_a_path_belong_to_a_run() {
        let all = [
            container(
                "act-CI-test-aaa",
                &["/state/worktrees/w-1-2-0-0", "/var/run/act"],
            ),
            // Proven by the working directory alone (no mount yet).
            container("act-CI-lint-bbb", &["/private/state/worktrees/w-1-2-0-0/"]),
            // A service of the first one.
            container("act-CI-test-aaa-db-ccc", &["/var/lib/postgresql/data"]),
            // The same workflow and job in another checkout.
            container("act-CI-test-ddd", &["/state/worktrees/w-1-2-0-1"]),
            container(
                "act-CI-test-eee",
                &["/other/repo/.git/land/worktrees/w-9-9-0-0"],
            ),
            // A name that merely starts the same way.
            container("act-CI-test-aaab", &["/somewhere"]),
            container("act-CI-none", &[]),
        ];
        let names = |workdir: &str| -> Vec<&str> {
            of_run(&all, workdir)
                .iter()
                .map(|container| container.name.as_str())
                .collect()
        };
        assert_eq!(
            names("/state/worktrees/w-1-2-0-0"),
            [
                "act-CI-test-aaa",
                "act-CI-lint-bbb",
                "act-CI-test-aaa-db-ccc"
            ]
        );
        assert_eq!(
            names("/private/state/worktrees/w-1-2-0-1"),
            ["act-CI-test-ddd"]
        );
        assert!(names("/state/worktrees").is_empty());
        assert!(names("/state/worktrees/w-1-2-0").is_empty());
        assert!(names("/").is_empty());
    }

    #[test]
    fn scratch_checkouts_are_recognised_by_their_place() {
        let worktrees = "/repo/.git/land/worktrees";
        let of = |path: &str| scratch_of(path, worktrees);
        assert_eq!(
            of("/repo/.git/land/worktrees/w-1-2-0-0"),
            Some(PathBuf::from("/repo/.git/land/worktrees/w-1-2-0-0"))
        );
        assert_eq!(
            of("/private/repo/.git/land/worktrees/w-1-2-0-0/sub/dir"),
            Some(PathBuf::from("/repo/.git/land/worktrees/w-1-2-0-0"))
        );
        assert_eq!(of("/repo/.git/land/worktrees"), None);
        assert_eq!(of("/repo/.git/land/worktrees-other/w-1"), None);
        assert_eq!(of("/repo/.git/land/act/artifacts/1"), None);
        assert_eq!(of("/other/.git/land/worktrees/w-1-2-0-0"), None);
        assert_eq!(of("/var/run/act"), None);
    }

    #[test]
    fn a_sweep_says_what_it_did() {
        let mut sweep = Sweep {
            passes: 4,
            confirmed_clean: true,
            ..Sweep::default()
        };
        assert_eq!(sweep.describe(), "no container was left (4 passes)");
        sweep.removed = vec!["act-a".to_string(), "act-b".to_string()];
        assert_eq!(
            sweep.describe(),
            "removed 2 leftover container(s): act-a, act-b (4 passes)"
        );
        sweep.confirmed_clean = false;
        sweep.problem = Some("`docker ps` failed: no daemon".to_string());
        assert!(sweep
            .describe()
            .ends_with("NOT CONFIRMED CLEAN after 4 passes: `docker ps` failed: no daemon"));
    }
}
