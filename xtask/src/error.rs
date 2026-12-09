//! Error type returned by `xtask` commands.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;

/// Failure returned when an `xtask` command cannot complete.
#[derive(Debug)]
pub enum Error {
    /// Unrecognized command-line arguments. Carries the usage text.
    Usage(&'static str),
    /// A child executable could not be spawned (typically missing from `PATH`).
    Start {
        /// Executable name or path that failed to spawn.
        program: String,
        /// Underlying OS spawn error.
        source: io::Error,
    },
    /// A child process exited with a non-zero status after printing its output.
    Exit {
        /// Formatted command invocation.
        command: String,
        /// Process exit status.
        status: ExitStatus,
    },
    /// A filesystem operation failed for a specific path.
    Io {
        /// Path being accessed when the error occurred.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// A check failed or repository preconditions were not met.
    Failed(String),
}

impl Error {
    /// Builds a closure that attaches `path` to an [`io::Error`].
    pub fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(usage) => write!(f, "unknown command\n\n{usage}"),
            Self::Start { program, source } => write!(f, "could not start `{program}`: {source}"),
            Self::Exit { command, status } => write!(f, "`{command}` failed ({status})"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}
