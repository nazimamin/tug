//! Control-API client resolution and local config/state path helpers.
//!
//! Resolves the server socket from the state directory for online commands, and
//! resolves `config.toml` for commands that can read or edit settings while
//! `tug serve` is stopped.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use tug_client::{Client, Error as ClientError, SOCKET_NAME};
use tug_protocol::{ErrorCode, Text};

use crate::execute::Context;
use crate::exit::Error;

/// Builds a [`Client`] pointing at the server socket in `context`'s state
/// directory (`TUG_STATE_DIR`, `$XDG_STATE_HOME/tug`, or
/// `~/.local/state/tug`).
///
/// No connection is opened until a request is sent. Failed calls convert to
/// [`Error::Call`] via `?` and render user-facing messages in [`crate::exit`].
///
/// # Errors
///
/// Returns [`Error::NoStateDir`] when none of the state-directory variables is set.
pub(crate) fn client(context: &Context) -> Result<Client, Error> {
    Ok(Client::new(state_dir(context)?.join(SOCKET_NAME)))
}

/// Resolves the state directory from `context`, making relative paths absolute
/// against the working directory so clients agree with `tug serve`.
pub(crate) fn state_dir(context: &Context) -> Result<PathBuf, Error> {
    let path = tug_config::state_dir(
        context.var("TUG_STATE_DIR"),
        context.var("XDG_STATE_HOME"),
        context.var("HOME"),
    )
    .map_err(Error::NoStateDir)?;
    Ok(tug_config::absolute(path, context.cwd()))
}

/// The config file the environment of `context` names: `TUG_CONFIG`, else
/// `$XDG_CONFIG_HOME/tug/config.toml`, else `~/.config/tug/config.toml`,
/// made absolute as [`state_dir`] is.
pub(crate) fn config_path(context: &Context) -> Result<PathBuf, Error> {
    let path = tug_config::config_path(
        context.var("TUG_CONFIG"),
        context.var("XDG_CONFIG_HOME"),
        context.var("HOME"),
    )
    .map_err(|error| Error::Config {
        path: None,
        error: Box::new(error),
    })?;
    Ok(tug_config::absolute(path, context.cwd()))
}

/// `path` as text a line may hold.
pub(crate) fn shown_path(path: &Path) -> Text {
    Text::new(&path.display().to_string())
}

/// Translates wildcard bind addresses (`0.0.0.0`, `::`) into local loopback
/// targets (`127.0.0.1`, `::1`) so local clients (`tug claude`, `tug env`) always
/// dial a routable address.
#[must_use]
pub(crate) fn connect_address(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
        }
        IpAddr::V6(v6) if v6.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
        }
        IpAddr::V4(_) | IpAddr::V6(_) => addr,
    }
}

/// Whether `error` says that nothing listens on the server's socket.
pub(crate) fn is_down(error: &Error) -> bool {
    matches!(error, Error::Call(ClientError::NotRunning))
}

/// `error`, from a call of `client`, as the command reports it. A refusal for a
/// config file that fails its check is named with the file's path and the fault
/// in the words of `GET /v1/settings`, which name the key as the file writes
/// it: the problem's detail is the safe form, which never names an account, for
/// logs and programs, and the settings are the owner's own screen. With no
/// settings to read, or no fault in them, the detail stands.
pub(crate) async fn explained(client: &Client, error: ClientError) -> Error {
    let ClientError::Refused(problem) = &error else {
        return Error::Call(error);
    };
    if problem.code != ErrorCode::ConfigInvalid {
        return Error::Call(error);
    }
    let settings = client.settings().await.ok();
    let path = settings.as_ref().map(|settings| settings.file.path.clone());
    let fault = settings.and_then(|settings| settings.file.fault);
    Error::ConfigInvalid {
        path,
        fault: fault.or_else(|| problem.detail.clone()),
    }
}
