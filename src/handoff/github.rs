//! The GitHub side of a handoff: `git push` of exactly one commit to
//! exactly one branch, and everything else through the `gh` CLI
//! (`handoff.gh_binary`).
//!
//! Rules this client keeps:
//!
//! - It pushes one explicit refspec `<sha>:refs/heads/<branch>` to
//!   `target.remote`, never forced, never to the target branch itself, and
//!   nothing rides along (no tags, no submodules).
//! - The push is an ordinary `git push`, so it passes through the pre-push
//!   gate like any other. Record the handoff first
//!   ([`crate::handoff::record_handoff`]).
//! - Every operation can be repeated after a crash: a branch that is
//!   already on the remote is not pushed again, and [`GitHub::ensure_pr`]
//!   never opens a second PR for the same head.
//! - `gh` failures are errors with gh's own first line of stderr.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::context::Context;
use crate::error::{one_line, Error};
use crate::git::{Git, GitError};

use super::records::is_full_sha;

/// What went wrong talking to GitHub. Every variant renders as one line.
#[derive(Debug, thiserror::Error)]
pub enum GhError {
    #[error("`{0}` was not found; install the GitHub CLI or set handoff.gh_binary")]
    NotFound(String),

    #[error("cannot run `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },

    /// gh needs `gh auth login` (its exit code 4).
    #[error("gh is not authenticated: {0}")]
    NotAuthenticated(String),

    /// gh ran and failed. `stderr` holds the full text.
    #[error("`gh {command}` failed ({}){}", exit_text(*.code), detail(.stderr))]
    Failed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("unexpected output from `gh {command}`: {detail}")]
    Parse { command: String, detail: String },

    /// The push was refused before or by git.
    #[error("push of {branch} to {remote} failed: {reason}")]
    Push {
        remote: String,
        branch: String,
        reason: String,
    },

    #[error(transparent)]
    Git(#[from] GitError),
}

impl From<GhError> for Error {
    fn from(err: GhError) -> Error {
        match err {
            GhError::Git(git) => Error::Git(git),
            other => Error::Other(other.to_string()),
        }
    }
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit {code}"),
        None => "killed by a signal".to_string(),
    }
}

fn detail(stderr: &str) -> String {
    let line = one_line(stderr);
    if line.is_empty() {
        String::new()
    } else {
        format!(": {line}")
    }
}

pub type GhResult<T> = std::result::Result<T, GhError>;

/// State of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrState {
    Open,
    Merged,
    /// Closed without a merge.
    Closed,
}

/// A pull request as GitHub reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub state: PrState,
    pub title: String,
    /// Head branch name.
    pub head: String,
    /// Commit the head branch is at, when GitHub said.
    pub head_sha: Option<String>,
    /// Base branch name.
    pub base: String,
    /// The merge commit, once merged.
    pub merge_commit: Option<String>,
}

/// A pull request to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPr {
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    /// Labels to put on the PR. They must exist; see
    /// [`GitHub::ensure_label`].
    pub labels: Vec<String>,
}

/// The answer of [`GitHub::ensure_pr`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredPr {
    pub pr: PullRequest,
    /// False when an open PR for the head already existed.
    pub created: bool,
}

/// Which PRs [`GitHub::find_prs`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrFilter {
    Open,
    /// Open, merged and closed.
    All,
}

/// The result of one check (one job) on GitHub, reduced to what the tool
/// acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckStatus {
    /// Not finished: queued, running, waiting, or a state this tool does
    /// not know (never counted as green).
    Pending,
    Success,
    /// Failed, errored, timed out or needs action.
    Failure,
    /// Skipped or neutral: GitHub did not run it and does not hold it
    /// against the PR.
    Skipped,
    Cancelled,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pending => "pending",
            CheckStatus::Success => "success",
            CheckStatus::Failure => "failure",
            CheckStatus::Skipped => "skipped",
            CheckStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<CheckStatus> {
        [
            CheckStatus::Pending,
            CheckStatus::Success,
            CheckStatus::Failure,
            CheckStatus::Skipped,
            CheckStatus::Cancelled,
        ]
        .into_iter()
        .find(|status| status.as_str() == text)
    }

    /// From gh's `bucket` (`pass`, `fail`, `pending`, `skipping`,
    /// `cancel`), falling back to the raw `state` for a gh that has no
    /// bucket. Anything unrecognised is pending.
    pub fn from_gh(bucket: &str, state: &str) -> CheckStatus {
        match bucket {
            "pass" => return CheckStatus::Success,
            "fail" => return CheckStatus::Failure,
            "pending" => return CheckStatus::Pending,
            "skipping" => return CheckStatus::Skipped,
            "cancel" => return CheckStatus::Cancelled,
            _ => {}
        }
        match state.to_ascii_uppercase().as_str() {
            "SUCCESS" => CheckStatus::Success,
            "SKIPPED" | "NEUTRAL" => CheckStatus::Skipped,
            "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => {
                CheckStatus::Failure
            }
            "CANCELLED" => CheckStatus::Cancelled,
            _ => CheckStatus::Pending,
        }
    }

    /// True once the check will not change any more.
    pub fn is_final(self) -> bool {
        self != CheckStatus::Pending
    }
}

impl std::fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One check of a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    /// The check's name: the job's display name on GitHub.
    pub name: String,
    /// Workflow name; empty when GitHub did not say.
    pub workflow: String,
    /// Event that started the run (`pull_request`, `push`); may be empty.
    pub event: String,
    pub status: CheckStatus,
    /// GitHub's own state word, e.g. `IN_PROGRESS`, `TIMED_OUT`.
    pub state: String,
    pub link: Option<String>,
    /// RFC 3339; gh prints year 1 for "not yet".
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

/// All checks of a PR in one answer for the whole PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rollup {
    /// Not decided yet. Also the answer while GitHub reports no checks at
    /// all: "nothing reported" is never green.
    Pending,
    /// Every check finished, none failed or was cancelled, and at least
    /// one really ran and succeeded.
    Success,
    /// At least one check failed or was cancelled. Reported as soon as
    /// that is known, even while others still run; see
    /// [`Checks::is_complete`].
    Failure,
    /// Every check finished and all of them were skipped: GitHub ran
    /// nothing. Not green, because nothing was judged.
    NothingRan,
}

/// The checks of a PR at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Checks {
    pub runs: Vec<CheckRun>,
}

impl Checks {
    /// The answer for the whole PR; see [`Rollup`]. In order:
    ///
    /// 1. no checks reported → `Pending`
    /// 2. any failure or cancellation → `Failure`
    /// 3. any check still pending → `Pending`
    /// 4. at least one success → `Success`
    /// 5. otherwise (all skipped) → `NothingRan`
    pub fn rollup(&self) -> Rollup {
        self.rollup_expecting::<&str>(&[])
    }

    /// Like [`Checks::rollup`], but a check named in `expected` that
    /// GitHub has not reported yet keeps the answer at `Pending` (between
    /// rules 3 and 4). Use it with the job names of the local run to close
    /// the window in which one workflow has finished and another has not
    /// registered its checks yet.
    pub fn rollup_expecting<S: AsRef<str>>(&self, expected: &[S]) -> Rollup {
        if self.runs.is_empty() {
            return Rollup::Pending;
        }
        let has = |wanted: CheckStatus| self.runs.iter().any(|run| run.status == wanted);
        if has(CheckStatus::Failure) || has(CheckStatus::Cancelled) {
            return Rollup::Failure;
        }
        if has(CheckStatus::Pending) {
            return Rollup::Pending;
        }
        if !self.missing(expected).is_empty() {
            return Rollup::Pending;
        }
        if has(CheckStatus::Success) {
            Rollup::Success
        } else {
            Rollup::NothingRan
        }
    }

    /// The names in `expected` that no reported check stands for (see
    /// [`check_stands_for`]).
    pub fn missing<S: AsRef<str>>(&self, expected: &[S]) -> Vec<String> {
        expected
            .iter()
            .map(|name| name.as_ref())
            .filter(|name| {
                !self
                    .runs
                    .iter()
                    .any(|run| check_stands_for(&run.name, name))
            })
            .map(str::to_string)
            .collect()
    }

    /// True when at least one check is reported and none is pending, so
    /// the per-job results are final and worth storing for drift detection.
    pub fn is_complete(&self) -> bool {
        !self.runs.is_empty() && self.runs.iter().all(|run| run.status.is_final())
    }

    /// The checks that failed or were cancelled.
    pub fn failed(&self) -> Vec<&CheckRun> {
        self.runs
            .iter()
            .filter(|run| matches!(run.status, CheckStatus::Failure | CheckStatus::Cancelled))
            .collect()
    }
}

/// Does the check GitHub reports as `reported` stand for the job named
/// `job`? True for the name itself, for a matrix leg of it (`job (...)`),
/// for a job of the workflow it calls (`job / ...`), and for each of those
/// with the workflow in front (`<workflow> / job`).
pub fn check_stands_for(reported: &str, job: &str) -> bool {
    let direct = |text: &str| {
        text == job
            || text
                .strip_prefix(job)
                .is_some_and(|rest| rest.starts_with(" (") || rest.starts_with(" / "))
    };
    direct(reported)
        || reported
            .match_indices(" / ")
            .any(|(at, sep)| direct(&reported[at + sep.len()..]))
}

/// What [`GitHub::push`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    /// The commit the remote branch is at now.
    pub sha: String,
    /// True when the remote branch was already at that commit and nothing
    /// was sent.
    pub already_there: bool,
}

/// How to merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOptions {
    /// Ask GitHub to merge once its requirements are met
    /// (`handoff.auto_merge`). Needs branch protection on the base branch.
    pub auto: bool,
    /// Delete the head branch on GitHub afterwards.
    pub delete_branch: bool,
    /// Merge only if the PR's head is still this commit.
    pub match_head: Option<String>,
}

/// What [`GitHub::merge`] achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The PR is merged.
    Merged(PullRequest),
    /// GitHub accepted the request and will merge later (auto-merge);
    /// keep polling [`GitHub::pr`].
    AutoMergeEnabled(PullRequest),
}

/// Answer of [`GitHub::auth_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatus {
    pub authenticated: bool,
    /// One line from gh: the account, or why not.
    pub detail: String,
}

const PR_FIELDS: &str =
    "number,url,state,title,headRefName,headRefOid,baseRefName,mergeCommit,mergedAt";
const CHECK_FIELDS: &str = "name,state,bucket,workflow,event,link,startedAt,completedAt";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    number: u64,
    url: String,
    state: String,
    #[serde(default)]
    title: String,
    head_ref_name: String,
    #[serde(default)]
    head_ref_oid: Option<String>,
    base_ref_name: String,
    #[serde(default)]
    merge_commit: Option<RawOid>,
}

#[derive(Deserialize)]
struct RawOid {
    #[serde(default)]
    oid: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCheck {
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    workflow: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
}

impl RawPr {
    fn into_pr(self, command: &str) -> GhResult<PullRequest> {
        let state = match self.state.to_ascii_uppercase().as_str() {
            "OPEN" => PrState::Open,
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            other => {
                return Err(GhError::Parse {
                    command: command.to_string(),
                    detail: format!("unknown pull request state `{other}`"),
                })
            }
        };
        Ok(PullRequest {
            number: self.number,
            url: self.url,
            state,
            title: self.title,
            head: self.head_ref_name,
            head_sha: self.head_ref_oid.filter(|sha| !sha.is_empty()),
            base: self.base_ref_name,
            merge_commit: self
                .merge_commit
                .and_then(|commit| commit.oid)
                .filter(|sha| !sha.is_empty()),
        })
    }
}

struct GhOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// One line saying why `git push` failed: what the pre-push gate or git
/// wrote, without git's boilerplate and hints.
fn push_failure(stdout: &str, stderr: &str) -> String {
    let mut parts: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("To ")
                && !line.starts_with("hint:")
                && !line.starts_with("Branches reach GitHub")
        })
        .collect();
    // With --porcelain the per-ref verdict (`! <refspec> [rejected] ...`)
    // is on stdout.
    parts.extend(
        stdout
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with('!')),
    );
    let text = parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        "git push failed without a message".to_string()
    } else {
        text
    }
}

/// The client. Cheap to build; holds no connection.
#[derive(Debug, Clone)]
pub struct GitHub {
    gh: PathBuf,
    git: Git,
    remote: String,
    target_branch: String,
    env: Vec<(OsString, OsString)>,
}

impl GitHub {
    /// A client for the repository of `ctx`: `handoff.gh_binary`, run in
    /// the worktree root, pushing to `target.remote`.
    pub fn new(ctx: &Context) -> GitHub {
        GitHub {
            gh: ctx.gh_binary(),
            git: ctx.git(),
            remote: ctx.config.target.remote.clone(),
            target_branch: ctx.config.target.branch.clone(),
            env: Vec::new(),
        }
    }

    /// Add an environment variable for every `gh` and `git` process of
    /// this client (tests: `GH_STANDIN_DIR`, an isolated git config).
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        let (key, value) = (key.into(), value.into());
        self.git = self.git.env(key.clone(), value.clone());
        self.env.push((key, value));
        self
    }

    /// The remote this client pushes to.
    pub fn remote(&self) -> &str {
        &self.remote
    }

    // ---- gh plumbing -----------------------------------------------------

    fn run_gh(&self, args: &[&str], stdin: Option<&str>) -> GhResult<GhOutput> {
        let program = self.gh.display().to_string();
        let mut command = Command::new(&self.gh);
        command
            .args(args)
            .current_dir(self.git.cwd())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // gh runs git itself; do not let a hook's GIT_DIR point it elsewhere.
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ] {
            command.env_remove(name);
        }
        // Never prompt, never colour, never phone home for update notices.
        command.env("GH_PROMPT_DISABLED", "1");
        command.env("GH_NO_UPDATE_NOTIFIER", "1");
        command.env("NO_COLOR", "1");
        command.env("CLICOLOR", "0");
        for (key, value) in &self.env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound && self.git.cwd().is_dir() {
                GhError::NotFound(program.clone())
            } else {
                GhError::Spawn {
                    program: program.clone(),
                    source,
                }
            }
        })?;
        // Feed stdin from a thread, so a large body cannot deadlock with a
        // child that writes before it reads.
        let writer = child.stdin.take().zip(stdin).map(|(mut pipe, text)| {
            let text = text.to_string();
            std::thread::spawn(move || {
                let _ = pipe.write_all(text.as_bytes());
            })
        });
        let output = child
            .wait_with_output()
            .map_err(|source| GhError::Spawn { program, source })?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(GhOutput {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Turn a non-zero exit into an error. `command` is the two words of
    /// the gh command, without arguments (they may hold a whole PR body).
    fn failure(command: &str, output: GhOutput) -> GhError {
        if output.code == Some(4) {
            return GhError::NotAuthenticated(one_line(&output.stderr));
        }
        GhError::Failed {
            command: command.to_string(),
            code: output.code,
            stderr: if output.stderr.trim().is_empty() {
                output.stdout
            } else {
                output.stderr
            },
        }
    }

    fn gh(&self, command: &str, args: &[&str], stdin: Option<&str>) -> GhResult<String> {
        let output = self.run_gh(args, stdin)?;
        if output.code == Some(0) {
            Ok(output.stdout)
        } else {
            Err(Self::failure(command, output))
        }
    }

    fn parse<T: serde::de::DeserializeOwned>(command: &str, text: &str) -> GhResult<T> {
        serde_json::from_str(text).map_err(|err| GhError::Parse {
            command: command.to_string(),
            detail: one_line(&err.to_string()),
        })
    }

    // ---- setup -----------------------------------------------------------

    /// First line of `gh --version`. No network.
    pub fn version(&self) -> GhResult<String> {
        Ok(one_line(&self.gh("--version", &["--version"], None)?))
    }

    /// `gh auth status`: is gh logged in, and as whom. Real gh asks
    /// GitHub, so this needs the network.
    pub fn auth_status(&self) -> GhResult<AuthStatus> {
        let output = self.run_gh(&["auth", "status"], None)?;
        let text = format!("{}\n{}", output.stdout, output.stderr);
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| line.contains("Logged in") || line.contains("not logged"))
            .map(str::to_string)
            .unwrap_or_else(|| one_line(&text));
        Ok(AuthStatus {
            authenticated: output.code == Some(0),
            detail: line.trim_start_matches(['✓', 'X', '-', ' ']).to_string(),
        })
    }

    /// `gh auth token`: is a token configured at all. Reads local
    /// configuration only, so it works offline; it does not prove the
    /// token is still valid. The token itself is discarded.
    pub fn has_token(&self) -> GhResult<bool> {
        let output = self.run_gh(&["auth", "token"], None)?;
        Ok(output.code == Some(0) && !output.stdout.trim().is_empty())
    }

    /// Make sure label `name` exists in the repository (created, or its
    /// colour and description updated). `color` is six hex digits.
    pub fn ensure_label(&self, name: &str, color: &str, description: &str) -> GhResult<()> {
        self.gh(
            "label create",
            &[
                "label",
                "create",
                name,
                "--color",
                color,
                "--description",
                description,
                "--force",
            ],
            None,
        )
        .map(|_| ())
    }

    // ---- push ------------------------------------------------------------

    fn push_error(&self, branch: &str, reason: impl Into<String>) -> GhError {
        GhError::Push {
            remote: self.remote.clone(),
            branch: branch.to_string(),
            reason: one_line(&reason.into()),
        }
    }

    /// The commit branch `branch` is at on the remote, `None` when the
    /// branch does not exist there. Asks the remote (`git ls-remote`).
    pub fn remote_branch_sha(&self, branch: &str) -> GhResult<Option<String>> {
        let full = format!("refs/heads/{branch}");
        let stdout = self
            .git
            .run(["ls-remote", "--", self.remote.as_str(), full.as_str()])?;
        Ok(stdout.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name == full).then(|| sha.to_string())
        }))
    }

    /// Push commit `source` (a full commit id, or anything that resolves
    /// to a commit, such as a local branch name) to branch `branch` on the
    /// target remote, as `<sha>:refs/heads/<branch>`.
    ///
    /// The revision is resolved once and pushed by id, so what arrives is
    /// the commit that was looked at even if the local branch moves in the
    /// meantime. Never forced: a remote branch that cannot fast-forward
    /// makes this fail. Pushing to the target branch itself is refused.
    /// Nothing is sent when the remote branch is already at the commit.
    ///
    /// The push runs the pre-push gate, so the handoff must be recorded
    /// with the same remote, branch and commit first.
    pub fn push(&self, source: &str, branch: &str) -> GhResult<PushOutcome> {
        if branch == self.target_branch {
            return Err(self.push_error(
                branch,
                "refusing to push to the target branch itself; changes reach it through a PR",
            ));
        }
        let full = format!("refs/heads/{branch}");
        let valid = !branch.is_empty()
            && !branch.starts_with('-')
            && !branch.starts_with("refs/")
            && self
                .git
                .run_unchecked(["check-ref-format", full.as_str()])?
                .success();
        if !valid {
            return Err(self.push_error(branch, "not a valid branch name"));
        }
        let sha = if is_full_sha(source) {
            source.to_ascii_lowercase()
        } else {
            self.git.rev_parse(&format!("{source}^{{commit}}"))?
        };
        if self.remote_branch_sha(branch)?.as_deref() == Some(sha.as_str()) {
            return Ok(PushOutcome {
                sha,
                already_there: true,
            });
        }
        let refspec = format!("{sha}:{full}");
        let output = self.git.run_unchecked([
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            self.remote.as_str(),
            refspec.as_str(),
        ])?;
        if !output.success() {
            return Err(self.push_error(branch, push_failure(&output.stdout, &output.stderr)));
        }
        // Trust the remote, not the exit code.
        match self.remote_branch_sha(branch)? {
            Some(there) if there == sha => Ok(PushOutcome {
                sha,
                already_there: false,
            }),
            other => Err(self.push_error(
                branch,
                format!(
                    "git reported success but the remote branch is at {}",
                    other.as_deref().unwrap_or("nothing")
                ),
            )),
        }
    }

    /// Replace what the remote branch `branch` holds with the commit
    /// `sha`, for a branch that was rewritten (rebased, amended) after this
    /// tool pushed it: `git push --force-with-lease=<branch>:<expected>`.
    /// The remote refuses unless the branch is still at `expected`, the
    /// commit the caller knows it pushed there, so nobody else's work is
    /// overwritten. Never for the target branch. The push runs the
    /// pre-push gate like any other.
    pub fn push_replacing(&self, sha: &str, branch: &str, expected: &str) -> GhResult<()> {
        if branch == self.target_branch {
            return Err(self.push_error(
                branch,
                "refusing to push to the target branch itself; changes reach it through a PR",
            ));
        }
        if !is_full_sha(sha) || !is_full_sha(expected) {
            return Err(self.push_error(branch, "a replacing push needs full commit ids"));
        }
        let full = format!("refs/heads/{branch}");
        let lease = format!("--force-with-lease={full}:{expected}");
        let refspec = format!("{sha}:{full}");
        let output = self.git.run_unchecked([
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--recurse-submodules=no",
            lease.as_str(),
            "--",
            self.remote.as_str(),
            refspec.as_str(),
        ])?;
        if !output.success() {
            return Err(self.push_error(branch, push_failure(&output.stdout, &output.stderr)));
        }
        match self.remote_branch_sha(branch)? {
            Some(there) if there == sha => Ok(()),
            other => Err(self.push_error(
                branch,
                format!(
                    "git reported success but the remote branch is at {}",
                    other.as_deref().unwrap_or("nothing")
                ),
            )),
        }
    }

    // ---- pull requests ---------------------------------------------------

    /// PRs whose head branch is `head`, newest first.
    pub fn find_prs(&self, head: &str, filter: PrFilter) -> GhResult<Vec<PullRequest>> {
        let state = match filter {
            PrFilter::Open => "open",
            PrFilter::All => "all",
        };
        let stdout = self.gh(
            "pr list",
            &[
                "pr", "list", "--head", head, "--state", state, "--json", PR_FIELDS, "--limit",
                "100",
            ],
            None,
        )?;
        let raw: Vec<RawPr> = Self::parse("pr list", &stdout)?;
        let mut prs = Vec::new();
        for pr in raw {
            let pr = pr.into_pr("pr list")?;
            // gh filters by branch name; make sure of the exact name.
            if pr.head == head {
                prs.push(pr);
            }
        }
        Ok(prs)
    }

    /// The open PR from `head` into `base`, if there is one.
    pub fn find_open_pr(&self, head: &str, base: &str) -> GhResult<Option<PullRequest>> {
        Ok(self
            .find_prs(head, PrFilter::Open)?
            .into_iter()
            .find(|pr| pr.base == base))
    }

    /// Open a PR. Fails when one is already open for the head; use
    /// [`GitHub::ensure_pr`] unless that is what you want to know. The
    /// head branch must be on the remote.
    pub fn create_pr(&self, new: &NewPr) -> GhResult<PullRequest> {
        let mut args = vec![
            "pr",
            "create",
            "--base",
            new.base.as_str(),
            "--head",
            new.head.as_str(),
            "--title",
            new.title.as_str(),
            "--body-file",
            "-",
        ];
        for label in &new.labels {
            args.extend(["--label", label.as_str()]);
        }
        let stdout = self.gh("pr create", &args, Some(&new.body))?;
        let url = stdout
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| line.contains("/pull/"));
        let number = url.and_then(|url| {
            url.rsplit("/pull/")
                .next()?
                .trim_end_matches('/')
                .parse::<u64>()
                .ok()
        });
        match (url, number) {
            (Some(url), Some(number)) => Ok(PullRequest {
                number,
                url: url.to_string(),
                state: PrState::Open,
                title: new.title.clone(),
                head: new.head.clone(),
                head_sha: None,
                base: new.base.clone(),
                merge_commit: None,
            }),
            // Created, but gh did not print a URL we understand: look it up.
            _ => self
                .find_open_pr(&new.head, &new.base)?
                .ok_or_else(|| GhError::Parse {
                    command: "pr create".to_string(),
                    detail: format!("no pull request URL in {:?}", one_line(&stdout)),
                }),
        }
    }

    /// The open PR from `new.head` into `new.base`: the existing one, or a
    /// new one. Safe to call again after a crash at any point, and when
    /// gh failed although GitHub did create the PR; there is never a
    /// second PR for the same head.
    pub fn ensure_pr(&self, new: &NewPr) -> GhResult<EnsuredPr> {
        if let Some(pr) = self.find_open_pr(&new.head, &new.base)? {
            return Ok(EnsuredPr { pr, created: false });
        }
        match self.create_pr(new) {
            Ok(pr) => Ok(EnsuredPr { pr, created: true }),
            Err(err @ GhError::Failed { .. }) => {
                // Lost a race, or the answer got lost on the way back.
                match self.find_open_pr(&new.head, &new.base) {
                    Ok(Some(pr)) => Ok(EnsuredPr { pr, created: false }),
                    _ => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// The PR with this number: state, head, merge commit.
    pub fn pr(&self, number: u64) -> GhResult<PullRequest> {
        let number = number.to_string();
        let stdout = self.gh(
            "pr view",
            &["pr", "view", number.as_str(), "--json", PR_FIELDS],
            None,
        )?;
        Self::parse::<RawPr>("pr view", &stdout)?.into_pr("pr view")
    }

    /// The checks of a PR right now. No checks reported is an empty list,
    /// not an error. See [`Checks::rollup`] for the overall answer.
    pub fn checks(&self, number: u64) -> GhResult<Checks> {
        let number = number.to_string();
        let output = self.run_gh(
            &["pr", "checks", number.as_str(), "--json", CHECK_FIELDS],
            None,
        )?;
        // gh exits 8 while checks are pending and 1 when one failed, and
        // prints the list in both cases; the list decides, not the code.
        let text = output.stdout.trim();
        if text.starts_with('[') {
            let raw: Vec<RawCheck> = Self::parse("pr checks", text)?;
            return Ok(Checks {
                runs: raw
                    .into_iter()
                    .map(|check| CheckRun {
                        status: CheckStatus::from_gh(&check.bucket, &check.state),
                        name: check.name,
                        workflow: check.workflow,
                        event: check.event,
                        state: check.state,
                        link: check.link.filter(|link| !link.is_empty()),
                        started_at: check.started_at,
                        completed_at: check.completed_at,
                    })
                    .collect(),
            });
        }
        if output.stderr.contains("no checks reported") {
            return Ok(Checks::default());
        }
        if output.code == Some(0) && text.is_empty() {
            return Ok(Checks::default());
        }
        Err(Self::failure("pr checks", output))
    }

    /// Merge a PR with a merge commit (never squash or rebase, so each
    /// branch of a batch stays visible in the history).
    pub fn merge(&self, number: u64, options: &MergeOptions) -> GhResult<MergeOutcome> {
        let number_text = number.to_string();
        let mut args = vec!["pr", "merge", number_text.as_str(), "--merge"];
        if options.auto {
            args.push("--auto");
        }
        if options.delete_branch {
            args.push("--delete-branch");
        }
        if let Some(sha) = &options.match_head {
            args.extend(["--match-head-commit", sha.as_str()]);
        }
        self.gh("pr merge", &args, None)?;
        let pr = self.pr(number)?;
        match pr.state {
            PrState::Merged => Ok(MergeOutcome::Merged(pr)),
            PrState::Open if options.auto => Ok(MergeOutcome::AutoMergeEnabled(pr)),
            _ => Err(GhError::Parse {
                command: "pr merge".to_string(),
                detail: format!("gh reported success but pull request #{number} is not merged"),
            }),
        }
    }

    /// Put a label on a PR. The label must exist.
    pub fn add_label(&self, number: u64, label: &str) -> GhResult<()> {
        let number = number.to_string();
        self.gh(
            "pr edit",
            &["pr", "edit", number.as_str(), "--add-label", label],
            None,
        )
        .map(|_| ())
    }

    /// Close a PR without merging, optionally with a comment and deleting
    /// its head branch on GitHub.
    pub fn close_pr(
        &self,
        number: u64,
        comment: Option<&str>,
        delete_branch: bool,
    ) -> GhResult<()> {
        let number = number.to_string();
        let mut args = vec!["pr", "close", number.as_str()];
        if let Some(comment) = comment {
            args.extend(["--comment", comment]);
        }
        if delete_branch {
            args.push("--delete-branch");
        }
        self.gh("pr close", &args, None).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, status: CheckStatus) -> CheckRun {
        CheckRun {
            name: name.to_string(),
            workflow: "ci".to_string(),
            event: "pull_request".to_string(),
            status,
            state: String::new(),
            link: None,
            started_at: None,
            completed_at: None,
        }
    }

    fn checks(statuses: &[CheckStatus]) -> Checks {
        Checks {
            runs: statuses
                .iter()
                .enumerate()
                .map(|(i, status)| run(&format!("job{i}"), *status))
                .collect(),
        }
    }

    use CheckStatus::{Cancelled, Failure, Pending, Skipped, Success};

    #[test]
    fn no_checks_is_pending_never_green() {
        assert_eq!(checks(&[]).rollup(), Rollup::Pending);
        assert!(!checks(&[]).is_complete());
    }

    #[test]
    fn rollup_rules() {
        assert_eq!(checks(&[Success]).rollup(), Rollup::Success);
        assert_eq!(checks(&[Success, Skipped]).rollup(), Rollup::Success);
        assert_eq!(checks(&[Success, Pending]).rollup(), Rollup::Pending);
        assert_eq!(checks(&[Pending]).rollup(), Rollup::Pending);
        assert_eq!(checks(&[Success, Failure]).rollup(), Rollup::Failure);
        assert_eq!(checks(&[Success, Cancelled]).rollup(), Rollup::Failure);
        // A failure is known at once, but the list is not complete yet.
        let early = checks(&[Failure, Pending]);
        assert_eq!(early.rollup(), Rollup::Failure);
        assert!(!early.is_complete());
        assert_eq!(early.failed().len(), 1);
        assert_eq!(checks(&[Skipped, Skipped]).rollup(), Rollup::NothingRan);
        assert!(checks(&[Skipped]).is_complete());
    }

    #[test]
    fn rollup_is_only_green_when_everything_ran_and_none_failed() {
        let all = [Pending, Success, Failure, Skipped, Cancelled];
        for a in all {
            for b in all {
                for c in all {
                    let set = [a, b, c];
                    let green = checks(&set).rollup() == Rollup::Success;
                    let expected = set.contains(&Success)
                        && set.iter().all(|s| matches!(s, Success | Skipped));
                    assert_eq!(green, expected, "{set:?}");
                }
            }
        }
    }

    #[test]
    fn expected_checks_that_are_missing_keep_it_pending() {
        let seen = checks(&[Success, Success]);
        assert_eq!(seen.rollup_expecting(&["job0", "job1"]), Rollup::Success);
        assert_eq!(seen.rollup_expecting(&["job0", "deploy"]), Rollup::Pending);
        // A failure wins over a missing check.
        assert_eq!(
            checks(&[Failure]).rollup_expecting(&["deploy"]),
            Rollup::Failure
        );
    }

    #[test]
    fn gh_states_map_like_gh_buckets_them() {
        assert_eq!(CheckStatus::from_gh("pass", "SUCCESS"), Success);
        assert_eq!(CheckStatus::from_gh("fail", "TIMED_OUT"), Failure);
        assert_eq!(CheckStatus::from_gh("skipping", "NEUTRAL"), Skipped);
        assert_eq!(CheckStatus::from_gh("cancel", "CANCELLED"), Cancelled);
        assert_eq!(CheckStatus::from_gh("pending", "QUEUED"), Pending);
        // Older gh without a bucket.
        assert_eq!(CheckStatus::from_gh("", "success"), Success);
        assert_eq!(CheckStatus::from_gh("", "ERROR"), Failure);
        assert_eq!(CheckStatus::from_gh("", "IN_PROGRESS"), Pending);
        assert_eq!(CheckStatus::from_gh("", "SOMETHING_NEW"), Pending);
        assert_eq!(CheckStatus::from_gh("mystery", ""), Pending);
        for status in [Pending, Success, Failure, Skipped, Cancelled] {
            assert_eq!(CheckStatus::parse(status.as_str()), Some(status));
        }
    }

    #[test]
    fn errors_are_one_line_and_hide_arguments() {
        let err = GhError::Failed {
            command: "pr create".to_string(),
            code: Some(1),
            stderr: "\npull request create failed: boom\nsecond line\n".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "`gh pr create` failed (exit 1): pull request create failed: boom"
        );
        let err: Error = GhError::NotFound("gh".to_string()).into();
        assert_eq!(err.to_string().lines().count(), 1);
    }
}
