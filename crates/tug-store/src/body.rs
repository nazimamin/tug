//! Versioned JSON payloads stored opaquely by the store.

use std::fmt;

use serde_json::Value;

/// Opaque versioned JSON payload owned by the caller.
///
/// The store writes and reloads the payload verbatim without inspecting its
/// contents. [`fmt::Debug`] prints only the version number because a
/// credential body may contain user metadata such as an email address.
#[derive(Clone, PartialEq, Eq)]
pub struct Body {
    version: u32,
    value: Value,
}

impl Body {
    /// Creates a new versioned JSON payload.
    #[must_use]
    pub fn new(version: u32, value: Value) -> Body {
        Body { version, value }
    }

    /// Returns the caller-defined schema version of this payload.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Returns the underlying JSON value.
    #[must_use]
    pub fn value(&self) -> &Value {
        &self.value
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}
