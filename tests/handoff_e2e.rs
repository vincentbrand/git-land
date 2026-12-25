//! The whole road, locally: agent branches are added, the worker checks
//! them with the stand-in for `act`, a trigger closes the batch, one step
//! sends it, the stand-in for `gh` reports green checks, the PR is merged
//! into the bare origin's `develop`, and the entries have landed.

mod common;
mod handoff_support;
mod orchestrate_support;

use orchestrate_support::{script, Land, Opts, RED, UNKNOWN};
use serde_json::{json, Value};

#[test]
fn three_agent_branches_travel_from_add_to_a_merged_batch_on_develop() {
    let land = Land::new(Opts {
        handoff: "auto_merge = true",
        // The third green branch closes the batch.
        batch: Some("max_commits = 3\nmax_lines = 0\nmax_age_hours = 0"),
        ..Opts::default()
    });
    land.gh.script(script(
        &land.origin,
        json!({"rules": [{"head": "*", "checks": [
            [],
            {"test": "IN_PROGRESS"},
            [{"name": "test", "state": "SUCCESS", "seconds": 240}]
        ]}]}),
    ));
    let develop = land.remote_sha("develop").unwrap();

    // Three agents, each in a worktree of its own, plus one red and one
    // unknown branch that must not ride along.
    let mut shas = Vec::new();
    for name in ["one", "two", "three"] {
        let branch = format!("agent/{name}");
        let worktree = land.repo.add_worktree(&format!("agent {name}"), &branch);
        shas.push(land.repo.commit_file(
            &worktree,
            &format!("{name}.txt"),
            name,
            &format!("work of {name}"),
        ));
    }
    land.branch("broken", Some(RED));
    let unknown = land.branch("needs-github", Some(UNKNOWN));
    for name in ["broken", "needs-github", "one", "two", "three"] {
        land.land(&["add", &format!("agent/{name}")])
            .assert_success();
    }

    // The worker checks everything; the commit trigger closes the batch.
    let work = land.land(&["work"]);
    work.assert_success();
    assert!(
        work.stderr.contains("trigger reached (commits 3/3)"),
        "{}",
        work.stderr
    );
    assert!(work.stderr.contains("batch 1 is ready"), "{}", work.stderr);
    assert_eq!(land.entry("agent/broken")["state"], "red");
    assert_eq!(land.entry("agent/needs-github")["state"], "unknown");
    assert_eq!(land.batch(1)["state"], "ready");
    assert_eq!(
        land.remote_refs(),
        ["refs/heads/develop"],
        "nothing left yet"
    );

    // One step: the batch PR and the regular PR of the unknown branch.
    let sent = land.step();
    let mut submitted: Vec<&str> = sent["submitted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["branch"].as_str().unwrap())
        .collect();
    submitted.sort();
    assert_eq!(submitted, ["agent/needs-github", "land/batch-1"]);
    assert_eq!(
        land.remote_refs(),
        [
            "refs/heads/agent/needs-github",
            "refs/heads/develop",
            "refs/heads/land/batch-1"
        ]
    );
    let head = land.remote_sha("land/batch-1").unwrap();

    // GitHub runs once for the batch; the tool follows until it is merged.
    let mut steps = 0;
    while land.batch(1)["state"] != "landed" {
        steps += 1;
        assert!(steps < 6, "the batch never landed");
        land.step();
    }

    // The batch is one merge commit on the bare origin's develop.
    let landed = land.remote_sha("develop").unwrap();
    let parents = land.repo.git_in(
        &land.origin,
        &["rev-list", "--parents", "-n", "1", "develop"],
    );
    assert!(parents.starts_with(&format!("{landed} ")), "{parents}");
    assert!(
        parents.contains(&head) || parents.contains(&unknown),
        "{parents}"
    );
    for sha in &shas {
        land.repo.git_in(
            &land.origin,
            &["merge-base", "--is-ancestor", sha, "develop"],
        );
    }
    assert_ne!(landed, develop);
    for name in ["one", "two", "three"] {
        let entry = land.entry(&format!("agent/{name}"));
        assert_eq!(entry["state"], "landed", "{entry}");
    }
    // The regular PR landed on its own.
    assert_eq!(land.entry("agent/needs-github")["state"], "landed");
    land.repo.git_in(
        &land.origin,
        &["merge-base", "--is-ancestor", &unknown, "develop"],
    );

    // The red branch never left the machine.
    assert_eq!(land.entry("agent/broken")["state"], "red");
    assert!(!land
        .remote_refs()
        .contains(&"refs/heads/agent/broken".to_string()));
    let red = land.local_sha("agent/broken").unwrap();
    assert!(!land
        .repo
        .try_git_in(&land.origin, &["cat-file", "-e", &red])
        .success());

    // Two PRs in all: one for the batch of three, one for the unknown.
    assert_eq!(land.gh.count(&["pr", "create"]), 2);
    assert_eq!(land.gh.count(&["pr", "merge"]), 2);
    let status: Value = land.status();
    assert_eq!(status["counts"]["landed"], 4);
    assert_eq!(status["counts"]["red"], 1);
    // The agents' worktrees were never touched.
    for name in ["one", "two", "three"] {
        let worktree = land
            .repo
            .root()
            .join("work trees")
            .join(format!("agent {name}"));
        assert_eq!(land.repo.git_in(&worktree, &["status", "--porcelain"]), "");
    }
    // Nothing is left to do.
    let ctx = land.ctx();
    assert!(!git_land::handoff::has_open_work(&ctx));
}
