//! Shared by the plan-06 learning tests (`skips*.rs`, `drift*.rs`,
//! `learning*.rs`, `report*.rs`): a throwaway repository whose checks run
//! through the real binary and the stand-in for `act`, with the clock
//! under the test's control.

#![allow(dead_code)]

use std::path::PathBuf;

use serde_json::Value;

use crate::common::{act_standin, toml_str, Run, TestRepo, BASE_TIME};

/// A moment well after every commit date of a test repository.
pub const T0: i64 = BASE_TIME + 1_000_000;
pub const DAY: i64 = 86_400;

/// What `act --version` of the stand-in prints by default.
pub const ACT_VERSION: &str = "act version 0.2.89";

/// Two independent jobs.
pub const TWO_JOBS: &str = "name: CI
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - name: Lint
        run: ./lint.sh
  e2e:
    runs-on: ubuntu-latest
    steps:
      - name: Run e2e
        run: ./e2e.sh
";

/// One job: when it is skipped, nothing is left to run.
pub const ONE_JOB: &str = "name: CI
on: [push, pull_request]
jobs:
  e2e:
    runs-on: ubuntu-latest
    steps:
      - name: Run e2e
        run: ./e2e.sh
";

/// The scenario in which `e2e` cannot be judged (a reason about the job).
pub const E2E_UNJUDGEABLE: &str = r#"{"jobs": {"e2e": "no-result"}}"#;
/// Every job passes.
pub const PASS: &str = "auto-pass";

pub struct Lab {
    pub repo: TestRepo,
    /// The stand-in's invocation log.
    pub log: PathBuf,
}

impl Lab {
    /// `develop` has the given workflow files; the tool uses the stand-in,
    /// checks one branch at a time and never closes a batch by itself.
    /// `config` is appended to the local config.
    pub fn with_config(workflows: &[(&str, &str)], config: &str) -> Lab {
        let repo = TestRepo::new();
        let files: Vec<(String, &str)> = workflows
            .iter()
            .map(|(name, text)| (format!(".github/workflows/{name}"), *text))
            .collect();
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(name, text)| (name.as_str(), *text))
            .collect();
        repo.commit_files(repo.path(), &files, "add the workflows");
        repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = false\nconcurrency = 1\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n\
             [batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\n{config}",
            toml_str(act_standin())
        ));
        Lab {
            log: repo.root().join("act calls.jsonl"),
            repo,
        }
    }

    pub fn new(workflows: &[(&str, &str)]) -> Lab {
        Lab::with_config(workflows, "")
    }

    /// `git land <args>` at time `now` with the stand-in's log and extra
    /// environment.
    pub fn land(&self, now: i64, env: &[(&str, &str)], args: &[&str]) -> Run {
        let now = now.to_string();
        let mut full = vec![
            ("GIT_LAND_NOW", now.as_str()),
            ("ACT_STANDIN_LOG", self.log.to_str().unwrap()),
        ];
        full.extend(env.iter().copied());
        self.repo.land_with(self.repo.path(), args, &full)
    }

    /// A branch from `develop` with one commit (`<name>.txt` plus `files`),
    /// queued at `now`.
    pub fn branch(&self, now: i64, name: &str, files: &[(&str, &str)]) -> String {
        let own = format!("{}.txt", name.replace('/', "-"));
        let mut all = vec![(own.as_str(), name)];
        all.extend(files.iter().copied());
        let sha = self.repo.branch(name, &all);
        self.land(now, &[], &["add", name]).assert_success();
        sha
    }

    /// `git land work` at `now`: every queued branch is checked with the
    /// stand-in playing `scenario`.
    pub fn work(&self, now: i64, scenario: &str, env: &[(&str, &str)]) -> Run {
        let mut full = vec![("ACT_STANDIN_SCENARIO", scenario)];
        full.extend(env.iter().copied());
        let run = self.land(now, &full, &["work"]);
        run.assert_success();
        assert!(
            !run.stderr.contains("learning from the check"),
            "the learning hook failed:\n{}",
            run.stderr
        );
        run
    }

    /// Queue a new branch and check it: the usual step of a test.
    pub fn check_new(&self, now: i64, name: &str, scenario: &str) -> Value {
        self.branch(now, name, &[]);
        self.work(now, scenario, &[]);
        self.entry(name)
    }

    /// How often the stand-in was asked to run the workflows.
    pub fn runs(&self) -> usize {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("a stand-in log line"))
            .filter(|line| line["kind"] == "run")
            .count()
    }

    /// `git land status <branch> --json`.
    pub fn entry(&self, branch: &str) -> Value {
        let run = self.land(T0, &[], &["status", branch, "--json"]);
        run.assert_success();
        serde_json::from_str(&run.stdout).expect("status JSON")
    }

    /// `git land skips --json` at `now`.
    pub fn skips(&self, now: i64) -> Value {
        let run = self.land(now, &[], &["skips", "--json"]);
        run.assert_success();
        serde_json::from_str(&run.stdout).expect("skips JSON")
    }

    /// The object id of a file on `rev`: what a workflow fingerprint is
    /// made of.
    pub fn blob(&self, rev: &str, path: &str) -> String {
        self.repo.git(&["rev-parse", &format!("{rev}:{path}")])
    }
}

/// The job `job_id` of a `status <branch> --json` object.
pub fn job<'a>(entry: &'a Value, job_id: &str) -> &'a Value {
    entry["jobs"]
        .as_array()
        .expect("jobs")
        .iter()
        .find(|job| job["job_id"] == job_id)
        .unwrap_or_else(|| panic!("no job {job_id} in {entry}"))
}

/// The entry of `job_id` in a `skips --json` object.
pub fn skip<'a>(skips: &'a Value, job_id: &str) -> Option<&'a Value> {
    skips["skips"]
        .as_array()
        .expect("skips")
        .iter()
        .find(|entry| entry["job_id"] == job_id)
}

/// RFC 3339 of unix seconds, as the tool prints it.
pub fn rfc3339(unix: i64) -> String {
    git_land::clock::format_rfc3339(unix)
}
