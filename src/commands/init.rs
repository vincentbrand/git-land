//! `git land init` — write a default config (never overwriting one),
//! create the state directory and database, install the hook (plan 05).
//! Safe to run again, from any worktree, and from several at once.

use std::io::Write;
use std::process::ExitCode;

use crate::config::{DEFAULT_TEMPLATE, FILE_NAME};
use crate::context::Context;
use crate::error::{Error, Result};
use crate::handoff;

pub fn run(ctx: &Context) -> Result<ExitCode> {
    let config_path = ctx.repo.worktree_root.join(FILE_NAME);
    let created = write_if_missing(&config_path, DEFAULT_TEMPLATE)?;
    println!(
        "config: {} ({})",
        config_path.display(),
        if created {
            "created"
        } else {
            "already exists, left unchanged"
        }
    );

    let state = ctx.state();
    {
        // Everything that creates state happens under the writer lock, so
        // concurrent inits from several worktrees do not race.
        let _lock = ctx.lock()?;
        state.ensure()?;
        state.open_db()?;
    }
    println!("state:  {}", state.root().display());

    // Plan 05: the pre-push gate. The line always names the file written.
    println!("hook:   {}", handoff::hook::install(ctx)?.describe());

    Ok(ExitCode::SUCCESS)
}

/// Create `path` with `content` unless it exists. Returns whether it was
/// created. Uses `create_new`, so an existing file can never be clobbered,
/// not even when two inits race.
fn write_if_missing(path: &std::path::Path, content: &str) -> Result<bool> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path);
    match file {
        Ok(mut file) => {
            file.write_all(content.as_bytes())
                .map_err(|err| Error::path("write", path, err))?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(Error::path("create", path, err)),
    }
}
