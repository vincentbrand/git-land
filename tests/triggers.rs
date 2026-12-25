//! Plan 04, triggers: commits, lines and time, each at its exact
//! threshold, their precedence, `0 = off`, the empty pool, and what
//! `git land status` shows. Time is controlled through the tool's clock.

mod batch_support;
mod common;

use batch_support::{mac_unknown_jobs, red_jobs, Answer, Rig, Script, T0};
use git_land::batch::{self, BatchState, Outcome, Progress, TriggerKind};
use git_land::queue::State;
use serde_json::Value;

fn config(commits: u64, lines: u64, hours: u64) -> String {
    format!("[batch]\nmax_commits = {commits}\nmax_lines = {lines}\nmax_age_hours = {hours}\n")
}

/// The progress of the pool at `now` under the thresholds given.
fn progress(rig: &Rig, now: i64, commits: u64, lines: u64, hours: u64) -> Progress {
    rig.repo.write_local_config(&config(commits, lines, hours));
    let ctx = rig.ctx(now);
    let queue = rig.queue(now);
    let full = batch::progress(&ctx, &queue).unwrap();
    // The cheap evaluation used on every add must agree about what fires.
    let quick = batch::evaluate(&ctx, &queue).unwrap();
    assert_eq!(quick.fired, full.fired);
    full
}

fn fired(rig: &Rig, now: i64, commits: u64, lines: u64, hours: u64) -> Option<TriggerKind> {
    progress(rig, now, commits, lines, hours)
        .fired
        .map(|fired| fired.kind)
}

/// `agent/a`: one commit, 7 lines. `agent/b`: two commits, 1 line each.
/// Pooled at `T0` and `T0 + 600`. Together: 3 commits, 9 lines.
fn pool_of_three_commits(rig: &Rig) {
    rig.repo
        .branch("agent/a", &[("a.txt", "1\n2\n3\n4\n5\n6\n7\n")]);
    rig.green("agent/a", T0);
    rig.repo.branch("agent/b", &[("b1.txt", "one\n")]);
    rig.repo
        .branch_from("agent/b", "develop", &[("b2.txt", "two\n")]);
    rig.green("agent/b", T0 + 600);
}

#[test]
fn the_commit_trigger_fires_at_its_threshold_and_not_one_below() {
    let rig = Rig::new(&config(0, 0, 0));
    pool_of_three_commits(&rig);
    let at = progress(&rig, T0 + 1000, 3, 0, 0);
    assert_eq!(at.commits, Some(3));
    let hit = at.fired.unwrap();
    assert_eq!(
        (hit.kind, hit.count, hit.limit),
        (TriggerKind::Commits, 3, 3)
    );
    assert_eq!(fired(&rig, T0 + 1000, 4, 0, 0), None, "one below");
    assert_eq!(fired(&rig, T0 + 1000, 2, 0, 0), Some(TriggerKind::Commits));
}

#[test]
fn shared_ancestry_counts_once_and_commits_in_the_target_do_not_count() {
    let rig = Rig::new(&config(0, 0, 0));
    // s2 is stacked on s1: two unique commits, not three.
    rig.branch("agent/s1", "s1.txt");
    rig.repo
        .branch_from("agent/s2", "agent/s1", &[("s2.txt", "s2\n")]);
    rig.green("agent/s1", T0);
    rig.green("agent/s2", T0 + 1);
    let stacked = progress(&rig, T0 + 10, 20, 0, 0);
    assert_eq!(stacked.commits, Some(2));
    // Lines are per branch against the target: s2 shows s1's line again.
    assert_eq!(stacked.lines, Some(3));

    // s1 lands: only s2's own commit is left.
    let s1 = rig.repo.sha("refs/heads/agent/s1");
    rig.repo.git(&[
        "push",
        "--quiet",
        "origin",
        &format!("{s1}:refs/heads/develop"),
    ]);
    let after = progress(&rig, T0 + 10, 20, 0, 0);
    assert_eq!(after.commits, Some(1));
    assert_eq!(after.lines, Some(1));
}

#[test]
fn the_line_trigger_fires_at_its_threshold_and_not_one_below() {
    let rig = Rig::new(&config(0, 0, 0));
    pool_of_three_commits(&rig);
    let at = progress(&rig, T0 + 1000, 0, 9, 0);
    assert_eq!(at.lines, Some(9));
    let hit = at.fired.unwrap();
    assert_eq!((hit.kind, hit.count, hit.limit), (TriggerKind::Lines, 9, 9));
    assert_eq!(fired(&rig, T0 + 1000, 0, 10, 0), None, "one below");
}

#[test]
fn lines_are_added_plus_deleted_and_binary_files_count_nothing() {
    let rig = Rig::new(&config(0, 0, 0));
    // One line replaced in README.md: one added, one deleted.
    rig.repo
        .branch("agent/edit", &[("README.md", "# changed\n")]);
    rig.green("agent/edit", T0);
    assert_eq!(progress(&rig, T0 + 1, 0, 100, 0).lines, Some(2));

    // A binary file changes nothing about the count.
    let dir = rig.repo.root().join("binary wt");
    rig.repo.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        dir.to_str().unwrap(),
        "develop",
    ]);
    std::fs::write(
        dir.join("blob.bin"),
        [0u8, 159, 146, 150, 0, 1, 2, 3, 10, 0],
    )
    .unwrap();
    rig.repo.git_in(&dir, &["add", "blob.bin"]);
    rig.repo
        .git_in(&dir, &["commit", "--quiet", "-m", "binary"]);
    let sha = rig.repo.git_in(&dir, &["rev-parse", "HEAD"]);
    rig.repo.git(&["update-ref", "refs/heads/agent/bin", &sha]);
    rig.repo
        .git(&["worktree", "remove", "--force", dir.to_str().unwrap()]);
    rig.green("agent/bin", T0 + 1);
    let both = progress(&rig, T0 + 2, 0, 100, 0);
    assert_eq!(both.lines, Some(2));
    assert_eq!(both.commits, Some(2));
}

#[test]
fn the_time_trigger_fires_when_the_oldest_entry_reaches_the_age() {
    let rig = Rig::new(&config(0, 0, 0));
    pool_of_three_commits(&rig);
    // Two hours after agent/a turned green, to the second.
    assert_eq!(fired(&rig, T0 + 7199, 0, 0, 2), None, "one second early");
    let at = progress(&rig, T0 + 7200, 0, 0, 2);
    assert_eq!(at.age_seconds, Some(7200));
    let hit = at.fired.unwrap();
    assert_eq!(
        (hit.kind, hit.count, hit.limit),
        (TriggerKind::Time, 7200, 7200)
    );
    // The younger entry does not hide the older one, and does not fire
    // on its own age.
    assert_eq!(
        fired(&rig, T0 + 600 + 7199, 0, 0, 2),
        Some(TriggerKind::Time)
    );
}

#[test]
fn the_time_trigger_counts_from_turning_green_not_from_being_added() {
    let rig = Rig::new(&config(0, 0, 0));
    let sha = rig.branch("agent/a", "a.txt");
    // Added long before it was checked.
    rig.queue(T0 - 50_000).add("agent/a", &sha).unwrap();
    rig.green("agent/a", T0);
    assert_eq!(rig.entry("agent/a").added_at, T0 - 50_000);
    assert_eq!(fired(&rig, T0 + 3599, 0, 0, 1), None);
    assert_eq!(fired(&rig, T0 + 3600, 0, 0, 1), Some(TriggerKind::Time));
}

#[test]
fn with_all_three_set_the_first_one_wins() {
    let rig = Rig::new(&config(0, 0, 0));
    pool_of_three_commits(&rig);
    let late = T0 + 3 * 3600;
    // Only one is reached: that one closes the batch.
    assert_eq!(
        fired(&rig, T0 + 1000, 3, 100, 1),
        Some(TriggerKind::Commits)
    );
    assert_eq!(fired(&rig, T0 + 1000, 100, 9, 1), Some(TriggerKind::Lines));
    assert_eq!(fired(&rig, late, 100, 100, 1), Some(TriggerKind::Time));
    assert_eq!(fired(&rig, T0 + 1000, 100, 100, 1), None);
    // Several reached at the same evaluation: commits, then lines, then time.
    assert_eq!(fired(&rig, late, 3, 9, 1), Some(TriggerKind::Commits));
    assert_eq!(fired(&rig, late, 100, 9, 1), Some(TriggerKind::Lines));
    assert_eq!(fired(&rig, late, 3, 100, 1), Some(TriggerKind::Commits));
}

#[test]
fn a_trigger_set_to_zero_is_off() {
    let rig = Rig::new(&config(0, 0, 0));
    pool_of_three_commits(&rig);
    let far = T0 + 400 * 86_400;
    let off = progress(&rig, far, 0, 0, 0);
    assert_eq!(off.fired, None);
    assert_eq!(off.commits, Some(3));
    assert_eq!(off.lines, Some(9));
    assert_eq!(
        off.summary(),
        "commits 3 (off), lines 9 (off), age 400d (off)"
    );
    // Each one alone still works with the others off.
    assert_eq!(fired(&rig, far, 1, 0, 0), Some(TriggerKind::Commits));
    assert_eq!(fired(&rig, far, 0, 1, 0), Some(TriggerKind::Lines));
    assert_eq!(fired(&rig, far, 0, 0, 1), Some(TriggerKind::Time));
    // And nothing is assembled while everything is off.
    rig.repo.write_local_config(&config(0, 0, 0));
    let script = Script::green();
    let done =
        batch::on_pool_changed_with(&rig.ctx(far), &|c, d, s, o| script.check(c, d, s, o)).unwrap();
    assert!(done.is_empty());
    assert!(rig.batches().is_empty());
}

#[test]
fn an_empty_pool_never_closes_a_batch() {
    let rig = Rig::new(&config(1, 1, 1));
    // Entries that are not in the pool: red, queued, held.
    rig.branch("agent/red", "red.txt");
    rig.checked("agent/red", T0, red_jobs());
    let held = rig.pooled("held", T0);
    rig.queue(T0)
        .set_hold("agent/held", &held, true, Some("waiting"))
        .unwrap()
        .require()
        .unwrap();
    let queued = rig.branch("agent/queued", "queued.txt");
    rig.queue(T0).add("agent/queued", &queued).unwrap();

    let far = T0 + 30 * 86_400;
    let empty = progress(&rig, far, 1, 1, 1);
    assert!(empty.pool.is_empty());
    assert_eq!(empty.fired, None);
    assert_eq!(empty.age_seconds, None);
    assert_eq!(empty.summary(), "commits 0/1, lines 0/1, age -/1h");

    let script = Script::green();
    let done =
        batch::on_pool_changed_with(&rig.ctx(far), &|c, d, s, o| script.check(c, d, s, o)).unwrap();
    assert!(done.is_empty());
    assert!(rig.batches().is_empty());
    assert_eq!(script.count(), 0);
}

#[test]
fn a_repository_without_state_is_left_without_state() {
    let rig = Rig::new(&config(1, 1, 1));
    std::fs::remove_file(rig.repo.state_dir().join("config.local.toml")).unwrap();
    std::fs::remove_dir(rig.repo.state_dir()).unwrap();
    batch::on_pool_changed(&rig.ctx(T0)).unwrap();
    assert!(batch::recover(&rig.ctx(T0)).unwrap().is_empty());
    assert!(batch::release_limit_holds(&rig.ctx(T0)).unwrap().is_empty());
    assert!(!rig.repo.state_dir().exists());
}

#[test]
fn a_trigger_that_fires_assembles_the_batch_and_records_itself() {
    let rig = Rig::new(&config(3, 0, 0));
    rig.repo
        .branch("agent/a", &[("a.txt", "1\n2\n3\n4\n5\n6\n7\n")]);
    rig.green("agent/a", T0);
    let script = Script::green();
    let check = |c: &git_land::Context,
                 d: &std::path::Path,
                 s: &str,
                 o: &git_land::engine::CheckOptions| script.check(c, d, s, o);

    // One commit of three: nothing happens, nothing is checked.
    assert!(batch::on_pool_changed_with(&rig.ctx(T0 + 10), &check)
        .unwrap()
        .is_empty());
    assert_eq!(script.count(), 0);
    assert!(rig.batches().is_empty());

    // The third commit arrives.
    rig.repo.branch("agent/b", &[("b1.txt", "one\n")]);
    rig.repo
        .branch_from("agent/b", "develop", &[("b2.txt", "two\n")]);
    rig.green("agent/b", T0 + 600);
    let done = batch::on_pool_changed_with(&rig.ctx(T0 + 700), &check).unwrap();
    assert_eq!(done.len(), 1);
    assert!(done[0].is_ready());
    let batch = done[0].batch.clone().unwrap();
    assert_eq!(batch.state, BatchState::Ready);
    assert_eq!(batch.trigger.kind, TriggerKind::Commits);
    assert_eq!((batch.trigger.count, batch.trigger.limit), (3, 3));
    assert_eq!(batch.trigger.to_string(), "commits 3/3");
    assert_eq!(rig.state("agent/a"), State::Batched);
    assert_eq!(rig.state("agent/b"), State::Batched);
    assert_eq!(script.count(), 1);

    // The pool is empty now; another call does nothing.
    assert!(batch::on_pool_changed_with(&rig.ctx(T0 + 800), &check)
        .unwrap()
        .is_empty());
    assert_eq!(rig.batches().len(), 1);
}

#[test]
fn the_time_trigger_closes_a_batch_with_no_other_activity() {
    let rig = Rig::new(&config(0, 0, 6));
    rig.pooled("a", T0);
    let script = Script::green();
    let check = |c: &git_land::Context,
                 d: &std::path::Path,
                 s: &str,
                 o: &git_land::engine::CheckOptions| script.check(c, d, s, o);
    let early = batch::on_pool_changed_with(&rig.ctx(T0 + 6 * 3600 - 1), &check).unwrap();
    assert!(early.is_empty());
    let done = batch::on_pool_changed_with(&rig.ctx(T0 + 6 * 3600), &check).unwrap();
    assert_eq!(done.len(), 1);
    let batch = done[0].batch.clone().unwrap();
    assert_eq!(batch.trigger.kind, TriggerKind::Time);
    assert_eq!(batch.trigger.to_string(), "age 6h/6h");
    assert_eq!(batch.created_at, T0 + 6 * 3600);
    assert_eq!(batch.state, BatchState::Ready);
}

#[test]
fn a_pool_that_just_failed_is_not_assembled_again_until_something_changes() {
    let rig = Rig::new(&config(1, 0, 0));
    rig.pooled("a", T0);
    // The target is red: no batch, nobody blamed, pool unchanged.
    let script = Script::new(|_| Answer::Red);
    let check = |c: &git_land::Context,
                 d: &std::path::Path,
                 s: &str,
                 o: &git_land::engine::CheckOptions| script.check(c, d, s, o);
    let first = batch::on_pool_changed_with(&rig.ctx(T0 + 100), &check).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].batch.as_ref().unwrap().outcome,
        Some(Outcome::TargetRed)
    );
    let runs = script.count();
    assert!(runs > 0);

    // The trigger still fires, but the same pool on the same target is
    // left alone: no new batch, no new run.
    for later in [101, 600, 1799] {
        let again = batch::on_pool_changed_with(&rig.ctx(T0 + 100 + later), &check).unwrap();
        assert!(again.is_empty(), "after {later}s");
    }
    assert_eq!(script.count(), runs);
    assert_eq!(rig.batches().len(), 1);

    // `git land go` is not held back.
    let manual = rig.go(T0 + 700, &script);
    assert_eq!(manual.batch.unwrap().outcome, Some(Outcome::TargetRed));
    assert_eq!(rig.batches().len(), 2);

    // After the waiting time it is tried again by itself...
    let wait = batch::RETRY_AFTER_FAILURE_SECONDS;
    let retried = batch::on_pool_changed_with(&rig.ctx(T0 + 700 + wait), &check).unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(rig.batches().len(), 3);
    // ...and at once when the pool changes.
    rig.pooled("b", T0 + 701 + wait);
    let changed = batch::on_pool_changed_with(&rig.ctx(T0 + 702 + wait), &check).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(rig.batches().len(), 4);
    assert_eq!(rig.pool().len(), 2, "still nobody blamed");
}

#[test]
fn evaluation_never_fetches_and_compares_with_what_is_known_locally() {
    let rig = Rig::new(&config(20, 0, 0));
    rig.pooled("a", T0);
    // origin moves on; nobody fetched.
    let up = rig.branch("tmp/up", "upstream.txt");
    let origin = rig.origin.clone().unwrap();
    rig.repo.git_in(
        &origin,
        &[
            "fetch",
            "--quiet",
            rig.repo.path().to_str().unwrap(),
            "refs/heads/tmp/up:refs/heads/develop",
        ],
    );
    let known = rig.repo.sha("refs/remotes/origin/develop");
    assert_ne!(known, up);

    let seen = progress(&rig, T0 + 10, 20, 500, 6);
    let target = seen.target.unwrap();
    assert_eq!(target.refname, "refs/remotes/origin/develop");
    assert!(target.remote_tracking);
    assert_eq!(target.commit, known);
    assert_eq!(rig.repo.sha("refs/remotes/origin/develop"), known);
    assert!(!rig.repo.common_dir().join("FETCH_HEAD").exists());
}

#[test]
fn without_a_remote_the_pool_is_compared_with_the_local_target_branch() {
    let rig = Rig::without_origin(&config(20, 500, 6));
    rig.pooled("a", T0);
    let seen = progress(&rig, T0 + 10, 20, 500, 6);
    let target = seen.target.unwrap();
    assert_eq!(target.refname, "refs/heads/develop");
    assert!(!target.remote_tracking);
    assert_eq!(seen.commits, Some(1));
    assert_eq!(seen.lines, Some(1));
    assert!(seen.notes.is_empty());
}

#[test]
fn a_missing_target_branch_is_a_note_and_only_time_can_fire() {
    let rig = Rig::without_origin(&format!(
        "[target]\nbranch = \"trunk\"\n{}",
        config(1, 1, 1)
    ));
    rig.pooled("a", T0);
    let ctx = rig.ctx(T0 + 10);
    let queue = rig.queue(T0 + 10);
    let seen = batch::progress(&ctx, &queue).unwrap();
    assert_eq!(seen.target, None);
    assert_eq!((seen.commits, seen.lines), (None, None));
    assert_eq!(seen.fired, None);
    assert!(
        seen.notes[0].contains("`trunk` does not exist"),
        "{:?}",
        seen.notes
    );
    assert_eq!(seen.summary(), "commits ?/1, lines ?/1, age 10s/1h");
    let late = batch::progress(&rig.ctx(T0 + 3600), &queue).unwrap();
    assert_eq!(late.fired.map(|f| f.kind), Some(TriggerKind::Time));
}

#[test]
fn unknown_branches_count_toward_the_triggers_only_when_they_join_batches() {
    let rig = Rig::new(&config(0, 0, 0));
    rig.pooled("a", T0 + 100);
    rig.branch("agent/u", "u.txt");
    rig.checked("agent/u", T0, mac_unknown_jobs());

    let off = progress(&rig, T0 + 200, 20, 500, 6);
    assert_eq!(off.pool.len(), 1);
    assert_eq!(off.commits, Some(1));
    assert_eq!(off.age_seconds, Some(100));

    rig.repo.write_local_config(
        "[batch]\nmax_commits = 2\nmax_lines = 0\nmax_age_hours = 0\nunknown_joins_batch = true\n",
    );
    let ctx = rig.ctx(T0 + 200);
    let queue = rig.queue(T0 + 200);
    let on = batch::progress(&ctx, &queue).unwrap();
    let names: Vec<&str> = on.pool.iter().map(|e| e.branch.as_str()).collect();
    assert_eq!(names, ["agent/u", "agent/a"], "by the time of the verdict");
    assert_eq!(on.commits, Some(2));
    assert_eq!(on.age_seconds, Some(200), "the unknown entry is the oldest");
    assert_eq!(on.fired.map(|f| f.kind), Some(TriggerKind::Commits));
}

// ---- `git land status` ---------------------------------------------------------------

#[test]
fn status_shows_pool_trigger_progress_and_batches() {
    let rig = Rig::new(&config(20, 500, 6));
    pool_of_three_commits(&rig);
    rig.branch("agent/red", "red.txt");
    rig.checked("agent/red", T0 + 700, red_jobs());
    let now = T0 + 4320;

    let text = rig.repo.land_at(now, &["status"]);
    text.assert_success();
    assert!(
        text.stdout
            .contains("pool:      2 branches, oldest first: agent/a, agent/b\n"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.contains(
            "triggers:  commits 3/20, lines 9/500, age 1h12m/6h (against origin/develop)\n"
        ),
        "{}",
        text.stdout
    );
    assert!(!text.stdout.contains("batches:"), "{}", text.stdout);

    let run = rig.repo.land_at(now, &["status", "--json"]);
    run.assert_success();
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    // The keys of plan 03 are still there.
    assert_eq!(json["counts"]["green"], 2);
    assert_eq!(json["entries"].as_array().unwrap().len(), 3);
    let pool: Vec<&str> = json["pool"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["branch"].as_str().unwrap())
        .collect();
    assert_eq!(pool, ["agent/a", "agent/b"]);
    assert_eq!(json["pool"][0]["commit"], rig.repo.sha("agent/a").as_str());
    let triggers = &json["triggers"];
    assert_eq!(
        triggers["commits"],
        serde_json::json!({"count": 3, "limit": 20})
    );
    assert_eq!(
        triggers["lines"],
        serde_json::json!({"count": 9, "limit": 500})
    );
    assert_eq!(
        triggers["age"],
        serde_json::json!({"seconds": 4320, "limit_seconds": 21600})
    );
    assert_eq!(triggers["target"]["refname"], "refs/remotes/origin/develop");
    assert_eq!(triggers["fired"], Value::Null);
    assert_eq!(
        triggers["summary"],
        "commits 3/20, lines 9/500, age 1h12m/6h"
    );
    assert_eq!(json["batches"], serde_json::json!([]));

    // Status only looks: no batch was made although nothing stops one.
    assert!(rig.batches().is_empty());

    // With a batch.
    rig.repo.write_local_config(&config(0, 0, 0));
    let assembly = rig.go(now + 60, &Script::green());
    assert!(assembly.is_ready());
    let text = rig.repo.land_at(now + 360, &["status"]);
    text.assert_success();
    assert!(
        text.stdout.contains("pool:      empty\n"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout
            .contains("triggers:  commits 0 (off), lines 0 (off), age - (off)"),
        "{}",
        text.stdout
    );
    let line = text
        .stdout
        .lines()
        .find(|line| line.contains("land/batch-1"))
        .unwrap_or_else(|| panic!("no batch line in\n{}", text.stdout));
    assert!(line.contains("ready"), "{line}");
    assert!(line.contains("2 branches"), "{line}");
    assert!(line.contains("manual trigger"), "{line}");
    assert!(line.contains("5m ago"), "{line}");

    let run = rig.repo.land_at(now + 360, &["status", "--json"]);
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    let batch = &json["batches"][0];
    assert_eq!(batch["id"], 1);
    assert_eq!(batch["state"], "ready");
    assert_eq!(batch["outcome"], "ready");
    assert_eq!(batch["branch"], "land/batch-1");
    assert_eq!(batch["trigger"], "manual");
    assert_eq!(batch["verdict"], "green");
    assert_eq!(batch["branches"], 2);
    assert_eq!(batch["dry_run"], false);
    assert_eq!(json["counts"]["batched"], 2);
    assert_eq!(json["pool"], serde_json::json!([]));
}

#[test]
fn status_of_a_repository_without_state_has_the_new_keys_and_creates_nothing() {
    let rig = Rig::new(&config(20, 500, 6));
    std::fs::remove_file(rig.repo.state_dir().join("config.local.toml")).unwrap();
    std::fs::remove_dir(rig.repo.state_dir()).unwrap();
    let run = rig.repo.land_at(T0, &["status", "--json"]);
    run.assert_success();
    let json: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(json["pool"], serde_json::json!([]));
    assert_eq!(json["batches"], serde_json::json!([]));
    assert_eq!(json["triggers"]["commits"]["limit"], 20);
    assert_eq!(json["triggers"]["fired"], Value::Null);
    assert!(!rig.repo.state_dir().exists());
}
