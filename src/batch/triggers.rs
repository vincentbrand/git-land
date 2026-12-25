//! The pool as the batch sees it, and the triggers that close a batch.
//!
//! Nothing here fetches or writes: it runs on every `add`, after every
//! finished check and in `status`. See the module documentation of
//! [`crate::batch`] for the exact definitions.

use std::fmt;

use serde::Serialize;

use crate::config::Config;
use crate::context::Context;
use crate::engine::{reason, JobStatus, Verdict};
use crate::error::Result;
use crate::git::Git;
use crate::queue::{Entry, Queue, State};

use super::store::{Fired, TriggerKind};

/// The ref a batch is compared with and built on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetRef {
    /// `refs/remotes/<remote>/<branch>`, or `refs/heads/<branch>` when
    /// that does not exist.
    pub refname: String,
    pub commit: String,
    /// False when the local branch stands in for the remote one.
    pub remote_tracking: bool,
}

impl TargetRef {
    /// `origin/develop` or `develop`, for messages.
    pub fn short(&self) -> &str {
        self.refname
            .strip_prefix("refs/remotes/")
            .or_else(|| self.refname.strip_prefix("refs/heads/"))
            .unwrap_or(&self.refname)
    }
}

/// git in the shared git directory: independent of whatever is checked
/// out where the command was started.
pub(super) fn main_git(ctx: &Context) -> Git {
    ctx.git_in(&ctx.repo.common_dir)
}

/// The target as it is known locally right now, without fetching:
/// the remote-tracking ref `refs/remotes/<target.remote>/<target.branch>`
/// when it exists, else the local branch. `None` when neither exists.
pub fn target_ref(ctx: &Context) -> Result<Option<TargetRef>> {
    let git = main_git(ctx);
    let target = &ctx.config.target;
    let candidates = [
        (
            format!("refs/remotes/{}/{}", target.remote, target.branch),
            true,
        ),
        (format!("refs/heads/{}", target.branch), false),
    ];
    for (refname, remote_tracking) in candidates {
        if let Ok(commit) = git.rev_parse(&format!("{refname}^{{commit}}")) {
            return Ok(Some(TargetRef {
                refname,
                commit,
                remote_tracking,
            }));
        }
    }
    Ok(None)
}

/// True when the unknown job is one that "could not be judged locally" in
/// the sense of `batch.unknown_joins_batch`: the engine gave a reason with
/// a category that is about the job (not the machine or the moment) and
/// repeats, or the job is on the skip list.
pub(super) fn tolerable_reason(code: Option<&'static str>) -> bool {
    match code {
        Some(code) => {
            !reason::reason_is_infrastructure(code)
                && (reason::reason_is_deterministic(code) || code == reason::PREFLIGHT_OVERRIDE)
        }
        None => false,
    }
}

/// True when an entry with verdict unknown may join a batch under
/// `batch.unknown_joins_batch`: no job is red, at least one job is green,
/// and every unknown job is unknown for a [tolerable](tolerable_reason)
/// reason. An entry without job results (the check never ran) is not.
pub fn unknown_is_eligible(entry: &Entry) -> bool {
    if entry.verdict != Some(Verdict::Unknown) || entry.jobs.is_empty() {
        return false;
    }
    let mut green = false;
    for job in &entry.jobs {
        match job.status() {
            JobStatus::Red => return false,
            JobStatus::Green => green = true,
            JobStatus::Skipped => {}
            JobStatus::Unknown => {
                if job.is_run_level() || !tolerable_reason(job.reason_code()) {
                    return false;
                }
            }
        }
    }
    green
}

/// True when a run with these jobs is unknown *for good*: no job is red,
/// at least one is green, at least one is unknown, and every unknown job
/// is unknown for a [tolerable](tolerable_reason) reason, one that is
/// about the job and not about the machine or the moment. Running it
/// again gives the same answer. The criterion of [`unknown_is_eligible`],
/// for any list of jobs.
pub fn unknown_for_good(jobs: &[crate::engine::JobResult]) -> bool {
    let (mut green, mut unknown) = (false, false);
    for job in jobs {
        match job.status() {
            JobStatus::Red => return false,
            JobStatus::Green => green = true,
            JobStatus::Skipped => {}
            JobStatus::Unknown => {
                if job.is_run_level() || !tolerable_reason(job.reason_code()) {
                    return false;
                }
                unknown = true;
            }
        }
    }
    green && unknown
}

/// True when the entry is a candidate for the next batch: green and not
/// held, or, with `batch.unknown_joins_batch`, unknown, not held and
/// [eligible](unknown_is_eligible). Plan 05 uses this to decide whether an
/// unknown branch takes the regular path (`false`) or waits for a batch.
pub fn joins_batch(config: &Config, entry: &Entry) -> bool {
    if entry.held {
        return false;
    }
    match entry.state {
        State::Green => true,
        State::Unknown => config.batch.unknown_joins_batch && unknown_is_eligible(entry),
        _ => false,
    }
}

/// When the entry entered the pool: the moment it turned green (for an
/// unknown entry that joins batches: the moment it got its verdict).
pub fn pooled_at(entry: &Entry) -> i64 {
    entry.green_at.unwrap_or(entry.state_changed_at)
}

/// The candidates for the next batch in pool order: oldest first by
/// [`pooled_at`], ties broken by the order the verdicts were stored.
pub fn candidates(ctx: &Context, queue: &Queue) -> Result<Vec<Entry>> {
    let mut pool = queue.pool()?;
    if ctx.config.batch.unknown_joins_batch {
        pool.extend(
            queue
                .list(Some(State::Unknown))?
                .into_iter()
                .filter(|entry| joins_batch(&ctx.config, entry)),
        );
        pool.sort_by_key(|entry| {
            (
                pooled_at(entry),
                entry.state_changed_at,
                entry.green_seq.unwrap_or(i64::MAX),
                entry.id,
            )
        });
    }
    Ok(pool)
}

/// Where the pool stands against each trigger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    /// The candidates, in pool order.
    pub pool: Vec<Entry>,
    /// What the pool was compared with; `None` when the target branch does
    /// not exist locally (then commits and lines cannot be counted).
    pub target: Option<TargetRef>,
    /// Unique commits of the pool that are not in the target. `None` when
    /// it was not counted (see `notes`, or skipped because another trigger
    /// had already fired).
    pub commits: Option<u64>,
    /// Added plus deleted lines of the pooled branches against the target.
    pub lines: Option<u64>,
    /// Age of the oldest pooled entry; `None` for an empty pool.
    pub age_seconds: Option<u64>,
    /// The thresholds; 0 = off.
    pub max_commits: u64,
    pub max_lines: u64,
    pub max_age_seconds: u64,
    /// The trigger that fires for this pool, if any.
    pub fired: Option<Fired>,
    /// Why something could not be counted.
    pub notes: Vec<String>,
}

impl Progress {
    /// `commits 7/20, lines 215/500, age 1h12m/6h`.
    pub fn summary(&self) -> String {
        let part = |name: &str, value: Option<String>, limit: u64, limit_text: String| {
            let value = value.unwrap_or_else(|| "?".to_string());
            if limit == 0 {
                format!("{name} {value} (off)")
            } else {
                format!("{name} {value}/{limit_text}")
            }
        };
        let age = if self.pool.is_empty() {
            Some("-".to_string())
        } else {
            self.age_seconds.map(duration_text)
        };
        [
            part(
                "commits",
                self.commits.map(|n| n.to_string()),
                self.max_commits,
                self.max_commits.to_string(),
            ),
            part(
                "lines",
                self.lines.map(|n| n.to_string()),
                self.max_lines,
                self.max_lines.to_string(),
            ),
            part(
                "age",
                age,
                self.max_age_seconds,
                duration_text(self.max_age_seconds),
            ),
        ]
        .join(", ")
    }
}

impl fmt::Display for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())
    }
}

/// `45s`, `12m`, `1h12m`, `6h`, `2d3h`.
pub fn duration_text(seconds: u64) -> String {
    let (days, hours, minutes) = (
        seconds / 86_400,
        seconds % 86_400 / 3600,
        seconds % 3600 / 60,
    );
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h{m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

/// How much to count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    /// Everything, for `status`.
    All,
    /// Only what is needed to know whether a trigger fires: a trigger that
    /// is off is not counted, and counting stops at the first that fires.
    UntilFired,
}

/// Unique commits reachable from any of `commits` and not from `target`.
/// Merge commits count like any other commit.
pub(super) fn count_commits(git: &Git, target: &str, commits: &[&str]) -> Result<u64> {
    if commits.is_empty() {
        return Ok(0);
    }
    let mut args = vec!["rev-list".to_string(), "--count".to_string()];
    args.extend(commits.iter().map(|commit| commit.to_string()));
    args.push("--not".to_string());
    args.push(target.to_string());
    let stdout = git.run(&args)?;
    Ok(stdout.trim().parse().unwrap_or(0))
}

/// Added plus deleted lines of `commit` against its merge base with
/// `target` (what a PR of the branch would show). Binary files count 0.
/// Renames are detected with git's default threshold, whatever the user's
/// config says. Without a common ancestor the diff is taken against the
/// target itself.
pub(super) fn count_lines(git: &Git, target: &str, commit: &str) -> Result<u64> {
    let numstat = |range: String| {
        git.run([
            "diff",
            "--numstat",
            "-M",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            &range,
            "--",
        ])
    };
    let stdout = match numstat(format!("{target}...{commit}")) {
        Ok(stdout) => stdout,
        Err(_) => numstat(format!("{target}..{commit}"))?,
    };
    let mut total = 0u64;
    for line in stdout.lines() {
        let mut fields = line.split('\t');
        // A binary file shows `-` for both numbers.
        let added = fields
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        let deleted = fields
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        total = total.saturating_add(added).saturating_add(deleted);
    }
    Ok(total)
}

/// Measure `pool` against the triggers. Never fetches, never writes.
pub fn measure(ctx: &Context, pool: Vec<Entry>, how: Measure) -> Result<Progress> {
    let config = &ctx.config.batch;
    let mut progress = Progress {
        pool,
        target: None,
        commits: None,
        lines: None,
        age_seconds: None,
        max_commits: config.max_commits,
        max_lines: config.max_lines,
        max_age_seconds: config.max_age_hours.saturating_mul(3600),
        fired: None,
        notes: Vec::new(),
    };
    // An empty pool never closes a batch, and costs no git call.
    if progress.pool.is_empty() {
        progress.commits = Some(0);
        progress.lines = Some(0);
        if how == Measure::All {
            progress.target = target_ref(ctx)?;
        }
        return Ok(progress);
    }
    let all = how == Measure::All;
    let now = ctx.clock.now();
    let oldest = progress.pool.iter().map(pooled_at).min().unwrap_or(now);
    let age = u64::try_from(now.saturating_sub(oldest)).unwrap_or(0);
    progress.age_seconds = Some(age);

    let need_commits = all || progress.max_commits > 0;
    let need_lines = all || progress.max_lines > 0;
    if need_commits || need_lines {
        progress.target = target_ref(ctx)?;
        if progress.target.is_none() {
            progress.notes.push(format!(
                "the target branch `{}` does not exist here: commits and lines cannot be counted",
                ctx.config.target.branch
            ));
        }
    }
    let git = main_git(ctx);
    let fire = |kind, count, limit| Fired { kind, count, limit };

    // Precedence when several thresholds are reached at the same
    // evaluation: commits, then lines, then time (the order of the plan).
    if let (true, Some(target)) = (need_commits, &progress.target) {
        let commits: Vec<&str> = progress.pool.iter().map(|e| e.commit.as_str()).collect();
        match count_commits(&git, &target.commit, &commits) {
            Ok(count) => {
                progress.commits = Some(count);
                if progress.max_commits > 0 && count >= progress.max_commits {
                    progress.fired = Some(fire(TriggerKind::Commits, count, progress.max_commits));
                }
            }
            Err(err) => progress
                .notes
                .push(format!("cannot count the pooled commits: {err}")),
        }
    }
    if let (true, Some(target)) = (
        need_lines && (all || progress.fired.is_none()),
        &progress.target,
    ) {
        let mut total = Some(0u64);
        for entry in &progress.pool {
            match count_lines(&git, &target.commit, &entry.commit) {
                Ok(lines) => total = total.map(|sum| sum.saturating_add(lines)),
                Err(err) => {
                    progress
                        .notes
                        .push(format!("cannot count the lines of {}: {err}", entry.branch));
                    total = None;
                    break;
                }
            }
        }
        progress.lines = total;
        if let (Some(count), None) = (total, progress.fired) {
            if progress.max_lines > 0 && count >= progress.max_lines {
                progress.fired = Some(fire(TriggerKind::Lines, count, progress.max_lines));
            }
        }
    }
    if progress.fired.is_none() && progress.max_age_seconds > 0 && age >= progress.max_age_seconds {
        progress.fired = Some(fire(TriggerKind::Time, age, progress.max_age_seconds));
    }
    Ok(progress)
}

/// The pool and its progress toward every trigger, for `status`.
pub fn progress(ctx: &Context, queue: &Queue) -> Result<Progress> {
    measure(ctx, candidates(ctx, queue)?, Measure::All)
}

/// The trigger that fires right now, if any. Cheap when the pool is empty
/// (one query, no git).
pub fn evaluate(ctx: &Context, queue: &Queue) -> Result<Progress> {
    measure(ctx, candidates(ctx, queue)?, Measure::UntilFired)
}

/// What an assembly attempt was made of: the target commit and the pooled
/// commits. An automatic trigger does not fire again for a pool that just
/// failed to produce a batch until this changes (or time passes).
pub(super) fn signature(target: Option<&str>, pool: &[Entry]) -> String {
    let mut parts: Vec<String> = pool
        .iter()
        .map(|entry| format!("{}@{}", entry.branch, entry.commit))
        .collect();
    parts.sort();
    format!("{}|{}", target.unwrap_or("-"), parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_short() {
        assert_eq!(duration_text(0), "0s");
        assert_eq!(duration_text(59), "59s");
        assert_eq!(duration_text(60), "1m");
        assert_eq!(duration_text(4320), "1h12m");
        assert_eq!(duration_text(6 * 3600), "6h");
        assert_eq!(duration_text(86_400), "1d");
        assert_eq!(duration_text(86_400 * 2 + 3 * 3600 + 59), "2d3h");
    }

    #[test]
    fn only_job_level_repeatable_reasons_are_tolerable() {
        assert!(tolerable_reason(Some(reason::UNSUPPORTED_RUNNER)));
        assert!(tolerable_reason(Some(reason::MISSING_SECRET)));
        assert!(tolerable_reason(Some(reason::PREFLIGHT_OVERRIDE)));
        assert!(!tolerable_reason(Some(reason::TIMEOUT)));
        assert!(!tolerable_reason(Some(reason::INFRA_DOCKER_UNAVAILABLE)));
        assert!(!tolerable_reason(Some(reason::NO_RESULT)));
        assert!(!tolerable_reason(None));
    }

    #[test]
    fn fired_reads_well() {
        let fired = Fired {
            kind: TriggerKind::Time,
            count: 6 * 3600 + 60,
            limit: 6 * 3600,
        };
        assert_eq!(fired.to_string(), "age 6h1m/6h");
        assert_eq!(
            Fired {
                kind: TriggerKind::Commits,
                count: 21,
                limit: 20
            }
            .to_string(),
            "commits 21/20"
        );
    }
}
