//! Wire types for `/v1/callback` cross-machine OAuth token sync through
//! `callback.net`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::account::Redacted;
use crate::open::open_enum;
use crate::text::{Secret, Text};
use crate::time::Timestamp;

/// OpenID user profile reported by the `callback.net` user-info endpoint.
///
/// `Debug` redacts `email`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackUser {
    /// Subject ID (`sub`), when reported.
    pub id: Option<Text>,
    /// User email address, when reported. Redacted in `Debug`.
    pub email: Option<Text>,
    /// Display name, when reported.
    pub name: Option<Text>,
}

impl fmt::Debug for CallbackUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackUser")
            .field("id", &self.id)
            .field("email", &self.email.as_ref().map(|_| Redacted))
            .field("name", &self.name)
            .finish()
    }
}

/// Summary of `callback.net` token sync included in `GET /v1/server` and
/// `GET /v1/callback`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackSyncSummary {
    /// Whether this server currently holds a `callback.net` session token.
    pub signed_in: bool,
    /// Timestamp of the last completed reconciliation pass, if any.
    pub last_sync_at: Option<Timestamp>,
    /// Safe error summary from the last failed reconciliation pass, if any.
    pub last_error: Option<Text>,
    /// Active (non-tombstone) synced credential rows seen in the remote store.
    pub rows: u32,
    /// Tombstone rows seen in the remote store.
    pub tombstones: u32,
    /// Active rows carrying the empty-refresh needs-sign-in marker.
    pub sign_in_needed: u32,
    /// Local account removals queued to write tombstones on `callback.net`.
    pub pending_removals: u32,
}

/// Response body of `GET /v1/callback`: current `callback.net` sign-in and
/// sync status.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackStatus {
    /// Whether a valid `callback.net` session is active.
    pub signed_in: bool,
    /// Whether a local session exists but was rejected as expired.
    pub expired: bool,
    /// Signed-in user profile when reachable and valid.
    pub user: Option<CallbackUser>,
    /// Safe error summary if checking the session failed.
    pub error: Option<Text>,
    /// Last reconciliation summary.
    pub sync: CallbackSyncSummary,
}

/// Request body of `POST /v1/callback/login`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackLoginRequest {
    /// Start a fresh poll-token sign-in even if an active session already exists.
    #[serde(default)]
    pub force: bool,
}

open_enum! {
    /// Lifecycle state of a server-owned `callback.net` poll-token sign-in.
    pub enum CallbackLoginState {
        /// Waiting for browser approval.
        Waiting = "waiting",
        /// Approved, session token persisted, and sync started.
        Succeeded = "succeeded",
        /// Failed before approval or token exchange completed.
        Failed = "failed",
        /// Cancelled by the caller or by server shutdown.
        Cancelled = "cancelled",
        /// Server was already signed in and `force` was `false`.
        AlreadySignedIn = "already_signed_in",
    }
    /// An unrecognized login state sent by a newer server.
    Unknown
}

/// Response body of `POST /v1/callback/login` and `GET /v1/callback/login/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackLogin {
    /// Server-assigned sign-in ID (`0` when `state` is `already_signed_in`).
    pub id: u64,
    /// Current state of the poll-token sign-in.
    pub state: CallbackLoginState,
    /// Browser approval URL while `waiting`. Redacted in `Debug` because it
    /// carries the poll token.
    pub url: Option<Secret>,
    /// When the poll token expires while `waiting`.
    pub expires_at: Option<Timestamp>,
    /// Signed-in user profile when `succeeded` or `already_signed_in`.
    pub user: Option<CallbackUser>,
    /// Safe error summary when `failed`.
    pub error: Option<Text>,
}

/// Response body of `POST /v1/callback/sync`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackSyncReply {
    /// Whether the server was signed in to `callback.net`.
    pub signed_in: bool,
    /// Local accounts updated with newer remote tokens.
    pub adopted: u32,
    /// Remote rows updated with newer minted local tokens.
    pub pushed: u32,
    /// Remote rows newly created from minted local accounts.
    pub created: u32,
    /// Local accounts newly added from unmatched remote rows.
    pub added: u32,
    /// Local accounts evicted because of remote tombstones.
    pub evicted: u32,
    /// Remote tombstones older than 7 days deleted.
    pub expired: u32,
    /// Remote rows cleared (`refreshToken: ""`) after local token rejection.
    pub emptied: u32,
    /// Active rows tracked in the remote store after reconciliation.
    pub rows: u32,
    /// Timestamp of this completed pass, if signed in.
    pub last_sync_at: Option<Timestamp>,
    /// Safe error summary, if any.
    pub last_error: Option<Text>,
}

/// Response body of `POST /v1/callback/logout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallbackLogoutReply {
    /// Whether this server had a local `callback.net` session before logout.
    pub was_signed_in: bool,
    /// Whether best-effort upstream token revocation succeeded.
    pub revoked: bool,
}
