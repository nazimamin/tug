//! Error type for control API client operations.

use std::fmt;
use std::io;

use tug_protocol::{Problem, SocketPathTooLong};

/// Error returned when a control API request fails.
///
/// Error messages are constructed by the client and never repeat raw response
/// bodies. Structured server refusals arrive as [`Error::Refused`] carrying a
/// sanitized [`Problem`] document.
#[derive(Debug)]
pub enum Error {
    /// No server is listening on the Unix socket or TCP address, or the
    /// connection attempt timed out.
    NotRunning,
    /// The server accepted the connection but closed it or did not return a
    /// complete response before the exchange deadline.
    NoAnswer,
    /// The server rejected the request with a structured RFC 9457 [`Problem`].
    Refused(Problem),
    /// The response violated the route contract (invalid HTTP/1.1, unexpected
    /// status or media type, invalid JSON for the route, or body exceeding the
    /// size cap).
    Protocol(String),
    /// The Unix socket path exceeds the platform byte limit, so no connection
    /// was attempted.
    SocketPathTooLong(SocketPathTooLong),
    /// Underlying transport I/O error (for example socket directory
    /// permissions or a dropped connection mid-response).
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotRunning => f.write_str("the server is not running"),
            Error::NoAnswer => f.write_str("the server took the request and did not answer"),
            Error::Refused(problem) => {
                write!(f, "the server refused the request: {}", problem.title)?;
                match &problem.detail {
                    Some(detail) => write!(f, " ({detail})"),
                    None => Ok(()),
                }
            }
            Error::Protocol(what) => f.write_str(what),
            Error::SocketPathTooLong(too_long) => write!(f, "{too_long}"),
            Error::Io(error) => write!(f, "cannot reach the server's socket: {error}"),
        }
    }
}

/// The system's own error is part of the message for [`Error::Io`], so it
/// is not given again as the source.
impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use tug_protocol::{ErrorCode, Text};

    use super::*;

    #[test]
    fn the_error_can_cross_threads_and_reads_well_inside_another_message() {
        fn holds<T: std::error::Error + Send + Sync + 'static>() {}
        holds::<Error>();
        let errors = [
            Error::NotRunning,
            Error::NoAnswer,
            Error::Refused(Problem::new(
                ErrorCode::UnknownLaunch,
                Some(Text::new("launch 7")),
            )),
            Error::Protocol("the reply is over 16 MiB".to_owned()),
            Error::SocketPathTooLong(tug_protocol::SocketPathTooLong {
                path: "/state/tug.sock".into(),
                max: 103,
            }),
            Error::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
        ];
        for error in errors {
            let message = error.to_string();
            assert!(message.starts_with(char::is_lowercase), "{message}");
            assert!(!message.ends_with('.'), "{message}");
        }
        let refused = Error::Refused(Problem::new(
            ErrorCode::UnknownLaunch,
            Some(Text::new("launch 7")),
        ));
        assert_eq!(
            refused.to_string(),
            "the server refused the request: no launch has this ID (launch 7)"
        );
    }
}
