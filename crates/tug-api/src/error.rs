//! Startup errors returned when a control API listener cannot bind.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use tug_protocol::SocketPathTooLong;

/// Failure starting a control API listener via [`crate::start`],
/// [`crate::start_with_reader`], or [`crate::start_tcp`].
///
/// Paths formatted in `Display` use `Debug` quoting so control characters are
/// escaped and cannot forge log lines or inject terminal escapes.
#[derive(Debug)]
pub enum Error {
    /// The socket's parent directory cannot be read or is not a directory.
    Folder {
        /// Parent directory path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The socket's parent directory allows group or world access.
    ///
    /// Refused before binding so other users cannot connect in the window
    /// between creating the socket and tightening its permissions to `0600`.
    FolderOpen {
        /// Parent directory path.
        path: PathBuf,
        /// Observed Unix permission bits.
        mode: u32,
    },
    /// The socket path exceeds the operating system's Unix socket length limit.
    ///
    /// Checked with [`SocketPathTooLong::check`].
    PathTooLong {
        /// Requested socket path.
        path: PathBuf,
        /// Maximum supported path length in bytes.
        max: usize,
    },
    /// Binding the Unix domain socket failed (for example, a file already
    /// exists at the path or permissions were denied).
    Bind {
        /// Requested socket path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Tightening the bound Unix socket to mode `0600` failed.
    ///
    /// The newly created socket file is removed before returning this error.
    Permissions {
        /// Bound socket path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The local CA certificate path is not valid UTF-8 and cannot be included
    /// in `GET /v1/server` JSON responses.
    CertificatePath {
        /// Certificate path that failed UTF-8 conversion.
        path: PathBuf,
    },
    /// Refused to bind the TCP control listener on a non-loopback address
    /// without authentication (`proxy.api_key` or `proxy.client_keys`).
    InsecureBind {
        /// Requested bind address.
        addr: SocketAddr,
    },
    /// Binding the TCP control listener failed.
    TcpBind {
        /// Requested bind address.
        addr: SocketAddr,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Folder { path, source } => {
                write!(f, "cannot use {path:?} as the socket's folder: {source}")
            }
            Error::FolderOpen { path, mode } => write!(
                f,
                "other users can open the socket's folder {path:?}, whose mode is {mode:03o}; \
                 `chmod 700` it"
            ),
            // A client that cannot connect to this path says the same.
            Error::PathTooLong { path, max } => write!(
                f,
                "{}",
                SocketPathTooLong {
                    path: path.clone(),
                    max: *max,
                }
            ),
            Error::Bind { path, source } => write!(f, "cannot listen on {path:?}: {source}"),
            Error::Permissions { path, source } => {
                write!(
                    f,
                    "cannot make {path:?} readable by its owner alone: {source}"
                )
            }
            Error::CertificatePath { path } => write!(
                f,
                "the authority's certificate path {path:?} is not UTF-8, which the API cannot send"
            ),
            Error::InsecureBind { addr } => write!(
                f,
                "refusing to bind TCP control listener on non-loopback address {addr} without \
                 proxy.api_key or proxy.client_keys"
            ),
            Error::TcpBind { addr, source } => {
                write!(f, "cannot listen on TCP control address {addr}: {source}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Folder { source, .. }
            | Error::Bind { source, .. }
            | Error::Permissions { source, .. }
            | Error::TcpBind { source, .. } => Some(source),
            Error::FolderOpen { .. }
            | Error::PathTooLong { .. }
            | Error::CertificatePath { .. }
            | Error::InsecureBind { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_can_cross_threads_and_reads_well_inside_another_message() {
        fn holds<T: std::error::Error + Send + Sync + 'static>() {}
        holds::<Error>();
        let path = PathBuf::from("/state/tug.sock");
        let errors = [
            Error::Folder {
                path: path.clone(),
                source: io::Error::from(io::ErrorKind::NotFound),
            },
            Error::FolderOpen {
                path: path.clone(),
                mode: 0o755,
            },
            Error::PathTooLong {
                path: path.clone(),
                max: 103,
            },
            Error::Bind {
                path: path.clone(),
                source: io::Error::from(io::ErrorKind::AddrInUse),
            },
            Error::Permissions {
                path: path.clone(),
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            },
            Error::CertificatePath { path },
        ];
        for error in errors {
            let message = error.to_string();
            assert!(message.starts_with(char::is_lowercase), "{message}");
            assert!(!message.ends_with('.'), "{message}");
            assert!(message.contains("\"/state/tug.sock\""), "{message}");
        }
    }

    #[test]
    fn a_path_with_a_control_character_is_printed_escaped() {
        let error = Error::PathTooLong {
            path: PathBuf::from("/state/\u{1b}[2Jtug.sock"),
            max: 103,
        };
        let message = error.to_string();
        assert!(!message.contains('\u{1b}'), "{message}");
        assert!(message.contains("\\u{1b}[2J"), "{message}");
    }
}
