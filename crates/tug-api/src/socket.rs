//! Owner-only Unix domain socket binding and cleanup.
//!
//! Validates the socket path length and parent directory permissions before
//! binding so non-owners cannot race the window between `bind` and `chmod 600`.
//! Stale socket cleanup is handled by `tug serve` before calling into this
//! crate, so any existing file at the socket path is rejected.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tokio::net::UnixListener;
use tug_protocol::SocketPathTooLong;

use crate::error::Error;

/// Socket file mode allowing only the owner to connect.
const OWNER_ONLY: u32 = 0o600;
/// Group and world permission bits that must remain clear on the parent
/// directory.
const NOT_OWNER: u32 = 0o077;

/// Binds an owner-only Unix socket at `path`.
///
/// # Errors
///
/// - [`Error::PathTooLong`] if `path` exceeds the OS Unix socket path limit.
/// - [`Error::Folder`] if the parent directory is missing, unreadable, or not a
///   directory.
/// - [`Error::FolderOpen`] if group or world bits are set on the parent
///   directory.
/// - [`Error::Bind`] if binding fails.
/// - [`Error::Permissions`] if setting mode `0600` fails (the socket file is
///   removed before returning).
pub(crate) fn bind(path: &Path) -> Result<UnixListener, Error> {
    SocketPathTooLong::check(path)
        .map_err(|SocketPathTooLong { path, max }| Error::PathTooLong { path, max })?;
    check_parent_dir(path)?;
    let listener = UnixListener::bind(path).map_err(|source| Error::Bind {
        path: path.to_owned(),
        source,
    })?;
    if let Err(source) = fs::set_permissions(path, Permissions::from_mode(OWNER_ONLY)) {
        drop(listener);
        remove(path);
        return Err(Error::Permissions {
            path: path.to_owned(),
            source,
        });
    }
    Ok(listener)
}

/// Verifies that the socket's parent directory exists and disallows non-owner
/// access.
fn check_parent_dir(socket: &Path) -> Result<(), Error> {
    let folder = match socket.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        // A bare file name resolves relative to the current working directory.
        Some(_) | None => Path::new("."),
    };
    let failed = |source| Error::Folder {
        path: folder.to_owned(),
        source,
    };
    let metadata = fs::metadata(folder).map_err(failed)?;
    if !metadata.is_dir() {
        return Err(failed(io::Error::from(io::ErrorKind::NotADirectory)));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & NOT_OWNER != 0 {
        return Err(Error::FolderOpen {
            path: PathBuf::from(folder),
            mode,
        });
    }
    Ok(())
}

/// Removes the socket file at `path` if it still exists.
pub(crate) fn remove(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(?path, %error, "the API's socket file could not be removed");
        }
    }
}
