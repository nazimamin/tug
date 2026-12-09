//! Error type for persistent storage operations.

use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::launch::LaunchId;

/// Error returned when opening, reading, or writing the Tug state directory.
///
/// Error messages identify the affected path and recovery action. They never
/// include tokens, credential bodies, account names, or raw file contents. A
/// malformed credentials file is reported by line and column only.
#[derive(Debug)]
pub enum Error {
    /// Another process currently holds the state directory lock.
    Locked {
        /// Path to the locked state directory.
        dir: PathBuf,
        /// Holder process ID, if recorded in the lock file.
        pid: Option<u32>,
    },
    /// A filesystem operation on a state file or directory failed.
    File {
        /// Affected file or directory path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// SQLite rejected a database open, query, migration, or write.
    Database {
        /// Path to `state.db`.
        path: PathBuf,
        /// Underlying SQLite error.
        source: rusqlite::Error,
    },
    /// The state database schema version is newer than this binary supports.
    NewerDatabase {
        /// Path to `state.db`.
        path: PathBuf,
        /// Schema version found in the database.
        found: i64,
        /// Highest schema version supported by this binary.
        known: i64,
    },
    /// A row in `state.db` contains a value that violates domain invariants.
    Corrupt {
        /// Table containing the invalid value.
        table: &'static str,
        /// Column containing the invalid value.
        column: &'static str,
    },
    /// The credentials file could not be parsed as valid credentials JSON.
    CredentialsUnreadable {
        /// Path to `credentials.json`.
        path: PathBuf,
        /// 1-based line number of the parse error.
        line: usize,
        /// 1-based column number of the parse error.
        column: usize,
    },
    /// The credentials file format version is newer than this binary supports.
    NewerCredentials {
        /// Path to `credentials.json`.
        path: PathBuf,
        /// Format version found in the file.
        found: u64,
        /// Highest format version supported by this binary.
        known: u64,
    },
    /// A launch with this ID is already registered.
    LaunchExists(LaunchId),
    /// No registered launch matches this ID.
    UnknownLaunch(LaunchId),
    /// Too many acknowledged writes are already queued because disk I/O is stalled.
    Busy,
    /// A pre-commit gate cancelled an acknowledged write before it started.
    Cancelled,
    /// The background writer thread has stopped and can no longer persist changes.
    Stopped,
    /// Spawning the background writer thread failed.
    Spawn(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Locked { dir, pid } => {
                let holder = pid
                    .map(|pid| format!(" (process {pid})"))
                    .unwrap_or_default();
                write!(
                    f,
                    "another Tug server{holder} holds the state folder {}; stop it first, \
                     or set TUG_STATE_DIR to another folder",
                    dir.display()
                )
            }
            Error::File { path, source } => write!(f, "could not use {}: {source}", path.display()),
            Error::Database { path, source } => write!(
                f,
                "could not read or write the state database {}: {source}",
                path.display()
            ),
            Error::NewerDatabase { path, found, known } => write!(
                f,
                "the state database {} was written by a newer Tug (schema {found}; this Tug \
                 knows schema {known} and older); run that Tug, or move the file aside to \
                 start without saved state",
                path.display()
            ),
            Error::Corrupt { table, column } => write!(
                f,
                "the state database holds a value this Tug cannot read in `{table}.{column}`; \
                 restore the file from a backup, or move it aside to start without saved state"
            ),
            Error::CredentialsUnreadable { path, line, column } => write!(
                f,
                "the credentials file {} is not valid at line {line}, column {column}; restore \
                 it from a backup, or move it aside and sign each account in again",
                path.display()
            ),
            Error::NewerCredentials { path, found, known } => write!(
                f,
                "the credentials file {} was written by a newer Tug (version {found}; this Tug \
                 knows version {known} and older); run that Tug",
                path.display()
            ),
            Error::LaunchExists(id) => write!(f, "a launch with the ID {id} is already registered"),
            Error::UnknownLaunch(id) => write!(f, "no launch has the ID {id}"),
            Error::Busy => f.write_str(
                "too many changes are waiting to be saved, because the disk is slow or stalled; \
                 try again in a moment",
            ),
            Error::Cancelled => f.write_str("the save was cancelled before it started"),
            Error::Stopped => f.write_str(
                "the store's writer has stopped, so nothing more can be saved; restart the server",
            ),
            Error::Spawn(source) => write!(f, "could not start the store's writer: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::File { source, .. } | Error::Spawn(source) => Some(source),
            Error::Database { source, .. } => Some(source),
            Error::Locked { .. }
            | Error::NewerDatabase { .. }
            | Error::Corrupt { .. }
            | Error::CredentialsUnreadable { .. }
            | Error::NewerCredentials { .. }
            | Error::LaunchExists(_)
            | Error::UnknownLaunch(_)
            | Error::Busy
            | Error::Cancelled
            | Error::Stopped => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    /// An error crosses threads inside the writer's status, and the core
    /// shares the handle between its tasks.
    #[test]
    fn the_error_and_the_handle_can_cross_threads() {
        fn shared<T: Send + Sync + 'static>() {}
        shared::<Error>();
        shared::<Store>();
    }
}
