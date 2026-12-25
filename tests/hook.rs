//! The push gate, exercised the way git exercises it: a real `git push`
//! to a local bare remote with the installed pre-push hook in between.

mod common;
mod handoff_support;

use std::path::{Path, PathBuf};

use common::{Run, TestRepo, BASE_TIME};
use git_land::handoff::{self, hook, HandoffStatus};
use handoff_support::{context, record_batch, record_regular, remote_refs, remote_sha, run_of};

/// A repo with a bare origin and the hook installed by `git land init`.
fn setup() -> (TestRepo, PathBuf) {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    repo.land(&["init"]).assert_success();
    (repo, origin)
}

fn push(repo: &TestRepo, args: &[&str]) -> Run {
    push_in(repo, repo.path(), args)
}

fn push_in(repo: &TestRepo, dir: &Path, args: &[&str]) -> Run {
    let mut full = vec!["push"];
    full.extend_from_slice(args);
    repo.try_git_in(dir, &full)
}

#[track_caller]
fn assert_blocked(run: &Run, needle: &str) {
    assert_ne!(run.status, 0, "the push went through:\n{}", run.stderr);
    assert!(
        run.stderr.contains("git-land: push"),
        "not blocked by the gate:\n{}",
        run.stderr
    );
    assert!(
        run.stderr.contains(needle),
        "missing {needle:?} in:\n{}",
        run.stderr
    );
}

fn hook_path(repo: &TestRepo) -> PathBuf {
    repo.common_dir().join("hooks").join("pre-push")
}

// ---- installation ----------------------------------------------------------

#[test]
fn init_installs_the_hook_once_for_all_worktrees() {
    let repo = TestRepo::new();
    let worktree = repo.add_worktree("agent one", "agent/one");
    assert!(!hook_path(&repo).exists());

    let first = repo.land_in(&worktree, &["init"]);
    first.assert_success();
    assert!(
        first.stdout.contains("hook:   pre-push hook installed"),
        "{}",
        first.stdout
    );
    let script = std::fs::read_to_string(hook_path(&repo)).unwrap();
    assert!(script.starts_with("#!/bin/sh\n# git-land:pre-push-hook"));
    let bin = common::bin();
    assert!(
        script.contains(bin.to_str().unwrap()),
        "records the binary:\n{script}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(hook_path(&repo))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "executable");
    }

    // Again, from both places: nothing changes.
    for dir in [repo.path(), worktree.as_path()] {
        let again = repo.land_in(dir, &["init"]);
        again.assert_success();
        assert!(
            again
                .stdout
                .contains("hook:   pre-push hook already installed"),
            "{}",
            again.stdout
        );
    }
    assert_eq!(std::fs::read_to_string(hook_path(&repo)).unwrap(), script);
    let hooks: Vec<_> = std::fs::read_dir(repo.common_dir().join("hooks"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.ends_with(".sample"))
        .collect();
    assert_eq!(hooks, ["pre-push"], "no temp files left behind");
}

#[test]
fn an_outdated_hook_is_rewritten() {
    let (repo, _origin) = setup();
    let current = std::fs::read_to_string(hook_path(&repo)).unwrap();
    let old = hook::script(Some(Path::new("/old place/git-land")));
    std::fs::write(hook_path(&repo), &old).unwrap();
    assert_eq!(
        hook::status(&context(&repo)).unwrap().state,
        hook::HookState::Outdated
    );
    let run = repo.land(&["init"]);
    run.assert_success();
    assert!(
        run.stdout.contains("hook:   pre-push hook installed"),
        "{}",
        run.stdout
    );
    assert_eq!(std::fs::read_to_string(hook_path(&repo)).unwrap(), current);
}

/// A team hook that records its arguments and everything it reads, then
/// exits with the code in the file `team-exit` (0 when there is none).
fn team_hook(repo: &TestRepo) -> (String, PathBuf) {
    let log = repo.root().join("team hook.log");
    let body = format!(
        "# the team's own checks\n\
         {{ echo \"args: $*\"; cat; }} >>'{log}'\n\
         exit \"$(cat '{code}' 2>/dev/null || echo 0)\"",
        log = log.display(),
        code = repo.root().join("team-exit").display(),
    );
    (body, log)
}

#[test]
fn an_existing_hook_is_kept_and_runs_after_the_gate() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let hooks = repo.common_dir().join("hooks");
    let (body, log) = team_hook(&repo);
    let path = common::write_script(&hooks, "pre-push", &body);
    let foreign = std::fs::read_to_string(&path).unwrap();

    let run = repo.land(&["init"]);
    run.assert_success();
    let line = run
        .stdout
        .lines()
        .find(|line| line.starts_with("hook:"))
        .unwrap();
    assert!(line.contains(path.to_str().unwrap()), "{line}");
    assert!(line.contains("kept as pre-push.local"), "{line}");
    let local = hooks.join("pre-push.local");
    assert_eq!(
        std::fs::read_to_string(&local).unwrap(),
        foreign,
        "moved, byte for byte"
    );
    let ours = std::fs::read_to_string(&path).unwrap();
    assert!(ours.starts_with("#!/bin/sh\n# git-land:pre-push-hook"));

    // Blocked by the gate: the team's hook does not even run.
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(&push(&repo, &["origin", "agent/x"]), "git land add agent/x");
    assert!(!log.exists(), "stopped before the kept hook");
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());

    // Allowed: the kept hook sees git's arguments and all of git's input,
    // although the gate has read it first.
    record_regular(&repo, "agent/x", &sha);
    std::fs::write(repo.root().join("team-exit"), "7\n").unwrap();
    let refused = push(&repo, &["origin", "agent/x"]);
    assert_ne!(refused.status, 0, "the kept hook's exit code counts");
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    let seen = std::fs::read_to_string(&log).unwrap();
    let zero = "0".repeat(40);
    assert_eq!(
        seen,
        format!(
            "args: origin {}\nrefs/heads/agent/x {sha} refs/heads/agent/x {zero}\n",
            origin.display()
        )
    );

    std::fs::remove_file(repo.root().join("team-exit")).unwrap();
    push(&repo, &["origin", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );

    // Again: nothing moves, nothing is rewritten.
    let again = repo.land(&["init"]);
    again.assert_success();
    assert!(
        again.stdout.contains("pre-push hook already installed"),
        "{}",
        again.stdout
    );
    assert!(again.stdout.contains("pre-push.local runs after the gate"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ours);
    assert_eq!(std::fs::read_to_string(&local).unwrap(), foreign);

    // Uninstalling is deleting ours and putting the kept hook back.
    std::fs::rename(&local, &path).unwrap();
    repo.branch("agent/free", &[("f.txt", "f\n")]);
    push(&repo, &["origin", "agent/free"]).assert_success();
}

#[test]
fn a_second_foreign_hook_is_refused_and_nothing_is_touched() {
    let repo = TestRepo::new();
    let hooks = repo.common_dir().join("hooks");
    let path = common::write_script(&hooks, "pre-push", "echo one >&2");
    let local = common::write_script(&hooks, "pre-push.local", "echo two >&2");
    let before = (
        std::fs::read_to_string(&path).unwrap(),
        std::fs::read_to_string(&local).unwrap(),
    );
    let run = repo.land(&["init"]);
    assert_ne!(run.status, 0, "init must not claim the gate is in place");
    assert!(run.stderr.contains("NOT active"), "{}", run.stderr);
    assert!(run.stderr.contains("pre-push.local"), "{}", run.stderr);
    assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
    let after = (
        std::fs::read_to_string(&path).unwrap(),
        std::fs::read_to_string(&local).unwrap(),
    );
    assert_eq!(before, after);
    // The rest of init still happened.
    assert!(repo.state_dir().join("state.db").is_file());
}

/// What husky 9 writes for every hook, and the part of its `h` that finds
/// the user's hook, as the published packages have them: 9.0.1 to 9.0.11,
/// 9.1.0 (the old hook line with the new `h`), 9.1.1 to 9.1.7.
const HUSKY: [(&str, &str); 3] = [
    ("#!/usr/bin/env sh\n. \"${0%/*}/h\"", HUSKY_H_9_0),
    ("#!/usr/bin/env sh\n. \"${0%/*}/h\"", HUSKY_H_9_1),
    ("#!/usr/bin/env sh\n. \"$(dirname \"$0\")/h\"", HUSKY_H_9_1),
];
const HUSKY_H_9_0: &str = "#!/usr/bin/env sh
h=\"${0##*/}\"
s=\"${0%/*/*}/$h\"

[ ! -f \"$s\" ] && exit 0
[ \"$HUSKY\" = \"0\" ] && exit 0

sh -e \"$s\" \"$@\"
c=$?
[ $c != 0 ] && echo \"husky - $h script failed (code $c)\"
exit $c
";
const HUSKY_H_9_1: &str = "#!/usr/bin/env sh
n=$(basename \"$0\")
s=$(dirname \"$(dirname \"$0\")\")/$n

[ ! -f \"$s\" ] && exit 0
[ \"${HUSKY-}\" = \"0\" ] && exit 0

sh -e \"$s\" \"$@\"
c=$?
[ $c != 0 ] && echo \"husky - $n script failed (code $c)\"
exit $c
";

/// What `npm install` does in a repository with husky 9.
fn husky_install(repo: &TestRepo, (shim, h): (&str, &str)) {
    let shims = repo.path().join(".husky").join("_");
    std::fs::create_dir_all(&shims).unwrap();
    std::fs::write(shims.join(".gitignore"), "*").unwrap();
    std::fs::write(shims.join("h"), h).unwrap();
    common::write_executable(&shims.join("pre-push"), shim.as_bytes());
    repo.git(&["config", "core.hooksPath", ".husky/_"]);
}

#[test]
fn a_husky_hook_still_runs_and_init_repairs_what_husky_overwrites() {
    for version in HUSKY {
        husky_keeps_working(version);
    }
}

/// Finding: a hook line written a little differently was not recognised,
/// and the user's hook was skipped without a word.
#[test]
fn other_ways_to_write_the_husky_line_run_the_users_hook_too() {
    for line in [
        ". \"$(dirname -- \"$0\")/h\"",
        ". \"${0%/*}/h\" ",
        ". ${0%/*}/h",
        ". \"$(dirname \"$0\")/h\" \"$@\"",
        "  . \"$(dirname \"$0\")/h\"",
    ] {
        husky_keeps_working((&format!("#!/usr/bin/env sh\n{line}"), HUSKY_H_9_1));
    }
}

#[test]
fn a_hook_in_huskys_folder_that_is_not_huskys_is_pointed_out() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    husky_install(&repo, ("#!/usr/bin/env sh\nexit 0", HUSKY_H_9_1));
    repo.land(&["init"]).assert_success();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    let run = push(&repo, &["origin", "agent/x"]);
    run.assert_success();
    assert!(run.stderr.contains("not a husky hook"), "{}", run.stderr);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_some());
}

fn husky_keeps_working(version: (&str, &str)) {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    husky_install(&repo, version);
    let (body, log) = team_hook(&repo);
    std::fs::write(repo.path().join(".husky").join("pre-push"), body).unwrap();
    repo.land(&["init"]).assert_success();
    let shims = repo.path().join(".husky").join("_");
    let ours = std::fs::read_to_string(shims.join("pre-push")).unwrap();

    // The user's hook decides after the gate, with arguments and input.
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    std::fs::write(repo.root().join("team-exit"), "7\n").unwrap();
    assert_ne!(push(&repo, &["origin", "agent/x"]).status, 0);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(
        seen.starts_with("args: origin ") && seen.contains(&format!("refs/heads/agent/x {sha} ")),
        "{seen}"
    );
    std::fs::remove_file(repo.root().join("team-exit")).unwrap();
    push(&repo, &["origin", "agent/x"]).assert_success();

    // husky writes its shim over ours; init puts ours back.
    husky_install(&repo, version);
    assert_eq!(
        hook::status(&context(&repo)).unwrap().state,
        hook::HookState::Foreign
    );
    let again = repo.land(&["init"]);
    again.assert_success();
    assert!(
        again.stdout.contains("hook:   pre-push hook installed"),
        "{}",
        again.stdout
    );
    assert_eq!(
        std::fs::read_to_string(shims.join("pre-push")).unwrap(),
        ours
    );
    assert_eq!(
        std::fs::read_to_string(shims.join("pre-push.local")).unwrap(),
        version.0
    );
    repo.branch("agent/y", &[("y.txt", "y\n")]);
    assert_blocked(&push(&repo, &["origin", "agent/y"]), "git land add agent/y");
}

/// Finding: hooks that merely mention the gate command used to count as
/// installed while letting everything through.
#[test]
fn a_hook_that_only_mentions_the_gate_is_not_installed() {
    let mentions = [
        "echo git-land hook pre-push \"$@\"",
        "git-land hook pre-push \"$@\" || true",
        "exit 0\ngit-land hook pre-push \"$@\" || exit 1",
        "cat >/dev/null\ngit-land hook pre-push \"$@\" || exit 1",
        hook::CHAIN_LINE,
    ];
    for body in mentions {
        let repo = TestRepo::new();
        let origin = repo.add_origin();
        let path = common::write_script(&repo.common_dir().join("hooks"), "pre-push", body);
        let status = hook::status(&context(&repo)).unwrap();
        assert_eq!(status.state, hook::HookState::Foreign, "{body}");
        assert!(!status.installed(), "{body}");

        // init does not say "already installed": it installs the real gate
        // in front and keeps this one.
        let run = repo.land(&["init"]);
        run.assert_success();
        assert!(
            !run.stdout.contains("already installed") && run.stdout.contains("kept as"),
            "{body}: {}",
            run.stdout
        );
        assert!(path.with_file_name("pre-push.local").is_file());
        repo.branch("agent/red", &[("r.txt", "r\n")]);
        assert_blocked(
            &push(&repo, &["origin", "agent/red"]),
            "git land add agent/red",
        );
        assert!(remote_sha(&repo, &origin, "refs/heads/agent/red").is_none());
    }
}

#[test]
fn a_hooks_path_inside_the_repository_is_respected() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let own = repo.common_dir().join("our hooks");
    repo.git(&["config", "core.hooksPath", own.to_str().unwrap()]);
    let run = repo.land(&["init"]);
    run.assert_success();
    assert!(
        run.stdout.contains(own.join("pre-push").to_str().unwrap()),
        "init names the file it wrote: {}",
        run.stdout
    );
    assert!(own.join("pre-push").is_file());
    assert!(!hook_path(&repo).exists());
    let (dir, scope) = hook::hooks_dir(&context(&repo)).unwrap();
    assert_eq!(dir, own);
    assert_eq!(scope, hook::HookScope::Repository);

    repo.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(
        &push(&repo, &["origin", "agent/x"]),
        "no handoff is recorded",
    );
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
}

/// Finding: init wrote into a hooks directory shared with other
/// repositories.
#[test]
fn a_hooks_path_outside_the_repository_is_refused() {
    let repo = TestRepo::new();
    let shared = repo.root().join("shared hooks");
    std::fs::create_dir_all(&shared).unwrap();
    repo.git(&["config", "core.hooksPath", shared.to_str().unwrap()]);
    let (_, scope) = hook::hooks_dir(&context(&repo)).unwrap();
    assert_eq!(scope, hook::HookScope::External);

    let run = repo.land(&["init"]);
    assert_ne!(run.status, 0, "init must not claim the gate is in place");
    assert!(run.stderr.contains("core.hooksPath"), "{}", run.stderr);
    assert!(
        run.stderr.contains(shared.to_str().unwrap()),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("NOT active"), "{}", run.stderr);
    assert!(run.stderr.contains(hook::CHAIN_LINE), "{}", run.stderr);
    assert_eq!(run.stderr.trim_end().lines().count(), 1, "{}", run.stderr);
    assert_eq!(
        std::fs::read_dir(&shared).unwrap().count(),
        0,
        "nothing written"
    );
    assert!(!hook_path(&repo).exists());

    // A symlink into the shared directory does not disguise it.
    #[cfg(unix)]
    {
        repo.git(&["config", "--unset", "core.hooksPath"]);
        let hooks = repo.common_dir().join("hooks");
        let _ = std::fs::remove_dir_all(&hooks);
        std::os::unix::fs::symlink(&shared, &hooks).unwrap();
        let run = repo.land(&["init"]);
        assert_ne!(run.status, 0);
        assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0);
    }
}

/// Finding: a hook in a shared directory blocked pushes in repositories
/// that never ran `git land init`, and created state there.
#[test]
fn the_hook_is_inert_in_a_repository_without_git_land() {
    use std::io::Write;
    use std::process::Stdio;
    let (managed, _origin) = setup();
    let hooks = managed.common_dir().join("hooks");

    // Another repository that happens to run the same hooks directory.
    let other = TestRepo::new();
    let other_origin = other.add_origin();
    other.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    let sha = other.commit_file(other.path(), "work.txt", "w\n", "work");
    let listing = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let before = listing(&other.common_dir());

    let run = push(&other, &["origin", "HEAD:refs/heads/main"]);
    run.assert_success();
    assert!(!run.stderr.contains("git-land:"), "{}", run.stderr);
    assert_eq!(
        remote_sha(&other, &other_origin, "refs/heads/main").unwrap(),
        sha
    );
    assert!(!other.state_dir().exists(), "the hook created state");

    // The gate command itself, as a hand-chained hook would call it.
    let mut child = other
        .land_command(other.path())
        .args(["hook", "pre-push", "origin", "somewhere"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let zero = "0".repeat(40);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("refs/heads/main {sha} refs/heads/main {zero}\n").as_bytes())
        .unwrap();
    let direct = run_of(child.wait_with_output().unwrap());
    direct.assert_success();
    assert_eq!(direct.stderr, "");
    assert!(!other.state_dir().exists(), "the gate created state");
    assert_eq!(listing(&other.common_dir()), before);

    // The managed repository is still guarded by the very same file.
    managed.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(
        &push(&managed, &["origin", "agent/x"]),
        "no handoff is recorded",
    );
}

/// Finding: the gate opened the database the way every command does,
/// creating directories and migrating.
#[test]
fn the_gate_reads_state_and_never_changes_it() {
    use git_land::state::db;
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let state = repo.state_dir();
    let migrations = || -> Vec<String> {
        let conn = rusqlite_open(&state.join("state.db"));
        db::applied_migrations(&conn).unwrap()
    };
    let all = migrations();

    // State as an older binary left it: the newest tables are not there.
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(state.join(name));
    }
    let newest = db::REGISTRY
        .iter()
        .rposition(|set| !set.is_empty())
        .unwrap();
    {
        let mut conn = rusqlite_open(&state.join("state.db"));
        db::migrate(&mut conn, &db::REGISTRY[..newest]).unwrap();
    }
    let old = migrations();
    assert!(old.len() < all.len());
    // Directories the gate has no business recreating.
    for dir in ["logs", "worktrees"] {
        let _ = std::fs::remove_dir_all(state.join(dir));
    }
    let _ = std::fs::remove_file(state.join("lock"));

    let run = push(&repo, &["origin", "agent/x"]);
    assert_blocked(&run, "older than this git-land");
    assert!(run.stderr.contains("git land init"), "{}", run.stderr);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    for name in ["logs", "worktrees", "lock"] {
        assert!(!state.join(name).exists(), "the gate created {name}");
    }
    assert_eq!(migrations(), old, "the gate migrated");

    // Any ordinary command migrates; then the recorded push passes.
    repo.land(&["init"]).assert_success();
    assert_eq!(migrations().len(), all.len());
    record_regular(&repo, "agent/x", &sha);
    push(&repo, &["origin", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

fn rusqlite_open(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).unwrap()
}

/// Finding: a hook without the executable bit was reported as merely
/// outdated although git does not run it.
#[cfg(unix)]
#[test]
fn a_hook_that_is_not_executable_is_missing_and_init_repairs_it() {
    use std::os::unix::fs::PermissionsExt;
    let (repo, origin) = setup();
    let path = hook_path(&repo);
    let script = std::fs::read_to_string(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let status = hook::status(&context(&repo)).unwrap();
    assert_eq!(status.state, hook::HookState::Missing);
    assert!(status.not_executable);
    assert!(!status.installed());
    let doctor = repo.land(&["doctor"]);
    assert!(
        doctor
            .stdout
            .lines()
            .any(|line| line.contains("hook") && line.contains("not executable")),
        "{}",
        doctor.stdout
    );

    // git skips it: this is why it must not count as a gate.
    repo.branch("agent/open", &[("o.txt", "o\n")]);
    push(&repo, &["origin", "agent/open"]).assert_success();

    for expected in ["pre-push hook installed", "pre-push hook already installed"] {
        let run = repo.land(&["init"]);
        run.assert_success();
        assert!(run.stdout.contains(expected), "{}", run.stdout);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), script);
    }
    repo.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(
        &push(&repo, &["origin", "agent/x"]),
        "no handoff is recorded",
    );
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
}

#[test]
fn a_binary_in_a_path_with_spaces_and_quotes_installs_and_gates() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let dir = repo.root().join("my tools/it's here");
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join("git-land");
    common::write_executable(&copy, &std::fs::read(common::bin()).unwrap());
    let init = || -> Run {
        let command = repo.land_command(repo.path());
        let envs: Vec<_> = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(|value| value.to_owned())))
            .collect();
        let mut own = std::process::Command::new(&copy);
        own.current_dir(repo.path())
            .stdin(std::process::Stdio::null());
        for (key, value) in envs {
            match value {
                Some(value) => own.env(key, value),
                None => own.env_remove(key),
            };
        }
        run_of(own.arg("init").output().unwrap())
    };
    let first = init();
    first.assert_success();
    assert!(first.stdout.contains("pre-push hook installed"));
    let script = std::fs::read_to_string(hook_path(&repo)).unwrap();
    assert!(
        script.contains("my tools/it'\\''s here/git-land'"),
        "{script}"
    );
    let second = init();
    assert!(
        second.stdout.contains("pre-push hook already installed"),
        "{}",
        second.stdout
    );

    // The recorded binary is the one that runs: no git-land on PATH here.
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(
        &push(&repo, &["origin", "agent/x"]),
        "no handoff is recorded",
    );
    record_regular(&repo, "agent/x", &sha);
    push(&repo, &["origin", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

#[test]
fn init_from_a_linked_worktree_with_a_relative_hooks_path() {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    repo.git(&["config", "core.hooksPath", ".githooks"]);
    let worktree = repo.add_worktree("agent one", "agent/one");
    let run = repo.land_in(&worktree, &["init"]);
    run.assert_success();
    let hook = worktree.join(".githooks/pre-push");
    assert!(hook.is_file());
    assert!(run.stdout.contains("this worktree only"), "{}", run.stdout);
    assert!(!repo.path().join(".githooks").exists());

    let sha = repo.commit_file(&worktree, "one.txt", "1\n", "work");
    assert_blocked(
        &push_in(&repo, &worktree, &["origin", "agent/one"]),
        "git land add agent/one",
    );
    record_regular(&repo, "agent/one", &sha);
    push_in(&repo, &worktree, &["origin", "agent/one"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/one").unwrap(),
        sha
    );
}

#[test]
fn the_script_falls_back_to_path_and_fails_closed_without_a_binary() {
    let (repo, origin) = setup();
    repo.branch("agent/x", &[("x.txt", "x\n")]);
    // A script whose recorded binary is gone.
    let gone = hook::script(Some(&repo.root().join("gone away/git-land")));
    std::fs::write(hook_path(&repo), gone).unwrap();

    // No git-land anywhere: the push is blocked, not waved through.
    let bare_path = common::isolated_path_dir(&repo.root().join("only git"));
    let run = run_of(
        repo.git_command(repo.path())
            .args(["push", "origin", "agent/x"])
            .env("PATH", &bare_path)
            .output()
            .unwrap(),
    );
    assert_blocked(&run, "git-land was not found");
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());

    // git-land on PATH (in a directory with a space): the gate runs.
    let with_land = common::isolated_path_dir(&repo.root().join("git and land"));
    let bin = common::bin();
    let quoted = bin.to_str().unwrap().replace('\'', "'\\''");
    common::write_script(&with_land, "git-land", &format!("exec '{quoted}' \"$@\""));
    let run = run_of(
        repo.git_command(repo.path())
            .args(["push", "origin", "agent/x"])
            .env("PATH", &with_land)
            .output()
            .unwrap(),
    );
    assert_blocked(&run, "no handoff is recorded");
    let sha = repo.sha("agent/x");
    record_regular(&repo, "agent/x", &sha);
    let run = run_of(
        repo.git_command(repo.path())
            .args(["push", "origin", "agent/x"])
            .env("PATH", &with_land)
            .output()
            .unwrap(),
    );
    run.assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

// ---- the gate --------------------------------------------------------------

#[test]
fn a_direct_push_of_an_agent_branch_is_blocked() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let before = remote_refs(&repo, &origin);

    let run = push(&repo, &["origin", "agent/x"]);
    assert_blocked(&run, "push to `origin` blocked by the pre-push gate");
    assert!(run.stderr.contains("refs/heads/agent/x"), "{}", run.stderr);
    assert!(run.stderr.contains(&sha[..7]), "{}", run.stderr);
    assert!(
        run.stderr
            .contains("no handoff is recorded for this branch"),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("git land add agent/x"),
        "{}",
        run.stderr
    );
    assert_eq!(remote_refs(&repo, &origin), before, "nothing arrived");

    // Other spellings of the same push.
    for args in [
        &["origin", "agent/x:agent/x"][..],
        &["origin", "agent/x:refs/heads/agent/x"],
        &["--force", "origin", "agent/x"],
        &["--set-upstream", "origin", "agent/x"],
        &["--all", "origin"],
        &["--mirror", "origin"],
        &["origin", "agent/x:renamed"],
        &["origin", "agent/x:refs/heads/land/batch-99"],
    ] {
        let run = push(&repo, args);
        assert_blocked(&run, "blocked by the pre-push gate");
        assert_eq!(remote_refs(&repo, &origin), before, "{args:?}");
    }
}

#[test]
fn a_recorded_handoff_passes() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    let run = push(&repo, &["origin", "agent/x"]);
    run.assert_success();
    assert!(
        !run.stderr.contains("git-land:"),
        "silent when allowed:\n{}",
        run.stderr
    );
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );

    // Pushing it again changes nothing and is fine.
    push(&repo, &["origin", "agent/x"]).assert_success();
}

#[test]
fn a_moved_commit_is_blocked() {
    let (repo, origin) = setup();
    let checked = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &checked);
    // The agent keeps working after the check.
    let moved = repo.branch("agent/x", &[("x.txt", "x, unchecked\n")]);
    assert_ne!(checked, moved);

    let run = push(&repo, &["origin", "agent/x"]);
    assert_blocked(&run, "the branch moved after it was checked");
    assert!(run.stderr.contains(&checked[..7]), "{}", run.stderr);
    assert!(run.stderr.contains(&moved[..7]), "{}", run.stderr);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());

    // The checked commit itself still goes through, whatever it is called
    // locally.
    let spec = format!("{checked}:refs/heads/agent/x");
    push(&repo, &["origin", &spec]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        checked
    );
    // And the unchecked one cannot follow it.
    assert_blocked(&push(&repo, &["origin", "agent/x"]), "the branch moved");
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        checked
    );
}

#[test]
fn refspec_tricks_do_not_get_past_the_gate() {
    let (repo, origin) = setup();
    let batch = repo.branch("land/batch-1", &[("b.txt", "b\n")]);
    let rogue = repo.branch("agent/rogue", &[("r.txt", "r\n")]);
    record_batch(&repo, "1", &batch);
    let before = remote_refs(&repo, &origin);

    // A recorded ref name with another commit behind it.
    repo.git(&["checkout", "--quiet", "--detach", "agent/rogue"]);
    for spec in [
        "HEAD:refs/heads/land/batch-1".to_string(),
        "agent/rogue:land/batch-1".to_string(),
        format!("{rogue}:refs/heads/land/batch-1"),
        format!("+{rogue}:refs/heads/land/batch-1"),
    ] {
        let run = push(&repo, &["origin", &spec]);
        assert_blocked(&run, "a handoff is recorded for commit");
        assert_eq!(remote_refs(&repo, &origin), before, "{spec}");
    }
    // The recorded commit under another ref name.
    for spec in [
        format!("{batch}:refs/heads/land/batch-2"),
        format!("{batch}:refs/heads/agent/elsewhere"),
        format!("{batch}:refs/heads/develop"),
        format!("{batch}:refs/notes/land/batch-1"),
        format!("{batch}:refs/land/batch-1"),
    ] {
        let run = push(&repo, &["origin", &spec]);
        assert_blocked(&run, "blocked by the pre-push gate");
        assert_eq!(remote_refs(&repo, &origin), before, "{spec}");
    }
    // The real thing, by any local name.
    repo.git(&["checkout", "--quiet", "--detach", "land/batch-1"]);
    push(&repo, &["origin", "HEAD:refs/heads/land/batch-1"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/land/batch-1").unwrap(),
        batch
    );
}

#[test]
fn one_bad_ref_blocks_the_whole_push() {
    let (repo, origin) = setup();
    let good = repo.branch("agent/good", &[("g.txt", "g\n")]);
    repo.branch("agent/bad", &[("b.txt", "b\n")]);
    record_regular(&repo, "agent/good", &good);
    let before = remote_refs(&repo, &origin);

    let run = push(&repo, &["origin", "agent/good", "agent/bad"]);
    assert_blocked(&run, "refs/heads/agent/bad");
    assert!(
        run.stderr
            .contains("1 other ref(s) in this push would have been allowed"),
        "{}",
        run.stderr
    );
    assert!(
        !run.stderr.contains("refs/heads/agent/good ("),
        "only the bad ref is listed:\n{}",
        run.stderr
    );
    assert_eq!(
        remote_refs(&repo, &origin),
        before,
        "the good ref did not arrive either"
    );

    let run = push(&repo, &["--atomic", "origin", "agent/good", "agent/bad"]);
    assert_blocked(&run, "refs/heads/agent/bad");
    push(&repo, &["origin", "agent/good"]).assert_success();
}

#[test]
fn the_target_branch_is_never_pushed() {
    let (repo, origin) = setup();
    let before = remote_sha(&repo, &origin, "refs/heads/develop").unwrap();
    let sha = repo.commit_file(repo.path(), "direct.txt", "d\n", "straight to develop");
    let run = push(&repo, &["origin", "develop"]);
    assert_blocked(&run, "`develop` is the target branch");

    // Not even with a record that should never exist.
    assert!(handoff::record_handoff(
        &context(&repo).open_db().unwrap(),
        &handoff::NewHandoff::regular("origin", "develop", &sha, "develop"),
        BASE_TIME,
    )
    .is_err());
    context(&repo)
        .open_db()
        .unwrap()
        .execute(
            "INSERT INTO handoffs (kind, remote, ref_name, sha, target_branch, status,
                                   created_at, updated_at)
             VALUES ('regular', 'origin', 'refs/heads/develop', ?1, 'develop', 'recorded', 0, 0)",
            [&sha],
        )
        .unwrap();
    assert_blocked(&push(&repo, &["origin", "develop"]), "is the target branch");
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/develop").unwrap(),
        before
    );
}

#[test]
fn nothing_to_push_passes() {
    let (repo, _origin) = setup();
    let run = push(&repo, &["origin", "develop"]);
    run.assert_success();
    assert!(
        run.stderr.contains("Everything up-to-date"),
        "{}",
        run.stderr
    );
}

#[test]
fn deletes_are_blocked() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    push(&repo, &["origin", "agent/x"]).assert_success();

    for args in [
        &["origin", "--delete", "agent/x"][..],
        &["origin", ":agent/x"],
    ] {
        let run = push(&repo, args);
        assert_blocked(&run, "deleting a branch on the remote is not allowed");
        assert!(run.stderr.contains("(delete)"), "{}", run.stderr);
    }
    assert_blocked(
        &push(&repo, &["origin", "--delete", "develop"]),
        "is the target branch",
    );
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

#[test]
fn tags_pass_only_for_commits_already_on_the_remote() {
    let (repo, origin) = setup();
    let unlanded = repo.branch("agent/x", &[("x.txt", "x\n")]);
    repo.git(&["tag", "v1.0", "develop"]);
    repo.git(&["tag", "-a", "v1.1", "-m", "annotated", "develop"]);
    repo.git(&["tag", "sneaky", "agent/x"]);

    push(&repo, &["origin", "v1.0"]).assert_success();
    push(&repo, &["origin", "refs/tags/v1.1"]).assert_success();
    assert!(remote_sha(&repo, &origin, "refs/tags/v1.0").is_some());

    let run = push(&repo, &["origin", "sneaky"]);
    assert_blocked(&run, "the tagged commit is not on `origin` yet");
    assert_blocked(&push(&repo, &["origin", "--tags"]), "refs/tags/sneaky");
    assert!(remote_sha(&repo, &origin, "refs/tags/sneaky").is_none());

    // Moving or deleting a tag.
    repo.git(&["tag", "--force", "v1.0", &unlanded]);
    assert_blocked(
        &push(&repo, &["--force", "origin", "v1.0"]),
        "moving a tag is not allowed",
    );
    assert_blocked(
        &push(&repo, &["origin", "--delete", "v1.1"]),
        "deleting a tag on the remote is not allowed",
    );
    assert_eq!(
        remote_sha(&repo, &origin, "refs/tags/v1.0").unwrap(),
        repo.sha("develop")
    );
}

#[test]
fn other_remotes_are_blocked_unless_exempted() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let backup = repo.root().join("backup copy.git");
    repo.git_in(
        repo.root(),
        &["init", "--quiet", "--bare", backup.to_str().unwrap()],
    );
    repo.git(&["remote", "add", "backup", backup.to_str().unwrap()]);

    let run = push(&repo, &["backup", "agent/x"]);
    assert_blocked(&run, "`backup` is not the target remote `origin`");
    assert!(
        run.stderr
            .contains("git config --add land.allowRemote backup"),
        "{}",
        run.stderr
    );
    // By URL, without a remote name.
    assert_blocked(
        &push(&repo, &[backup.to_str().unwrap(), "agent/x"]),
        "is not the target remote",
    );
    assert!(remote_sha(&repo, &backup, "refs/heads/agent/x").is_none());

    // The target remote under another name or by its URL is still the
    // target remote.
    repo.git(&["remote", "add", "sidedoor", origin.to_str().unwrap()]);
    repo.git(&["config", "--add", "land.allowRemote", "sidedoor"]);
    for remote in ["sidedoor", origin.to_str().unwrap()] {
        let run = push(&repo, &[remote, "agent/x"]);
        assert_blocked(&run, "push to `origin` blocked");
        assert!(
            run.stderr.contains("no handoff is recorded"),
            "{}",
            run.stderr
        );
    }
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());

    // Exempted: not gated at all.
    repo.git(&["config", "--add", "land.allowRemote", "backup"]);
    push(&repo, &["backup", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &backup, "refs/heads/agent/x").unwrap(),
        sha
    );

    // A recorded handoff reaches the target by URL as well.
    record_regular(&repo, "agent/x", &sha);
    push(&repo, &[origin.to_str().unwrap(), "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

#[test]
fn pushes_from_a_linked_worktree_are_gated_too() {
    let (repo, origin) = setup();
    let worktree = repo.add_worktree("agent one", "agent/one");
    let sha = repo.commit_file(&worktree, "one.txt", "1\n", "work in the worktree");

    let run = push_in(&repo, &worktree, &["origin", "agent/one"]);
    assert_blocked(&run, "git land add agent/one");
    let run = push_in(&repo, &worktree, &["origin", "HEAD"]);
    assert_blocked(&run, "no handoff is recorded");
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/one").is_none());

    record_regular(&repo, "agent/one", &sha);
    push_in(&repo, &worktree, &["origin", "agent/one"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/one").unwrap(),
        sha
    );
}

#[test]
fn git_dir_in_the_environment_does_not_confuse_the_gate() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let git_dir = repo.common_dir();
    let with_env = |dir: &Path, args: &[&str]| -> Run {
        run_of(
            repo.git_command(dir)
                .args(args)
                .env("GIT_DIR", &git_dir)
                .output()
                .unwrap(),
        )
    };
    // Same repository, named through GIT_DIR.
    let run = with_env(repo.path(), &["push", "origin", "agent/x"]);
    assert_blocked(&run, "no handoff is recorded");
    record_regular(&repo, "agent/x", &sha);
    with_env(repo.path(), &["push", "origin", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );

    // GIT_DIR names this repository while the working directory is another
    // one: the gate cannot know which records apply, so it refuses.
    let elsewhere = TestRepo::new();
    elsewhere.land(&["init"]).assert_success();
    let other = repo.branch("agent/y", &[("y.txt", "y\n")]);
    record_regular(&repo, "agent/y", &other);
    let run = with_env(elsewhere.path(), &["push", "origin", "agent/y"]);
    assert_blocked(&run, "could not verify this push");
    assert!(run.stderr.contains("set through GIT_DIR"), "{}", run.stderr);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/y").is_none());
}

#[test]
fn finished_handoffs_no_longer_pass() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let handoff = record_regular(&repo, "agent/x", &sha);
    let conn = context(&repo).open_db().unwrap();
    for status in [
        HandoffStatus::Merged,
        HandoffStatus::Closed,
        HandoffStatus::Abandoned,
        HandoffStatus::Superseded,
        HandoffStatus::Failed,
    ] {
        handoff::set_status(&conn, handoff.id, status, BASE_TIME).unwrap();
        let run = push(&repo, &["origin", "agent/x"]);
        assert_blocked(
            &run,
            &format!("the handoff of this commit is over (status: {status})"),
        );
    }
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    for status in [
        HandoffStatus::Recorded,
        HandoffStatus::Pushed,
        HandoffStatus::PrOpen,
    ] {
        handoff::set_status(&conn, handoff.id, status, BASE_TIME).unwrap();
        push(&repo, &["origin", "agent/x"]).assert_success();
    }
}

#[test]
fn no_verify_skips_the_hook_which_is_why_it_is_not_a_lock() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    assert_blocked(&push(&repo, &["origin", "agent/x"]), "blocked");
    // The documented limit of a local hook: see docs/lock-options.md.
    push(&repo, &["--no-verify", "origin", "agent/x"]).assert_success();
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

// ---- failing closed --------------------------------------------------------

#[test]
fn corrupt_state_blocks_the_push_with_an_explanation() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    let db = repo.state_dir().join("state.db");
    for extra in ["state.db-wal", "state.db-shm"] {
        let _ = std::fs::remove_file(repo.state_dir().join(extra));
    }
    std::fs::write(&db, "this is not a database, not even close\n".repeat(200)).unwrap();

    let run = push(&repo, &["origin", "agent/x"]);
    assert_blocked(&run, "the pre-push gate could not verify this push");
    assert!(run.stderr.contains("Nothing was sent"), "{}", run.stderr);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
}

#[test]
fn a_broken_config_blocks_the_push() {
    let (repo, origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    repo.write_config("[target]\nbrnach = \"develop\"\n");
    let run = push(&repo, &["origin", "agent/x"]);
    assert_ne!(run.status, 0);
    assert!(
        run.stderr.contains("git-land: error: config:"),
        "{}",
        run.stderr
    );
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
}

#[test]
fn the_hook_command_judges_stdin_directly() {
    use std::io::Write;
    use std::process::Stdio;
    let (repo, _origin) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let zero = "0".repeat(40);
    let call = |args: &[&str], stdin: &str| -> Run {
        let mut child = repo
            .land_command(repo.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        run_of(child.wait_with_output().unwrap())
    };
    let line = format!("refs/heads/agent/x {sha} refs/heads/agent/x {zero}\n");
    let origin_url = repo.root().join("origin.git");
    let args = ["hook", "pre-push", "origin", origin_url.to_str().unwrap()];

    let blocked = call(&args, &line);
    blocked.assert_status(1);
    assert_eq!(blocked.stdout, "");
    assert!(
        blocked
            .stderr
            .starts_with("git-land: push to `origin` blocked"),
        "{}",
        blocked.stderr
    );

    // Garbage from "git" and a missing remote are refusals, not crashes.
    let garbage = call(&args, "what is this\n");
    garbage.assert_status(1);
    assert!(
        garbage.stderr.contains("could not verify this push"),
        "{}",
        garbage.stderr
    );
    let short = call(
        &args,
        &format!(
            "refs/heads/agent/x {} refs/heads/agent/x {zero}\n",
            &sha[..12]
        ),
    );
    short.assert_status(1);
    let no_remote = call(&["hook", "pre-push"], &line);
    no_remote.assert_status(1);
    assert!(
        no_remote.stderr.contains("did not name the remote"),
        "{}",
        no_remote.stderr
    );

    record_regular(&repo, "agent/x", &sha);
    let allowed = call(&args, &line);
    allowed.assert_success();
    assert_eq!(allowed.stderr, "");
    // Empty input: nothing to judge.
    call(&args, "").assert_success();
}
