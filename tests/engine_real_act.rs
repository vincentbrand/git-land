//! The verdict engine against **real `act` and Docker**. Ignored by
//! default; run with
//!
//! ```sh
//! cargo test --test engine_real_act -- --ignored real_act
//! ```
//!
//! Needs `act` on PATH, a running Docker and the image
//! `node:22-trixie-slim` present locally (nothing is pulled). Everything
//! stays local: throwaway repositories, no remote, no token (the tests
//! run with a throwaway HOME, so act finds no `gh` login either).
//!
//! Every test uses its own workflow name, because act names its containers
//! after workflow and job, and all tests share one machine lock.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{find_on_path, toml_str, Run, TestRepo};
use serde_json::Value;

const IMAGE: &str = "node:22-trixie-slim";

struct Real {
    repo: TestRepo,
    workflow_name: String,
}

impl Real {
    /// `workflow` with `{name}` replaced by a name unique to this test.
    fn new(test: &str, workflow: &str, act_keys: &str) -> Real {
        let act = find_on_path("act").expect("act must be on PATH for the real-act tests");
        let workflow_name = format!("GL real {test} {}", std::process::id());
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            &workflow.replace("{name}", &workflow_name),
            "add the workflow",
        );
        repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = true\n{act_keys}\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n",
            toml_str(act)
        ));
        Real {
            repo,
            workflow_name,
        }
    }

    fn env(&self) -> Vec<(String, String)> {
        let mut env = vec![(
            "GIT_LAND_MACHINE_LOCK".to_string(),
            std::env::temp_dir()
                .join("git-land-real-act-tests.lock")
                .to_string_lossy()
                .into_owned(),
        )];
        // The tests run with a throwaway HOME; tell act where Docker is
        // when it is not at the default socket.
        if let Ok(host) = std::env::var("DOCKER_HOST") {
            env.push(("DOCKER_HOST".to_string(), host));
        } else if let Some(home) = std::env::var_os("HOME") {
            let socket = PathBuf::from(home).join(".docker/run/docker.sock");
            if socket.exists() && !std::path::Path::new("/var/run/docker.sock").exists() {
                env.push((
                    "DOCKER_HOST".to_string(),
                    format!("unix://{}", socket.display()),
                ));
            }
        }
        env
    }

    fn check(&self, extra: &[(&str, &str)]) -> (Run, Value) {
        let env = self.env();
        let mut all: Vec<(&str, &str)> = env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        all.extend(extra.iter().copied());
        let run = self
            .repo
            .land_with(self.repo.path(), &["check", "--json"], &all);
        let value = serde_json::from_str(&run.stdout).unwrap_or_else(|err| {
            panic!(
                "not JSON ({err}), exit {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                run.status, run.stdout, run.stderr
            )
        });
        (run, value)
    }

    fn log(&self, result: &Value) -> String {
        std::fs::read_to_string(result["log_path"].as_str().unwrap()).unwrap()
    }

    /// Nothing of this test's workflow exists, now or in the next
    /// fifteen seconds: a container that was being created when act was
    /// stopped shows up late.
    fn assert_no_containers_appear(&self) {
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until {
            let left = self.containers();
            assert!(left.is_empty(), "left behind: {left:?}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Containers of this test's workflow that still exist.
    fn containers(&self) -> Vec<String> {
        let slug = self.workflow_name.replace(' ', "-");
        let output = Command::new("docker")
            .args(["ps", "-a", "--format", "{{.Names}}"])
            .output()
            .expect("docker");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|name| name.contains(&slug))
            .map(str::to_string)
            .collect()
    }
}

fn summary(result: &Value, id: &str) -> (String, String) {
    let job = result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == id)
        .unwrap_or_else(|| panic!("no job {id} in {result}"));
    (
        job["status"].as_str().unwrap().to_string(),
        job["reason_code"].as_str().unwrap_or("passed").to_string(),
    )
}

fn pair(status: &str, reason: &str) -> (String, String) {
    (status.to_string(), reason.to_string())
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_pass() {
    let real = Real::new(
        "pass",
        "name: {name}\non: [pull_request]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - name: Build\n        run: test -f README.md && echo built\n",
        "",
    );
    let (run, result) = real.check(&[]);
    run.assert_status(0);
    assert_eq!(result["verdict"], "green");
    assert_eq!(summary(&result, "ci.yml/build"), pair("green", "passed"));
    assert_eq!(result["cached"], false);
    assert!(real.log(&result).contains("\"jobResult\":\"success\""));
    // The second check answers from the cache.
    let (run, again) = real.check(&[]);
    run.assert_status(0);
    assert_eq!(again["cached"], true);
    assert!(real.containers().is_empty(), "{:?}", real.containers());
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_test_fails() {
    let real = Real::new(
        "fails",
        "name: {name}\non: [pull_request]\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo lint ok\n  test:\n    name: Unit tests\n    runs-on: ubuntu-latest\n    steps:\n      - name: Install\n        run: echo installing\n      - name: Run tests\n        run: |\n          echo '1 failed, 2 passed'\n          exit 1\n  after:\n    needs: test\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo after\n",
        "",
    );
    let (run, result) = real.check(&[]);
    run.assert_status(1);
    assert_eq!(result["verdict"], "red");
    assert_eq!(summary(&result, "ci.yml/lint"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("red", "step-failed"));
    let test = result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == "ci.yml/test")
        .unwrap();
    assert_eq!(test["failed_step"], "Run tests");
    assert_eq!(
        summary(&result, "ci.yml/after"),
        pair("unknown", "upstream-not-green")
    );
    assert!(
        real.containers().is_empty(),
        "--rm removes the failed job's container: {:?}",
        real.containers()
    );
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_macos_runner() {
    let real = Real::new(
        "macos",
        "name: {name}\non: [pull_request]\njobs:\n  linux:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo linux\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: echo mac\n  other-ubuntu:\n    runs-on: ubuntu-22.04\n    steps:\n      - run: echo substitute image\n",
        "",
    );
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_eq!(result["verdict"], "unknown");
    assert_eq!(summary(&result, "ci.yml/linux"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/mac"),
        pair("unknown", "unsupported-runner")
    );
    // Hazard 5: act would run this on an image of its own choosing.
    assert_eq!(
        summary(&result, "ci.yml/other-ubuntu"),
        pair("unknown", "unsupported-runner")
    );
}

/// The shape of the demo repository: two jobs that only apply when a
/// detector job says so, one of them on a runner act does not have, the
/// other with a secret this machine does not have.
const GATED: &str = "name: {name}
on: [pull_request]
jobs:
  detect:
    runs-on: ubuntu-latest
    outputs:
      macos: ${{ steps.look.outputs.macos }}
      integration: ${{ steps.look.outputs.integration }}
    steps:
      - uses: actions/checkout@v4
      - id: look
        run: |
          if [ -d macos ]; then echo macos=true; else echo macos=false; fi >> \"$GITHUB_OUTPUT\"
          if [ -d integration ]; then echo integration=true; else echo integration=false; fi >> \"$GITHUB_OUTPUT\"
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo tests pass
  test-macos:
    needs: detect
    if: needs.detect.outputs.macos == 'true'
    runs-on: macos-latest
    steps:
      - run: echo mac
  integration:
    needs: detect
    if: ${{ needs.detect.outputs.integration == 'true' }}
    runs-on: ubuntu-latest
    steps:
      - run: test -n \"$TOKEN\"
        env:
          TOKEN: ${{ secrets.DEMO_API_TOKEN }}
  push-only:
    if: github.event_name == 'push'
    runs-on: ubuntu-latest
    steps:
      - run: echo push
  after-push-only:
    needs: push-only
    runs-on: ubuntu-latest
    steps:
      - run: echo after
";

#[test]
#[ignore = "needs act and Docker"]
fn real_act_if_skipped_strict() {
    let real = Real::new("strict", GATED, "");
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_eq!(summary(&result, "ci.yml/detect"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/test-macos"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("unknown", "missing-secret")
    );
    assert_eq!(
        summary(&result, "ci.yml/push-only"),
        pair("unknown", "skipped-by-condition")
    );
    assert_eq!(
        summary(&result, "ci.yml/after-push-only"),
        pair("unknown", "upstream-not-green")
    );
    assert!(!real.log(&result).contains(" -v\n"), "no -v in strict mode");
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_if_skipped_not_applicable() {
    let real = Real::new("neutral", GATED, "if_skipped = \"not-applicable\"");
    let (run, result) = real.check(&[]);
    assert_eq!(summary(&result, "ci.yml/detect"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("green", "passed"));
    // Positively skipped by their own `if:`, although preflight would flag
    // the runner and the secret.
    assert_eq!(
        summary(&result, "ci.yml/test-macos"),
        pair("skipped", "not-applicable")
    );
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("skipped", "not-applicable")
    );
    assert_eq!(
        summary(&result, "ci.yml/push-only"),
        pair("skipped", "not-applicable")
    );
    // Its upstream did not run: that is not "not applicable".
    assert_eq!(
        summary(&result, "ci.yml/after-push-only"),
        pair("unknown", "upstream-not-green")
    );
    run.assert_status(2);

    // The branch that adds the gated suites: the jobs apply and cannot be
    // judged here.
    real.repo.commit_files(
        real.repo.path(),
        &[
            ("macos/test.sh", "true\n"),
            ("integration/test.sh", "true\n"),
        ],
        "add the gated suites",
    );
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_eq!(summary(&result, "ci.yml/detect"), pair("green", "passed"));
    assert_eq!(
        summary(&result, "ci.yml/test-macos"),
        pair("unknown", "unsupported-runner")
    );
    assert_eq!(
        summary(&result, "ci.yml/integration"),
        pair("unknown", "missing-secret")
    );
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_not_applicable_can_be_green() {
    // Without the job that needs a skipped one, the check is green.
    let workflow = GATED.split("  after-push-only:").next().unwrap();
    let real = Real::new("neutral green", workflow, "if_skipped = \"not-applicable\"");
    let (run, result) = real.check(&[]);
    run.assert_status(0);
    assert_eq!(result["verdict"], "green");
    for id in [
        "ci.yml/test-macos",
        "ci.yml/integration",
        "ci.yml/push-only",
    ] {
        assert_eq!(summary(&result, id), pair("skipped", "not-applicable"));
    }
    // -v was used, and it masks secrets rather than printing them.
    assert!(real.log(&result).contains(" -v\n"));
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_timeout() {
    let real = Real::new(
        "timeout",
        "name: {name}\non: [pull_request]\njobs:\n  quick:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo quick\n  hang:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Hang\n        run: sleep 600\n",
        "",
    );
    let started = Instant::now();
    // Generous on purpose: on a loaded machine starting two containers can
    // take well over ten seconds, and the quick job must finish before the
    // deadline for this test to say anything.
    let (run, result) = real.check(&[("GIT_LAND_ACT_TIMEOUT_SECONDS", "45")]);
    let elapsed = started.elapsed();
    run.assert_status(2);
    assert!(elapsed < Duration::from_secs(240), "took {elapsed:?}");
    // act reports the killed step as failed; that must not be red.
    assert_eq!(summary(&result, "ci.yml/hang"), pair("unknown", "timeout"));
    // The job that finished before the kill keeps its green (R1).
    assert_eq!(summary(&result, "ci.yml/quick"), pair("green", "passed"));
    assert!(real
        .log(&result)
        .contains("killed by git-land after the timeout"));
    // Nothing of the run is left behind.
    real.assert_no_containers_appear();
    // And nothing was cached.
    let (_, again) = real.check(&[("GIT_LAND_ACT_TIMEOUT_SECONDS", "45")]);
    assert_eq!(again["cached"], false);
}

/// The deadline fires while act is still setting its containers up: the
/// case in which act, told to stop, leaves behind what Docker was creating
/// for it at that moment.
#[test]
#[ignore = "needs act and Docker"]
fn real_act_deadline_during_container_setup() {
    for seconds in ["1", "2", "3"] {
        let real = Real::new(
            &format!("setup{seconds}"),
            "name: {name}\non: [pull_request]\njobs:\n  one:\n    runs-on: ubuntu-latest\n    steps:\n      - run: sleep 600\n  two:\n    runs-on: ubuntu-latest\n    steps:\n      - run: sleep 600\n  three:\n    runs-on: ubuntu-latest\n    services:\n      side:\n        image: node:22-trixie-slim\n    steps:\n      - run: sleep 600\n",
            "",
        );
        let (run, result) = real.check(&[("GIT_LAND_ACT_TIMEOUT_SECONDS", seconds)]);
        run.assert_status(2);
        for job in ["one", "two", "three"] {
            assert_eq!(
                summary(&result, &format!("ci.yml/{job}")),
                pair("unknown", "timeout"),
                "{result}"
            );
        }
        let log = real.log(&result);
        assert!(log.contains("\n# containers: "), "{log}");
        assert!(!log.contains("NOT CONFIRMED CLEAN"), "{log}");
        // For whoever reads the output (`--nocapture`): what act left.
        for line in log
            .lines()
            .filter(|line| line.starts_with("# containers:") || line.starts_with("# result:"))
        {
            eprintln!("deadline {seconds}s: {line}");
        }
        real.assert_no_containers_appear();
    }
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_matrix_and_reusable() {
    let real = Real::new(
        "shapes",
        "name: {name}\non: [pull_request]\njobs:\n  test:\n    name: Test (${{ matrix.version }})\n    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        version: [18, 20]\n    steps:\n      - run: echo ${{ matrix.version }}\n  call:\n    uses: ./.github/workflows/reusable.yml\n  after:\n    needs: [test, call]\n    runs-on: ubuntu-latest\n    container: node:22-trixie-slim\n    steps:\n      - run: echo after\n",
        "",
    );
    let callee = format!(
        "name: {} callee\non:\n  workflow_call:\njobs:\n  inner:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo inner\n  inner2:\n    needs: inner\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo inner2\n",
        real.workflow_name
    );
    real.repo.commit_file(
        real.repo.path(),
        ".github/workflows/reusable.yml",
        &callee,
        "add the called workflow",
    );
    let (run, result) = real.check(&[]);
    assert_eq!(summary(&result, "ci.yml/test"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/call"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/after"), pair("green", "passed"));
    assert_eq!(result["jobs"].as_array().unwrap().len(), 3, "{result}");
    run.assert_status(0);
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_secrets_file() {
    let workflow = "name: {name}\non: [pull_request]\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Use token\n        run: |\n          test \"$TOKEN\" = 'hunter2-real-secret' && echo \"token is $TOKEN\"\n          test -z \"$GITHUB_TOKEN_SEEN\"\n        env:\n          TOKEN: ${{ secrets.DEPLOY_TOKEN }}\n          GITHUB_TOKEN_SEEN: ${{ github.token }}\n";
    let real = Real::new("secret", workflow, "pass_github_token = true");
    // pass_github_token only so that preflight lets the job run; with the
    // throwaway HOME there is no token to pass, which the step asserts.
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_eq!(
        summary(&result, "ci.yml/deploy"),
        pair("unknown", "missing-secret")
    );

    let secrets = real.repo.root().join("my secrets.env");
    std::fs::write(&secrets, "DEPLOY_TOKEN=hunter2-real-secret\n").unwrap();
    real.repo.write_local_config(&format!(
        "[act]\nbinary = \"act\"\nmachine_lock = true\npass_github_token = true\nsecrets_file = {}\n[act.platforms]\nubuntu-latest = \"{IMAGE}\"\n",
        toml_str(&secrets)
    ));
    let (run, result) = real.check(&[("PATH", &std::env::var("PATH").unwrap())]);
    run.assert_status(0);
    assert_eq!(summary(&result, "ci.yml/deploy"), pair("green", "passed"));
    let log = real.log(&result);
    assert!(log.contains("token is ***"), "act masks the value");
    assert!(
        !log.contains("hunter2-real-secret"),
        "the secret value is in the log"
    );
}

/// The reviewer's repro: steps guarded by repository context. With plain
/// act the conditions are false locally (`github.repository` is
/// `nektos/act`, the payload has no head repository), the steps are
/// skipped and the jobs print success.
const STEP_GUARDS: &str = "name: {name}
on: pull_request
jobs:
  forkguard:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        if: github.event.pull_request.head.repo.full_name == github.repository
        run: |
          echo 'tests are failing'
          exit 1
  repoguard:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        if: github.repository == 'acme/app'
        run: exit 1
  context:
    runs-on: ubuntu-latest
    steps:
      - name: Show context
        run: |
          echo \"repo=${{ github.repository }} owner=${{ github.repository_owner }} env=$GITHUB_REPOSITORY\"
          echo \"head=${{ github.event.pull_request.head.sha }} sha=${{ github.sha }} base=${{ github.event.pull_request.base.sha }}\"
          test '${{ github.repository }}' = acme/app
          test \"$GITHUB_REPOSITORY\" = acme/app
          test '${{ github.repository_owner }}' = acme
          test '${{ github.event.pull_request.head.sha }}' = '${{ github.sha }}'
          test '${{ github.event.pull_request.base.ref }}' = develop
          test -n '${{ github.event.pull_request.base.sha }}'
          test '${{ github.event.pull_request.head.repo.fork }}' = false
          test '${{ github.event_name }}' = pull_request
      - name: Never skipped
        if: github.repository_owner == 'acme' && !github.event.pull_request.draft
        run: echo ran > /tmp/ran && cat /tmp/ran
";

#[test]
#[ignore = "needs act and Docker"]
fn real_act_step_conditions_on_repository_context() {
    // Without a remote that names the repository nothing can be vouched
    // for: unknown, whatever act prints.
    let real = Real::new("guards", STEP_GUARDS, "");
    let (_, result) = real.check(&[]);
    assert_eq!(
        summary(&result, "ci.yml/forkguard"),
        pair("unknown", "untrusted-context")
    );
    assert_eq!(
        summary(&result, "ci.yml/repoguard"),
        pair("unknown", "untrusted-context")
    );
    assert_ne!(result["verdict"], "green");

    // With it the context is the real one: the guarded steps run, as on
    // GitHub, and fail.
    real.repo
        .git(&["remote", "add", "origin", "git@github.com:acme/app.git"]);
    let (run, result) = real.check(&[]);
    run.assert_status(1);
    assert_eq!(
        summary(&result, "ci.yml/forkguard"),
        pair("red", "step-failed")
    );
    assert_eq!(
        summary(&result, "ci.yml/repoguard"),
        pair("red", "step-failed")
    );
    assert_eq!(
        summary(&result, "ci.yml/context"),
        pair("green", "passed"),
        "{}",
        real.log(&result)
    );
    let log = real.log(&result);
    assert!(
        log.contains("repo=acme/app owner=acme env=acme/app"),
        "{log}"
    );
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_gate_computed_from_untrusted_context() {
    // The reviewer's second repro: the gate job's output depends on
    // context; the gated job would fail if it ran.
    let workflow = "name: {name}
on: pull_request
jobs:
  changes:
    runs-on: ubuntu-latest
    outputs:
      run: ${{ steps.d.outputs.run }}
    steps:
      - id: d
        run: echo \"run=${{ github.event.pull_request.head.repo.full_name == github.repository }}\" >> \"$GITHUB_OUTPUT\"
  test:
    needs: changes
    if: needs.changes.outputs.run == 'true'
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: exit 1
";
    let real = Real::new("gate", workflow, "if_skipped = \"not-applicable\"");
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_ne!(result["verdict"], "green");
    let test = summary(&result, "ci.yml/test");
    assert_eq!(test.0, "unknown", "{result}");
    assert_eq!(
        summary(&result, "ci.yml/changes"),
        pair("unknown", "untrusted-context")
    );

    // The repository is known: the gate says true, as on GitHub, and the
    // tests run and fail.
    real.repo
        .git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
    let (run, result) = real.check(&[]);
    run.assert_status(1);
    assert_eq!(summary(&result, "ci.yml/changes"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test"), pair("red", "step-failed"));

    // A gate on something that still differs: never "not applicable".
    let actor = workflow.replace(
        "github.event.pull_request.head.repo.full_name == github.repository",
        "github.actor == 'somebody'",
    );
    let real = Real::new("gate actor", &actor, "if_skipped = \"not-applicable\"");
    real.repo
        .git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
    let (run, result) = real.check(&[]);
    run.assert_status(2);
    assert_eq!(summary(&result, "ci.yml/changes"), pair("green", "passed"));
    assert_eq!(summary(&result, "ci.yml/test").0, "unknown");
    let reason = result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["job_id"] == "ci.yml/test")
        .unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        reason.contains("job `changes`") && reason.contains("github.actor"),
        "{reason}"
    );
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_matrix_with_include_and_exclude() {
    // The leg count the engine computes must be the number of legs act
    // really runs, or a complete green matrix would be `partial-matrix`.
    let real = Real::new(
        "legs",
        "name: {name}\non: pull_request\njobs:\n  test:\n    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        os: [a, b]\n        v: [1, 2]\n        exclude:\n          - os: b\n            v: 2\n        include:\n          - os: a\n            v: 1\n            extra: x\n          - os: c\n            v: 9\n          - color: green\n    steps:\n      - run: echo ${{ matrix.os }} ${{ matrix.v }} ${{ matrix.extra }} ${{ matrix.color }}\n  only-include:\n    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        include:\n          - v: 1\n          - v: 2\n    steps:\n      - run: echo ${{ matrix.v }}\n",
        "",
    );
    let (run, result) = real.check(&[]);
    assert_eq!(
        summary(&result, "ci.yml/test"),
        pair("green", "passed"),
        "{}",
        real.log(&result)
    );
    assert_eq!(
        summary(&result, "ci.yml/only-include"),
        pair("green", "passed")
    );
    run.assert_status(0);
    let log = real.log(&result);
    assert_eq!(
        log.matches("\"jobResult\":\"success\"").count(),
        4 + 2,
        "3 of 2x2 plus one include, and two includes"
    );
}

#[test]
#[ignore = "needs act and Docker"]
fn real_act_sigint_during_check() {
    // Ctrl-C on `git land check` while a job runs: act has its own
    // process group and would run on with its containers.
    let real = Real::new(
        "sigint",
        "name: {name}\non: [pull_request]\njobs:\n  slow:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Slow\n        run: sleep 300\n",
        "",
    );
    let mut command = real.repo.land_command(real.repo.path());
    command
        .args(["check", "--json"])
        .envs(real.env())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("spawn git-land");
    let deadline = Instant::now() + Duration::from_secs(240);
    while real.containers().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the job's container never appeared"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the check ended by itself"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_secs(2));
    let sent = Instant::now();
    assert!(Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap()
        .success());
    let output = child.wait_with_output().unwrap();
    let took = sent.elapsed();
    assert_eq!(
        output.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(took < Duration::from_secs(60), "ending took {took:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("interrupted by SIGINT; act was stopped")
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    // No act-* container of this workflow, no act process in the scratch
    // checkout, no scratch checkout.
    real.assert_no_containers_appear();
    let worktrees = real.repo.scratch_root();
    let left: Vec<_> = std::fs::read_dir(&worktrees)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let pgrep = Command::new("pgrep")
        .args([
            "-f",
            &format!("act pull_request.*{}", real.repo.state_dir().display()),
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&pgrep.stdout).trim(),
        "",
        "act is still running"
    );
    // Nothing was stored for the interrupted run.
    let db = real.repo.state_dir().join("state.db");
    assert!(
        !db.exists() || {
            let (_, again) = real.check(&[("GIT_LAND_ACT_TIMEOUT_SECONDS", "8")]);
            again["cached"] == false
        }
    );
}

/// An image with git in it, for the tests that use git inside a job.
const GIT_IMAGE: &str = "catthehacker/ubuntu:act-24.04";

fn have_git_image() -> bool {
    let found = Command::new("docker")
        .args(["image", "inspect", GIT_IMAGE])
        .output()
        .is_ok_and(|output| output.status.success());
    if !found {
        eprintln!("not run: `docker pull {GIT_IMAGE}` first");
    }
    found
}

/// git works in a job, so "is the generated code up to date" is a real
/// question there. It used to say "not a git repository", which made
/// `test -z "$(git status --porcelain)"` pass whatever the job did.
#[test]
#[ignore = "needs act and Docker"]
fn real_act_git_works_inside_a_job() {
    if !have_git_image() {
        return;
    }
    let job = |id: &str, script: &str| {
        format!("  {id}:\n    runs-on: ubuntu-latest\n    container: {GIT_IMAGE}\n    steps:\n      - uses: actions/checkout@v4\n        with: {{fetch-depth: 0}}\n      - run: |\n          git config --global --add safe.directory '*'\n          {script}\n")
    };
    let workflow = format!(
        "name: {{name}}\non: [pull_request]\njobs:\n{}{}{}{}",
        job("clean", "test -z \"$(git status --porcelain)\""),
        job(
            "stale",
            "echo x >> .github/workflows/ci.yml; test -z \"$(git status --porcelain)\""
        ),
        job("same", "git diff --exit-code"),
        job("base", "git diff --name-only origin/develop...HEAD"),
    );
    let real = Real::new("git inside", &workflow, "");
    let (_, result) = real.check(&[]);
    let log = real.log(&result);
    assert_eq!(
        summary(&result, "ci.yml/clean"),
        pair("green", "passed"),
        "{log}"
    );
    assert_eq!(
        summary(&result, "ci.yml/stale"),
        pair("red", "step-failed"),
        "{log}"
    );
    assert_eq!(
        summary(&result, "ci.yml/same"),
        pair("green", "passed"),
        "{log}"
    );
    assert_eq!(
        summary(&result, "ci.yml/base"),
        pair("green", "passed"),
        "{log}"
    );
}

/// GitHub never loads a committed `.env`; act does unless told otherwise.
#[test]
#[ignore = "needs act and Docker"]
fn real_act_does_not_load_a_committed_env_file() {
    let real = Real::new(
        "env file",
        "name: {name}\non: [pull_request]\njobs:\n  t:\n    runs-on: ubuntu-latest\n    steps:\n      - run: test -z \"$DATABASE_URL\"\n",
        "",
    );
    real.repo.commit_file(
        real.repo.path(),
        ".env",
        "DATABASE_URL=postgres://x\n",
        "commit an env file",
    );
    let (_, result) = real.check(&[]);
    assert_eq!(summary(&result, "ci.yml/t"), pair("green", "passed"));
}

/// What one job installs into the tool cache is not there for the next.
/// act shares it between all jobs of all repositories on the machine.
#[test]
#[ignore = "needs act and Docker"]
fn real_act_jobs_do_not_share_installed_packages() {
    if !have_git_image() {
        return;
    }
    let job = |id: &str, more: &str, script: &str| {
        format!("  {id}:\n{more}    runs-on: ubuntu-latest\n    container: {GIT_IMAGE}\n    steps:\n      - uses: actions/setup-python@v5\n        with: {{python-version: \"3.12\"}}\n      - run: {script}\n")
    };
    let workflow = format!(
        "name: {{name}}\non: [pull_request]\njobs:\n{}{}",
        job(
            "installs",
            "",
            "python -m pip install -q six && python -c 'import six'"
        ),
        job("forgot", "    needs: installs\n", "python -c 'import six'"),
    );
    let real = Real::new("tool cache", &workflow, "");
    let (_, result) = real.check(&[]);
    let log = real.log(&result);
    assert_eq!(
        summary(&result, "ci.yml/installs"),
        pair("green", "passed"),
        "{log}"
    );
    assert_eq!(
        summary(&result, "ci.yml/forgot"),
        pair("red", "step-failed"),
        "{log}"
    );
}
