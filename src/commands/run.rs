//! `git land run` — the background runner. Owned by **plan 06**.
//!
//! - `git land run`: run until stopped (SIGTERM / Ctrl-C). One per
//!   repository; a second one exits with an error. See [`crate::daemon`].
//! - `--once` / `--max-iterations <n>`: do that many full iterations
//!   (pick up, check, batch, hand off) and exit 0.
//! - `--poll-ms <ms>`: pause between iterations instead of
//!   `watch.poll_seconds`.
//! - `--install` / `--uninstall`: the user service, see
//!   [`crate::daemon::service`].

use std::process::ExitCode;

use crate::cli::RunArgs;
use crate::context::Context;
use crate::daemon::{self, RunOptions};
use crate::error::Result;

pub fn run(ctx: &Context, args: &RunArgs) -> Result<ExitCode> {
    if args.install {
        daemon::service::install(ctx)?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.uninstall {
        daemon::service::uninstall(ctx)?;
        return Ok(ExitCode::SUCCESS);
    }
    daemon::run(
        ctx,
        &RunOptions {
            max_iterations: if args.once {
                Some(1)
            } else {
                args.max_iterations
            },
            poll_ms: args.poll_ms,
        },
    )
}
