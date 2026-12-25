//! One file per command. Each exposes
//! `pub fn run(ctx: &Context, ...) -> Result<ExitCode>`; [`dispatch`] routes
//! the parsed command line to it. Errors bubble up to `main`, which prints
//! them as one line and exits with [`crate::exit::ERROR`].

pub mod add;
pub mod check;
pub mod config;
pub mod doctor;
pub mod go;
pub mod hook;
pub mod init;
pub mod remove;
pub mod report;
pub mod retry;
pub mod run;
pub mod skips;
pub mod split;
pub mod status;
pub mod work;

use std::process::ExitCode;

use crate::cli::Command;
use crate::context::Context;
use crate::error::Result;
use crate::exit;

pub fn dispatch(ctx: &Context, command: &Command) -> Result<ExitCode> {
    match command {
        Command::Init => init::run(ctx),
        Command::Doctor => doctor::run(ctx),
        Command::Config => config::run(ctx),
        Command::Check(args) => check::run(ctx, args),
        Command::Add(args) => add::run(ctx, args),
        Command::Remove(args) => remove::run(ctx, args),
        Command::Status(args) => status::run(ctx, args),
        Command::Go(args) => go::run(ctx, args),
        Command::Work(args) => work::run(ctx, args),
        Command::Run(args) => run::run(ctx, args),
        Command::Report(args) => report::run(ctx, args),
        Command::Skips(args) => skips::run(ctx, args),
        Command::Retry(args) => retry::run(ctx, args),
        Command::Split(args) => split::run(ctx, args),
        Command::Hook(args) => hook::run(ctx, args),
    }
}

/// The answer of a command whose plan has not been built: a message on
/// stderr and exit code [`exit::NOT_IMPLEMENTED`] (3, clear of `check`'s
/// 0 green / 1 red / 2 unknown).
pub fn not_implemented(command: &str, plan: &str) -> Result<ExitCode> {
    eprintln!("git-land: `{command}` is not implemented yet (plan {plan})");
    Ok(ExitCode::from(exit::NOT_IMPLEMENTED))
}
