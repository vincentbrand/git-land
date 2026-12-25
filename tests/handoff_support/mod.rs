//! Shared by the plan 05 tests (`handoff_*.rs`, `hook.rs`, `gh_standin.rs`):
//! the `gh` stand-in with its state directory, and a [`Context`] for a
//! [`TestRepo`].

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use git_land::clock::Clock;
use git_land::handoff::{self, GitHub, Handoff, NewHandoff};
use git_land::Context;
use serde_json::Value;

use crate::common::{gh_standin, toml_str, Run, TestRepo, BASE_TIME};

/// The stand-in, copied into a directory with a space in its name, and its
/// state directory (also with a space).
pub struct Gh {
    pub bin: PathBuf,
    pub dir: PathBuf,
}

impl Gh {
    pub fn new(repo: &TestRepo) -> Gh {
        let bin_dir = repo.root().join("gh stand-in");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("gh");
        std::fs::copy(gh_standin(), &bin).expect("copy the gh stand-in");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let dir = repo.root().join("gh state");
        std::fs::create_dir_all(&dir).unwrap();
        Gh { bin, dir }
    }

    /// Write `script.json`.
    pub fn script(&self, script: Value) {
        std::fs::write(self.dir.join("script.json"), script.to_string()).unwrap();
    }

    /// Point `handoff.gh_binary` of the main checkout at the stand-in.
    pub fn configure(&self, repo: &TestRepo) {
        repo.write_config(&format!("[handoff]\ngh_binary = {}\n", toml_str(&self.bin)));
    }

    /// Run the stand-in directly.
    pub fn run(&self, args: &[&str]) -> Run {
        self.run_with_stdin(args, None)
    }

    pub fn run_with_stdin(&self, args: &[&str], stdin: Option<&str>) -> Run {
        use std::io::Write;
        let mut child = Command::new(&self.bin)
            .args(args)
            .env("GH_STANDIN_DIR", &self.dir)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the gh stand-in");
        if let Some(text) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// The argv of every call so far, in order.
    pub fn calls(&self) -> Vec<Vec<String>> {
        let text = std::fs::read_to_string(self.dir.join("calls.jsonl")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let entry: Value = serde_json::from_str(line).expect("calls.jsonl line");
                entry["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| arg.as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }

    /// How many calls started with these words (`&["pr", "create"]`).
    pub fn count(&self, words: &[&str]) -> usize {
        self.calls()
            .iter()
            .filter(|argv| argv.len() >= words.len() && argv.iter().zip(words).all(|(a, w)| a == w))
            .count()
    }

    /// `state.json`: the stand-in's pull requests and labels.
    pub fn state(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("state.json"))
            .unwrap_or_else(|_| "{}".to_string());
        serde_json::from_str(&text).expect("state.json")
    }

    pub fn prs(&self) -> Vec<Value> {
        self.state()["prs"].as_array().cloned().unwrap_or_default()
    }

    /// A client for the main checkout that talks to this stand-in and runs
    /// git with the test's isolated environment.
    pub fn client(&self, repo: &TestRepo) -> GitHub {
        let mut client = GitHub::new(&context(repo)).env("GH_STANDIN_DIR", &self.dir);
        for (key, value) in repo.env() {
            client = client.env(key, value);
        }
        client
    }
}

/// The context of the main checkout, with a pinned clock.
pub fn context(repo: &TestRepo) -> Context {
    context_in(repo.path())
}

pub fn context_in(dir: &Path) -> Context {
    Context::discover(dir, Clock::fixed(BASE_TIME)).expect("discover the test repo")
}

/// Record a handoff in the repo's state.
pub fn record(repo: &TestRepo, new: &NewHandoff) -> Handoff {
    let conn = context(repo).open_db().expect("open state.db");
    handoff::record_handoff(&conn, new, BASE_TIME).expect("record handoff")
}

/// Record the regular-path handoff of local branch `branch` at `sha`.
pub fn record_regular(repo: &TestRepo, branch: &str, sha: &str) -> Handoff {
    record(repo, &NewHandoff::regular("origin", branch, sha, "develop"))
}

/// Record the handoff of batch `id` (`land/batch-<id>`) at `sha`.
pub fn record_batch(repo: &TestRepo, id: &str, sha: &str) -> Handoff {
    let branch = format!("land/batch-{id}");
    record(
        repo,
        &NewHandoff::batch("origin", &branch, sha, "develop", id),
    )
}

/// The commit a ref of the bare remote is at, `None` when it is not there.
pub fn remote_sha(repo: &TestRepo, origin: &Path, name: &str) -> Option<String> {
    let run = repo.try_git_in(
        origin,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
    );
    run.success().then(|| run.stdout.trim().to_string())
}

/// Every ref of the bare remote, sorted.
pub fn remote_refs(repo: &TestRepo, origin: &Path) -> Vec<String> {
    repo.git_in(origin, &["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_string)
        .collect()
}

/// A finished process as a [`Run`].
pub fn run_of(output: std::process::Output) -> Run {
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}
