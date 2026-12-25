//! Shared by the engine's test files: fixtures as classifier input.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use git_land::config::IfSkipped;
use git_land::engine::classify::{classify, Outcome, RunOutput, Status};
use git_land::engine::plan::{plan_files, Plan, PlannedJob, Settings};
use serde_json::Value;

pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/act")
}

/// Settings as the spike ran act: one mapped label, nothing provided.
pub fn settings() -> Settings {
    Settings {
        event: "pull_request".to_string(),
        workflows_dir: ".github/workflows".to_string(),
        platforms: BTreeMap::from([(
            "ubuntu-latest".to_string(),
            "node:22-trixie-slim".to_string(),
        )]),
        secrets: BTreeSet::new(),
        vars: BTreeSet::new(),
        secrets_file: None,
        vars_file: None,
        pass_github_token: false,
        if_skipped: IfSkipped::Unknown,
        not_local: Vec::new(),
        pull: false,
        actrc_problem: None,
        user_actrc: String::new(),
        base_ref: "develop".to_string(),
        repository: Some("acme/app".to_string()),
        head_sha: Some("1".repeat(40)),
        base_sha: Some("2".repeat(40)),
    }
}

/// Plan the given workflow files (`uses: ./.github/workflows/<name>`
/// resolves among them).
pub fn plan_texts(files: &[(String, String)], settings: &Settings) -> Plan {
    let by_name: BTreeMap<String, String> = files.iter().cloned().collect();
    plan_files(files, settings, &|path| {
        by_name
            .get(path.strip_prefix("./.github/workflows/")?)
            .cloned()
    })
}

pub fn plan_one(text: &str, settings: &Settings) -> Vec<PlannedJob> {
    plan_texts(&[("ci.yml".to_string(), text.to_string())], settings).jobs
}

/// One recorded scenario.
pub struct Fixture {
    pub name: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub argv: Vec<String>,
    pub expected: Value,
    pub files: Vec<(String, String)>,
}

impl Fixture {
    pub fn load(name: &str) -> Fixture {
        let dir = fixtures_dir().join(name);
        let read = |file: &str| {
            String::from_utf8_lossy(&std::fs::read(dir.join(file)).unwrap_or_default()).into_owned()
        };
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir.join("workflow")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                files.push((
                    name,
                    String::from_utf8_lossy(&std::fs::read(entry.path()).unwrap()).into_owned(),
                ));
            }
        }
        files.sort();
        Fixture {
            name: name.to_string(),
            stdout: read("stdout"),
            stderr: read("stderr"),
            exit_code: read("exit_code").trim().parse().unwrap_or(-1),
            argv: read("argv").lines().map(str::to_string).collect(),
            expected: serde_json::from_str(&read("expected.json")).expect("expected.json"),
            files,
        }
    }

    pub fn is_run(&self) -> bool {
        self.expected["kind"] == "run"
    }

    pub fn killed_by_engine(&self) -> bool {
        self.expected["inputs"]["killed_by_engine"] == true
    }

    /// The settings the recording was made with.
    pub fn settings(&self) -> Settings {
        let mut settings = settings();
        if let Some(secrets) = self.expected["inputs"]["secrets"].as_array() {
            settings.secrets = secrets
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_uppercase)
                .collect();
        }
        settings
    }

    /// The plan for the recording's workflow files (`-W <file>` honoured).
    pub fn plan(&self) -> Plan {
        let only = self
            .argv
            .iter()
            .position(|arg| arg == "-W" || arg == "--workflows")
            .and_then(|at| self.argv.get(at + 1))
            .filter(|path| path.ends_with(".yml") || path.ends_with(".yaml"))
            .map(|path| path.rsplit('/').next().unwrap().to_string());
        let files: Vec<(String, String)> = self
            .files
            .iter()
            .filter(|(name, _)| only.as_ref().is_none_or(|only| only == name))
            .cloned()
            .collect();
        // Called workflows resolve among all files, whatever -W says.
        let by_name: BTreeMap<String, String> = self.files.iter().cloned().collect();
        plan_files(&files, &self.settings(), &|path| {
            by_name
                .get(path.strip_prefix("./.github/workflows/")?)
                .cloned()
        })
    }

    pub fn output(&self, timed_out: bool) -> RunOutput<'_> {
        RunOutput {
            stdout: &self.stdout,
            stderr: &self.stderr,
            exit_code: Some(self.exit_code),
            timed_out,
        }
    }
}

/// Every fixture directory, sorted.
pub fn all_fixtures() -> Vec<Fixture> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures directory")
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.iter().map(|name| Fixture::load(name)).collect()
}

/// Forget what preflight found: classify from the output alone.
pub fn without_preflight(jobs: &[PlannedJob]) -> Vec<PlannedJob> {
    jobs.iter()
        .cloned()
        .map(|mut job| {
            job.preflight = None;
            job.own_flagged = false;
            job.leaves.iter_mut().for_each(|leaf| leaf.flagged = false);
            job
        })
        .collect()
}

pub fn strict(jobs: &[PlannedJob], out: &RunOutput) -> Vec<Outcome> {
    classify(jobs, out, IfSkipped::Unknown)
}

pub fn status_str(status: Status) -> &'static str {
    match status {
        Status::Green => "green",
        Status::Red => "red",
        Status::Unknown => "unknown",
        Status::Skipped => "skipped",
    }
}

pub fn code(outcome: &Outcome) -> &'static str {
    outcome
        .reason
        .as_ref()
        .map_or("passed", |reason| reason.code)
}

/// The verdict of a set of outcomes, as `engine::aggregate` computes it.
pub fn overall<'a>(outcomes: impl IntoIterator<Item = &'a Outcome>) -> &'static str {
    let mut any = false;
    let mut unknown = false;
    for outcome in outcomes {
        match outcome.status {
            Status::Red => return "red",
            Status::Unknown => unknown = true,
            Status::Green => {}
            Status::Skipped => continue,
        }
        any = true;
    }
    if !any || unknown {
        "unknown"
    } else {
        "green"
    }
}
