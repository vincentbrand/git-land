//! Which GitHub runs a batch would start, read from the workflow files.
//!
//! A batch reaches GitHub as a push of `<handoff.batch_branch_prefix><id>`
//! followed by a PR into the target branch. A workflow that reacts to both
//! (`on: push` without a branch filter, or with one that matches the batch
//! branches, together with `on: pull_request`) runs twice for the same
//! commit, and half of the savings are gone. [`analyse`] answers, per
//! workflow file, which of the two triggers would fire.
//!
//! Only the `on:` section is looked at. `paths` filters are ignored (they
//! depend on the content of the batch), so "fires" means "can fire".

use yaml_rust2::{Yaml, YamlLoader};

/// A `branches` / `branches-ignore` filter of a trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BranchFilter {
    /// No branch filter: every branch.
    Any,
    /// `branches:` patterns, in order; `!pattern` excludes again.
    Only(Vec<String>),
    /// `branches-ignore:` patterns.
    Ignore(Vec<String>),
}

impl BranchFilter {
    fn accepts(&self, branch: &str) -> bool {
        match self {
            BranchFilter::Any => true,
            BranchFilter::Only(patterns) => {
                let mut accepted = false;
                for pattern in patterns {
                    match pattern.strip_prefix('!') {
                        Some(negated) if glob_matches(negated, branch) => accepted = false,
                        Some(_) => {}
                        None if glob_matches(pattern, branch) => accepted = true,
                        None => {}
                    }
                }
                accepted
            }
            BranchFilter::Ignore(patterns) => {
                !patterns.iter().any(|pattern| glob_matches(pattern, branch))
            }
        }
    }
}

/// The `push` and `pull_request` triggers of one workflow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Triggers {
    /// `Some` when the workflow reacts to pushes of branches.
    push: Option<BranchFilter>,
    /// `Some` when it reacts to a PR being opened or updated
    /// (`pull_request` or `pull_request_target`).
    pull_request: Option<BranchFilter>,
}

impl Triggers {
    /// Would a push of branch `branch` start this workflow?
    pub fn push_fires_for(&self, branch: &str) -> bool {
        self.push
            .as_ref()
            .is_some_and(|filter| filter.accepts(branch))
    }

    /// Would opening a PR into `base` start this workflow?
    pub fn pull_request_fires_for(&self, base: &str) -> bool {
        self.pull_request
            .as_ref()
            .is_some_and(|filter| filter.accepts(base))
    }
}

/// What one workflow does with a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchRuns {
    /// The push of the batch branch starts a run.
    pub on_push: bool,
    /// The PR into the target branch starts a run.
    pub on_pull_request: bool,
}

impl BatchRuns {
    /// Two runs for the same commit.
    pub fn double(self) -> bool {
        self.on_push && self.on_pull_request
    }

    pub fn any(self) -> bool {
        self.on_push || self.on_pull_request
    }
}

fn strings(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::String(text) => vec![text.clone()],
        Yaml::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Yaml::String(text) => Some(text.clone()),
                // `branches: [1.x, 2]` — numbers are branch names too.
                Yaml::Integer(number) => Some(number.to_string()),
                Yaml::Real(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn get<'a>(map: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    map.as_hash()?.get(&Yaml::String(key.to_string()))
}

fn branch_filter(config: &Yaml) -> BranchFilter {
    if let Some(only) = get(config, "branches") {
        BranchFilter::Only(strings(only))
    } else if let Some(ignore) = get(config, "branches-ignore") {
        BranchFilter::Ignore(strings(ignore))
    } else {
        BranchFilter::Any
    }
}

fn add_event(triggers: &mut Triggers, event: &str, config: &Yaml) {
    match event {
        "push" => {
            let filter = branch_filter(config);
            // With only tag filters, branch pushes do not start it.
            let tags_only = filter == BranchFilter::Any
                && (get(config, "tags").is_some() || get(config, "tags-ignore").is_some());
            if !tags_only {
                triggers.push = Some(filter);
            }
        }
        "pull_request" | "pull_request_target" => {
            // Without `types`, GitHub uses opened, synchronize, reopened.
            let opens = get(config, "types").is_none_or(|types| {
                strings(types)
                    .iter()
                    .any(|kind| matches!(kind.as_str(), "opened" | "synchronize" | "reopened"))
            });
            if opens && triggers.pull_request.is_none() {
                triggers.pull_request = Some(branch_filter(config));
            }
        }
        _ => {}
    }
}

/// Read the triggers from the text of a workflow file. Understands every
/// form of `on:` — a single event, a list, a map with or without filters —
/// and the key itself read as the boolean `true`, as YAML 1.1 parsers do.
pub fn parse_triggers(text: &str) -> Result<Triggers, String> {
    let documents = YamlLoader::load_from_str(text).map_err(|err| err.to_string())?;
    let root = documents
        .first()
        .ok_or_else(|| "the file is empty".to_string())?;
    let map = root
        .as_hash()
        .ok_or_else(|| "the top level is not a mapping".to_string())?;
    let on = map
        .get(&Yaml::String("on".to_string()))
        .or_else(|| map.get(&Yaml::Boolean(true)))
        .or_else(|| map.get(&Yaml::String("true".to_string())))
        .ok_or_else(|| "no `on:` section".to_string())?;

    let mut triggers = Triggers::default();
    match on {
        Yaml::String(event) => add_event(&mut triggers, event, &Yaml::Null),
        Yaml::Array(events) => {
            for event in events {
                if let Yaml::String(event) = event {
                    add_event(&mut triggers, event, &Yaml::Null);
                }
            }
        }
        Yaml::Hash(events) => {
            for (event, config) in events {
                if let Yaml::String(event) = event {
                    add_event(&mut triggers, event, config);
                }
            }
        }
        _ => return Err("`on:` is neither an event, a list nor a mapping".to_string()),
    }
    Ok(triggers)
}

/// Branch names a batch could have, to try against branch filters. The id
/// is not known in advance, so a few plausible ones stand in for it.
fn sample_batch_branches(prefix: &str) -> Vec<String> {
    ["1", "42", "20260101-3"]
        .iter()
        .map(|id| format!("{prefix}{id}"))
        .collect()
}

/// Which runs a batch (`<batch_prefix><id>` pushed, PR into
/// `target_branch`) starts in the workflow with this text.
pub fn analyse(text: &str, batch_prefix: &str, target_branch: &str) -> Result<BatchRuns, String> {
    let triggers = parse_triggers(text)?;
    Ok(BatchRuns {
        on_push: sample_batch_branches(batch_prefix)
            .iter()
            .any(|branch| triggers.push_fires_for(branch)),
        on_pull_request: triggers.pull_request_fires_for(target_branch),
    })
}

// ---- GitHub's filter patterns ----------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Char(char),
    /// `[a-z0-9]`: ranges, single characters are `(c, c)`.
    Set(Vec<(char, char)>),
    /// `*`: anything but `/`.
    NoSlash,
    /// `**`: anything.
    Anything,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    atom: Atom,
    min: usize,
    max: Option<usize>,
}

impl Token {
    fn accepts(&self, ch: char) -> bool {
        match &self.atom {
            Atom::Char(expected) => *expected == ch,
            Atom::Set(ranges) => ranges
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&ch)),
            Atom::NoSlash => ch != '/',
            Atom::Anything => true,
        }
    }
}

fn tokens(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out: Vec<Token> = Vec::new();
    let once = |atom| Token {
        atom,
        min: 1,
        max: Some(1),
    };
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                let double = chars.get(i + 1) == Some(&'*');
                out.push(Token {
                    atom: if double {
                        Atom::Anything
                    } else {
                        Atom::NoSlash
                    },
                    min: 0,
                    max: None,
                });
                i += if double { 2 } else { 1 };
                continue;
            }
            // `?`: zero or one of the preceding character.
            '?' if !out.is_empty() => {
                if let Some(last) = out.last_mut() {
                    last.min = 0;
                }
            }
            // `+`: one or more of the preceding character.
            '+' if !out.is_empty() => {
                if let Some(last) = out.last_mut() {
                    last.max = None;
                }
            }
            '[' => {
                let close = chars[i + 1..].iter().position(|&c| c == ']');
                match close {
                    Some(offset) if offset > 0 => {
                        let inner = &chars[i + 1..i + 1 + offset];
                        let mut ranges = Vec::new();
                        let mut k = 0;
                        while k < inner.len() {
                            if k + 2 < inner.len() && inner[k + 1] == '-' {
                                ranges.push((inner[k], inner[k + 2]));
                                k += 3;
                            } else {
                                ranges.push((inner[k], inner[k]));
                                k += 1;
                            }
                        }
                        out.push(once(Atom::Set(ranges)));
                        i += offset + 2;
                        continue;
                    }
                    _ => out.push(once(Atom::Char('['))),
                }
            }
            '\\' if i + 1 < chars.len() => {
                out.push(once(Atom::Char(chars[i + 1])));
                i += 2;
                continue;
            }
            other => out.push(once(Atom::Char(other))),
        }
        i += 1;
    }
    out
}

fn matches_from(tokens: &[Token], text: &[char]) -> bool {
    let Some((token, rest)) = tokens.split_first() else {
        return text.is_empty();
    };
    let mut taken = 0;
    loop {
        if taken >= token.min && matches_from(rest, &text[taken..]) {
            return true;
        }
        let full = token.max.is_some_and(|max| taken >= max);
        if full || taken >= text.len() || !token.accepts(text[taken]) {
            return false;
        }
        taken += 1;
    }
}

/// Match a branch name against one of GitHub's filter patterns: `*` (no
/// slash), `**`, `?` and `+` (zero-or-one / one-or-more of the preceding
/// character), `[...]` and `\` escapes. A leading `!` is the caller's
/// business.
pub fn glob_matches(pattern: &str, name: &str) -> bool {
    let text: Vec<char> = name.chars().collect();
    matches_from(&tokens(pattern), &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(text: &str) -> BatchRuns {
        analyse(text, "land/batch-", "develop").unwrap()
    }

    fn pair(text: &str) -> (bool, bool) {
        let runs = runs(text);
        (runs.on_push, runs.on_pull_request)
    }

    #[test]
    fn globs_follow_github() {
        for (pattern, name, expected) in [
            ("main", "main", true),
            ("main", "main2", false),
            ("*", "develop", true),
            ("*", "land/batch-1", false),
            ("**", "land/batch-1", true),
            ("land/*", "land/batch-1", true),
            ("land/*", "land/a/b", false),
            ("land/**", "land/a/b", true),
            ("land/batch-*", "land/batch-42", true),
            ("land/batch-[0-9]+", "land/batch-42", true),
            ("land/batch-[0-9]+", "land/batch-", false),
            ("land/batch-[0-9]+", "land/batch-4x", false),
            ("releases/v1.?", "releases/v1", true),
            ("releases/v1.?", "releases/v1.", true),
            ("releases/v1.?", "releases/v1.2", false),
            ("feature/*-fix", "feature/a-fix", true),
            ("*-batch-*", "x-batch-1", true),
            ("**/batch-*", "land/batch-1", true),
            ("a\\*b", "a*b", true),
            ("a\\*b", "axb", false),
            ("[", "[", true),
        ] {
            assert_eq!(glob_matches(pattern, name), expected, "{pattern} ~ {name}");
        }
    }

    #[test]
    fn on_as_a_single_event() {
        assert_eq!(pair("on: push\njobs: {}\n"), (true, false));
        assert_eq!(pair("on: pull_request\njobs: {}\n"), (false, true));
        assert_eq!(pair("on: workflow_dispatch\njobs: {}\n"), (false, false));
    }

    #[test]
    fn on_as_a_list() {
        assert_eq!(pair("on: [push, pull_request]\n"), (true, true));
        assert!(runs("on: [push, pull_request]\n").double());
        assert_eq!(
            pair("on:\n  - pull_request\n  - workflow_dispatch\n"),
            (false, true)
        );
    }

    #[test]
    fn on_as_a_map_without_filters() {
        assert_eq!(pair("on:\n  push:\n  pull_request:\n"), (true, true));
        assert_eq!(
            pair("on:\n  push: {}\n  pull_request: null\n"),
            (true, true)
        );
        assert_eq!(pair("on: {push: ~}\n"), (true, false));
    }

    #[test]
    fn quoted_and_boolean_on_keys() {
        assert_eq!(pair("\"on\": [push, pull_request]\n"), (true, true));
        assert_eq!(pair("'on':\n  pull_request:\n"), (false, true));
        // What a YAML 1.1 writer makes of the key.
        assert_eq!(pair("true: [push, pull_request]\n"), (true, true));
    }

    #[test]
    fn push_branch_filters() {
        let long_lived = "on:\n  pull_request:\n  push:\n    branches: [develop, staging, main]\n";
        assert_eq!(pair(long_lived), (false, true));
        assert!(!runs(long_lived).double());

        for filter in [
            "branches: ['**']",
            "branches: ['land/**']",
            "branches: [main, 'land/batch-*']",
            "branches:\n      - main\n      - 'land/*'",
            "branches: 'land/batch-[0-9]+'",
            "branches-ignore: [main]",
            "branches-ignore: ['feature/**']",
            "paths: ['src/**']",
        ] {
            let text = format!("on:\n  pull_request:\n  push:\n    {filter}\n");
            assert!(runs(&text).double(), "{filter}");
        }
        for filter in [
            "branches: [main]",
            "branches: ['*']",
            "branches: ['**', '!land/**']",
            "branches: ['land/**', '!land/batch-*']",
            "branches-ignore: ['land/**']",
            "branches-ignore: [main, 'land/batch-*']",
            "tags: ['v*']",
            "tags-ignore: ['wip-*']",
            "branches: []",
        ] {
            let text = format!("on:\n  pull_request:\n  push:\n    {filter}\n");
            assert_eq!(pair(&text), (false, true), "{filter}");
        }
        // Tags and branches together: branch pushes still count.
        let both = "on:\n  pull_request:\n  push:\n    tags: ['v*']\n    branches: ['land/**']\n";
        assert!(runs(both).double());
    }

    #[test]
    fn pull_request_filters() {
        for (filter, fires) in [
            ("branches: [develop]", true),
            ("branches: ['dev*']", true),
            ("branches: [main, staging]", false),
            ("branches-ignore: [develop]", false),
            ("branches-ignore: [main]", true),
            ("types: [opened, synchronize]", true),
            ("types: [labeled]", false),
            ("types: closed", false),
            ("paths: ['docs/**']", true),
        ] {
            let text = format!("on:\n  push:\n  pull_request:\n    {filter}\n");
            assert_eq!(pair(&text), (true, fires), "{filter}");
        }
        assert_eq!(
            pair("on:\n  pull_request_target:\n    branches: [develop]\n"),
            (false, true)
        );
    }

    #[test]
    fn other_prefixes_and_targets() {
        let text =
            "on:\n  pull_request:\n    branches: [main]\n  push:\n    branches: ['batch/**']\n";
        assert_eq!(pair(text), (false, false));
        let runs = analyse(text, "batch/", "main").unwrap();
        assert!(runs.double());
        assert!(runs.any());
    }

    #[test]
    fn real_world_shape() {
        let text = "\
name: ci
on:
  pull_request:
  push:
    branches: [develop, staging, main]
concurrency:
  group: ci-${{ github.ref }}
  cancel-in-progress: true
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
";
        assert_eq!(pair(text), (false, true));
    }

    #[test]
    fn unreadable_workflows_are_errors() {
        for text in [
            "",
            "- a\n- b\n",
            "name: x\njobs: {}\n",
            "on: 5\n",
            "on: [push\n",
        ] {
            let err = analyse(text, "land/batch-", "develop").unwrap_err();
            assert!(!err.is_empty(), "{text:?}");
        }
    }
}
