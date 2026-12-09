//! Parsing and range errors for protocol primitives.
//!
//! [`Error`] never repeats untrusted wire input in its formatted message.
//! [`SocketPathTooLong`](crate::SocketPathTooLong) is kept separate because it
//! checks a local filesystem path before any I/O occurs and includes that path
//! in its message.

use std::fmt;

/// Failure returned when parsing or constructing a [`Timestamp`](crate::Timestamp).
///
/// Error messages never echo the rejected input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Error {
    /// Input is not a valid RFC 3339 date-time with a date, time of day to the
    /// second, and UTC offset.
    NotATimestamp,
    /// Value falls outside the UTC year range `0000..=9999` representable in
    /// RFC 3339.
    TimestampOutOfRange,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotATimestamp => {
                f.write_str("not an RFC 3339 time such as \"2026-11-28T09:30:00Z\"")
            }
            Error::TimestampOutOfRange => {
                f.write_str("a time outside the years 0000 to 9999 in UTC")
            }
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_can_cross_threads_and_reads_well_inside_another_message() {
        fn holds<T: std::error::Error + Send + Sync + 'static>() {}
        holds::<Error>();
        for error in [Error::NotATimestamp, Error::TimestampOutOfRange] {
            let message = error.to_string();
            assert!(!message.ends_with('.'), "{message}");
            assert!(message.starts_with(char::is_lowercase), "{message}");
        }
    }
}
