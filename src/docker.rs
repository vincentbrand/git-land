//! Is Docker there? What the worker, the triggers and `status` know about
//! an outage of the Docker daemon.
//!
//! A check without Docker says nothing about a branch. Such a branch used
//! to be tried a few times and was then held until a person removed and
//! added it, every branch after every outage. Now an outage is noted when
//! a check fails for lack of Docker **and** the daemon itself confirms it
//! ([`probe`]): the entry goes back to `queued` with nothing counted, and
//! nothing is claimed or assembled until the daemon answers again
//! ([`still_down`]).
//!
//! The daemon is only asked after such a check, never before every check:
//! as long as checks work nobody has to.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::json;

use crate::engine::{reason, JobResult, JobStatus};
use crate::error::{one_line, Result};
use crate::state::db::{meta_get, meta_set};

/// `meta` key of the outage that is going on: `{"since", "why"}`.
const DOWN_KEY: &str = "docker.down";

/// How long the daemon may take to answer. A Docker Desktop that is
/// starting or broken does not answer at all.
const ANSWER_WITHIN: Duration = Duration::from_secs(15);

/// What the Docker client says about its daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Daemon {
    Up,
    /// It cannot be reached; one line saying why.
    Down(String),
    /// No client to ask, or an answer that is neither.
    Unknown,
}

/// Ask the `docker` client on PATH whether its daemon answers.
pub fn probe() -> Daemon {
    let Ok(mut child) = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return Daemon::Unknown;
    };
    let begun = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if begun.elapsed() < ANSWER_WITHIN => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Daemon::Down(format!(
                    "the Docker daemon did not answer within {}s",
                    ANSWER_WITHIN.as_secs()
                ));
            }
            Err(_) => return Daemon::Unknown,
        }
    }
    let Ok(output) = child.wait_with_output() else {
        return Daemon::Unknown;
    };
    if output.status.success() {
        return Daemon::Up;
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let lower = text.to_lowercase();
    let unreachable = [
        "cannot connect to the docker daemon",
        "failed to connect to the docker api",
        "is the docker daemon running",
        "error during connect",
    ]
    .iter()
    .any(|sign| lower.contains(sign));
    if unreachable {
        Daemon::Down(one_line(&text))
    } else {
        Daemon::Unknown
    }
}

/// True when a job of the run is unknown because Docker was not there.
pub fn was_missing(jobs: &[JobResult]) -> bool {
    jobs.iter().any(|job| {
        job.status() == JobStatus::Unknown
            && job.reason_code() == Some(reason::INFRA_DOCKER_UNAVAILABLE)
    })
}

/// An outage that is going on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outage {
    /// Unix seconds.
    pub since: i64,
    pub why: String,
}

/// The outage on record. Asks nobody.
pub fn outage(conn: &Connection) -> Result<Option<Outage>> {
    Ok(meta_get(conn, DOWN_KEY)?
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            Some(Outage {
                since: value["since"].as_i64()?,
                why: value["why"].as_str()?.to_string(),
            })
        }))
}

/// After a run that found no Docker: when the daemon confirms that it is
/// down, put the outage on record and return it.
pub fn note_missing(conn: &Connection, now: i64) -> Result<Option<Outage>> {
    let Daemon::Down(why) = probe() else {
        return Ok(None);
    };
    if let Some(known) = outage(conn)? {
        return Ok(Some(known));
    }
    meta_set(
        conn,
        DOWN_KEY,
        &json!({"since": now, "why": why}).to_string(),
    )?;
    Ok(Some(Outage { since: now, why }))
}

/// The outage on record, if it still lasts. When it is over the record is
/// removed.
pub fn still_down(conn: &Connection) -> Result<Option<Outage>> {
    let Some(known) = outage(conn)? else {
        return Ok(None);
    };
    if matches!(probe(), Daemon::Down(_)) {
        return Ok(Some(known));
    }
    meta_set(conn, DOWN_KEY, "")?;
    Ok(None)
}
