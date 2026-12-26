//! Running `act`: one invocation for all jobs, in its own process group,
//! with a timeout, the full output kept under `<state>/logs/`, and at most
//! one invocation at a time per machine (see [`MachineLock`]).

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::context::Context;
use crate::error::{Error, Result};

use super::plan::Settings;

/// Overrides the path of the machine-wide lock file (tests).
pub const ENV_MACHINE_LOCK: &str = "GIT_LAND_MACHINE_LOCK";
/// Overrides `act.timeout_minutes` with a number of seconds (tests).
pub const ENV_TIMEOUT_SECONDS: &str = "GIT_LAND_ACT_TIMEOUT_SECONDS";
/// Seconds between SIGTERM and SIGKILL when the timeout fires.
pub const ENV_KILL_GRACE_SECONDS: &str = "GIT_LAND_ACT_KILL_GRACE_SECONDS";
/// How long a check waits for the machine lock, in seconds, before it
/// gives up as unknown. Default: twice the act timeout plus a minute.
pub const ENV_MACHINE_LOCK_WAIT_SECONDS: &str = "GIT_LAND_MACHINE_LOCK_WAIT_SECONDS";
/// After this long a waiting check says on stderr whom it waits for.
const LOCK_NOTE_AFTER: Duration = Duration::from_secs(30);

const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(25);

static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

/// What one invocation of `act` left behind.
#[derive(Debug)]
pub struct RunResult {
    pub stdout: String,
    pub stderr: String,
    /// `None` when act was ended by a signal.
    pub exit_code: Option<i32>,
    /// The timeout fired and the engine killed act.
    pub timed_out: bool,
    /// act could not be started at all.
    pub spawn_error: Option<String>,
    /// The machine lock was not free in time; act was not started.
    pub lock_timeout: Option<String>,
    /// A signal to git-land ended the run (or kept it from starting).
    pub interrupted: Option<i32>,
    pub log_path: PathBuf,
    pub duration: Duration,
}

/// `act --version`, e.g. `act version 0.2.89`; `None` when the binary
/// cannot be run.
pub fn act_version(binary: &Path) -> Option<String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// The event payload: a pull request into the target branch, from a
/// branch of the same repository. Every field written here is one the
/// planner either trusts or counts as provided (`plan::github_trusted`);
/// a field that cannot be filled is left out and jobs reading it are
/// unknown. `github.sha` is always the local HEAD, whatever this says.
pub fn event_payload(settings: &Settings) -> String {
    let mut head = serde_json::json!({});
    let mut base = serde_json::json!({"ref": settings.base_ref});
    if let Some(sha) = &settings.head_sha {
        head["sha"] = sha.as_str().into();
    }
    if let Some(sha) = &settings.base_sha {
        base["sha"] = sha.as_str().into();
    }
    let mut payload = serde_json::json!({"number": 1});
    if let Some(repository) = &settings.repository {
        head["repo"] = serde_json::json!({"full_name": repository, "fork": false});
        base["repo"] = serde_json::json!({"full_name": repository});
        payload["repository"] = serde_json::json!({"full_name": repository});
    }
    payload["pull_request"] = serde_json::json!({
        "number": 1,
        "draft": false,
        "head": head,
        "base": base,
    });
    payload.to_string()
}

/// Where `setup-python`, `setup-node` and the like put what they install.
///
/// act mounts one volume for it (`act-toolcache`) into every job of every
/// repository, and leaves it there. A package one job installs with pip or
/// `npm i -g` is then simply there for the next one, which is green without
/// having asked for it; two jobs that install at the same time break each
/// other. This path is not a mount: it belongs to the job's container.
const TOOL_CACHE: &str = "/opt/git-land/toolcache";

/// The arguments after the binary. No secret value is ever part of them.
pub fn act_args(
    settings: &Settings,
    verbose: bool,
    event_file: &Path,
    state_act: &Path,
    artifacts: &Path,
    port: u16,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        settings.event.clone().into(),
        "--json".into(),
        "--rm".into(),
        format!("--pull={}", settings.pull).into(),
        "--action-offline-mode".into(),
        // act would load a committed `.env` into every job and run
        // workflows in subdirectories; GitHub does neither.
        "--env-file".into(),
        "/dev/null".into(),
        "--no-recurse".into(),
    ];
    // The second name is the one setup-python prefers.
    for name in ["RUNNER_TOOL_CACHE", "AGENT_TOOLSDIRECTORY"] {
        args.push("--env".into());
        args.push(format!("{name}={TOOL_CACHE}").into());
    }
    // The whole map, not only the config's part: what act reads from an
    // actrc and what preflight believes must never differ.
    for (label, image) in &settings.platforms {
        args.push("-P".into());
        args.push(format!("{label}={image}").into());
    }
    if !settings.has_github_token() {
        // Otherwise act hands the logged-in user's real token to every job.
        args.push("-s".into());
        args.push("GITHUB_TOKEN=".into());
    }
    if let Some(repository) = &settings.repository {
        // Otherwise `github.repository` is whatever act guesses from the
        // checkout's remotes (`nektos/act` when there is none).
        args.push("--env".into());
        args.push(format!("GITHUB_REPOSITORY={repository}").into());
    }
    if let Some(file) = &settings.secrets_file {
        args.push("--secret-file".into());
        args.push(file.into());
    }
    if let Some(file) = &settings.vars_file {
        args.push("--var-file".into());
        args.push(file.into());
    }
    if settings.workflows_dir != ".github/workflows" {
        args.push("-W".into());
        args.push(settings.workflows_dir.clone().into());
    }
    args.push("-e".into());
    args.push(event_file.into());
    args.push("--action-cache-path".into());
    args.push(state_act.join("actions").into());
    args.push("--cache-server-path".into());
    args.push(state_act.join("cache").into());
    args.push("--artifact-server-path".into());
    args.push(artifacts.into());
    args.push("--artifact-server-port".into());
    args.push(port.to_string().into());
    if verbose {
        // Only for `if_skipped = "not-applicable"`: the one way to see
        // that act skipped a job because of its own condition.
        args.push("-v".into());
    }
    args
}

/// The machine-wide lock around one `act` invocation.
///
/// act names containers, volumes and networks after workflow and job name
/// only, for every repository on the machine. Two runs of a workflow with
/// the same name remove each other's containers: one gets a false red, the
/// other may test the wrong files and still print success. Nothing in the
/// output shows it, so it is prevented here.
#[derive(Debug)]
pub struct MachineLock {
    file: File,
}

impl MachineLock {
    pub fn path() -> PathBuf {
        if let Some(path) = std::env::var_os(ENV_MACHINE_LOCK).filter(|v| !v.is_empty()) {
            return PathBuf::from(path);
        }
        crate::state::cache_dir().join("act.lock")
    }

    /// Wait until no other check on this machine runs `act`, at most
    /// `wait`. `Ok(Err(text))` when the lock is still held then: `text`
    /// names the holder as far as the lock file tells. `owner` (the
    /// repository) is written into the lock file for the next one who
    /// waits.
    pub fn acquire(
        wait: Duration,
        owner: &Path,
        now: i64,
    ) -> Result<std::result::Result<MachineLock, String>> {
        let path = MachineLock::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| Error::path("create", parent, err))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|err| Error::path("open", &path, err))?;
        let holder = || {
            let text = std::fs::read(&path)
                .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
                .unwrap_or_default();
            // Something else may have written the file: one line, bounded.
            let line: String = text
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(400)
                .collect();
            if line.is_empty() {
                "holder unknown".to_string()
            } else {
                line
            }
        };
        let started = Instant::now();
        let note_after = LOCK_NOTE_AFTER.min(wait / 2);
        let mut noted = false;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    // Best effort: who holds it, for those who wait. The
                    // act child inherits the open file and with it the
                    // lock, so `git-land pid` may be gone while the lock
                    // is still held by its act.
                    use std::io::{Seek, Write};
                    let mut handle = &file;
                    let _ = file.set_len(0);
                    let _ = handle.seek(std::io::SeekFrom::Start(0));
                    let _ = writeln!(
                        handle,
                        "git-land pid {}, repo {}, since unix time {now}",
                        std::process::id(),
                        owner.display()
                    );
                    return Ok(Ok(MachineLock { file }));
                }
                Err(TryLockError::WouldBlock) => {
                    let waited = started.elapsed();
                    if super::interrupt::interrupted().is_some() {
                        return Ok(Err("interrupted while waiting for the machine lock".into()));
                    }
                    if waited >= wait {
                        return Ok(Err(format!(
                            "another act run on this machine held the machine lock for more than {:.0}s ({}; lock file {})",
                            wait.as_secs_f64(),
                            holder(),
                            path.display()
                        )));
                    }
                    if !noted && waited >= note_after {
                        noted = true;
                        crate::progress::note(&format!(
                            "git-land: waiting for another act run on this machine ({})",
                            holder()
                        ));
                    }
                    std::thread::sleep(POLL);
                }
                Err(TryLockError::Error(err)) => return Err(Error::path("lock", &path, err)),
            }
        }
    }
}

/// How long to wait for the machine lock: the environment, else twice
/// the configured act timeout (not a shortened one of this call) plus a
/// minute.
fn lock_wait(ctx: &Context) -> Result<Duration> {
    Ok(
        env_seconds(ENV_MACHINE_LOCK_WAIT_SECONDS)?.unwrap_or_else(|| {
            Duration::from_secs(
                ctx.config
                    .act
                    .timeout_minutes
                    .saturating_mul(120)
                    .saturating_add(60),
            )
        }),
    )
}

impl MachineLock {
    /// The lock file as the child's stdin. The lock belongs to the open
    /// file, so `act` holds it too: when git-land itself is killed while
    /// act runs on, the next check still waits for that act to end. The
    /// file is opened for writing only, so for act stdin is as good as
    /// closed (a read fails at once).
    fn as_stdin(&self) -> Stdio {
        self.file
            .try_clone()
            .map_or_else(|_| Stdio::null(), Stdio::from)
    }
}

impl Drop for MachineLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn env_seconds(name: &str) -> Result<Option<Duration>> {
    match std::env::var(name) {
        Ok(text) if !text.trim().is_empty() => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| Some(Duration::from_secs_f64(seconds)))
            .ok_or_else(|| {
                Error::other(format!(
                    "invalid {name} value {text:?}: expected a number of seconds"
                ))
            }),
        _ => Ok(None),
    }
}

/// The timeout of one check: the option, else the environment, else
/// `act.timeout_minutes`.
pub fn timeout(ctx: &Context, option: Option<Duration>) -> Result<Duration> {
    Ok(match (option, env_seconds(ENV_TIMEOUT_SECONDS)?) {
        (Some(timeout), _) | (None, Some(timeout)) => timeout,
        (None, None) => Duration::from_secs(ctx.config.act.timeout_minutes.saturating_mul(60)),
    })
}

/// A port nothing listens on right now. The artifact server needs one per
/// concurrent run and does not accept 0.
fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0))
        .map_err(|err| Error::io("cannot find a free port for act's artifact server", err))?;
    let port = listener
        .local_addr()
        .map_err(|err| Error::io("cannot find a free port for act's artifact server", err))?
        .port();
    Ok(port)
}

fn signal_group(pgid: u32, signal: &str) {
    // The group, not the process: act's children must go too.
    let _ = Command::new("/bin/kill")
        .args([format!("-{signal}"), "--".to_string(), format!("-{pgid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn shown(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| {
            let text = arg.to_string_lossy();
            if text.is_empty() || text.contains(char::is_whitespace) {
                format!("'{text}'")
            } else {
                text.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `act` once in `workdir` and wait for it, killing its process group
/// when `timeout` passes. Holds the machine lock for the duration when
/// `act.machine_lock` is on.
pub fn run(
    ctx: &Context,
    workdir: &Path,
    commit: &str,
    settings: &Settings,
    verbose: bool,
    timeout: Duration,
) -> Result<RunResult> {
    let state = ctx.state();
    state.ensure()?;
    let id = format!(
        "{}-{}-{}",
        ctx.clock.now_millis(),
        std::process::id(),
        RUN_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let short: String = commit.chars().take(12).collect();
    let logs = state.logs_dir();
    let log_path = logs.join(format!("check-{short}-{id}.log"));
    let out_path = logs.join(format!("check-{short}-{id}.stdout.tmp"));
    let err_path = logs.join(format!("check-{short}-{id}.stderr.tmp"));
    let state_act = state.root().join("act");
    let artifacts = state_act.join("artifacts").join(&id);
    let events = state.root().join("events");
    let event_file = events.join(format!("{id}.json"));
    for dir in [&state_act, &artifacts, &events] {
        std::fs::create_dir_all(dir).map_err(|err| Error::path("create", dir, err))?;
    }
    std::fs::write(&event_file, event_payload(settings))
        .map_err(|err| Error::path("write", &event_file, err))?;

    // From here until act has ended, SIGINT, SIGTERM and SIGHUP to this
    // process only set a flag (unless the process has its own handlers).
    let _watch = super::interrupt::watch();
    let lock = if ctx.config.act.machine_lock {
        match MachineLock::acquire(lock_wait(ctx)?, &ctx.repo.worktree_root, ctx.clock.now())? {
            Ok(lock) => Some(lock),
            Err(held) => {
                let _ = std::fs::remove_file(&event_file);
                let _ = std::fs::remove_dir(&artifacts);
                std::fs::write(
                    &log_path,
                    format!("# git-land check of {commit}\n# act was not run: {held}\n"),
                )
                .map_err(|err| Error::path("write", &log_path, err))?;
                return Ok(RunResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: None,
                    timed_out: false,
                    spawn_error: None,
                    interrupted: super::interrupt::interrupted(),
                    lock_timeout: Some(held),
                    log_path,
                    duration: Duration::ZERO,
                });
            }
        }
    } else {
        None
    };
    let binary = ctx.act_binary();
    let args = act_args(
        settings,
        verbose,
        &event_file,
        &state_act,
        &artifacts,
        free_port()?,
    );
    let create = |path: &Path| File::create(path).map_err(|err| Error::path("create", path, err));
    let mut command = Command::new(&binary);
    command
        .args(&args)
        .current_dir(workdir)
        .stdin(
            lock.as_ref()
                .map_or_else(Stdio::null, MachineLock::as_stdin),
        )
        .stdout(create(&out_path)?)
        .stderr(create(&err_path)?)
        .process_group(0);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(name);
    }

    let started = Instant::now();
    let mut timed_out = false;
    let mut killed_hard = false;
    let mut spawn_error = None;
    let mut exit_code = None;
    let mut outcome = String::new();
    let mut cleanup: Option<String> = None;
    let mut interrupted = super::interrupt::interrupted();
    let spawned = if interrupted.is_some() {
        Err(std::io::Error::other("interrupted before act was started"))
    } else {
        command.spawn()
    };
    match spawned {
        Err(err) => {
            spawn_error = Some(format!("cannot run {}: {err}", binary.display()));
            outcome.push_str("not started");
        }
        Ok(mut child) => {
            let pgid = child.id();
            let grace = env_seconds(ENV_KILL_GRACE_SECONDS)?.unwrap_or(DEFAULT_KILL_GRACE);
            let mut term_sent: Option<Instant> = None;
            let mut signals_at_term = 0;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => {}
                    Err(err) => {
                        signal_group(pgid, "KILL");
                        let _ = child.wait();
                        return Err(Error::io("cannot wait for act", err));
                    }
                }
                let signals = super::interrupt::count();
                match term_sent {
                    None if super::interrupt::interrupted().is_some() => {
                        interrupted = super::interrupt::interrupted();
                        // Stop act as the timeout would: it removes its
                        // containers on SIGTERM.
                        signal_group(pgid, "TERM");
                        term_sent = Some(Instant::now());
                        signals_at_term = signals;
                    }
                    None if started.elapsed() >= timeout => {
                        timed_out = true;
                        // act removes its containers on SIGTERM.
                        signal_group(pgid, "TERM");
                        term_sent = Some(Instant::now());
                        signals_at_term = signals;
                    }
                    // Another signal while act is being stopped: no more
                    // patience.
                    Some(sent)
                        if !killed_hard
                            && (sent.elapsed() >= grace || signals > signals_at_term) =>
                    {
                        interrupted = super::interrupt::interrupted();
                        signal_group(pgid, "KILL");
                        killed_hard = true;
                    }
                    _ => {}
                }
                std::thread::sleep(POLL);
            };
            if timed_out || interrupted.is_some() {
                // Whatever of the group outlived act itself.
                signal_group(pgid, "KILL");
            }
            if timed_out || interrupted.is_some() {
                // However act went: stopped while it was creating or
                // starting a container, or killed, it may leave some
                // behind, and one that was being created appears late.
                // Not only after a SIGKILL: an act that obeys SIGTERM
                // does not always get to remove what it started.
                let sweep = super::containers::sweep_run(workdir, timed_out);
                if !sweep.confirmed_clean {
                    crate::progress::note(&format!(
                        "git-land: warning: cannot confirm that the stopped act run left no container behind: {}",
                        sweep.describe()
                    ));
                }
                cleanup = Some(sweep.describe());
            }
            exit_code = status.code();
            outcome = match (status.code(), status.signal()) {
                (Some(code), _) => format!("exit {code}"),
                (None, Some(signal)) => format!("signal {signal}"),
                (None, None) => "unknown".to_string(),
            };
            if let Some(signal) = interrupted {
                outcome.push_str(&format!(
                    " (stopped by git-land, which got {})",
                    super::interrupt::name(signal)
                ));
            } else if timed_out {
                outcome.push_str(&format!(
                    " (killed by git-land after the timeout of {:.0}s)",
                    timeout.as_secs_f64()
                ));
            }
        }
    }
    let duration = started.elapsed();
    drop(lock);

    let read = |path: &Path| {
        std::fs::read(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    };
    let stdout = read(&out_path);
    let stderr = read(&err_path);
    let header = format!(
        "# git-land check of {commit}\n# cwd: {}\n# command: {} {}\n# result: {outcome}{}\n# duration: {:.1}s\n{}",
        workdir.display(),
        binary.display(),
        shown(&args),
        spawn_error.as_deref().map(|err| format!(" ({err})")).unwrap_or_default(),
        duration.as_secs_f64(),
        cleanup
            .as_deref()
            .map(|text| format!("# containers: {text}\n"))
            .unwrap_or_default(),
    );
    let mut log = File::create(&log_path).map_err(|err| Error::path("create", &log_path, err))?;
    let sections = [
        header.as_str(),
        "# ---- stdout ----\n",
        stdout.as_str(),
        "\n# ---- stderr ----\n",
        stderr.as_str(),
    ];
    for section in sections {
        log.write_all(section.as_bytes())
            .map_err(|err| Error::path("write", &log_path, err))?;
    }
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    let _ = std::fs::remove_file(&event_file);
    let _ = std::fs::remove_dir_all(&artifacts);

    Ok(RunResult {
        stdout,
        stderr,
        exit_code,
        timed_out,
        spawn_error: spawn_error.filter(|_| interrupted.is_none()),
        lock_timeout: None,
        interrupted,
        log_path,
        duration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::plan::tests::settings;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn argv_follows_the_findings_note() {
        let args = strings(&act_args(
            &settings(),
            false,
            Path::new("/st ate/events/1.json"),
            Path::new("/st ate/act"),
            Path::new("/st ate/act/artifacts/1"),
            40123,
        ));
        assert_eq!(
            args,
            [
                "pull_request",
                "--json",
                "--rm",
                "--pull=false",
                "--action-offline-mode",
                "--env-file",
                "/dev/null",
                "--no-recurse",
                "--env",
                "RUNNER_TOOL_CACHE=/opt/git-land/toolcache",
                "--env",
                "AGENT_TOOLSDIRECTORY=/opt/git-land/toolcache",
                "-P",
                "ubuntu-latest=node:22",
                "-s",
                "GITHUB_TOKEN=",
                "--env",
                "GITHUB_REPOSITORY=acme/app",
                "-e",
                "/st ate/events/1.json",
                "--action-cache-path",
                "/st ate/act/actions",
                "--cache-server-path",
                "/st ate/act/cache",
                "--artifact-server-path",
                "/st ate/act/artifacts/1",
                "--artifact-server-port",
                "40123",
            ]
        );
        // Never the flags that falsify results.
        for forbidden in [
            "-j",
            "--job",
            "--matrix",
            "-n",
            "--dryrun",
            "--bind",
            "--no-skip-checkout",
            "-v",
        ] {
            assert!(!args.iter().any(|arg| arg == forbidden), "{forbidden}");
        }
    }

    #[test]
    fn argv_options() {
        let mut s = settings();
        s.pass_github_token = true;
        s.pull = true;
        s.secrets_file = Some(PathBuf::from("/home/me/my secrets"));
        s.vars_file = Some(PathBuf::from("/home/me/vars"));
        s.workflows_dir = "ci/workflows".to_string();
        s.platforms
            .insert("ubuntu-24.04".to_string(), "img:24".to_string());
        let args = strings(&act_args(
            &s,
            true,
            Path::new("/e.json"),
            Path::new("/a"),
            Path::new("/a/x"),
            1,
        ));
        let joined = args.join(" ");
        assert!(
            !joined.contains("GITHUB_TOKEN"),
            "the token is passed through: {joined}"
        );
        assert!(joined.contains("--pull=true"));
        assert!(joined.contains("--secret-file /home/me/my secrets"));
        assert!(joined.contains("--var-file /home/me/vars"));
        assert!(joined.contains("-W ci/workflows"));
        assert!(joined.contains("-P ubuntu-24.04=img:24 -P ubuntu-latest=node:22"));
        assert_eq!(args.last().unwrap(), "-v");

        // A token in the secrets file is not blanked on the command line.
        let mut s = settings();
        s.secrets.insert("GITHUB_TOKEN".to_string());
        let args = strings(&act_args(
            &s,
            false,
            Path::new("/e.json"),
            Path::new("/a"),
            Path::new("/a/x"),
            1,
        ));
        assert!(!args.contains(&"GITHUB_TOKEN=".to_string()));
    }

    #[test]
    fn payload_targets_the_configured_branch() {
        let mut s = settings();
        s.base_ref = "release/1.x".to_string();
        let payload: serde_json::Value = serde_json::from_str(&event_payload(&s)).unwrap();
        assert_eq!(payload["pull_request"]["base"]["ref"], "release/1.x");
        assert_eq!(payload["pull_request"]["draft"], false);
        assert_eq!(payload["number"], 1);
        // A pull request from a branch of the same repository, with the
        // commits the planner counts as provided.
        let pr = &payload["pull_request"];
        assert_eq!(pr["head"]["repo"]["full_name"], "acme/app");
        assert_eq!(pr["base"]["repo"]["full_name"], "acme/app");
        assert_eq!(pr["head"]["repo"]["fork"], false);
        assert_eq!(payload["repository"]["full_name"], "acme/app");
        assert_eq!(pr["head"]["sha"], "1".repeat(40));
        assert_eq!(pr["base"]["sha"], "2".repeat(40));
        // Nothing the engine cannot vouch for is made up.
        assert!(pr["head"].get("ref").is_none() && payload.get("action").is_none());
        s.repository = None;
        s.base_sha = None;
        let payload: serde_json::Value = serde_json::from_str(&event_payload(&s)).unwrap();
        assert!(payload.get("repository").is_none());
        assert!(payload["pull_request"]["head"].get("repo").is_none());
        assert!(payload["pull_request"]["base"].get("sha").is_none());
    }

    #[test]
    fn free_ports_are_usable() {
        let port = free_port().unwrap();
        assert!(port > 0);
        std::net::TcpListener::bind(("0.0.0.0", port)).unwrap();
    }
}
