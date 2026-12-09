//! Core error type returned to callers of [`Core`](crate::Core).
//!
//! Three companion error types cover narrower failure boundaries:
//!
//! - [`net::Error`](crate::net::Error): startup failures when configuring an upstream address or
//!   building the connector.
//! - [`net::Unsent`](crate::net::Unsent): per-request transport failures when no upstream HTTP
//!   reply was received.
//! - [`NotSaved`]: persistence refusals sent back from the store and surfaced via
//!   [`Error::NotSaved`].

use std::fmt;

use tug_domain::{AccountId, ProfileName};
use tug_providers::{CodexPasteRefusal, PasteRefusal};

use crate::launch::LaunchId;
use crate::save::NotSaved;
use crate::sign_in::SignInId;

/// Error returned by [`Core`](crate::Core) operations.
///
/// No variant contains tokens, API keys, email addresses, or message text.
#[derive(Debug)]
pub enum Error {
    /// A domain validation or state-transition rule rejected the operation.
    Domain(tug_domain::Error),
    /// A persisted credential could not be decoded (carries the offending field name).
    Credential(&'static str),
    /// The outbound upstream connector failed to initialize.
    Net(crate::net::Error),
    /// The operating system random generator failed while creating an ID, token, or verifier.
    Random,
    /// Binding the temporary loopback callback listener (`127.0.0.1:0`) for sign-in failed.
    Listen(std::io::ErrorKind),
    /// The backing store refused or timed out while saving a change, so it did not take effect.
    NotSaved(NotSaved),
    /// No active launch exists with this ID.
    UnknownLaunch(LaunchId),
    /// The requested launch named a profile not present in the active configuration.
    UnknownProfile(ProfileName),
    /// Adding an account requires a credential via
    /// [`Core::add_account`](crate::Core::add_account) rather than a bare domain command.
    NoCredential,
    /// Another pooled account is already signed in with the same account and organization UUID.
    ///
    /// Keeping two accounts on the same login breaks both on the first token refresh.
    AccountExists(AccountId),
    /// Renaming an account collided with an existing `[accounts.<name>]` table in `config.toml`.
    ///
    /// No state was changed. Remove the stale table from the config file or choose another name.
    TableLeft,
    /// The core is shutting down and no longer accepts mutations.
    Stopping,
    /// Editing or reloading `config.toml` failed (validation, lock contention, or I/O error).
    ///
    /// The inner error names only keys or paths, never secret values from the file.
    Config(tug_config::Error),
    /// No sign-in exists with this ID, or it ended more than ten minutes ago and was pruned.
    UnknownSignIn(SignInId),
    /// The sign-in is no longer waiting for input, so it cannot accept a code or be cancelled.
    SignInNotWaiting,
    /// The maximum of four concurrent sign-ins are already in progress.
    TooManySignIns,
    /// The pasted Anthropic authorization text could not be parsed. The sign-in keeps waiting.
    Paste(PasteRefusal),
    /// The pasted Codex redirect URL could not be parsed. The sign-in keeps waiting.
    CodexPaste(CodexPasteRefusal),
    /// An API-key account was requested for a provider that does not support API-key auth.
    ApiKeyProviderUnsupported,
    /// Replacing an API key was requested on an account that authenticates with OAuth.
    NotApiKeyAccount(AccountId),
    /// A direct API call (`POST /v1/api`) specified a disallowed method, path, or host.
    InvalidApiTarget(String),
    /// A direct API call found no matching account for the target host or crossed providers.
    ProviderMismatch(String),
    /// A direct API call failed before receiving an upstream HTTP response.
    UpstreamFailed(String),
    /// A `callback.net` cross-machine sync operation failed or was refused.
    Callback(String),
    /// No `callback.net` sign-in exists with this ID, or it expired after ten minutes.
    UnknownCallbackLogin(u64),
    /// A per-account or fleet routing URL was invalid or pointed at Tug's own listener.
    ///
    /// Proxy credentials are never included in this message.
    InvalidRouting(String),
    /// A sign-in request combined an unsupported provider, method, or option set.
    InvalidSignIn(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Domain(error) => write!(f, "the pool refused: {error}"),
            Error::Credential(field) => {
                write!(f, "a stored credential cannot be read: its {field}")
            }
            Error::Net(error) => write!(f, "the upstream connector cannot start: {error}"),
            Error::Random => f.write_str("the system's random source failed"),
            Error::Listen(kind) => {
                write!(f, "a sign-in's loopback port could not be bound: {kind}")
            }
            Error::NotSaved(not) => write!(f, "the change was {not}"),
            Error::UnknownLaunch(launch) => write!(f, "no running launch has the ID {launch}"),
            Error::UnknownProfile(profile) => {
                write!(f, "no profile named {profile} is configured")
            }
            Error::NoCredential => f.write_str("an account is added with its credential"),
            Error::AccountExists(account) => {
                write!(f, "account {account} is signed in as this account already")
            }
            Error::TableLeft => f.write_str(
                "the config file has a table under the new name already; take it out of the file, \
                 or choose another name",
            ),
            Error::Stopping => f.write_str("the server is stopping"),
            // The safe form: this text reaches the log and a problem.
            Error::Config(error) => write!(f, "the config file was not edited: {}", error.safe()),
            Error::UnknownSignIn(sign_in) => write!(f, "no sign-in has the ID {sign_in}"),
            Error::SignInNotWaiting => f.write_str("the sign-in is not waiting for a code"),
            Error::TooManySignIns => f.write_str("four sign-ins are under way already"),
            Error::Paste(refusal) => write!(f, "the pasted text cannot be used: {refusal}"),
            Error::CodexPaste(refusal) => write!(f, "the pasted text cannot be used: {refusal}"),
            Error::ApiKeyProviderUnsupported => {
                f.write_str("API-key accounts are supported for Anthropic only")
            }
            Error::NotApiKeyAccount(account) => {
                write!(f, "account {account} does not use an API key")
            }
            Error::InvalidApiTarget(reason)
            | Error::ProviderMismatch(reason)
            | Error::UpstreamFailed(reason)
            | Error::Callback(reason)
            | Error::InvalidRouting(reason)
            | Error::InvalidSignIn(reason) => f.write_str(reason),
            Error::UnknownCallbackLogin(id) => {
                write!(f, "no callback.net sign-in has the ID {id}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Domain(error) => Some(error),
            Error::Net(error) => Some(error),
            Error::NotSaved(not) => Some(not),
            Error::Config(error) => Some(error),
            Error::Credential(_)
            | Error::Random
            | Error::Listen(_)
            | Error::UnknownLaunch(_)
            | Error::UnknownProfile(_)
            | Error::NoCredential
            | Error::AccountExists(_)
            | Error::TableLeft
            | Error::Stopping
            | Error::UnknownSignIn(_)
            | Error::SignInNotWaiting
            | Error::TooManySignIns
            | Error::Paste(_)
            | Error::CodexPaste(_)
            | Error::ApiKeyProviderUnsupported
            | Error::NotApiKeyAccount(_)
            | Error::InvalidApiTarget(_)
            | Error::ProviderMismatch(_)
            | Error::UpstreamFailed(_)
            | Error::Callback(_)
            | Error::UnknownCallbackLogin(_)
            | Error::InvalidRouting(_)
            | Error::InvalidSignIn(_) => None,
        }
    }
}

impl From<tug_domain::Error> for Error {
    fn from(error: tug_domain::Error) -> Error {
        Error::Domain(error)
    }
}

impl From<crate::net::Error> for Error {
    fn from(error: crate::net::Error) -> Error {
        Error::Net(error)
    }
}

impl From<tug_config::Error> for Error {
    fn from(error: tug_config::Error) -> Error {
        Error::Config(error)
    }
}

impl From<NotSaved> for Error {
    fn from(not: NotSaved) -> Error {
        Error::NotSaved(not)
    }
}
