//! `git land config` — print the effective config (defaults, then
//! `.git-land.toml`, then the local override) as TOML.

use std::process::ExitCode;

use crate::context::Context;
use crate::error::Result;

pub fn run(ctx: &Context) -> Result<ExitCode> {
    print!("{}", ctx.config.to_toml()?);
    Ok(ExitCode::SUCCESS)
}
