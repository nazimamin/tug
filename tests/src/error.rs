//! Crate-wide error type for `tug-tests`.
//!
//! No variant carries credentials, tokens, or message contents.

use std::fmt;
use std::io;
use std::net::SocketAddr;

/// Errors returned while configuring, driving, or validating a test proxy.
#[derive(Debug)]
pub enum Error {
    /// Harness refused to bind or dial the reserved local port.
    OwnerPort {
        /// Subsystem or role that requested the reserved port.
        role: &'static str,
    },
    /// Harness refused a non-loopback network address.
    NotLoopback {
        /// Subsystem or role that supplied the address.
        role: &'static str,
        /// Rejected non-loopback socket address.
        addr: SocketAddr,
    },
    /// Configuration, name, or input failed validation before execution.
    Invalid {
        /// Category of input that failed validation.
        what: &'static str,
        /// Explanation of the validation failure.
        detail: String,
    },
    /// Scenario script could not be executed as written.
    Script {
        /// Description of the script error.
        detail: String,
    },
    /// Local file or child-process I/O failed.
    Io {
        /// Description of the attempted operation.
        action: &'static str,
        /// Underlying OS error.
        source: io::Error,
    },
    /// HTTP or TLS exchange failed or timed out.
    Http {
        /// Description of the attempted network operation.
        action: &'static str,
        /// Human-readable error detail.
        detail: String,
    },
    /// Response or fixture did not match the expected shape or content.
    Unexpected {
        /// Subject whose shape or content was unexpected.
        what: &'static str,
        /// Explanation of the mismatch.
        detail: String,
    },
    /// Underlying fake provider rejected a scripted operation.
    Fake(tug_testkit::Error),
    /// In-process Tug server failed to start, query, or stop.
    Tug(tug_testkit::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OwnerPort { role } => {
                write!(f, "refused: {role} would use reserved local port 3456")
            }
            Self::NotLoopback { role, addr } => {
                write!(f, "refused: {role} {addr} is not on this machine")
            }
            Self::Invalid { what, detail } => write!(f, "refused {what}: {detail}"),
            Self::Script { detail } => write!(f, "the script cannot be played: {detail}"),
            Self::Io { action, source } => write!(f, "could not {action}: {source}"),
            Self::Http { action, detail } => write!(f, "could not {action}: {detail}"),
            Self::Unexpected { what, detail } => write!(f, "{what} is not as expected: {detail}"),
            Self::Fake(error) => write!(f, "the fake provider refused a step: {error}"),
            Self::Tug(error) => write!(f, "Tug under test: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Fake(error) | Self::Tug(error) => Some(error),
            Self::OwnerPort { .. }
            | Self::NotLoopback { .. }
            | Self::Invalid { .. }
            | Self::Script { .. }
            | Self::Http { .. }
            | Self::Unexpected { .. } => None,
        }
    }
}

/// Maps an I/O error to [`Error::Io`], for `map_err`.
pub(crate) fn io(action: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |source| Error::Io { action, source }
}

/// Maps any displayable failure to [`Error::Http`], for `map_err`.
pub(crate) fn http<E: fmt::Display>(action: &'static str) -> impl FnOnce(E) -> Error {
    move |error| Error::Http {
        action,
        detail: error.to_string(),
    }
}

/// An [`Error::Invalid`] with its detail.
pub(crate) fn invalid(what: &'static str, detail: impl Into<String>) -> Error {
    Error::Invalid {
        what,
        detail: detail.into(),
    }
}
