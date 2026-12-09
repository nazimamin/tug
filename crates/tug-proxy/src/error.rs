//! Startup errors ([`Error`]) and internal request-cut signals.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use tug_providers::Cause;

/// Error returned when initializing the local certificate authority or binding
/// the proxy listener.
///
/// Messages identify the affected path or socket address and never include
/// private keys, certificate contents, or launch tokens.
#[derive(Debug)]
pub enum Error {
    /// Creating or writing the local CA directory or one of its files failed.
    ChainFile {
        /// Affected directory or file path.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Generating or validating a new local certificate chain failed.
    ChainNotMade {
        /// Underlying cryptographic or validation error.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Binding or listening on the configured proxy address failed.
    Listen {
        /// Socket address requested by the caller.
        address: SocketAddr,
        /// Underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ChainFile { path, source } => write!(
                f,
                "could not write the local certificate chain at {}: {source}",
                path.display()
            ),
            Error::ChainNotMade { source } => {
                write!(f, "could not make a local certificate chain: {source}")
            }
            Error::Listen { address, source } if source.kind() == io::ErrorKind::AddrInUse => {
                write!(
                    f,
                    "port {} is already in use, perhaps by another tug serve: {source}",
                    address.port()
                )
            }
            Error::Listen { address, source } => {
                write!(f, "could not listen on {address}: {source}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::ChainFile { source, .. } | Error::Listen { source, .. } => Some(source),
            Error::ChainNotMade { source } => Some(source.as_ref()),
        }
    }
}

/// Internal error that aborts a client request without a complete HTTP reply.
///
/// Returning `Cut` causes hyper to close an HTTP/1.1 connection or reset an
/// HTTP/2 stream (either before headers or mid-body) so the client retries on
/// a fresh connection. Variants carry only static classification metadata and
/// never external input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    /// Upstream failed before headers with a host-wide transient error so the
    /// client retries on a fresh connection.
    Transient,
    /// Upstream disconnected or timed out after response headers were already
    /// sent to the client.
    UpstreamDropped(Cause),
    /// Request body did not finish arriving within the body timeout.
    BodySlow,
    /// Client connection failed while transmitting the request body.
    BodyFailed,
}

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cut::Transient => f.write_str("the request was cut so that the client retries it"),
            Cut::UpstreamDropped(cause) => {
                write!(f, "the reply was cut after its head: {cause}")
            }
            Cut::BodySlow => f.write_str("the request's body did not arrive in time"),
            Cut::BodyFailed => f.write_str("the request's body broke off"),
        }
    }
}

impl std::error::Error for Cut {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_can_cross_threads_and_reads_inside_another_message() {
        fn shared<T: Send + Sync + 'static>() {}
        shared::<Error>();
        shared::<Cut>();
        let error = Error::ChainFile {
            path: PathBuf::from("/state/ca/host.key"),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        let message = error.to_string();
        assert!(message.starts_with("could not write"), "{message}");
        assert!(message.contains("/state/ca/host.key"), "{message}");
        assert!(!message.ends_with('.'), "{message}");
    }

    #[test]
    fn a_port_in_use_is_named() {
        let taken = Error::Listen {
            address: "127.0.0.1:3457".parse().unwrap(),
            source: io::Error::from(io::ErrorKind::AddrInUse),
        };
        assert!(taken.to_string().starts_with("port 3457 is already in use"));
        let denied = Error::Listen {
            address: "127.0.0.1:80".parse().unwrap(),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert!(
            denied
                .to_string()
                .starts_with("could not listen on 127.0.0.1:80"),
            "{denied}"
        );
    }

    #[test]
    fn a_cut_names_its_kind_and_nothing_from_outside() {
        for cut in [
            Cut::Transient,
            Cut::UpstreamDropped(Cause::BodyTimeout),
            Cut::BodySlow,
            Cut::BodyFailed,
        ] {
            let text = cut.to_string();
            assert!(text.starts_with("the "), "{text}");
            assert!(!text.ends_with('.'), "{text}");
        }
    }
}
