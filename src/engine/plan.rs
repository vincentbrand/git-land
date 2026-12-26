//! Preflight: from the workflow files and the machine's settings alone,
//! list the jobs `act` is expected to run for the event and mark the ones
//! whose local result could not be trusted. Preflight only ever produces
//! unknown. It never produces green.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::IfSkipped;
use crate::context::Context;
use crate::error::{Error, Result};

use super::reason;
use super::workflow::{self, Job, Matrix, Refs, RunsOn, Workflow};

/// A reason category plus the sentence shown to people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub code: &'static str,
    pub text: String,
}

impl Reason {
    pub fn new(code: &'static str, text: impl Into<String>) -> Reason {
        Reason {
            code,
            text: text.into(),
        }
    }
}

/// Everything outside the commit that changes what a check answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub event: String,
    /// Workflow directory, relative to the checkout.
    pub workflows_dir: String,
    /// Runner label (lower case) → image: `act.platforms` over the `-P`
    /// entries of the actrc files. All of it is passed to `act`.
    pub platforms: BTreeMap<String, String>,
    /// Names (upper case) of the secrets and variables the machine has.
    pub secrets: BTreeSet<String>,
    pub vars: BTreeSet<String>,
    pub secrets_file: Option<PathBuf>,
    pub vars_file: Option<PathBuf>,
    pub pass_github_token: bool,
    pub if_skipped: IfSkipped,
    /// `act.not_local`: job keys (`ci.yml/test`) or plain job ids.
    pub not_local: Vec<String>,
    pub pull: bool,
    /// An actrc line that could change which jobs run or what they see.
    pub actrc_problem: Option<String>,
    /// Text of the user-level actrc files, for the cache key.
    pub user_actrc: String,
    /// Base branch of the generated event payload.
    pub base_ref: String,
    /// `owner/name` of the repository on GitHub, from the URL of the
    /// target remote; `None` when that URL does not name one. Given to
    /// act as `github.repository` and written into the event payload.
    pub repository: Option<String>,
    /// The commit that is checked (`pull_request.head.sha`).
    pub head_sha: Option<String>,
    /// The tip of the target branch as this repository knows it
    /// (`pull_request.base.sha`).
    pub base_sha: Option<String>,
}

/// actrc flags that do not change which jobs run or what they see.
const ACTRC_HARMLESS: &[&str] = &[
    "-P",
    "--platform",
    "--pull",
    "--rm",
    "--json",
    "--action-offline-mode",
    "--container-architecture",
    "--use-new-action-cache",
];

impl Settings {
    /// Settings for a check running in `workdir`. Reads the actrc files
    /// (`act` reads them too) and the names in the secret and variable
    /// files; never the values.
    pub fn resolve(ctx: &Context, workdir: &Path) -> Result<Settings> {
        let act = &ctx.config.act;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let user_files = user_actrc_files();
        let mut platforms = BTreeMap::new();
        let mut actrc_problem = None;
        let mut user_actrc = String::new();
        let repo_actrc = workdir.join(".actrc");
        for file in user_files.iter().chain([&repo_actrc]) {
            let Some(text) = read_optional(file)? else {
                continue;
            };
            if file != &repo_actrc {
                user_actrc.push_str(&text);
                user_actrc.push('\n');
            }
            if let Err(problem) = parse_actrc(&text, &mut platforms) {
                actrc_problem.get_or_insert(format!("{}: {problem}", file.display()));
            }
        }
        for (label, image) in &act.platforms {
            platforms.insert(label.to_lowercase(), image.clone());
        }

        let secrets_file = configured_file(ctx, &act.secrets_file, home.as_deref());
        let vars_file = configured_file(ctx, &act.vars_file, home.as_deref());
        // Without an explicit file act reads these from the checkout.
        let secrets = names_in(
            secrets_file.as_deref(),
            &workdir.join(".secrets"),
            "act.secrets_file",
        )?;
        let vars = names_in(
            vars_file.as_deref(),
            &workdir.join(".vars"),
            "act.vars_file",
        )?;
        Ok(Settings {
            event: act.event.clone(),
            workflows_dir: act.workflows.clone(),
            platforms,
            secrets,
            vars,
            secrets_file,
            vars_file,
            pass_github_token: act.pass_github_token,
            if_skipped: act.if_skipped,
            not_local: act.not_local.clone(),
            pull: act.pull,
            actrc_problem,
            user_actrc,
            base_ref: ctx.config.target.branch.clone(),
            repository: repository_slug(ctx),
            head_sha: ctx.git_in(workdir).rev_parse("HEAD^{commit}").ok(),
            base_sha: base_sha(ctx),
        })
    }

    /// True when jobs get a GitHub token: act's own, or one from the
    /// secrets file.
    pub fn has_github_token(&self) -> bool {
        self.pass_github_token || self.secrets.contains("GITHUB_TOKEN")
    }
}

/// `owner/name` of the target remote when its URL names a repository on
/// a Git host (`https://host/owner/name(.git)`, `git@host:owner/name`,
/// `ssh://git@host/owner/name`). A local path or anything else: `None`.
pub fn repository_slug(ctx: &Context) -> Option<String> {
    let output = ctx
        .git()
        .run_unchecked(["remote", "get-url", "--", &ctx.config.target.remote])
        .ok()?;
    if !output.success() {
        return None;
    }
    slug_of_url(output.stdout.lines().next()?.trim())
}

pub(crate) fn slug_of_url(url: &str) -> Option<String> {
    let path = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (host, path) = rest.split_once('/')?;
        if host.is_empty() {
            return None;
        }
        path
    } else {
        // scp-like: [user@]host:owner/name
        let (host, path) = url.split_once(':')?;
        if host.is_empty() || host.contains('/') || path.starts_with('/') {
            return None;
        }
        path
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (plain(owner) && plain(name)).then(|| format!("{owner}/{name}"))
}

/// The target branch's tip: the remote-tracking ref, else the local
/// branch.
pub(crate) fn base_sha(ctx: &Context) -> Option<String> {
    let target = &ctx.config.target;
    let git = ctx.git();
    [
        format!(
            "refs/remotes/{}/{}^{{commit}}",
            target.remote, target.branch
        ),
        format!("refs/heads/{}^{{commit}}", target.branch),
    ]
    .iter()
    .find_map(|rev| git.rev_parse(rev).ok())
}

/// Where act looks for a user-level actrc. A superset is fine: every
/// entry found is passed to act explicitly.
fn user_actrc_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        files.push(PathBuf::from(xdg).join("act/actrc"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        files.push(home.join("Library/Application Support/act/actrc"));
        files.push(home.join(".config/act/actrc"));
        files.push(home.join(".actrc"));
    }
    files
}

/// The text of the user-level actrc files (part of the cache key; the
/// repository's own `.actrc` is part of the tree).
pub fn user_actrc_text() -> Result<String> {
    let mut text = String::new();
    for file in user_actrc_files() {
        if let Some(content) = read_optional(&file)? {
            text.push_str(&content);
            text.push('\n');
        }
    }
    Ok(text)
}

/// A configured secrets or variables file as an absolute path.
pub fn configured_path(ctx: &Context, configured: &str) -> Option<PathBuf> {
    configured_file(
        ctx,
        configured,
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(Error::path("read", path, err)),
    }
}

fn configured_file(ctx: &Context, configured: &str, home: Option<&Path>) -> Option<PathBuf> {
    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    if let (Some(rest), Some(home)) = (configured.strip_prefix("~/"), home) {
        return Some(home.join(rest));
    }
    let path = Path::new(configured);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        ctx.repo.worktree_root.join(path)
    })
}

/// The names defined in a `NAME=value` file. Values are never kept.
fn names_in(configured: Option<&Path>, default: &Path, key: &str) -> Result<BTreeSet<String>> {
    let text = match configured {
        Some(path) => read_optional(path)?
            .ok_or_else(|| Error::Config(format!("{key}: {} does not exist", path.display())))?,
        None => read_optional(default)?.unwrap_or_default(),
    };
    Ok(env_file_names(&text))
}

pub(crate) fn env_file_names(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(name, _)| {
            name.trim()
                .trim_start_matches("export ")
                .trim()
                .to_ascii_uppercase()
        })
        .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace))
        .collect()
}

/// Read one actrc file the way act does: one flag per line, split from its
/// value at the first whitespace. `-P` entries go into `platforms`; a flag
/// that is not known to be harmless is an error.
pub(crate) fn parse_actrc(
    text: &str,
    platforms: &mut BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    let mut problem = None;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (flag, value) = match line.split_once(char::is_whitespace) {
            Some((flag, value)) => (flag, Some(value.trim())),
            None => (line, None),
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, inline)) => (name, Some(inline)),
            None => (flag, None),
        };
        if !ACTRC_HARMLESS.contains(&name) {
            problem.get_or_insert(format!(
                "flag `{name}` may change which jobs run or what they see"
            ));
            continue;
        }
        if name == "-P" || name == "--platform" {
            match inline.or(value).and_then(|entry| entry.split_once('=')) {
                Some((label, image)) if !label.is_empty() && !image.trim().is_empty() => {
                    platforms.insert(label.to_lowercase(), image.trim().to_string());
                }
                _ => {
                    problem.get_or_insert(format!("`{line}` is not `-P <label>=<image>`"));
                }
            }
        }
    }
    problem.map_or(Ok(()), Err)
}

/// How many legs a job has in `act`'s output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Legs {
    /// No matrix: exactly one, with an empty `matrix`.
    One,
    /// A matrix written out in the file.
    Count(usize),
    /// A matrix whose size the file does not tell.
    Unknown,
}

/// One job as `act` prints it. A reusable-workflow call has one leaf per
/// job of the called file; every other job has exactly one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    /// What precedes `/<job name>` in act's `job` field.
    pub prefix: String,
    pub job_id: String,
    pub name: String,
    /// False when the name holds an expression, which act expands.
    pub name_is_literal: bool,
    pub legs: Legs,
    /// Ids of sibling leaves this one needs (inside a called workflow).
    pub needs: Vec<String>,
    pub has_if: bool,
    /// A preflight rule hit this job of a called workflow itself.
    pub flagged: bool,
}

impl Leaf {
    /// Does a line of act's output belong to this leaf?
    pub fn matches(&self, job_label: &str, job_id: &str) -> bool {
        if job_id != self.job_id {
            return false;
        }
        let Some(rest) = job_label
            .trim()
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        if !self.name_is_literal {
            return true;
        }
        match rest.strip_prefix(self.name.trim()) {
            Some("") => true,
            // Matrix legs are numbered: `<name>-<n>`.
            Some(suffix) => suffix
                .strip_prefix('-')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            None => false,
        }
    }
}

/// A job of a workflow that listens to the event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedJob {
    /// `<workflow file>/<job id>`; the `job_id` of the result.
    pub key: String,
    pub file: String,
    pub id: String,
    /// `<workflow name> / <job name>`.
    pub display: String,
    /// Keys of the jobs this one needs.
    pub needs: Vec<String>,
    pub if_expr: Option<String>,
    /// Why a local "false" of the job's `if:` would prove nothing.
    pub if_untrusted: Option<String>,
    /// The job's own line group (also for a reusable-workflow call).
    pub own: Leaf,
    /// What must be green for the job to be green.
    pub leaves: Vec<Leaf>,
    pub reusable: bool,
    /// Set when the job cannot be judged locally whatever act prints.
    pub preflight: Option<Reason>,
    /// The preflight hit concerns the job as a whole. False when it comes
    /// from single jobs of a called workflow ([`Leaf::flagged`]): a step
    /// that really failed in one of the other jobs still makes the call
    /// red.
    pub own_flagged: bool,
    /// A step runs a git command that needs older commits.
    pub reads_history: bool,
}

/// The jobs expected for the event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub jobs: Vec<PlannedJob>,
    /// Why there is nothing to run although nothing is wrong with a job,
    /// e.g. no workflow listens to the event.
    pub empty_reason: Option<Reason>,
    /// A job looks at the commit history: its result does not belong to
    /// the tree alone and must not be reused for another commit.
    pub reads_history: bool,
}

/// Read the workflow directory of `workdir` and plan the check.
pub fn plan(workdir: &Path, settings: &Settings) -> Result<Plan> {
    let dir = workdir.join(&settings.workflows_dir);
    let mut files: Vec<(String, String)> = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|err| Error::path("read", &dir, err))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                if !(name.ends_with(".yml") || name.ends_with(".yaml")) || !path.is_file() {
                    continue;
                }
                let bytes = std::fs::read(&path).map_err(|err| Error::path("read", &path, err))?;
                files.push((name, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(err) => return Err(Error::path("read", &dir, err)),
    }
    files.sort();
    let read_callee = |path: &str| -> Option<String> {
        let relative = path.strip_prefix("./")?;
        if relative.split('/').any(|part| part == "..") {
            return None;
        }
        std::fs::read(workdir.join(relative))
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    };
    Ok(plan_files(&files, settings, &read_callee))
}

/// [`plan`] over file contents: `(file name, text)` of every workflow
/// file, and a reader for `uses: ./path` targets.
pub fn plan_files(
    files: &[(String, String)],
    settings: &Settings,
    read_callee: &dyn Fn(&str) -> Option<String>,
) -> Plan {
    let mut workflows: Vec<Workflow> = Vec::new();
    let mut invalid: Option<String> = None;
    for (file, text) in files {
        match workflow::parse(file, text) {
            Ok(parsed) => workflows.push(parsed),
            Err(problem) => {
                invalid.get_or_insert(format!("{file}: {problem}"));
            }
        }
    }

    let mut jobs = Vec::new();
    for wf in &workflows {
        if !wf.events.iter().any(|event| event == &settings.event) {
            continue;
        }
        for job in &wf.jobs {
            jobs.push(plan_job(wf, job, settings, read_callee));
        }
    }

    // One broken file stops every workflow in act; an actrc flag we do not
    // understand makes every result doubtful.
    let blanket = invalid
        .map(|problem| {
            Reason::new(
                reason::WORKFLOW_INVALID,
                format!("act refuses to run while a workflow file is invalid ({problem})"),
            )
        })
        .or_else(|| {
            settings.actrc_problem.as_ref().map(|problem| {
                Reason::new(
                    reason::UNSUPPORTED_ACTRC,
                    format!("{problem}; remove it from the actrc or the result cannot be trusted"),
                )
            })
        });
    if let Some(blanket) = &blanket {
        for job in &mut jobs {
            job.preflight = Some(blanket.clone());
            job.own_flagged = true;
        }
    }
    mark_ambiguous(&mut jobs);

    let empty_reason = if !jobs.is_empty() {
        None
    } else if let Some(blanket) = blanket {
        Some(blanket)
    } else {
        Some(Reason::new(
            reason::NO_JOBS_FOR_EVENT,
            format!(
                "no workflow in {} runs on `{}`",
                settings.workflows_dir, settings.event
            ),
        ))
    };
    let reads_history = jobs.iter().any(|job| job.reads_history);
    Plan {
        jobs,
        empty_reason,
        reads_history,
    }
}

fn leaf_of(prefix: String, job: &Job, needs: Vec<String>) -> Leaf {
    Leaf {
        prefix,
        job_id: job.id.clone(),
        name: job.name.clone(),
        name_is_literal: !job.name.contains("${{"),
        legs: match &job.matrix {
            Matrix::None => Legs::One,
            Matrix::Static {
                legs: Some(count), ..
            } => Legs::Count(*count),
            _ => Legs::Unknown,
        },
        needs,
        has_if: job.if_expr.is_some(),
        flagged: false,
    }
}

/// `job` with the local actions its steps use read in, theirs included.
/// An action that cannot be read is a problem of the job.
fn with_local_actions(job: &Job, read: &dyn Fn(&str) -> Option<String>) -> Job {
    let mut job = job.clone();
    let mut seen = BTreeSet::new();
    let mut queue: Vec<String> = job.steps.local_actions.iter().cloned().collect();
    while let Some(uses) = queue.pop() {
        if !seen.insert(uses.clone()) {
            continue;
        }
        let dir = uses.trim_end_matches('/');
        let found = ["action.yml", "action.yaml"]
            .iter()
            .find_map(|name| read(&format!("{dir}/{name}")));
        let action = match found {
            Some(text) => workflow::parse_action(&text),
            // An action that is only a Dockerfile has no steps to judge.
            None if read(&format!("{dir}/Dockerfile")).is_some() => continue,
            None => Err("there is no action.yml in the commit".to_string()),
        };
        match action {
            Ok((refs, steps)) => {
                queue.extend(steps.local_actions.iter().cloned());
                job.body.merge(&refs);
                job.refs.merge(&refs);
                job.steps.merge(&steps);
            }
            Err(why) => {
                job.steps
                    .problem
                    .get_or_insert(format!("uses {uses}, which cannot be read ({why})"));
            }
        }
    }
    job
}

fn plan_job(
    wf: &Workflow,
    job: &Job,
    settings: &Settings,
    read_callee: &dyn Fn(&str) -> Option<String>,
) -> PlannedJob {
    let job = &with_local_actions(job, read_callee);
    let own = leaf_of(wf.name.clone(), job, Vec::new());
    let mut planned = PlannedJob {
        key: format!("{}/{}", wf.file, job.id),
        file: wf.file.clone(),
        id: job.id.clone(),
        display: format!("{} / {}", wf.name, job.name),
        needs: job
            .needs
            .iter()
            .map(|need| format!("{}/{need}", wf.file))
            .collect(),
        if_expr: job.if_expr.clone(),
        if_untrusted: job
            .if_expr
            .as_ref()
            .and_then(|_| if_untrusted(wf, job, settings, read_callee)),
        leaves: vec![own.clone()],
        own,
        reusable: job.uses.is_some(),
        preflight: job_rules(job, settings),
        own_flagged: true,
        reads_history: job.steps.history.is_some() || job.steps.shows_commit,
    };
    // A step's `if:` on `needs.*` is as good as the jobs behind it.
    if planned.preflight.is_none() && job.body.cond_needs {
        let mut seen = BTreeSet::new();
        planned.preflight = job
            .needs
            .iter()
            .find_map(|need| upstream_untrusted(wf, need, settings, read_callee, &mut seen))
            .map(|why| {
                Reason::new(
                    reason::UNTRUSTED_CONTEXT,
                    format!("a step's `if:` reads `needs`, and {why}; the step could be skipped here and run on GitHub"),
                )
            });
    }
    if settings
        .not_local
        .iter()
        .any(|listed| *listed == planned.key || *listed == planned.id)
    {
        planned.preflight = Some(Reason::new(
            reason::NOT_LOCAL,
            "listed in act.not_local: only GitHub judges this job",
        ));
        return planned;
    }
    let Some(uses) = &job.uses else {
        return planned;
    };
    // A reusable-workflow call: judged by the jobs of the called file.
    let unsupported = |text: String| Some(Reason::new(reason::REUSABLE_UNSUPPORTED, text));
    if !uses.starts_with("./") {
        planned.preflight = Some(Reason::new(
            reason::REUSABLE_REMOTE,
            format!("calls a workflow in another repository ({uses}), which is not judged locally"),
        ));
        return planned;
    }
    if job.matrix != Matrix::None {
        planned.preflight =
            unsupported("a reusable-workflow call with a matrix is not judged locally".to_string());
        return planned;
    }
    let callee_file = uses.rsplit('/').next().unwrap_or(uses).to_string();
    let callee = match read_callee(uses).map(|text| workflow::parse(&callee_file, &text)) {
        Some(Ok(callee)) => callee,
        Some(Err(problem)) => {
            planned.preflight = Some(Reason::new(
                reason::WORKFLOW_UNREADABLE,
                format!("{uses}: {problem}"),
            ));
            return planned;
        }
        None => {
            planned.preflight = unsupported(format!("the called workflow {uses} cannot be read"));
            return planned;
        }
    };
    if callee.jobs.is_empty() {
        planned.preflight = unsupported(format!("the called workflow {uses} has no jobs"));
        return planned;
    }
    let prefix = format!("{}/{}", job.name, callee.name);
    planned.leaves = callee
        .jobs
        .iter()
        .map(|inner| leaf_of(prefix.clone(), inner, inner.needs.clone()))
        .collect();
    // A called workflow sees the secrets it is handed, under the names the
    // caller gives them. What the caller itself reads is judged above.
    let mut inside = settings.clone();
    if let Some(passed) = &job.passes_secrets {
        inside.secrets.retain(|name| name == "GITHUB_TOKEN");
        inside.secrets.extend(passed.iter().cloned());
    }
    let settings = &inside;
    if planned.preflight.is_none() {
        planned.own_flagged = false;
        for (inner, leaf) in callee.jobs.iter().zip(&mut planned.leaves) {
            let mut inner = with_local_actions(inner, read_callee);
            planned.reads_history |= inner.steps.history.is_some() || inner.steps.shows_commit;
            if inner.body.cond_inputs {
                // Its inputs are what the caller passes.
                inner.body.github.extend(job.body.github.iter().cloned());
            }
            let inner = &inner;
            let hit = if inner.uses.is_some() {
                unsupported(
                    "calls another workflow in turn; nested calls are not judged locally"
                        .to_string(),
                )
            } else {
                job_rules(inner, settings)
            };
            if let Some(hit) = hit {
                leaf.flagged = true;
                planned.preflight.get_or_insert(Reason::new(
                    hit.code,
                    format!("job `{}` of {uses}: {}", inner.id, hit.text),
                ));
            }
        }
    }
    planned
}

/// The preflight rules for one job, first hit wins.
fn job_rules(job: &Job, settings: &Settings) -> Option<Reason> {
    if let Some(problem) = &job.unreadable {
        return Some(Reason::new(reason::WORKFLOW_UNREADABLE, problem.clone()));
    }
    if job.uses.is_none() {
        if let Some(hit) = runner_rule(job, settings) {
            return Some(hit);
        }
    }
    if job.id_token {
        return Some(Reason::new(
            reason::OIDC,
            "requests an OIDC token (permissions: id-token), which act cannot provide",
        ));
    }
    if let Some(text) = missing_inputs(&job.refs, settings) {
        return Some(Reason::new(reason::MISSING_SECRET, text));
    }
    untrusted_context(&job.body, settings)
        .or_else(|| untrusted_steps(job))
        .map(|text| Reason::new(reason::UNTRUSTED_CONTEXT, text))
}

/// Something the steps do that works differently here than on GitHub.
fn untrusted_steps(job: &Job) -> Option<String> {
    if let Some(problem) = &job.steps.problem {
        return Some(problem.clone());
    }
    match &job.steps.history {
        Some(command) if !job.steps.full_history => Some(format!(
            "runs `{command}`, which needs commits GitHub does not check out without `fetch-depth: 0`; they are there locally"
        )),
        _ => None,
    }
}

fn runner_rule(job: &Job, settings: &Settings) -> Option<Reason> {
    let labels: Vec<String> = match &job.runs_on {
        RunsOn::Labels(labels) => labels.clone(),
        RunsOn::MatrixKey(key) => match &job.matrix {
            Matrix::Static { values, .. }
                if values
                    .get(key)
                    .is_some_and(|list| !list.is_empty() && list.iter().all(|v| !v.is_empty())) =>
            {
                values[key].clone()
            }
            _ => {
                return Some(Reason::new(
                    reason::RUNNER_UNRESOLVED,
                    format!(
                    "runs-on is `matrix.{key}`, whose values the workflow file does not spell out"
                ),
                ))
            }
        },
        RunsOn::VarOr { var, .. } if settings.vars.contains(var) => {
            return Some(Reason::new(
                reason::RUNNER_UNRESOLVED,
                format!("runs-on reads vars.{var}, which act.vars_file sets; remove it there to use the label written in the workflow"),
            ))
        }
        // Not set here, so act uses the literal. Which machine GitHub
        // picks is its own choice; the job is the same.
        RunsOn::VarOr { label, .. } => vec![label.clone()],
        RunsOn::Unresolved(what) => {
            return Some(Reason::new(
                reason::RUNNER_UNRESOLVED,
                format!("runs-on ({what}) cannot be resolved without running the workflow"),
            ))
        }
        RunsOn::Missing => {
            return Some(Reason::new(
                reason::WORKFLOW_UNREADABLE,
                "the job has neither `runs-on` nor `uses`",
            ))
        }
    };
    if settings.platforms.is_empty() {
        return Some(Reason::new(
            reason::NO_PLATFORM_MAP,
            "no runner image is configured: add [act.platforms] to the config, or `-P <label>=<image>` lines to .actrc",
        ));
    }
    labels
        .iter()
        .find(|label| !settings.platforms.contains_key(&label.to_lowercase()))
        .map(|label| {
            Reason::new(
                reason::UNSUPPORTED_RUNNER,
                format!("runs-on label `{label}` has no image in act.platforms or .actrc"),
            )
        })
}

/// A secret, variable or token the text reads and the machine lacks.
fn missing_inputs(refs: &Refs, settings: &Settings) -> Option<String> {
    for name in &refs.secrets {
        if name == "GITHUB_TOKEN" {
            if !settings.has_github_token() {
                return Some("uses secrets.GITHUB_TOKEN, which is blanked locally (act.pass_github_token = false)".to_string());
            }
        } else if !settings.secrets.contains(name) {
            return Some(format!(
                "secrets.{name} is not provided on this machine (act.secrets_file)"
            ));
        }
    }
    if refs.dynamic_secrets {
        return Some(
            "reads the secrets context with a computed key; which secrets it needs cannot be told"
                .to_string(),
        );
    }
    if let Some(name) = refs.vars.iter().find(|name| !settings.vars.contains(*name)) {
        return Some(format!(
            "vars.{name} is not provided on this machine (act.vars_file)"
        ));
    }
    if refs.dynamic_vars {
        return Some(
            "reads the vars context with a computed key; which variables it needs cannot be told"
                .to_string(),
        );
    }
    if refs.github_token && !settings.has_github_token() {
        return Some(
            "uses github.token, which is blanked locally (act.pass_github_token = false)"
                .to_string(),
        );
    }
    None
}

/// `github.*` values the engine vouches for: they are the same in the
/// local run as in the pull request of a batch on GitHub. Only these may
/// decide whether work happens (an `if:`).
const TRUSTED_GITHUB: &[&str] = &[
    "event_name",
    "base_ref",
    "ref",
    "workflow",
    "job",
    "event.pull_request.base.ref",
    "event.pull_request.draft",
];

/// Trusted as well when the repository's name on GitHub is known
/// ([`Settings::repository`]); the pull request of a batch is never from
/// a fork.
const TRUSTED_WITH_REPOSITORY: &[&str] = &[
    "repository",
    "repository_owner",
    "event.repository.full_name",
    "event.pull_request.head.repo.full_name",
    "event.pull_request.base.repo.full_name",
    "event.pull_request.head.repo.fork",
];

/// Is `github.<path>` the same locally as on GitHub?
pub fn github_trusted(path: &str, settings: &Settings) -> bool {
    TRUSTED_GITHUB.contains(&path)
        || (settings.repository.is_some() && TRUSTED_WITH_REPOSITORY.contains(&path))
}

/// Does the local event payload hold a usable value for
/// `github.event.<...>`? More than what is trusted in a condition: the
/// two commit ids and the number are there to be passed on (to a diff, a
/// label). With a token the number is not: there is no pull request yet,
/// and a job could ask GitHub about number 1, which is somebody else's.
fn event_provided(path: &str, settings: &Settings) -> bool {
    github_trusted(path, settings)
        || match path {
            "event.number" | "event.pull_request.number" => !settings.has_github_token(),
            "event.pull_request.head.sha" => settings.head_sha.is_some(),
            "event.pull_request.base.sha" => settings.base_sha.is_some(),
            _ => false,
        }
}

/// Context the job body reads that the engine cannot vouch for:
///
/// - in a step's `if:` (or any other nested `if:`), every `github.*` value
///   that is not trusted: act would decide locally, on a value GitHub
///   does not have, whether the step runs;
/// - anywhere else (`run`, `with`, `env`, ...), a `github.event.*` field
///   the local payload does not hold: the step would see an empty value.
///
/// The job's own `if:` is not judged here: a job it switches off is never
/// green ([`if_untrusted`] decides whether it may count as not
/// applicable).
fn untrusted_context(body: &Refs, settings: &Settings) -> Option<String> {
    let repository_hint = |path: &str| {
        if settings.repository.is_none() && TRUSTED_WITH_REPOSITORY.contains(&path) {
            " (the URL of the target remote does not name a repository on GitHub)"
        } else {
            ""
        }
    };
    if let Some(path) = body
        .cond_github
        .iter()
        .find(|path| !github_trusted(path, settings))
    {
        return Some(format!(
            "a step's `if:` reads github.{path}, which is not the same locally as on GitHub{}; the step could be skipped here and run there",
            repository_hint(path)
        ));
    }
    if let Some(name) = body.cond_runner.iter().find(|name| !runner_trusted(name)) {
        return Some(format!(
            "a step's `if:` reads runner.{name}, which describes this machine; the step could be skipped here and run on GitHub"
        ));
    }
    if let Some(why) = body
        .cond_env
        .iter()
        .find_map(|name| untrusted_env(name, body, settings, &mut BTreeSet::new()))
    {
        return Some(format!(
            "a step's `if:` reads {why}; the step could be skipped here and run there"
        ));
    }
    if body.cond_inputs
        || body
            .cond_env
            .iter()
            .any(|name| env_reads_inputs(name, body, &mut BTreeSet::new()))
    {
        if let Some(path) = body.github.iter().find(|p| !github_trusted(p, settings)) {
            return Some(format!(
                "a step's `if:` reads an input, and the job passes on github.{path}, which is not the same locally as on GitHub"
            ));
        }
        if let Some(name) = body.runner.iter().find(|name| !runner_trusted(name)) {
            return Some(format!(
                "a step's `if:` reads an input, and the job passes on runner.{name}, which describes this machine"
            ));
        }
        if let Some(why) = body
            .env
            .iter()
            .find_map(|name| untrusted_env(name, body, settings, &mut BTreeSet::new()))
        {
            return Some(format!(
                "a step's `if:` reads an input, and the job passes on {why}"
            ));
        }
    }
    if body.env.contains("ACT") {
        return Some("reads env.ACT, which is only set by act".to_string());
    }
    body.github
        .iter()
        .find(|path| {
            (path.as_str() == "*"
                || path.as_str() == "event"
                || path.starts_with("event.")
                || matches!(path.as_str(), "head_ref" | "ref_name"))
                && !event_provided(path, settings)
        })
        .map(|path| {
            if path == "*" {
                "reads the whole github context, most of which is not the same locally as on GitHub"
                    .to_string()
            } else {
                format!(
                    "reads github.{path}, which the local event does not provide{}",
                    repository_hint(path)
                )
            }
        })
}

/// Is `runner.<name>` the same here as on GitHub, or only a path?
fn runner_trusted(name: &str) -> bool {
    matches!(name, "os" | "temp" | "tool_cache" | "debug")
}

/// Is `env.<name>` computed from an input, directly or in several hops?
fn env_reads_inputs(name: &str, body: &Refs, seen: &mut BTreeSet<String>) -> bool {
    seen.insert(name.to_string())
        && body.env_defs.get(name).is_some_and(|def| {
            def.inputs
                || def
                    .env
                    .iter()
                    .any(|inner| env_reads_inputs(inner, body, seen))
        })
}

/// Why `env.<name>` in a condition may differ from GitHub.
fn untrusted_env(
    name: &str,
    body: &Refs,
    settings: &Settings,
    seen: &mut BTreeSet<String>,
) -> Option<String> {
    if !seen.insert(name.to_string()) {
        return None;
    }
    if name == "*" {
        return Some("the env context with a computed key".to_string());
    }
    if let Some(def) = body.env_defs.get(name) {
        if let Some(machine) = def.runner.iter().find(|name| !runner_trusted(name)) {
            return Some(format!(
                "env.{name}, which is runner.{machine} and describes this machine"
            ));
        }
        if let Some(path) = def.github.iter().find(|p| !github_trusted(p, settings)) {
            return Some(format!(
                "env.{name}, which is github.{path} and not the same locally as on GitHub"
            ));
        }
        return def
            .env
            .iter()
            .find_map(|inner| untrusted_env(inner, body, settings, seen));
    }
    // Not defined in the workflow: set by an earlier step, or act's own.
    // On GitHub the env context does not hold the runner's variables.
    let by_act = ["ACT_", "ACTIONS_", "GITHUB_", "RUNNER_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || matches!(
            name,
            "ACT" | "CI" | "IMAGEOS" | "IMAGEVERSION" | "HOME" | "PATH"
        );
    by_act.then(|| format!("env.{name}, which act sets differently than GitHub"))
}

/// Why this text reads something whose local value may differ from
/// GitHub's; `None` when everything it reads is trusted.
fn untrusted_refs(refs: &Refs, settings: &Settings) -> Option<String> {
    if !refs.secrets.is_empty() || refs.dynamic_secrets {
        return Some("reads secrets".to_string());
    }
    if let Some(name) = refs.vars.iter().next() {
        return Some(format!(
            "reads vars.{name}, a value of this machine that may differ on GitHub"
        ));
    }
    if refs.dynamic_vars {
        return Some("reads the vars context".to_string());
    }
    if refs.github_token {
        return Some("reads the GitHub token".to_string());
    }
    refs.github
        .iter()
        .find(|path| !github_trusted(path, settings))
        .map(|path| format!("reads github.{path}, which is not the same locally as on GitHub"))
}

/// Why the outputs and result of job `id` of `wf` are not the same here
/// as on GitHub: the job, or one it needs, reads untrusted context.
fn upstream_untrusted(
    wf: &Workflow,
    id: &str,
    settings: &Settings,
    read: &dyn Fn(&str) -> Option<String>,
    seen: &mut BTreeSet<String>,
) -> Option<String> {
    if !seen.insert(id.to_string()) {
        return None;
    }
    let Some(job) = wf.jobs.iter().find(|job| job.id == id) else {
        return Some(format!("job `{id}` is not in the workflow file"));
    };
    let job = &with_local_actions(job, read);
    if job.uses.is_some() {
        return Some(format!("job `{id}` calls another workflow"));
    }
    if let Some(why) = untrusted_refs(&job.refs, settings) {
        return Some(format!("job `{id}` {why}"));
    }
    if let Some(why) = untrusted_context(&job.body, settings).or_else(|| untrusted_steps(job)) {
        return Some(format!("job `{id}`: {why}"));
    }
    job.needs
        .iter()
        .find_map(|need| upstream_untrusted(wf, need, settings, read, seen))
}

/// Why act evaluating this job's `if:` to false locally would not show
/// that the job does not apply; `None` when it would.
///
/// The condition may read only trusted `github.*` values; no secrets, no
/// token and no `vars` (those are this machine's values). When it reads
/// `needs.*`, every job it needs must itself read nothing untrusted, and
/// so on through their own `needs`: an output computed from a value that
/// differs on GitHub proves nothing here.
fn if_untrusted(
    wf: &Workflow,
    job: &Job,
    settings: &Settings,
    read: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(why) = untrusted_refs(&job.if_refs, settings) {
        return Some(format!("its `if:` {why}"));
    }
    if job.if_reads_needs {
        if job.needs.is_empty() {
            return Some("its `if:` reads `needs`, but the job needs no other job".to_string());
        }
        let mut seen = BTreeSet::new();
        if let Some(why) = job
            .needs
            .iter()
            .find_map(|need| upstream_untrusted(wf, need, settings, read, &mut seen))
        {
            return Some(format!(
                "its `if:` reads `needs`, and {why}; its outputs may differ on GitHub"
            ));
        }
    }
    None
}

/// Two planned jobs that act prints with the same `job` and `jobID` (and
/// runs in the same container name) cannot be told apart.
fn mark_ambiguous(jobs: &mut [PlannedJob]) {
    // act names the container after workflow and job *name*.
    let container = |leaf: &Leaf| -> Option<String> {
        leaf.name_is_literal.then(|| {
            format!("{}/{}", leaf.prefix, leaf.name)
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect()
        })
    };
    let leaves: Vec<(usize, String, String, Option<String>)> = jobs
        .iter()
        .enumerate()
        .flat_map(|(index, job)| {
            job.leaves
                .iter()
                .chain(job.reusable.then_some(&job.own))
                .map(move |leaf| {
                    (
                        index,
                        leaf.prefix.clone(),
                        leaf.job_id.clone(),
                        container(leaf),
                    )
                })
        })
        .collect();
    let overlaps =
        |a: &str, b: &str| a == b || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'));
    let mut clash: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, (owner_a, prefix_a, id_a, container_a)) in leaves.iter().enumerate() {
        for (owner_b, prefix_b, id_b, container_b) in &leaves[i + 1..] {
            let same_lines =
                id_a == id_b && (overlaps(prefix_a, prefix_b) || overlaps(prefix_b, prefix_a));
            let same_container = container_a.is_some() && container_a == container_b;
            if owner_a != owner_b && (same_lines || same_container) {
                clash.entry(*owner_a).or_insert(*owner_b);
                clash.entry(*owner_b).or_insert(*owner_a);
            }
        }
    }
    for (index, other) in clash {
        let other = jobs[other].key.clone();
        jobs[index].own_flagged = true;
        jobs[index].preflight = Some(Reason::new(
            reason::AMBIGUOUS_JOB,
            format!("act prints this job and {other} under the same name and runs them in the same container"),
        ));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn settings() -> Settings {
        Settings {
            event: "pull_request".to_string(),
            workflows_dir: ".github/workflows".to_string(),
            platforms: BTreeMap::from([("ubuntu-latest".to_string(), "node:22".to_string())]),
            secrets: BTreeSet::new(),
            vars: BTreeSet::new(),
            secrets_file: None,
            vars_file: None,
            pass_github_token: false,
            if_skipped: IfSkipped::Unknown,
            not_local: Vec::new(),
            pull: false,
            actrc_problem: None,
            user_actrc: String::new(),
            base_ref: "develop".to_string(),
            repository: Some("acme/app".to_string()),
            head_sha: Some("1".repeat(40)),
            base_sha: Some("2".repeat(40)),
        }
    }

    fn plan_of(files: &[(&str, &str)], settings: &Settings) -> Plan {
        let owned: Vec<(String, String)> = files
            .iter()
            .filter(|(name, _)| !name.starts_with("./"))
            .map(|(name, text)| (name.to_string(), text.to_string()))
            .collect();
        let callees: BTreeMap<String, String> = files
            .iter()
            .map(|(name, text)| {
                (
                    format!("./.github/workflows/{}", name.trim_start_matches("./")),
                    text.to_string(),
                )
            })
            .collect();
        plan_files(&owned, settings, &|path| callees.get(path).cloned())
    }

    fn single(job_body: &str, settings: &Settings) -> PlannedJob {
        let text = format!("name: CI\non: [pull_request]\njobs:\n  j:\n{job_body}");
        plan_of(&[("ci.yml", &text)], settings).jobs.remove(0)
    }

    fn code(job: &PlannedJob) -> Option<&'static str> {
        job.preflight.as_ref().map(|reason| reason.code)
    }

    const OK: &str = "    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";

    #[test]
    fn a_plain_job_passes_preflight() {
        let job = single(OK, &settings());
        assert_eq!(job.preflight, None);
        assert_eq!(job.key, "ci.yml/j");
        assert_eq!(job.display, "CI / j");
        assert_eq!(job.leaves.len(), 1);
        assert_eq!(job.leaves[0].prefix, "CI");
        assert_eq!(job.leaves[0].legs, Legs::One);
    }

    #[test]
    fn only_workflows_for_the_event_are_planned() {
        let push = "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n";
        let call = "on:\n  workflow_call:\njobs:\n  b:\n    runs-on: ubuntu-latest\n";
        let both = "on:\n  push:\n  pull_request:\n    branches: [main]\njobs:\n  c:\n    runs-on: ubuntu-latest\n";
        let plan = plan_of(
            &[("push.yml", push), ("call.yml", call), ("both.yml", both)],
            &settings(),
        );
        let keys: Vec<&str> = plan.jobs.iter().map(|job| job.key.as_str()).collect();
        assert_eq!(keys, ["both.yml/c"]);
        assert_eq!(plan.empty_reason, None);

        let none = plan_of(&[("push.yml", push)], &settings());
        assert!(none.jobs.is_empty());
        assert_eq!(none.empty_reason.unwrap().code, reason::NO_JOBS_FOR_EVENT);
        assert_eq!(
            plan_of(&[], &settings()).empty_reason.unwrap().code,
            reason::NO_JOBS_FOR_EVENT
        );
    }

    #[test]
    fn rule_unsupported_runner() {
        let s = settings();
        for (body, expected) in [
            ("    runs-on: macos-latest\n", Some(reason::UNSUPPORTED_RUNNER)),
            ("    runs-on: windows-latest\n", Some(reason::UNSUPPORTED_RUNNER)),
            // Hazard 5: act would silently run this on its built-in image.
            ("    runs-on: ubuntu-22.04\n", Some(reason::UNSUPPORTED_RUNNER)),
            ("    runs-on: [self-hosted, linux, x64]\n", Some(reason::UNSUPPORTED_RUNNER)),
            ("    runs-on: [ubuntu-latest, gpu]\n", Some(reason::UNSUPPORTED_RUNNER)),
            ("    runs-on: [ubuntu-latest]\n", None),
            ("    runs-on: Ubuntu-Latest\n", None),
            ("    runs-on:\n      group: g\n      labels: [ubuntu-latest]\n", None),
            ("    runs-on:\n      group: g\n", Some(reason::RUNNER_UNRESOLVED)),
            ("    runs-on: ${{ inputs.os }}\n", Some(reason::RUNNER_UNRESOLVED)),
            ("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n", None),
            (
                "    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest, macos-latest]\n",
                Some(reason::UNSUPPORTED_RUNNER),
            ),
            (
                "    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        os: [ubuntu-latest]\n        include:\n          - os: windows-latest\n",
                Some(reason::UNSUPPORTED_RUNNER),
            ),
            ("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix: ${{ fromJSON(inputs.m) }}\n", Some(reason::RUNNER_UNRESOLVED)),
            ("    runs-on: ${{ matrix.os }}\n    strategy:\n      matrix:\n        v: [1]\n", Some(reason::RUNNER_UNRESOLVED)),
            ("    runs-on: ${{ matrix.os }}\n", Some(reason::RUNNER_UNRESOLVED)),
            // A container job still needs its runs-on label mapped.
            ("    runs-on: ubuntu-24.04\n    container: node:22\n", Some(reason::UNSUPPORTED_RUNNER)),
            ("    runs-on: ubuntu-latest\n    container: node:22\n", None),
            ("    steps: []\n", Some(reason::WORKFLOW_UNREADABLE)),
        ] {
            assert_eq!(code(&single(body, &s)), expected, "{body}");
        }
    }

    #[test]
    fn rule_no_platform_map() {
        let mut s = settings();
        s.platforms.clear();
        let job = single(OK, &s);
        assert_eq!(code(&job), Some(reason::NO_PLATFORM_MAP));
        assert!(job.preflight.unwrap().text.contains("act.platforms"));
    }

    #[test]
    fn rule_missing_secret_and_var() {
        let mut s = settings();
        let with = |body: &str| format!("    runs-on: ubuntu-latest\n{body}");
        let cases = [
            "    env:\n      T: ${{ secrets.DEPLOY_TOKEN }}\n",
            "    steps:\n      - run: deploy\n        env:\n          T: ${{ secrets.DEPLOY_TOKEN }}\n",
            "    steps:\n      - uses: a/b@v1\n        with:\n          token: ${{ secrets.DEPLOY_TOKEN }}\n",
            "    steps:\n      - if: vars.DEPLOY_REGION != ''\n        run: x\n",
            "    steps:\n      - run: echo ${{ vars.DEPLOY_REGION }}\n",
            "    steps:\n      - run: echo ${{ secrets[matrix.name] }}\n",
            "    if: vars.DEPLOY_REGION == 'eu'\n",
        ];
        for body in cases {
            assert_eq!(
                code(&single(&with(body), &s)),
                Some(reason::MISSING_SECRET),
                "{body}"
            );
        }
        // Provided by name (case-insensitive): no longer flagged.
        s.secrets.insert("DEPLOY_TOKEN".to_string());
        s.vars.insert("DEPLOY_REGION".to_string());
        for body in &cases[..5] {
            assert_eq!(code(&single(&with(body), &s)), None, "{body}");
        }
        assert_eq!(
            code(&single(
                &with("    env:\n      T: ${{ secrets.deploy_token }}\n"),
                &s
            )),
            None
        );
        // The computed key stays unknown whatever is provided.
        assert_eq!(
            code(&single(&with(cases[5]), &s)),
            Some(reason::MISSING_SECRET)
        );
        // Workflow-level env counts for every job.
        let top = "on: pull_request\nenv:\n  K: ${{ secrets.OTHER }}\njobs:\n  a:\n    runs-on: ubuntu-latest\n";
        assert_eq!(
            code(&plan_of(&[("ci.yml", top)], &s).jobs[0]),
            Some(reason::MISSING_SECRET)
        );
    }

    #[test]
    fn rule_github_token() {
        let mut s = settings();
        let secret = "    runs-on: ubuntu-latest\n    env:\n      T: ${{ secrets.GITHUB_TOKEN }}\n";
        let context = "    runs-on: ubuntu-latest\n    steps:\n      - run: gh pr list\n        env:\n          GH_TOKEN: ${{ github.token }}\n";
        for body in [secret, context] {
            let job = single(body, &s);
            assert_eq!(code(&job), Some(reason::MISSING_SECRET), "{body}");
            assert!(job.preflight.unwrap().text.contains("blanked"));
        }
        s.pass_github_token = true;
        assert_eq!(code(&single(secret, &s)), None);
        assert_eq!(code(&single(context, &s)), None);
        s.pass_github_token = false;
        s.secrets.insert("GITHUB_TOKEN".to_string());
        assert_eq!(code(&single(secret, &s)), None);
        assert_eq!(code(&single(context, &s)), None);
    }

    #[test]
    fn rule_oidc() {
        let s = settings();
        assert_eq!(
            code(&single(
                &format!("{OK}    permissions:\n      id-token: write\n"),
                &s
            )),
            Some(reason::OIDC)
        );
        let top = "on: pull_request\npermissions:\n  id-token: write\njobs:\n  a:\n    runs-on: ubuntu-latest\n";
        assert_eq!(
            code(&plan_of(&[("ci.yml", top)], &s).jobs[0]),
            Some(reason::OIDC)
        );
        assert_eq!(
            code(&single(
                &format!("{OK}    permissions:\n      contents: read\n"),
                &s
            )),
            None
        );
    }

    #[test]
    fn rule_ambiguous_job() {
        let s = settings();
        let a = "name: CI\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n  only-a:\n    runs-on: ubuntu-latest\n";
        let b = "name: CI\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        let plan = plan_of(&[("one.yml", a), ("two.yml", b)], &s);
        let codes: Vec<_> = plan
            .jobs
            .iter()
            .map(|job| (job.key.as_str(), code(job)))
            .collect();
        assert_eq!(
            codes,
            [
                ("one.yml/build", Some(reason::AMBIGUOUS_JOB)),
                ("one.yml/only-a", None),
                ("two.yml/build", Some(reason::AMBIGUOUS_JOB)),
            ]
        );
        // Same job id under different workflow names is fine (hazard 6 is
        // handled by matching on the workflow name).
        let c = "name: Lint\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        assert!(plan_of(&[("one.yml", b), ("two.yml", c)], &s)
            .jobs
            .iter()
            .all(|job| job.preflight.is_none()));
        // A workflow name that is a path prefix of another one overlaps.
        let d = "name: CI/extra\non: pull_request\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        assert!(plan_of(&[("one.yml", b), ("two.yml", d)], &s)
            .jobs
            .iter()
            .all(|job| code(job) == Some(reason::AMBIGUOUS_JOB)));
        // A push-only twin is not planned, so nothing collides.
        let e = "name: CI\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        assert!(plan_of(&[("one.yml", b), ("two.yml", e)], &s)
            .jobs
            .iter()
            .all(|job| job.preflight.is_none()));
    }

    const CALLEE: &str = "name: Reusable\non:\n  workflow_call:\njobs:\n  inner:\n    runs-on: ubuntu-latest\n  inner2:\n    needs: inner\n    if: inputs.x\n    runs-on: ubuntu-latest\n";

    fn caller(uses: &str) -> String {
        format!("name: Caller\non: pull_request\njobs:\n  call:\n    uses: {uses}\n  after:\n    needs: call\n    runs-on: ubuntu-latest\n")
    }

    #[test]
    fn rule_reusable_local_recurses_into_the_called_file() {
        let s = settings();
        let plan = plan_of(
            &[
                ("caller.yml", &caller("./.github/workflows/reusable.yml")),
                ("reusable.yml", CALLEE),
            ],
            &s,
        );
        assert_eq!(plan.jobs.len(), 2, "the called file itself is not planned");
        let call = &plan.jobs[0];
        assert_eq!(call.preflight, None);
        assert!(call.reusable);
        assert_eq!(call.own.prefix, "Caller");
        let leaves: Vec<_> = call
            .leaves
            .iter()
            .map(|leaf| (leaf.prefix.as_str(), leaf.job_id.as_str(), leaf.has_if))
            .collect();
        assert_eq!(
            leaves,
            [
                ("call/Reusable", "inner", false),
                ("call/Reusable", "inner2", true)
            ]
        );
        assert_eq!(call.leaves[1].needs, ["inner"]);
        assert_eq!(plan.jobs[1].needs, ["caller.yml/call"]);

        // Any rule that hits a job of the called file marks the caller.
        for (inner, expected) in [
            ("    runs-on: macos-latest\n", reason::UNSUPPORTED_RUNNER),
            (
                "    runs-on: ubuntu-latest\n    env:\n      T: ${{ secrets.X }}\n",
                reason::MISSING_SECRET,
            ),
            (
                "    runs-on: ubuntu-latest\n    permissions:\n      id-token: write\n",
                reason::OIDC,
            ),
            (
                "    uses: ./.github/workflows/deeper.yml\n",
                reason::REUSABLE_UNSUPPORTED,
            ),
        ] {
            let callee = format!("name: Reusable\non: workflow_call\njobs:\n  ok:\n    runs-on: ubuntu-latest\n  inner:\n{inner}");
            let plan = plan_of(
                &[
                    ("caller.yml", &caller("./.github/workflows/reusable.yml")),
                    ("reusable.yml", &callee),
                ],
                &s,
            );
            let hit = plan.jobs[0].preflight.clone().unwrap();
            assert_eq!(hit.code, expected, "{inner}");
            assert!(
                hit.text
                    .contains("job `inner` of ./.github/workflows/reusable.yml"),
                "{}",
                hit.text
            );
            assert_eq!(plan.jobs[1].preflight, None);
        }
    }

    #[test]
    fn rule_reusable_remote_and_unsupported_calls() {
        let s = settings();
        let remote = plan_of(
            &[(
                "caller.yml",
                &caller("octo/shared/.github/workflows/ci.yml@v1"),
            )],
            &s,
        );
        assert_eq!(code(&remote.jobs[0]), Some(reason::REUSABLE_REMOTE));
        let missing = plan_of(
            &[("caller.yml", &caller("./.github/workflows/nope.yml"))],
            &s,
        );
        assert_eq!(code(&missing.jobs[0]), Some(reason::REUSABLE_UNSUPPORTED));
        let escaping = plan(Path::new("/nonexistent"), &s).unwrap();
        assert!(escaping.jobs.is_empty());
        let broken = plan_of(
            &[
                ("caller.yml", &caller("./.github/workflows/reusable.yml")),
                ("./reusable.yml", "jobs: ["),
            ],
            &s,
        );
        assert_eq!(code(&broken.jobs[0]), Some(reason::WORKFLOW_UNREADABLE));
        let matrix = "name: Caller\non: pull_request\njobs:\n  call:\n    strategy:\n      matrix:\n        v: [1, 2]\n    uses: ./.github/workflows/reusable.yml\n";
        let plan = plan_of(&[("caller.yml", matrix), ("reusable.yml", CALLEE)], &s);
        assert_eq!(code(&plan.jobs[0]), Some(reason::REUSABLE_UNSUPPORTED));
        // A caller with a secret mapping it cannot fill.
        let with_secret = "name: Caller\non: pull_request\njobs:\n  call:\n    uses: ./.github/workflows/reusable.yml\n    secrets:\n      token: ${{ secrets.DEPLOY }}\n";
        let plan = plan_of(&[("caller.yml", with_secret), ("reusable.yml", CALLEE)], &s);
        assert_eq!(code(&plan.jobs[0]), Some(reason::MISSING_SECRET));
    }

    #[test]
    fn two_callers_of_one_workflow_under_the_same_job_name_are_ambiguous() {
        let s = settings();
        let a = "name: A\non: pull_request\njobs:\n  call:\n    uses: ./.github/workflows/reusable.yml\n";
        let b = "name: B\non: pull_request\njobs:\n  call:\n    uses: ./.github/workflows/reusable.yml\n";
        let plan = plan_of(&[("a.yml", a), ("b.yml", b), ("reusable.yml", CALLEE)], &s);
        assert!(plan
            .jobs
            .iter()
            .all(|job| code(job) == Some(reason::AMBIGUOUS_JOB)));
    }

    #[test]
    fn an_invalid_file_marks_every_job() {
        let s = settings();
        let good = "name: Good\non: pull_request\njobs:\n  good:\n    runs-on: ubuntu-latest\n";
        let plan = plan_of(
            &[("bad.yml", "name: x\njobs:\n  a: [\n"), ("good.yml", good)],
            &s,
        );
        assert_eq!(plan.jobs.len(), 1);
        let hit = plan.jobs[0].preflight.clone().unwrap();
        assert_eq!(hit.code, reason::WORKFLOW_INVALID);
        assert!(hit.text.contains("bad.yml"), "{}", hit.text);
        let only_bad = plan_of(&[("bad.yml", ": : :\n  - [")], &s);
        assert_eq!(
            only_bad.empty_reason.unwrap().code,
            reason::WORKFLOW_INVALID
        );
    }

    #[test]
    fn an_unreadable_job_is_unknown() {
        let text =
            "on: pull_request\njobs:\n  a: nope\n  b:\n    runs-on: ubuntu-latest\n    if: [1]\n";
        let plan = plan_of(&[("ci.yml", text)], &settings());
        assert!(plan
            .jobs
            .iter()
            .all(|job| code(job) == Some(reason::WORKFLOW_UNREADABLE)));
    }

    #[test]
    fn matrix_leg_counts() {
        let s = settings();
        let counted = single("    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        v: [1, 2, 3]\n        w: [a, b]\n", &s);
        assert_eq!(counted.leaves[0].legs, Legs::Count(6));
        let include = single("    runs-on: ubuntu-latest\n    strategy:\n      matrix:\n        v: [1]\n        include:\n          - v: 2\n", &s);
        assert_eq!(include.leaves[0].legs, Legs::Count(2));
        let dynamic = single("    runs-on: ubuntu-latest\n    strategy:\n      matrix: ${{ fromJSON(needs.a.outputs.m) }}\n", &s);
        assert_eq!(dynamic.leaves[0].legs, Legs::Unknown);
    }

    /// The preflight code of job `j` with these steps (and more files).
    fn code_with(head: &str, steps: &str, more: &[(&str, &str)]) -> Option<&'static str> {
        let text = format!("name: CI\non: pull_request\n{head}jobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n{steps}");
        let read = |path: &str| {
            more.iter()
                .find(|(name, _)| *name == path)
                .map(|(_, text)| text.to_string())
        };
        let plan = plan_files(&[("ci.yml".to_string(), text)], &settings(), &read);
        plan.jobs[0].preflight.as_ref().map(|reason| reason.code)
    }

    /// Each of these was green with real act while the guarded step, which
    /// would fail on GitHub, never ran.
    #[test]
    fn conditions_that_differ_on_this_machine() {
        let guarded = |condition: &str| format!("      - if: {condition}\n        run: exit 1\n");
        let untrusted = Some(reason::UNTRUSTED_CONTEXT);
        for condition in [
            "${{ !env.ACT }}",
            "runner.arch == 'X64'",
            "env.GITHUB_ACTOR != 'nektos/act'",
            "env['ACT'] != 'true'",
            "contains(toJSON(env), 'x')",
            "env.CI != 'true'",
            "env.ImageOS == ''",
            "${{ !env.ACTIONS_RUNTIME_TOKEN }}",
        ] {
            assert_eq!(
                code_with("", &guarded(condition), &[]),
                untrusted,
                "{condition}"
            );
        }
        for condition in [
            "runner.os == 'Linux'",
            "env.MODE == 'full'",
            "steps.x.outputs.y == 'true'",
            "always()",
        ] {
            assert_eq!(code_with("", &guarded(condition), &[]), None, "{condition}");
        }
        // Through an `env:` entry, directly and in two hops.
        let env = "env:\n  WHO: ${{ github.actor }}\n  AGAIN: ${{ env.WHO }}\n  FIXED: yes\n";
        assert_eq!(code_with(env, &guarded("env.WHO != 'x'"), &[]), untrusted);
        assert_eq!(code_with(env, &guarded("env.AGAIN != 'x'"), &[]), untrusted);
        assert_eq!(code_with(env, &guarded("env.FIXED == 'yes'"), &[]), None);
        let env = "env:\n  ARCH: ${{ runner.arch }}\n  OS: ${{ runner.os }}\n";
        assert_eq!(
            code_with(env, &guarded("env.ARCH == 'X64'"), &[]),
            untrusted
        );
        assert_eq!(code_with(env, &guarded("env.OS == 'Linux'"), &[]), None);
        // Not an `if:`, but it decides whether a failure counts.
        for (value, code) in [
            ("${{ env.ACT == 'true' }}", untrusted),
            ("${{ github.actor == 'x' }}", untrusted),
            ("true", None),
            ("${{ env.MODE == 'x' }}", None),
        ] {
            let step = format!("      - run: exit 1\n        continue-on-error: {value}\n");
            assert_eq!(code_with("", &step, &[]), code, "{value}");
        }
        assert_eq!(
            code_with("", "      - run: test -z ${{ env.ACT }}\n", &[]),
            untrusted
        );
    }

    #[test]
    fn a_step_condition_on_the_env_of_the_job() {
        let code = |env: &str, step: &str| {
            let text = format!("on: pull_request\njobs:\n  t:\n    runs-on: ubuntu-latest\n    env:\n      V: {env}\n    steps:\n      - run: exit 1\n        {step}\n");
            plan_of(&[("ci.yml", &text)], &settings()).jobs[0]
                .preflight
                .as_ref()
                .map(|reason| reason.code)
        };
        for value in ["${{ runner.arch }}", "${{ github.actor }}", "${{ env.CI }}"] {
            for step in ["if: env.V == 'x'", "continue-on-error: ${{ env.V == 'x' }}"] {
                assert_eq!(
                    code(value, step),
                    Some(reason::UNTRUSTED_CONTEXT),
                    "{value} {step}"
                );
            }
            assert_eq!(code(value, "name: no condition"), None, "{value}");
        }
        for value in ["full", "${{ runner.os }}", "${{ github.event_name }}"] {
            assert_eq!(code(value, "if: env.V == 'x'"), None, "{value}");
        }
    }

    #[test]
    fn a_step_condition_on_needs_is_as_good_as_the_job_behind_it() {
        let code = |output: &str| {
            let text = format!("on: pull_request\njobs:\n  setup:\n    runs-on: ubuntu-latest\n    outputs:\n      full: {output}\n    steps:\n      - run: x\n  t:\n    needs: setup\n    runs-on: ubuntu-latest\n    steps:\n      - if: needs.setup.outputs.full == 'true'\n        run: exit 1\n");
            plan_of(&[("ci.yml", &text)], &settings()).jobs[1]
                .preflight
                .as_ref()
                .map(|reason| reason.code)
        };
        assert_eq!(
            code("${{ github.actor != 'x' }}"),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        assert_eq!(code("${{ steps.a.outputs.b }}"), None);
    }

    #[test]
    fn local_actions_are_part_of_the_job() {
        let uses = "      - uses: ./.github/actions/x\n";
        let action = |steps: &str| {
            format!("name: x\nruns:\n  using: composite\n  steps:\n{steps}      shell: bash\n")
        };
        let code = |text: &str| code_with("", uses, &[("./.github/actions/x/action.yml", text)]);
        assert_eq!(code(&action("    - run: echo hi\n")), None);
        assert_eq!(
            code(&action(
                "    - if: github.actor != 'a'\n      run: exit 1\n"
            )),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        assert_eq!(
            code_with("", uses, &[]),
            Some(reason::UNTRUSTED_CONTEXT),
            "an action nobody can read"
        );
        // An untrusted value handed over as an input.
        let with = format!("{uses}        with: {{who: \"${{{{ github.actor }}}}\"}}\n");
        let by_input = action("    - if: inputs.who != 'a'\n      run: exit 1\n");
        assert_eq!(
            code_with("", &with, &[("./.github/actions/x/action.yml", &by_input)]),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        let with = format!("{uses}        with: {{who: \"${{{{ runner.arch }}}}\"}}\n");
        assert_eq!(
            code_with("", &with, &[("./.github/actions/x/action.yml", &by_input)]),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        let with = format!("{uses}        with: {{who: \"${{{{ env.CI }}}}\"}}\n");
        assert_eq!(
            code_with("", &with, &[("./.github/actions/x/action.yml", &by_input)]),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        // The action copies the input into `env:` before it looks at it.
        let with = format!("{uses}        with: {{who: \"${{{{ runner.arch }}}}\"}}\n");
        let by_env = action(
            "    - env:\n        WHO: ${{ inputs.who }}\n      if: env.WHO != 'a'\n      run: exit 1\n",
        );
        assert_eq!(
            code_with("", &with, &[("./.github/actions/x/action.yml", &by_env)]),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        let with = format!("{uses}        with: {{who: me}}\n");
        assert_eq!(
            code_with("", &with, &[("./.github/actions/x/action.yml", &by_env)]),
            None
        );
        // Actions that use each other do not go round for ever.
        let round = action("    - uses: ./.github/actions/x\n");
        assert_eq!(code(&round), None);
    }

    #[test]
    fn history_needs_a_full_checkout() {
        let diff = "      - run: git diff --name-only origin/develop...HEAD\n";
        assert_eq!(code_with("", diff, &[]), Some(reason::UNTRUSTED_CONTEXT));
        let full =
            format!("      - uses: actions/checkout@v4\n        with: {{fetch-depth: 0}}\n{diff}");
        assert_eq!(code_with("", &full, &[]), None);
        let text = |steps: &str| {
            format!(
                "on: pull_request\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n{steps}"
            )
        };
        assert!(plan_of(&[("ci.yml", &text(&full))], &settings()).reads_history);
        assert!(
            !plan_of(
                &[("ci.yml", &text("      - run: git status\n"))],
                &settings()
            )
            .reads_history
        );
    }

    /// A job that decides from a diff whether another one applies: the
    /// answer proves nothing when the diff cannot be the same on GitHub.
    #[test]
    fn a_changed_files_job_decides_only_with_full_history() {
        let gate = |checkout: &str| {
            let text = format!("on: pull_request\njobs:\n  changes:\n    runs-on: ubuntu-latest\n    steps:\n{checkout}      - run: git diff --name-only origin/develop...HEAD\n  test:\n    needs: changes\n    if: needs.changes.outputs.src == 'true'\n    runs-on: ubuntu-latest\n    steps:\n      - run: exit 1\n");
            let plan = plan_of(&[("ci.yml", &text)], &settings());
            plan.jobs[1].if_untrusted.is_some()
        };
        assert!(gate(""));
        assert!(!gate(
            "      - uses: actions/checkout@v4\n        with: {fetch-depth: 0}\n"
        ));
    }

    #[test]
    fn the_runner_variable_uses_its_default() {
        let text = |label: &str| {
            format!("on: pull_request\njobs:\n  j:\n    runs-on: ${{{{ vars.CI_RUNNER || '{label}' }}}}\n    steps:\n      - run: x\n")
        };
        let code = |label: &str, settings: &Settings| {
            plan_of(&[("ci.yml", &text(label))], settings).jobs[0]
                .preflight
                .as_ref()
                .map(|reason| reason.code)
        };
        let mut s = settings();
        assert_eq!(code("ubuntu-latest", &s), None);
        assert_eq!(code("macos-latest", &s), Some(reason::UNSUPPORTED_RUNNER));
        s.vars.insert("CI_RUNNER".to_string());
        assert_eq!(code("ubuntu-latest", &s), Some(reason::RUNNER_UNRESOLVED));
    }

    #[test]
    fn a_called_workflow_sees_the_secrets_it_is_handed() {
        let callee = "on: workflow_call\njobs:\n  i:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ${{ secrets.TOKEN }}\n";
        let code = |secrets: &str| {
            let caller = format!(
                "on: pull_request\njobs:\n  c:\n    uses: ./.github/workflows/r.yml\n{secrets}"
            );
            plan_of(&[("ci.yml", &caller), ("./r.yml", callee)], &settings()).jobs[0]
                .preflight
                .as_ref()
                .map(|reason| reason.code)
        };
        assert_eq!(code("    secrets:\n      TOKEN: literal\n"), None);
        assert_eq!(
            code("    secrets:\n      OTHER: literal\n"),
            Some(reason::MISSING_SECRET)
        );
        assert_eq!(code("    secrets: inherit\n"), Some(reason::MISSING_SECRET));
        assert_eq!(
            code("    secrets:\n      TOKEN: ${{ secrets.MINE }}\n"),
            Some(reason::MISSING_SECRET)
        );
    }

    #[test]
    fn two_jobs_with_one_name_share_a_container() {
        let text = |second: &str| {
            format!("name: CI\non: pull_request\njobs:\n  a:\n    name: Test\n    runs-on: ubuntu-latest\n    steps: [{{run: x}}]\n  b:\n    name: {second}\n    runs-on: ubuntu-latest\n    steps: [{{run: x}}]\n")
        };
        let ambiguous = |second: &str| {
            plan_of(&[("ci.yml", &text(second))], &settings())
                .jobs
                .iter()
                .all(|job| {
                    job.preflight
                        .as_ref()
                        .is_some_and(|reason| reason.code == reason::AMBIGUOUS_JOB)
                })
        };
        assert!(ambiguous("Test"));
        assert!(!ambiguous("Test 2"));
    }

    #[test]
    fn leaf_matching() {
        let leaf = |prefix: &str, id: &str, name: &str| Leaf {
            prefix: prefix.to_string(),
            job_id: id.to_string(),
            name: name.to_string(),
            name_is_literal: !name.contains("${{"),
            legs: Legs::One,
            needs: Vec::new(),
            has_if: false,
            flagged: false,
        };
        let plain = leaf("Spike CI", "test", "Unit tests");
        assert!(plain.matches("Spike CI/Unit tests", "test"));
        assert!(
            plain.matches("Spike CI/Unit tests   ", "test"),
            "act pads the field"
        );
        assert!(plain.matches("Spike CI/Unit tests-3", "test"), "matrix leg");
        assert!(!plain.matches("Spike CI/Unit tests", "other"));
        assert!(!plain.matches("Spike CI/Unit tests extra", "test"));
        assert!(!plain.matches("Spike CI/Unit tests-x", "test"));
        assert!(
            !plain.matches("Lint/Unit tests", "test"),
            "hazard 6: same job id, other workflow"
        );
        assert!(!plain.matches("Spike CI extra/Unit tests", "test"));
        assert!(!plain.matches("Spike CI", "test"));
        let expr = leaf("Spike CI", "test", "Test (${{ matrix.version }})");
        assert!(expr.matches("Spike CI/Test (18)-1", "test"));
        assert!(!expr.matches("Other/Test (18)-1", "test"));
        let inner = leaf("call/Reusable", "inner", "inner");
        assert!(inner.matches("call/Reusable/inner ", "inner"));
        assert!(!inner.matches("Caller/inner", "inner"));
    }

    #[test]
    fn if_trust() {
        let mut s = settings();
        let with_if = |expr: &str| single(&format!("    if: {expr}\n{OK}"), &s).if_untrusted;
        assert_eq!(with_if("github.event_name == 'push'"), None);
        // `needs` alone proves nothing: see `needs_outputs_are_only_trusted_from_clean_jobs`.
        assert!(with_if("needs.detect.outputs.macos == 'true'").is_some());
        assert_eq!(with_if("github.repository == 'acme/app'"), None);
        assert_eq!(
            with_if("github.event.pull_request.head.repo.full_name == github.repository"),
            None
        );
        assert_eq!(
            with_if("github.base_ref == 'develop' && !github.event.pull_request.draft"),
            None
        );
        assert_eq!(
            with_if("${{ always() && github.ref == 'refs/heads/main' }}"),
            None
        );
        for doubtful in [
            "github.actor != 'dependabot[bot]'",
            "startsWith(github.head_ref, 'release/')",
            "contains(github.event.pull_request.labels.*.name, 'full-ci')",
            "github.event.pull_request.head.sha != ''",
            "github.sha != ''",
            "vars.RUN_SLOW == 'true'",
            "secrets.TOKEN != ''",
            "github.token != ''",
            "contains(toJSON(github), 'x')",
        ] {
            assert!(with_if(doubtful).is_some(), "{doubtful}");
        }
        // A variable this machine provides is still this machine's value.
        s.vars.insert("RUN_SLOW".to_string());
        assert!(
            single(&format!("    if: vars.RUN_SLOW == 'true'\n{OK}"), &s)
                .if_untrusted
                .is_some()
        );
        assert_eq!(single(OK, &s).if_untrusted, None);
        // Without a repository name nothing about the repository is trusted.
        s.repository = None;
        assert!(single(
            &format!("    if: github.repository == 'acme/app'\n{OK}"),
            &s
        )
        .if_untrusted
        .is_some());
    }

    fn gated(detect_body: &str, s: &Settings) -> PlannedJob {
        let text = format!(
            "name: CI\non: [pull_request]\njobs:\n  base:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo base\n  detect:\n{detect_body}  test:\n    needs: detect\n    if: needs.detect.outputs.run == 'true'\n    runs-on: ubuntu-latest\n    steps:\n      - run: make test\n"
        );
        plan_of(&[("ci.yml", &text)], s).jobs.remove(2)
    }

    #[test]
    fn needs_outputs_are_only_trusted_from_clean_jobs() {
        let s = settings();
        let head = "    runs-on: ubuntu-latest\n    outputs:\n      run: ${{ steps.d.outputs.run }}\n    steps:\n      - uses: actions/checkout@v4\n";
        // Computed from the checked-out tree: the same on GitHub.
        let clean = gated(
            &format!("{head}      - id: d\n        run: |\n          if [ -d macos ]; then echo run=true; else echo run=false; fi >> \"$GITHUB_OUTPUT\"\n"),
            &s,
        );
        assert_eq!(clean.if_untrusted, None);
        assert_eq!(clean.preflight, None);
        // Trusted context in the upstream is fine as well.
        let trusted = gated(
            &format!("{head}      - id: d\n        run: echo \"run=${{{{ github.event.pull_request.head.repo.full_name == github.repository }}}}\" >> \"$GITHUB_OUTPUT\"\n"),
            &s,
        );
        assert_eq!(trusted.if_untrusted, None);

        for (what, body) in [
            ("an untrusted value in a run", "      - id: d\n        run: echo \"run=${{ github.actor == 'me' }}\" >> \"$GITHUB_OUTPUT\"\n"),
            ("an untrusted value in env", "      - id: d\n        env:\n          WHO: ${{ github.triggering_actor }}\n        run: ./decide.sh\n"),
            ("a step condition", "      - id: d\n        if: github.head_ref != 'x'\n        run: ./decide.sh\n"),
            ("a variable", "      - id: d\n        run: echo \"run=${{ vars.RUN_ALL }}\" >> \"$GITHUB_OUTPUT\"\n"),
            ("a secret", "      - id: d\n        run: ./decide.sh\n        env:\n          T: ${{ secrets.T }}\n"),
            ("the whole context", "      - id: d\n        run: echo '${{ toJSON(github.event) }}'\n"),
            ("its own needs", "      - id: d\n        run: ./decide.sh\n    needs: [upstream]\n"),
        ] {
            let mut s = settings();
            s.vars.insert("RUN_ALL".to_string());
            s.secrets.insert("T".to_string());
            let text_head = if what == "its own needs" {
                // `upstream` does not exist in the file: not vouched for.
                head.to_string()
            } else {
                head.to_string()
            };
            let job = gated(&format!("{text_head}{body}"), &s);
            assert!(job.if_untrusted.is_some(), "{what}");
        }
        // Transitively: detect is clean, the job it needs is not.
        let text = "name: CI\non: [pull_request]\njobs:\n  first:\n    runs-on: ubuntu-latest\n    outputs:\n      who: ${{ steps.w.outputs.who }}\n    steps:\n      - id: w\n        run: echo \"who=${{ github.actor }}\" >> \"$GITHUB_OUTPUT\"\n  detect:\n    needs: first\n    runs-on: ubuntu-latest\n    outputs:\n      run: ${{ needs.first.outputs.who == 'me' }}\n    steps:\n      - run: echo hi\n  test:\n    needs: detect\n    if: needs.detect.outputs.run == 'true'\n    runs-on: ubuntu-latest\n    steps:\n      - run: make test\n";
        let plan = plan_of(&[("ci.yml", text)], &settings());
        let why = plan.jobs[2].if_untrusted.clone().expect("untrusted");
        assert!(
            why.contains("job `first`") && why.contains("github.actor"),
            "{why}"
        );
        // An `if:` that does not read `needs` is not affected by them.
        let text = text.replace(
            "if: needs.detect.outputs.run == 'true'",
            "if: github.event_name == 'push'",
        );
        assert_eq!(
            plan_of(&[("ci.yml", &text)], &settings()).jobs[2].if_untrusted,
            None
        );
    }

    fn steps(body: &str, s: &Settings) -> Option<Reason> {
        single(
            &format!("    runs-on: ubuntu-latest\n    steps:\n{body}"),
            s,
        )
        .preflight
    }

    #[test]
    fn rule_untrusted_context_in_step_conditions() {
        let s = settings();
        // Hazard: act skips the step, the job prints success; on GitHub
        // the step runs.
        for expr in [
            "github.actor == 'octocat'",
            "github.head_ref == 'release'",
            "github.event.action == 'opened'",
            "github.event.pull_request.user.login != 'dependabot[bot]'",
            "contains(github.event.pull_request.labels.*.name, 'ci')",
            "${{ github.event.pull_request.head.sha != '' }}",
            "github.ref_name == 'main'",
            "github.run_attempt == 1",
            "github['actor'] == 'x'",
        ] {
            let hit = steps(
                &format!("      - name: Run tests\n        if: {expr}\n        run: exit 1\n"),
                &s,
            )
            .unwrap_or_else(|| panic!("{expr} passes"));
            assert_eq!(hit.code, reason::UNTRUSTED_CONTEXT, "{expr}");
            assert!(hit.text.contains("github."), "{}", hit.text);
        }
        // Conditions the engine can vouch for.
        for expr in [
            "always()",
            "failure() && steps.build.outcome == 'failure'",
            "success() && matrix.os == 'linux' && runner.os == 'Linux'",
            "env.DEPLOY == 'true' && hashFiles('**/go.sum') != ''",
            "github.event_name == 'pull_request'",
            "github.base_ref == 'main' && github.ref != 'refs/heads/main'",
            "!github.event.pull_request.draft",
            "github.repository == 'acme/app'",
            "github.repository_owner == 'acme'",
            "github.event.pull_request.head.repo.full_name == github.repository",
            "github.event.pull_request.head.repo.fork == false",
            "needs.build.outputs.ok == 'true'",
            "inputs.deploy",
        ] {
            assert_eq!(
                steps(
                    &format!("      - name: Run tests\n        if: {expr}\n        run: exit 1\n"),
                    &s
                ),
                None,
                "{expr}"
            );
        }
        // The repository is only trusted when its name is known.
        let mut unnamed = settings();
        unnamed.repository = None;
        for expr in [
            "github.repository == 'acme/app'",
            "github.event.pull_request.head.repo.full_name == github.repository",
        ] {
            let hit = steps(
                &format!("      - if: {expr}\n        run: exit 1\n"),
                &unnamed,
            )
            .expect(expr);
            assert_eq!(hit.code, reason::UNTRUSTED_CONTEXT);
            assert!(hit.text.contains("target remote"), "{}", hit.text);
        }
        // Nested conditions count too (a composite-like `if:` anywhere
        // below the job), the job's own `if:` does not: a job it switches
        // off is never green.
        let own = single(&format!("    if: github.actor == 'x'\n{OK}"), &s);
        assert_eq!(own.preflight, None);
        assert!(own.if_untrusted.is_some());
    }

    #[test]
    fn rule_untrusted_context_outside_conditions() {
        let s = settings();
        // Values the local event holds, and context that is only passed on.
        for text in [
            "${{ github.sha }} ${{ github.workspace }} ${{ github.run_id }} ${{ github.actor }}",
            "${{ github.event.pull_request.head.sha }}..${{ github.event.pull_request.base.sha }}",
            "${{ github.event.number }} ${{ github.event.pull_request.number }}",
            "${{ github.event.pull_request.base.ref }} ${{ github.repository }}",
        ] {
            assert_eq!(
                steps(&format!("      - run: echo \"{text}\"\n"), &s),
                None,
                "{text}"
            );
        }
        // Fields the local event does not have: the step would see nothing.
        for text in [
            "${{ github.event.pull_request.title }}",
            "${{ github.event.pull_request.head.ref }}",
            "${{ github.event.pull_request.user.login }}",
            "${{ github.event.repository.default_branch }}",
            "${{ github.event.before }}",
            "${{ toJSON(github.event) }}",
            "${{ github.event.pull_request.labels.*.name }}",
        ] {
            for step in [
                format!("      - run: echo \"{text}\"\n"),
                format!("      - run: ./x.sh\n        env:\n          V: {text}\n"),
                format!(
                    "      - uses: actions/checkout@v4\n        with:\n          ref: {text}\n"
                ),
            ] {
                let hit = steps(&step, &s).unwrap_or_else(|| panic!("{step} passes"));
                assert_eq!(hit.code, reason::UNTRUSTED_CONTEXT, "{step}");
            }
        }
        // A commit id that cannot be filled in is not provided.
        let mut s = settings();
        s.base_sha = None;
        assert!(steps(
            "      - run: git diff ${{ github.event.pull_request.base.sha }}\n",
            &s
        )
        .is_some());
        assert_eq!(
            steps(
                "      - run: echo ${{ github.event.pull_request.head.sha }}\n",
                &s
            ),
            None
        );
        // Workflow-level env reaches every job.
        let text = "name: CI\non: [pull_request]\nenv:\n  T: ${{ github.event.pull_request.title }}\njobs:\n  j:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";
        assert_eq!(
            code(&plan_of(&[("ci.yml", text)], &settings()).jobs[0]),
            Some(reason::UNTRUSTED_CONTEXT)
        );
        // Jobs of a called workflow are judged the same way.
        let caller =
            "name: CI\non: [pull_request]\njobs:\n  call:\n    uses: ./.github/workflows/r.yml\n";
        let callee = "name: R\non:\n  workflow_call:\njobs:\n  inner:\n    runs-on: ubuntu-latest\n    steps:\n      - if: github.actor == 'x'\n        run: exit 1\n";
        let plan = plan_of(&[("ci.yml", caller), ("./r.yml", callee)], &settings());
        assert_eq!(code(&plan.jobs[0]), Some(reason::UNTRUSTED_CONTEXT));
    }

    #[test]
    fn repository_names_from_remote_urls() {
        for (url, slug) in [
            ("https://github.com/acme/app.git", Some("acme/app")),
            ("https://github.com/acme/app", Some("acme/app")),
            ("https://github.com/acme/app/", Some("acme/app")),
            ("git@github.com:acme/app.git", Some("acme/app")),
            ("ssh://git@github.com/acme/my.app.git", Some("acme/my.app")),
            ("ssh://git@ghe.example.com:2222/acme/app", Some("acme/app")),
            ("/srv/git/app.git", None),
            ("../origin.git", None),
            ("file:///srv/git/acme/app.git", None),
            ("https://github.com/acme", None),
            ("https://github.com/acme/app/extra", None),
            ("git@github.com:/abs/path", None),
            ("C:\\repos\\app", None),
            ("", None),
        ] {
            assert_eq!(slug_of_url(url).as_deref(), slug, "{url}");
        }
    }

    #[test]
    fn actrc_parsing() {
        let mut platforms = BTreeMap::new();
        parse_actrc(
            "# comment\n\n-P ubuntu-latest=node:22-trixie-slim\n--platform Ubuntu-22.04=img:2\n-P=self-hosted=img:3\n--pull=false\n--container-architecture linux/amd64\n",
            &mut platforms,
        )
        .unwrap();
        assert_eq!(platforms["ubuntu-latest"], "node:22-trixie-slim");
        assert_eq!(platforms["ubuntu-22.04"], "img:2");
        assert_eq!(platforms["self-hosted"], "img:3");
        for dangerous in [
            "--matrix version:18",
            "-j build",
            "-n",
            "--bind",
            "-W other",
            "-s TOKEN=x",
            "--eventpath e.json",
            "-P nonsense",
        ] {
            let mut platforms = BTreeMap::new();
            assert!(
                parse_actrc(
                    &format!("-P ubuntu-latest=a\n{dangerous}\n"),
                    &mut platforms
                )
                .is_err(),
                "{dangerous}"
            );
            assert_eq!(platforms.len(), 1);
        }
    }

    #[test]
    fn an_actrc_problem_marks_every_job() {
        let mut s = settings();
        s.actrc_problem = Some(
            "/repo/.actrc: flag `--matrix` may change which jobs run or what they see".to_string(),
        );
        let job = single(OK, &s);
        assert_eq!(code(&job), Some(reason::UNSUPPORTED_ACTRC));
    }

    #[test]
    fn env_file_names_never_keep_values() {
        let names = env_file_names(
            "# c\nDEPLOY_TOKEN=hunter2\nexport other = x=y\n\nnot a pair\nlower=1\n",
        );
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["DEPLOY_TOKEN", "LOWER", "OTHER"]
        );
    }
}
