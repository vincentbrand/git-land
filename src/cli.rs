//! The complete command tree, for every plan. Commands whose plan is not
//! built yet parse their arguments and answer "not implemented yet".
//!
//! Each command's code lives in `commands/<name>.rs`; adding behaviour does
//! not require touching this file unless the command line itself changes.

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "git-land",
    bin_name = "git land",
    version,
    about = "Check branches locally with act, batch the green ones, send one PR",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write a default config, create the state directory, install the hook
    Init,
    /// Check that git, docker and act are present and usable
    Doctor,
    /// Print the effective config after defaults and overrides
    Config,
    /// Run the local check on one branch and print the verdict
    ///
    /// Exit code: 0 green, 1 red, 2 unknown.
    Check(CheckArgs),
    /// Put a branch in the queue
    Add(AddArgs),
    /// Take a branch out of the queue
    Remove(RemoveArgs),
    /// Show queue, verdicts, batch pool and trigger progress
    Status(StatusArgs),
    /// Close the batch now
    Go(GoArgs),
    /// Check the next queued entry (internal, used by the runner)
    #[command(hide = true)]
    Work(WorkArgs),
    /// Background runner: pick up, check, batch and hand off automatically
    Run(RunArgs),
    /// Savings and reliability report
    Report(ReportArgs),
    /// List jobs that are no longer tried locally, or clear one
    Skips(SkipsArgs),
    /// Send a failed batch again after a fix
    Retry(BatchArgs),
    /// Send the branches of a failed batch as regular PRs
    Split(BatchArgs),
    /// Entry points for git hooks (internal)
    #[command(hide = true)]
    Hook(HookArgs),
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Branch to check [default: the current branch]
    pub branch: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    /// Branch to queue [default: the current branch]
    pub branch: Option<String>,
}

#[derive(Debug, Args)]
pub struct RemoveArgs {
    /// Branch to take out of the queue
    pub branch: String,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Show one branch in detail
    pub branch: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct WorkArgs {
    /// Check one queued entry and stop
    #[arg(long, conflicts_with = "max")]
    pub once: bool,
    /// Start at most this many checks
    #[arg(long, value_name = "N")]
    pub max: Option<usize>,
}

#[derive(Debug, Args)]
pub struct GoArgs {
    /// Assemble and check the batch, push nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Install the runner as a user service (launchd / systemd)
    #[arg(long, conflicts_with_all = ["uninstall", "once", "max_iterations"])]
    pub install: bool,
    /// Remove the user service
    #[arg(long, conflicts_with_all = ["once", "max_iterations"])]
    pub uninstall: bool,
    /// Do one full iteration (pick up, check, batch, hand off) and stop
    #[arg(long, conflicts_with = "max_iterations")]
    pub once: bool,
    /// Stop after this many iterations
    #[arg(long, value_name = "N")]
    pub max_iterations: Option<u64>,
    /// Milliseconds between iterations [default: watch.poll_seconds]
    #[arg(long, value_name = "MS")]
    pub poll_ms: Option<u64>,
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// Only count what happened since this date (YYYY-MM-DD or RFC 3339)
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SkipsArgs {
    #[command(subcommand)]
    pub action: Option<SkipsAction>,
    /// Print the result as JSON
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum SkipsAction {
    /// List the skip list and the jobs demoted for drift (the default)
    List,
    /// Take a job off the skip list and lift its drift demotion
    Clear {
        /// Job to try and trust locally again: `ci.yml/test`, or `test`
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        job: Option<String>,
        /// Clear every listed job
        #[arg(long)]
        all: bool,
    },
}

/// Arguments of `retry` and `split`.
#[derive(Debug, Args)]
pub struct BatchArgs {
    /// Batch id, as shown by `git land status`
    pub batch: String,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub hook: HookCommand,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Called by the pre-push hook: `git land hook pre-push "$@"`, with
    /// git's ref lines on stdin
    PrePush {
        /// Name of the remote being pushed to
        remote: Option<String>,
        /// URL of that remote
        url: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Command {
        let mut full = vec!["git-land"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
            .unwrap_or_else(|err| panic!("{args:?} should parse: {err}"))
            .command
    }

    #[test]
    fn clap_tree_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_command_parses() {
        assert!(matches!(parse(&["init"]), Command::Init));
        assert!(matches!(parse(&["doctor"]), Command::Doctor));
        assert!(matches!(parse(&["config"]), Command::Config));
        assert!(matches!(
            parse(&["work"]),
            Command::Work(WorkArgs {
                once: false,
                max: None
            })
        ));
        assert!(matches!(
            parse(&["work", "--once"]),
            Command::Work(WorkArgs {
                once: true,
                max: None
            })
        ));
        assert!(matches!(
            parse(&["work", "--max", "3"]),
            Command::Work(WorkArgs {
                once: false,
                max: Some(3)
            })
        ));
        assert!(matches!(
            parse(&["check"]),
            Command::Check(CheckArgs {
                branch: None,
                json: false
            })
        ));
        assert!(matches!(
            parse(&["check", "agent/x", "--json"]),
            Command::Check(CheckArgs { branch: Some(b), json: true }) if b == "agent/x"
        ));
        assert!(matches!(
            parse(&["add"]),
            Command::Add(AddArgs { branch: None })
        ));
        assert!(matches!(
            parse(&["remove", "agent/x"]),
            Command::Remove(RemoveArgs { branch }) if branch == "agent/x"
        ));
        assert!(matches!(
            parse(&["status", "--json", "agent/x"]),
            Command::Status(StatusArgs {
                branch: Some(_),
                json: true
            })
        ));
        assert!(matches!(
            parse(&["go"]),
            Command::Go(GoArgs { dry_run: false, .. })
        ));
        assert!(matches!(
            parse(&["go", "--dry-run"]),
            Command::Go(GoArgs { dry_run: true, .. })
        ));
        assert!(matches!(
            parse(&["run", "--install"]),
            Command::Run(RunArgs { install: true, .. })
        ));
        assert!(matches!(
            parse(&["run", "--max-iterations", "3", "--poll-ms", "20"]),
            Command::Run(RunArgs {
                install: false,
                uninstall: false,
                once: false,
                max_iterations: Some(3),
                poll_ms: Some(20),
            })
        ));
        assert!(matches!(
            parse(&["run", "--once"]),
            Command::Run(RunArgs { once: true, .. })
        ));
        assert!(matches!(
            parse(&["run", "--uninstall"]),
            Command::Run(RunArgs {
                uninstall: true,
                ..
            })
        ));
        assert!(matches!(
            parse(&["report", "--since", "2026-01-01", "--json"]),
            Command::Report(ReportArgs {
                since: Some(_),
                json: true
            })
        ));
        assert!(matches!(
            parse(&["skips"]),
            Command::Skips(SkipsArgs {
                action: None,
                json: false
            })
        ));
        assert!(matches!(
            parse(&["skips", "list", "--json"]),
            Command::Skips(SkipsArgs {
                action: Some(SkipsAction::List),
                json: true
            })
        ));
        assert!(matches!(
            parse(&["skips", "clear", "ci.yml/test"]),
            Command::Skips(SkipsArgs { action: Some(SkipsAction::Clear { job: Some(job), all: false }), .. }) if job == "ci.yml/test"
        ));
        assert!(matches!(
            parse(&["skips", "clear", "--all"]),
            Command::Skips(SkipsArgs {
                action: Some(SkipsAction::Clear {
                    job: None,
                    all: true
                }),
                ..
            })
        ));
        assert!(matches!(
            parse(&["retry", "7"]),
            Command::Retry(BatchArgs { batch }) if batch == "7"
        ));
        assert!(matches!(
            parse(&["split", "7"]),
            Command::Split(BatchArgs { batch }) if batch == "7"
        ));
        assert!(matches!(
            parse(&["hook", "pre-push", "origin", "/path/to/origin.git"]),
            Command::Hook(HookArgs {
                hook: HookCommand::PrePush {
                    remote: Some(_),
                    url: Some(_)
                }
            })
        ));
    }

    #[test]
    fn missing_and_unknown_arguments_are_rejected() {
        for args in [
            &["remove"][..],
            &["retry"],
            &["split"],
            &["skips", "clear"],
            &["skips", "clear", "ci.yml/test", "--all"],
            &["check", "--jsno"],
            &["run", "--install", "--once"],
            &["run", "--once", "--max-iterations", "2"],
            &["frobnicate"],
            &[],
        ] {
            let mut full = vec!["git-land"];
            full.extend_from_slice(args);
            assert!(Cli::try_parse_from(full).is_err(), "{args:?} should fail");
        }
    }
}
