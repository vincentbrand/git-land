//! The runner's one log file, `<state-dir>/logs/runner.log`.
//!
//! One line per event, appended:
//!
//! ```text
//! 2026-01-01T00:00:10Z pickup branch=agent/a commit=1a2b3c4
//! 2026-01-01T00:00:20Z entry branch=agent/a commit=1a2b3c4 state=green was=checking
//! 2026-01-01T00:00:20Z error stage=handoff count=1 message="gh: connection reset"
//! ```
//!
//! The first word is the time (RFC 3339, UTC, from the tool's clock), the
//! second the event, the rest `key=value` pairs. A value that is empty or
//! contains a space, a quote or `=` is written as a quoted string with
//! `\"`, `\\` and `\n` escapes, so a line never spans lines and can be
//! split on spaces outside quotes.
//!
//! Rotation is by size: when the file would grow past the limit
//! ([`DEFAULT_MAX_BYTES`], or `GIT_LAND_RUNNER_LOG_MAX_BYTES`) it is
//! renamed to `runner.log.1` (replacing the previous one) and a new file
//! is started. At most two files exist.

use std::fs::OpenOptions;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::clock::format_rfc3339;

/// File name inside `<state-dir>/logs/`.
pub const FILE_NAME: &str = "runner.log";

/// Size at which the log is rotated.
pub const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Overrides [`DEFAULT_MAX_BYTES`].
pub const ENV_MAX_BYTES: &str = "GIT_LAND_RUNNER_LOG_MAX_BYTES";

/// Appends event lines to the log. Shared by the runner's threads.
pub struct Logger {
    path: PathBuf,
    max_bytes: u64,
    /// Also print every line to stdout (a runner started by hand in a
    /// terminal).
    echo: bool,
    /// One writer at a time, so rotation and append do not interleave.
    guard: Mutex<()>,
}

impl Logger {
    /// The logger for `logs_dir`; echoes to stdout when that is a
    /// terminal.
    pub fn new(logs_dir: &Path) -> Logger {
        let max_bytes = std::env::var(ENV_MAX_BYTES)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|bytes| *bytes > 0)
            .unwrap_or(DEFAULT_MAX_BYTES);
        Logger::with(logs_dir, max_bytes, std::io::stdout().is_terminal())
    }

    pub fn with(logs_dir: &Path, max_bytes: u64, echo: bool) -> Logger {
        Logger {
            path: logs_dir.join(FILE_NAME),
            max_bytes,
            echo,
            guard: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file the log is rotated to.
    pub fn rotated_path(&self) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Append one event at time `now` (unix seconds). Never fails: a log
    /// that cannot be written is reported on stderr and the runner goes
    /// on.
    pub fn event(&self, now: i64, event: &str, fields: &[(&str, &str)]) {
        let line = format_line(now, event, fields);
        let _guard = self
            .guard
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.echo {
            println!("{}", line.trim_end());
        }
        if let Err(err) = self.append(&line) {
            eprintln!(
                "git-land: cannot write {}: {err}; the line was: {}",
                self.path.display(),
                line.trim_end()
            );
        }
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            // Only `logs/` itself: not a repository that was moved away.
            if !parent.is_dir() {
                std::fs::create_dir(parent)?;
            }
        }
        let size = std::fs::metadata(&self.path).map_or(0, |meta| meta.len());
        if size > 0 && size.saturating_add(line.len() as u64) > self.max_bytes {
            std::fs::rename(&self.path, self.rotated_path())?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())
    }
}

/// One log line, newline included.
pub fn format_line(now: i64, event: &str, fields: &[(&str, &str)]) -> String {
    let mut line = format!("{} {event}", format_rfc3339(now));
    for (key, value) in fields {
        line.push(' ');
        line.push_str(key);
        line.push('=');
        line.push_str(&quote(value));
    }
    line.push('\n');
    line
}

/// A value as it appears after `key=`.
pub fn quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && c != '"' && c != '=' && c != '\\');
    if plain {
        return value.to_string();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if c.is_control() => quoted.push('?'),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_single_and_parseable() {
        let line = format_line(
            1_767_225_600,
            "error",
            &[
                ("stage", "handoff"),
                ("message", "gh said \"no\"\nand left"),
                ("empty", ""),
                ("eq", "a=b"),
            ],
        );
        assert_eq!(
            line,
            "2026-01-01T00:00:00Z error stage=handoff message=\"gh said \\\"no\\\"\\nand left\" empty=\"\" eq=\"a=b\"\n"
        );
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn rotation_keeps_two_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("logs dir");
        let log = Logger::with(&dir, 200, false);
        for n in 0..20 {
            log.event(n, "tick", &[("n", &n.to_string())]);
        }
        let current = std::fs::read_to_string(log.path()).unwrap();
        let rotated = std::fs::read_to_string(log.rotated_path()).unwrap();
        assert!(current.len() as u64 <= 200, "{}", current.len());
        assert!(rotated.len() as u64 <= 200, "{}", rotated.len());
        // The newest line is in the current file, and no line is torn.
        assert!(current.ends_with("tick n=19\n"), "{current}");
        for line in current.lines().chain(rotated.lines()) {
            assert!(line.contains(" tick n="), "{line}");
        }
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(names.len(), 2);
    }
}
