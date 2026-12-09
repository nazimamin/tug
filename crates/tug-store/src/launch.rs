//! Persisted launch records and hashed launch tokens.

use std::fmt;

use sha2::{Digest, Sha256};
pub use tug_domain::LaunchId;
use tug_domain::Time;

use crate::body::Body;

/// SHA-256 digest of a launch bearer token.
///
/// Constructing a `TokenHash` always hashes the raw token so plaintext launch
/// tokens are never stored in `state.db`. [`fmt::Debug`] prints `[redacted]`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenHash([u8; 32]);

impl TokenHash {
    /// Computes the SHA-256 digest of `token`.
    #[must_use]
    pub fn of(token: &str) -> TokenHash {
        TokenHash(Sha256::digest(token.as_bytes()).into())
    }

    /// Returns the raw 32-byte digest stored in `state.db` and used to look up
    /// restored launches.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<TokenHash> {
        bytes.try_into().ok().map(TokenHash)
    }
}

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHash([redacted])")
    }
}

/// Active launch record persisted in `state.db`.
///
/// Carries the launch ID, the SHA-256 digest of its bearer token, its start
/// timestamp, and the caller-owned metadata [`Body`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    id: LaunchId,
    token: TokenHash,
    started_at: Time,
    body: Body,
}

impl Launch {
    /// Creates a new launch record.
    #[must_use]
    pub fn new(id: LaunchId, token: TokenHash, started_at: Time, body: Body) -> Launch {
        Launch {
            id,
            token,
            started_at,
            body,
        }
    }

    /// Returns the launch ID.
    #[must_use]
    pub fn id(&self) -> LaunchId {
        self.id
    }

    /// Returns the SHA-256 hash of the launch token.
    #[must_use]
    pub fn token(&self) -> TokenHash {
        self.token
    }

    /// Returns when the launch started.
    #[must_use]
    pub fn started_at(&self) -> Time {
        self.started_at
    }

    /// Returns the opaque caller metadata stored with this launch.
    #[must_use]
    pub fn body(&self) -> &Body {
        &self.body
    }
}
