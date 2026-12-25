//! The GitHub client (`handoff::github`) against the `gh` stand-in and a
//! local bare repository as the remote. Nothing leaves the machine.

mod common;
mod handoff_support;

use common::{TestRepo, BASE_TIME};
use git_land::handoff::body::{self, BatchBranch, BatchPr, CommitLine, JobLine, Trigger};
use git_land::handoff::{
    self, CheckStatus, ExpectedCheck, GhError, HandoffStatus, MergeOptions, MergeOutcome, NewPr,
    PrFilter, PrState, Rollup,
};
use handoff_support::{context, record_batch, record_regular, remote_refs, remote_sha, Gh};
use serde_json::json;
use std::path::PathBuf;

/// A repo with a bare origin, the hook installed and the stand-in wired in.
fn setup() -> (TestRepo, PathBuf, Gh) {
    let repo = TestRepo::new();
    let origin = repo.add_origin();
    let gh = Gh::new(&repo);
    gh.configure(&repo);
    gh.script(json!({"remote": origin}));
    repo.land(&["init"]).assert_success();
    (repo, origin, gh)
}

fn new_pr(head: &str) -> NewPr {
    NewPr {
        head: head.to_string(),
        base: "develop".to_string(),
        title: format!("PR for {head}"),
        body: "body\n".to_string(),
        labels: vec![],
    }
}

#[test]
fn push_lands_the_exact_commit_at_the_exact_ref_and_nothing_else() {
    let (repo, origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    repo.branch("agent/y", &[("y.txt", "y\n")]);
    // Things that must not ride along.
    repo.git(&["tag", "v1", "agent/x"]);
    repo.git(&["config", "push.followTags", "true"]);
    let client = gh.client(&repo);

    record_batch(&repo, "1", &sha);
    let pushed = client.push(&sha, "land/batch-1").unwrap();
    assert_eq!(pushed.sha, sha);
    assert!(!pushed.already_there);
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/land/batch-1").unwrap(),
        sha
    );
    assert_eq!(
        remote_refs(&repo, &origin),
        ["refs/heads/develop", "refs/heads/land/batch-1"],
        "one ref arrived; no tag, no agent branch"
    );
    assert_eq!(
        client.remote_branch_sha("land/batch-1").unwrap(),
        Some(sha.clone())
    );
    assert_eq!(client.remote_branch_sha("land/batch").unwrap(), None);

    // Again: nothing is sent, same answer.
    let again = client.push(&sha, "land/batch-1").unwrap();
    assert!(again.already_there);
    assert!(gh.calls().is_empty(), "pushing never involves gh");
}

#[test]
fn push_resolves_a_branch_name_once_and_sends_that_commit() {
    let (repo, origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    let pushed = gh.client(&repo).push("agent/x", "agent/x").unwrap();
    assert_eq!(pushed.sha, sha);
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        sha
    );
}

#[test]
fn push_without_a_recorded_handoff_is_stopped_by_the_gate() {
    let (repo, origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let err = gh.client(&repo).push(&sha, "agent/x").unwrap_err();
    assert!(matches!(err, GhError::Push { .. }), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("blocked by the pre-push gate"), "{text}");
    assert_eq!(text.lines().count(), 1);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
}

#[test]
fn push_refuses_the_target_branch_bad_names_and_never_forces() {
    let (repo, origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let client = gh.client(&repo);
    let develop = remote_sha(&repo, &origin, "refs/heads/develop").unwrap();

    let err = client.push(&sha, "develop").unwrap_err().to_string();
    assert!(err.contains("target branch"), "{err}");
    for bad in [
        "",
        "-x",
        "a..b",
        "with space",
        "refs/heads/x",
        "x.lock",
        "+agent/x",
    ] {
        let err = client.push(&sha, bad).unwrap_err();
        assert!(matches!(err, GhError::Push { .. }), "{bad:?}: {err:?}");
    }
    assert!(client.push("no-such-rev", "agent/x").is_err());
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/develop").unwrap(),
        develop
    );

    // The remote branch is somewhere this commit does not descend from:
    // a plain push is rejected, and the client does not reach for force.
    let other = repo.branch("agent/other", &[("o.txt", "o\n")]);
    record_regular(&repo, "agent/x", &other);
    client.push(&other, "agent/x").unwrap();
    record_regular(&repo, "agent/x", &sha);
    let err = client.push(&sha, "agent/x").unwrap_err().to_string();
    assert!(err.contains("push of agent/x to origin failed"), "{err}");
    assert_eq!(
        remote_sha(&repo, &origin, "refs/heads/agent/x").unwrap(),
        other,
        "the remote branch was not overwritten"
    );
}

#[test]
fn one_pr_per_head_also_across_restarts() {
    let (repo, _origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();

    assert!(client
        .find_open_pr("land/batch-1", "develop")
        .unwrap()
        .is_none());
    let first = client.ensure_pr(&new_pr("land/batch-1")).unwrap();
    assert!(first.created);
    assert_eq!(first.pr.number, 1);
    assert_eq!(first.pr.url, "https://github.com/standin/repo/pull/1");
    assert_eq!(first.pr.state, PrState::Open);

    // "Restart": a new client asks again.
    let second = gh.client(&repo).ensure_pr(&new_pr("land/batch-1")).unwrap();
    assert!(!second.created);
    assert_eq!(second.pr.number, 1);
    assert_eq!(second.pr.head, "land/batch-1");
    assert_eq!(second.pr.base, "develop");
    assert_eq!(second.pr.head_sha.as_deref(), Some(sha.as_str()));

    assert_eq!(gh.count(&["pr", "create"]), 1, "one PR was opened");
    assert_eq!(gh.prs().len(), 1);

    // Asking for a second PR outright is an error with gh's own words.
    let err = client.create_pr(&new_pr("land/batch-1")).unwrap_err();
    let text = err.to_string();
    assert!(
        text.starts_with("`gh pr create` failed (exit 1): a pull request for branch"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 1);
    assert_eq!(gh.prs().len(), 1);
}

#[test]
fn a_pr_created_while_the_answer_got_lost_is_found_not_duplicated() {
    let (repo, origin, gh) = setup();
    gh.script(json!({
        "remote": origin,
        "fail": [{"command": "pr create", "times": 1, "after_effect": true,
                  "stderr": "Post \"https://api.github.com/graphql\": connection reset by peer"}]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();

    let ensured = client.ensure_pr(&new_pr("land/batch-1")).unwrap();
    assert_eq!(ensured.pr.number, 1);
    assert!(!ensured.created, "found, not created by this call's answer");
    let again = client.ensure_pr(&new_pr("land/batch-1")).unwrap();
    assert_eq!(again.pr.number, 1);
    assert_eq!(gh.prs().len(), 1, "no duplicate PR");
}

#[test]
fn pr_before_push_fails_with_ghs_message() {
    let (repo, _origin, gh) = setup();
    repo.branch("agent/x", &[("x.txt", "x\n")]);
    let err = gh.client(&repo).ensure_pr(&new_pr("agent/x")).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("Head ref must be a branch"), "{text}");
    assert_eq!(text.lines().count(), 1);
    assert!(gh.prs().is_empty());
}

#[test]
fn generated_body_and_labels_arrive_unchanged() {
    let (repo, _origin, gh) = setup();
    let subject = "Fix `x` | y @octocat \"quoted\" $(rm -rf) 'single'";
    let sha = repo.commit_file(repo.path(), "z.txt", "z\n", subject);
    repo.git(&["branch", "agent/z"]);
    repo.git(&["reset", "--quiet", "--hard", "HEAD~1"]);
    record_batch(&repo, "9", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-9").unwrap();

    let text = body::batch_pr(&BatchPr {
        batch_id: "9".to_string(),
        head_branch: "land/batch-9".to_string(),
        target_branch: "develop".to_string(),
        trigger: Trigger::Manual,
        branches: vec![BatchBranch {
            name: "agent/z".to_string(),
            head: sha.clone(),
            commits: vec![CommitLine {
                sha: sha.clone(),
                subject: subject.to_string(),
            }],
            verdict: git_land::engine::Verdict::Green,
        }],
        jobs: vec![JobLine {
            name: "check".to_string(),
            verdict: git_land::engine::Verdict::Green,
            reason: None,
            skipped: false,
        }],
        not_verified: vec![],
        dropped: vec![],
    });
    client
        .ensure_label("land:unverified-locally", "ededed", "Skipped the batch")
        .unwrap();
    client
        .ensure_label("land:unverified-locally", "ededed", "Skipped the batch")
        .unwrap();
    let pr = client
        .create_pr(&NewPr {
            head: "land/batch-9".to_string(),
            base: "develop".to_string(),
            title: text.title.clone(),
            body: text.body.clone(),
            labels: vec!["land:unverified-locally".to_string()],
        })
        .unwrap();
    client
        .add_label(pr.number, "land:unverified-locally")
        .unwrap();

    let stored = &gh.prs()[0];
    assert_eq!(stored["title"], "land batch 9: 1 branch, 1 commit");
    assert_eq!(stored["body"], text.body.as_str());
    assert!(text
        .body
        .contains("`` Fix `x` | y @octocat \"quoted\" $(rm -rf) 'single' ``"));
    assert_eq!(stored["labels"], json!(["land:unverified-locally"]));

    // An unknown label is gh's error, in one line.
    let err = client.add_label(pr.number, "nope").unwrap_err().to_string();
    assert!(err.starts_with("`gh pr edit` failed (exit 1)"), "{err}");
}

#[test]
fn checks_roll_up_across_polls_and_are_stored_per_job() {
    let (repo, origin, gh) = setup();
    gh.script(json!({
        "remote": origin,
        "rules": [{"head": "land/batch-*", "checks": [
            [],
            {"test": "QUEUED"},
            {"test": "IN_PROGRESS", "lint": "SUCCESS"},
            [{"name": "test", "state": "SUCCESS", "seconds": 240},
             {"name": "lint", "state": "SUCCESS", "seconds": 30},
             {"name": "mac", "state": "SKIPPED", "seconds": 0}]
        ]}]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let handoff = record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();
    let pr = client.ensure_pr(&new_pr("land/batch-1")).unwrap().pr;
    let conn = context(&repo).open_db().unwrap();
    handoff::set_pr(&conn, handoff.id, pr.number, &pr.url, BASE_TIME).unwrap();

    // Poll 1: GitHub has not reported anything. Pending, never green.
    let none = client.checks(pr.number).unwrap();
    assert!(none.runs.is_empty());
    assert_eq!(none.rollup(), Rollup::Pending);
    assert!(!none.is_complete());

    let queued = client.checks(pr.number).unwrap();
    assert_eq!(queued.rollup(), Rollup::Pending);
    assert_eq!(queued.runs[0].status, CheckStatus::Pending);
    assert_eq!(queued.runs[0].state, "QUEUED");

    let partial = client.checks(pr.number).unwrap();
    assert_eq!(partial.rollup(), Rollup::Pending);
    handoff::record_checks(&conn, handoff.id, &partial.runs, BASE_TIME + 1).unwrap();

    let done = client.checks(pr.number).unwrap();
    assert_eq!(done.rollup(), Rollup::Success);
    assert!(done.is_complete());
    let expect = |names: [&str; 2]| names.map(ExpectedCheck::new);
    assert_eq!(
        done.rollup_expecting(&expect(["test", "lint"])),
        Rollup::Success
    );
    assert_eq!(
        done.rollup_expecting(&expect(["test", "deploy"])),
        Rollup::Pending
    );
    let test = done.runs.iter().find(|run| run.name == "test").unwrap();
    assert_eq!(test.workflow, "ci");
    assert_eq!(test.event, "pull_request");
    assert!(test.link.as_deref().unwrap().starts_with("https://"));
    handoff::record_checks(&conn, handoff.id, &done.runs, BASE_TIME + 2).unwrap();

    let stored = handoff::checks_for_batch(&conn, "1").unwrap();
    let by_name: Vec<(&str, CheckStatus, Option<i64>)> = stored
        .iter()
        .map(|check| {
            (
                check.job_name.as_str(),
                check.result,
                check.duration_seconds,
            )
        })
        .collect();
    assert_eq!(
        by_name,
        [
            ("lint", CheckStatus::Success, Some(30)),
            ("mac", CheckStatus::Skipped, Some(0)),
            ("test", CheckStatus::Success, Some(240)),
        ]
    );
    assert_eq!(
        handoff::average_run_seconds(&conn, None).unwrap(),
        Some(270.0)
    );
}

#[test]
fn a_failed_check_is_a_failure_with_the_job_named() {
    let (repo, origin, gh) = setup();
    gh.script(json!({
        "remote": origin,
        "checks": [
            {"test": "FAILURE", "lint": "IN_PROGRESS"},
            {"test": "FAILURE", "lint": "SUCCESS", "e2e": "CANCELLED", "old": "TIMED_OUT"}
        ]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();
    let pr = client.ensure_pr(&new_pr("land/batch-1")).unwrap().pr;

    let early = client.checks(pr.number).unwrap();
    assert_eq!(
        early.rollup(),
        Rollup::Failure,
        "known as soon as one job fails"
    );
    assert!(!early.is_complete());

    let done = client.checks(pr.number).unwrap();
    assert_eq!(done.rollup(), Rollup::Failure);
    assert!(done.is_complete());
    let mut failed: Vec<(&str, CheckStatus)> = done
        .failed()
        .iter()
        .map(|run| (run.name.as_str(), run.status))
        .collect();
    failed.sort_by_key(|(name, _)| *name);
    assert_eq!(
        failed,
        [
            ("e2e", CheckStatus::Cancelled),
            ("old", CheckStatus::Failure),
            ("test", CheckStatus::Failure)
        ]
    );
}

#[test]
fn merge_makes_a_merge_commit_on_the_remote_target() {
    let (repo, origin, gh) = setup();
    let develop_before = repo.sha("develop");
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    let handoff = record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();
    let pr = client.ensure_pr(&new_pr("land/batch-1")).unwrap().pr;

    // Not if the head is not what was handed off.
    let wrong = client.merge(
        pr.number,
        &MergeOptions {
            match_head: Some(develop_before.clone()),
            ..MergeOptions::default()
        },
    );
    assert!(wrong
        .unwrap_err()
        .to_string()
        .contains("Head branch was modified"));
    assert_eq!(client.pr(pr.number).unwrap().state, PrState::Open);

    let outcome = client
        .merge(
            pr.number,
            &MergeOptions {
                match_head: Some(sha.clone()),
                delete_branch: true,
                auto: false,
            },
        )
        .unwrap();
    let MergeOutcome::Merged(merged) = outcome else {
        panic!("expected a merge, got {outcome:?}");
    };
    assert_eq!(merged.state, PrState::Merged);
    let landed = remote_sha(&repo, &origin, "refs/heads/develop").unwrap();
    assert_eq!(merged.merge_commit.as_deref(), Some(landed.as_str()));
    assert_eq!(
        repo.git_in(&origin, &["rev-list", "--parents", "-n", "1", "develop"]),
        format!("{landed} {develop_before} {sha}"),
        "a merge commit with the old target and the batch as parents"
    );
    assert!(
        remote_sha(&repo, &origin, "refs/heads/land/batch-1").is_none(),
        "the batch branch was deleted on the remote"
    );
    // Source branches are left alone.
    assert_eq!(repo.sha("agent/x"), sha);

    // After a restart the merged PR is still found by its head.
    assert!(client
        .find_open_pr("land/batch-1", "develop")
        .unwrap()
        .is_none());
    let all = client.find_prs("land/batch-1", PrFilter::All).unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, PrState::Merged);

    // And the gate is closed for it once the status says so.
    let conn = context(&repo).open_db().unwrap();
    handoff::set_status(&conn, handoff.id, HandoffStatus::Merged, BASE_TIME).unwrap();
    let err = client.push(&sha, "land/batch-1").unwrap_err().to_string();
    assert!(err.contains("the handoff of this commit is over"), "{err}");
    assert!(remote_sha(&repo, &origin, "refs/heads/land/batch-1").is_none());
}

#[test]
fn auto_merge_is_requested_and_happens_when_github_is_green() {
    let (repo, origin, gh) = setup();
    gh.script(json!({
        "remote": origin,
        "rules": [{"head": "land/batch-*", "merge": {"require_green": true},
                   "checks": [{"ci": "IN_PROGRESS"}, {"ci": "SUCCESS"}]}]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();
    let pr = client.ensure_pr(&new_pr("land/batch-1")).unwrap().pr;

    // Without --auto GitHub refuses while checks are not green.
    let refused = client
        .merge(pr.number, &MergeOptions::default())
        .unwrap_err();
    assert!(
        refused.to_string().contains("base branch policy"),
        "{refused}"
    );

    let auto = MergeOptions {
        auto: true,
        ..MergeOptions::default()
    };
    let outcome = client.merge(pr.number, &auto).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::AutoMergeEnabled(_)),
        "{outcome:?}"
    );
    assert!(gh
        .calls()
        .iter()
        .any(|argv| argv == &["pr", "merge", "1", "--merge", "--auto"]));

    assert_eq!(client.checks(pr.number).unwrap().rollup(), Rollup::Pending);
    assert_eq!(client.pr(pr.number).unwrap().state, PrState::Open);
    assert_eq!(client.checks(pr.number).unwrap().rollup(), Rollup::Success);
    let merged = client.pr(pr.number).unwrap();
    assert_eq!(merged.state, PrState::Merged);
    assert_eq!(
        merged.merge_commit,
        remote_sha(&repo, &origin, "refs/heads/develop")
    );
}

#[test]
fn closing_a_pr_and_reading_its_state() {
    let (repo, origin, gh) = setup();
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_regular(&repo, "agent/x", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "agent/x").unwrap();
    let pr = client.ensure_pr(&new_pr("agent/x")).unwrap().pr;
    client
        .close_pr(pr.number, Some("split into regular PRs"), true)
        .unwrap();
    assert_eq!(client.pr(pr.number).unwrap().state, PrState::Closed);
    assert!(remote_sha(&repo, &origin, "refs/heads/agent/x").is_none());
    assert!(client.find_open_pr("agent/x", "develop").unwrap().is_none());
    assert!(client.pr(99).is_err());
}

#[test]
fn auth_problems_and_a_missing_gh_are_clear_errors() {
    let (repo, _origin, gh) = setup();
    let client = gh.client(&repo);
    let status = client.auth_status().unwrap();
    assert!(status.authenticated);
    assert!(
        status
            .detail
            .contains("Logged in to github.com account land-bot"),
        "{}",
        status.detail
    );
    assert!(client.has_token().unwrap());
    assert!(client.version().unwrap().starts_with("gh version"));

    gh.script(json!({"auth": {"ok": false}}));
    let status = client.auth_status().unwrap();
    assert!(!status.authenticated);
    assert!(status.detail.contains("not logged"), "{}", status.detail);
    assert!(!client.has_token().unwrap());
    let err = client.ensure_pr(&new_pr("agent/x")).unwrap_err();
    assert!(matches!(err, GhError::NotAuthenticated(_)), "{err:?}");
    assert!(err.to_string().contains("gh auth login"), "{err}");
    assert_eq!(err.to_string().lines().count(), 1);

    // No gh at all.
    repo.write_config("[handoff]\ngh_binary = \"/no/such dir/gh\"\n");
    let missing = gh.client(&repo);
    let err = missing.version().unwrap_err();
    assert!(matches!(err, GhError::NotFound(_)), "{err:?}");
    assert!(err.to_string().contains("/no/such dir/gh"), "{err}");
    let err: git_land::Error = missing.checks(1).unwrap_err().into();
    assert_eq!(err.to_string().lines().count(), 1);
}

#[test]
fn transient_gh_failures_surface_ghs_stderr() {
    let (repo, origin, gh) = setup();
    gh.script(json!({
        "remote": origin,
        "fail": [{"command": "pr checks", "times": 1,
                  "stderr": "HTTP 502: Bad Gateway (https://api.github.com/graphql)\nretry later"}]
    }));
    let sha = repo.branch("agent/x", &[("x.txt", "x\n")]);
    record_batch(&repo, "1", &sha);
    let client = gh.client(&repo);
    client.push(&sha, "land/batch-1").unwrap();
    let pr = client.ensure_pr(&new_pr("land/batch-1")).unwrap().pr;
    let err = client.checks(pr.number).unwrap_err().to_string();
    assert_eq!(
        err,
        "`gh pr checks` failed (exit 1): HTTP 502: Bad Gateway (https://api.github.com/graphql)"
    );
    // The next poll works again: no checks yet.
    assert_eq!(client.checks(pr.number).unwrap().rollup(), Rollup::Pending);
}
