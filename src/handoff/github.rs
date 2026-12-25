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
//! - Every `gh` call about the repository names it (`--repo`, from the push
//!   URL of `target.remote`), and `GH_REPO` is not passed on. Left to
//!   itself `gh` prefers a remote called `upstream`, and a PR number means
//!   another PR there. Only when the URL names no repository on a host (a
//!   path on disk) is the choice left to `gh`.
//! - A PR from a fork is never taken for one of ours, whatever its head
//!   branch is called.
//! - `gh` failures are errors with gh's own first line of stderr.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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

impl GhError {
    /// True when GitHub answered and said no. A rate limit, a server
    /// error, a timeout or no network says nothing about what was asked,
    /// and neither does an error nobody here knows.
    pub fn is_refusal(&self) -> bool {
        match self {
            // "Reported success but is not merged": GitHub took the
            // request and did something else with it (a merge queue).
            GhError::Parse { .. } => true,
            GhError::Failed { stderr, .. } => {
                let text = stderr.to_lowercase();
                let passing = [
                    "rate limit",
                    "http 429",
                    "http 5",
                    "something went wrong",
                    "timeout",
                    "timed out",
                    "temporarily unavailable",
                    "error connecting to",
                    "connection re",
                    "no such host",
                    "network is unreachable",
                    "unexpected eof",
                ];
                let refused = ["graphql: ", "http 4", "not mergeable", "merge queue"];
                !passing.iter().any(|sign| text.contains(sign))
                    && refused.iter().any(|sign| text.contains(sign))
            }
            _ => false,
        }
    }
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
    /// True when the head branch is in another repository (a fork).
    pub cross_repository: bool,
    /// The merge commit, once merged.
    pub merge_commit: Option<String>,
    /// The PR's text, which holds the mark of who opened it.
    pub body: String,
    /// Login of the user who opened it, when GitHub said.
    pub author: Option<String>,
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
        self.rollup_expecting(&[])
    }

    /// Like [`Checks::rollup`], but a job in `expected` that has no check
    /// yet keeps the answer at `Pending` (between rules 3 and 4), and so
    /// does one whose checks were all skipped although the job was not
    /// skipped locally (after rule 5). Use it with the jobs of the local
    /// run: it closes the window in which one workflow has finished and
    /// another has not registered its checks yet, and a job nobody judged
    /// never counts as passed.
    pub fn rollup_expecting(&self, expected: &[ExpectedCheck]) -> Rollup {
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
        let reported = |job: &ExpectedCheck| self.runs.iter().any(|run| job.is_met_by(run));
        if !expected.iter().all(reported) {
            return Rollup::Pending;
        }
        if !has(CheckStatus::Success) {
            return Rollup::NothingRan;
        }
        if self.missing(expected).is_empty() {
            Rollup::Success
        } else {
            Rollup::Pending
        }
    }

    /// The jobs in `expected` that GitHub has not judged, as text: those
    /// no reported check stands for, and those that were only skipped
    /// (marked so) although they were not skipped locally. A job is called
    /// by its own name, or with its workflow when another expected job has
    /// the same name.
    pub fn missing(&self, expected: &[ExpectedCheck]) -> Vec<String> {
        let label = |job: &ExpectedCheck| {
            let shared = expected
                .iter()
                .filter(|other| other.job() == job.job())
                .count()
                > 1;
            if shared {
                job.name.clone()
            } else {
                job.job().to_string()
            }
        };
        expected
            .iter()
            .filter_map(|job| {
                let mut met = self.runs.iter().filter(|run| job.is_met_by(run)).peekable();
                if met.peek().is_none() {
                    Some(label(job))
                } else if !job.may_skip && met.all(|run| run.status == CheckStatus::Skipped) {
                    Some(format!("{} (skipped on GitHub)", label(job)))
                } else {
                    None
                }
            })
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

/// A job of the local run that GitHub must have judged before a PR counts
/// as green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedCheck {
    /// The job as the local run names it: `<workflow> / <job>`, or the job
    /// alone when the workflow is not known.
    pub name: String,
    /// Its own condition skipped it locally: a skip on GitHub is the
    /// expected answer, not a gap.
    pub may_skip: bool,
}

impl ExpectedCheck {
    pub fn new(name: impl Into<String>) -> ExpectedCheck {
        ExpectedCheck {
            name: name.into(),
            may_skip: false,
        }
    }

    /// The name GitHub gives the check: without the workflow, which
    /// `gh pr checks` reports as a separate field.
    pub fn job(&self) -> &str {
        self.name
            .split_once(" / ")
            .map_or(self.name.as_str(), |(_, job)| job)
    }

    /// Does `run` stand for this job? When GitHub names the workflow of
    /// the check and the local run knows its own, the two have to agree:
    /// two workflows may both have a job `test`. Without one of the names
    /// the job's name decides alone ([`check_stands_for`]).
    pub fn is_met_by(&self, run: &CheckRun) -> bool {
        let workflow = run.workflow.trim();
        if workflow.is_empty() || !self.name.contains(" / ") {
            return check_stands_for(&run.name, self.job());
        }
        // A workflow without `name:` is called by its file name locally
        // and by its path on GitHub.
        let file = workflow
            .rsplit_once('/')
            .map(|(_, file)| file)
            .filter(|file| file.ends_with(".yml") || file.ends_with(".yaml"));
        [Some(workflow), file].into_iter().flatten().any(|called| {
            // Cut at the reported name: a workflow's name may itself
            // contain " / ".
            self.name
                .get(..called.len())
                .filter(|start| start.eq_ignore_ascii_case(called))
                .and_then(|_| self.name[called.len()..].strip_prefix(" / "))
                .is_some_and(|job| check_stands_for(&run.name, job))
        })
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
    "number,url,state,title,headRefName,headRefOid,isCrossRepository,baseRefName,mergeCommit,mergedAt,\
     body,author";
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
    /// Required: without it a PR from a fork would pass for one of ours.
    is_cross_repository: bool,
    base_ref_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default)]
    merge_commit: Option<RawOid>,
}

#[derive(Deserialize)]
struct RawAuthor {
    #[serde(default)]
    login: String,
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
            cross_repository: self.is_cross_repository,
            body: self.body,
            author: self
                .author
                .map(|author| author.login)
                .filter(|login| !login.is_empty()),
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

/// Host, path and "is it ssh" of a remote URL that names a repository
/// `owner/name` on a host; `None` for a path on disk or anything else.
fn hosted_repository(url: &str) -> Option<(String, String, bool)> {
    let url = url.trim();
    let (authority, path, ssh) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(scheme, "https" | "http" | "ssh" | "git" | "git+ssh") {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            (authority, path, scheme.ends_with("ssh"))
        }
        None => {
            // scp style: [user@]host:owner/name
            let (authority, path) = url.split_once(':')?;
            if authority.contains('/') {
                return None;
            }
            (authority, path.trim_start_matches('/'), true)
        }
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split_once(':').map_or(host, |(name, _)| name);
    let path = path.trim_end_matches('/');
    let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (plain(host) && plain(owner) && plain(name)).then(|| {
        (
            github_host(host),
            // GitHub never gives an owner or a name a leading `-`, so the
            // value cannot be read as an option either.
            format!("{owner}/{name}"),
            ssh,
        )
    })
}

/// The other names of github.com, as one.
fn github_host(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    match host.as_str() {
        "ssh.github.com" | "www.github.com" => "github.com".to_string(),
        _ => host,
    }
}

/// The real host behind `host` in the user's ssh configuration
/// (`Host github-work`), as `gh` resolves it too. No network.
fn ssh_host(host: &str) -> Option<String> {
    let output = Command::new("ssh")
        .args(["-G", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|name| github_host(name.trim()))
        .filter(|name| !name.is_empty())
}

/// The client. Cheap to build; holds no connection.
#[derive(Debug, Clone)]
pub struct GitHub {
    gh: PathBuf,
    git: Git,
    remote: String,
    target_branch: String,
    env: Vec<(OsString, OsString)>,
    /// Host and `owner/name` behind the push URL, asked once.
    repository: OnceLock<Option<(String, String)>>,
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
            repository: OnceLock::new(),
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

    /// Host and `owner/name` of the repository this client pushes to,
    /// from the push URL of the remote. `None` when the URL names none.
    fn repository(&self) -> Option<&(String, String)> {
        self.repository
            .get_or_init(|| {
                let url = self
                    .git
                    .run(["remote", "get-url", "--push", "--", self.remote.as_str()])
                    .ok()?;
                let (host, name, ssh) = hosted_repository(url.lines().next()?)?;
                let host = if ssh && host != "github.com" {
                    ssh_host(&host).unwrap_or(host)
                } else {
                    host
                };
                Some((host, name))
            })
            .as_ref()
    }

    // ---- gh plumbing -----------------------------------------------------

    fn run_gh(&self, args: &[&str], stdin: Option<&str>) -> GhResult<GhOutput> {
        let program = self.gh.display().to_string();
        let mut command = Command::new(&self.gh);
        command.args(args);
        // Name the repository (for the login: the host) instead of letting
        // gh choose one of the remotes.
        if let Some((host, name)) = self.repository() {
            match args.first() {
                Some(&"pr" | &"label") => {
                    command.args(["--repo", &format!("{host}/{name}")]);
                }
                Some(&"auth") => {
                    command.args(["--hostname", host]);
                }
                _ => {}
            }
        }
        command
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
            // Would override the choice of the repository.
            "GH_REPO",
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
        let stdout = child.stdout.take().map(read_all);
        let stderr = child.stderr.take().map(read_all);
        let limit = gh_time_limit();
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < limit => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    // The network went away, or the laptop slept. The reader
                    // and writer threads end with the pipes; not joined, as
                    // something gh started may still hold them.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GhError::Spawn {
                        program,
                        source: std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("no answer within {} s, stopped", limit.as_secs()),
                        ),
                    });
                }
                Err(source) => return Err(GhError::Spawn { program, source }),
            }
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        let text = |reader: Option<JoinHandle<Vec<u8>>>| {
            let bytes = reader.and_then(|reader| reader.join().ok());
            String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
        };
        Ok(GhOutput {
            code: status.code(),
            stdout: text(stdout),
            stderr: text(stderr),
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

    /// Make sure label `name` exists in the repository. An existing label
    /// keeps its colour and description. `color` is six hex digits.
    pub fn ensure_label(&self, name: &str, color: &str, description: &str) -> GhResult<()> {
        match self.gh(
            "label create",
            &[
                "label",
                "create",
                name,
                "--color",
                color,
                "--description",
                description,
            ],
            None,
        ) {
            Ok(_) => Ok(()),
            Err(GhError::Failed { stderr, .. }) if stderr.contains("already exists") => Ok(()),
            Err(err) => Err(err),
        }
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
        let stdout =
            self.git
                .run_network(["ls-remote", "--", self.remote.as_str(), full.as_str()])?;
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
        let output = self.git.run_network_unchecked([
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
        let output = self.git.run_network_unchecked([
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

    /// PRs of this repository whose head branch is `head`, newest first.
    /// PRs from forks are left out: `gh` filters by branch name alone, and
    /// anybody may call a branch of a fork `land/batch-7`.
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
            if pr.head == head && !pr.cross_repository {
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
                cross_repository: false,
                merge_commit: None,
                body: new.body.clone(),
                author: None,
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

/// How long one `gh` call may take. Every call is a few requests; one that
/// hangs would stop the runner and whoever waits for its lock.
fn gh_time_limit() -> Duration {
    let seconds = std::env::var("GIT_LAND_GH_TIMEOUT_SECONDS")
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(120);
    Duration::from_secs(seconds)
}

fn read_all(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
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
        let expect = |names: &[&str]| -> Vec<ExpectedCheck> {
            names.iter().map(|name| ExpectedCheck::new(*name)).collect()
        };
        assert_eq!(
            seen.rollup_expecting(&expect(&["job0", "ci / job1"])),
            Rollup::Success
        );
        assert_eq!(
            seen.rollup_expecting(&expect(&["job0", "deploy"])),
            Rollup::Pending
        );
        // A failure wins over a missing check.
        assert_eq!(
            checks(&[Failure]).rollup_expecting(&expect(&["deploy"])),
            Rollup::Failure
        );
    }

    #[test]
    fn a_check_stands_only_for_the_job_of_its_own_workflow() {
        let reported = |workflow: &str, name: &str| CheckRun {
            workflow: workflow.to_string(),
            ..run(name, Success)
        };
        for (local, workflow, name, met) in [
            ("CI / test", "CI", "test", true),
            ("CI / test", "ci", "test (22)", true),
            ("CI / test", "Integration", "test", false),
            ("CI / test", "", "test", true),
            ("CI / test", "", "CI / test", true),
            ("test", "Integration", "test", true),
            // The workflow's name contains the separator.
            ("CI / Linux / test", "CI / Linux", "test", true),
            ("CI / Linux / test", "CI", "Linux / test", true),
            ("CI / Linux / test", "CI", "test", false),
            // No `name:`: the file here, the path there.
            ("ci.yml / test", ".github/workflows/ci.yml", "test", true),
            (
                "ci.yml / test",
                ".github/workflows/other.yml",
                "test",
                false,
            ),
        ] {
            assert_eq!(
                ExpectedCheck::new(local).is_met_by(&reported(workflow, name)),
                met,
                "{local} by {workflow}: {name}"
            );
        }
        let both = [
            ExpectedCheck::new("CI / test"),
            ExpectedCheck::new("E2E / test"),
        ];
        let mut seen = Checks {
            runs: vec![reported("CI", "test")],
        };
        assert_eq!(seen.rollup_expecting(&both), Rollup::Pending);
        assert_eq!(seen.missing(&both), ["E2E / test"]);
        seen.runs.push(reported("E2E", "test"));
        assert_eq!(seen.rollup_expecting(&both), Rollup::Success);
    }

    #[test]
    fn a_skipped_check_is_no_verdict_on_a_job_that_ran_locally() {
        let seen = checks(&[Skipped, Success]);
        let mut job = ExpectedCheck::new("ci / job0");
        assert_eq!(
            seen.rollup_expecting(std::slice::from_ref(&job)),
            Rollup::Pending
        );
        assert_eq!(
            seen.missing(std::slice::from_ref(&job)),
            ["job0 (skipped on GitHub)"]
        );
        job.may_skip = true;
        assert_eq!(seen.rollup_expecting(&[job]), Rollup::Success);
        // Nothing ran at all keeps its own answer.
        assert_eq!(
            checks(&[Skipped]).rollup_expecting(&[ExpectedCheck::new("job0")]),
            Rollup::NothingRan
        );
    }

    #[test]
    fn repositories_are_read_from_remote_urls() {
        let hosted = |url: &str| hosted_repository(url).map(|(host, name, _)| (host, name));
        for url in [
            "https://github.com/acme/widgets.git",
            "https://token@GitHub.com/acme/widgets/",
            "https://user:token@github.com/acme/widgets",
            "git@github.com:acme/widgets.git",
            "ssh://git@ssh.github.com:443/acme/widgets.git",
        ] {
            assert_eq!(
                hosted(url),
                Some(("github.com".to_string(), "acme/widgets".to_string())),
                "{url}"
            );
        }
        assert_eq!(
            hosted_repository("git@github-work:acme/widgets.git"),
            Some(("github-work".to_string(), "acme/widgets".to_string(), true))
        );
        for url in [
            "/srv/git/acme/widgets.git",
            "../widgets.git",
            "file:///srv/acme/widgets.git",
            "https://github.com/widgets",
            "https://github.com/acme/widgets/extra",
            "git@-oProxyCommand=x:acme/widgets",
            "https://github.com/--web/widgets",
            "",
        ] {
            assert_eq!(hosted_repository(url), None, "{url}");
        }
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
    fn only_an_answer_from_github_is_a_refusal() {
        let failed = |stderr: &str| GhError::Failed {
            command: "pr merge".to_string(),
            code: Some(1),
            stderr: stderr.to_string(),
        };
        for text in [
            "X Pull request acme/widgets#5 is not mergeable: the base branch policy prohibits the merge.",
            "GraphQL: Merge commits are not allowed on this repository. (mergePullRequest)",
            "GraphQL: Changes must be made through the merge queue",
            "HTTP 403: Resource not accessible by integration",
        ] {
            assert!(failed(text).is_refusal(), "{text}");
        }
        for text in [
            "HTTP 502: Bad Gateway (https://api.github.com/graphql)",
            "GraphQL: API rate limit already exceeded for user ID 1",
            "HTTP 403: You have exceeded a secondary rate limit",
            "GraphQL: Something went wrong while executing your query.",
            "Post \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: no such host",
            "error connecting to api.github.com\ncheck your internet connection",
            "net/http: TLS handshake timeout",
            "read tcp 10.0.0.1:1->140.82.0.1:443: read: connection reset by peer",
            "",
        ] {
            assert!(!failed(text).is_refusal(), "{text}");
        }
    }

    #[test]
    fn an_answer_that_does_not_say_whether_a_pr_is_from_a_fork_is_an_error() {
        let pr = r#"{"number": 1, "url": "u", "state": "OPEN", "headRefName": "x", "baseRefName": "develop""#;
        assert!(GitHub::parse::<RawPr>("pr view", &format!("{pr}}}")).is_err());
        assert!(GitHub::parse::<RawPr>(
            "pr view",
            &format!("{pr}, \"isCrossRepository\": false}}")
        )
        .is_ok());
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
