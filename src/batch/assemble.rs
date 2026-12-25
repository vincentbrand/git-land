//! Assembly of one batch: fetch the target, merge the pool in a scratch
//! checkout, run the final check, bisect when it is red, and store the
//! outcome. The rules are in the module documentation of [`crate::batch`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use crate::context::Context;
use crate::engine::{CheckOptions, CheckResult, JobStatus, Verdict};
use crate::error::{one_line, Error, Result};
use crate::git::{Git, GitError};
use crate::queue::{short, Entry, Queue, State};
use crate::state::db::{meta_get, meta_set};
use crate::worktree::{export_commit, Scratch};

use super::store::{
    self, Batch, BatchState, CheckLog, Fired, Member, MemberOutcome, NotVerified, Outcome,
};
use super::triggers::{self, main_git, TargetRef};

/// The function that checks one commit in a checkout of it; the signature
/// of [`crate::engine::check_commit`].
pub type Checker<'a> = crate::worker::Checker<'a>;

/// A red that is about to be blamed on a branch is run once more, without
/// any cache, before the branch is marked. A flaky red then ends the
/// bisect without blame instead of holding an innocent branch.
const CONFIRM_RED_BEFORE_BLAME: bool = true;

/// How often an assembly starts over because pooled branches moved while
/// it ran, before it gives up.
const MAX_ATTEMPTS: u32 = 3;

/// How long `git land go` waits for another assembly to finish.
pub(super) const GO_LOCK_WAIT: Duration = Duration::from_secs(3);

/// `meta` key: the pool that last failed to produce a batch.
const LAST_FAILURE_KEY: &str = "batch.last_failure";

/// What to assemble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The trigger that closes the batch, recorded with it.
    pub trigger: Fired,
    /// Do everything, change nothing in the queue: see `go --dry-run`.
    pub dry_run: bool,
}

/// Why [`assemble`](super::assemble) returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Nothing is pooled; no batch was created.
    EmptyPool,
    /// Another process is assembling a batch right now; nothing was done.
    Busy,
    /// An assembly ran to its end; see [`Assembly::batch`].
    Finished,
}

/// The result of one assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembly {
    pub status: Status,
    /// The batch as stored; `None` unless `status` is `Finished`.
    pub batch: Option<Batch>,
    /// Every pooled branch the batch looked at, in pool order.
    pub members: Vec<Member>,
}

impl Assembly {
    fn without_batch(status: Status) -> Assembly {
        Assembly {
            status,
            batch: None,
            members: Vec::new(),
        }
    }

    /// True when a batch is ready (for a dry run: would be).
    pub fn is_ready(&self) -> bool {
        self.batch
            .as_ref()
            .and_then(|batch| batch.outcome)
            .is_some_and(Outcome::is_ready)
    }
}

// ---- the assembly lock ---------------------------------------------------------

/// Held for a whole assembly: one at a time per repository, across
/// processes and threads. An advisory lock on `<state-dir>/batch.lock`,
/// released by the operating system when the process dies. It is not the
/// state lock ([`Context::lock`]); that one is only taken for the short
/// moments in which the queue is read or written.
#[derive(Debug)]
pub(super) struct AssemblyLock {
    file: File,
}

impl Drop for AssemblyLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Take the assembly lock, waiting up to `wait`. `None` when another
/// assembly holds it.
pub(super) fn assembly_lock(ctx: &Context, wait: Duration) -> Result<Option<AssemblyLock>> {
    let state = ctx.state();
    state.ensure()?;
    let path = state.root().join("batch.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| Error::path("open", &path, err))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(AssemblyLock { file })),
            Err(TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(TryLockError::Error(err)) => return Err(Error::path("lock", &path, err)),
        }
    }
}

// ---- small git helpers -----------------------------------------------------------

fn is_ancestor(git: &Git, ancestor: &str, of: &str) -> Result<bool> {
    let args = ["merge-base", "--is-ancestor", ancestor, of];
    let output = git.run_unchecked(args)?;
    match output.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        code => Err(GitError::Failed {
            command: args.join(" "),
            code,
            stderr: output.stderr,
        }
        .into()),
    }
}

/// Delete an integration branch of the tool. Only names below `land/` are
/// ever deleted, and never one that is checked out somewhere (git refuses).
/// Returns a warning when the branch exists and could not be deleted.
pub(super) fn delete_integration_branch(ctx: &Context, branch: &str) -> Option<String> {
    if !branch.starts_with("land/") {
        return Some(format!(
            "not deleting `{branch}`: only land/* branches are git-land's"
        ));
    }
    let git = main_git(ctx);
    if git.rev_parse(&format!("refs/heads/{branch}")).is_err() {
        return None;
    }
    match git.run(["branch", "--quiet", "-D", "--", branch]) {
        Ok(_) => None,
        Err(err) => Some(format!(
            "cannot delete the integration branch {branch}: {err}"
        )),
    }
}

/// Step 1 of an assembly: fetch the target branch and say what the batch
/// is built on. Without a remote of that name, or when the fetch fails,
/// what is known locally is used and a note says so.
fn fetch_target(ctx: &Context) -> Result<(TargetRef, Vec<String>)> {
    let git = main_git(ctx);
    let target = &ctx.config.target;
    let mut notes = Vec::new();
    let has_remote = git
        .run_unchecked(["remote", "get-url", "--", &target.remote])
        .map(|output| output.success())
        .unwrap_or(false);
    if has_remote {
        // Only the target's remote-tracking ref moves: no FETCH_HEAD, no
        // tags, nothing in any worktree.
        let refspec = format!(
            "+refs/heads/{0}:refs/remotes/{1}/{0}",
            target.branch, target.remote
        );
        super::notice(&format!(
            "fetching {}/{} before assembling a batch",
            target.remote, target.branch
        ));
        let fetched = git.run_network([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            &target.remote,
            &refspec,
        ]);
        if let Err(err) = fetched {
            notes.push(format!(
                "could not fetch {}/{} ({}); using what is known locally",
                target.remote,
                target.branch,
                one_line(&err.to_string())
            ));
        }
    } else {
        notes.push(format!(
            "there is no remote `{}`: the local branch `{}` is the target",
            target.remote, target.branch
        ));
    }
    let Some(found) = triggers::target_ref(ctx)? else {
        return Err(Error::other(format!(
            "the target branch `{}` exists neither as {}/{} nor locally",
            target.branch, target.remote, target.branch
        )));
    };
    if has_remote && !found.remote_tracking {
        notes.push(format!(
            "{}/{} is not known: the local branch `{}` is the target",
            target.remote, target.branch, target.branch
        ));
    }
    Ok((found, notes))
}

// ---- the scratch checkout ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Merged {
    /// Index into the candidates.
    idx: usize,
    /// `None` when the commit was already contained in what was merged
    /// before it.
    merge_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Conflict {
    idx: usize,
    /// The candidates merged before it.
    after: Vec<usize>,
    /// The conflicting files, or git's message.
    detail: String,
}

/// One combination, merged.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Built {
    merged: Vec<Merged>,
    conflicts: Vec<Conflict>,
    head: String,
    tree: String,
}

enum MergeResult {
    Merged(String),
    Contained,
    Conflict(String),
}

/// The scratch checkout a batch is merged and checked in.
struct Workspace {
    scratch: Scratch,
    git: Git,
    base: String,
    /// Unix seconds used as author and committer date of every merge.
    when: i64,
    /// Name of the integration branch, for the merge messages.
    branch: String,
}

impl Workspace {
    fn create(ctx: &Context, base: &str, when: i64, branch: &str) -> Result<Workspace> {
        let scratch = Scratch::create(ctx, base)?;
        // Fixed identity and dates, whatever the environment says: the
        // same combination gives the same commits.
        let date = format!("@{when} +0000");
        let mut git = scratch.git();
        for (key, value) in [
            ("GIT_AUTHOR_NAME", "git-land"),
            ("GIT_AUTHOR_EMAIL", "git-land@localhost"),
            ("GIT_COMMITTER_NAME", "git-land"),
            ("GIT_COMMITTER_EMAIL", "git-land@localhost"),
            ("GIT_AUTHOR_DATE", date.as_str()),
            ("GIT_COMMITTER_DATE", date.as_str()),
        ] {
            git = git.env(key, value);
        }
        Ok(Workspace {
            scratch,
            git,
            base: base.to_string(),
            when,
            branch: branch.to_string(),
        })
    }

    /// Back to a clean checkout of the base, whatever a check left behind.
    fn reset(&mut self, ctx: &Context) -> Result<()> {
        let clean = || -> Result<()> {
            let _ = self.git.run_unchecked(["merge", "--abort"]);
            self.git.run(["reset", "--hard", "--quiet"])?;
            self.git
                .run(["checkout", "--quiet", "--force", "--detach", &self.base])?;
            self.git.run(["clean", "-ffdxq"])?;
            Ok(())
        };
        if clean().is_err() {
            // A check left something that cannot be cleaned (files of
            // another user, for example): start from a new checkout.
            *self = Workspace::create(ctx, &self.base, self.when, &self.branch)?;
        }
        Ok(())
    }

    fn merge(&self, entry: &Entry) -> Result<MergeResult> {
        let before = self.git.rev_parse("HEAD")?;
        if is_ancestor(&self.git, &entry.commit, "HEAD")? {
            return Ok(MergeResult::Contained);
        }
        let message = format!(
            "Merge branch '{}' ({}) into {}",
            entry.branch,
            entry.short_commit(),
            self.branch
        );
        let output = self.git.run_unchecked([
            "merge",
            "--no-ff",
            "--no-edit",
            "--no-verify",
            "--no-gpg-sign",
            "--quiet",
            "-m",
            &message,
            &entry.commit,
        ])?;
        if output.success() {
            let head = self.git.rev_parse("HEAD")?;
            return Ok(if head == before {
                MergeResult::Contained
            } else {
                MergeResult::Merged(head)
            });
        }
        // 1 is a conflict. Anything else is git failing (objects that are
        // not here, a full disk): nothing the branch can be blamed for,
        // except that it shares no history with the target.
        let unrelated = output.stderr.contains("unrelated histories");
        if output.code != Some(1) && !unrelated {
            return Err(Error::other(format!(
                "cannot merge {}: {}",
                entry.branch,
                one_line(&output.stderr)
            )));
        }
        let unmerged = self
            .git
            .run(["diff", "--name-only", "--diff-filter=U"])
            .unwrap_or_default();
        let files: Vec<&str> = unmerged.lines().filter(|line| !line.is_empty()).collect();
        let detail = if files.is_empty() {
            let message = one_line(&output.stderr);
            if unrelated && self.scratch.path().join(".git/shallow").is_file() {
                format!("{message} (this is a shallow clone and the common history is not in it: `git fetch --unshallow`)")
            } else if message.is_empty() {
                one_line(&output.stdout)
            } else {
                message
            }
        } else {
            let mut text = files.iter().take(5).copied().collect::<Vec<_>>().join(", ");
            if files.len() > 5 {
                text.push_str(&format!(" (+{} more)", files.len() - 5));
            }
            text
        };
        let _ = self.git.run_unchecked(["merge", "--abort"]);
        self.git.run(["reset", "--hard", "--quiet", &before])?;
        self.git.run(["clean", "-ffdxq"])?;
        Ok(MergeResult::Conflict(detail))
    }

    /// Merge `set` (indexes into `cands`, in order) onto the base, each
    /// with its own merge commit. A branch whose merge conflicts is left
    /// out and reported.
    fn build(&mut self, ctx: &Context, cands: &[Entry], set: &[usize]) -> Result<Built> {
        self.reset(ctx)?;
        let mut merged: Vec<Merged> = Vec::new();
        let mut conflicts = Vec::new();
        for &idx in set {
            match self.merge(&cands[idx])? {
                MergeResult::Merged(commit) => merged.push(Merged {
                    idx,
                    merge_commit: Some(commit),
                }),
                MergeResult::Contained => merged.push(Merged {
                    idx,
                    merge_commit: None,
                }),
                MergeResult::Conflict(detail) => conflicts.push(Conflict {
                    idx,
                    after: merged.iter().map(|m| m.idx).collect(),
                    detail,
                }),
            }
        }
        let head = self.git.rev_parse("HEAD")?;
        let tree = self.git.tree_of(&head)?;
        Ok(Built {
            merged,
            conflicts,
            head,
            tree,
        })
    }
}

// ---- checking combinations ---------------------------------------------------------

/// What the checker said about one tree.
#[derive(Debug, Clone)]
enum Raw {
    Result(Box<CheckResult>),
    /// The check could not run. Counts as unknown.
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The first run on the full merge.
    Final,
    /// The second try of a run that came back unknown.
    Retry,
    /// A prefix during bisect.
    Bisect,
    /// The target alone.
    Target,
    /// The red that is about to be blamed, run again.
    Confirm,
    /// The full merge again after a culprit was dropped.
    Reassemble,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Final => "final",
            Phase::Retry => "retry",
            Phase::Bisect => "bisect",
            Phase::Target => "target",
            Phase::Confirm => "confirm",
            Phase::Reassemble => "reassemble",
        }
    }
}

/// One combination, merged and judged.
#[derive(Debug, Clone)]
struct Checked {
    built: Built,
    /// The verdict as it counts (see [`effective`]).
    verdict: Verdict,
    result: Option<CheckResult>,
    error: Option<String>,
    not_verified: Vec<NotVerified>,
}

impl Checked {
    fn members(&self) -> Vec<usize> {
        self.built.merged.iter().map(|m| m.idx).collect()
    }

    /// Why the verdict is what it is, in one line.
    fn why(&self) -> String {
        if let Some(error) = &self.error {
            return one_line(error);
        }
        let Some(result) = &self.result else {
            return "no result".to_string();
        };
        let wanted = match self.verdict {
            Verdict::Red => JobStatus::Red,
            _ => JobStatus::Unknown,
        };
        let tolerated: HashSet<&str> = self
            .not_verified
            .iter()
            .map(|job| job.job_id.as_str())
            .collect();
        let job = result
            .jobs
            .iter()
            .find(|job| job.status() == wanted && !tolerated.contains(job.job_id.as_str()));
        match job {
            Some(job) => {
                let mut text = format!("job `{}`", job.name);
                if let Some(step) = &job.failed_step {
                    text.push_str(&format!(" failed at step `{step}`"));
                }
                if let Some(reason) = job
                    .reason
                    .as_deref()
                    .map(one_line)
                    .filter(|r| !r.is_empty())
                {
                    text.push_str(&format!(": {reason}"));
                }
                text
            }
            None if self.verdict == Verdict::Unknown => {
                "no job was verified green locally".to_string()
            }
            None => format!("the run was {}", self.verdict),
        }
    }
}

/// Does this run show that the failure of `red` is not there? Yes when
/// every job that was red in `red` is green in it, nothing is red, and
/// whatever else is unknown is about the job itself. That is all a bisect
/// asks: a job nobody can judge here (`act.not_local`, a macOS runner) is
/// unknown with and without the culprit, and must not hide who it is.
/// It is no green that could be sent.
fn without_the_failure(checked: &Checked, red: &Checked) -> bool {
    let (Some(now), Some(red)) = (&checked.result, &red.result) else {
        return false;
    };
    let mut failed = red
        .jobs
        .iter()
        .filter(|job| job.status() == JobStatus::Red)
        .peekable();
    failed.peek().is_some()
        && failed.all(|failed| {
            now.jobs
                .iter()
                .any(|job| job.job_id == failed.job_id && job.status() == JobStatus::Green)
        })
        && now.jobs.iter().all(|job| match job.status() {
            JobStatus::Red => false,
            JobStatus::Unknown => triggers::tolerable_reason(job.reason_code()),
            JobStatus::Green | JobStatus::Skipped => true,
        })
}

/// The verdict of a run on the merge of `members`, as it counts for the
/// batch, and the jobs that are tolerated as "not verified locally".
///
/// Without unknown members this is the engine's verdict. With
/// `batch.unknown_joins_batch` a member may have verdict unknown; the jobs
/// that are unknown on **any** such member are *known as unknown*: the
/// merge inherits whatever made them unjudgeable. Such a job does not
/// count against the batch when it is unknown in this run too, for a
/// reason that is about the job (not the machine or the moment). Every
/// other unknown job counts, a red job always counts, and a run without a
/// single green job is unknown.
fn effective(raw: &Raw, members: &[&Entry]) -> (Verdict, Vec<NotVerified>) {
    let result = match raw {
        Raw::Result(result) => result,
        Raw::Error(_) => return (Verdict::Unknown, Vec::new()),
    };
    let mut known: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for entry in members {
        if entry.verdict != Some(Verdict::Unknown) {
            continue;
        }
        for job in &entry.jobs {
            if job.status() == JobStatus::Unknown {
                known
                    .entry(job.job_id.as_str())
                    .or_default()
                    .push(entry.branch.clone());
            }
        }
    }
    if known.is_empty() {
        return (result.verdict, Vec::new());
    }
    let mut not_verified = Vec::new();
    let (mut green, mut unknown) = (false, false);
    for job in &result.jobs {
        match job.status() {
            JobStatus::Red => return (Verdict::Red, Vec::new()),
            JobStatus::Green => green = true,
            JobStatus::Skipped => {}
            JobStatus::Unknown => match known.get(job.job_id.as_str()) {
                Some(branches) if triggers::tolerable_reason(job.reason_code()) => {
                    not_verified.push(NotVerified {
                        job_id: job.job_id.clone(),
                        name: job.name.clone(),
                        reason: job.reason.clone().unwrap_or_default(),
                        branches: branches.clone(),
                    });
                }
                _ => unknown = true,
            },
        }
    }
    if unknown || !green {
        (Verdict::Unknown, Vec::new())
    } else {
        (Verdict::Green, not_verified)
    }
}

/// Why a step of the assembly stopped early.
enum Stop {
    /// `batch.max_bisect_rounds` is used up.
    Limit,
    Error(Error),
}

impl From<Error> for Stop {
    fn from(err: Error) -> Stop {
        Stop::Error(err)
    }
}

impl From<GitError> for Stop {
    fn from(err: GitError) -> Stop {
        Stop::Error(err.into())
    }
}

#[derive(Debug, Clone)]
struct Culprit {
    idx: usize,
    /// The candidates it was merged after when the run turned red; empty
    /// when it is red against the target alone.
    with: Vec<usize>,
    /// The red run.
    result: Option<CheckResult>,
    why: String,
}

enum Bisected {
    Culprit(Culprit),
    /// The target is red without any branch.
    TargetRed(String),
    /// A run that would decide came back unknown.
    Unknown(String),
    /// The red did not repeat.
    Flaky,
}

/// The moving parts of one attempt.
struct Attempt {
    /// What is still a candidate for the batch, in pool order.
    set: Vec<usize>,
    conflicts: Vec<Conflict>,
    culprits: Vec<Culprit>,
    /// Combinations verified green, for the bisect limit.
    greens: Vec<Checked>,
    /// The last run on a full merge.
    last: Option<Checked>,
    first: bool,
}

/// What an attempt decided; applied by [`Run::commit`].
struct Plan {
    outcome: Outcome,
    note: String,
    /// The green run that makes the batch (when `outcome.is_ready()`).
    batch: Option<Checked>,
    /// The last run on a full merge, for the record of a failed assembly.
    last: Option<Checked>,
    landed: Vec<usize>,
    conflicts: Vec<Conflict>,
    culprits: Vec<Culprit>,
    limit_held: Vec<usize>,
}

#[allow(clippy::large_enum_variant)]
enum Committed {
    Done(Assembly),
    /// Members changed while the batch was assembled; nothing was stored.
    Changed(Vec<String>),
}

struct Run<'a> {
    ctx: &'a Context,
    checker: Checker<'a>,
    queue: &'a Queue,
    batch: Batch,
    target: TargetRef,
    ws: Workspace,
    /// Results by merged tree: the same content is never checked twice in
    /// one assembly, however it came about.
    cache: HashMap<String, Raw>,
    rounds: u32,
    max_rounds: u32,
}

impl Run<'_> {
    fn names(cands: &[Entry], set: &[usize]) -> Vec<String> {
        set.iter().map(|&idx| cands[idx].branch.clone()).collect()
    }

    fn target_label(&self) -> String {
        format!("{} ({})", self.target.short(), short(&self.target.commit))
    }

    /// Merge `set` and judge the result. The checker is not called when
    /// the merged tree was judged before in this assembly (unless `fresh`),
    /// nor when nothing of a non-empty `set` could be merged.
    fn check(
        &mut self,
        cands: &[Entry],
        set: &[usize],
        phase: Phase,
        fresh: bool,
        costs_round: bool,
    ) -> std::result::Result<Checked, Stop> {
        let built = self.ws.build(self.ctx, cands, set)?;
        if built.merged.is_empty() && !set.is_empty() {
            return Ok(Checked {
                built,
                verdict: Verdict::Unknown,
                result: None,
                error: Some("none of the branches could be merged".to_string()),
                not_verified: Vec::new(),
            });
        }
        let cached = if fresh {
            None
        } else {
            self.cache.get(&built.tree).cloned()
        };
        let reused = cached.is_some();
        let mut round = 0;
        let raw = match cached {
            Some(raw) => raw,
            None => {
                if costs_round {
                    if self.rounds >= self.max_rounds {
                        return Err(Stop::Limit);
                    }
                    self.rounds += 1;
                    round = self.rounds;
                }
                let opts = CheckOptions {
                    no_cache: fresh,
                    ..CheckOptions::default()
                };
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    (self.checker)(self.ctx, self.ws.scratch.path(), &built.head, &opts)
                }));
                if let Some(signal) = crate::engine::interrupted() {
                    // Not a result about this tree: end the assembly.
                    return Err(Stop::Error(Error::other(format!(
                        "interrupted by {} during the check of the batch",
                        crate::engine::interrupt::name(signal)
                    ))));
                }
                let raw = match outcome {
                    Ok(Ok(result)) => {
                        // Skip list, per-job history and compute time
                        // (plan 06). Cannot fail; no lock is held here.
                        crate::learning::observe_run(
                            self.ctx,
                            &result,
                            crate::learning::Source::Batch,
                        );
                        Raw::Result(Box::new(result))
                    }
                    Ok(Err(err)) => Raw::Error(format!("the check could not run: {err}")),
                    Err(_) => Raw::Error(
                        "the check could not run: the verdict engine panicked".to_string(),
                    ),
                };
                self.cache.insert(built.tree.clone(), raw.clone());
                raw
            }
        };
        let members: Vec<&Entry> = built.merged.iter().map(|m| &cands[m.idx]).collect();
        let (verdict, not_verified) = effective(&raw, &members);
        let (result, error) = match raw {
            Raw::Result(result) => (Some(*result), None),
            Raw::Error(error) => (None, Some(error)),
        };
        let checked = Checked {
            built,
            verdict,
            result,
            error,
            not_verified,
        };
        store::log_check(
            self.queue.conn(),
            &CheckLog {
                id: 0,
                batch_id: self.batch.id,
                phase: phase.as_str().to_string(),
                round,
                branches: Self::names(cands, &checked.members()),
                head_commit: checked.built.head.clone(),
                tree: checked.built.tree.clone(),
                verdict,
                raw_verdict: checked.result.as_ref().map(|result| result.verdict),
                reused,
                note: (verdict != Verdict::Green).then(|| checked.why()),
                log_path: checked
                    .result
                    .as_ref()
                    .map(|result| result.log_path.to_string_lossy().into_owned()),
                created_at: self.ctx.clock.now(),
            },
        )?;
        Ok(checked)
    }

    /// The plan's bisect, on the order of the pool. `full` is the red run
    /// on all of `st.set`.
    ///
    /// The shortest prefix of the set that is red is searched by halving:
    /// the first half is checked; green means the trouble needs something
    /// from the second half, so the prefix grows into it (by halves, not
    /// one branch at a time); red means it is in the first half already.
    /// The search ends with a green prefix and the branch whose addition
    /// turns it red.
    fn bisect(
        &mut self,
        cands: &[Entry],
        st: &mut Attempt,
        full: &Checked,
    ) -> std::result::Result<Bisected, Stop> {
        let set = st.set.clone();
        let (mut lo, mut hi) = (0usize, set.len());
        let mut red = full.clone();
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let checked = self.check(cands, &set[..mid], Phase::Bisect, false, true)?;
            if !checked.built.conflicts.is_empty() {
                // Cannot happen (a prefix merges exactly like the full
                // set did), but a combination that is not the one asked
                // for is no evidence against anybody.
                return Ok(Bisected::Unknown(
                    "a combination could not be merged during bisect".to_string(),
                ));
            }
            match checked.verdict {
                Verdict::Green => {
                    lo = mid;
                    st.greens.push(checked);
                }
                Verdict::Red => {
                    hi = mid;
                    red = checked;
                }
                Verdict::Unknown if without_the_failure(&checked, &red) => lo = mid,
                Verdict::Unknown => {
                    return Ok(Bisected::Unknown(format!(
                        "a bisect run on {} could not be judged: {}",
                        Self::names(cands, &set[..mid]).join(" + "),
                        checked.why()
                    )));
                }
            }
        }
        if lo == 0 {
            // No green run without the suspect yet: is the target itself
            // green?
            let target = self.check(cands, &[], Phase::Target, false, true)?;
            match target.verdict {
                Verdict::Green => {}
                Verdict::Red => return Ok(Bisected::TargetRed(target.why())),
                Verdict::Unknown if without_the_failure(&target, &red) => {}
                Verdict::Unknown => {
                    return Ok(Bisected::Unknown(format!(
                        "{} alone could not be judged: {}",
                        self.target_label(),
                        target.why()
                    )));
                }
            }
        }
        if CONFIRM_RED_BEFORE_BLAME {
            let again = self.check(cands, &set[..hi], Phase::Confirm, true, true)?;
            match again.verdict {
                Verdict::Red => red = again,
                Verdict::Green => return Ok(Bisected::Flaky),
                Verdict::Unknown => {
                    return Ok(Bisected::Unknown(format!(
                        "the red run on {} could not be repeated: {}",
                        Self::names(cands, &set[..hi]).join(" + "),
                        again.why()
                    )));
                }
            }
        }
        Ok(Bisected::Culprit(Culprit {
            idx: set[hi - 1],
            with: set[..lo].to_vec(),
            why: red.why(),
            result: red.result,
        }))
    }

    /// Final run, bisect, drop the culprit, again: until the merge is
    /// green, nothing is left, or nothing more can be said.
    fn drive(
        &mut self,
        cands: &[Entry],
        st: &mut Attempt,
    ) -> std::result::Result<(Outcome, String), Stop> {
        loop {
            if st.set.is_empty() {
                return Ok((
                    Outcome::NothingLeft,
                    "no branch is left after dropping conflicts and culprits".to_string(),
                ));
            }
            let (phase, costs) = if st.first {
                (Phase::Final, false)
            } else {
                (Phase::Reassemble, true)
            };
            let mut checked = self.check(cands, &st.set, phase, false, costs)?;
            st.conflicts.extend(checked.built.conflicts.iter().cloned());
            st.set = checked.members();
            if st.set.is_empty() {
                continue;
            }
            if checked.verdict == Verdict::Unknown {
                // Unknown once is retried, without any cache.
                checked = self.check(cands, &st.set, Phase::Retry, true, costs)?;
            }
            // Unknown twice. If that is about the jobs of the merged tree
            // (they cannot be judged on this machine), no retry changes
            // it: say so, instead of backing off and trying for ever.
            let for_good = checked.verdict == Verdict::Unknown
                && checked
                    .result
                    .as_ref()
                    .is_some_and(|result| triggers::unknown_for_good(&result.jobs))
                // With the switch on, which unknown jobs a batch may carry
                // is decided by `effective` alone (only the ones a member
                // brought along); everything else stays unknown as before.
                && !self.ctx.config.batch.unknown_joins_batch;
            st.last = Some(checked.clone());
            match checked.verdict {
                Verdict::Unknown if for_good => {
                    // Is it the target itself? Then every batch will end
                    // here until the target or the configuration changes.
                    let unknown_ids = |checked: &Checked| -> Vec<String> {
                        checked.result.as_ref().map_or_else(Vec::new, |result| {
                            result
                                .jobs
                                .iter()
                                .filter(|job| job.status() == crate::engine::JobStatus::Unknown)
                                .map(|job| job.job_id.clone())
                                .collect()
                        })
                    };
                    let merged = unknown_ids(&checked);
                    let target_too = match self.check(cands, &[], Phase::Target, false, true) {
                        Ok(target) => {
                            let alone = unknown_ids(&target);
                            target.verdict == Verdict::Unknown
                                && merged.iter().all(|id| alone.contains(id))
                        }
                        Err(Stop::Error(err)) => return Err(Stop::Error(err)),
                        Err(Stop::Limit) => false,
                    };
                    // The record is the merged run, not the target's.
                    st.last = Some(checked.clone());
                    return Ok((
                        Outcome::MergeUnknown,
                        format!(
                            "the final run could not be judged, twice ({}); that is about the jobs of the merged result, not about this machine, and running it again does not change it: the branches go to GitHub as regular PRs{}",
                            checked.why(),
                            if target_too {
                                format!(
                                    ". {} {TARGET_ALONE_UNKNOWN}: every batch will be unknown until that changes; consider batch.unknown_joins_batch",
                                    self.target_label()
                                )
                            } else {
                                String::new()
                            }
                        ),
                    ));
                }
                Verdict::Green => {
                    let count = st.set.len();
                    // Say what "green" stands on: jobs that did not run
                    // locally (skipped, not applicable) verified nothing.
                    let jobs = checked
                        .result
                        .as_ref()
                        .map_or(&[][..], |result| &result.jobs[..]);
                    let ran = jobs
                        .iter()
                        .filter(|job| job.status() == crate::engine::JobStatus::Green)
                        .count();
                    let not_run = jobs.len() - ran;
                    let mut basis =
                        format!("{ran} {} green", if ran == 1 { "job" } else { "jobs" });
                    if not_run > 0 {
                        basis.push_str(&format!(", {not_run} not run locally"));
                    }
                    if checked.result.as_ref().is_some_and(|result| result.cached) {
                        basis.push_str(", answered from the cache");
                    }
                    st.greens.push(checked);
                    return Ok((
                        Outcome::Ready,
                        format!(
                            "{count} {} merged and verified green ({basis})",
                            if count == 1 { "branch" } else { "branches" }
                        ),
                    ));
                }
                Verdict::Unknown => {
                    return Ok((
                        Outcome::Unknown,
                        format!(
                            "the final run could not be judged, twice ({}); the pool is unchanged",
                            checked.why()
                        ),
                    ));
                }
                Verdict::Red => match self.bisect(cands, st, &checked)? {
                    Bisected::Culprit(culprit) => {
                        st.set.retain(|idx| *idx != culprit.idx);
                        // Whoever conflicted after the culprit was merged
                        // may only conflict with the culprit: try again
                        // without it, in its old place.
                        let (again, stays): (Vec<_>, Vec<_>) = std::mem::take(&mut st.conflicts)
                            .into_iter()
                            .partition(|conflict| conflict.after.contains(&culprit.idx));
                        st.conflicts = stays;
                        st.set.extend(again.iter().map(|conflict| conflict.idx));
                        st.set.sort_unstable();
                        st.culprits.push(culprit);
                        st.first = false;
                    }
                    Bisected::TargetRed(why) => {
                        return Ok((
                            Outcome::TargetRed,
                            format!(
                                "{} is red on its own ({why}); nobody is blamed and the pool is unchanged",
                                self.target_label()
                            ),
                        ));
                    }
                    Bisected::Unknown(why) => {
                        return Ok((
                            Outcome::Unknown,
                            format!("{why}; nobody is blamed on that and the pool is unchanged"),
                        ));
                    }
                    Bisected::Flaky => {
                        return Ok((
                            Outcome::Inconsistent,
                            "the same combination was red and then green (a flaky job?); \
                             nobody is blamed and the pool is unchanged"
                                .to_string(),
                        ));
                    }
                },
            }
        }
    }

    /// One pass over the candidates: what would the batch be?
    fn attempt(&mut self, cands: &[Entry]) -> Result<Plan> {
        let main = main_git(self.ctx);
        let mut landed = Vec::new();
        let mut set = Vec::new();
        for (idx, entry) in cands.iter().enumerate() {
            // Nothing to merge: the commit is in the target already.
            if is_ancestor(&main, &entry.commit, &self.target.commit)? {
                landed.push(idx);
            } else {
                set.push(idx);
            }
        }
        let mut st = Attempt {
            set,
            conflicts: Vec::new(),
            culprits: Vec::new(),
            greens: Vec::new(),
            last: None,
            first: true,
        };
        let mut limit_held = Vec::new();
        let (outcome, note, batch) = if st.set.is_empty() {
            (
                Outcome::NothingToMerge,
                format!(
                    "every pooled branch is already contained in {}",
                    self.target_label()
                ),
                None,
            )
        } else {
            match self.drive(cands, &mut st) {
                Ok((outcome, note)) => {
                    let batch = outcome.is_ready().then(|| st.last.clone()).flatten();
                    (outcome, note, batch)
                }
                Err(Stop::Error(err)) => return Err(err),
                Err(Stop::Limit) => {
                    // Hand off the largest combination that was verified
                    // green (the first found among equals), hold the rest.
                    let out: HashSet<usize> = st
                        .conflicts
                        .iter()
                        .map(|c| c.idx)
                        .chain(st.culprits.iter().map(|c| c.idx))
                        .collect();
                    let mut best: Option<&Checked> = None;
                    for green in &st.greens {
                        let members = green.members();
                        if members.is_empty() || members.iter().any(|idx| out.contains(idx)) {
                            continue;
                        }
                        if best.is_none_or(|b| members.len() > b.built.merged.len()) {
                            best = Some(green);
                        }
                    }
                    match best.cloned() {
                        Some(green) => {
                            let members = green.members();
                            limit_held = st
                                .set
                                .iter()
                                .copied()
                                .filter(|idx| !members.contains(idx))
                                .collect();
                            (
                                Outcome::ReadyPartial,
                                format!(
                                    "bisect limit of {} rounds reached: the {} verified green form the batch, {} held",
                                    self.max_rounds,
                                    members.len(),
                                    limit_held.len()
                                ),
                                Some(green),
                            )
                        }
                        None => (
                            Outcome::BisectLimit,
                            format!(
                                "bisect limit of {} rounds reached before any combination was verified green; the pool is unchanged",
                                self.max_rounds
                            ),
                            None,
                        ),
                    }
                }
            }
        };
        // A conflict is only a fact about a branch when what it conflicts
        // with is going to land: the target, or branches of this batch.
        // Without them it may merge, so it stays where it is (at the
        // bisect limit: held, like the others that were left out).
        let members = batch.as_ref().map(Checked::members).unwrap_or_default();
        let (conflicts, open): (Vec<_>, Vec<_>) = st
            .conflicts
            .into_iter()
            .partition(|conflict| conflict.after.iter().all(|idx| members.contains(idx)));
        if outcome == Outcome::ReadyPartial {
            limit_held.extend(open.iter().map(|conflict| conflict.idx));
        }
        Ok(Plan {
            outcome,
            note,
            batch,
            last: st.last,
            landed,
            conflicts,
            culprits: st.culprits,
            limit_held,
        })
    }

    fn conflict_reason(&self, cands: &[Entry], conflict: &Conflict) -> String {
        if conflict.after.is_empty() {
            format!(
                "merge conflict with {} (batch {})",
                self.target_label(),
                self.batch.id
            )
        } else {
            format!(
                "merge conflict when merged after {} onto {} (batch {})",
                Self::names(cands, &conflict.after).join(", "),
                self.target_label(),
                self.batch.id
            )
        }
    }

    fn culprit_reason(&self, cands: &[Entry], culprit: &Culprit) -> String {
        if culprit.with.is_empty() {
            format!(
                "fails in combination with the new {} alone, without any other branch (batch {}): green on its own commit, red when merged into the target",
                self.target_label(),
                self.batch.id
            )
        } else {
            format!(
                "fails in combination with {} (batch {}): green alone, red when merged after them onto {}",
                Self::names(cands, &culprit.with).join(", "),
                self.batch.id,
                self.target_label()
            )
        }
    }

    fn hold_reason(&self) -> String {
        limit_hold_reason(self.batch.id)
    }

    /// The member rows of the batch, before anything is applied.
    fn member_rows(&self, cands: &[Entry], plan: &Plan) -> Vec<Member> {
        let included: HashMap<usize, Option<String>> = plan
            .batch
            .iter()
            .flat_map(|checked| checked.built.merged.iter())
            .map(|m| (m.idx, m.merge_commit.clone()))
            .collect();
        cands
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let mut member = Member {
                    batch_id: self.batch.id,
                    position: idx as i64,
                    branch: entry.branch.clone(),
                    commit: entry.commit.clone(),
                    own_verdict: entry.verdict,
                    outcome: MemberOutcome::LeftInPool,
                    reason: None,
                    detail: None,
                    merge_commit: None,
                    applied: true,
                };
                if plan.landed.contains(&idx) {
                    member.outcome = MemberOutcome::AlreadyLanded;
                    member.reason = Some(format!(
                        "already contained in {}: nothing to merge",
                        self.target_label()
                    ));
                } else if let Some(conflict) = plan.conflicts.iter().find(|c| c.idx == idx) {
                    member.outcome = MemberOutcome::DroppedConflict;
                    member.reason = Some(self.conflict_reason(cands, conflict));
                    member.detail = Some(conflict.detail.clone());
                } else if let Some(culprit) = plan.culprits.iter().find(|c| c.idx == idx) {
                    member.outcome = MemberOutcome::DroppedClash;
                    member.reason = Some(self.culprit_reason(cands, culprit));
                    member.detail = Some(culprit.why.clone());
                } else if plan.limit_held.contains(&idx) {
                    member.outcome = MemberOutcome::DroppedLimit;
                    member.reason = Some(self.hold_reason());
                } else if let Some(merge_commit) = included.get(&idx) {
                    member.outcome = MemberOutcome::Included;
                    member.merge_commit = merge_commit.clone();
                }
                member
            })
            .collect()
    }

    /// Store what the attempt decided: the integration branch, the batch,
    /// its members and (unless this is a dry run) the queue.
    fn commit(&mut self, cands: &[Entry], plan: &Plan) -> Result<Committed> {
        let now = self.ctx.clock.now();
        let dry_run = self.batch.dry_run;
        let ready = plan.outcome.is_ready();

        // The integration branch: for a ready batch, and after a dry run
        // for whatever was merged last (to look at).
        let shown = match (&plan.batch, &plan.last) {
            (Some(checked), _) if ready => Some(checked),
            (_, Some(last)) if dry_run && !last.built.merged.is_empty() => Some(last),
            _ => None,
        };
        let mut exported = false;
        if let Some(checked) = shown {
            // Merged again: the scratch checkout may have been replaced
            // since, and the commits are reproducible.
            let rebuilt = self.ws.build(self.ctx, cands, &checked.members())?;
            if rebuilt.head != checked.built.head {
                return Err(Error::other(format!(
                    "batch {}: merging the same branches again gave {} instead of {}",
                    self.batch.id,
                    short(&rebuilt.head),
                    short(&checked.built.head)
                )));
            }
            export_commit(
                self.ctx,
                &self.ws.scratch,
                &rebuilt.head,
                &self.batch.refname(),
                false,
            )?;
            exported = true;
        }

        let mut members = self.member_rows(cands, plan);
        let record = shown.or(plan.last.as_ref());
        let mut batch = self.batch.clone();
        batch.outcome = Some(plan.outcome);
        batch.state = if dry_run {
            BatchState::DryRun
        } else {
            plan.outcome.state()
        };
        batch.target_ref = Some(self.target.refname.clone());
        batch.base_commit = Some(self.target.commit.clone());
        batch.head_commit = record.map(|checked| checked.built.head.clone());
        batch.tree = record.map(|checked| checked.built.tree.clone());
        batch.verdict = record.map(|checked| checked.verdict);
        batch.result = record.and_then(|checked| checked.result.clone());
        batch.not_verified = record
            .map(|checked| checked.not_verified.clone())
            .unwrap_or_default();
        batch.note = Some(plan.note.clone());
        batch.rounds = self.rounds;
        batch.updated_at = now;

        let conn = self.queue.conn();
        if dry_run {
            for member in &mut members {
                member.applied = false;
            }
            self.queue.atomic(|| {
                store::save(conn, &batch)?;
                store::save_members(conn, batch.id, &members)
            })?;
            self.batch = batch.clone();
            return Ok(Committed::Done(Assembly {
                status: Status::Finished,
                batch: Some(batch),
                members,
            }));
        }

        let queue = self.queue;
        let config = &self.ctx.config;
        let changed = {
            let _lock = self.ctx.lock()?;
            // Branches that moved since the pool was read leave their
            // state here, so the checks below see them.
            queue.requeue_stale(&self.ctx.shared_git())?;
            queue.atomic(|| {
                // A batch must contain exactly what the queue says: every
                // member still pooled at the commit that was merged.
                if ready {
                    let mut changed = Vec::new();
                    for member in &members {
                        if member.outcome != MemberOutcome::Included {
                            continue;
                        }
                        let still = queue.get(&member.branch)?.is_some_and(|entry| {
                            entry.commit == member.commit && triggers::joins_batch(config, &entry)
                        });
                        if !still {
                            changed.push(member.branch.clone());
                        }
                    }
                    if !changed.is_empty() {
                        return Ok(changed);
                    }
                }
                // Facts found on the way are stored however the batch
                // ended. An entry that changed meanwhile rejects them.
                for member in &mut members {
                    let (branch, commit) = (member.branch.as_str(), member.commit.as_str());
                    let reason = member.reason.clone().unwrap_or_default();
                    member.applied = match member.outcome {
                        MemberOutcome::Included => {
                            queue.set_batched(branch, commit, batch.id)?.require()?;
                            true
                        }
                        MemberOutcome::AlreadyLanded => {
                            // The queue has no step from the pool to
                            // landed; it goes through this batch.
                            queue.set_batched(branch, commit, batch.id)?.applied()
                                && queue.set_landed(branch, commit)?.applied()
                        }
                        MemberOutcome::DroppedConflict => {
                            queue.mark_conflict(branch, commit, &reason)?.applied()
                        }
                        MemberOutcome::DroppedClash => {
                            let combined = plan
                                .culprits
                                .iter()
                                .find(|c| cands[c.idx].branch == branch)
                                .and_then(|c| c.result.as_ref());
                            queue
                                .mark_red_in_combination(branch, commit, &reason, combined)?
                                .applied()
                        }
                        MemberOutcome::DroppedLimit => queue
                            .set_hold(branch, commit, true, Some(&reason))?
                            .applied(),
                        MemberOutcome::LeftInPool => true,
                    };
                }
                store::save(conn, &batch)?;
                store::save_members(conn, batch.id, &members)?;
                Ok(Vec::new())
            })?
        };
        if !changed.is_empty() {
            if exported {
                delete_integration_branch(self.ctx, &self.batch.branch);
            }
            return Ok(Committed::Changed(changed));
        }
        self.batch = batch.clone();
        Ok(Committed::Done(Assembly {
            status: Status::Finished,
            batch: Some(batch),
            members,
        }))
    }
}

/// The hold reason of a branch left out at the bisect limit of `batch_id`.
pub(super) fn limit_hold_reason(batch_id: i64) -> String {
    format!(
        "bisect limit reached while assembling batch {batch_id}; held until batch {batch_id} has landed or was given up"
    )
}

/// Create the batch row; its id names the integration branch. An id whose
/// branch name is taken (state from an older database) is skipped.
fn create_batch(ctx: &Context, queue: &Queue, request: &Request) -> Result<Batch> {
    let git = main_git(ctx);
    let now = ctx.clock.now();
    for _ in 0..1000 {
        let mut batch = store::create(
            queue.conn(),
            &store::NewBatch {
                prefix: &ctx.config.handoff.batch_branch_prefix,
                target_branch: &ctx.config.target.branch,
                trigger: request.trigger,
                dry_run: request.dry_run,
                now,
            },
        )?;
        // Taken locally, or (as far as the last fetch knows) on the
        // remote: ids are counted per clone, so another clone may have
        // pushed a branch of this name, and a push over it is rejected.
        let on_remote = format!("refs/remotes/{}/{}", ctx.config.target.remote, batch.branch);
        if git.rev_parse(&batch.refname()).is_err() && git.rev_parse(&on_remote).is_err() {
            return Ok(batch);
        }
        batch.state = BatchState::Discarded;
        batch.outcome = Some(Outcome::Error);
        batch.note = Some(format!(
            "the branch {} already exists and is not this batch's",
            batch.branch
        ));
        store::save(queue.conn(), &batch)?;
    }
    Err(Error::other(
        "cannot find a free integration branch name (1000 names are taken)",
    ))
}

/// Give up a batch that is still `assembling`.
fn give_up(ctx: &Context, queue: &Queue, batch: &Batch, outcome: Outcome, note: &str) {
    let mut batch = batch.clone();
    batch.state = if batch.dry_run {
        BatchState::DryRun
    } else {
        outcome.state()
    };
    batch.outcome = Some(outcome);
    batch.note = Some(one_line(note));
    batch.updated_at = ctx.clock.now();
    // Best effort: the caller is already reporting something worse, and
    // `recover` discards what stays in `assembling`.
    let _ = store::save(queue.conn(), &batch);
}

/// Assemble a batch while holding the assembly lock.
pub(super) fn assemble_locked(
    ctx: &Context,
    request: &Request,
    checker: Checker<'_>,
    lock: &AssemblyLock,
) -> Result<Assembly> {
    let prefix = &ctx.config.handoff.batch_branch_prefix;
    if !prefix.starts_with("land/") {
        return Err(Error::Config(format!(
            "handoff.batch_branch_prefix is `{prefix}`: it must start with `land/`, the only place git-land creates branches"
        )));
    }
    recover_locked(ctx, lock)?;
    let queue = Queue::open(ctx)?;
    let read_pool = || -> Result<Vec<Entry>> {
        let _lock = ctx.lock()?;
        // Never merge a commit its branch has left.
        queue.requeue_stale(&ctx.shared_git())?;
        triggers::candidates(ctx, &queue)
    };

    // Nothing pooled: no fetch, no batch.
    let mut cands = read_pool()?;
    if cands.is_empty() {
        return Ok(Assembly::without_batch(Status::EmptyPool));
    }
    let (target, warnings) = fetch_target(ctx)?;
    let mut request = request.clone();
    if request.trigger.kind == store::TriggerKind::Manual {
        request.trigger = Fired::manual(cands.len());
    }
    let request = &request;
    let mut batch = create_batch(ctx, &queue, request)?;
    batch.warnings = warnings;
    batch.target_ref = Some(target.refname.clone());
    batch.base_commit = Some(target.commit.clone());
    store::save(queue.conn(), &batch)?;

    let work = |batch: &Batch, cands: &mut Vec<Entry>| -> Result<Assembly> {
        let mut cache = HashMap::new();
        let mut rounds = 0;
        let mut attempt = 0;
        loop {
            attempt += 1;
            // A new checkout for every attempt: it holds every commit the
            // pool has right now.
            let ws = Workspace::create(ctx, &target.commit, batch.created_at, &batch.branch)?;
            let mut run = Run {
                ctx,
                checker,
                queue: &queue,
                batch: batch.clone(),
                target: target.clone(),
                ws,
                cache,
                rounds,
                max_rounds: ctx.config.batch.max_bisect_rounds,
            };
            let plan = run.attempt(cands)?;
            match run.commit(cands, &plan)? {
                Committed::Done(assembly) => return Ok(assembly),
                Committed::Changed(branches) => {
                    let what = format!(
                        "{} changed while the batch was assembled",
                        branches.join(", ")
                    );
                    *cands = read_pool()?;
                    if attempt >= MAX_ATTEMPTS || cands.is_empty() {
                        let note = if cands.is_empty() {
                            format!("{what}; nothing is pooled any more")
                        } else {
                            format!("{what}; gave up after {attempt} attempts")
                        };
                        give_up(ctx, &queue, batch, Outcome::PoolChanged, &note);
                        let batch = store::require(queue.conn(), batch.id)?;
                        return Ok(Assembly {
                            status: Status::Finished,
                            members: store::members(queue.conn(), batch.id)?,
                            batch: Some(batch),
                        });
                    }
                    cache = run.cache;
                    rounds = run.rounds;
                }
            }
        }
    };
    let assembly = match work(&batch, &mut cands) {
        Ok(assembly) => assembly,
        Err(err) => {
            delete_integration_branch(ctx, &batch.branch);
            let outcome = if crate::engine::interrupted().is_some() {
                Outcome::Interrupted
            } else {
                Outcome::Error
            };
            give_up(ctx, &queue, &batch, outcome, &err.to_string());
            return Err(err);
        }
    };

    // An automatic trigger does not fire again for a pool that just
    // failed, see `backoff`.
    if !request.dry_run {
        let ready = assembly.is_ready();
        let value = if ready {
            String::new()
        } else {
            let pool = triggers::candidates(ctx, &queue)?;
            serde_json::json!({
                "signature": triggers::signature(Some(&target.commit), &pool),
                "at": ctx.clock.now(),
                "batch": assembly.batch.as_ref().map(|batch| batch.id),
            })
            .to_string()
        };
        meta_set(queue.conn(), LAST_FAILURE_KEY, &value)?;
    }
    Ok(assembly)
}

/// How long an automatic trigger leaves a pool alone after an assembly of
/// exactly that pool on exactly that target ended without a batch.
pub const RETRY_AFTER_FAILURE_SECONDS: i64 = 30 * 60;

/// Forget the last failure, so an automatic trigger tries the same pool
/// again now.
pub(super) fn forget_failure(queue: &Queue) -> Result<()> {
    meta_set(queue.conn(), LAST_FAILURE_KEY, "")
}

/// True when an automatic trigger should not start an assembly right now:
/// the last one ended without a batch, the pool and the target are still
/// the same, and less than [`RETRY_AFTER_FAILURE_SECONDS`] have passed.
/// `git land go` ignores this.
pub(super) fn backing_off(ctx: &Context, queue: &Queue, pool: &[Entry]) -> Result<bool> {
    let Some(text) = meta_get(queue.conn(), LAST_FAILURE_KEY)? else {
        return Ok(false);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(false);
    };
    let target = triggers::target_ref(ctx)?;
    let signature = triggers::signature(target.as_ref().map(|t| t.commit.as_str()), pool);
    let at = value["at"].as_i64().unwrap_or(0);
    let age = ctx.clock.now().saturating_sub(at);
    Ok(value["signature"].as_str() == Some(signature.as_str())
        && (0..RETRY_AFTER_FAILURE_SECONDS).contains(&age))
}

/// Part of the note of an unjudgeable merge when the target, with no
/// branch merged, is unknown for the same jobs.
pub const TARGET_ALONE_UNKNOWN: &str = "alone is unknown for the same jobs";

/// The last assembly that ended without a batch, while it still stands:
/// the pool and the target are what they were then, so an automatic
/// trigger leaves the pool alone until `retry_at`.
#[derive(Debug, Clone)]
pub struct LastFailure {
    /// The record of that assembly; `None` when it left none.
    pub batch: Option<Batch>,
    pub at: i64,
    /// From when on an automatic trigger tries the same pool again.
    pub retry_at: i64,
}

/// See [`LastFailure`]. Reads only.
pub fn last_failure(ctx: &Context, queue: &Queue) -> Result<Option<LastFailure>> {
    let Some(text) = meta_get(queue.conn(), LAST_FAILURE_KEY)? else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(None);
    };
    let pool = triggers::candidates(ctx, queue)?;
    if pool.is_empty() {
        return Ok(None);
    }
    let target = triggers::target_ref(ctx)?;
    let signature = triggers::signature(target.as_ref().map(|t| t.commit.as_str()), &pool);
    if value["signature"].as_str() != Some(signature.as_str()) {
        return Ok(None);
    }
    let at = value["at"].as_i64().unwrap_or(0);
    let batch = match value["batch"].as_i64() {
        Some(id) => store::get(queue.conn(), id)?,
        None => None,
    };
    Ok(Some(LastFailure {
        batch,
        at,
        retry_at: at.saturating_add(RETRY_AFTER_FAILURE_SECONDS),
    }))
}

/// Discard every batch that is still `assembling`. The caller holds the
/// assembly lock, so no live process is working on any of them.
pub(super) fn recover_locked(ctx: &Context, _lock: &AssemblyLock) -> Result<Vec<Batch>> {
    let queue = Queue::open(ctx)?;
    let conn = queue.conn();
    let mut recovered = Vec::new();
    let stuck = store::list(conn, Some(BatchState::Assembling))?;
    if !stuck.is_empty() {
        // The scratch checkout of the dead process (never one of a live
        // process). Best effort: the worker's recovery does the same.
        let _ = crate::worktree::cleanup_orphans(ctx);
    }
    for mut batch in stuck {
        // The integration branch only exists if the process died between
        // publishing it and storing the batch.
        let warning = delete_integration_branch(ctx, &batch.branch);
        batch.state = BatchState::Discarded;
        batch.outcome = Some(Outcome::Interrupted);
        batch.note = Some(match warning {
            Some(warning) => format!("the assembling process died; {warning}"),
            None => "the assembling process died; the pool is unchanged".to_string(),
        });
        batch.updated_at = ctx.clock.now();
        let _lock = ctx.lock()?;
        queue.atomic(|| {
            // Members become `batched` in the same transaction that makes
            // the batch ready, so there is normally nothing to give back.
            for entry in queue.batch_members(batch.id)? {
                if entry.state == State::Batched {
                    queue
                        .return_to_green(&entry.branch, &entry.commit, false, None)?
                        .require()?;
                }
            }
            store::save(conn, &batch)
        })?;
        recovered.push(batch);
    }
    Ok(recovered)
}
