//! Reader for workflow files: just enough of the YAML to know which jobs
//! `act` should run and what each one needs (runner labels, secrets,
//! conditions). It never evaluates expressions; what it cannot read
//! reliably it reports as such, and preflight turns that into unknown.

use std::collections::{BTreeMap, BTreeSet};

use yaml_rust2::{Yaml, YamlLoader};

/// One workflow file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    /// File name inside the workflow directory, e.g. `ci.yml`.
    pub file: String,
    /// `name:`, or the file name when there is none (what `act` prints).
    pub name: String,
    /// The events of `on:`.
    pub events: Vec<String>,
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    /// `name:` as written (expressions unexpanded), or the id.
    pub name: String,
    pub needs: Vec<String>,
    /// The job's own `if:`, as written.
    pub if_expr: Option<String>,
    /// `uses:` of a reusable-workflow call.
    pub uses: Option<String>,
    pub runs_on: RunsOn,
    pub matrix: Matrix,
    pub has_container: bool,
    /// `permissions` (job, else workflow) grant `id-token`.
    pub id_token: bool,
    /// Everything the job subtree and the workflow-level `env` reference.
    pub refs: Refs,
    /// What the job's `if:` alone references.
    pub if_refs: Refs,
    /// [`Job::refs`] without the job's own `if:`: what the job reads once
    /// it runs (steps, `env`, `with`, step conditions, workflow `env`).
    pub body: Refs,
    /// The job's own `if:` reads the `needs` context.
    pub if_reads_needs: bool,
    /// What the steps do that depends on where they run.
    pub steps: Steps,
    /// The names under `secrets:` of a reusable-workflow call; `None` when
    /// there is no such mapping (`secrets: inherit` included).
    pub passes_secrets: Option<BTreeSet<String>>,
    /// Something in the job this reader does not understand.
    pub unreadable: Option<String>,
}

/// Facts about the steps of a job (or of a local composite action) beyond
/// the contexts they read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Steps {
    /// `uses: ./path` steps: actions in the repository itself.
    pub local_actions: BTreeSet<String>,
    /// Why a step cannot do locally what it does on GitHub.
    pub problem: Option<String>,
    /// A git command that needs more than the checked-out commit.
    pub history: Option<String>,
    /// A git command shows the commit itself (message, author): the answer
    /// is not a matter of the tree alone.
    pub shows_commit: bool,
    /// A checkout step asks for the whole history (`fetch-depth: 0`).
    pub full_history: bool,
}

impl Steps {
    pub fn merge(&mut self, other: &Steps) {
        self.local_actions
            .extend(other.local_actions.iter().cloned());
        if self.problem.is_none() {
            self.problem.clone_from(&other.problem);
        }
        if self.history.is_none() {
            self.history.clone_from(&other.history);
        }
        self.full_history |= other.full_history;
        self.shows_commit |= other.shows_commit;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsOn {
    /// Literal labels; all of them must be mapped.
    Labels(Vec<String>),
    /// Exactly `${{ matrix.<key> }}`.
    MatrixKey(String),
    /// Exactly `${{ vars.<NAME> || '<label>' }}`: a repository variable
    /// (upper case) that picks the runner, with a literal default.
    VarOr { var: String, label: String },
    /// Any other expression, or a shape without labels (`group:` only).
    Unresolved(String),
    /// No `runs-on` (a reusable-workflow call has none).
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Matrix {
    None,
    /// Written out in the file. `legs` is the number of combinations act
    /// runs (`include` and `exclude` applied the way act does), `None`
    /// when it cannot be counted; `values` holds the scalar values per
    /// key, `include` entries included.
    Static {
        legs: Option<usize>,
        values: BTreeMap<String, Vec<String>>,
    },
    /// Computed by an expression.
    Dynamic,
}

/// Contexts a piece of workflow text reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refs {
    /// Secret names, upper case.
    pub secrets: BTreeSet<String>,
    /// Variable names, upper case.
    pub vars: BTreeSet<String>,
    /// `github.token`.
    pub github_token: bool,
    /// `secrets[...]` with a computed key, `toJSON(secrets)` and the like.
    pub dynamic_secrets: bool,
    pub dynamic_vars: bool,
    /// Paths below `github.`, lower case, e.g. `event.pull_request.draft`.
    pub github: BTreeSet<String>,
    /// The subset of `github` read inside an `if:` (a condition decides
    /// whether work happens; elsewhere the value is only passed on).
    pub cond_github: BTreeSet<String>,
    /// Names below `env.`, upper case (`*` for a computed one).
    pub env: BTreeSet<String>,
    /// The subset of `env` read inside an `if:`.
    pub cond_env: BTreeSet<String>,
    /// Names below `runner.`, lower case (`*` for a computed one).
    pub runner: BTreeSet<String>,
    /// The subset of `runner` read inside an `if:`.
    pub cond_runner: BTreeSet<String>,
    /// An `if:` reads `needs`.
    pub cond_needs: bool,
    /// `inputs` is read, anywhere.
    pub inputs: bool,
    /// An `if:` reads `inputs`.
    pub cond_inputs: bool,
    /// `env:` entries by name, upper case, with what each value reads.
    pub env_defs: BTreeMap<String, EnvDef>,
}

/// What the value of an `env:` entry is computed from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvDef {
    pub github: BTreeSet<String>,
    pub env: BTreeSet<String>,
    pub runner: BTreeSet<String>,
    pub inputs: bool,
}

impl Refs {
    pub fn merge(&mut self, other: &Refs) {
        self.env.extend(other.env.iter().cloned());
        self.cond_env.extend(other.cond_env.iter().cloned());
        self.runner.extend(other.runner.iter().cloned());
        self.cond_runner.extend(other.cond_runner.iter().cloned());
        self.inputs |= other.inputs;
        self.cond_inputs |= other.cond_inputs;
        self.cond_needs |= other.cond_needs;
        for (name, def) in &other.env_defs {
            let entry = self.env_defs.entry(name.clone()).or_default();
            entry.github.extend(def.github.iter().cloned());
            entry.env.extend(def.env.iter().cloned());
            entry.runner.extend(def.runner.iter().cloned());
            entry.inputs |= def.inputs;
        }
        self.secrets.extend(other.secrets.iter().cloned());
        self.vars.extend(other.vars.iter().cloned());
        self.github.extend(other.github.iter().cloned());
        self.cond_github.extend(other.cond_github.iter().cloned());
        self.github_token |= other.github_token;
        self.dynamic_secrets |= other.dynamic_secrets;
        self.dynamic_vars |= other.dynamic_vars;
    }
}

/// Parse one workflow file. `Err` means the file is not a workflow this
/// reader can list jobs for (invalid YAML, no `jobs` mapping, ...).
pub fn parse(file: &str, text: &str) -> Result<Workflow, String> {
    let documents = YamlLoader::load_from_str(text).map_err(|err| err.to_string())?;
    let root = match documents.as_slice() {
        [one] => one,
        [] => return Err("the file is empty".to_string()),
        _ => return Err("more than one YAML document".to_string()),
    };
    let top = root
        .as_hash()
        .ok_or_else(|| "the top level is not a mapping".to_string())?;
    if has_merge_key(root) {
        return Err("YAML merge keys (`<<`) are not supported".to_string());
    }

    let mut name = file.to_string();
    let mut events = Vec::new();
    let mut jobs_node = None;
    let mut workflow_env = Refs::default();
    let mut workflow_id_token = false;
    for (key, value) in top {
        match key {
            // YAML 1.1 readers turn the key `on` into `true`.
            Yaml::Boolean(true) => events = parse_on(value)?,
            Yaml::String(key) => match key.as_str() {
                "name" => {
                    if let Some(text) = scalar(value).filter(|text| !text.trim().is_empty()) {
                        name = text;
                    }
                }
                "on" => events = parse_on(value)?,
                "jobs" => jobs_node = Some(value),
                "env" => {
                    scan_tree(value, false, &mut workflow_env);
                    define_env(value, &mut workflow_env);
                }
                "permissions" => workflow_id_token = grants_id_token(value),
                _ => {}
            },
            _ => {}
        }
    }
    let jobs_hash = jobs_node
        .and_then(Yaml::as_hash)
        .ok_or_else(|| "no `jobs` mapping".to_string())?;
    let mut jobs = Vec::new();
    for (key, value) in jobs_hash {
        let id = scalar(key).ok_or_else(|| "a job id is not a string".to_string())?;
        jobs.push(parse_job(id, value, &workflow_env, workflow_id_token));
    }
    Ok(Workflow {
        file: file.to_string(),
        name,
        events,
        jobs,
    })
}

fn parse_on(value: &Yaml) -> Result<Vec<String>, String> {
    match value {
        Yaml::String(event) => Ok(vec![event.clone()]),
        Yaml::Array(items) => items
            .iter()
            .map(|item| {
                scalar(item)
                    .ok_or_else(|| "`on` holds something that is not an event name".to_string())
            })
            .collect(),
        Yaml::Hash(map) => map
            .keys()
            .map(|key| {
                scalar(key).ok_or_else(|| "`on` has a key that is not an event name".to_string())
            })
            .collect(),
        _ => Err("`on` is neither a name, a list nor a mapping".to_string()),
    }
}

fn parse_job(id: String, node: &Yaml, workflow_env: &Refs, workflow_id_token: bool) -> Job {
    let mut job = Job {
        name: id.clone(),
        id,
        needs: Vec::new(),
        if_expr: None,
        uses: None,
        runs_on: RunsOn::Missing,
        matrix: Matrix::None,
        has_container: false,
        id_token: workflow_id_token,
        refs: workflow_env.clone(),
        if_refs: Refs::default(),
        body: workflow_env.clone(),
        if_reads_needs: false,
        steps: Steps::default(),
        passes_secrets: None,
        unreadable: None,
    };
    let Some(map) = node.as_hash() else {
        job.unreadable = Some("the job is not a mapping".to_string());
        return job;
    };
    for (key, value) in map {
        let Some(key) = key.as_str() else { continue };
        // `concurrency` names a queue on GitHub; the job never sees it.
        // `runs-on: ${{ vars.X || 'label' }}` is judged as a runner.
        let judged_elsewhere = match key {
            "if" | "concurrency" => true,
            "runs-on" => matches!(parse_runs_on(value), RunsOn::VarOr { .. }),
            _ => false,
        };
        if !judged_elsewhere {
            scan_tree(value, false, &mut job.body);
        }
        match key {
            "name" => {
                if let Some(text) = scalar(value).filter(|text| !text.is_empty()) {
                    job.name = text;
                }
            }
            "needs" => match value {
                Yaml::Array(items) => job.needs = items.iter().filter_map(scalar).collect(),
                other => job.needs = scalar(other).into_iter().collect(),
            },
            "if" => match scalar(value) {
                Some(text) => {
                    scan_text(&text, true, &mut job.if_refs);
                    job.if_reads_needs =
                        !word_positions(&text.to_ascii_lowercase(), "needs").is_empty();
                    job.if_expr = Some(text);
                }
                None => job.unreadable = Some("`if` is not a scalar".to_string()),
            },
            "uses" => match scalar(value) {
                Some(text) => job.uses = Some(text),
                None => job.unreadable = Some("`uses` is not a string".to_string()),
            },
            "runs-on" => job.runs_on = parse_runs_on(value),
            "env" => define_env(value, &mut job.body),
            "container" => job.has_container = !matches!(value, Yaml::Null),
            "permissions" => job.id_token = grants_id_token(value),
            "steps" => job.steps = scan_steps(value),
            "secrets" => {
                job.passes_secrets = value.as_hash().map(|map| {
                    map.keys()
                        .filter_map(scalar)
                        .map(|name| name.to_ascii_uppercase())
                        .collect()
                });
            }
            "strategy" => {
                if let Some(matrix) = value
                    .as_hash()
                    .and_then(|s| s.get(&Yaml::String("matrix".into())))
                {
                    job.matrix = parse_matrix(matrix);
                }
            }
            _ => {}
        }
    }
    job.refs = job.body.clone();
    job.refs.merge(&job.if_refs);
    job
}

/// A local action (`action.yml`): what a job that uses it reads and does.
/// Only a composite action has steps of its own; a JavaScript or Docker
/// action runs the same code here and on GitHub.
pub fn parse_action(text: &str) -> Result<(Refs, Steps), String> {
    let documents = YamlLoader::load_from_str(text).map_err(|err| err.to_string())?;
    let root = match documents.as_slice() {
        [one] => one,
        _ => return Err("not a single YAML document".to_string()),
    };
    if has_merge_key(root) {
        return Err("YAML merge keys (`<<`) are not supported".to_string());
    }
    let get = |node: &Yaml, key: &str| -> Option<Yaml> {
        node.as_hash()?.get(&Yaml::String(key.into())).cloned()
    };
    let runs = get(root, "runs").ok_or_else(|| "no `runs` mapping".to_string())?;
    let mut refs = Refs::default();
    if let Some(inputs) = get(root, "inputs") {
        scan_tree(&inputs, false, &mut refs);
    }
    scan_tree(&runs, false, &mut refs);
    let steps = get(&runs, "steps").map_or_else(Steps::default, |steps| scan_steps(&steps));
    Ok((refs, steps))
}

/// Actions that ask GitHub, or the remote, which files a pull request
/// changes. Neither can be asked about a branch that is only local.
const CHANGED_FILES_ACTIONS: &[&str] = &[
    "dorny/paths-filter",
    "tj-actions/changed-files",
    "step-security/changed-files",
    "tj-actions/verify-changed-files",
];

fn scan_steps(steps: &Yaml) -> Steps {
    let mut out = Steps::default();
    let mut problem = |text: String| {
        out.problem.get_or_insert(text);
    };
    let mut local_actions = BTreeSet::new();
    let mut history = None;
    let mut full_history = false;
    let mut shows_commit = false;
    let key = |name: &str| Yaml::String(name.to_string());
    for step in steps.as_vec().into_iter().flatten() {
        let Some(step) = step.as_hash() else { continue };
        if let Some(uses) = step.get(&key("uses")).and_then(scalar) {
            let name = uses.split('@').next().unwrap_or("").to_ascii_lowercase();
            let with = |wanted: &str| {
                step.get(&key("with"))
                    .and_then(Yaml::as_hash)
                    .and_then(|with| with.get(&key(wanted)))
                    .and_then(scalar)
            };
            if uses.starts_with("./") {
                local_actions.insert(uses.clone());
            } else if name == "actions/checkout" {
                for input in ["ref", "repository"] {
                    if with(input).is_some_and(|value| value.contains("${{")) {
                        problem(format!(
                            "checks out a computed `{input}`, which act fetches from GitHub instead of using the local commit"
                        ));
                    }
                }
                full_history |= with("fetch-depth").is_some_and(|depth| depth.trim() == "0");
            } else if CHANGED_FILES_ACTIONS.contains(&name.as_str()) {
                problem(format!(
                    "{name} asks GitHub which files the pull request changes; there is no pull request yet"
                ));
            }
        }
        if let Some(script) = step.get(&key("run")).and_then(scalar) {
            if reads_shell_variable(&script, "ACT") {
                problem("a script reads $ACT, which is only set by act".to_string());
            }
            for command in git_commands(&script) {
                match git_needs(&command) {
                    GitNeeds::Commit => {
                        shows_commit |= matches!(
                            command[0].as_str(),
                            "log" | "shortlog" | "show" | "rev-list" | "branch" | "diff-tree"
                        );
                    }
                    GitNeeds::History => {
                        history.get_or_insert(format!("git {}", command.join(" ")));
                    }
                    GitNeeds::Never(why) => {
                        problem(format!("runs `git {}`, {why}", command.join(" ")));
                    }
                }
            }
        }
    }
    out.local_actions = local_actions;
    out.history = history;
    out.full_history = full_history;
    out.shows_commit = shows_commit;
    out
}

/// Does a shell script read `$NAME` or `${NAME...}`?
fn reads_shell_variable(script: &str, name: &str) -> bool {
    script.match_indices('$').any(|(at, _)| {
        let rest = &script[at + 1..];
        let rest = rest.strip_prefix('{').unwrap_or(rest);
        rest.strip_prefix(name).is_some_and(|after| {
            !after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// The git commands of a shell script, as the words after `git` with
/// git's own options removed. Reading, not parsing: a command that is
/// built at run time is not seen.
fn git_commands(script: &str) -> Vec<Vec<String>> {
    let joined = script.replace("\\\n", " ");
    let mut out = Vec::new();
    for line in joined.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        for part in line.split(['|', ';', '&', '(', ')', '`']) {
            let words: Vec<&str> = part
                .split_whitespace()
                .map(|word| word.trim_matches(|c| c == '"' || c == '\''))
                .collect();
            let Some(at) = words.iter().position(|word| {
                *word == "git" || word.ends_with("/git") || word.ends_with("=git")
            }) else {
                continue;
            };
            // `echo git ...`, `apt-get install git`: not a command.
            let plain = words[..at].iter().all(|word| {
                word.contains('=')
                    || matches!(
                        *word,
                        "if" | "then"
                            | "else"
                            | "elif"
                            | "while"
                            | "until"
                            | "do"
                            | "!"
                            | "["
                            | "[["
                            | "test"
                            | "-n"
                            | "-z"
                            | "exec"
                            | "time"
                            | "sudo"
                            | "command"
                            | "env"
                            | "{"
                    )
                    || word.ends_with('$')
            });
            if !plain {
                continue;
            }
            let mut rest = words[at + 1..].iter();
            let mut command: Vec<String> = Vec::new();
            while let Some(word) = rest.next() {
                match *word {
                    "-C" | "-c" | "--git-dir" | "--work-tree" => {
                        rest.next();
                    }
                    option if option.starts_with('-') => {}
                    first => {
                        command.push(first.to_string());
                        command.extend(rest.by_ref().map(|word| word.to_string()));
                    }
                }
            }
            if !command.is_empty() {
                out.push(command);
            }
        }
    }
    out
}

enum GitNeeds {
    /// The commit that is checked out is enough.
    Commit,
    /// Older commits or the target branch.
    History,
    /// Something a local checkout does not have, or has differently.
    Never(&'static str),
}

fn git_needs(command: &[String]) -> GitNeeds {
    let arguments = &command[1..];
    let one_commit = || {
        arguments.iter().enumerate().any(|(index, word)| {
            matches!(word.as_str(), "-1" | "-n1" | "--max-count=1")
                || (word == "-n" && arguments.get(index + 1).is_some_and(|n| n == "1"))
        })
    };
    // On GitHub HEAD is the merge of the pull request, whose first parent
    // is the target branch; locally it is the branch itself.
    if arguments
        .iter()
        .any(|word| word.contains("HEAD^") || word.contains("HEAD~"))
    {
        return GitNeeds::Never(
            "and the commits before HEAD are not the same locally as on GitHub, where HEAD is a merge",
        );
    }
    match command[0].as_str() {
        "fetch" | "pull" | "push" | "ls-remote" | "remote" => {
            GitNeeds::Never("but a local check has no remote")
        }
        "describe" | "tag" => GitNeeds::Never("but a local check has no tags"),
        "log" | "shortlog" | "rev-list" if one_commit() => GitNeeds::Commit,
        "log" | "shortlog" | "rev-list" | "merge-base" | "blame" | "cherry" | "show-branch"
        | "whatchanged" => GitNeeds::History,
        "diff" | "diff-tree" | "show" | "checkout" | "switch" | "rev-parse" | "cat-file"
        | "worktree" | "archive" | "ls-tree" | "restore" | "merge" | "rebase"
            if arguments.iter().any(|word| {
                let lower = word.to_ascii_lowercase();
                word.contains("..") && !word.contains("../") && !word.ends_with("..")
                    || word.contains("origin/")
                    || word.contains("refs/remotes")
                    || ["base.sha", "base_ref", "base_sha", "$base", "${base"]
                        .iter()
                        .any(|name| lower.contains(name))
            }) =>
        {
            GitNeeds::History
        }
        _ => GitNeeds::Commit,
    }
}

fn parse_runs_on(value: &Yaml) -> RunsOn {
    fn labels(items: &[Yaml]) -> RunsOn {
        let mut out = Vec::new();
        for item in items {
            match scalar(item) {
                Some(label) if !label.contains("${{") && !label.trim().is_empty() => {
                    out.push(label)
                }
                Some(label) => return RunsOn::Unresolved(label),
                None => return RunsOn::Unresolved("a label that is not a string".to_string()),
            }
        }
        if out.is_empty() {
            RunsOn::Unresolved("an empty list".to_string())
        } else {
            RunsOn::Labels(out)
        }
    }
    match value {
        Yaml::Array(items) => labels(items),
        Yaml::Hash(map) => match map.get(&Yaml::String("labels".into())) {
            Some(Yaml::Array(items)) => labels(items),
            Some(other) => match scalar(other) {
                Some(label) => labels(&[Yaml::String(label)]),
                None => RunsOn::Unresolved("`labels` of an unexpected shape".to_string()),
            },
            None => RunsOn::Unresolved("a runner group without labels".to_string()),
        },
        other => match scalar(other) {
            Some(text) => match matrix_key(&text) {
                Some(key) => RunsOn::MatrixKey(key),
                None if var_or_label(&text).is_some() => {
                    let (var, label) = var_or_label(&text).unwrap_or_default();
                    RunsOn::VarOr { var, label }
                }
                None if text.contains("${{") => RunsOn::Unresolved(text),
                None if text.trim().is_empty() => RunsOn::Unresolved("an empty label".to_string()),
                None => RunsOn::Labels(vec![text]),
            },
            None => RunsOn::Unresolved("a value of an unexpected shape".to_string()),
        },
    }
}

/// `key` when `text` is exactly `${{ matrix.key }}`.
fn matrix_key(text: &str) -> Option<String> {
    let inner = text.trim().strip_prefix("${{")?.strip_suffix("}}")?.trim();
    let key = inner.strip_prefix("matrix.")?;
    let plain = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    plain.then(|| key.to_string())
}

/// `(NAME, label)` when `text` is exactly `${{ vars.NAME || 'label' }}`.
fn var_or_label(text: &str) -> Option<(String, String)> {
    let inner = text.trim().strip_prefix("${{")?.strip_suffix("}}")?;
    let (var, label) = inner.split_once("||")?;
    let var = var.trim().strip_prefix("vars.")?;
    let label = label.trim().strip_prefix('\'')?.strip_suffix('\'')?;
    let plain = |text: &str, extra: &[u8]| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || extra.contains(&b))
    };
    (plain(var, b"") && plain(label, b"-.")).then(|| (var.to_ascii_uppercase(), label.to_string()))
}

fn parse_matrix(node: &Yaml) -> Matrix {
    let Some(map) = node.as_hash() else {
        // `matrix: ${{ fromJSON(...) }}`
        return Matrix::Dynamic;
    };
    let mut values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // As act reads it: the keys with their value lists, and the entries
    // of `include` and `exclude`.
    let mut keys: Vec<(String, Vec<Yaml>)> = Vec::new();
    let mut include: Vec<Vec<(String, Yaml)>> = Vec::new();
    let mut exclude: Vec<Vec<(String, Yaml)>> = Vec::new();
    for (key, value) in map {
        let Some(key) = scalar(key) else {
            return Matrix::Dynamic;
        };
        if has_expression(value) {
            return Matrix::Dynamic;
        }
        match key.as_str() {
            "include" | "exclude" => {
                let Some(entries) = value.as_vec() else {
                    return Matrix::Dynamic;
                };
                for entry in entries {
                    let Some(entry) = entry.as_hash() else {
                        return Matrix::Dynamic;
                    };
                    let mut pairs = Vec::new();
                    for (inner_key, inner_value) in entry {
                        let Some(inner_key) = scalar(inner_key) else {
                            return Matrix::Dynamic;
                        };
                        if key == "include" {
                            if let Some(text) = scalar(inner_value) {
                                values.entry(inner_key.clone()).or_default().push(text);
                            }
                        }
                        pairs.push((inner_key, inner_value.clone()));
                    }
                    if key == "include" {
                        include.push(pairs);
                    } else {
                        exclude.push(pairs);
                    }
                }
            }
            _ => {
                let Some(items) = value.as_vec() else {
                    return Matrix::Dynamic;
                };
                let list = values.entry(key.clone()).or_default();
                for item in items {
                    // A mapping or list as a matrix value: it counts as a
                    // leg but cannot be a runner label.
                    list.push(scalar(item).unwrap_or_default());
                }
                keys.push((key, items.clone()));
            }
        }
    }
    Matrix::Static {
        legs: matrix_legs(&keys, &include, &exclude),
        values,
    }
}

fn has_expression(node: &Yaml) -> bool {
    match node {
        Yaml::String(text) => text.contains("${{"),
        Yaml::Array(items) => items.iter().any(has_expression),
        Yaml::Hash(map) => map
            .iter()
            .any(|(key, value)| has_expression(key) || has_expression(value)),
        _ => false,
    }
}

/// How many legs act runs for a matrix that is written out, following
/// act's own expansion: the product of the keys, minus every combination
/// an `exclude` entry matches (on the keys both have), then every
/// `include` entry either extends the combinations whose original keys it
/// agrees with or, when there is none, becomes a leg of its own. `None`
/// when the count is not certain (too large, or no leg at all).
fn matrix_legs(
    keys: &[(String, Vec<Yaml>)],
    include: &[Vec<(String, Yaml)>],
    exclude: &[Vec<(String, Yaml)>],
) -> Option<usize> {
    const LIMIT: usize = 4096;
    let mut combos: Vec<Vec<(&str, &Yaml)>> = Vec::new();
    if !keys.is_empty() {
        combos.push(Vec::new());
        for (key, items) in keys {
            if combos.len().checked_mul(items.len())? > LIMIT {
                return None;
            }
            combos = combos
                .iter()
                .flat_map(|combo| {
                    items.iter().map(move |item| {
                        let mut next = combo.clone();
                        next.push((key.as_str(), item));
                        next
                    })
                })
                .collect();
        }
    }
    // Agreement on the keys both sides have; a key only one side has
    // does not stand in the way.
    let agrees = |combo: &[(&str, &Yaml)], entry: &[(String, Yaml)]| {
        combo.iter().all(|(key, value)| {
            entry
                .iter()
                .all(|(other, wanted)| other != key || wanted == *value)
        })
    };
    combos.retain(|combo| !exclude.iter().any(|entry| agrees(combo, entry)));
    let extra = include
        .iter()
        .filter(|entry| !combos.iter().any(|combo| agrees(combo, entry)))
        .count();
    match combos.len() + extra {
        0 => None,
        legs => Some(legs),
    }
}

/// The images a workflow file names outside the runner map: `container:`
/// and `services:` of its jobs and `uses: docker://...` steps. An image
/// that is an expression is returned as written (with its `${{`).
pub fn images(text: &str) -> Vec<String> {
    let Ok(documents) = YamlLoader::load_from_str(text) else {
        return Vec::new();
    };
    let key = |name: &str| Yaml::String(name.to_string());
    let image_of = |node: &Yaml| match node {
        Yaml::Hash(map) => map.get(&key("image")).and_then(scalar),
        other => scalar(other),
    };
    let mut out = Vec::new();
    let jobs = documents
        .first()
        .and_then(Yaml::as_hash)
        .and_then(|top| top.get(&key("jobs")))
        .and_then(Yaml::as_hash);
    for job in jobs.into_iter().flat_map(|jobs| jobs.values()) {
        let Some(job) = job.as_hash() else { continue };
        out.extend(job.get(&key("container")).and_then(image_of));
        if let Some(services) = job.get(&key("services")).and_then(Yaml::as_hash) {
            out.extend(services.values().filter_map(image_of));
        }
        for step in job
            .get(&key("steps"))
            .and_then(Yaml::as_vec)
            .into_iter()
            .flatten()
        {
            let uses = step
                .as_hash()
                .and_then(|step| step.get(&key("uses")))
                .and_then(scalar);
            if let Some(image) = uses
                .as_deref()
                .and_then(|uses| uses.strip_prefix("docker://"))
            {
                out.push(image.to_string());
            }
        }
    }
    out.retain(|image| !image.trim().is_empty());
    out.sort();
    out.dedup();
    out
}

fn grants_id_token(node: &Yaml) -> bool {
    match node {
        Yaml::String(all) => all == "write-all",
        Yaml::Hash(map) => map
            .get(&Yaml::String("id-token".into()))
            .and_then(scalar)
            .is_some_and(|level| level != "none"),
        _ => false,
    }
}

fn has_merge_key(node: &Yaml) -> bool {
    match node {
        Yaml::Hash(map) => map
            .iter()
            .any(|(key, value)| key.as_str() == Some("<<") || has_merge_key(value)),
        Yaml::Array(items) => items.iter().any(has_merge_key),
        _ => false,
    }
}

/// A scalar as text, the way it would read in an expression.
fn scalar(node: &Yaml) -> Option<String> {
    match node {
        Yaml::String(text) | Yaml::Real(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        Yaml::Boolean(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Collect context references from every string below `node`. Values of
/// `if:` keys are expressions as a whole; everywhere else only the text
/// inside `${{ }}` is.
fn scan_tree(node: &Yaml, whole: bool, refs: &mut Refs) {
    match node {
        Yaml::String(text) => scan_text(text, whole, refs),
        Yaml::Array(items) => items.iter().for_each(|item| scan_tree(item, false, refs)),
        Yaml::Hash(map) => {
            for (key, value) in map {
                // It decides whether a failure counts.
                if let (Some("continue-on-error"), Some(text)) = (key.as_str(), value.as_str()) {
                    if text.contains("${{") {
                        scan_text(text, true, refs);
                    }
                    continue;
                }
                scan_tree(value, key.as_str() == Some("if"), refs);
                if key.as_str() == Some("env") {
                    define_env(value, refs);
                }
            }
        }
        _ => {}
    }
}

/// Note what each entry of an `env:` mapping is computed from.
fn define_env(node: &Yaml, refs: &mut Refs) {
    for (name, value) in node.as_hash().into_iter().flatten() {
        let Some(name) = scalar(name) else { continue };
        let mut found = Refs::default();
        scan_tree(value, false, &mut found);
        let entry = refs.env_defs.entry(name.to_ascii_uppercase()).or_default();
        entry.github.extend(found.github);
        entry.env.extend(found.env);
        entry.runner.extend(found.runner);
        entry.inputs |= found.inputs;
    }
}

/// Collect the context references of `text`: all of it when `whole`,
/// otherwise only what is inside `${{ }}`.
pub fn scan_text(text: &str, whole: bool, refs: &mut Refs) {
    if whole {
        scan_expression(text, true, refs);
        return;
    }
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        let after = &rest[start + 3..];
        let end = after.find("}}").unwrap_or(after.len());
        scan_expression(&after[..end], false, refs);
        rest = &after[end..];
    }
}

fn scan_expression(expression: &str, condition: bool, refs: &mut Refs) {
    // Context names are case-insensitive in the expression language.
    let lower = expression.to_ascii_lowercase();
    let mut found = Refs::default();
    for (context, names, dynamic) in [
        ("secrets", &mut found.secrets, &mut found.dynamic_secrets),
        ("vars", &mut found.vars, &mut found.dynamic_vars),
    ] {
        for (name, is_dynamic) in context_uses(&lower, context) {
            match name {
                Some(name) => {
                    names.insert(name.to_ascii_uppercase());
                }
                None => *dynamic |= is_dynamic,
            }
        }
    }
    let mut github_dynamic = false;
    for position in word_positions(&lower, "github") {
        let after = &lower[position + "github".len()..];
        if let Some(path) = after.strip_prefix('.') {
            let end = path
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*')))
                .unwrap_or(path.len());
            let path = path[..end].trim_end_matches('.');
            if path == "token" {
                found.github_token = true;
            }
            found.github.insert(path.to_string());
        } else if after.trim_start().starts_with('[') {
            let key = after.trim_start()[1..].trim_start();
            if key.starts_with("'token'") {
                found.github_token = true;
            }
            github_dynamic = true;
        } else if after.trim_start().starts_with([')', ',']) {
            // toJSON(github) hands over everything, the token included.
            found.github_token = true;
            github_dynamic = true;
        }
    }
    if github_dynamic {
        found.github.insert("*".to_string());
    }
    for (name, _) in context_uses(&lower, "env") {
        found
            .env
            .insert(name.map_or_else(|| "*".to_string(), |name| name.to_ascii_uppercase()));
    }
    found.runner = context_uses(&lower, "runner")
        .into_iter()
        .map(|(name, _)| name.unwrap_or_else(|| "*".to_string()))
        .collect();
    found.inputs = !word_positions(&lower, "inputs").is_empty();
    if condition {
        found.cond_github = found.github.clone();
        found.cond_env = found.env.clone();
        found.cond_runner = found.runner.clone();
        found.cond_needs = !word_positions(&lower, "needs").is_empty();
        found.cond_inputs = found.inputs;
    }
    refs.merge(&found);
}

/// Uses of `context` (`secrets`, `vars`) in a lower-cased expression:
/// `(Some(name), _)` for `.name` and `['name']`, `(None, true)` for a use
/// whose key cannot be read (`secrets[x]`, `toJSON(secrets)`).
fn context_uses(lower: &str, context: &str) -> Vec<(Option<String>, bool)> {
    let mut out = Vec::new();
    for position in word_positions(lower, context) {
        let after = &lower[position + context.len()..];
        if let Some(rest) = after.strip_prefix('.') {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(rest.len());
            if end > 0 && &rest[..end] != "*" {
                out.push((Some(rest[..end].to_string()), false));
            } else {
                out.push((None, true));
            }
            continue;
        }
        let trimmed = after.trim_start();
        if let Some(index) = trimmed.strip_prefix('[') {
            let index = index.trim_start();
            let literal = index
                .chars()
                .next()
                .filter(|quote| *quote == '\'' || *quote == '"')
                .and_then(|quote| {
                    let body = &index[1..];
                    let end = body.find(quote)?;
                    body[end + 1..]
                        .trim_start()
                        .starts_with(']')
                        .then(|| body[..end].to_string())
                });
            match literal {
                Some(name) if !name.is_empty() => out.push((Some(name), false)),
                _ => out.push((None, true)),
            }
        } else if trimmed.starts_with([')', ',']) {
            out.push((None, true));
        }
    }
    out
}

/// Byte offsets where `word` stands as a context name of its own: not part
/// of a longer identifier and not a property of something else.
fn word_positions(lower: &str, word: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..].find(word) {
        let start = from + found;
        let end = start + word.len();
        let before = lower[..start].chars().next_back();
        let after = lower[end..].chars().next();
        let part_of_word =
            |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !part_of_word(before) && before != Some('.') && !part_of_word(after) {
            out.push(start);
        }
        from = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Workflow {
        parse("ci.yml", text).unwrap()
    }

    fn job(body: &str) -> Job {
        let text = format!("on: pull_request\njobs:\n  j:\n{body}");
        one(&text).jobs.remove(0)
    }

    fn names(set: &BTreeSet<String>) -> Vec<&str> {
        set.iter().map(String::as_str).collect()
    }

    #[test]
    fn on_forms() {
        let jobs = "\njobs:\n  a:\n    runs-on: x\n";
        assert_eq!(one(&format!("on: push{jobs}")).events, ["push"]);
        assert_eq!(
            one(&format!("on: [push, pull_request]{jobs}")).events,
            ["push", "pull_request"]
        );
        assert_eq!(
            one(&format!("\"on\":\n  - pull_request{jobs}")).events,
            ["pull_request"]
        );
        assert_eq!(
            one(&format!(
                "on:\n  pull_request:\n    branches: [main]\n  workflow_call:{jobs}"
            ))
            .events,
            ["pull_request", "workflow_call"]
        );
        assert_eq!(one(&format!("true: push{jobs}")).events, ["push"]);
        assert!(parse("ci.yml", &format!("on: 5{jobs}")).is_err());
        // No `on` at all: no events, so never planned.
        assert!(one("jobs:\n  a:\n    runs-on: x\n").events.is_empty());
    }

    #[test]
    fn workflow_name_falls_back_to_the_file_name() {
        assert_eq!(one("name: My CI\non: push\njobs: {}\n").name, "My CI");
        assert_eq!(
            parse("unnamed.yml", "on: push\njobs: {}\n").unwrap().name,
            "unnamed.yml"
        );
        assert_eq!(
            parse("e.yml", "name: \"\"\non: push\njobs: {}\n")
                .unwrap()
                .name,
            "e.yml"
        );
    }

    #[test]
    fn unreadable_files() {
        assert!(parse("a.yml", "name: x\n  bad: [\n").is_err());
        assert!(parse("a.yml", "").is_err());
        assert!(parse("a.yml", "- a\n- b\n").is_err());
        assert!(parse("a.yml", "on: push\n").unwrap_err().contains("jobs"));
        assert!(parse("a.yml", "on: push\njobs: [a]\n").is_err());
        assert!(parse("a.yml", "a: 1\n---\nb: 2\n").is_err());
        let merged = "on: push\nx: &base\n  runs-on: ubuntu-latest\njobs:\n  a:\n    <<: *base\n";
        assert!(parse("a.yml", merged).unwrap_err().contains("merge"));
        let not_a_map = one("on: push\njobs:\n  a: nope\n");
        assert!(not_a_map.jobs[0].unreadable.is_some());
    }

    #[test]
    fn runs_on_shapes() {
        assert_eq!(
            job("    runs-on: ubuntu-latest\n").runs_on,
            RunsOn::Labels(vec!["ubuntu-latest".into()])
        );
        assert_eq!(
            job("    runs-on: [self-hosted, linux]\n").runs_on,
            RunsOn::Labels(vec!["self-hosted".into(), "linux".into()])
        );
        assert_eq!(
            job("    runs-on:\n      group: big\n      labels: [ubuntu-latest, gpu]\n").runs_on,
            RunsOn::Labels(vec!["ubuntu-latest".into(), "gpu".into()])
        );
        assert_eq!(
            job("    runs-on:\n      group: big\n      labels: ubuntu-latest\n").runs_on,
            RunsOn::Labels(vec!["ubuntu-latest".into()])
        );
        assert!(matches!(
            job("    runs-on:\n      group: big\n").runs_on,
            RunsOn::Unresolved(_)
        ));
        assert_eq!(
            job("    runs-on: ${{ matrix.os }}\n").runs_on,
            RunsOn::MatrixKey("os".into())
        );
        assert_eq!(
            job("    runs-on: \"${{matrix.os}}\"\n").runs_on,
            RunsOn::MatrixKey("os".into())
        );
        assert!(matches!(
            job("    runs-on: ${{ inputs.runner }}\n").runs_on,
            RunsOn::Unresolved(_)
        ));
        assert!(matches!(
            job("    runs-on: ${{ matrix.os.name }}\n").runs_on,
            RunsOn::Unresolved(_)
        ));
        assert!(matches!(
            job("    runs-on: [ubuntu-latest, \"${{ matrix.x }}\"]\n").runs_on,
            RunsOn::Unresolved(_)
        ));
        assert!(matches!(
            job("    runs-on: []\n").runs_on,
            RunsOn::Unresolved(_)
        ));
        assert_eq!(
            job("    uses: ./.github/workflows/r.yml\n").runs_on,
            RunsOn::Missing
        );
    }

    fn legs(matrix: &str) -> Option<usize> {
        let text: String = matrix
            .lines()
            .map(|line| format!("        {line}\n"))
            .collect();
        match job(&format!(
            "    runs-on: x\n    strategy:\n      matrix:\n{text}"
        ))
        .matrix
        {
            Matrix::Static { legs, .. } => legs,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn matrix_include_and_exclude_are_expanded_like_act_does() {
        // The example of the GitHub documentation: 2 x 2, two includes
        // that extend combinations, three that are legs of their own.
        assert_eq!(
            legs("fruit: [apple, pear]\nanimal: [cat, dog]\ninclude:\n  - color: green\n  - color: pink\n    animal: cat\n  - fruit: apple\n    shape: circle\n  - fruit: banana\n  - fruit: banana\n    animal: cat\n"),
            Some(6)
        );
        // An include that agrees with a combination adds no leg.
        assert_eq!(
            legs("os: [a, b]\nv: [1, 2]\ninclude:\n  - os: a\n    v: 1\n    extra: x\n"),
            Some(4)
        );
        // One that names a new value does.
        assert_eq!(
            legs("os: [a, b]\nv: [1, 2]\ninclude:\n  - os: c\n    v: 1\n"),
            Some(5)
        );
        // Only new keys: added to every combination.
        assert_eq!(legs("os: [a, b]\ninclude:\n  - extra: x\n"), Some(2));
        // Excludes match on the keys they name.
        assert_eq!(
            legs("os: [a, b]\nv: [1, 2, 3]\nexclude:\n  - os: a\n    v: 2\n"),
            Some(5)
        );
        assert_eq!(
            legs("os: [a, b]\nv: [1, 2, 3]\nexclude:\n  - os: a\n"),
            Some(3)
        );
        assert_eq!(
            legs("os: [a, b]\nv: [1, 2, 3]\nexclude:\n  - os: a\n  - v: 3\n"),
            Some(2)
        );
        // Excluded first, then included again as a leg of its own.
        assert_eq!(
            legs("os: [a, b]\nexclude:\n  - os: b\ninclude:\n  - os: b\n    v: 9\n"),
            Some(2)
        );
        // `18` and `"18"` are different values.
        assert_eq!(legs("v: [18, 20]\nexclude:\n  - v: \"18\"\n"), Some(2));
        assert_eq!(legs("v: [18, 20]\nexclude:\n  - v: 18\n"), Some(1));
        // Only includes: one leg each.
        assert_eq!(legs("include:\n  - os: a\n  - os: b\n  - os: c\n"), Some(3));
        // Nothing left: not certain what act does, so not counted.
        assert_eq!(legs("os: [a]\nexclude:\n  - os: a\n"), None);
        assert_eq!(legs("os: []\n"), None);
        // An expression anywhere makes it dynamic.
        assert_eq!(
            job("    runs-on: x\n    strategy:\n      matrix:\n        os: [a]\n        exclude:\n          - os: ${{ inputs.skip }}\n").matrix,
            Matrix::Dynamic
        );
    }

    #[test]
    fn images_named_by_a_workflow() {
        let text = "on: push\njobs:\n  a:\n    runs-on: x\n    container: python:3.12-slim\n    services:\n      db:\n        image: postgres:16\n      cache:\n        image: redis:7\n    steps:\n      - uses: docker://alpine:3.20\n      - uses: actions/checkout@v4\n      - run: echo hi\n  b:\n    runs-on: x\n    container:\n      image: ${{ matrix.image }}\n  c:\n    runs-on: x\n";
        assert_eq!(
            images(text),
            [
                "${{ matrix.image }}",
                "alpine:3.20",
                "postgres:16",
                "python:3.12-slim",
                "redis:7"
            ]
        );
        assert!(images("not: [valid").is_empty());
        assert!(images("on: push\njobs:\n  a:\n    runs-on: x\n").is_empty());
    }

    #[test]
    fn conditions_are_told_apart_from_values() {
        let j = job("    if: github.actor == 'a'\n    runs-on: x\n    env:\n      S: ${{ github.sha }}\n    steps:\n      - if: github.head_ref == 'b' && github.event_name == 'push'\n        run: echo ${{ github.run_id }}\n      - if: ${{ needs.x.outputs.y }}\n        run: echo\n");
        let set = |refs: &BTreeSet<String>| refs.iter().cloned().collect::<Vec<_>>().join(",");
        assert_eq!(set(&j.body.cond_github), "event_name,head_ref");
        assert_eq!(set(&j.body.github), "event_name,head_ref,run_id,sha");
        assert_eq!(set(&j.refs.github), "actor,event_name,head_ref,run_id,sha");
        assert_eq!(set(&j.if_refs.github), "actor");
        assert!(!j.if_reads_needs);
        assert!(job("    if: needs.a.result == 'success'\n    runs-on: x\n").if_reads_needs);
        assert!(
            job("    if: ${{ always() && contains(needs.*.result, 'x') }}\n    runs-on: x\n")
                .if_reads_needs
        );
    }

    #[test]
    fn matrix_shapes() {
        assert_eq!(job("    runs-on: x\n").matrix, Matrix::None);
        let plain = job("    runs-on: x\n    strategy:\n      matrix:\n        os: [a, b]\n        v: [1, 2, 3]\n");
        let Matrix::Static { legs, values } = plain.matrix else {
            panic!()
        };
        assert_eq!(legs, Some(6));
        assert_eq!(values["os"], ["a", "b"]);
        assert_eq!(values["v"], ["1", "2", "3"]);

        let include = job(
            "    runs-on: x\n    strategy:\n      matrix:\n        os: [a]\n        include:\n          - os: b\n            extra: 1\n",
        );
        let Matrix::Static { legs, values } = include.matrix else {
            panic!()
        };
        assert_eq!(legs, Some(2));
        assert_eq!(values["os"], ["a", "b"]);

        let exclude = job("    runs-on: x\n    strategy:\n      matrix:\n        os: [a, b]\n        exclude:\n          - os: b\n");
        assert!(matches!(
            exclude.matrix,
            Matrix::Static { legs: Some(1), .. }
        ));
        let only_include = job(
            "    runs-on: x\n    strategy:\n      matrix:\n        include:\n          - os: b\n",
        );
        assert!(matches!(
            only_include.matrix,
            Matrix::Static { legs: Some(1), .. }
        ));

        for dynamic in [
            "      matrix: ${{ fromJSON(needs.a.outputs.m) }}\n",
            "      matrix:\n        os: ${{ fromJSON(inputs.os) }}\n",
            "      matrix:\n        os: [a, \"${{ inputs.b }}\"]\n",
            "      matrix:\n        include: ${{ fromJSON(inputs.i) }}\n",
        ] {
            assert_eq!(
                job(&format!("    runs-on: x\n    strategy:\n{dynamic}")).matrix,
                Matrix::Dynamic,
                "{dynamic}"
            );
        }
        // No strategy.matrix key at all.
        assert_eq!(
            job("    runs-on: x\n    strategy:\n      fail-fast: false\n").matrix,
            Matrix::None
        );
    }

    #[test]
    fn needs_if_name_uses_container() {
        let j = job("    name: Unit tests (${{ matrix.v }})\n    needs: [a, b]\n    if: github.event_name == 'push'\n    runs-on: x\n    container: node:22\n");
        assert_eq!(j.name, "Unit tests (${{ matrix.v }})");
        assert_eq!(j.needs, ["a", "b"]);
        assert_eq!(j.if_expr.as_deref(), Some("github.event_name == 'push'"));
        assert!(j.has_container);
        assert_eq!(job("    needs: a\n    runs-on: x\n").needs, ["a"]);
        assert_eq!(
            job("    if: false\n    runs-on: x\n").if_expr.as_deref(),
            Some("false")
        );
        assert_eq!(job("    runs-on: x\n").name, "j");
        let call = job("    uses: org/repo/.github/workflows/x.yml@v1\n");
        assert_eq!(
            call.uses.as_deref(),
            Some("org/repo/.github/workflows/x.yml@v1")
        );
        assert!(!job("    runs-on: x\n    container:\n").has_container);
        assert!(job("    runs-on: x\n    container:\n      image: node:22\n").has_container);
    }

    #[test]
    fn permissions() {
        assert!(job("    runs-on: x\n    permissions:\n      id-token: write\n").id_token);
        assert!(job("    runs-on: x\n    permissions: write-all\n").id_token);
        assert!(!job("    runs-on: x\n    permissions:\n      contents: read\n").id_token);
        assert!(!job("    runs-on: x\n    permissions: read-all\n").id_token);
        assert!(!job("    runs-on: x\n    permissions:\n      id-token: none\n").id_token);
        let top = "on: push\npermissions:\n  id-token: write\njobs:\n  a:\n    runs-on: x\n  b:\n    runs-on: x\n    permissions:\n      contents: read\n";
        let wf = one(top);
        assert!(wf.jobs[0].id_token, "workflow-level permission applies");
        assert!(!wf.jobs[1].id_token, "job-level permissions replace it");
    }

    #[test]
    fn secret_and_var_references() {
        let j = job(concat!(
            "    runs-on: x\n",
            "    env:\n      A: ${{ secrets.DEPLOY_TOKEN }}\n",
            "    steps:\n",
            "      - uses: some/action@v1\n        with:\n          key: ${{ secrets['with-key'] }} and ${{ vars.REGION }}\n",
            "      - if: vars.FLAG == 'on' && secrets.in_if != ''\n        run: echo secrets.NOT_AN_EXPRESSION vars.NEITHER\n",
            "      - run: echo ${{ SECRETS.Mixed_Case }} ${{ github.token }} ${{ env.secrets.x }} ${{ mysecrets.y }}\n",
        ));
        assert_eq!(
            names(&j.refs.secrets),
            ["DEPLOY_TOKEN", "IN_IF", "MIXED_CASE", "WITH-KEY"]
        );
        assert_eq!(names(&j.refs.vars), ["FLAG", "REGION"]);
        assert!(j.refs.github_token);
        assert!(!j.refs.dynamic_secrets && !j.refs.dynamic_vars);
        assert!(j.if_refs.secrets.is_empty());
    }

    #[test]
    fn workflow_env_and_job_if_references() {
        let wf = one("on: push\nenv:\n  T: ${{ secrets.TOP }}\njobs:\n  a:\n    if: vars.RUN == '1' && github.event.pull_request.draft == false\n    runs-on: x\n  b:\n    runs-on: x\n");
        assert_eq!(names(&wf.jobs[0].refs.secrets), ["TOP"]);
        assert_eq!(names(&wf.jobs[1].refs.secrets), ["TOP"]);
        assert_eq!(names(&wf.jobs[0].if_refs.vars), ["RUN"]);
        assert_eq!(names(&wf.jobs[0].refs.vars), ["RUN"]);
        assert_eq!(
            names(&wf.jobs[0].if_refs.github),
            ["event.pull_request.draft"]
        );
        assert!(wf.jobs[1].if_refs.vars.is_empty());
    }

    #[test]
    fn dynamic_and_token_references() {
        let mut refs = Refs::default();
        scan_text("${{ toJSON(secrets) }}", false, &mut refs);
        assert!(refs.dynamic_secrets);
        let mut refs = Refs::default();
        scan_text(
            "${{ secrets[format('K_{0}', matrix.env)] }} ${{ vars[matrix.v] }}",
            false,
            &mut refs,
        );
        assert!(refs.dynamic_secrets && refs.dynamic_vars);
        let mut refs = Refs::default();
        scan_text("${{ github['token'] }}", false, &mut refs);
        assert!(refs.github_token);
        let mut refs = Refs::default();
        scan_text("${{ toJSON(github) }}", false, &mut refs);
        assert!(refs.github_token && refs.github.contains("*"));
        let mut refs = Refs::default();
        scan_text(
            "${{ secrets.GITHUB_TOKEN }} ${{ github.event_name }} ${{ GitHub.Repository }}",
            false,
            &mut refs,
        );
        assert_eq!(names(&refs.secrets), ["GITHUB_TOKEN"]);
        assert_eq!(names(&refs.github), ["event_name", "repository"]);
        assert!(!refs.github_token);
        // Outside ${{ }} nothing counts, an unterminated one counts to the end.
        let mut refs = Refs::default();
        scan_text("secrets.A ${{ secrets.B", false, &mut refs);
        assert_eq!(names(&refs.secrets), ["B"]);
        let mut refs = Refs::default();
        scan_text(
            "needs.x.outputs.secrets.y == inputs.vars.z",
            true,
            &mut refs,
        );
        assert!(refs.secrets.is_empty() && refs.vars.is_empty());
    }

    fn needs(script: &str) -> &'static str {
        let step = format!("    runs-on: x\n    steps:\n      - run: |\n          {script}\n");
        let steps = job(&step).steps;
        match (&steps.problem, &steps.history) {
            (Some(_), _) => "never",
            (None, Some(_)) => "history",
            (None, None) => "commit",
        }
    }

    #[test]
    fn git_commands_that_need_more_than_the_commit() {
        for script in [
            "git status --porcelain",
            "test -z \"$(git status --porcelain)\"",
            "git diff --exit-code",
            "git diff --exit-code -- ../docs",
            "git log -1 --format=%s",
            "git log -n 1",
            "git rev-parse HEAD",
            "git config --global user.name x",
            "git ls-files | grep x",
            "sudo apt-get install git",
            "echo git fetch",
            "# git fetch origin",
            "legit push",
        ] {
            assert_eq!(needs(script), "commit", "{script}");
        }
        for script in [
            "git diff --name-only origin/develop...HEAD | grep -q src",
            "if git -C . diff --quiet origin/$BASE; then exit 1; fi",
            "FILES=$(git diff --name-only a..b)",
            "git --no-pager log --oneline",
            "git merge-base a b",
            "npm ci && git rev-list --count HEAD",
            "git diff ${{ github.event.pull_request.base.sha }}",
        ] {
            assert_eq!(needs(script), "history", "{script}");
        }
        for script in [
            "git fetch origin develop",
            "git push",
            "V=$(git describe --tags)",
            "git diff HEAD^ HEAD",
            "git diff HEAD~1",
        ] {
            assert_eq!(needs(script), "never", "{script}");
        }
    }

    #[test]
    fn a_shell_script_that_reads_act() {
        assert_eq!(needs("if [ -z \"$ACT\" ]; then exit 1; fi"), "never");
        assert_eq!(needs("echo ${ACT:-no}"), "never");
        assert_eq!(needs("echo $ACTION $REACT ACT"), "commit");
    }

    #[test]
    fn steps_that_need_github() {
        let steps = |yaml: &str| {
            job(&format!("    runs-on: x\n    steps:\n{yaml}"))
                .steps
                .problem
                .is_some()
        };
        assert!(!steps("      - uses: actions/checkout@v4\n"));
        assert!(!steps(
            "      - uses: actions/checkout@v4\n        with: {fetch-depth: 0}\n"
        ));
        assert!(steps("      - uses: actions/checkout@v4\n        with:\n          ref: ${{ github.event.pull_request.head.sha }}\n"));
        assert!(steps("      - uses: dorny/paths-filter@v3\n"));
        assert!(steps("      - uses: tj-actions/changed-files@v45\n"));
    }

    #[test]
    fn a_runner_chosen_by_a_variable_with_a_default() {
        let j = job("    runs-on: ${{ vars.CI_RUNNER_LINUX || 'ubuntu-latest' }}\n");
        assert_eq!(
            j.runs_on,
            RunsOn::VarOr {
                var: "CI_RUNNER_LINUX".into(),
                label: "ubuntu-latest".into()
            }
        );
        assert!(j.refs.vars.is_empty(), "judged as a runner, not an input");
        for other in [
            "${{ vars.X }}",
            "${{ vars.X || vars.Y }}",
            "${{ inputs.x || 'ubuntu-latest' }}",
            "${{ vars.X || 'a' || 'b' }}",
        ] {
            let j = job(&format!("    runs-on: \"{other}\"\n"));
            assert!(matches!(j.runs_on, RunsOn::Unresolved(_)), "{other}");
        }
    }

    #[test]
    fn a_composite_action_is_read_like_a_job() {
        let (refs, steps) = parse_action(
            "name: x\nruns:\n  using: composite\n  steps:\n    - if: github.actor != 'a'\n      run: git fetch\n      shell: bash\n    - uses: ./other\n",
        )
        .unwrap();
        assert!(refs.cond_github.contains("actor"));
        assert!(steps.problem.is_some());
        assert_eq!(names(&steps.local_actions), ["./other"]);
        let (refs, steps) =
            parse_action("runs:\n  using: node20\n  main: dist/index.js\n").unwrap();
        assert_eq!((refs, steps), (Refs::default(), Steps::default()));
        assert!(parse_action("name: x\n").is_err());
    }
}
