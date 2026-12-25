//! Isolation: checks run in scratch worktrees the tool creates and
//! removes; no agent worktree, no branch and no other ref is ever touched;
//! leftovers of a crash are cleaned up at the next start.

mod common;
mod worker_support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::TestRepo;
use git_land::engine::Verdict;
use git_land::queue::{State, WorkerId};
use git_land::worker::{self, Limits};
use git_land::worktree::{self, export_commit, Owner, Scratch};
use worker_support::{all_refs, context, queue, repo_fingerprint, scratch_dirs, Fake};

fn limits(concurrency: usize) -> Limits {
    Limits {
        max_checks: None,
        concurrency: Some(concurrency),
        ..Limits::default()
    }
}

// ---- scratch checkout lifecycle ----------------------------------------------

/// The refs of a scratch checkout. Without any, act's copy of it is not a
/// git repository.
const SCRATCH_REFS: &str = "refs/git-land/head\nrefs/remotes/origin/develop";

#[test]
fn a_scratch_checkout_is_a_self_contained_clone_that_disappears_again() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("one.txt", "1\n"), ("dir/two.txt", "2\n")]);
    repo.git(&["config", "user.signingkey", "the users own setting"]);
    common::write_script(&repo.common_dir().join("hooks"), "pre-commit", "exit 1");
    let ctx = context(&repo);
    let before = repo_fingerprint(&repo);

    let scratch = Scratch::create(&ctx, &sha).unwrap();
    let path = scratch.path().to_path_buf();
    assert!(path.starts_with(repo.state_dir().join("worktrees")));
    assert!(path.to_str().unwrap().contains(' '), "path has a space");

    // HEAD detached at the commit, clean tree.
    assert_eq!(repo.git_in(&path, &["rev-parse", "HEAD"]), sha);
    assert!(
        !repo
            .try_git_in(&path, &["symbolic-ref", "--quiet", "HEAD"])
            .success(),
        "HEAD is detached"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("dir/two.txt")).unwrap(),
        "2\n"
    );
    assert_eq!(
        repo.git_in(
            &path,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored"
            ]
        ),
        ""
    );

    // A repository of its own: `.git` is a directory, nothing in it
    // points back at the host repository.
    let git_dir = path.join(".git");
    assert!(git_dir.is_dir(), ".git is a directory, not a gitdir file");
    assert_eq!(
        PathBuf::from(repo.git_in(&path, &["rev-parse", "--absolute-git-dir"])),
        git_dir
    );
    assert!(!git_dir.join("objects/info/alternates").exists());
    assert!(!git_dir.join("commondir").exists());
    assert_eq!(repo.git_in(&path, &["remote"]), "", "no remote");
    assert_eq!(
        repo.git_in(&path, &["for-each-ref", "--format=%(refname)"]),
        SCRATCH_REFS,
        "no branch and no tag, only what git in a job needs"
    );
    let config = std::fs::read_to_string(git_dir.join("config")).unwrap();
    assert!(
        !config.contains(repo.path().to_str().unwrap()),
        "the config names the user's repository:\n{config}"
    );
    assert!(!config.contains("the users own setting"));
    assert_eq!(repo.git_in(&path, &["config", "user.name"]), "git-land");
    // None of the user's hooks.
    assert!(!git_dir.join("hooks/pre-commit").exists());
    // It still works after being moved, as when act copies it into a
    // container: every object is inside.
    let moved = repo.root().join("moved copy");
    copy_dir(&path, &moved);
    assert_eq!(repo.git_in(&moved, &["rev-parse", "HEAD"]), sha);
    repo.git_in(&moved, &["fsck", "--connectivity-only"]);
    assert_eq!(
        repo.git_in(&moved, &["log", "--format=%s", "-1"]),
        "change on agent/one"
    );

    // Nothing about the user's repository changed.
    assert_eq!(repo_fingerprint(&repo), before);

    // Whatever a check leaves in it goes with it.
    std::fs::write(path.join("one.txt"), "modified\n").unwrap();
    std::fs::create_dir_all(path.join("build out")).unwrap();
    std::fs::write(path.join("build out/artifact"), "x").unwrap();
    scratch.remove().unwrap();
    assert!(!path.exists());
    assert!(scratch_dirs(&repo).is_empty());
    assert_eq!(repo_fingerprint(&repo), before);
    assert_eq!(repo.sha("agent/one"), sha);
}

/// Copy a directory tree with plain file copies (no hard links).
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn a_scratch_checkout_can_hold_a_commit_no_branch_leads_to() {
    let repo = TestRepo::new();
    // A commit that exists only as an object: made on a branch, then the
    // branch is deleted.
    let orphan = repo.branch("tmp/gone", &[("orphan.txt", "o\n")]);
    repo.git(&["branch", "-D", "tmp/gone"]);
    assert!(!all_refs(&repo).contains(&orphan));
    let ctx = context(&repo);
    let before = repo_fingerprint(&repo);

    let scratch = Scratch::create(&ctx, &orphan).unwrap();
    assert_eq!(repo.git_in(scratch.path(), &["rev-parse", "HEAD"]), orphan);
    assert_eq!(
        std::fs::read_to_string(scratch.path().join("orphan.txt")).unwrap(),
        "o\n"
    );
    // Also from a repository whose objects are packed.
    repo.git(&["repack", "-a", "-d", "--quiet"]);
    let packed = Scratch::create(&ctx, &repo.sha("develop")).unwrap();
    assert_eq!(
        repo.git_in(packed.path(), &["rev-parse", "HEAD"]),
        repo.sha("develop")
    );
    packed.remove().unwrap();
    scratch.remove().unwrap();
    let after = repo_fingerprint(&repo);
    assert_eq!(after[0], before[0], "refs");
    assert_eq!(after[1], before[1], "worktrees");
    assert_eq!(after[2], before[2], "config");
}

#[test]
fn a_scratch_checkout_of_a_repository_with_alternates_carries_its_own_objects() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/one", &[("one.txt", "1\n")]);
    // A second repository that borrows all its objects from the first.
    let borrower = repo.root().join("borrowing repo");
    repo.git(&[
        "clone",
        "--quiet",
        "--shared",
        "--branch",
        "agent/one",
        repo.path().to_str().unwrap(),
        borrower.to_str().unwrap(),
    ]);
    assert!(borrower.join(".git/objects/info/alternates").exists());

    let ctx = worker_support::context_in(&borrower);
    let scratch = Scratch::create(&ctx, &sha).unwrap();
    assert!(!scratch.path().join(".git/objects/info/alternates").exists());
    let moved = repo.root().join("moved copy");
    copy_dir(scratch.path(), &moved);
    repo.git_in(&moved, &["fsck", "--connectivity-only"]);
    assert_eq!(repo.git_in(&moved, &["rev-parse", "HEAD"]), sha);
    assert!(borrower.join(".git/objects/info/alternates").exists());
    scratch.remove().unwrap();
}

#[test]
fn a_merge_made_in_a_scratch_checkout_can_be_exported_under_a_land_ref() {
    let repo = TestRepo::new();
    let a = repo.branch("agent/a", &[("a.txt", "a\n")]);
    let b = repo.branch("agent/b", &[("b.txt", "b\n")]);
    let agent = repo.add_worktree("agent a", "agent/a");
    let ctx = context(&repo);
    let scratch = Scratch::create(&ctx, &repo.sha("develop")).unwrap();
    let inside = scratch.git();

    // What plan 04 does: merge commits inside the scratch checkout. The
    // local identity makes that possible without any user config.
    for commit in [&a, &b] {
        inside
            .run([
                "merge",
                "--no-ff",
                "--quiet",
                "-m",
                "merge",
                commit.as_str(),
            ])
            .unwrap();
    }
    let merged = inside.rev_parse("HEAD").unwrap();
    let author = inside.run(["log", "-1", "--format=%an <%ae>"]).unwrap();
    assert_eq!(author, "git-land <git-land@localhost>");
    assert!(
        !repo
            .try_git_in(repo.path(), &["cat-file", "-e", &merged])
            .success(),
        "the merge exists only in the scratch checkout so far"
    );
    let before = repo_fingerprint(&repo);

    export_commit(&ctx, &scratch, &merged, "refs/heads/land/batch-7", false).unwrap();
    assert_eq!(repo.sha("land/batch-7"), merged);
    assert_eq!(
        repo.git(&["log", "--format=%s", "-1", "land/batch-7"]),
        "merge"
    );
    // Exactly one ref was added; everything else is as before.
    let after = repo_fingerprint(&repo);
    assert_eq!(
        after[0],
        format!("{}\nrefs/heads/land/batch-7 {merged}", before[0])
            .lines()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(after[1..], before[1..]);

    // Existing refs are not overwritten unless asked.
    let other = inside.rev_parse("HEAD^1").unwrap();
    let err = export_commit(&ctx, &scratch, &other, "refs/heads/land/batch-7", false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(repo.sha("land/batch-7"), merged);
    export_commit(&ctx, &scratch, &other, "refs/heads/land/batch-7", true).unwrap();
    assert_eq!(repo.sha("land/batch-7"), other);

    // Never an agent's branch, the target branch or anything else.
    for refname in [
        "refs/heads/agent/a",
        "refs/heads/develop",
        "refs/tags/v1",
        "land/batch-8",
        "refs/heads/landing",
    ] {
        let err = export_commit(&ctx, &scratch, &merged, refname, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing to export"), "{refname}: {err}");
    }
    assert_eq!(repo.sha("agent/a"), a);
    assert_eq!(repo.git_in(&agent, &["status", "--porcelain"]), "");
    // The scratch checkout itself is left without the temporary ref.
    assert_eq!(
        inside.run(["for-each-ref", "--format=%(refname)"]).unwrap(),
        SCRATCH_REFS
    );
    scratch.remove().unwrap();
}

#[test]
fn a_dropped_scratch_checkout_is_removed_too() {
    let repo = TestRepo::new();
    let sha = repo.sha("develop");
    let ctx = context(&repo);
    let path = {
        let scratch = Scratch::create(&ctx, &sha).unwrap();
        scratch.path().to_path_buf()
        // Dropped here without `remove`: an early return or a panic.
    };
    assert!(!path.exists());

    // Also when its directory was already deleted by something else.
    let scratch = Scratch::create(&ctx, &sha).unwrap();
    std::fs::remove_dir_all(scratch.path()).unwrap();
    scratch.remove().unwrap();
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn a_scratch_checkout_for_a_missing_commit_fails_and_leaves_nothing() {
    let repo = TestRepo::new();
    let ctx = context(&repo);
    let missing = "0123456789abcdef0123456789abcdef01234567";
    let err = Scratch::create(&ctx, missing).unwrap_err().to_string();
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn scratch_checkouts_can_be_created_in_parallel_even_at_the_same_commit() {
    let repo = TestRepo::new();
    let a = repo.branch("agent/a", &[("a.txt", "a\n")]);
    let b = repo.branch("agent/b", &[("b.txt", "b\n")]);
    let ctx = context(&repo);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let commit = if n % 2 == 0 { &a } else { &b };
                let ctx = &ctx;
                scope.spawn(move || {
                    let scratch = Scratch::create(ctx, commit).unwrap();
                    let head = git_land::git::Git::new(scratch.path())
                        .rev_parse("HEAD")
                        .unwrap();
                    assert_eq!(&head, commit);
                    std::thread::sleep(Duration::from_millis(30));
                    let path = scratch.path().to_path_buf();
                    scratch.remove().unwrap();
                    path
                })
            })
            .collect();
        let mut paths: Vec<PathBuf> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 8, "eight distinct directories");
    });
    assert!(scratch_dirs(&repo).is_empty());
}

#[test]
fn hooks_of_the_repository_do_not_run_in_scratch_checkouts() {
    let repo = TestRepo::new();
    let marker = repo.root().join("hook ran");
    common::write_script(
        &repo.common_dir().join("hooks"),
        "post-checkout",
        &format!("echo ran >> '{}'", marker.display()),
    );
    // The hook works for ordinary worktrees...
    repo.add_worktree("agent one", "agent/one");
    assert!(marker.exists(), "the post-checkout hook is active");
    std::fs::remove_file(&marker).unwrap();
    // ...and is not run for the tool's own.
    let ctx = context(&repo);
    let scratch = Scratch::create(&ctx, &repo.sha("develop")).unwrap();
    scratch.remove().unwrap();
    assert!(!marker.exists());
}

// ---- agent worktrees stay untouched -------------------------------------------

/// Everything observable about a worktree that the tool must not change.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    status: String,
    head: String,
    head_ref: String,
    index: String,
    staged_diff: String,
    unstaged_diff: String,
    stash: String,
    files: Vec<(String, String, std::time::SystemTime)>,
}

fn snapshot(repo: &TestRepo, dir: &Path) -> Snapshot {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push((
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    std::fs::read_to_string(&path).unwrap(),
                    entry.metadata().unwrap().modified().unwrap(),
                ));
            }
        }
    }
    files.sort();
    Snapshot {
        status: repo.git_in(
            dir,
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=all",
                "--ignored",
            ],
        ),
        head: repo.git_in(dir, &["rev-parse", "HEAD"]),
        head_ref: repo.git_in(dir, &["symbolic-ref", "HEAD"]),
        index: repo.git_in(dir, &["ls-files", "--stage"]),
        staged_diff: repo.git_in(dir, &["diff", "--cached"]),
        unstaged_diff: repo.git_in(dir, &["diff"]),
        stash: repo.git_in(dir, &["stash", "list"]),
        files,
    }
}

/// An agent worktree in the middle of work: an uncommitted edit, a staged
/// change, an untracked file and an ignored one.
fn busy_agent(repo: &TestRepo, dir_name: &str, branch: &str, scenario: &str) -> PathBuf {
    let worktree = repo.add_worktree(dir_name, branch);
    repo.commit_files(
        &worktree,
        &[
            ("scenario", scenario),
            ("tracked.txt", "committed\n"),
            ("staged.txt", "committed\n"),
            (".gitignore", "ignored.log\n"),
        ],
        "agent work",
    );
    repo.write_files(
        &worktree,
        &[
            ("tracked.txt", "edited, not committed\n"),
            ("staged.txt", "staged, not committed\n"),
            ("untracked file.txt", "nobody knows me\n"),
            ("ignored.log", "ignored\n"),
            ("new dir/deep.txt", "untracked in a new directory\n"),
        ],
    );
    repo.git_in(&worktree, &["add", "staged.txt"]);
    worktree
}

#[test]
fn checking_a_branch_leaves_its_agent_worktree_exactly_as_it_was() {
    let repo = TestRepo::new();
    let green = busy_agent(&repo, "agent green", "agent/green", "green");
    let red = busy_agent(&repo, "agent red", "agent/red", "red");
    let unknown = busy_agent(&repo, "agent unknown", "agent/unknown", "unknown");
    let error = busy_agent(&repo, "agent error", "agent/error", "error");
    // The main checkout is dirty as well.
    repo.write_files(
        repo.path(),
        &[("README.md", "edited in main\n"), ("note", "x\n")],
    );
    let worktrees = [
        repo.path().to_path_buf(),
        green.clone(),
        red,
        unknown,
        error,
    ];

    // Queue from inside the agent worktrees, as agents do.
    for dir in &worktrees[1..] {
        repo.land_in(dir, &["add"]).assert_success();
    }
    let before: Vec<Snapshot> = worktrees.iter().map(|dir| snapshot(&repo, dir)).collect();
    let fingerprint = repo_fingerprint(&repo);
    let committed = repo.sha("agent/green");

    // Check them, from the main checkout and with parallel checks; status
    // and a second add run while the result is in.
    let ctx = context(&repo);
    let fake = Fake::new().delay(Duration::from_millis(20));
    let summary =
        worker::run_pending_with(&ctx, &limits(3), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(summary.count(Verdict::Green), 1);
    assert_eq!(summary.count(Verdict::Red), 1);
    assert_eq!(summary.count(Verdict::Unknown), 2);
    repo.land_in(&green, &["status"]).assert_success();
    repo.land_in(&green, &["status", "agent/green", "--json"])
        .assert_success();
    repo.land_in(&green, &["add"]).assert_success();
    repo.land(&["remove", "agent/error"]).assert_success();

    // The committed state was checked, not the working tree: the checker
    // saw the commit in a scratch worktree, never the agent's directory.
    for call in fake.calls() {
        assert!(call.workdir.starts_with(repo.state_dir().join("worktrees")));
        assert!(!worktrees.contains(&call.workdir));
    }
    assert!(fake.commits().contains(&committed));

    let after: Vec<Snapshot> = worktrees.iter().map(|dir| snapshot(&repo, dir)).collect();
    for ((dir, before), after) in worktrees.iter().zip(&before).zip(&after) {
        assert_eq!(before, after, "{} changed", dir.display());
    }
    assert_eq!(
        std::fs::read_to_string(green.join("tracked.txt")).unwrap(),
        "edited, not committed\n"
    );
    assert_eq!(
        std::fs::read_to_string(green.join("untracked file.txt")).unwrap(),
        "nobody knows me\n"
    );
    assert_eq!(
        repo_fingerprint(&repo),
        fingerprint,
        "refs, config, hooks and the list of worktrees are untouched"
    );
    assert!(scratch_dirs(&repo).is_empty());

    let queue = queue(&ctx);
    assert_eq!(
        queue.get("agent/green").unwrap().unwrap().state,
        State::Green
    );
    assert_eq!(queue.get("agent/red").unwrap().unwrap().state, State::Red);
}

#[test]
fn the_agent_keeps_working_while_its_branch_is_checked() {
    let repo = TestRepo::new();
    let worktree = busy_agent(&repo, "agent one", "agent/one", "green");
    repo.land_in(&worktree, &["add"]).assert_success();
    let checked = repo.sha("agent/one");
    let ctx = context(&repo);

    // During the check the agent edits another file (uncommitted). That
    // must neither disturb the check nor be disturbed by it.
    let file = worktree.join("while checking.txt");
    let writer = file.clone();
    let fake = Fake::new().hook(move |_| {
        std::fs::write(&writer, "written during the check\n").unwrap();
    });
    worker::run_pending_with(&ctx, &limits(1), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "written during the check\n"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
        "edited, not committed\n"
    );
    let entry = queue(&ctx).get("agent/one").unwrap().unwrap();
    assert_eq!((entry.state, entry.commit), (State::Green, checked));
}

// ---- crash cleanup ----------------------------------------------------------------

#[test]
fn leftovers_of_a_dead_worker_are_cleaned_up_and_its_entries_queued_again() {
    let repo = TestRepo::new();
    let sha = repo.branch("agent/stuck", &[("file.txt", "1")]);
    repo.branch("agent/waiting", &[("file.txt", "2")]);
    repo.land(&["add", "agent/stuck"]).assert_success();
    repo.land(&["add", "agent/waiting"]).assert_success();
    let agent = repo.add_worktree("agent one", "agent/one");
    let ctx = context(&repo);
    let queue = queue(&ctx);
    let scratch_root = repo.state_dir().join("worktrees");
    let workers = repo.state_dir().join("workers");

    // What a worker killed mid-check leaves behind:
    // 1. an entry in `checking`, claimed by a token nobody holds any more,
    let dead = WorkerId {
        token: "99999-dead-0".to_string(),
        pid: 99_999,
    };
    let claim = queue.next_queued(&dead).unwrap().unwrap();
    assert_eq!(claim.branch, "agent/stuck");
    // 2. its lock file, no longer locked,
    std::fs::create_dir_all(&workers).unwrap();
    std::fs::write(workers.join("99999-dead-0.lock"), "").unwrap();
    // 3. its scratch checkout, with the mess of a half-finished check,
    let leftover = scratch_root.join("w-99999-dead-0-0");
    repo.git(&[
        "clone",
        "--quiet",
        "--local",
        repo.common_dir().to_str().unwrap(),
        leftover.to_str().unwrap(),
    ]);
    std::fs::write(leftover.join("README.md"), "half built\n").unwrap();
    std::fs::write(leftover.join("junk"), "x").unwrap();
    // 4. and one that was killed while being created.
    let unfinished = scratch_root.join("w-99999-dead-0-1");
    std::fs::create_dir_all(unfinished.join(".git/objects")).unwrap();
    std::fs::write(unfinished.join(".git/HEAD"), "ref: refs/heads/x\n").unwrap();

    // Things that must survive the cleanup:
    // a scratch checkout of a live owner (this process),
    let live = Scratch::create(&ctx, &sha).unwrap();
    // a directory in `worktrees/` that is not the tool's naming,
    let foreign = scratch_root.join("somebody elses dir");
    std::fs::create_dir_all(&foreign).unwrap();
    // and an agent worktree whose directory is unreachable right now
    // (think of an unmounted volume): `git worktree prune` would forget it.
    let parked = repo.root().join("parked");
    std::fs::rename(&agent, &parked).unwrap();
    let fingerprint = repo_fingerprint(&repo);

    let recovery = worker::recover(&ctx).unwrap();

    assert_eq!(recovery.requeued, ["agent/stuck"]);
    assert!(recovery.gave_up.is_empty());
    assert!(recovery.warnings.is_empty(), "{:?}", recovery.warnings);
    let mut removed = recovery.removed_worktrees.clone();
    removed.sort();
    assert_eq!(removed, [leftover.clone(), unfinished.clone()]);
    for gone in [&leftover, &unfinished] {
        assert!(!gone.exists(), "{} still exists", gone.display());
    }
    assert!(!workers.join("99999-dead-0.lock").exists());

    let entry = queue.get("agent/stuck").unwrap().unwrap();
    assert_eq!(entry.state, State::Queued);
    assert_eq!(entry.commit, sha);
    assert_eq!(entry.worker_token, None);
    assert_eq!(entry.attempts, 1);
    assert_eq!(
        queue.get("agent/waiting").unwrap().unwrap().state,
        State::Queued
    );

    // Survivors.
    assert!(live.path().is_dir());
    assert!(foreign.is_dir());
    assert_eq!(
        repo_fingerprint(&repo),
        fingerprint,
        "the parked agent worktree is still registered, nothing else changed"
    );
    std::fs::rename(&parked, &agent).unwrap();
    assert_eq!(repo.git_in(&agent, &["status", "--porcelain"]), "");

    // Recovery is idempotent.
    assert!(worker::recover(&ctx).unwrap().is_empty());
    live.remove().unwrap();

    // And the next worker run checks both entries.
    let fake = Fake::new();
    let summary =
        worker::run_pending_with(&ctx, &limits(2), &|c, w, s, o| fake.check(c, w, s, o)).unwrap();
    assert_eq!(summary.count(Verdict::Green), 2);
    assert_eq!(queue.get("agent/stuck").unwrap().unwrap().attempts, 2);
    assert_eq!(scratch_dirs(&repo), ["somebody elses dir"]);
}

#[test]
fn an_entry_whose_check_keeps_dying_is_stored_as_unknown() {
    let repo = TestRepo::new();
    repo.branch("agent/killer", &[("file.txt", "1")]);
    repo.land(&["add", "agent/killer"]).assert_success();
    let ctx = context(&repo);
    let queue = queue(&ctx);
    for round in 1..=3u32 {
        let dead = WorkerId {
            token: format!("99999-dead-{round}"),
            pid: 99_999,
        };
        queue.next_queued(&dead).unwrap().unwrap();
        let recovery = worker::recover(&ctx).unwrap();
        if round < 3 {
            assert_eq!(recovery.requeued, ["agent/killer"]);
        } else {
            assert_eq!(recovery.gave_up, ["agent/killer"]);
        }
    }
    let entry = queue.get("agent/killer").unwrap().unwrap();
    assert_eq!(entry.state, State::Unknown);
    assert_eq!(
        entry.reason.as_deref(),
        Some("the check was interrupted 3 times and never finished")
    );
}

#[test]
fn the_owner_of_this_process_is_alive_and_shared() {
    let repo = TestRepo::new();
    let ctx = context(&repo);
    let owner = Owner::for_process(&ctx).unwrap();
    let again = Owner::for_process(&ctx).unwrap();
    assert_eq!(owner.token(), again.token());
    assert_eq!(owner.pid(), std::process::id());
    assert!(worktree::is_alive(&ctx.state(), owner.token()));
    let token = owner.token().to_string();
    let lock = repo
        .state_dir()
        .join("workers")
        .join(format!("{token}.lock"));
    assert!(lock.is_file());
    drop(owner);
    assert!(
        worktree::is_alive(&ctx.state(), &token),
        "one handle is left"
    );
    drop(again);
    assert!(!worktree::is_alive(&ctx.state(), &token));
    assert!(!lock.exists());
}

// ---- what git is asked to do ---------------------------------------------------------

#[test]
fn the_tool_never_asks_git_to_touch_a_branch_or_a_foreign_worktree() {
    let repo = TestRepo::new();
    let agent = busy_agent(&repo, "agent one", "agent/one", "green");
    repo.branch("agent/two", &[("file.txt", "2")]);

    // Never the real `act`, should one be installed on this machine.
    repo.write_local_config("[act]\nbinary = \"/nonexistent/act\"\n");

    // A `git` that writes down every call, first on PATH.
    let real_git = common::find_on_path("git").unwrap();
    let log = repo.root().join("git calls.log");
    let shim_dir = repo.root().join("shim bin");
    common::write_script(
        &shim_dir,
        "git",
        &format!(
            "printf '%s\\t%s\\n' \"$PWD\" \"$*\" >> '{}'\nexec '{}' \"$@\"",
            log.display(),
            real_git.display()
        ),
    );
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = [("PATH", path.as_str())];

    let before = snapshot(&repo, &agent);
    let fingerprint = repo_fingerprint(&repo);
    for (dir, args) in [
        (agent.as_path(), &["add"][..]),
        (repo.path(), &["add", "agent/two"]),
        (repo.path(), &["status"]),
        (agent.as_path(), &["status", "agent/one", "--json"]),
        // Whatever the verdict engine answers, every check gets a scratch
        // worktree, and that is what this test watches.
        (repo.path(), &["work"]),
        (repo.path(), &["status", "--json"]),
        (repo.path(), &["remove", "agent/two"]),
        (repo.path(), &["work"]),
    ] {
        let run = repo.land_with(dir, args, &env);
        assert!(run.success(), "{args:?}: {}", run.stderr);
    }
    assert_eq!(snapshot(&repo, &agent), before);
    assert_eq!(repo_fingerprint(&repo), fingerprint);
    assert!(scratch_dirs(&repo).is_empty());

    // Every git call, with the directory it ran in. Inside a scratch
    // checkout (the tool's own repository) anything goes. Everywhere else
    // only reading is allowed.
    let calls = std::fs::read_to_string(&log).unwrap();
    let scratch_root = repo.state_dir().join("worktrees");
    let scratch_root = scratch_root.to_str().unwrap();
    let mut checkouts = 0;
    for call in calls.lines() {
        let (cwd, args) = call.split_once('\t').expect("cwd and arguments");
        if cwd.starts_with(scratch_root) {
            if args.starts_with("init ") {
                assert!(args.contains("--template="), "{call}");
                checkouts += 1;
            }
            continue;
        }
        let words: Vec<&str> = args.split_whitespace().collect();
        // Skip leading `-c key=value` pairs to find the subcommand.
        let mut index = 0;
        while words.get(index) == Some(&"-c") {
            index += 2;
        }
        let subcommand = words.get(index).copied().unwrap_or("");
        // Is it a partial clone? Only reads.
        if subcommand == "config" && words.get(index + 1) == Some(&"--get-regexp") {
            continue;
        }
        // The engine reads the target remote's URL to name the repository.
        // `remote get-url` only reads; every other `remote` call would write.
        if subcommand == "remote" && words.get(index + 1) == Some(&"get-url") {
            continue;
        }
        assert!(
            [
                "rev-parse",
                "symbolic-ref",
                "for-each-ref",
                "--version",
                "cat-file",
                "ls-tree",
                "ls-files",
                "show",
                "log",
                "diff",
                "status",
                "merge-base",
                "rev-list",
                "upload-pack",
            ]
            .contains(&subcommand),
            "git call outside a scratch checkout that is not read-only: {call}"
        );
    }
    assert!(
        checkouts >= 2,
        "both branches got a scratch checkout:\n{calls}"
    );
}
