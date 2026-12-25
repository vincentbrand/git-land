//! `git land report [--since <date>] [--json]` — savings and reliability
//! report. Owned by **plan 06**.
//!
//! Prints [`crate::report::Report`]: as aligned text, or with `--json` as
//! the object documented in [`crate::report`]. `--since` takes what
//! [`crate::clock::parse_timestamp`] takes: `YYYY-MM-DD` (midnight UTC),
//! an RFC 3339 time or unix seconds. Read-only: it creates no state and
//! asks GitHub nothing.

use std::process::ExitCode;

use crate::cli::ReportArgs;
use crate::clock::parse_timestamp;
use crate::context::Context;
use crate::error::{Error, Result};
use crate::exit;
use crate::report;

pub fn run(ctx: &Context, args: &ReportArgs) -> Result<ExitCode> {
    let since = args
        .since
        .as_deref()
        .map(|text| {
            parse_timestamp(text).map_err(|_| {
                Error::other(format!(
                    "invalid --since `{text}`: expected YYYY-MM-DD, an RFC 3339 time or unix seconds"
                ))
            })
        })
        .transpose()?;
    let report = report::build(ctx, since)?;
    if args.json {
        let text = serde_json::to_string_pretty(&report)
            .map_err(|err| Error::other(format!("cannot print the report: {err}")))?;
        println!("{text}");
    } else {
        print!("{}", report::render_text(&report));
    }
    Ok(ExitCode::from(exit::OK))
}
