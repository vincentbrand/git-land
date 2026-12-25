//! `git land check` through the binary, with the scripted stand-in for
//! `act` (`tests/standins/README.md`) in throwaway repositories: verdicts
//! and reasons per scenario, exit codes, `--json`, the result cache, the
//! timeout, the machine-wide lock, and that the user's checkout is never
//! touched.

mod common;
mod engine_support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, write_script, Run, TestRepo};
use engine_support::{all_fixtures, Fixture};
use serde_json::Value;

const IMAGE: &str = "node:22-trixie-slim";

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - name: Lint
        run: ./lint.sh
  test:
    name: Unit tests
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
      - name: Run tests
        run: ./run-tests.sh
";

struct Setup {
    repo: TestRepo,
    log: PathBuf,
}

impl Setup {
    /// `develop` has the given workflow files; the local config points at
    /// the stand-in, maps `ubuntu-latest` and adds `act_keys` to `[act]`.
    fn with_config(workflows: &[(&str, &str)], act_keys: &str, platforms: &str) -> Setup {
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
        let setup = Setup {
            log: repo.root().join("act calls.jsonl"),
            repo,
        };
        setup.config(act_keys, platforms);
        setup
    }

    fn new(workflows: &[(&str, &str)]) -> Setup {
        Setup::with_config(workflows, "", &format!("ubuntu-latest = \"{IMAGE}\"\n"))
    }

    fn one() -> Setup {
        Setup::new(&[("ci.yml", WORKFLOW)])
    }

    fn config(&self, act_keys: &str, platforms: &str) {
        self.repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = false\n{act_keys}\n[act.platforms]\n{platforms}",
            toml_str(act_standin())
        ));
    }

    fn check_with(&self, args: &[&str], env: &[(&str, &str)]) -> Run {
        let mut all = vec!["check"];
        all.extend(args);
        let mut full_env = vec![("ACT_STANDIN_LOG", self.log.to_str().unwrap())];
        full_env.extend(env.iter().copied());
        self.repo.land_with(self.repo.path(), &all, &full_env)
    }

    /// `check --json` with a scenario; the exit code and the object.
    fn json(&self, scenario: &str, env: &[(&str, &str)]) -> (i32, Value) {
        let mut full_env = vec![("ACT_STANDIN_SCENARIO", scenario)];
        full_env.extend(env.iter().copied());
        let run = self.check_with(&["--json"], &full_env);
        let value = serde_json::from_str(&run.stdout).unwrap_or_else(|err| {
            panic!(
                "not JSON ({err}), exit {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                run.status, run.stdout, run.stderr
            )
        });
        (run.status, value)
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("stand-in log line"))
            .collect()
    }

    /// How often the stand-in was asked to run the workflows.
    fn runs(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| call["kind"] == "run")
            .count()
    }

    fn last_argv(&self) -> Vec<String> {
        let calls = self.calls();
        let run = calls
            .iter()
            .rev()
            .find(|call| call["kind"] == "run")
            .expect("a run");
        run["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_string())
            .collect()
    }
}

fn job<'a>(result: &'a Value, id: &str) -> &'a Value {
    result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == id)
        .unwrap_or_else(|| panic!("no job {id} in {result}"))
}

fn summary(result: &Value, id: &str) -> (String, String) {
    let job = job(result, id);
    (
        job["status"].as_str().unwrap().to_string(),
        job["reason_code"].as_str().unwrap_or("passed").to_string(),
    )
}

fn pair(status: &str, reason: &str) -> (String, String) {
    (status.to_string(), reason.to_string())
}

// ---- verdicts, exit codes, output ------------------------------------------

#[test]
fn green_red_unknown_and_their_exit_codes() {
    let setup = Setup::one();
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 0);
    assert_eq!(result["verdict"], "green");
    assert_eq!(summary(&result, "ci.yml/lint"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("green", "passed"));
    assert_eq!(job(&result, "ci.yml/test")["name"], "CI / Unit tests");

    let red = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
    let setup = Setup::one();
    let (status, result) = setup.json(red, &[]);
    assert_eq!(status, 1);
    assert_eq!(result["verdict"], "red");
    assert_eq!(summary(&result, "ci.yml/test"), pair("red", "step-failed"));
    assert_eq!(job(&result, "ci.yml/test")["failed_step"], "Run tests");
    assert_eq!(
        job(&result, "ci.yml/test")["reason"],
        "step-failed: step \"Run tests\" failed"
    );
    assert_eq!(job(&result, "ci.yml/test")["infrastructure"], false);
    assert_eq!(summary(&result, "ci.yml/lint"), pair("green", "passed"));

    for (scenario, reason, infrastructure) in [
        ("garbage", "unrecognised-output", false),
        // stderr starts with `panic:`: act itself died.
        ("garbage-exit-1", "act-fatal", true),
        ("empty", "no-result", false),
        ("auto-docker-down", "infra-docker-unavailable", true),
        (
            r#"{"jobs": {"test": "image-pull-fails"}}"#,
            "infra-image-pull-failed",
            true,
        ),
        (
            r#"{"jobs": {"test": "setup-failure"}}"#,
            "infra-setup-failed",
            true,
        ),
        (
            r#"{"jobs": {"test": "action-download-failed"}}"#,
            "action-download-failed",
            true,
        ),
        (
            r#"{"jobs": {"test": "container-killed"}}"#,
            "container-killed",
            true,
        ),
        (r#"{"jobs": {"test": "cancelled"}}"#, "cancelled", true),
        (r#"{"jobs": {"test": "no-result"}}"#, "no-result", false),
        (r#"{"jobs": {"test": "skipped"}}"#, "no-result", false),
        (
            r#"{"jobs": {"test": "skipped-unsupported-runner"}}"#,
            "unsupported-runner",
            false,
        ),
        // Success printed, but the process says it failed.
        (
            r#"{"default": "success", "exit_code": 1}"#,
            "exit-code-mismatch",
            false,
        ),
    ] {
        let setup = Setup::one();
        let (status, result) = setup.json(scenario, &[]);
        assert_eq!(status, 2, "{scenario}");
        assert_eq!(result["verdict"], "unknown", "{scenario}");
        assert_eq!(
            summary(&result, "ci.yml/test"),
            pair("unknown", reason),
            "{scenario}"
        );
        assert_eq!(
            job(&result, "ci.yml/test")["infrastructure"],
            infrastructure,
            "{scenario}"
        );
        assert_eq!(setup.runs(), 1, "{scenario}");
    }
}

#[test]
fn json_schema_and_table() {
    let setup = Setup::one();
    let red = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
    let (_, result) = setup.json(red, &[]);
    for key in [
        "branch",
        "commit",
        "tree",
        "verdict",
        "cached",
        "log_path",
        "duration_ms",
        "jobs",
    ] {
        assert!(result.get(key).is_some(), "missing {key}");
    }
    assert_eq!(result["branch"], "develop");
    assert_eq!(result["commit"], setup.repo.sha("HEAD"));
    assert_eq!(
        result["tree"],
        setup.repo.git(&["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(result["cached"], false);
    for job in result["jobs"].as_array().unwrap() {
        for key in [
            "job_id",
            "name",
            "verdict",
            "status",
            "reason",
            "reason_code",
            "reason_text",
            "infrastructure",
            "failed_step",
            "duration_ms",
        ] {
            assert!(job.get(key).is_some(), "job without {key}: {job}");
        }
    }
    // The log holds act's full output.
    let log = std::fs::read_to_string(result["log_path"].as_str().unwrap()).unwrap();
    assert!(log.starts_with("# git-land check of "), "{log}");
    assert!(
        log.contains("\"jobResult\":\"failure\"") || log.contains("\"jobResult\": \"failure\""),
        "{log}"
    );
    assert!(log.contains("# ---- stderr ----"));
    assert!(Path::new(result["log_path"].as_str().unwrap())
        .starts_with(setup.repo.state_dir().join("logs")));

    // The table (served from the cache now).
    let table = setup.check_with(&[], &[("ACT_STANDIN_SCENARIO", red)]);
    table.assert_status(1);
    let lines: Vec<&str> = table.stdout.lines().collect();
    assert!(
        lines[0].starts_with("JOB") && lines[0].contains("VERDICT") && lines[0].contains("REASON"),
        "{}",
        table.stdout
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("CI / lint") && line.trim_end().ends_with("green")),
        "{}",
        table.stdout
    );
    assert!(
        lines.iter().any(|line| line.starts_with("CI / Unit tests")
            && line.contains("red")
            && line.contains("step-failed: step \"Run tests\" failed")),
        "{}",
        table.stdout
    );
    assert!(
        table.stdout.contains("develop (") && table.stdout.contains("): red (cached, nothing ran)"),
        "{}",
        table.stdout
    );
    assert!(table.stdout.contains("\nlog: "), "{}", table.stdout);
}

#[test]
fn a_branch_or_commit_can_be_named() {
    let setup = Setup::one();
    let feature = setup
        .repo
        .branch("agent/feature", &[("src/app.txt", "feature\n")]);
    let (status, result) = {
        let run = setup.check_with(
            &["agent/feature", "--json"],
            &[("ACT_STANDIN_SCENARIO", "auto-pass")],
        );
        (
            run.status,
            serde_json::from_str::<Value>(&run.stdout).unwrap(),
        )
    };
    assert_eq!(status, 0);
    assert_eq!(result["branch"], "agent/feature");
    assert_eq!(result["commit"], feature);
    // The stand-in saw exactly that commit, in a directory that is not the
    // user's checkout.
    let calls = setup.calls();
    let run = calls.iter().find(|call| call["kind"] == "run").unwrap();
    assert_eq!(run["head"], feature);
    let cwd = PathBuf::from(run["cwd"].as_str().unwrap());
    assert!(
        cwd.starts_with(setup.repo.scratch_root()),
        "{}",
        cwd.display()
    );

    // A commit-ish instead of a branch.
    let run = setup.check_with(
        &["develop~0", "--json"],
        &[("ACT_STANDIN_SCENARIO", "auto-pass")],
    );
    run.assert_status(0);
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(result["branch"], Value::Null);
    assert_eq!(result["commit"], setup.repo.sha("develop"));

    // Neither: an error, not a verdict.
    let run = setup.check_with(&["no/such-branch"], &[]);
    run.assert_status(4);
    assert!(
        run.stderr.contains("neither a local branch nor a commit"),
        "{}",
        run.stderr
    );
    assert_eq!(run.stdout, "");
}

#[test]
fn the_users_checkout_is_never_touched() {
    let setup = Setup::one();
    let repo = &setup.repo;
    // Work in progress: a modified tracked file, an untracked file and a
    // staged one.
    repo.write_files(
        repo.path(),
        &[
            ("README.md", "# edited, not committed\n"),
            ("notes/todo.txt", "untracked\n"),
            ("staged.txt", "staged\n"),
        ],
    );
    repo.git(&["add", "staged.txt"]);
    let before = (
        repo.git(&["status", "--porcelain=v1", "--untracked-files=all"]),
        repo.sha("HEAD"),
        repo.git(&["symbolic-ref", "HEAD"]),
        repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        repo.git(&["stash", "list"]),
    );
    for scenario in ["auto-pass", "auto-fail", "garbage"] {
        let (_, result) = setup.json(scenario, &[("GIT_LAND_NO_CACHE", "1")]);
        // The committed content was checked, not the edits.
        assert_eq!(result["commit"], before.1);
    }
    let after = (
        repo.git(&["status", "--porcelain=v1", "--untracked-files=all"]),
        repo.sha("HEAD"),
        repo.git(&["symbolic-ref", "HEAD"]),
        repo.git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        repo.git(&["stash", "list"]),
    );
    assert_eq!(before, after);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
        "# edited, not committed\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("notes/todo.txt")).unwrap(),
        "untracked\n"
    );
    // Every run happened somewhere else, at the commit, and nothing of it
    // is left.
    let calls = setup.calls();
    let runs: Vec<&Value> = calls.iter().filter(|call| call["kind"] == "run").collect();
    assert_eq!(runs.len(), 3);
    for run in runs {
        assert_ne!(Path::new(run["cwd"].as_str().unwrap()), repo.path());
        assert_eq!(run["head"], before.1);
        assert!(
            !Path::new(run["cwd"].as_str().unwrap()).exists(),
            "scratch checkout left behind"
        );
    }
    assert_eq!(
        repo.git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

// ---- the recorded scenarios, end to end -------------------------------------

/// Replay a recording through the binary: its workflow files committed,
/// the stand-in printing what real act printed.
fn replay(fixture: &Fixture) -> Vec<String> {
    let name = fixture.name.as_str();
    let files: Vec<(&str, &str)> = fixture
        .files
        .iter()
        .map(|(file, text)| (file.as_str(), text.as_str()))
        .collect();
    let setup = Setup::new(&files);
    let secrets = fixture.expected["inputs"]["secrets"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !secrets.is_empty() {
        let file = setup.repo.root().join("my secrets.env");
        let text: String = secrets
            .iter()
            .map(|name| format!("{}=value-of-it\n", name.as_str().unwrap()))
            .collect();
        std::fs::write(&file, text).unwrap();
        setup.config(
            &format!("secrets_file = {}", toml_str(&file)),
            &format!("ubuntu-latest = \"{IMAGE}\"\n"),
        );
    }
    let (status, result) = setup.json(name, &[]);
    let mut problems = Vec::new();
    let expected = &fixture.expected;
    let want_status = match expected["overall"].as_str().unwrap() {
        "green" => 0,
        "red" => 1,
        _ => 2,
    };
    if status != want_status || result["verdict"] != expected["overall"] {
        problems.push(format!(
            "{name}: exit {status}, verdict {}, want {}",
            result["verdict"], expected["overall"]
        ));
    }
    let jobs = expected["jobs"].as_object().unwrap();
    for (key, want) in jobs {
        let id = key.replacen(':', "/", 1);
        let Some(got) = result["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["job_id"] == id.as_str())
        else {
            problems.push(format!("{name}: no job {id}"));
            continue;
        };
        let got = (
            got["status"].as_str().unwrap(),
            got["reason_code"].as_str().unwrap_or("passed"),
            got["failed_step"].as_str(),
        );
        let want_step = want["failed_step"]
            .as_str()
            .filter(|_| want["decided_by"] != "preflight");
        // The recording ran act with the secrets missing and got act's
        // schema error; the engine's preflight already stops at the missing
        // secret and never starts act. Unknown either way.
        if (name, id.as_str()) == ("invalid-schema-secrets-in-if", "ci.yml/notify")
            && (got.0, got.1) == ("unknown", "missing-secret")
        {
            continue;
        }
        if got.0 != want["verdict"]
            || got.1 != want["reason"]
            || (want_step.is_some() && got.2 != want_step)
        {
            problems.push(format!(
                "{name} {id}: got {got:?}, want {} / {} / {want_step:?}",
                want["verdict"], want["reason"]
            ));
        }
    }
    if jobs.is_empty() {
        // Nothing to list: one entry for the whole check, with the reason.
        let all = &result["jobs"][0];
        if all["job_id"] != "*" || all["reason_code"] != expected["run_reason"] || setup.runs() != 0
        {
            problems.push(format!(
                "{name}: want one `*` entry with {}, got {}",
                expected["run_reason"], result["jobs"]
            ));
        }
    } else if result["jobs"].as_array().unwrap().len() != jobs.len() {
        problems.push(format!(
            "{name}: {} jobs, want {}",
            result["jobs"].as_array().unwrap().len(),
            jobs.len()
        ));
    }
    // Every unknown says why.
    for got in result["jobs"].as_array().unwrap() {
        if got["verdict"] != "green" && got["reason"].as_str().is_none_or(str::is_empty) {
            problems.push(format!("{name}: {} has no reason", got["job_id"]));
        }
    }
    // Preflight never spends Docker time when it settles every job.
    let all_preflight =
        !jobs.is_empty() && jobs.values().all(|want| want["decided_by"] == "preflight");
    if all_preflight && setup.runs() != 0 {
        problems.push(format!(
            "{name}: act was run although preflight decides every job"
        ));
    }
    problems
}

/// One scenario per row of the spike list (plan 02, step 0) and of the
/// case table in the findings note, with verdict and reason.
#[test]
fn every_recorded_scenario_gives_its_verdict_and_reason() {
    // Recordings made with `-j`, `--matrix` or `-W` are about invocations
    // the engine never makes; a killed run cannot be replayed as killed
    // (the timeout tests below cover it). Everything else is replayed.
    let fixtures: Vec<Fixture> = all_fixtures()
        .into_iter()
        .filter(|fixture| {
            fixture.is_run()
                && fixture.expected["inputs"]["job_filter"].is_null()
                && !fixture.killed_by_engine()
        })
        .collect();
    assert_eq!(fixtures.len(), 60, "replayable recordings");
    let threads = 6;
    let problems: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|worker| {
                let fixtures = &fixtures;
                scope.spawn(move || {
                    fixtures
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| index % threads == worker)
                        .flat_map(|(_, fixture)| replay(fixture))
                        .collect::<Vec<String>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// ---- preflight through the binary -------------------------------------------

const SECRET_AND_MAC: &str = "name: CI
on: [pull_request]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: make
  deploy:
    runs-on: ubuntu-latest
    steps:
      - name: Use token
        run: ./deploy.sh
        env:
          TOKEN: ${{ secrets.DEPLOY_TOKEN }}
  mac:
    runs-on: macos-latest
    steps:
      - run: make
  api:
    runs-on: ubuntu-latest
    steps:
      - run: gh api /user
        env:
          GH_TOKEN: ${{ github.token }}
";

#[test]
fn preflight_unknowns_do_not_stop_the_other_jobs() {
    let setup = Setup::new(&[("ci.yml", SECRET_AND_MAC)]);
    // The stand-in says everything passed; three jobs must not believe it.
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(summary(&result, "ci.yml/build"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/deploy"),
        pair("unknown", "missing-secret")
    );
    assert_eq!(
        summary(&result, "ci.yml/mac"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/api"),
        pair("unknown", "missing-secret")
    );
    assert!(job(&result, "ci.yml/deploy")["reason"]
        .as_str()
        .unwrap()
        .contains("secrets.DEPLOY_TOKEN"));
    assert!(job(&result, "ci.yml/mac")["reason"]
        .as_str()
        .unwrap()
        .contains("macos-latest"));
    assert!(job(&result, "ci.yml/api")["reason"]
        .as_str()
        .unwrap()
        .contains("github.token"));
    assert_eq!(setup.runs(), 1, "one invocation for all jobs");
    let argv = setup.last_argv();
    assert!(
        !argv
            .iter()
            .any(|arg| arg == "-j" || arg == "--job" || arg == "--matrix" || arg == "-n"),
        "{argv:?}"
    );

    // A real failure next to them is still red.
    let setup = Setup::new(&[("ci.yml", SECRET_AND_MAC)]);
    let (status, result) = setup.json(r#"{"jobs": {"build": "failure"}}"#, &[]);
    assert_eq!(status, 1);
    assert_eq!(summary(&result, "ci.yml/build"), pair("red", "step-failed"));
}

#[test]
fn when_every_job_is_unknown_before_the_run_act_is_not_started() {
    let only_flagged = "name: CI\non: [pull_request]\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: make\n  win:\n    runs-on: windows-latest\n    steps:\n      - run: make\n";
    let setup = Setup::new(&[("ci.yml", only_flagged)]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/mac"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/win"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(setup.runs(), 0);
    let log = std::fs::read_to_string(result["log_path"].as_str().unwrap()).unwrap();
    assert!(log.contains("act was not run"), "{log}");
}

#[test]
fn the_github_token_is_blanked_unless_the_config_opts_in() {
    let setup = Setup::new(&[("ci.yml", SECRET_AND_MAC)]);
    setup.json("auto-pass", &[]);
    let argv = setup.last_argv();
    let at = argv
        .iter()
        .position(|arg| arg == "-s")
        .expect("-s in the argv");
    assert_eq!(argv[at + 1], "GITHUB_TOKEN=");

    let setup = Setup::with_config(
        &[("ci.yml", SECRET_AND_MAC)],
        "pass_github_token = true",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let (_, result) = setup.json("auto-pass", &[]);
    assert_eq!(summary(&result, "ci.yml/api"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/deploy"),
        pair("unknown", "missing-secret")
    );
    assert!(!setup
        .last_argv()
        .iter()
        .any(|arg| arg.contains("GITHUB_TOKEN")));
}

#[test]
fn secrets_and_vars_files_provide_names_and_never_leak_values() {
    let workflow = "name: CI\non: [pull_request]\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Use token\n        run: ./deploy.sh ${{ vars.DEPLOY_REGION }}\n        env:\n          TOKEN: ${{ secrets.DEPLOY_TOKEN }}\n";
    let setup = Setup::new(&[("ci.yml", workflow)]);
    let (_, result) = setup.json("auto-pass", &[]);
    assert_eq!(
        summary(&result, "ci.yml/deploy"),
        pair("unknown", "missing-secret")
    );
    assert_eq!(setup.runs(), 0);

    let secrets = setup.repo.root().join("machine secrets.env");
    let vars = setup.repo.root().join("machine vars.env");
    std::fs::write(&secrets, "# local\nDEPLOY_TOKEN=hunter2-very-secret\n").unwrap();
    std::fs::write(&vars, "DEPLOY_REGION=eu-central-7\n").unwrap();
    setup.config(
        &format!(
            "secrets_file = {}\nvars_file = {}",
            toml_str(&secrets),
            toml_str(&vars)
        ),
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let run = setup.check_with(&["--json"], &[("ACT_STANDIN_SCENARIO", "auto-pass")]);
    run.assert_status(0);
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary(&result, "ci.yml/deploy"), pair("green", "passed"));
    let argv = setup.last_argv();
    let at = argv.iter().position(|arg| arg == "--secret-file").unwrap();
    assert_eq!(Path::new(&argv[at + 1]), secrets);
    let at = argv.iter().position(|arg| arg == "--var-file").unwrap();
    assert_eq!(Path::new(&argv[at + 1]), vars);
    // The values appear nowhere: not in the output, the log or the state.
    let mut haystack = format!("{}{}{}", run.stdout, run.stderr, argv.join(" "));
    for entry in walk(&setup.repo.state_dir()) {
        haystack.push_str(&String::from_utf8_lossy(
            &std::fs::read(entry).unwrap_or_default(),
        ));
    }
    assert!(
        !haystack.contains("hunter2-very-secret"),
        "the secret value leaked"
    );

    // A changed variable is a changed answer: not served from the cache.
    assert_eq!(setup.runs(), 1);
    std::fs::write(&vars, "DEPLOY_REGION=us-east-9\n").unwrap();
    setup.json("auto-pass", &[]);
    assert_eq!(setup.runs(), 2);
    // A configured file that is missing is a setup error, not a verdict.
    std::fs::remove_file(&secrets).unwrap();
    let run = setup.check_with(&[], &[]);
    run.assert_status(4);
    assert!(run.stderr.contains("act.secrets_file"), "{}", run.stderr);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn without_a_platform_map_act_is_never_started() {
    let setup = Setup::with_config(&[("ci.yml", WORKFLOW)], "", "");
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/lint"),
        pair("unknown", "no-platform-map")
    );
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("unknown", "no-platform-map")
    );
    assert!(job(&result, "ci.yml/test")["reason"]
        .as_str()
        .unwrap()
        .contains("act.platforms"));
    assert_eq!(setup.runs(), 0, "act would prompt and die");

    // The repository's .actrc supplies the map; it is passed on explicitly.
    setup.repo.commit_file(
        setup.repo.path(),
        ".actrc",
        "-P ubuntu-latest=example/image:1\n--pull=false\n",
        "add an actrc",
    );
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 0, "{result}");
    let argv = setup.last_argv();
    let at = argv.iter().position(|arg| arg == "-P").unwrap();
    assert_eq!(argv[at + 1], "ubuntu-latest=example/image:1");

    // The user's actrc counts as well (HOME is the test's own).
    let setup = Setup::with_config(&[("ci.yml", WORKFLOW)], "", "");
    std::fs::write(
        setup.repo.root().join("home/.actrc"),
        "-P ubuntu-latest=home/image:2\n",
    )
    .unwrap();
    let (status, _) = setup.json("auto-pass", &[]);
    assert_eq!(status, 0);
    assert!(setup
        .last_argv()
        .contains(&"ubuntu-latest=home/image:2".to_string()));

    // An actrc flag that changes what runs makes everything unknown.
    let setup = Setup::one();
    setup.repo.commit_file(
        setup.repo.path(),
        ".actrc",
        "--matrix version:18\n",
        "a dangerous actrc",
    );
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("unknown", "unsupported-actrc")
    );
    assert_eq!(setup.runs(), 0);
}

#[test]
fn no_job_for_the_event_and_invalid_workflows() {
    let push_only = "name: CI\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: make\n";
    let setup = Setup::new(&[("ci.yml", push_only)]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(summary(&result, "*"), pair("unknown", "no-jobs-for-event"));
    assert_eq!(setup.runs(), 0);

    // No workflow directory at all.
    let repo = TestRepo::new();
    repo.write_local_config(&format!("[act]\nbinary = {}\n", toml_str(act_standin())));
    let run = repo.land(&["check", "--json"]);
    run.assert_status(2);
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(summary(&result, "*"), pair("unknown", "no-jobs-for-event"));

    let setup = Setup::new(&[
        ("ci.yml", WORKFLOW),
        ("broken.yml", "name: x\njobs:\n  a: [\n"),
    ]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("unknown", "workflow-invalid")
    );
    assert!(job(&result, "ci.yml/test")["reason"]
        .as_str()
        .unwrap()
        .contains("broken.yml"));
}

#[test]
fn a_missing_act_binary_is_unknown_not_an_error() {
    let setup = Setup::one();
    setup.repo.write_local_config(&format!(
        "[act]\nbinary = \"/nonexistent/dir/act\"\nmachine_lock = false\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n"
    ));
    let run = setup.check_with(&["--json"], &[]);
    run.assert_status(2);
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("unknown", "act-not-runnable")
    );
    assert_eq!(job(&result, "ci.yml/test")["infrastructure"], true);
}

// ---- if_skipped --------------------------------------------------------------

const GATED: &str = "name: CI
on: [pull_request]
jobs:
  detect:
    runs-on: ubuntu-latest
    steps:
      - run: ./detect.sh
  test-macos:
    needs: detect
    if: needs.detect.outputs.macos == 'true'
    runs-on: macos-latest
    steps:
      - run: make test
  integration:
    needs: detect
    if: needs.detect.outputs.integration == 'true'
    runs-on: ubuntu-latest
    steps:
      - run: make integration
";

fn act_line(job: &str, result: &str, level: &str, msg: &str) -> String {
    serde_json::json!({"dryrun": false, "job": format!("CI/{job}"), "jobID": job, "jobResult": result, "level": level, "matrix": {}, "msg": msg}).to_string()
}

fn raw(lines: &[String], exit_code: i32) -> String {
    serde_json::json!({"raw": {"stdout": lines.join("\n") + "\n", "stderr": "", "exit_code": exit_code}}).to_string()
}

#[test]
fn if_skipped_strict_and_not_applicable() {
    let verbose_output = raw(
        &[
            act_line("detect", "success", "info", "🏁  Job succeeded"),
            act_line(
                "test-macos",
                "skipped",
                "debug",
                "Skipping job 'test-macos' due to 'needs.detect.outputs.macos == 'true''",
            ),
            act_line(
                "integration",
                "skipped",
                "debug",
                "Skipping job 'integration' due to 'needs.detect.outputs.integration == 'true''",
            ),
        ],
        0,
    );
    let quiet_output = raw(
        &[act_line("detect", "success", "info", "🏁  Job succeeded")],
        0,
    );

    // Strict (the default): a job that did not run is unknown.
    let setup = Setup::new(&[("ci.yml", GATED)]);
    let (status, result) = setup.json(&quiet_output, &[]);
    assert_eq!(status, 2);
    assert_eq!(summary(&result, "ci.yml/detect"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/test-macos"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("unknown", "skipped-by-condition")
    );
    assert!(
        !setup.last_argv().contains(&"-v".to_string()),
        "-v only where it is needed"
    );

    // not-applicable: neutral, with act's own word for it.
    let setup = Setup::with_config(
        &[("ci.yml", GATED)],
        "if_skipped = \"not-applicable\"",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let (status, result) = setup.json(&verbose_output, &[]);
    assert_eq!(status, 0, "{result}");
    assert_eq!(result["verdict"], "green");
    assert_eq!(summary(&result, "ci.yml/detect"), pair("green", "passed"));
    for id in ["ci.yml/test-macos", "ci.yml/integration"] {
        assert_eq!(summary(&result, id), pair("skipped", "not-applicable"));
        // Never shown as green, in no field.
        assert_eq!(job(&result, id)["verdict"], "unknown");
    }
    assert_eq!(setup.last_argv().last().unwrap(), "-v");
    let table = setup.check_with(&[], &[("ACT_STANDIN_SCENARIO", &verbose_output)]);
    table.assert_status(0);
    assert!(
        table
            .stdout
            .lines()
            .any(|line| line.starts_with("CI / test-macos")
                && line.contains("skipped")
                && !line.contains("green")),
        "{}",
        table.stdout
    );

    // not-applicable without the evidence: still unknown.
    let setup = Setup::with_config(
        &[("ci.yml", GATED)],
        "if_skipped = \"not-applicable\"",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let (status, result) = setup.json(&quiet_output, &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/test-macos"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("unknown", "skipped-by-condition")
    );

    // The upstream failed: nothing is "not applicable" then.
    let setup = Setup::with_config(
        &[("ci.yml", GATED)],
        "if_skipped = \"not-applicable\"",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let failed = raw(
        &[
            serde_json::json!({"dryrun": false, "job": "CI/detect", "jobID": "detect", "level": "info", "matrix": {}, "msg": "❌  Failure", "stage": "Main", "step": "./detect.sh", "stepID": ["0"], "stepResult": "failure"}).to_string(),
            act_line("detect", "failure", "info", "🏁  Job failed"),
            act_line("integration", "skipped", "debug", "Skipping job 'integration' due to 'needs.detect.outputs.integration == 'true''"),
        ],
        1,
    );
    let (status, result) = setup.json(&failed, &[]);
    assert_eq!(status, 1);
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("unknown", "upstream-not-green")
    );

    // Only skipped jobs and nothing green: not green.
    let only_gated = "name: CI\non: [pull_request]\njobs:\n  integration:\n    if: github.event_name == 'push'\n    runs-on: ubuntu-latest\n    steps:\n      - run: make\n";
    let setup = Setup::with_config(
        &[("ci.yml", only_gated)],
        "if_skipped = \"not-applicable\"",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    let skipped = raw(
        &[act_line(
            "integration",
            "skipped",
            "debug",
            "Skipping job 'integration' due to 'github.event_name == 'push''",
        )],
        0,
    );
    let (status, result) = setup.json(&skipped, &[]);
    assert_eq!(status, 2);
    assert_eq!(result["verdict"], "unknown");
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("skipped", "not-applicable")
    );
}

// ---- cache -------------------------------------------------------------------

#[test]
fn the_second_check_of_a_commit_does_not_run_act() {
    let setup = Setup::one();
    let (_, first) = setup.json("auto-pass", &[]);
    assert_eq!(first["cached"], false);
    assert_eq!(setup.runs(), 1);
    // Whatever act would say now: it is not asked.
    let (status, second) = setup.json("auto-fail", &[]);
    assert_eq!(status, 0);
    assert_eq!(second["cached"], true);
    assert_eq!(second["verdict"], "green");
    assert_eq!(second["jobs"], first["jobs"]);
    assert_eq!(second["log_path"], first["log_path"]);
    assert_eq!(setup.runs(), 1);

    // A red is cached too.
    let setup = Setup::one();
    let (status, _) = setup.json("auto-fail", &[]);
    assert_eq!(status, 1);
    let (status, second) = setup.json("auto-pass", &[]);
    assert_eq!((status, &second["cached"]), (1, &Value::Bool(true)));
    assert_eq!(setup.runs(), 1);
    // ... until the cache is bypassed.
    let (status, third) = setup.json("auto-pass", &[("GIT_LAND_NO_CACHE", "1")]);
    assert_eq!((status, &third["cached"]), (0, &Value::Bool(false)));
    assert_eq!(setup.runs(), 2);
}

#[test]
fn the_cache_is_keyed_by_tree_not_by_commit() {
    let setup = Setup::one();
    setup.json("auto-pass", &[]);
    // Another commit with the same content.
    setup
        .repo
        .git(&["commit", "--quiet", "--allow-empty", "-m", "same tree"]);
    let (status, result) = setup.json("auto-fail", &[]);
    assert_eq!(status, 0);
    assert_eq!(result["cached"], true);
    assert_eq!(
        result["commit"],
        setup.repo.sha("HEAD"),
        "the commit asked for, not the one that ran"
    );
    assert_eq!(setup.runs(), 1);
}

#[test]
fn the_cache_is_invalidated_by_everything_that_changes_the_answer() {
    let setup = Setup::one();
    let pass = |env: &[(&str, &str)]| setup.json("auto-pass", env).1["cached"].as_bool().unwrap();
    assert!(!pass(&[]));
    assert!(pass(&[]));
    assert_eq!(setup.runs(), 1);

    // Another act version.
    assert!(!pass(&[("ACT_STANDIN_VERSION", "0.2.90")]));
    assert!(pass(&[("ACT_STANDIN_VERSION", "0.2.90")]));
    assert!(pass(&[]), "the result for the first version is still there");
    assert_eq!(setup.runs(), 2);

    // Another image for the runner label.
    setup.config("", "ubuntu-latest = \"another/image:2\"\n");
    assert!(!pass(&[]));
    assert_eq!(setup.runs(), 3);
    // Token, if_skipped and pull settings.
    for keys in [
        "pass_github_token = true",
        "if_skipped = \"not-applicable\"",
        "pull = true",
        "event = \"push\"",
    ] {
        setup.config(keys, "ubuntu-latest = \"another/image:2\"\n");
        assert!(!pass(&[]), "{keys}");
        assert!(pass(&[]), "{keys}");
    }
    assert_eq!(setup.runs(), 7);
    // The target branch is the base of the event payload.
    setup.repo.write_config("[target]\nbranch = \"main\"\n");
    assert!(!pass(&[]));
    std::fs::remove_file(setup.repo.path().join(".git-land.toml")).unwrap();
    // A user-level actrc.
    std::fs::write(
        setup.repo.root().join("home/.actrc"),
        "-P ubuntu-20.04=old/image:1\n",
    )
    .unwrap();
    assert!(!pass(&[]));
    assert_eq!(setup.runs(), 9);
    // Settings that do not change the answer keep the cache.
    setup.config("pull = true", "ubuntu-latest = \"another/image:2\"\n");
    pass(&[]);
    setup.config(
        "pull = true\ntimeout_minutes = 5\nconcurrency = 7",
        "ubuntu-latest = \"another/image:2\"\n",
    );
    assert!(pass(&[]));

    // A changed workflow file, and any other changed file.
    let before = setup.runs();
    setup.repo.commit_file(
        setup.repo.path(),
        ".github/workflows/ci.yml",
        &WORKFLOW.replace("./lint.sh", "./lint.sh --strict"),
        "stricter lint",
    );
    assert!(!pass(&[]));
    setup
        .repo
        .commit_file(setup.repo.path(), "src/app.txt", "code\n", "code");
    assert!(!pass(&[]));
    assert!(pass(&[]));
    assert_eq!(setup.runs(), before + 2);
}

#[test]
fn infrastructure_unknowns_are_not_cached() {
    let setup = Setup::one();
    for _ in 0..2 {
        let (status, result) = setup.json("auto-pass", &[("ACT_STANDIN_DOCKER_DOWN", "1")]);
        assert_eq!(status, 2);
        assert_eq!(result["cached"], false);
        assert_eq!(
            summary(&result, "ci.yml/test"),
            pair("unknown", "infra-docker-unavailable")
        );
    }
    assert_eq!(setup.runs(), 2, "a Docker hiccup must not stick");
    // Docker is back: the real answer, and that one is kept.
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!((status, result["cached"].as_bool()), (0, Some(false)));
    let (_, result) = setup.json("auto-pass", &[("ACT_STANDIN_DOCKER_DOWN", "1")]);
    assert_eq!(result["cached"], true);
    assert_eq!(setup.runs(), 3);

    // Output nobody understands is not kept either; a deterministic
    // unknown next to a green is.
    let setup = Setup::one();
    setup.json("garbage", &[]);
    setup.json("garbage", &[]);
    assert_eq!(setup.runs(), 2);
    let setup = Setup::new(&[("ci.yml", SECRET_AND_MAC)]);
    setup.json("auto-pass", &[]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!((status, result["cached"].as_bool()), (2, Some(true)));
    assert_eq!(setup.runs(), 1);
}

// ---- timeout -----------------------------------------------------------------

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn alive(pid: i64) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_gone(pid: i64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

#[test]
fn a_hanging_run_is_killed_and_is_unknown_timeout() {
    for extra in [vec![], vec![("ACT_STANDIN_ON_SIGTERM", "cancel")]] {
        let setup = Setup::one();
        let mut env = vec![("GIT_LAND_ACT_TIMEOUT_SECONDS", "1")];
        env.extend(extra.iter().copied());
        let (status, result) = setup.json("auto-hang", &env);
        let finished = unix_now();
        assert_eq!(status, 2);
        // From the moment act started (the binary's own start-up does not
        // count): one second of timeout, the kill, and the look for
        // leftover containers (four `docker ps` about three seconds
        // apart in all; slow on a loaded machine).
        let act_started = setup
            .calls()
            .iter()
            .find(|call| call["kind"] == "run")
            .unwrap()["epoch"]
            .as_f64()
            .unwrap();
        let elapsed = finished - act_started;
        assert!(elapsed < 45.0, "the kill took {elapsed:.1}s");
        for id in ["ci.yml/lint", "ci.yml/test"] {
            assert_eq!(summary(&result, id), pair("unknown", "timeout"));
            assert_eq!(job(&result, id)["infrastructure"], true);
        }
        // No orphan: the stand-in (which sleeps for an hour) is gone.
        let calls = setup.calls();
        let run = calls.iter().find(|call| call["kind"] == "run").unwrap();
        assert!(
            wait_gone(run["pid"].as_i64().unwrap()),
            "act outlived the check"
        );
        let log = std::fs::read_to_string(result["log_path"].as_str().unwrap()).unwrap();
        assert!(
            log.contains("killed by git-land after the timeout"),
            "{log}"
        );
        // A timeout is not cached.
        let (_, again) = setup.json("auto-pass", &[]);
        assert_eq!(
            (again["cached"].as_bool(), again["verdict"].as_str()),
            (Some(false), Some("green"))
        );
        assert_eq!(setup.runs(), 2);
    }
}

#[test]
fn a_run_that_ignores_sigterm_is_killed_with_its_whole_process_group() {
    let setup = Setup::one();
    let pids = setup.repo.root().join("pids of the fake");
    // An `act` that ignores SIGTERM, with a child that does the same, and
    // that would even print a success line if it were allowed to go on.
    let fake = write_script(
        &setup.repo.root().join("fake bin"),
        "act",
        &format!(
            "if [ \"$1\" = \"--version\" ]; then echo 'act version 9.9.9'; exit 0; fi\n\
             trap '' TERM\n\
             sleep 300 &\n\
             echo \"$$ $!\" > '{}'\n\
             echo '{}'\n\
             wait\n",
            pids.display(),
            act_line("lint", "success", "info", "🏁  Job succeeded").replace('\'', "'\\''"),
        ),
    );
    setup.repo.write_local_config(&format!(
        "[act]\nbinary = {}\nmachine_lock = false\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n",
        toml_str(&fake)
    ));
    let run = setup.check_with(
        &["--json"],
        &[
            ("GIT_LAND_ACT_TIMEOUT_SECONDS", "1"),
            ("GIT_LAND_ACT_KILL_GRACE_SECONDS", "1"),
        ],
    );
    let finished = std::time::SystemTime::now();
    run.assert_status(2);
    // One second of timeout, one of grace, then SIGKILL; counted from the
    // moment the fake act started.
    let act_started = std::fs::metadata(&pids).unwrap().modified().unwrap();
    let elapsed = finished.duration_since(act_started).unwrap_or_default();
    assert!(
        elapsed < Duration::from_secs(25),
        "the kill took {elapsed:?}"
    );
    let result: Value = serde_json::from_str(&run.stdout).unwrap();
    // `lint` printed a complete success line before the kill and keeps it
    // (R1); `test` printed nothing and is a timeout. Never red.
    assert_eq!(summary(&result, "ci.yml/lint"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("unknown", "timeout"));
    assert_eq!(result["verdict"], "unknown");
    let text = std::fs::read_to_string(&pids).unwrap();
    for pid in text.split_whitespace() {
        assert!(
            wait_gone(pid.parse().unwrap()),
            "process {pid} of act's group survived"
        );
    }
}

// ---- machine lock ------------------------------------------------------------

/// Start one check per setup at the same time; the start times of the
/// stand-in runs (seconds).
fn concurrent_run_starts(setups: &[Setup], lock: &Path) -> Vec<f64> {
    // A freshly built binary can take long to start the first time (the
    // system inspects it); that must not look like waiting for a lock.
    setups[0].repo.land(&["--version"]).assert_success();
    let children: Vec<_> = setups
        .iter()
        .map(|setup| {
            setup
                .repo
                .land_command(setup.repo.path())
                .args(["check", "--json"])
                .env("ACT_STANDIN_LOG", &setup.log)
                .env("ACT_STANDIN_SCENARIO", "auto-pass")
                .env("ACT_STANDIN_SLEEP", "3")
                .env("GIT_LAND_MACHINE_LOCK", lock)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn git-land")
        })
        .collect();
    for mut child in children {
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }
    setups
        .iter()
        .map(|setup| {
            let calls = setup.calls();
            calls.iter().find(|call| call["kind"] == "run").unwrap()["epoch"]
                .as_f64()
                .unwrap()
        })
        .collect()
}

#[test]
fn machine_lock_serialises_concurrent_checks() {
    // Two repositories, as on a real machine: the lock is outside both.
    let lock_dir = tempfile::tempdir().unwrap();
    let lock = lock_dir.path().join("dir with spaces").join("act.lock");
    let setups = [Setup::one(), Setup::one()];
    for setup in &setups {
        setup.repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = true\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n",
            toml_str(act_standin())
        ));
    }
    let starts = concurrent_run_starts(&setups, &lock);
    let gap = (starts[0] - starts[1]).abs();
    assert!(
        gap >= 2.9,
        "the second act started {gap:.2}s after the first, which runs for 3s"
    );
    assert!(lock.is_file());
}

#[test]
fn without_the_machine_lock_checks_overlap() {
    let lock_dir = tempfile::tempdir().unwrap();
    let setups = [Setup::one(), Setup::one()];
    let starts = concurrent_run_starts(&setups, &lock_dir.path().join("act.lock"));
    let gap = (starts[0] - starts[1]).abs();
    assert!(gap < 2.5, "the runs did not overlap (gap {gap:.2}s)");
    // Each run still has its own artifact port and directories.
    let ports: Vec<String> = setups
        .iter()
        .map(|setup| {
            let argv = setup.last_argv();
            let at = argv
                .iter()
                .position(|arg| arg == "--artifact-server-port")
                .unwrap();
            argv[at + 1].clone()
        })
        .collect();
    assert_ne!(ports[0], ports[1]);
    assert!(ports
        .iter()
        .all(|port| port.parse::<u16>().is_ok_and(|port| port > 0)));
}

#[test]
fn the_invocation_is_the_recommended_one() {
    let setup = Setup::one();
    setup.json("auto-pass", &[]);
    let argv = setup.last_argv();
    let state = setup.repo.state_dir();
    assert_eq!(
        &argv[..5],
        [
            "pull_request",
            "--json",
            "--rm",
            "--pull=false",
            "--action-offline-mode"
        ]
    );
    let value = |flag: &str| {
        argv[argv
            .iter()
            .position(|arg| arg == flag)
            .unwrap_or_else(|| panic!("no {flag} in {argv:?}"))
            + 1]
        .clone()
    };
    assert_eq!(value("-P"), format!("ubuntu-latest={IMAGE}"));
    assert_eq!(value("-s"), "GITHUB_TOKEN=");
    assert!(Path::new(&value("-e")).starts_with(state.join("events")));
    assert_eq!(
        Path::new(&value("--action-cache-path")),
        state.join("act/actions")
    );
    assert_eq!(
        Path::new(&value("--cache-server-path")),
        state.join("act/cache")
    );
    assert!(Path::new(&value("--artifact-server-path")).starts_with(state.join("act/artifacts")));
    assert!(value("--artifact-server-port").parse::<u16>().unwrap() > 0);
    // The event file and the artifact directory of the run are gone again.
    assert!(!Path::new(&value("-e")).exists());
    assert!(!Path::new(&value("--artifact-server-path")).exists());
}

// ---- context the engine cannot vouch for ------------------------------------

/// The reviewer's first repro: a step guarded by a condition on context
/// that differs locally. act skips the step and prints success.
const STEP_GUARDS: &str = "name: CI
on: pull_request
jobs:
  forkguard:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        if: github.event.pull_request.head.repo.full_name == github.repository
        run: exit 1
  repoguard:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        if: github.repository == 'acme/app'
        run: exit 1
  actorguard:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        if: github.actor != 'dependabot[bot]'
        run: exit 1
  title:
    runs-on: ubuntu-latest
    steps:
      - run: ./lint-title.sh \"${{ github.event.pull_request.title }}\"
  plain:
    runs-on: ubuntu-latest
    steps:
      - if: always() && github.event_name == 'pull_request'
        run: echo ${{ github.sha }} ${{ github.event.pull_request.head.sha }}
";

#[test]
fn a_step_condition_on_untrusted_context_is_never_green() {
    // No remote that names a repository: nothing about the repository can
    // be vouched for. The stand-in says every job passed.
    let setup = Setup::new(&[("ci.yml", STEP_GUARDS)]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    for id in ["forkguard", "repoguard", "actorguard", "title"] {
        assert_eq!(
            summary(&result, &format!("ci.yml/{id}")),
            pair("unknown", "untrusted-context"),
            "{id}"
        );
        assert_eq!(
            job(&result, &format!("ci.yml/{id}"))["infrastructure"],
            false
        );
    }
    assert!(job(&result, "ci.yml/repoguard")["reason"]
        .as_str()
        .unwrap()
        .contains("github.repository"));
    assert!(job(&result, "ci.yml/title")["reason"]
        .as_str()
        .unwrap()
        .contains("github.event.pull_request.title"));
    assert_eq!(summary(&result, "ci.yml/plain"), pair("green", "passed"));
    assert!(!setup
        .last_argv()
        .iter()
        .any(|arg| arg.contains("GITHUB_REPOSITORY")));

    // The target remote names the repository: act is told, the payload
    // says "same repository", and the two repository guards can be judged.
    let setup = Setup::new(&[("ci.yml", STEP_GUARDS)]);
    setup
        .repo
        .git(&["remote", "add", "origin", "git@github.com:acme/app.git"]);
    let (status, result) = setup.json("auto-pass", &[]);
    assert_eq!(status, 2);
    assert_eq!(
        summary(&result, "ci.yml/forkguard"),
        pair("green", "passed")
    );
    assert_eq!(
        summary(&result, "ci.yml/repoguard"),
        pair("green", "passed")
    );
    assert_eq!(
        summary(&result, "ci.yml/actorguard"),
        pair("unknown", "untrusted-context")
    );
    assert_eq!(
        summary(&result, "ci.yml/title"),
        pair("unknown", "untrusted-context")
    );
    let argv = setup.last_argv();
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--env", "GITHUB_REPOSITORY=acme/app"]),
        "{argv:?}"
    );
    // Another repository name is another answer.
    let (_, again) = setup.json("auto-pass", &[]);
    assert_eq!(again["cached"], true);
    setup.repo.git(&[
        "remote",
        "set-url",
        "origin",
        "https://github.com/other/name.git",
    ]);
    let (_, renamed) = setup.json("auto-pass", &[]);
    assert_eq!(renamed["cached"], false);
    // The scratch checkout itself has no remote to push to.
    let calls = setup.calls();
    let run = calls
        .iter()
        .rev()
        .find(|call| call["kind"] == "run")
        .unwrap();
    assert_eq!(run["head"], setup.repo.sha("HEAD"));
}

#[test]
fn not_applicable_needs_an_upstream_that_reads_nothing_untrusted() {
    // The reviewer's second repro: the gate's output is computed from
    // context that differs locally.
    let gate = |expr: &str| {
        format!(
            "name: CI\non: pull_request\njobs:\n  changes:\n    runs-on: ubuntu-latest\n    outputs:\n      run: ${{{{ steps.d.outputs.run }}}}\n    steps:\n      - id: d\n        run: echo \"run={expr}\" >> \"$GITHUB_OUTPUT\"\n  test:\n    needs: changes\n    if: needs.changes.outputs.run == 'true'\n    runs-on: ubuntu-latest\n    steps:\n      - name: Run tests\n        run: exit 1\n"
        )
    };
    let skipped = raw(
        &[
            act_line("changes", "success", "info", "🏁  Job succeeded"),
            act_line(
                "test",
                "skipped",
                "debug",
                "Skipping job 'test' due to 'needs.changes.outputs.run == 'true''",
            ),
        ],
        0,
    );
    let platforms = format!("ubuntu-latest = \"{IMAGE}\"\n");
    let neutral = "if_skipped = \"not-applicable\"";
    for untrusted in [
        "${{ github.event.pull_request.head.repo.full_name == github.repository }}",
        "${{ github.actor == 'me' }}",
        "${{ github.sha }}",
    ] {
        let workflow = gate(untrusted);
        let setup = Setup::with_config(&[("ci.yml", &workflow)], neutral, &platforms);
        let (status, result) = setup.json(&skipped, &[]);
        assert_eq!(status, 2, "{untrusted}: {result}");
        assert_ne!(result["verdict"], "green", "{untrusted}");
        assert_eq!(
            job(&result, "ci.yml/test")["status"],
            "unknown",
            "{untrusted}"
        );
        let reason = job(&result, "ci.yml/test")["reason"].as_str().unwrap();
        // Either the gate job is unknown itself (it reads a field the
        // local event lacks) or its output is not vouched for.
        assert!(reason.contains("changes"), "{reason}");
    }
    // A machine variable in the gate, even one this machine provides.
    let vars = std::env::temp_dir().join(format!("git-land-vars-{}", std::process::id()));
    std::fs::write(&vars, "RUN_TESTS=false\n").unwrap();
    let workflow = gate("true").replace(
        "needs.changes.outputs.run == 'true'",
        "vars.RUN_TESTS == 'true'",
    );
    let setup = Setup::with_config(
        &[("ci.yml", &workflow)],
        &format!("{neutral}\nvars_file = {}", toml_str(&vars)),
        &platforms,
    );
    let by_var = raw(
        &[
            act_line("changes", "success", "info", "🏁  Job succeeded"),
            act_line(
                "test",
                "skipped",
                "debug",
                "Skipping job 'test' due to 'vars.RUN_TESTS == 'true''",
            ),
        ],
        0,
    );
    let (status, result) = setup.json(&by_var, &[]);
    std::fs::remove_file(&vars).unwrap();
    assert_eq!(status, 2);
    assert_eq!(job(&result, "ci.yml/test")["status"], "unknown");

    // Computed from the checked-out files: the same on GitHub, so the
    // skip counts.
    let workflow = gate("$([ -d suite ] && echo true || echo false)");
    let setup = Setup::with_config(&[("ci.yml", &workflow)], neutral, &platforms);
    let (status, result) = setup.json(&skipped, &[]);
    assert_eq!(status, 0, "{result}");
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("skipped", "not-applicable")
    );
}

// ---- runs that contradict each other ----------------------------------------

#[test]
fn a_green_after_a_red_of_the_same_tree_is_never_cached() {
    let fail = r#"{"jobs": {"test": {"result": "failure", "step": "Run tests"}}}"#;
    let setup = Setup::one();
    let (status, _) = setup.json(fail, &[]);
    assert_eq!(status, 1);
    // The confirming run is green: a real result, but flagged, and the
    // red on record is not replaced by it.
    let (status, confirm) = setup.json("auto-pass", &[("GIT_LAND_NO_CACHE", "1")]);
    assert_eq!(status, 0);
    assert_eq!(confirm["verdict"], "green");
    assert_eq!(summary(&confirm, "ci.yml/test"), pair("green", "flaky"));
    assert_eq!(summary(&confirm, "ci.yml/lint"), pair("green", "passed"));
    assert!(job(&confirm, "ci.yml/test")["reason"]
        .as_str()
        .unwrap()
        .contains("earlier run of this tree was red"));
    assert_eq!(setup.runs(), 2);
    // Every later check of this tree really runs: no cached green, no
    // cached red either.
    for (scenario, want, runs) in [("auto-pass", 0, 3), (fail, 1, 4), ("auto-pass", 0, 5)] {
        let (status, result) = setup.json(scenario, &[]);
        assert_eq!(status, want);
        assert_eq!(result["cached"], false);
        assert_eq!(setup.runs(), runs);
        if want == 0 {
            assert_eq!(summary(&result, "ci.yml/test"), pair("green", "flaky"));
        }
    }
    // Another tree is not affected.
    setup
        .repo
        .commit_file(setup.repo.path(), "src/app.txt", "code\n", "code");
    setup.json("auto-pass", &[]);
    let (_, other) = setup.json("auto-pass", &[]);
    assert_eq!(other["cached"], true);
    assert_eq!(summary(&other, "ci.yml/test"), pair("green", "passed"));

    // The other way round: green on record, then a fresh red.
    let setup = Setup::one();
    setup.json("auto-pass", &[]);
    let (status, red) = setup.json(fail, &[("GIT_LAND_NO_CACHE", "1")]);
    assert_eq!(status, 1);
    assert_eq!(summary(&red, "ci.yml/test"), pair("red", "step-failed"));
    let (status, after) = setup.json("auto-pass", &[]);
    assert_eq!((status, after["cached"].as_bool()), (0, Some(false)));
    assert_eq!(summary(&after, "ci.yml/test"), pair("green", "flaky"));
    assert_eq!(setup.runs(), 3);

    // The same answer twice is simply kept.
    let setup = Setup::one();
    setup.json(fail, &[]);
    setup.json(fail, &[("GIT_LAND_NO_CACHE", "1")]);
    let (status, kept) = setup.json("auto-pass", &[]);
    assert_eq!((status, kept["cached"].as_bool()), (1, Some(true)));
}

#[test]
fn the_cache_can_be_switched_off() {
    let setup = Setup::with_config(
        &[("ci.yml", WORKFLOW)],
        "cache = false",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    for runs in 1..=3 {
        let (status, result) = setup.json("auto-pass", &[]);
        assert_eq!((status, result["cached"].as_bool()), (0, Some(false)));
        assert_eq!(setup.runs(), runs);
    }
    // Nothing was stored meanwhile either.
    setup.config("", &format!("ubuntu-latest = \"{IMAGE}\"\n"));
    let (_, result) = setup.json("auto-pass", &[]);
    assert_eq!(result["cached"], false);
}

#[test]
fn container_and_service_images_are_part_of_the_cache_key() {
    // An image whose name is computed: which image ran is not known, so
    // nothing is kept.
    let dynamic = "name: CI\non: pull_request\njobs:\n  test:\n    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        image: [a, b]\n    container: ${{ matrix.image }}\n    steps:\n      - run: make\n";
    let setup = Setup::new(&[("ci.yml", dynamic)]);
    setup.json(
        r#"{"jobs": {"test": {"result": "success", "matrix": [{"image": "a"}, {"image": "b"}]}}}"#,
        &[],
    );
    let (_, again) = setup.json(
        r#"{"jobs": {"test": {"result": "success", "matrix": [{"image": "a"}, {"image": "b"}]}}}"#,
        &[],
    );
    assert_eq!(again["cached"], false);
    assert_eq!(setup.runs(), 2);
}

// ---- a machine lock that is not released ------------------------------------

#[test]
fn a_check_does_not_wait_for_the_machine_lock_forever() {
    let lock_dir = tempfile::tempdir().unwrap();
    let lock = lock_dir.path().join("act.lock");
    let setups = [Setup::one(), Setup::one()];
    for setup in &setups {
        setup.repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = true\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n",
            toml_str(act_standin())
        ));
    }
    setups[0].repo.land(&["--version"]).assert_success();
    // The holder: a check whose act runs for a while.
    let mut holder = setups[0]
        .repo
        .land_command(setups[0].repo.path())
        .args(["check", "--json"])
        .env("ACT_STANDIN_LOG", &setups[0].log)
        .env("ACT_STANDIN_SCENARIO", "auto-pass")
        .env("ACT_STANDIN_SLEEP", "25")
        .env("GIT_LAND_MACHINE_LOCK", &lock)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn git-land");
    let deadline = Instant::now() + Duration::from_secs(60);
    while setups[0].runs() == 0 {
        assert!(Instant::now() < deadline, "the holder never started act");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The lock file says who holds it.
    let holder_line = std::fs::read_to_string(&lock).unwrap();
    assert!(
        holder_line.contains(&format!("git-land pid {}", holder.id())),
        "{holder_line}"
    );
    assert!(holder_line.contains("main repo"), "{holder_line}");

    let waiting = setups[1].check_with(
        &["--json"],
        &[
            ("ACT_STANDIN_SCENARIO", "auto-pass"),
            ("GIT_LAND_MACHINE_LOCK", lock.to_str().unwrap()),
            ("GIT_LAND_MACHINE_LOCK_WAIT_SECONDS", "2"),
        ],
    );
    // It gave up while the holder's act was still running.
    assert!(
        holder.try_wait().unwrap().is_none(),
        "it waited for the holder"
    );
    waiting.assert_status(2);
    let result: Value = serde_json::from_str(&waiting.stdout).unwrap();
    for id in ["ci.yml/lint", "ci.yml/test"] {
        assert_eq!(
            summary(&result, id),
            pair("unknown", "infra-machine-lock-timeout")
        );
        assert_eq!(job(&result, id)["infrastructure"], true);
    }
    let reason = job(&result, "ci.yml/test")["reason"].as_str().unwrap();
    assert!(
        reason.contains(&format!("git-land pid {}", holder.id())),
        "{reason}"
    );
    assert!(
        waiting
            .stderr
            .contains("waiting for another act run on this machine (git-land pid"),
        "{}",
        waiting.stderr
    );
    assert_eq!(setups[1].runs(), 0, "act must not start without the lock");
    assert_eq!(holder.wait().unwrap().code(), Some(0));
    // Not cached: with the lock free the check runs and is green.
    let (status, result) = setups[1].json(
        "auto-pass",
        &[("GIT_LAND_MACHINE_LOCK", lock.to_str().unwrap())],
    );
    assert_eq!((status, result["cached"].as_bool()), (0, Some(false)));
}

// ---- not_local ---------------------------------------------------------------

/// A job that fails here for reasons GitHub does not have must not hold
/// every branch as red; and naming it never makes anything green.
#[test]
fn a_job_listed_as_not_local_is_unknown_whatever_act_says() {
    let test_fails = r#"{"jobs": {"test": "failure"}}"#;
    for listed in ["ci.yml/test", "test"] {
        let setup = Setup::with_config(
            &[("ci.yml", WORKFLOW)],
            &format!("not_local = [\"{listed}\"]"),
            &format!("ubuntu-latest = \"{IMAGE}\"\n"),
        );
        for scenario in [test_fails, "auto-pass"] {
            let (status, result) = setup.json(scenario, &[("GIT_LAND_NO_CACHE", "1")]);
            assert_eq!(status, 2, "{listed} {scenario}");
            assert_eq!(
                summary(&result, "ci.yml/test"),
                pair("unknown", "not-local")
            );
            assert_eq!(summary(&result, "ci.yml/lint"), pair("green", "passed"));
        }
        // Only that job: a failure elsewhere is still red.
        let lint_fails = r#"{"jobs": {"lint": "failure"}}"#;
        let (status, result) = setup.json(lint_fails, &[("GIT_LAND_NO_CACHE", "1")]);
        assert_eq!(status, 1);
        assert_eq!(summary(&result, "ci.yml/lint"), pair("red", "step-failed"));
    }
    let setup = Setup::with_config(
        &[("ci.yml", WORKFLOW)],
        "not_local = [\"other.yml/test\"]",
        &format!("ubuntu-latest = \"{IMAGE}\"\n"),
    );
    assert_eq!(setup.json(test_fails, &[]).0, 1);
}

/// act stops after a stage with a failure. Behind a job that is not judged
/// here that silence is no surprise, and must not keep the branch out of a
/// batch (`no-result` does).
#[test]
fn a_job_act_did_not_reach_because_of_a_not_local_one_says_so() {
    const STAGES: &str = "name: CI\non: pull_request\njobs:\n  db:\n    runs-on: ubuntu-latest\n    steps:\n      - run: x\n  unit:\n    runs-on: ubuntu-latest\n    steps:\n      - run: x\n  build:\n    needs: unit\n    runs-on: ubuntu-latest\n    steps:\n      - run: x\n";
    let output = raw(
        &[
            act_line("db", "failure", "info", "🏁  Job failed"),
            act_line("unit", "success", "info", "🏁  Job succeeded"),
        ],
        1,
    );
    let platforms = format!("ubuntu-latest = \"{IMAGE}\"\n");
    let setup = Setup::with_config(&[("ci.yml", STAGES)], "not_local = [\"db\"]", &platforms);
    let (status, result) = setup.json(&output, &[]);
    assert_eq!(status, 2);
    assert_eq!(summary(&result, "ci.yml/db"), pair("unknown", "not-local"));
    assert_eq!(summary(&result, "ci.yml/unit"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/build"),
        pair("unknown", "upstream-not-green")
    );
    // Without a job that explains it, silence stays what it was.
    let setup = Setup::with_config(&[("ci.yml", STAGES)], "", &platforms);
    let quiet = raw(
        &[
            act_line("db", "success", "info", "🏁  Job succeeded"),
            act_line("unit", "success", "info", "🏁  Job succeeded"),
        ],
        0,
    );
    let (_, result) = setup.json(&quiet, &[]);
    assert_eq!(
        summary(&result, "ci.yml/build"),
        pair("unknown", "no-result")
    );
}
