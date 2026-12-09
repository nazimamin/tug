//! Errors become a [`Cause`] where they arise, so nothing above the
//! connector reads an I/O error, a hyper error or a TLS error.
//!
//! The two deadlines and the dial's limit are named where they fire
//! (`HeadersTimeout`, `BodyTimeout`, `ConnectTimeout`), and a name that does
//! not resolve is `NameNotFound` in `dial.rs`. What is left is mapped here.

use std::error::Error as StdError;
use std::io;

use tug_providers::Cause;

/// The cause an I/O error stands for, by its kind. A TLS failure reaches
/// here as `InvalidData` and is `Other`.
pub(crate) fn of_io(error: &io::Error) -> Cause {
    Cause::from(error.kind())
}

/// Maps a hyper error to a transport [`Cause`].
///
/// An underlying [`io::Error`] takes precedence and is mapped by its error
/// kind. Otherwise, an incomplete message, closed connection, or canceled
/// request maps to [`Cause::ConnectionReset`], and protocol parse errors map
/// to [`Cause::Other`].
pub(crate) fn of_hyper(error: &hyper::Error) -> Cause {
    if let Some(io) = io_under(error) {
        return of_io(io);
    }
    if error.is_incomplete_message() || error.is_closed() || error.is_canceled() {
        return Cause::ConnectionReset;
    }
    Cause::Other
}

/// The first I/O error in `error`'s chain of sources, itself included.
fn io_under<'e>(error: &'e (dyn StdError + 'static)) -> Option<&'e io::Error> {
    let mut at = Some(error);
    while let Some(error) = at {
        if let Some(io) = error.downcast_ref::<io::Error>() {
            return Some(io);
        }
        at = error.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use tokio_rustls::rustls;

    use super::*;

    /// An error that wraps another, as hyper wraps the I/O error it met.
    #[derive(Debug)]
    struct Wraps(io::Error);

    impl fmt::Display for Wraps {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("wrapped")
        }
    }

    impl StdError for Wraps {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn the_io_error_under_a_wrapper_decides_the_cause() {
        let reset = Wraps(io::Error::from(io::ErrorKind::ConnectionReset));
        assert_eq!(
            io_under(&reset).map(io::Error::kind),
            Some(io::ErrorKind::ConnectionReset)
        );
        let eof = io::Error::new(io::ErrorKind::UnexpectedEof, "cut inside a chunk");
        assert_eq!(of_io(&eof), Cause::ConnectionReset);
        assert!(io_under(&fmt::Error).is_none());
    }

    #[test]
    fn a_certificate_the_roots_do_not_know_is_other() {
        // tokio-rustls hands a refused certificate back as `InvalidData`.
        let refused = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert_eq!(of_io(&refused), Cause::Other);
        assert!(!of_io(&refused).is_transient());
    }
}
