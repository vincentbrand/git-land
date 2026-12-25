//! `handoff::submit` and `handoff::follow`: a commit travels from a
//! recorded handoff to a merged PR, and every step survives being run
//! again.

mod common;
mod handoff_support;

use std::path::PathBuf;

use common::TestRepo;
use git_land::handoff::body::PrText;
use git_land::handoff::{
    self, follow, submit, CheckStatus, ExpectedCheck, HandoffStatus, NewHandoff, Progress,
};
use handoff_support::{context, remote_refs, remote_sha, Gh};
use serde_json::json;

fn setup(config: &str) -> (TestRepo, PathBuf, Gh) {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let gh = Gh::new(&repo);
    repo.write_config(&format!(
        "[handoff]\ngh_binary = {}\n{config}",
        common::toml_str(&gh.bin)
    ));
    gh.script(json!({"remote": origin}));
    repo.land(&["init"]).assert_success();
    (repo, origin, gh)
}

fn text(title: &str) -> PrText {
    PrText {
        title: title.to_string(),
        body: "generated body\n".to_string(),
    }
}

#[test]
fn a_batch_goes_from_record_to_merged_with_one_push_and_one_pr() {
    let (repo, origin, gh) = setup("auto_merge = true\n");
    gh.script(json!({
        "remote": origin,
        "rules": [{"head": "land/batch-*", "checks": [
            [],
            {"check": "IN_PROGRESS"},
            [{"name": "check", "state": "SUCCESS", "seconds": 120}]
        ]}]
    }));
    let develop = repo.sha("develop");
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    let new = NewHandoff::batch("origin", "land/batch-1", &sha, "develop", "1");

    let handoff = submit(&ctx, &conn, &client, &new, &text("land batch 1"), &[]).unwrap();
    assert_eq!(handoff.status, HandoffStatus::PrOpen);
    assert_eq!(handoff.pr_number, Some(1));
    assert_eq!(
        handoff.pr_url.as_deref(),
        Some("https://github.com/standin/repo/pull/1")
    );
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/land/batch-1").unwrap(),
        sha
    );
    assert_eq!(
        remote_refs(&repo, &origin),
        ["refs/heads/develop", "refs/heads/land/batch-1"]
    );

    // A restart submits again: same row, no second PR.
    let again = submit(&ctx, &conn, &client, &new, &text("land batch 1"), &[]).unwrap();
    assert_eq!(again, handoff);
    assert_eq!(gh.count(&["pr", "create"]), 1);
    assert_eq!(gh.prs().len(), 1);
    let body = gh.prs()[0]["body"].as_str().unwrap().to_string();
    assert!(
        body.starts_with("generated body\n<!-- git-land:pr:"),
        "{body}"
    );

    let expected = [ExpectedCheck::new("check")];
    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &expected).unwrap(),
        Progress::Waiting,
        "no checks reported yet"
    );
    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &expected).unwrap(),
        Progress::Waiting
    );
    let done = follow(&ctx, &conn, &client, &handoff, &expected).unwrap();
    let landed = remote_sha(&repo, &origin, "refs/heads/develop").unwrap();
    assert_eq!(
        done,
        Progress::Merged {
            merge_commit: Some(landed.clone())
        }
    );
    assert_eq!(
        repo.git_in(&origin, &["rev-list", "--parents", "-n", "1", "develop"]),
        format!("{landed} {develop} {sha}")
    );
    assert_eq!(gh.count(&["pr", "merge"]), 1);
    let stored = handoff::get_handoff(&conn, handoff.id).unwrap();
    assert_eq!(stored.status, HandoffStatus::Merged);
    let checks = handoff::checks_for_batch(&conn, "1").unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].result, CheckStatus::Success);
    assert_eq!(checks[0].duration_seconds, Some(120));

    // Following a merged handoff again is harmless, and submitting it
    // again sends nothing.
    assert!(matches!(
        follow(&ctx, &conn, &client, &stored, &expected).unwrap(),
        Progress::Merged { .. }
    ));
    let after = submit(&ctx, &conn, &client, &new, &text("land batch 1"), &[]).unwrap();
    assert_eq!(after.status, HandoffStatus::Merged);
    assert_eq!(gh.count(&["pr", "create"]), 1);
    assert_eq!(gh.count(&["pr", "merge"]), 1);
}

#[test]
fn green_without_auto_merge_waits_for_a_person() {
    let (repo, origin, gh) = setup("");
    gh.script(json!({"remote": origin, "checks": [{"check": "SUCCESS"}]}));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    let new = NewHandoff::batch("origin", "land/batch-1", &sha, "develop", "1");
    let handoff = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap();

    // A job of the local run that GitHub has not reported keeps it open.
    let more = ["check", "deploy"].map(ExpectedCheck::new);
    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &more).unwrap(),
        Progress::Waiting
    );
    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &[]).unwrap(),
        Progress::Green
    );
    assert_eq!(gh.count(&["pr", "merge"]), 0, "the tool does not merge");
    assert_eq!(
        handoff::get_handoff(&conn, handoff.id).unwrap().status,
        HandoffStatus::PrOpen
    );

    // Somebody merges on GitHub; the next look notices.
    gh.run(&["pr", "merge", "1", "--merge"]).assert_success();
    let progress = follow(&ctx, &conn, &client, &handoff, &[]).unwrap();
    assert!(
        matches!(
            progress,
            Progress::Merged {
                merge_commit: Some(_)
            }
        ),
        "{progress:?}"
    );
    assert_eq!(
        handoff::get_handoff(&conn, handoff.id).unwrap().status,
        HandoffStatus::Merged
    );
}

#[test]
fn github_red_marks_the_handoff_failed_and_keeps_the_pr_open() {
    let (repo, origin, gh) = setup("auto_merge = true\n");
    gh.script(json!({
        "remote": origin,
        "checks": [
            {"test": "FAILURE", "lint": "IN_PROGRESS"},
            {"test": "FAILURE", "lint": "SUCCESS"}
        ]
    }));
    let develop = remote_sha(&repo, &origin, "refs/heads/develop").unwrap();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    let new = NewHandoff::batch("origin", "land/batch-1", &sha, "develop", "1");
    let handoff = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap();

    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &[]).unwrap(),
        Progress::Waiting,
        "a failure is not final until every job has answered"
    );
    assert_eq!(
        follow(&ctx, &conn, &client, &handoff, &[]).unwrap(),
        Progress::Red {
            failed: vec!["test".to_string()]
        }
    );
    let stored = handoff::get_handoff(&conn, handoff.id).unwrap();
    assert_eq!(stored.status, HandoffStatus::Failed);
    assert_eq!(gh.prs()[0]["state"], "OPEN");
    assert_eq!(gh.count(&["pr", "merge"]), 0);
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/develop").unwrap(),
        develop
    );
    // What drift detection needs: the per-job answers, by batch.
    let results: Vec<(String, CheckStatus)> = handoff::checks_for_batch(&conn, "1")
        .unwrap()
        .into_iter()
        .map(|check| (check.job_name, check.result))
        .collect();
    assert_eq!(
        results,
        [
            ("lint".to_string(), CheckStatus::Success),
            ("test".to_string(), CheckStatus::Failure)
        ]
    );
    // A failed handoff is not pushed or opened again by a re-submit.
    let again = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap();
    assert_eq!(again.status, HandoffStatus::Failed);
    assert_eq!(gh.count(&["pr", "create"]), 1);
}

#[test]
fn an_unknown_branch_gets_its_own_labelled_pr() {
    let (repo, origin, gh) = setup("");
    let sha = repo.branch("agent/needs-github", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    let label = ctx.config.handoff.regular_label.clone();
    let new = NewHandoff::regular("origin", "agent/needs-github", &sha, "develop");
    let handoff = submit(
        &ctx,
        &conn,
        &client,
        &new,
        &text("agent/needs-github"),
        std::slice::from_ref(&label),
    )
    .unwrap();
    assert_eq!(handoff.status, HandoffStatus::PrOpen);
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/needs-github").unwrap(),
        sha
    );
    let pr = &gh.prs()[0];
    assert_eq!(pr["head"], "agent/needs-github");
    assert_eq!(pr["base"], "develop");
    assert_eq!(pr["labels"], json!([label]));

    // The branch moves and is handed off again: same PR, new commit, and
    // the old handoff no longer opens the gate.
    let moved = repo.branch("agent/needs-github", &[("x.txt", "more\n")]);
    let newer = NewHandoff::regular("origin", "agent/needs-github", &moved, "develop");
    let second = submit(
        &ctx,
        &conn,
        &client,
        &newer,
        &text("agent/needs-github"),
        &[label],
    )
    .unwrap();
    assert_ne!(second.id, handoff.id);
    assert_eq!(second.pr_number, handoff.pr_number);
    assert_eq!(gh.prs().len(), 1);
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/needs-github").unwrap(),
        moved
    );
    assert_eq!(
        handoff::get_handoff(&conn, handoff.id).unwrap().status,
        HandoffStatus::Superseded
    );
}

#[test]
fn a_crash_between_push_and_pr_is_repaired_by_submitting_again() {
    let (repo, origin, gh) = setup("");
    gh.script(json!({
        "remote": origin,
        "fail": [{"command": "pr create", "times": 1, "stderr": "HTTP 502"}]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    let new = NewHandoff::batch("origin", "land/batch-1", &sha, "develop", "1");

    let err = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap_err();
    assert!(err.to_string().contains("HTTP 502"), "{err}");
    let stored = handoff::open_handoffs(&conn).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, HandoffStatus::Pushed, "pushed, no PR yet");
    assert!(follow(&ctx, &conn, &client, &stored[0], &[]).is_err());

    let handoff = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap();
    assert_eq!(handoff.id, stored[0].id);
    assert_eq!(handoff.status, HandoffStatus::PrOpen);
    assert_eq!(gh.prs().len(), 1);
}

#[test]
fn nothing_is_sent_when_the_gate_or_github_says_no() {
    let (repo, origin, gh) = setup("");
    gh.script(json!({"remote": origin, "auth": {"ok": false}}));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let ctx = context(&repo);
    let conn = ctx.open_db().unwrap();
    let client = gh.client(&repo);
    // Not a commit id: refused before anything happens.
    let bad = NewHandoff::regular("origin", "agent/x", "agent/x", "develop");
    assert!(submit(&ctx, &conn, &client, &bad, &text("t"), &[]).is_err());
    assert!(gh.calls().is_empty());
    assert_eq!(remote_refs(&repo, &origin), ["refs/heads/develop"]);
    // The target branch is never a handoff's destination.
    let target = NewHandoff::regular("origin", "develop", &sha, "develop");
    assert!(submit(&ctx, &conn, &client, &target, &text("t"), &[]).is_err());
    assert_eq!(remote_refs(&repo, &origin), ["refs/heads/develop"]);
    // gh is not logged in: the branch is there, the PR is not, and the
    // error says why.
    let new = NewHandoff::regular("origin", "agent/x", &sha, "develop");
    let err = submit(&ctx, &conn, &client, &new, &text("t"), &[]).unwrap_err();
    assert!(err.to_string().contains("gh is not authenticated"), "{err}");
    assert!(gh.prs().is_empty());
}
