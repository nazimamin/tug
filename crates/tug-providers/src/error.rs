//! The one error type of the crate.

use std::fmt;

use crate::request::RoutedKey;

/// What a function of this crate refused. A message names the kind of input
/// that was wrong and never holds the input itself, so no token, key, email
/// address or message text can reach a log through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Error {
    /// A request target that is not a path starting with `/`, such as an
    /// absolute URL or `*`.
    NotAPath,
    /// A request path with a `.` or `..` segment once decoded.
    DotSegment,
    /// A token or code that is empty or holds a character a header cannot
    /// carry.
    InvalidToken,
    /// An account or organization ID that is not 1 to 128 letters, digits,
    /// dots, underscores or hyphens.
    InvalidId,
    /// A request body that names a routed key twice. Because upstream parser
    /// precedence is ambiguous, the body cannot be routed safely.
    RepeatedKey(RoutedKey),
    /// A document that should be JSON, such as Claude Code's stored login,
    /// and is not.
    NotJson,
    /// Claude Code's stored login has an expiry that is neither a number
    /// nor a string of digits alone, such as a word or a negative number.
    InvalidExpiry,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotAPath => f.write_str("the request target is not a path that starts with /"),
            Error::DotSegment => f.write_str("the request path holds a dot segment"),
            Error::InvalidToken => {
                f.write_str("a token must be visible ASCII characters with no space")
            }
            Error::InvalidId => f.write_str(
                "an account or organization ID must be 1 to 128 letters, digits, dots, \
                 underscores or hyphens",
            ),
            Error::RepeatedKey(key) => write!(f, "the request body names `{key}` more than once"),
            Error::NotJson => f.write_str("the document is not JSON"),
            Error::InvalidExpiry => f.write_str(
                "the stored login's expiry must be a number of milliseconds or seconds, or a \
                 string of digits",
            ),
        }
    }
}

impl std::error::Error for Error {}
