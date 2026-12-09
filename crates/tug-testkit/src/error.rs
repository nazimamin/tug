//! Crate-wide error type for `tug-testkit`.

use std::fmt;
use std::io;

use crate::account::{AccountId, Window};

/// Errors returned when starting, configuring, or scripting a fake server.
///
/// No variant ever carries a credential or token value.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Binding the loopback listener on `127.0.0.1` failed.
    Listen(io::Error),
    /// Two accounts were registered with the same ID.
    DuplicateAccount(AccountId),
    /// An account reused an access or refresh token already held by another account.
    DuplicateToken(AccountId),
    /// No registered account matches this ID.
    UnknownAccount(AccountId),
    /// A quota configured a window with utilization `>= 1.0`.
    ///
    /// Because the real API refuses requests on spent windows, script
    /// [`Reply::WindowSpent`](crate::Reply::WindowSpent) to emit the refusal
    /// and record the spent reading.
    SpentWindow {
        /// Account whose quota was rejected.
        account: AccountId,
        /// Window whose utilization reached or exceeded `1.0`.
        window: Window,
    },
    /// A [`Profile`](crate::Profile) had an empty identifier or non-example email domain.
    InvalidProfile {
        /// Field name that failed validation, such as `email`.
        field: &'static str,
    },
    /// An authorize URL lacked a required OAuth parameter or had an unexpected value.
    AuthorizeUrl {
        /// Parameter name that failed validation, or `path` / `query`.
        parameter: &'static str,
    },
    /// Writing a configuration or seed file for [`Server`](crate::Server) failed.
    #[cfg(feature = "server")]
    Write {
        /// Path that could not be written.
        path: std::path::PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Starting or stopping `tug serve` failed.
    #[cfg(feature = "server")]
    Serve(tug::Error),
    /// Calling the control API of [`Server`](crate::Server) failed.
    #[cfg(feature = "server")]
    Api(tug_client::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Listen(_) => f.write_str("the fake could not listen on 127.0.0.1"),
            Error::DuplicateAccount(id) => write!(f, "two accounts are named {id}"),
            Error::DuplicateToken(id) => {
                write!(f, "account {id} has a token that another account has")
            }
            Error::UnknownAccount(id) => write!(f, "the fake has no account named {id}"),
            Error::SpentWindow { account, window } => write!(
                f,
                "the quota of account {account} puts its {window:?} window at 1.0 or more; \
                 script Reply::WindowSpent to spend a window, because the real API refuses \
                 a request on a spent window"
            ),
            Error::InvalidProfile { field } => write!(
                f,
                "the profile's {field} is empty, or is an email outside example.com, \
                 example.net and example.org"
            ),
            Error::AuthorizeUrl { parameter } => write!(
                f,
                "the authorize URL's {parameter} is missing or is not what a sign-in sends"
            ),
            #[cfg(feature = "server")]
            Error::Write { path, source } => {
                write!(f, "could not write {}: {source}", path.display())
            }
            #[cfg(feature = "server")]
            Error::Serve(error) => write!(f, "tug serve: {error}"),
            #[cfg(feature = "server")]
            Error::Api(error) => write!(f, "the control API of tug serve: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Listen(error) => Some(error),
            #[cfg(feature = "server")]
            Error::Write { source, .. } => Some(source),
            #[cfg(feature = "server")]
            Error::Serve(error) => Some(error),
            #[cfg(feature = "server")]
            Error::Api(error) => Some(error),
            Error::DuplicateAccount(_)
            | Error::DuplicateToken(_)
            | Error::UnknownAccount(_)
            | Error::SpentWindow { .. }
            | Error::InvalidProfile { .. }
            | Error::AuthorizeUrl { .. } => None,
        }
    }
}
