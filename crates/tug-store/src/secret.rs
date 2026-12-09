//! Redacted wrapper for secret token strings.

use std::fmt;

/// Secret string wrapper for access tokens, refresh tokens, and API keys.
///
/// [`fmt::Debug`] always prints `[redacted]`, `Display` is intentionally not
/// implemented, and [`Secret::expose`] is the sole accessor for the raw value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Box<str>);

impl Secret {
    /// Returns the raw secret string for credential storage or outbound auth headers.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(text: String) -> Secret {
        Secret(text.into_boxed_str())
    }
}

impl From<&str> for Secret {
    fn from(text: &str) -> Secret {
        Secret(text.into())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}
