//! Interactive and credential-import OAuth sign-in flows (`POST /v1/logins`
//! and `/v1/logins/{id}`).
//!
//! Sign-in flows run inside the server: a caller starts a sign-in, displays
//! the authorization link, submits a pasted code if needed, and polls or
//! watches events for completion.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::account::{Account, NewCredential, NewIdentity, Redacted};
use crate::common::Provider;
use crate::open::open_enum;
use crate::text::{Secret, Text};
use crate::time::Timestamp;

/// Request body of `POST /v1/logins`.
///
/// Serializes `method` flattened alongside top-level fields (for example
/// `{"name":"work","method":"browser"}` or
/// `{"method":"credential","credential":{...}}`). `Debug` redacts `name` and
/// `routing`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewSignIn {
    /// Provider to sign in to. Defaults to `anthropic` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
    /// Explicit account name. When omitted, the account is named after its
    /// profile email address. Omitted from JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// OAuth flow or credential payload, flattened alongside `name`.
    #[serde(flatten)]
    pub method: SignInMethod,
    /// Optional per-account egress proxy URL (or clear word `none`, `off`, or
    /// `-`). Omitting leaves any existing account's routing unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Secret>,
}

impl fmt::Debug for NewSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewSignIn")
            .field("provider", &self.provider)
            .field("name", &self.name.as_ref().map(|_| Redacted))
            .field("method", &self.method)
            .field("routing", &self.routing)
            .finish()
    }
}

/// OAuth acquisition method for [`NewSignIn`], tagged by `method`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "method", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SignInMethod {
    /// Browser OAuth flow: the server binds a local callback listener, returns
    /// authorization links, and waits for a callback or pasted code.
    Browser,
    /// Paste-only OAuth flow (`--token` or remote session): binds no local
    /// callback listener and waits for a pasted code or redirect URL.
    Paste,
    /// Anthropic 1-year inference-only OAuth flow (`--long-lived`): paste-only,
    /// requires an explicit account name, and requests `user:inference` only.
    LongLived,
    /// Credential import using existing tokens (such as Claude Code's or
    /// Codex's local login). The server reads the profile (or uses the
    /// provided Codex identity) and refreshes expired tokens automatically.
    Credential {
        /// Imported OAuth tokens.
        credential: NewCredential,
        /// Optional identity and plan metadata decoded locally from a stored
        /// Codex login.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<Box<NewIdentity>>,
    },
}

/// Response body of `POST /v1/logins` (`201 Created`).
///
/// For browser and paste flows, authorization URLs are returned once here.
/// Each URL carries the OAuth state and PKCE challenge, so it is wrapped in
/// [`Secret`] and redacted in `Debug`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignInStarted {
    /// Initial sign-in status.
    pub sign_in: SignIn,
    /// Authorization URL usable from any device, ending on a code-paste page.
    pub url: Option<Secret>,
    /// Authorization URL for a local browser, redirecting to the server's
    /// local callback listener.
    pub browser_url: Option<Secret>,
}

/// Status of an in-progress or recently finished sign-in returned by
/// `GET /v1/logins/{id}` and `POST /v1/logins/{id}/code`.
///
/// State fields are flattened alongside `id` and `renewed` (for example
/// `{"id":7,"renewed":false,"state":"waiting","gives_up_at":"2026-11-28T09:32:00.000Z"}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SignIn {
    /// Server-assigned sign-in ID.
    pub id: u64,
    /// Whether a credential import refreshed the imported tokens (which signs
    /// out the source CLI login).
    pub renewed: bool,
    /// Current lifecycle state, flattened at the object root.
    #[serde(flatten)]
    pub state: SignInState,
}

/// Lifecycle state of a [`SignIn`], tagged by `state`.
///
/// Unrecognized `state` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SignInState {
    /// Waiting for the browser callback or a pasted authorization code.
    Waiting {
        /// Deadline when the sign-in times out automatically.
        gives_up_at: Timestamp,
    },
    /// Authorization code received and currently being exchanged or saved.
    Finishing {
        /// Current completion step.
        step: SignInStep,
    },
    /// Sign-in completed and the account was saved.
    SignedIn {
        /// Resulting account state. Boxed to keep the enum compact without
        /// changing JSON serialization.
        account: Box<Account>,
        /// Whether a new account was added or an existing account's tokens
        /// were replaced.
        outcome: SignInOutcome,
        /// Explanation when an explicitly named account was saved even though
        /// profile lookup failed.
        unidentified: Option<Text>,
    },
    /// Sign-in failed and nothing was saved.
    Failed {
        /// Machine-readable failure reason.
        reason: SignInFailure,
        /// Optional short failure context suitable for inline display:
        ///
        /// - `HTTP <status>` when the token endpoint refused the code.
        /// - Sanitized provider error and description when the provider
        ///   refused authorization.
        /// - Fixed connectivity summary when the token endpoint was unreachable.
        /// - Profile status/summary when account identification failed.
        detail: Option<Text>,
    },
    /// Sign-in was cancelled before completion.
    Cancelled,
    /// An unrecognized state sent by a newer server. Never emitted by a server.
    #[serde(other)]
    Unknown,
}

open_enum! {
    /// Active completion step while [`SignInState::Finishing`] is in progress.
    pub enum SignInStep {
        /// Exchanging the authorization code for OAuth tokens.
        Exchanging = "exchanging",
        /// Querying the provider profile to identify the account.
        Identifying = "identifying",
        /// Persisting the account and credentials to disk.
        Saving = "saving",
    }
    /// An unrecognized step sent by a newer server.
    Unknown
}

open_enum! {
    /// Whether a completed sign-in created a new account or updated an existing one.
    pub enum SignInOutcome {
        /// Added a new account to the pool.
        Added = "added",
        /// Replaced tokens on an existing matching account under its current name.
        Updated = "updated",
    }
    /// An unrecognized outcome sent by a newer server.
    Unknown
}

open_enum! {
    /// Machine-readable reason a sign-in failed.
    pub enum SignInFailure {
        /// No browser callback or pasted code arrived within two minutes.
        TimedOut = "timed_out",
        /// Provider redirected back with an authorization error.
        RefusedByProvider = "refused_by_provider",
        /// Token endpoint rejected the authorization code.
        CodeRefused = "code_refused",
        /// Token endpoint could not be reached or timed out.
        TokenEndpointUnreachable = "token_endpoint_unreachable",
        /// Token endpoint reply contained no usable access token.
        NoToken = "no_token",
        /// Provider profile endpoint rejected the new token.
        TokenRejected = "token_rejected",
        /// Account profile could not be read and no explicit account name was given.
        NotIdentified = "not_identified",
        /// Another account in the pool already uses the requested name.
        NameTaken = "name_taken",
        /// Account credentials could not be persisted to disk.
        NotSaved = "not_saved",
        /// Server shut down before sign-in finished.
        Stopped = "stopped",
        /// Imported login is older than the tokens already on file (whose
        /// access token expires later), so nothing was overwritten.
        OlderThanOnFile = "older_than_on_file",
        /// `--long-lived` sign-in received a short-lived token instead of the
        /// requested 1-year grant.
        ShortLivedGrant = "short_lived_grant",
    }
    /// An unrecognized failure reason sent by a newer server.
    Unknown
}

/// Request body of `POST /v1/logins/{id}/code` carrying the user's pasted
/// authorization code or callback URL.
///
/// Wrapped in [`Secret`] because the code completes the OAuth exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PastedCode {
    /// Raw text pasted from the provider's authorization page.
    pub text: Secret,
}
