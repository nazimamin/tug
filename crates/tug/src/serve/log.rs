//! Structured stderr logging and startup summary lines for `tug serve`.
//!
//! Configures `tracing_subscriber` from `TUG_LOG` so events below the active
//! level are never formatted. Accounts are always logged by numeric ID, and
//! external paths are formatted with `Debug` quoting so control characters
//! cannot forge log lines or inject terminal escape sequences.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime};

use http::Uri;
use tracing::Subscriber;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tug_config::ConfigFile;
use tug_domain::AccountId;
use tug_protocol::Timestamp;

use crate::error::Error;

/// The level when `TUG_LOG` is unset or empty.
const LEVEL: LevelFilter = LevelFilter::INFO;
/// A start says when a restart renews the certificate chain once that is
/// this near.
const RENEWAL_NOTICE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Parses the log level configured by `TUG_LOG`.
///
/// Accepts `off`, `error`, `warn`, `info`, `debug`, or `trace` (case
/// insensitive), defaulting to `info` when unset or empty.
///
/// # Errors
///
/// Returns [`Error::LogLevel`] for any unrecognized or non-UTF-8 value.
pub(crate) fn parse_level(value: Option<&OsStr>) -> Result<LevelFilter, Error> {
    match value.map(OsStr::to_str) {
        None => Ok(LEVEL),
        Some(Some("")) => Ok(LEVEL),
        Some(Some(name)) => name.parse().map_err(|_| Error::LogLevel),
        Some(None) => Err(Error::LogLevel),
    }
}

/// Sends every log line of this process to standard error at `level`.
/// `serve::run` calls it once, before `serve::start`.
///
/// # Errors
///
/// [`Error::Log`] when this process has set up its log already.
pub(crate) fn install(level: LevelFilter) -> Result<(), Error> {
    tracing::subscriber::set_global_default(subscriber(level, io::stderr)).map_err(|_| Error::Log)
}

/// The log's lines, at `level`, written to what `writer` makes: plain text
/// with no colour, one line for each event with its fields.
pub(super) fn subscriber<W>(
    level: LevelFilter,
    writer: W,
) -> impl Subscriber + Send + Sync + 'static
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(writer)
        .finish()
}

/// Logs startup metadata once `config.toml` has been read.
///
/// Records the binary version, PID, config file path and presence, state
/// directory, and a warning listing active test overrides when
/// `testing = true`.
pub(crate) fn starting(config: &ConfigFile, state_dir: &Path) {
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        "tug serve is starting"
    );
    tracing::info!(path = ?config.path(), exists = config.exists(), "the config file");
    tracing::info!(path = ?state_dir, "the state folder");
    if let Some(test) = config.config().testing() {
        tracing::warn!(
            upstream = %Address(test.upstream()),
            token_endpoint = %Address(test.token_endpoint()),
            allow_loopback = test.allow_loopback(),
            seed = ?test.seed(),
            "testing = true: test settings are in force"
        );
    }
}

/// What the lines at the end of a start report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Started<'a> {
    /// The address the proxy listens on.
    pub(crate) proxy: SocketAddr,
    /// The API's socket.
    pub(crate) socket: &'a Path,
    /// Optional TCP control listener address.
    pub(crate) control: Option<SocketAddr>,
    /// How many accounts the pool has.
    pub(crate) accounts: usize,
    /// The current account, when the pool has one.
    pub(crate) current: Option<AccountId>,
    /// How many launches were restored.
    pub(crate) launches: usize,
    /// The moment from which a start renews the certificate chain.
    pub(crate) renews_from: SystemTime,
}

/// The lines a start writes once the proxy and the API listen, at `now`:
/// where they listen, the pool, the launches restored, and, when it is
/// within 14 days, the date from which a restart renews the certificate
/// chain. `serve::start` calls it last.
pub(crate) fn started(facts: &Started<'_>, now: SystemTime) {
    if let Some(control) = facts.control {
        tracing::info!(proxy = %facts.proxy, control = %control, socket = ?facts.socket, "listening");
    } else {
        tracing::info!(proxy = %facts.proxy, socket = ?facts.socket, "listening");
    }
    tracing::info!(
        accounts = facts.accounts,
        current = %Current(facts.current),
        "the pool"
    );
    tracing::info!(launches = facts.launches, "launches restored");
    let near = now
        .checked_add(RENEWAL_NOTICE)
        .is_none_or(|soon| facts.renews_from <= soon);
    if near {
        tracing::info!(
            renews_from = %Date(facts.renews_from),
            "a start from this date makes a new certificate chain"
        );
    }
}

/// A test setting's address, or what stands in its place.
struct Address<'a>(Option<&'a Uri>);

impl fmt::Display for Address<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(address) => write!(f, "{address}"),
            None => f.write_str("the provider's own"),
        }
    }
}

/// The current account's ID, or `none`.
struct Current(Option<AccountId>);

impl fmt::Display for Current {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(account) => write!(f, "{account}"),
            None => f.write_str("none"),
        }
    }
}

/// A moment in RFC 3339, in UTC.
struct Date(SystemTime);

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match Timestamp::try_from(self.0) {
            Ok(timestamp) => write!(f, "{timestamp}"),
            Err(_) => write!(f, "{:?}", self.0),
        }
    }
}

#[cfg(test)]
mod tests;
