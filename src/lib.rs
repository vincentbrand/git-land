//! `git-land`: check branches locally with `act`, batch the green ones and
//! hand one PR to GitHub.
//!
//! Layout (one owner per file, so the plans can be built in parallel):
//!
//! | Module | Plan | Purpose |
//! |---|---|---|
//! | [`cli`], [`commands`] | 01 | clap tree, one file per command |
//! | [`context`], [`repo`], [`git`], [`config`], [`state`], [`clock`], [`error`] | 01 | shared foundation |
//! | [`engine`] | 02 | verdict engine (`act` on one commit) |
//! | [`queue`], [`worktree`], [`worker`] | 03 | queue and isolation |
//! | [`batch`] | 04 | pool, triggers, assembly, bisect |
//! | [`handoff`] | 05 | push, PRs, pre-push gate |
//! | [`daemon`], [`docker`], [`learning`], [`report`] | 06 | automation and learning |

pub mod batch;
pub mod cli;
pub mod clock;
pub mod commands;
pub mod config;
pub mod context;
pub mod daemon;
pub mod docker;
pub mod engine;
pub mod error;
pub mod git;
pub mod handoff;
pub mod learning;
pub mod process;
pub mod progress;
pub mod queue;
pub mod repo;
pub mod report;
pub mod state;
pub mod worker;
pub mod worktree;

pub use context::Context;
pub use error::{Error, Result};

use std::process::ExitCode;

/// Process exit codes. `check` reserves 0 (green), 1 (red) and 2 (unknown),
/// so everything else stays clear of those.
pub mod exit {
    /// Success; for `check`: green.
    pub const OK: u8 = 0;
    /// A command-specific negative answer; for `check`: red, for `doctor`:
    /// a required tool is missing.
    pub const FAILED: u8 = 1;
    /// For `check`: unknown.
    pub const UNKNOWN: u8 = 2;
    /// The command exists but its plan has not been built yet.
    pub const NOT_IMPLEMENTED: u8 = 3;
    /// The command could not do its work (bad config, not a repo, git failed).
    pub const ERROR: u8 = 4;
    /// The command line could not be parsed.
    pub const USAGE: u8 = 64;
}

/// Entry point of the binary: parse arguments, build the [`Context`], run the
/// command and turn any error into a one-line message and a non-zero exit.
pub fn main() -> ExitCode {
    use clap::Parser;

    let cli = match cli::Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            // Help and version are "errors" for clap but not for the user.
            let code = if err.use_stderr() {
                exit::USAGE
            } else {
                exit::OK
            };
            let _ = err.print();
            return ExitCode::from(code);
        }
    };

    match Context::from_env().and_then(|ctx| commands::dispatch(&ctx, &cli.command)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("git-land: error: {err}");
            ExitCode::from(exit::ERROR)
        }
    }
}
