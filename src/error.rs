//! The one error type shared by the whole crate.
//!
//! Every variant renders as a single line, because `main` prints it as
//! `git-land: error: <message>` and exits with [`crate::exit::ERROR`].

use std::path::Path;

use crate::git::GitError;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Git(#[from] GitError),

    #[error("not inside a git work tree: {0}")]
    NotARepo(String),

    #[error("config: {0}")]
    Config(String),

    #[error("state: {0}")]
    State(String),

    #[error("database: {}", one_line(&.0.to_string()))]
    Db(#[from] rusqlite::Error),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    #[error("{0}")]
    Clock(String),

    /// Anything else. Keep the message to one line.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// An I/O error with a short description of what was being done.
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }

    /// An I/O error about one path: `cannot <action> <path>: <cause>`.
    pub fn path(action: &str, path: &Path, source: std::io::Error) -> Self {
        Error::io(format!("cannot {action} {}", path.display()), source)
    }

    pub fn other(message: impl Into<String>) -> Self {
        Error::Other(message.into())
    }
}

/// First non-empty line of `text`, trimmed. Used to keep messages that come
/// from other programs to one line.
pub fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}
