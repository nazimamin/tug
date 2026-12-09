//! Session move advice, decline cooldowns, and Claude Code Stop-hook payloads
//! (`GET /v1/sessions/{id}/advice`, `POST /v1/sessions/{id}/advice/decline`,
//! `POST /v1/sessions/{id}/advice/stop-hook`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::account::{AccountRef, Redacted};
use crate::open::open_enum;
use crate::text::Text;
use crate::time::Timestamp;

/// Active `pool.session_advice` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionAdviceSettings {
    /// Whether session move advice is enabled.
    pub enabled: bool,
    /// Maximum context size (in tokens) eligible for move advice.
    pub max_context_tokens: u64,
    /// Cooldown duration in minutes after a pin or decline.
    pub cooldown_minutes: u32,
    /// When `true`, the Claude Code Stop hook blocks once on `out_of_band`.
    pub ask: bool,
}

open_enum! {
    /// How a session is currently bound to its account.
    pub enum AdviceVia {
        /// Explicitly pinned by a session rule (`tug pin`).
        Manual = "manual",
        /// Placed by session affinity or recent routing.
        Affinity = "affinity",
    }
    /// An unrecognized association mode sent by a newer server.
    Unknown
}

open_enum! {
    /// Reason explaining the session move-advice outcome, evaluated in
    /// precedence order.
    pub enum AdviceReason {
        /// `pool.session_advice.enabled` is false.
        Disabled = "disabled",
        /// No active manual pin or live conversation is known for this session.
        UnknownSession = "unknown_session",
        /// The session's manually pinned account cannot serve requests.
        PinnedUnavailable = "pinned_unavailable",
        /// `pool.expiry_routing.enabled` is false.
        ExpiryRoutingOff = "expiry_routing_off",
        /// The session is inside its post-pin or post-decline cooldown window.
        Cooldown = "cooldown",
        /// Last observed context size exceeds `max_context_tokens`.
        ContextOverCeiling = "context_over_ceiling",
        /// Current affinity account is unavailable and the router will rotate it.
        CurrentUnavailable = "current_unavailable",
        /// The router will move the session automatically on its next request.
        RouterMoves = "router_moves",
        /// Current account is already inside the top expiry-pressure band.
        InBand = "in_band",
        /// Current account is outside the top expiry-pressure band and a
        /// destination is ready.
        OutOfBand = "out_of_band",
        /// Current account is outside the top band, but no destination can take it.
        NoDestination = "no_destination",
    }
    /// An unrecognized advice reason sent by a newer server.
    Unknown
}

/// Recommended destination account for moving a session.
///
/// `Debug` redacts the destination account name through [`AccountRef`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdviceRecommendation {
    /// Recommended destination account.
    pub to: AccountRef,
    /// Estimated context tokens that will be re-read on the destination, if known.
    pub reread: Option<u64>,
}

/// Response body of `GET /v1/sessions/{id}/advice`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionAdvice {
    /// Account currently associated with the session, if known.
    pub account: Option<AccountRef>,
    /// Whether the session is attached by manual pin or routing affinity.
    pub via: Option<AdviceVia>,
    /// Last observed context size in tokens, if known.
    pub context: Option<u64>,
    /// Whether `pool.session_advice.enabled` is on.
    pub enabled: bool,
    /// Whether `pool.session_advice.ask` is on.
    pub ask: bool,
    /// Suggested move target, or `None` if no move is advised.
    pub recommendation: Option<AdviceRecommendation>,
    /// Reason explaining the decision.
    pub reason: AdviceReason,
    /// ID of the last event reflected in this advice snapshot.
    pub last_event: Text,
}

/// Response body of `POST /v1/sessions/{id}/advice/decline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdviceDeclineReply {
    /// Whether a cooldown was recorded (`false` when `pool.session_advice.enabled` is off).
    pub recorded: bool,
    /// When the decline cooldown expires, if recorded.
    pub cooldown_until: Option<Timestamp>,
}

/// Action returned by `POST /v1/sessions/{id}/advice/stop-hook` for
/// `tug hook stop` to emit on stdout.
///
/// `Debug` redacts account names.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopHookAction {
    /// Emit nothing on stdout.
    None,
    /// Emit a non-blocking `systemMessage` warning that the pinned account
    /// cannot serve.
    PinnedUnavailable {
        /// Name of the unavailable pinned account.
        account: Text,
        /// Recommended replacement account name, if any.
        to: Option<Text>,
    },
    /// Emit either a blocking `decision: "block"` prompt (`block == true`) or
    /// a non-blocking `systemMessage` (`block == false`) suggesting a move.
    OutOfBand {
        /// Current account name.
        account: Text,
        /// Recommended destination account name.
        to: Text,
        /// Estimated context tokens that will be re-read, if known.
        reread: Option<u64>,
        /// `true` when `pool.session_advice.ask` is enabled.
        block: bool,
    },
    /// An unrecognized stop-hook action sent by a newer server.
    #[serde(other, rename = "unknown")]
    Unknown,
}

impl fmt::Debug for StopHookAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StopHookAction::None => f.write_str("None"),
            StopHookAction::PinnedUnavailable { to, .. } => f
                .debug_struct("PinnedUnavailable")
                .field("account", &Redacted)
                .field("to", &to.as_ref().map(|_| Redacted))
                .finish(),
            StopHookAction::OutOfBand { reread, block, .. } => f
                .debug_struct("OutOfBand")
                .field("account", &Redacted)
                .field("to", &Redacted)
                .field("reread", reread)
                .field("block", block)
                .finish(),
            StopHookAction::Unknown => f.write_str("Unknown"),
        }
    }
}
