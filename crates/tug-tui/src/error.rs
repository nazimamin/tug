//! Error type returned by the `tug-tui` dashboard runtime.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Failures that `tug tui` can return to its caller.
#[derive(Debug)]
pub enum Error {
    /// Standard input or standard output is not an interactive terminal.
    NotTty,
    /// Communicating with `tug serve` over the Unix control socket failed.
    Client(tug_client::Error),
    /// Setting up, drawing to, or restoring the terminal failed.
    Terminal(io::Error),
    /// Opening or writing the optional `--activity-log` file failed.
    ActivityLog {
        /// Path that failed.
        path: PathBuf,
        /// Underlying OS error.
        source: io::Error,
    },
}

impl Error {
    /// Returns `true` when `tug serve` is not listening on the Unix socket.
    ///
    /// The `tug` CLI maps this error to exit code 3.
    #[must_use]
    pub fn is_not_running(&self) -> bool {
        matches!(self, Self::Client(tug_client::Error::NotRunning))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTty => f.write_str("tug tui requires an interactive terminal (TTY)"),
            Self::Client(err) => write!(f, "{err}"),
            Self::Terminal(err) => write!(f, "terminal error: {err}"),
            Self::ActivityLog { path, source } => {
                write!(
                    f,
                    "cannot open activity log `{}`: {source}",
                    tug_protocol::Text::new(&path.display().to_string())
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotTty => None,
            Self::Client(err) => Some(err),
            Self::Terminal(err) => Some(err),
            Self::ActivityLog { source, .. } => Some(source),
        }
    }
}

impl From<tug_client::Error> for Error {
    fn from(err: tug_client::Error) -> Self {
        Self::Client(err)
    }
}
