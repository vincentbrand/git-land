//! Containers a stopped `act` run leaves behind are found and removed,
//! and nothing else is: with the scripted stand-in for `act` and a
//! scripted `docker` on `PATH` whose containers are files in a directory.
//!
//! The scripted docker: `ps` lists the files of `containers/` (failing
//! for the first `ps-fail-until` calls, listing nothing before call
//! `appear-at`), `inspect` prints a file (its lines are the working
//! directory and the mount destinations; `@SCRATCH` stands for the
//! scratch checkout of the run), `rm` deletes it. Every call is logged.

mod common;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{act_standin, toml_str, write_script, Run, TestRepo};
use serde_json::Value;

const WORKFLOW: &str = "name: CI
on: [push, pull_request]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - name: Run tests
        run: ./run-tests.sh
";

/// Every job passes, after ten minutes.
const HANG: &str = r#"{"default": "success", "sleep_seconds": 600}"#;

const DOCKER: &str = r#"D="$FAKE_DOCKER_DIR"
echo "$*" >> "$D/calls"
number() { cat "$D/$1" 2>/dev/null || echo 0; }
scratch() {
  if [ ! -s "$D/scratch" ]; then
    root=$(cd "$FAKE_SCRATCH_ROOT" 2>/dev/null && pwd -P)
    ls -d "$root"/w-* 2>/dev/null | head -1 > "$D/scratch"
  fi
  cat "$D/scratch"
}
for last; do :; done
case "$1" in
ps)
  n=$(( $(number ps-count) + 1 )); echo "$n" > "$D/ps-count"
  if [ -f "$D/down" ] || [ "$n" -le "$(number ps-fail-until)" ]; then
    echo "Cannot connect to the Docker daemon" >&2; exit 1
  fi
  if [ "$n" -lt "$(number appear-at)" ]; then exit 0; fi
  ls "$D/containers" 2>/dev/null; exit 0;;
inspect)
  [ -f "$D/containers/$last" ] || exit 1
  sed "s|@SCRATCH|$(scratch)|" "$D/containers/$last"; exit 0;;
rm)
  [ -f "$D/down" ] && exit 1
  rm -f "$D/containers/$last"; exit 0;;
volume) exit 0;;
image) echo "sha256:0000"; exit 0;;
*) exit 1;;
esac"#;

/// The job container of the run, a service container of it, and the same
/// workflow and job of another repository, which is nobody's to remove.
const JOB: &str = "act-CI-test-1f2e";
const SERVICE: &str = "act-CI-test-1f2e-db-77aa";
const FOREIGN: &str = "act-CI-test-9c9c";

struct Setup {
    repo: TestRepo,
    docker: PathBuf,
    log: PathBuf,
}

impl Setup {
    fn new() -> Setup {
        let repo = TestRepo::new();
        repo.commit_file(
            repo.path(),
            ".github/workflows/ci.yml",
            WORKFLOW,
            "add the workflow",
        );
        repo.add_origin();
        repo.write_local_config(&format!(
            "[act]\nbinary = {}\nmachine_lock = false\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n",
            toml_str(act_standin())
        ));
        let docker = repo.root().join("fake docker");
        std::fs::create_dir_all(docker.join("containers")).unwrap();
        write_script(&docker.join("bin"), "docker", DOCKER);
        let setup = Setup {
            log: repo.root().join("act calls.jsonl"),
            docker,
            repo,
        };
        setup.container(FOREIGN, "/elsewhere/repo/.git/land/worktrees/w-1-2-0-0\n");
        setup
    }

    fn set(&self, name: &str, value: &str) {
        std::fs::write(self.docker.join(name), value).unwrap();
    }

    fn container(&self, name: &str, paths: &str) {
        std::fs::write(self.docker.join("containers").join(name), paths).unwrap();
    }

    /// The containers of a run in the scratch checkout: the job
    /// container (workspace mounted there) and its service.
    fn containers_of_the_run(&self) {
        self.container(JOB, "@SCRATCH\n/var/run/act\n@SCRATCH\n");
        self.container(SERVICE, "/\n/var/lib/postgresql/data\n");
    }

    fn command(&self, scenario: &str, args: &[&str]) -> Command {
        let mut command = self.repo.land_command(self.repo.path());
        let path = format!(
            "{}:{}",
            self.docker.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        command
            .args(args)
            .env("PATH", path)
            .env("FAKE_DOCKER_DIR", &self.docker)
            // A link the check itself may still have to make.
            .env("FAKE_SCRATCH_ROOT", self.repo.state_dir().join("worktrees"))
            .env("ACT_STANDIN_SCENARIO", scenario)
            .env("ACT_STANDIN_LOG", &self.log)
            .env("GIT_LAND_ACT_KILL_GRACE_SECONDS", "3")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, mut command: Command) -> Run {
        let output = command.output().expect("run git-land");
        Run {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// A check whose act hangs and is stopped by the deadline.
    fn check_that_times_out(&self) -> Run {
        let mut command = self.command(HANG, &["check", "--json"]);
        command.env("GIT_LAND_ACT_TIMEOUT_SECONDS", "2");
        let run = self.run(command);
        assert_eq!(run.status, 2, "{}\n{}", run.stdout, run.stderr);
        let result: Value = serde_json::from_str(&run.stdout).expect("json");
        let reason = result["jobs"][0]["reason"].as_str().unwrap_or_default();
        assert_eq!(result["verdict"], "unknown", "{result}");
        assert!(reason.starts_with("timeout:"), "{result}");
        run
    }

    fn calls(&self, verb: &str) -> Vec<String> {
        std::fs::read_to_string(self.docker.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.split(' ').next() == Some(verb))
            .map(str::to_string)
            .collect()
    }

    fn existing(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.docker.join("containers"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn check_log(&self) -> String {
        let mut logs: Vec<PathBuf> = std::fs::read_dir(self.repo.state_dir().join("logs"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        logs.sort();
        std::fs::read_to_string(logs.last().expect("a log")).unwrap()
    }
}

fn removals(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| format!("rm -f -v {name}"))
        .collect()
}

#[test]
fn containers_that_appear_after_the_first_scan_are_removed() {
    let setup = Setup::new();
    setup.containers_of_the_run();
    // `ps` call 1 is the look before the run, call 2 the first pass after
    // act was stopped: the containers (being created when act went) are
    // there from the pass after that.
    setup.set("appear-at", "3");
    let run = setup.check_that_times_out();
    assert_eq!(setup.calls("rm"), removals(&[JOB, SERVICE]));
    assert_eq!(setup.existing(), [FOREIGN]);
    assert!(!run.stderr.contains("cannot confirm"), "{}", run.stderr);
    let log = setup.check_log();
    assert!(
        log.contains(&format!(
            "# containers: removed 2 leftover container(s): {JOB}, {SERVICE} ("
        )),
        "{log}"
    );
    // Several clean passes followed the one that found them.
    assert!(setup.calls("ps").len() >= 7, "{:?}", setup.calls("ps"));
}

#[test]
fn a_failing_docker_ps_is_tried_again() {
    let setup = Setup::new();
    setup.containers_of_the_run();
    setup.set("ps-fail-until", "3");
    let run = setup.check_that_times_out();
    assert_eq!(setup.calls("rm"), removals(&[JOB, SERVICE]));
    assert_eq!(setup.existing(), [FOREIGN]);
    assert!(!run.stderr.contains("cannot confirm"), "{}", run.stderr);
    assert!(setup.check_log().contains("# containers: removed 2"));
}

#[test]
fn a_run_that_left_nothing_removes_nothing() {
    let setup = Setup::new();
    let run = setup.check_that_times_out();
    assert_eq!(setup.calls("rm"), Vec::<String>::new());
    assert_eq!(setup.existing(), [FOREIGN]);
    assert!(!run.stderr.contains("cannot confirm"), "{}", run.stderr);
    assert!(
        setup
            .check_log()
            .contains("# containers: no container was left (12 passes)"),
        "{}",
        setup.check_log()
    );
}

#[test]
fn an_unreachable_docker_is_reported_once_and_changes_no_verdict() {
    let setup = Setup::new();
    setup.containers_of_the_run();
    setup.set("down", "");
    let begun = Instant::now();
    // Still unknown `timeout` (asserted in the helper), exit status 2.
    let run = setup.check_that_times_out();
    assert!(begun.elapsed() < Duration::from_secs(60));
    assert_eq!(
        run.stderr
            .matches("cannot confirm that the stopped act run left no container behind")
            .count(),
        1,
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("Cannot connect to the Docker daemon"));
    assert_eq!(setup.calls("rm"), Vec::<String>::new());
    let log = setup.check_log();
    assert!(log.contains("NOT CONFIRMED CLEAN after 4 passes"), "{log}");
}

#[test]
fn a_signal_sweeps_the_containers_too() {
    let setup = Setup::new();
    setup.containers_of_the_run();
    let child = setup.command(HANG, &["check", "--json"]).spawn().unwrap();
    let begun = Instant::now();
    // (The log also has act's `--version` calls: wait for the run.)
    while !std::fs::read_to_string(&setup.log)
        .unwrap_or_default()
        .contains("\"kind\": \"run\"")
    {
        assert!(begun.elapsed() < Duration::from_secs(120), "act never ran");
        std::thread::sleep(Duration::from_millis(25));
    }
    let status = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert_eq!(setup.calls("rm"), removals(&[JOB, SERVICE]));
    assert_eq!(setup.existing(), [FOREIGN]);
    assert!(setup.check_log().contains("# containers: removed 2"));
}

#[test]
fn leftovers_of_dead_checks_are_reported_by_doctor_and_removed_by_the_next_check() {
    let setup = Setup::new();
    let worktrees = setup.repo.scratch_root();
    // A check of this repository whose checkout is gone (the process was
    // killed, the directory cleaned up), with a service container.
    let gone = worktrees.join("w-999999-1-0-0");
    setup.container("act-CI-test-dead", &format!("{}\n", gone.display()));
    setup.container("act-CI-test-dead-db-1", "/data\n");
    // One whose checkout is still there but whose owner is dead.
    let orphan = worktrees.join("w-999998-1-0-3");
    std::fs::create_dir_all(&orphan).unwrap();
    setup.container("act-CI-lint-orphan", &format!("/x\n{}\n", orphan.display()));
    // Not a scratch checkout of this repository: the state directory
    // itself, and a sibling of `worktrees`.
    setup.container(
        "act-CI-other-1",
        &format!("{}\n", setup.repo.state_dir().display()),
    );
    setup.container(
        "act-CI-other-2",
        &format!(
            "{}\n",
            setup.repo.state_dir().join("act/artifacts/1").display()
        ),
    );
    let kept = ["act-CI-other-1", "act-CI-other-2", FOREIGN];

    let doctor = setup.run(setup.command("auto-pass", &["doctor"]));
    let text = format!("{}{}", doctor.stdout, doctor.stderr);
    assert!(
        text.contains(
            "3 leftover act container(s) from this repository: \
             act-CI-lint-orphan, act-CI-test-dead, act-CI-test-dead-db-1"
        ),
        "{text}"
    );
    assert_eq!(
        setup.calls("rm"),
        Vec::<String>::new(),
        "doctor removes nothing"
    );

    let check = setup.run(setup.command("auto-pass", &["check", "--json"]));
    assert_eq!(check.status, 0, "{}\n{}", check.stdout, check.stderr);
    assert_eq!(
        setup.calls("rm"),
        removals(&[
            "act-CI-lint-orphan",
            "act-CI-test-dead",
            "act-CI-test-dead-db-1"
        ])
    );
    assert_eq!(setup.existing(), kept);

    let doctor = setup.run(setup.command("auto-pass", &["doctor"]));
    let text = format!("{}{}", doctor.stdout, doctor.stderr);
    assert!(!text.contains("leftover act container"), "{text}");
}

#[test]
fn a_check_goes_on_when_docker_cannot_be_asked_beforehand() {
    let setup = Setup::new();
    setup.set("down", "");
    let check = setup.run(setup.command("auto-pass", &["check", "--json"]));
    assert_eq!(check.status, 0, "{}\n{}", check.stdout, check.stderr);
    assert_eq!(setup.calls("ps").len(), 1, "one bounded look, no retries");
}
