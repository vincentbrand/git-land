//! The config: `.git-land.toml` in the worktree root, committed and shared,
//! plus an optional machine-local override `<state-dir>/config.local.toml`
//! that replaces only the keys it names.
//!
//! Every key has a default, a missing file means defaults, and unknown keys
//! are errors so a typo cannot silently change behaviour. For the batch
//! triggers a value of `0` means "off".

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Name of the committed config file in the worktree root.
pub const FILE_NAME: &str = ".git-land.toml";
/// Name of the local override file in the state directory.
pub const LOCAL_FILE_NAME: &str = "config.local.toml";

/// In the state directory: the committed file as the background runner
/// last saw it, see [`Config::load_remembered`].
pub const LAST_FILE_NAME: &str = "runner-config.toml";

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub target: Target,
    pub act: Act,
    pub batch: Batch,
    pub handoff: Handoff,
    pub watch: Watch,
    pub learning: Learning,
    pub report: Report,
}

/// Where batches land.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Target {
    pub remote: String,
    pub branch: String,
}

/// How the local check runs (plan 02, 03).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Act {
    /// Program name or path. Use [`crate::Context::act_binary`] to run it.
    pub binary: String,
    pub event: String,
    /// Workflow directory, relative to the worktree root.
    pub workflows: String,
    pub timeout_minutes: u64,
    /// Checks running in parallel. At least 1.
    pub concurrency: u32,
    /// One `act` invocation at a time on this machine (plan 02). `act`
    /// names its containers after workflow and job only, so two runs of
    /// the same workflow collide machine-wide. Switch off only when the
    /// workflows checked in parallel cannot share names.
    pub machine_lock: bool,
    /// Keep check results and answer a later check of the same tree
    /// (under the same settings) from them. The result belongs to the
    /// tree, not the commit: switch this off when a job depends on commit
    /// history or metadata (commit-message lint, DCO, `git describe`, a
    /// diff against the base), or such a job is not run again for another
    /// commit with the same content.
    pub cache: bool,
    /// `--pull` for `act`: ask the registry for a newer runner image.
    pub pull: bool,
    /// Hand `act`'s default token (the logged-in `gh` user's) to the jobs.
    /// Off: the token is blanked and jobs that use it are unknown.
    pub pass_github_token: bool,
    /// File with `NAME=value` secrets for `act --secret-file`; empty for
    /// none. Machine-local: belongs in `config.local.toml`. A relative
    /// path is resolved against the worktree root, `~/` against home.
    pub secrets_file: String,
    /// The same for repository variables (`act --var-file`).
    pub vars_file: String,
    /// What a job that did not run because of its own `if:` counts as.
    pub if_skipped: IfSkipped,
    /// Jobs never judged locally (`ci.yml/test`, or `test` in every file):
    /// their verdict is unknown whatever act says.
    pub not_local: Vec<String>,
    /// Runner label → image (`act -P`). Empty: the `-P` entries of the
    /// repo's `.actrc` and the user's actrc are used.
    pub platforms: std::collections::BTreeMap<String, String>,
}

/// `act.if_skipped`: how the verdict engine treats a job whose own `if:`
/// evaluated to false locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IfSkipped {
    /// Strict: the job is unknown (`skipped-by-condition`).
    #[default]
    Unknown,
    /// The job is neutral (`skipped`), but only with positive evidence
    /// that `act` evaluated the job's own condition to false.
    NotApplicable,
}

impl IfSkipped {
    pub fn as_str(self) -> &'static str {
        match self {
            IfSkipped::Unknown => "unknown",
            IfSkipped::NotApplicable => "not-applicable",
        }
    }
}

/// Batch triggers and assembly (plan 04). A trigger set to 0 is off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Batch {
    pub max_commits: u64,
    pub max_lines: u64,
    pub max_age_hours: u64,
    pub unknown_joins_batch: bool,
    pub max_bisect_rounds: u32,
}

/// Handoff to GitHub (plan 05).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Handoff {
    pub batch_branch_prefix: String,
    pub auto_merge: bool,
    pub delete_landed_branches: bool,
    /// Program name or path. Use [`crate::Context::gh_binary`] to run it.
    pub gh_binary: String,
    /// Label on regular-path PRs (branches with an unknown verdict).
    pub regular_label: String,
}

/// Automatic pickup of branches (plan 06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    /// Glob patterns of local branches, e.g. `agent/*`.
    pub branches: Vec<String>,
    /// A branch must be unchanged this long before it is picked up.
    pub settle_seconds: u64,
    pub poll_seconds: u64,
}

/// Skip list and drift detection (plan 06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Learning {
    pub skip_after: u32,
    pub skip_retry_days: u64,
    pub drift_limit: u32,
    pub drift_window_days: u64,
    /// Share of locally red branches sent the regular way, 0.0 to 1.0.
    pub red_sample_rate: f64,
}

/// Savings report (plan 06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Report {
    pub price_per_minute: f64,
    /// Minutes of one GitHub run; 0 means "measure it".
    pub avg_run_minutes: f64,
}

impl Default for Target {
    fn default() -> Self {
        Target {
            remote: "origin".to_string(),
            branch: "develop".to_string(),
        }
    }
}

impl Default for Act {
    fn default() -> Self {
        Act {
            binary: "act".to_string(),
            event: "pull_request".to_string(),
            workflows: ".github/workflows".to_string(),
            timeout_minutes: 30,
            concurrency: 2,
            machine_lock: true,
            cache: true,
            pull: false,
            pass_github_token: false,
            secrets_file: String::new(),
            vars_file: String::new(),
            if_skipped: IfSkipped::Unknown,
            not_local: Vec::new(),
            platforms: std::collections::BTreeMap::new(),
        }
    }
}

impl Default for Batch {
    fn default() -> Self {
        Batch {
            max_commits: 20,
            max_lines: 500,
            max_age_hours: 6,
            unknown_joins_batch: false,
            max_bisect_rounds: 8,
        }
    }
}

impl Default for Handoff {
    fn default() -> Self {
        Handoff {
            batch_branch_prefix: "land/batch-".to_string(),
            auto_merge: false,
            delete_landed_branches: false,
            gh_binary: "gh".to_string(),
            regular_label: "land:unverified-locally".to_string(),
        }
    }
}

impl Default for Watch {
    fn default() -> Self {
        Watch {
            branches: vec!["agent/*".to_string()],
            settle_seconds: 30,
            poll_seconds: 10,
        }
    }
}

impl Default for Learning {
    fn default() -> Self {
        Learning {
            skip_after: 2,
            skip_retry_days: 14,
            drift_limit: 2,
            drift_window_days: 30,
            red_sample_rate: 0.0,
        }
    }
}

impl Default for Report {
    fn default() -> Self {
        Report {
            price_per_minute: 0.006,
            avg_run_minutes: 0.0,
        }
    }
}

/// The file `git land init` writes. Must stay equal to `Config::default()`;
/// a unit test checks that.
pub const DEFAULT_TEMPLATE: &str = r#"# git-land configuration.
#
# Committed, so every worktree and agent uses the same rules. Every key is
# optional; the values below are the defaults. Unknown keys are an error.
#
# Machine-specific settings (for example the path to act) go in
# <git-common-dir>/land/config.local.toml: same format, only the keys that
# differ. `git land config` prints the result.

[target]
remote = "origin"
branch = "develop"                  # batches land here

[act]
binary = "act"                      # name on PATH, or a path
event = "pull_request"
workflows = ".github/workflows"
timeout_minutes = 30
concurrency = 2                     # checks running in parallel
machine_lock = true                 # one act run at a time on this machine (act's container names collide)
cache = true                        # false: never reuse a result; needed when a job depends on commit history or messages
pull = false                        # true: ask the registry for a newer runner image on every check
pass_github_token = false           # true: jobs get your real `gh` token, as plain act would give them
secrets_file = ""                   # NAME=value file for act --secret-file; set it in config.local.toml
vars_file = ""                      # the same for repository variables (act --var-file)
if_skipped = "unknown"              # or "not-applicable": a job skipped by its own `if:` does not count
not_local = []                      # jobs only GitHub can judge, e.g. ["ci.yml/e2e"]: always unknown here, never red

# Runner label -> image. Without entries the -P lines of .actrc are used; a
# job whose runs-on label has no image is unknown, never run on a substitute.
[act.platforms]
# ubuntu-latest = "catthehacker/ubuntu:act-latest"
# "ubuntu-24.04" = "catthehacker/ubuntu:act-24.04"   # quote labels that contain a dot

[batch]
# Whichever trigger hits first closes the batch. 0 switches a trigger off.
max_commits = 20
max_lines = 500
max_age_hours = 6
unknown_joins_batch = false         # let branches with unjudgeable jobs join the batch
max_bisect_rounds = 8

[handoff]
batch_branch_prefix = "land/batch-"
auto_merge = false
delete_landed_branches = false
gh_binary = "gh"
regular_label = "land:unverified-locally"   # label on PRs that skipped the batch

[watch]
branches = ["agent/*"]              # branches picked up automatically by `git land run`
settle_seconds = 30                 # a branch must be quiet this long before pickup
poll_seconds = 10

[learning]
skip_after = 2                      # same unknown reason this often: stop trying the job locally
skip_retry_days = 14
drift_limit = 2                     # local green / GitHub red this often: job no longer trusted
drift_window_days = 30
red_sample_rate = 0.0               # reserved, no effect yet: share of local reds sent to GitHub

[report]
price_per_minute = 0.006            # runner price used for the savings estimate
avg_run_minutes = 0                 # 0 = measure from the repo's own GitHub runs
"#;

impl Config {
    /// Load the effective config for a worktree: defaults, then
    /// `<worktree_root>/.git-land.toml`, then
    /// `<state_dir>/config.local.toml`. Missing files are fine.
    pub fn load(worktree_root: &Path, state_dir: &Path) -> Result<Config> {
        let base_path = worktree_root.join(FILE_NAME);
        let local_path = state_dir.join(LOCAL_FILE_NAME);
        let base = read_optional(&base_path)?;
        let local = read_optional(&local_path)?;
        Config::from_sources(
            base.as_deref().map(|text| (FILE_NAME, text)),
            local
                .as_deref()
                .map(|text| (local_path.to_str().unwrap_or(LOCAL_FILE_NAME), text)),
        )
    }

    /// [`Config::load`] for a process that keeps running while people
    /// switch branches under it. The committed file is part of the
    /// checkout: with an old branch checked out it is not there, and that
    /// must not quietly turn every setting into its default. So the text
    /// is remembered in `<state_dir>/`[`LAST_FILE_NAME`] whenever it is
    /// there and parses, and used when it is not; the second value then
    /// says so.
    pub fn load_remembered(
        worktree_root: &Path,
        state_dir: &Path,
    ) -> Result<(Config, Option<String>)> {
        let base_path = worktree_root.join(FILE_NAME);
        let last_path = state_dir.join(LAST_FILE_NAME);
        let local_path = state_dir.join(LOCAL_FILE_NAME);
        let local = read_optional(&local_path)?;
        let local = local
            .as_deref()
            .map(|text| (local_path.to_str().unwrap_or(LOCAL_FILE_NAME), text));
        let last = read_optional(&last_path)?;
        if let Some(text) = read_optional(&base_path)? {
            let config = Config::from_sources(Some((FILE_NAME, &text)), local)?;
            // An empty file is one an editor is just writing: not worth
            // remembering, it says nothing.
            if !text.trim().is_empty() && last.as_deref() != Some(text.as_str()) {
                // The runner's threads load the settings side by side.
                static SEQ: AtomicU64 = AtomicU64::new(0);
                let tmp = state_dir.join(format!(
                    "{LAST_FILE_NAME}.{}-{}.tmp",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::write(&tmp, &text).map_err(|err| Error::path("write", &tmp, err))?;
                std::fs::rename(&tmp, &last_path)
                    .map_err(|err| Error::path("write", &last_path, err))?;
            }
            return Ok((config, None));
        }
        let Some(text) = last else {
            return Ok((Config::from_sources(None, local)?, None));
        };
        let config = Config::from_sources(Some((LAST_FILE_NAME, &text)), local)?;
        let note = format!(
            "there is no {} (is a branch from before git-land checked out there?); the settings last read from it stay in use. To go back to the defaults delete {}",
            base_path.display(),
            last_path.display()
        );
        Ok((config, Some(note)))
    }

    /// Build the effective config from the text of the two files. Each
    /// source is `(name used in error messages, TOML text)`. The override
    /// replaces only the keys it contains.
    pub fn from_sources(base: Option<(&str, &str)>, local: Option<(&str, &str)>) -> Result<Config> {
        let mut merged = toml::Table::new();
        for (origin, text) in [base, local].into_iter().flatten() {
            // Checked on its own first, so the message names the file and line.
            toml::from_str::<Config>(text).map_err(|err| parse_error(origin, text, &err))?;
            let table = toml::from_str::<toml::Table>(text)
                .map_err(|err| parse_error(origin, text, &err))?;
            merge(&mut merged, table);
        }
        let config: Config = merged
            .try_into()
            .map_err(|err: toml::de::Error| Error::Config(err.message().to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Parse one TOML document over the defaults and validate it.
    pub fn from_toml_str(text: &str) -> Result<Config> {
        Config::from_sources(Some((FILE_NAME, text)), None)
    }

    /// Check values that the types alone cannot rule out.
    pub fn validate(&self) -> Result<()> {
        fn non_empty(key: &str, value: &str) -> Result<()> {
            if value.trim().is_empty() {
                return Err(Error::Config(format!("{key} must not be empty")));
            }
            Ok(())
        }
        fn at_least_one(key: &str, value: u64) -> Result<()> {
            if value < 1 {
                return Err(Error::Config(format!("{key} must be at least 1")));
            }
            Ok(())
        }
        fn not_negative(key: &str, value: f64) -> Result<()> {
            if !value.is_finite() || value < 0.0 {
                return Err(Error::Config(format!(
                    "{key} must be zero or a positive number"
                )));
            }
            Ok(())
        }

        non_empty("target.remote", &self.target.remote)?;
        non_empty("target.branch", &self.target.branch)?;
        non_empty("act.binary", &self.act.binary)?;
        non_empty("act.event", &self.act.event)?;
        non_empty("act.workflows", &self.act.workflows)?;
        at_least_one("act.timeout_minutes", self.act.timeout_minutes)?;
        at_least_one("act.concurrency", u64::from(self.act.concurrency))?;
        for (label, image) in &self.act.platforms {
            non_empty("act.platforms labels", label)?;
            non_empty(&format!("act.platforms.{label}"), image)?;
            if label.contains('=') || label.chars().any(char::is_whitespace) {
                return Err(Error::Config(format!(
                    "act.platforms: label `{label}` must not contain `=` or whitespace"
                )));
            }
            if image.chars().any(char::is_whitespace) {
                return Err(Error::Config(format!(
                    "act.platforms.{label} must not contain whitespace"
                )));
            }
        }
        non_empty(
            "handoff.batch_branch_prefix",
            &self.handoff.batch_branch_prefix,
        )?;
        non_empty("handoff.gh_binary", &self.handoff.gh_binary)?;
        non_empty("handoff.regular_label", &self.handoff.regular_label)?;
        for pattern in &self.watch.branches {
            non_empty("watch.branches entries", pattern)?;
        }
        at_least_one("watch.poll_seconds", self.watch.poll_seconds)?;
        at_least_one("learning.skip_after", u64::from(self.learning.skip_after))?;
        at_least_one("learning.drift_limit", u64::from(self.learning.drift_limit))?;
        let rate = self.learning.red_sample_rate;
        if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
            return Err(Error::Config(
                "learning.red_sample_rate must be between 0.0 and 1.0".to_string(),
            ));
        }
        not_negative("report.price_per_minute", self.report.price_per_minute)?;
        not_negative("report.avg_run_minutes", self.report.avg_run_minutes)?;
        Ok(())
    }

    /// The config as TOML, every key present.
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string(self).map_err(|err| Error::Config(format!("cannot print config: {err}")))
    }
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::path("read", path, err)),
    }
}

/// `<file>:<line>: <what is wrong>` on one line.
fn parse_error(origin: &str, text: &str, err: &toml::de::Error) -> Error {
    let message = err.message();
    match err.span() {
        Some(span) => {
            let end = span.start.min(text.len());
            let line = text.as_bytes()[..end]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1;
            Error::Config(format!("{origin}:{line}: {message}"))
        }
        None => Error::Config(format!("{origin}: {message}")),
    }
}

/// Copy every key of `over` into `base`; tables are merged key by key,
/// everything else (including arrays) is replaced.
fn merge(base: &mut toml::Table, over: toml::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(incoming)) => {
                merge(existing, incoming)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_of(text: &str) -> String {
        let err = Config::from_toml_str(text).unwrap_err().to_string();
        assert_eq!(err.lines().count(), 1, "not a one-liner: {err}");
        err
    }

    #[test]
    fn defaults_match_the_plans() {
        let c = Config::default();
        assert_eq!(c.target.remote, "origin");
        assert_eq!(c.target.branch, "develop");
        assert_eq!(c.act.binary, "act");
        assert_eq!(c.act.event, "pull_request");
        assert_eq!(c.act.workflows, ".github/workflows");
        assert_eq!(c.act.timeout_minutes, 30);
        assert_eq!(c.act.concurrency, 2);
        assert!(c.act.machine_lock);
        assert!(c.act.cache);
        assert!(!c.act.pull);
        assert!(!c.act.pass_github_token);
        assert_eq!(c.act.secrets_file, "");
        assert_eq!(c.act.vars_file, "");
        assert_eq!(c.act.if_skipped, IfSkipped::Unknown);
        assert!(c.act.platforms.is_empty());
        assert_eq!(c.batch.max_commits, 20);
        assert_eq!(c.batch.max_lines, 500);
        assert_eq!(c.batch.max_age_hours, 6);
        assert!(!c.batch.unknown_joins_batch);
        assert_eq!(c.batch.max_bisect_rounds, 8);
        assert_eq!(c.handoff.batch_branch_prefix, "land/batch-");
        assert!(!c.handoff.auto_merge);
        assert!(!c.handoff.delete_landed_branches);
        assert_eq!(c.handoff.gh_binary, "gh");
        assert_eq!(c.handoff.regular_label, "land:unverified-locally");
        assert_eq!(c.watch.branches, vec!["agent/*".to_string()]);
        assert_eq!(c.watch.settle_seconds, 30);
        assert_eq!(c.watch.poll_seconds, 10);
        assert_eq!(c.learning.skip_after, 2);
        assert_eq!(c.learning.skip_retry_days, 14);
        assert_eq!(c.learning.drift_limit, 2);
        assert_eq!(c.learning.drift_window_days, 30);
        assert_eq!(c.learning.red_sample_rate, 0.0);
        assert_eq!(c.report.price_per_minute, 0.006);
        assert_eq!(c.report.avg_run_minutes, 0.0);
        c.validate().unwrap();
    }

    #[test]
    fn empty_and_missing_mean_defaults() {
        assert_eq!(Config::from_toml_str("").unwrap(), Config::default());
        assert_eq!(Config::from_sources(None, None).unwrap(), Config::default());
    }

    #[test]
    fn template_equals_defaults() {
        assert_eq!(
            Config::from_toml_str(DEFAULT_TEMPLATE).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn printed_config_round_trips() {
        let text = Config::default().to_toml().unwrap();
        assert!(text.contains("[learning]"), "{text}");
        assert_eq!(Config::from_toml_str(&text).unwrap(), Config::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let c = Config::from_toml_str("[batch]\nmax_lines = 900\n[target]\nbranch = \"main\"\n")
            .unwrap();
        assert_eq!(c.batch.max_lines, 900);
        assert_eq!(c.batch.max_commits, 20);
        assert_eq!(c.target.branch, "main");
        assert_eq!(c.target.remote, "origin");
    }

    #[test]
    fn zero_switches_a_trigger_off_and_is_valid() {
        let c =
            Config::from_toml_str("[batch]\nmax_commits = 0\nmax_lines = 0\nmax_age_hours = 0\n")
                .unwrap();
        assert_eq!(
            (
                c.batch.max_commits,
                c.batch.max_lines,
                c.batch.max_age_hours
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn unknown_key_is_an_error_with_file_and_line() {
        let err = err_of("[target]\nremote = \"origin\"\nbrnach = \"develop\"\n");
        assert!(err.contains(".git-land.toml:3:"), "{err}");
        assert!(err.contains("brnach"), "{err}");
    }

    #[test]
    fn unknown_section_is_an_error() {
        let err = err_of("[targte]\nremote = \"origin\"\n");
        assert!(err.contains("targte"), "{err}");
    }

    #[test]
    fn wrong_type_is_an_error() {
        let err = err_of("[act]\nconcurrency = \"two\"\n");
        assert!(err.contains(".git-land.toml:2:"), "{err}");
        let err = err_of("[batch]\nmax_lines = -5\n");
        assert!(err.contains(".git-land.toml:2:"), "{err}");
    }

    #[test]
    fn syntax_error_is_one_line() {
        let err = err_of("[target\nremote = ");
        assert!(err.contains(".git-land.toml:1:"), "{err}");
    }

    #[test]
    fn validation_errors() {
        let cases = [
            (
                "[act]\nconcurrency = 0\n",
                "act.concurrency must be at least 1",
            ),
            (
                "[act]\ntimeout_minutes = 0\n",
                "act.timeout_minutes must be at least 1",
            ),
            ("[act]\nbinary = \"\"\n", "act.binary must not be empty"),
            (
                "[target]\nremote = \"\"\n",
                "target.remote must not be empty",
            ),
            (
                "[target]\nbranch = \"  \"\n",
                "target.branch must not be empty",
            ),
            (
                "[handoff]\ngh_binary = \"\"\n",
                "handoff.gh_binary must not be empty",
            ),
            (
                "[handoff]\nbatch_branch_prefix = \"\"\n",
                "handoff.batch_branch_prefix must not be empty",
            ),
            (
                "[watch]\nbranches = [\"\"]\n",
                "watch.branches entries must not be empty",
            ),
            (
                "[watch]\npoll_seconds = 0\n",
                "watch.poll_seconds must be at least 1",
            ),
            (
                "[learning]\nskip_after = 0\n",
                "learning.skip_after must be at least 1",
            ),
            (
                "[learning]\ndrift_limit = 0\n",
                "learning.drift_limit must be at least 1",
            ),
            (
                "[learning]\nred_sample_rate = 1.5\n",
                "learning.red_sample_rate must be between 0.0 and 1.0",
            ),
            (
                "[report]\nprice_per_minute = -1.0\n",
                "report.price_per_minute must be zero or a positive number",
            ),
        ];
        for (text, expected) in cases {
            let err = err_of(text);
            assert_eq!(err, format!("config: {expected}"), "for {text:?}");
        }
    }

    #[test]
    fn override_replaces_only_the_keys_it_names() {
        let base = "[act]\nbinary = \"act\"\nconcurrency = 4\n[watch]\nbranches = [\"agent/*\", \"bot/*\"]\n";
        let local = "[act]\nbinary = \"/opt/my tools/act\"\n[batch]\nmax_lines = 0\n";
        let c = Config::from_sources(Some((FILE_NAME, base)), Some(("local.toml", local))).unwrap();
        assert_eq!(c.act.binary, "/opt/my tools/act"); // overridden
        assert_eq!(c.act.concurrency, 4); // from the base file, untouched
        assert_eq!(c.act.timeout_minutes, 30); // default
        assert_eq!(c.batch.max_lines, 0); // only in the override
        assert_eq!(c.watch.branches.len(), 2);
    }

    #[test]
    fn override_replaces_arrays_whole() {
        let base = "[watch]\nbranches = [\"agent/*\", \"bot/*\"]\n";
        let local = "[watch]\nbranches = [\"mine/*\"]\n";
        let c = Config::from_sources(Some((FILE_NAME, base)), Some(("local.toml", local))).unwrap();
        assert_eq!(c.watch.branches, vec!["mine/*".to_string()]);
        assert_eq!(c.watch.settle_seconds, 30);
    }

    #[test]
    fn override_errors_name_the_override_file() {
        let err =
            Config::from_sources(None, Some(("land/config.local.toml", "[act]\nbinry = 1\n")))
                .unwrap_err()
                .to_string();
        assert!(err.contains("land/config.local.toml:2:"), "{err}");
        assert!(err.contains("binry"), "{err}");
    }

    #[test]
    fn override_is_validated_after_the_merge() {
        let err = Config::from_sources(
            Some((FILE_NAME, "[act]\nconcurrency = 3\n")),
            Some(("local.toml", "[act]\nconcurrency = 0\n")),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "config: act.concurrency must be at least 1");
    }

    #[test]
    fn act_engine_keys() {
        let c = Config::from_toml_str(
            "[act]\nmachine_lock = false\ncache = false\npull = true\npass_github_token = true\n\
             secrets_file = \"~/my secrets\"\nvars_file = \"ci.vars\"\n\
             if_skipped = \"not-applicable\"\n\
             [act.platforms]\nubuntu-latest = \"node:22-trixie-slim\"\n\"ubuntu-24.04\" = \"img:2\"\n",
        )
        .unwrap();
        assert!(!c.act.machine_lock && c.act.pull && c.act.pass_github_token);
        assert!(!c.act.cache);
        assert_eq!(c.act.secrets_file, "~/my secrets");
        assert_eq!(c.act.vars_file, "ci.vars");
        assert_eq!(c.act.if_skipped, IfSkipped::NotApplicable);
        assert_eq!(c.act.platforms["ubuntu-latest"], "node:22-trixie-slim");
        assert_eq!(c.act.platforms["ubuntu-24.04"], "img:2");
        // Printed and read back, the platform table included.
        let text = c.to_toml().unwrap();
        assert_eq!(Config::from_toml_str(&text).unwrap(), c);

        let err = err_of("[act]\nif_skipped = \"green\"\n");
        assert!(err.contains(".git-land.toml:2:"), "{err}");
        let err = err_of("[act.platforms]\nubuntu-latest = \"\"\n");
        assert_eq!(err, "config: act.platforms.ubuntu-latest must not be empty");
        let err = err_of("[act.platforms]\n\"a=b\" = \"img\"\n");
        assert!(err.contains("must not contain `=`"), "{err}");
        let err = err_of("[act.platforms]\nubuntu-latest = \"two words\"\n");
        assert!(err.contains("must not contain whitespace"), "{err}");
    }

    #[test]
    fn platforms_merge_key_by_key_with_the_override() {
        let base = "[act.platforms]\nubuntu-latest = \"a\"\n\"ubuntu-22.04\" = \"b\"\n";
        let local = "[act.platforms]\nubuntu-latest = \"mine\"\n";
        let c = Config::from_sources(Some((FILE_NAME, base)), Some(("local.toml", local))).unwrap();
        assert_eq!(c.act.platforms["ubuntu-latest"], "mine");
        assert_eq!(c.act.platforms["ubuntu-22.04"], "b");
    }

    #[test]
    fn integer_is_accepted_for_float_keys() {
        let c = Config::from_toml_str("[report]\navg_run_minutes = 12\nprice_per_minute = 1\n")
            .unwrap();
        assert_eq!(c.report.avg_run_minutes, 12.0);
        assert_eq!(c.report.price_per_minute, 1.0);
    }
}
