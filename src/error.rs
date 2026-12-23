//! Error types for `codegraphen`.

use std::fmt;

/// Convenience result alias for `codegraphen` operations.
pub type Result<T> = std::result::Result<T, CodeGraphenError>;

/// Errors produced during parsing, synchronization, persistence, or querying.
#[derive(Debug)]
pub enum CodeGraphenError {
    /// Wrapper around a `higher-graphen-core` error.
    Core(higher_graphen_core::CoreError),
    /// Wrapper around an I/O error.
    Io(std::io::Error),
    /// Wrapper around a SQLite error.
    Sqlite(rusqlite::Error),
    /// Wrapper around a JSON serialization/deserialization error.
    Json(serde_json::Error),
    /// Source file failed to parse cleanly.
    Parse {
        /// Repository-relative file path.
        path: String,
        /// Explanation of the parse failure.
        reason: String,
    },
    /// Invalid user input or inconsistent repository state.
    InvalidInput(String),
}

impl fmt::Display for CodeGraphenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core(err) => write!(f, "higher-graphen error: {err}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::Json(err) => write!(f, "json error: {err}"),
            Self::Parse { path, reason } => write!(f, "parse error in {path}: {reason}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
        }
    }
}

impl std::error::Error for CodeGraphenError {}

impl From<higher_graphen_core::CoreError> for CodeGraphenError {
    fn from(value: higher_graphen_core::CoreError) -> Self {
        Self::Core(value)
    }
}

impl From<std::io::Error> for CodeGraphenError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rusqlite::Error> for CodeGraphenError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<serde_json::Error> for CodeGraphenError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}
