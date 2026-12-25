//! Title and Markdown body of the PRs the tool opens: the batch PR and the
//! regular-path PR of a single branch.
//!
//! Pure functions over plain input structs: the same input always gives
//! the same text, and nothing here reads the repository or the clock.
//!
//! Everything that comes from the repository (branch names, commit
//! subjects, job names, reasons) is untrusted text. It is always rendered
//! as an inline code span, where GitHub interprets nothing: no `@mention`
//! pings anyone, no `#123` links an issue, no HTML or Markdown takes
//! effect, and a `|` cannot break a table.

use std::fmt::Write;

use crate::engine::{JobResult, Verdict};

/// GitHub rejects bodies over 65536 characters; stay clear of it.
const MAX_BODY_CHARS: usize = 60_000;
/// Commits listed per branch before the rest is summarised.
const MAX_COMMITS_LISTED: usize = 100;
/// Longest untrusted text shown in one piece.
const MAX_TEXT_CHARS: usize = 300;
/// Longest PR title.
const MAX_TITLE_CHARS: usize = 120;

/// A PR's title and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrText {
    pub title: String,
    pub body: String,
}

/// One commit of a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLine {
    pub sha: String,
    /// First line of the commit message.
    pub subject: String,
}

/// The local verdict of one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobLine {
    /// Name shown to people.
    pub name: String,
    pub verdict: Verdict,
    /// Why the job is red or unknown.
    pub reason: Option<String>,
    /// The job did not run because of its own condition (`if:`): it is
    /// neither verified nor unverifiable, GitHub evaluates the same
    /// condition. Shown as `skipped`, counted apart.
    pub skipped: bool,
}

impl From<&JobResult> for JobLine {
    fn from(job: &JobResult) -> JobLine {
        JobLine {
            name: job.name.clone(),
            verdict: job.verdict,
            reason: job.reason.clone(),
            skipped: job.status() == crate::engine::JobStatus::Skipped,
        }
    }
}

/// A branch that is part of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchBranch {
    pub name: String,
    /// The commit that was checked and merged.
    pub head: String,
    /// Its commits that are not in the target yet, oldest first.
    pub commits: Vec<CommitLine>,
    /// The branch's own local verdict (green, or unknown when
    /// `batch.unknown_joins_batch` let it in).
    pub verdict: Verdict,
}

/// A job nobody judged locally; GitHub's run is its only check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedJob {
    pub job: String,
    pub reason: String,
    /// The branches it could not be judged on; empty when it concerns the
    /// merged result as a whole.
    pub branches: Vec<String>,
}

/// Why a branch did not make it into the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    /// Its merge into the integration branch conflicted.
    Conflict,
    /// Green alone, red together with the named branches (bisect).
    FailsInCombination { with: Vec<String> },
    /// Held back when the bisect limit was reached.
    BisectLimit,
    /// Anything else, in the caller's words.
    Other(String),
}

/// A branch that was in the pool but is not in this batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedBranch {
    pub name: String,
    pub head: String,
    pub reason: DropReason,
    /// More detail, e.g. the conflicting files or the failing job.
    pub detail: Option<String>,
}

/// What closed the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// `batch.max_commits` was reached.
    Commits {
        count: u64,
        limit: u64,
    },
    /// `batch.max_lines` was reached.
    Lines {
        count: u64,
        limit: u64,
    },
    /// `batch.max_age_hours` was reached by the oldest entry.
    Age {
        hours: u64,
        limit: u64,
    },
    /// `git land go`.
    Manual,
    /// `git land retry` of an earlier batch.
    Retry {
        of_batch: String,
    },
    Other(String),
}

/// Everything the batch PR says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPr {
    pub batch_id: String,
    /// The integration branch, e.g. `land/batch-7`.
    pub head_branch: String,
    /// The branch the batch lands in, e.g. `develop`.
    pub target_branch: String,
    pub trigger: Trigger,
    /// In merge order.
    pub branches: Vec<BatchBranch>,
    /// Per-job verdicts of the final local run on the merged result.
    pub jobs: Vec<JobLine>,
    pub not_verified: Vec<UnverifiedJob>,
    pub dropped: Vec<DroppedBranch>,
}

/// Why a branch travels alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegularReason {
    /// Its local verdict is unknown: at least one job could not be judged.
    UnknownVerdict,
    /// It was part of a batch that failed on GitHub and was split.
    SplitFromBatch { batch_id: String },
    /// It is green on its own, but the final local run on its merge with
    /// the target could not be judged, for reasons no retry changes.
    MergeUnknown {
        /// The commit of the target branch the merge was tried on.
        target_sha: String,
        /// Job name and reason of every job that could not be judged.
        jobs: Vec<(String, String)>,
    },
    /// It is red locally and was sampled to see whether GitHub agrees
    /// (`learning.red_sample_rate`).
    RedSample,
}

/// Everything the regular-path PR of one branch says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegularPr {
    pub branch: String,
    pub head: String,
    pub target_branch: String,
    pub reason: RegularReason,
    /// Oldest first.
    pub commits: Vec<CommitLine>,
    /// Per-job verdicts of the branch's local run.
    pub jobs: Vec<JobLine>,
    /// The label the PR gets (`handoff.regular_label`), if any.
    pub label: Option<String>,
}

// ---- escaping ------------------------------------------------------------

/// One line of plain text: control and invisible formatting characters
/// removed, whitespace collapsed, cut to `max` characters.
fn clean(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        let invisible = matches!(ch,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
        if invisible {
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    if out.chars().count() > max {
        let mut cut: String = out.chars().take(max.saturating_sub(1)).collect();
        cut.truncate(cut.trim_end().len());
        cut.push('…');
        return cut;
    }
    out
}

/// `text` as an inline code span. Inside one GitHub renders the characters
/// as they are, so mentions, issue references, HTML and Markdown are all
/// inert. Backticks in the text are handled with a longer delimiter.
fn code(text: &str) -> String {
    let text = clean(text, MAX_TEXT_CHARS);
    if text.is_empty() {
        return "(empty)".to_string();
    }
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        run = if ch == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    if longest > 0 {
        // Padding keeps a leading or trailing backtick apart from the fence.
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// [`code`] for a table cell: a pipe would end the cell even inside a code
/// span, so it is escaped (GitHub shows `\|` in a cell's code span as `|`).
fn cell(text: &str) -> String {
    code(text).replace('|', "\\|")
}

/// A commit id shortened for display; anything that is not a hex id is
/// not shown at all.
fn short(sha: &str) -> String {
    if sha.is_empty() || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return "(unknown)".to_string();
    }
    format!("`{}`", sha.chars().take(7).collect::<String>())
}

/// Text for the hidden marker comment: nothing that could end the comment.
fn marker_text(text: &str) -> String {
    let mut out: String = text
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-'))
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| code(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A title: one clean line, no longer than GitHub shows comfortably.
fn title(text: &str) -> String {
    clean(text, MAX_TITLE_CHARS)
}

/// Append the marker; cut the body at a line boundary first if it is too
/// long for GitHub.
fn finish(mut body: String, marker: &str) -> String {
    if body.chars().count() > MAX_BODY_CHARS {
        let mut kept = String::new();
        let mut count = 0;
        for line in body.split_inclusive('\n') {
            count += line.chars().count();
            if count > MAX_BODY_CHARS {
                break;
            }
            kept.push_str(line);
        }
        kept.push_str("\n_Cut short by git land: the full text is too long for a PR body._\n");
        body = kept;
    }
    let _ = write!(body, "\n<!-- git-land:{marker} -->\n");
    body
}

fn commit_lines(out: &mut String, commits: &[CommitLine]) {
    if commits.is_empty() {
        out.push_str("- (no commits listed)\n");
        return;
    }
    for commit in commits.iter().take(MAX_COMMITS_LISTED) {
        let _ = writeln!(out, "- {} {}", short(&commit.sha), code(&commit.subject));
    }
    if commits.len() > MAX_COMMITS_LISTED {
        let rest = commits.len() - MAX_COMMITS_LISTED;
        let _ = writeln!(
            out,
            "- … and {rest} more {}",
            if rest == 1 { "commit" } else { "commits" }
        );
    }
}

fn job_table(out: &mut String, jobs: &[JobLine]) {
    out.push_str("| Job | Local verdict | Reason |\n|---|---|---|\n");
    for job in jobs {
        let reason = match (&job.reason, job.verdict) {
            (Some(reason), _) if !clean(reason, MAX_TEXT_CHARS).is_empty() => cell(reason),
            (_, Verdict::Green) => String::new(),
            // Every unknown and red should carry one; say so when it does not.
            _ => "(no reason recorded)".to_string(),
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            cell(&job.name),
            if job.skipped {
                "skipped".to_string()
            } else {
                job.verdict.to_string()
            },
            reason
        );
    }
}

/// The jobs that did not run because of their own condition, when there
/// are any: not a gap in the local check, GitHub skips or runs them by the
/// same condition.
fn skipped_section(out: &mut String, jobs: &[JobLine]) {
    let skipped: Vec<&JobLine> = jobs.iter().filter(|job| job.skipped).collect();
    if skipped.is_empty() {
        return;
    }
    out.push_str(
        "\n## Skipped locally by their own condition\n\nNot a gap in the local check: GitHub will evaluate the same condition.\n\n",
    );
    for job in skipped {
        let _ = write!(out, "- {}", code(&job.name));
        if let Some(reason) = job
            .reason
            .as_deref()
            .filter(|reason| !clean(reason, MAX_TEXT_CHARS).is_empty())
        {
            let _ = write!(out, ": {}", code(reason));
        }
        out.push('\n');
    }
}

fn count_verdicts(jobs: &[JobLine]) -> String {
    let count = |wanted: Verdict| {
        jobs.iter()
            .filter(|job| !job.skipped && job.verdict == wanted)
            .count()
    };
    let mut parts = vec![format!("{} green", count(Verdict::Green))];
    for (verdict, word) in [(Verdict::Red, "red"), (Verdict::Unknown, "unknown")] {
        if count(verdict) > 0 {
            parts.push(format!("{} {word}", count(verdict)));
        }
    }
    let skipped = jobs.iter().filter(|job| job.skipped).count();
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    parts.join(", ")
}

// ---- batch PR ------------------------------------------------------------

fn trigger_text(trigger: &Trigger) -> String {
    match trigger {
        Trigger::Commits { count, limit } => {
            format!("commit limit ({count} commits, limit {limit})")
        }
        Trigger::Lines { count, limit } => {
            format!("line limit ({count} changed lines, limit {limit})")
        }
        Trigger::Age { hours, limit } => {
            format!("age limit (oldest entry waited {hours} h, limit {limit} h)")
        }
        Trigger::Manual => "`git land go`".to_string(),
        Trigger::Retry { of_batch } => format!("`git land retry` of batch {}", code(of_batch)),
        Trigger::Other(text) => code(text),
    }
}

fn drop_text(reason: &DropReason) -> String {
    match reason {
        DropReason::Conflict => "merge conflict with the batch".to_string(),
        DropReason::FailsInCombination { with } if with.is_empty() => {
            "fails in combination with the rest of the batch".to_string()
        }
        DropReason::FailsInCombination { with } => {
            format!("fails in combination with {}", list(with))
        }
        DropReason::BisectLimit => "held back: the bisect limit was reached".to_string(),
        DropReason::Other(text) => code(text),
    }
}

/// Title and body of the PR for a ready batch.
pub fn batch_pr(input: &BatchPr) -> PrText {
    let commits: usize = input.branches.iter().map(|b| b.commits.len()).sum();
    let title = title(&format!(
        "land batch {}: {}, {}",
        input.batch_id,
        plural(input.branches.len(), "branch", "branches"),
        plural(commits, "commit", "commits"),
    ));

    let mut out = String::new();
    let _ = writeln!(
        out,
        "Assembled by `git land`. Every branch below was checked locally with `act` on its own, \
         then merged into {} and the merged result was checked once more. \
         GitHub's run on this PR is the final check.\n",
        code(&input.head_branch)
    );
    let _ = writeln!(out, "- **Batch:** {}", code(&input.batch_id));
    let _ = writeln!(out, "- **Target:** {}", code(&input.target_branch));
    let _ = writeln!(out, "- **Closed by:** {}", trigger_text(&input.trigger));
    let _ = writeln!(
        out,
        "- **Final local run:** {}",
        if input.jobs.is_empty() {
            "no job results recorded".to_string()
        } else {
            count_verdicts(&input.jobs)
        }
    );
    let _ = writeln!(
        out,
        "- **Not verified locally:** {}",
        if input.not_verified.is_empty() {
            "nothing".to_string()
        } else {
            plural(input.not_verified.len(), "job", "jobs")
        }
    );
    let _ = writeln!(
        out,
        "- **Dropped:** {}",
        if input.dropped.is_empty() {
            "nothing".to_string()
        } else {
            plural(input.dropped.len(), "branch", "branches")
        }
    );

    let _ = writeln!(out, "\n## Branches ({})\n", input.branches.len());
    if input.branches.is_empty() {
        out.push_str("None.\n");
    }
    for (index, branch) in input.branches.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "**{}** at {}, locally {}, {}",
            code(&branch.name),
            short(&branch.head),
            branch.verdict,
            plural(branch.commits.len(), "commit", "commits")
        );
        out.push('\n');
        commit_lines(&mut out, &branch.commits);
    }

    out.push_str("\n## Local verdict per job (merged result)\n\n");
    if input.jobs.is_empty() {
        out.push_str("No job results recorded.\n");
    } else {
        job_table(&mut out, &input.jobs);
    }

    out.push_str("\n## Not verified locally\n\n");
    if input.not_verified.is_empty() {
        out.push_str("Nothing: every job has a local verdict.\n");
    } else {
        out.push_str("GitHub's run is the only check for these jobs:\n\n");
        for job in &input.not_verified {
            let _ = write!(out, "- {}: {}", code(&job.job), code(&job.reason));
            if !job.branches.is_empty() {
                let _ = write!(out, " (on {})", list(&job.branches));
            }
            out.push('\n');
        }
    }

    skipped_section(&mut out, &input.jobs);

    out.push_str("\n## Dropped from this batch\n\n");
    if input.dropped.is_empty() {
        out.push_str("Nothing.\n");
    } else {
        out.push_str("Held locally and not part of this PR:\n\n");
        for dropped in &input.dropped {
            let _ = write!(
                out,
                "- {} at {}: {}",
                code(&dropped.name),
                short(&dropped.head),
                drop_text(&dropped.reason)
            );
            if let Some(detail) = &dropped.detail {
                let _ = write!(out, " ({})", code(detail));
            }
            out.push('\n');
        }
    }

    PrText {
        title,
        body: finish(out, &format!("batch:{}", marker_text(&input.batch_id))),
    }
}

// ---- regular PR ----------------------------------------------------------

/// Title and body of the PR for one branch on the regular path.
pub fn regular_pr(input: &RegularPr) -> PrText {
    let title = match input.commits.as_slice() {
        [only] if !clean(&only.subject, MAX_TITLE_CHARS).is_empty() => {
            title(&format!("{}: {}", input.branch, only.subject))
        }
        commits => title(&format!(
            "{} ({})",
            input.branch,
            plural(commits.len(), "commit", "commits")
        )),
    };

    let unknown: Vec<&JobLine> = input
        .jobs
        .iter()
        .filter(|job| !job.skipped && job.verdict == Verdict::Unknown)
        .collect();
    let mut out = String::new();
    let why = match &input.reason {
        RegularReason::UnknownVerdict => {
            "Sent by `git land` on its own instead of in a batch, because its local check \
             could not judge every job. Nothing here was verified locally unless the table \
             below says green. GitHub's run on this PR is the check that counts."
                .to_string()
        }
        RegularReason::SplitFromBatch { batch_id } => format!(
            "Sent by `git land` on its own instead of in a batch: batch {} was green locally \
             but failed on GitHub and was split, so each of its branches is judged by GitHub \
             separately.",
            code(batch_id)
        ),
        RegularReason::MergeUnknown { target_sha, jobs } => format!(
            "Sent by `git land` on its own instead of in a batch: this branch is green on its \
             own; the merge with {} at {} could not be judged locally: {}. GitHub's run on \
             this PR is the check for that.",
            code(&input.target_branch),
            short(target_sha),
            if jobs.is_empty() {
                "no job could be judged".to_string()
            } else {
                jobs.iter()
                    .map(|(job, reason)| format!("{} ({})", code(job), code(reason)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ),
        RegularReason::RedSample => {
            "Sent by `git land` on its own instead of in a batch: this branch is red locally \
             and was sampled to see whether GitHub agrees. Expect this PR to fail; if it \
             passes, the local check was wrong."
                .to_string()
        }
    };
    let _ = writeln!(out, "{why}\n");
    let _ = writeln!(
        out,
        "- **Branch:** {} at {}",
        code(&input.branch),
        short(&input.head)
    );
    let _ = writeln!(out, "- **Target:** {}", code(&input.target_branch));
    let _ = writeln!(
        out,
        "- **Why not in a batch:** {}",
        match &input.reason {
            RegularReason::UnknownVerdict if unknown.is_empty() =>
                "local verdict unknown".to_string(),
            RegularReason::UnknownVerdict => format!(
                "local verdict unknown ({} could not be judged)",
                plural(unknown.len(), "job", "jobs")
            ),
            RegularReason::SplitFromBatch { batch_id } =>
                format!("split from failed batch {}", code(batch_id)),
            RegularReason::MergeUnknown { jobs, .. } => format!(
                "green on its own; the merged result could not be judged locally ({})",
                plural(jobs.len(), "job", "jobs")
            ),
            RegularReason::RedSample => "red locally, sent as a sample".to_string(),
        }
    );
    if let Some(label) = &input.label {
        let _ = writeln!(out, "- **Label:** {}", code(label));
    }

    out.push_str("\n## Not judged locally\n\n");
    if unknown.is_empty() {
        out.push_str("No job is recorded as unknown.\n");
    } else {
        for job in &unknown {
            let reason = job
                .reason
                .as_deref()
                .filter(|reason| !clean(reason, MAX_TEXT_CHARS).is_empty())
                .map(code)
                .unwrap_or_else(|| "(no reason recorded)".to_string());
            let _ = writeln!(out, "- {}: {}", code(&job.name), reason);
        }
    }

    out.push_str("\n## Local verdict per job\n\n");
    if input.jobs.is_empty() {
        out.push_str("No job results recorded.\n");
    } else {
        job_table(&mut out, &input.jobs);
    }

    let _ = writeln!(out, "\n## Commits ({})\n", input.commits.len());
    commit_lines(&mut out, &input.commits);

    PrText {
        title,
        body: finish(out, &format!("regular:{}", marker_text(&input.branch))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(sha: &str, subject: &str) -> CommitLine {
        CommitLine {
            sha: sha.to_string(),
            subject: subject.to_string(),
        }
    }

    fn job(name: &str, verdict: Verdict, reason: Option<&str>) -> JobLine {
        JobLine {
            name: name.to_string(),
            verdict,
            reason: reason.map(str::to_string),
            skipped: false,
        }
    }

    fn batch() -> BatchPr {
        BatchPr {
            batch_id: "7".to_string(),
            head_branch: "land/batch-7".to_string(),
            target_branch: "develop".to_string(),
            trigger: Trigger::Commits { count: 3, limit: 3 },
            branches: vec![
                BatchBranch {
                    name: "agent/ok-1".to_string(),
                    head: "1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                    commits: vec![
                        commit("1010101aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "Add parser"),
                        commit("1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "Test parser"),
                    ],
                    verdict: Verdict::Green,
                },
                BatchBranch {
                    name: "agent/ok-2".to_string(),
                    head: "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                    commits: vec![commit(
                        "2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "Fix typo",
                    )],
                    verdict: Verdict::Unknown,
                },
            ],
            jobs: vec![
                job("lint", Verdict::Green, None),
                job("test", Verdict::Green, None),
                job(
                    "deploy",
                    Verdict::Unknown,
                    Some("needs secret DEPLOY_KEY, which is not set locally"),
                ),
            ],
            not_verified: vec![UnverifiedJob {
                job: "deploy".to_string(),
                reason: "needs secret DEPLOY_KEY, which is not set locally".to_string(),
                branches: vec!["agent/ok-2".to_string()],
            }],
            dropped: vec![
                DroppedBranch {
                    name: "agent/conflict-b".to_string(),
                    head: "3333333ccccccccccccccccccccccccccccccccc".to_string(),
                    reason: DropReason::Conflict,
                    detail: Some("src/lib.rs".to_string()),
                },
                DroppedBranch {
                    name: "agent/clash-b".to_string(),
                    head: "4444444ddddddddddddddddddddddddddddddddd".to_string(),
                    reason: DropReason::FailsInCombination {
                        with: vec!["agent/ok-1".to_string(), "agent/ok-2".to_string()],
                    },
                    detail: None,
                },
            ],
        }
    }

    #[test]
    fn batch_snapshot() {
        let text = batch_pr(&batch());
        assert_eq!(text.title, "land batch 7: 2 branches, 3 commits");
        let expected = "\
Assembled by `git land`. Every branch below was checked locally with `act` on its own, then merged into `land/batch-7` and the merged result was checked once more. GitHub's run on this PR is the final check.

- **Batch:** `7`
- **Target:** `develop`
- **Closed by:** commit limit (3 commits, limit 3)
- **Final local run:** 2 green, 1 unknown
- **Not verified locally:** 1 job
- **Dropped:** 2 branches

## Branches (2)

**`agent/ok-1`** at `1111111`, locally green, 2 commits

- `1010101` `Add parser`
- `1111111` `Test parser`

**`agent/ok-2`** at `2222222`, locally unknown, 1 commit

- `2222222` `Fix typo`

## Local verdict per job (merged result)

| Job | Local verdict | Reason |
|---|---|---|
| `lint` | green |  |
| `test` | green |  |
| `deploy` | unknown | `needs secret DEPLOY_KEY, which is not set locally` |

## Not verified locally

GitHub's run is the only check for these jobs:

- `deploy`: `needs secret DEPLOY_KEY, which is not set locally` (on `agent/ok-2`)

## Dropped from this batch

Held locally and not part of this PR:

- `agent/conflict-b` at `3333333`: merge conflict with the batch (`src/lib.rs`)
- `agent/clash-b` at `4444444`: fails in combination with `agent/ok-1`, `agent/ok-2`

<!-- git-land:batch:7 -->
";
        assert_eq!(text.body, expected, "\n{}", text.body);
    }

    #[test]
    fn minimal_batch_snapshot() {
        let text = batch_pr(&BatchPr {
            batch_id: "1".to_string(),
            head_branch: "land/batch-1".to_string(),
            target_branch: "develop".to_string(),
            trigger: Trigger::Manual,
            branches: vec![BatchBranch {
                name: "agent/a".to_string(),
                head: "abcdef0123".to_string(),
                commits: vec![commit("abcdef0123", "One change")],
                verdict: Verdict::Green,
            }],
            jobs: vec![job("check", Verdict::Green, None)],
            not_verified: vec![],
            dropped: vec![],
        });
        assert_eq!(text.title, "land batch 1: 1 branch, 1 commit");
        let expected = "\
Assembled by `git land`. Every branch below was checked locally with `act` on its own, then merged into `land/batch-1` and the merged result was checked once more. GitHub's run on this PR is the final check.

- **Batch:** `1`
- **Target:** `develop`
- **Closed by:** `git land go`
- **Final local run:** 1 green
- **Not verified locally:** nothing
- **Dropped:** nothing

## Branches (1)

**`agent/a`** at `abcdef0`, locally green, 1 commit

- `abcdef0` `One change`

## Local verdict per job (merged result)

| Job | Local verdict | Reason |
|---|---|---|
| `check` | green |  |

## Not verified locally

Nothing: every job has a local verdict.

## Dropped from this batch

Nothing.

<!-- git-land:batch:1 -->
";
        assert_eq!(text.body, expected, "\n{}", text.body);
    }

    #[test]
    fn regular_snapshot() {
        let text = regular_pr(&RegularPr {
            branch: "agent/needs-github".to_string(),
            head: "5555555eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string(),
            target_branch: "develop".to_string(),
            reason: RegularReason::UnknownVerdict,
            commits: vec![commit(
                "5555555eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "Sign the macOS build",
            )],
            jobs: vec![
                job("lint", Verdict::Green, None),
                job(
                    "build-mac",
                    Verdict::Unknown,
                    Some("runs-on macos-latest: act has no such runner"),
                ),
                job("notarize", Verdict::Unknown, None),
            ],
            label: Some("land:unverified-locally".to_string()),
        });
        assert_eq!(text.title, "agent/needs-github: Sign the macOS build");
        let expected = "\
Sent by `git land` on its own instead of in a batch, because its local check could not judge every job. Nothing here was verified locally unless the table below says green. GitHub's run on this PR is the check that counts.

- **Branch:** `agent/needs-github` at `5555555`
- **Target:** `develop`
- **Why not in a batch:** local verdict unknown (2 jobs could not be judged)
- **Label:** `land:unverified-locally`

## Not judged locally

- `build-mac`: `runs-on macos-latest: act has no such runner`
- `notarize`: (no reason recorded)

## Local verdict per job

| Job | Local verdict | Reason |
|---|---|---|
| `lint` | green |  |
| `build-mac` | unknown | `runs-on macos-latest: act has no such runner` |
| `notarize` | unknown | (no reason recorded) |

## Commits (1)

- `5555555` `Sign the macOS build`

<!-- git-land:regular:agent/needs-github -->
";
        assert_eq!(text.body, expected, "\n{}", text.body);
    }

    #[test]
    fn regular_reasons_are_stated() {
        let mut input = RegularPr {
            branch: "agent/x".to_string(),
            head: "abc1234".to_string(),
            target_branch: "develop".to_string(),
            reason: RegularReason::SplitFromBatch {
                batch_id: "7".to_string(),
            },
            commits: vec![commit("abc1234", "a"), commit("abc1235", "b")],
            jobs: vec![],
            label: None,
        };
        let split = regular_pr(&input);
        assert_eq!(split.title, "agent/x (2 commits)");
        assert!(split
            .body
            .contains("batch `7` was green locally but failed on GitHub"));
        assert!(split
            .body
            .contains("- **Why not in a batch:** split from failed batch `7`"));
        assert!(!split.body.contains("**Label:**"));
        assert!(split.body.contains("No job is recorded as unknown."));

        input.reason = RegularReason::RedSample;
        let sample = regular_pr(&input);
        assert!(sample.body.contains("red locally"), "{}", sample.body);
    }

    /// Text straight from a repository must not be able to do anything.
    #[test]
    fn hostile_text_is_neutralised() {
        let subject = "Fix | pipe `tick` @octocat #12 <script>alert(1)</script> **bold** [x](http://evil) <!-- c -->";
        let mut input = batch();
        input.branches[0].name = "agent/@team|x".to_string();
        input.branches[0].commits = vec![
            commit("1010101", subject),
            commit("zzzz;rm -rf", "``` fence\nsecond line\r\n\tthird"),
            commit("1010103", "ends with `"),
            commit("1010104", "@everyone"),
            commit("1010105", " \u{202E}\u{200B} "),
        ];
        input.jobs = vec![job(
            "build | @admin",
            Verdict::Unknown,
            Some("needs `secret` | @owner\n| injected | row |"),
        )];
        input.not_verified[0].job = "deploy @ops".to_string();
        input.dropped[0].detail = Some("a|b @dev".to_string());
        input.batch_id = "7 --> <b>@x</b>".to_string();
        let text = batch_pr(&input);

        // Every @ and every < sits inside a code span.
        for (index, _) in text.body.match_indices(['@', '<']) {
            if text.body[index..].starts_with("<!-- git-land:") {
                continue;
            }
            let line_start = text.body[..index].rfind('\n').map_or(0, |at| at + 1);
            let before = &text.body[line_start..index];
            assert!(
                inside_code_span(before),
                "not in a code span: {:?}",
                text.body[line_start..].lines().next().unwrap_or_default()
            );
        }
        // No line break from a subject, so nothing can start a new block.
        assert!(
            text.body
                .contains("- (unknown) ```` ``` fence second line third ````"),
            "{}",
            text.body
        );
        assert!(
            text.body.contains("- `1010103` `` ends with ` ``"),
            "{}",
            text.body
        );
        assert!(
            text.body.contains("- `1010104` `@everyone`"),
            "{}",
            text.body
        );
        assert!(text.body.contains("- `1010105` (empty)"), "{}", text.body);
        // Pipes in a table row are escaped, so the row keeps three cells.
        let row = text
            .body
            .lines()
            .find(|line| line.starts_with("| `build"))
            .unwrap();
        assert_eq!(
            row,
            "| `build \\| @admin` | unknown | `` needs `secret` \\| @owner \\| injected \\| row \\| `` |"
        );
        assert_eq!(unescaped_pipes(row), 4);
        // The marker cannot be closed early, and the comment stays one.
        assert!(
            text.body.ends_with("\n<!-- git-land:batch:7-bx/b -->\n"),
            "{}",
            text.body
        );
        assert_eq!(
            text.body.matches("-->").count(),
            3,
            "the marker's own, plus two inside code spans (batch id, subject)"
        );
        // The title is one line.
        assert_eq!(text.title.lines().count(), 1);
    }

    fn inside_code_span(before: &str) -> bool {
        // An odd number of backtick runs before the position means a span
        // is open there.
        let mut runs = 0;
        let mut in_run = false;
        for ch in before.chars() {
            if ch == '`' {
                if !in_run {
                    runs += 1;
                }
                in_run = true;
            } else {
                in_run = false;
            }
        }
        runs % 2 == 1
    }

    fn unescaped_pipes(row: &str) -> usize {
        let bytes = row.as_bytes();
        (0..bytes.len())
            .filter(|&i| bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\'))
            .count()
    }

    #[test]
    fn regular_title_is_cleaned_and_bounded() {
        let long = "x".repeat(500);
        let text = regular_pr(&RegularPr {
            branch: "agent/x".to_string(),
            head: "abc".to_string(),
            target_branch: "develop".to_string(),
            reason: RegularReason::UnknownVerdict,
            commits: vec![commit("abc", &format!("line one\nline two {long}"))],
            jobs: vec![],
            label: None,
        });
        assert!(text.title.starts_with("agent/x: line one line two xxx"));
        assert_eq!(text.title.chars().count(), 120);
        assert!(text.title.ends_with('…'));
    }

    #[test]
    fn output_is_deterministic_and_bounded() {
        assert_eq!(batch_pr(&batch()), batch_pr(&batch()));
        let mut big = batch();
        big.branches = (0..400)
            .map(|i| BatchBranch {
                name: format!("agent/branch-{i}"),
                head: format!("{i:040x}"),
                commits: (0..150)
                    .map(|c| commit(&format!("{c:040x}"), &"long subject ".repeat(30)))
                    .collect(),
                verdict: Verdict::Green,
            })
            .collect();
        let text = batch_pr(&big);
        assert!(text.body.chars().count() < 65_536);
        assert!(text.body.contains("- … and 50 more commits"));
        assert!(text.body.contains("Cut short by git land"));
        assert!(text.body.ends_with("<!-- git-land:batch:7 -->\n"));
    }

    #[test]
    fn job_lines_come_from_engine_results() {
        let result = JobResult {
            job_id: "ci.yml/test".to_string(),
            name: "test".to_string(),
            verdict: Verdict::Red,
            reason: Some("step failed".to_string()),
            failed_step: Some("cargo test".to_string()),
            duration_ms: 5,
        };
        assert_eq!(
            JobLine::from(&result),
            job("test", Verdict::Red, Some("step failed"))
        );
    }
}
