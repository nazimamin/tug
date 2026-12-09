//! Banked Claude usage-limit resets and Codex rate-limit reset credits
//! (`GET /v1/resets`, `POST /v1/resets/read`, `POST /v1/resets/redeem`).

use serde::{Deserialize, Serialize};

use crate::account::AccountRef;
use crate::common::Provider;
use crate::open::open_enum;
use crate::text::Text;
use crate::time::Timestamp;

open_enum! {
    /// Scope of a banked reset grant or Codex reset credit.
    pub enum ResetGrantKind {
        /// Clears the Fable-only weekly quota bucket.
        Fable = "fable",
        /// Clears the 5-hour session quota bucket.
        Session = "session",
        /// Clears the shared weekly or full quota bucket.
        Weekly = "weekly",
        /// Codex rate-limit reset credit.
        Codex = "codex",
    }
    /// An unrecognized grant kind sent by a newer server.
    Unknown
}

/// One banked reset grant or Codex reset credit returned by `GET /v1/resets`
/// and `POST /v1/resets/read`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetGrant {
    /// Upstream grant or credit ID (held in server memory only, never written
    /// to disk).
    pub id: Text,
    /// Grant scope (`fable`, `session`, `weekly`, or `codex`).
    pub kind: ResetGrantKind,
    /// Sanitized display label, if stated by upstream.
    pub label: Option<Text>,
    /// Remaining redemptions available on this grant.
    pub resets_left: u32,
    /// Original total redemptions granted, if stated.
    pub resets_total: Option<u32>,
    /// Upstream limit names cleared when this grant is redeemed.
    pub clears: Vec<Text>,
    /// Expiration timestamp, if stated.
    pub ends_at: Option<Timestamp>,
    /// Whether upstream designates this as the next grant to spend.
    pub next: bool,
    /// Hard blocker preventing manual redemption, if any.
    pub blocked: Option<Text>,
    /// Advisory warnings that do not block a manual claim.
    pub warnings: Vec<Text>,
}

/// Cached or freshly fetched reset details for one account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountResetDetails {
    /// Account provider (`anthropic` or `codex`).
    pub provider: Provider,
    /// Safe error summary from the latest read, if any. Cached `grants` may
    /// still be present.
    pub error: Option<Text>,
    /// Timestamp of the last successful upstream read.
    pub seen_at: Option<Timestamp>,
    /// `true` when the latest read failed and `grants` reflects an earlier read.
    pub stale: bool,
    /// Upstream `Retry-After` deadline, if any.
    pub retry_at: Option<Timestamp>,
    /// Ineligibility reason reported by upstream, if any.
    pub ineligible_reason: Option<Text>,
    /// Whether upstream reports the account as currently at a limit.
    pub at_limit: Option<bool>,
    /// Names of currently exhausted upstream limits.
    pub exhausted: Vec<Text>,
    /// Upstream reset cooldown deadline, if any.
    pub cooldown_until: Option<Timestamp>,
    /// Weekly reset timestamp reported alongside reset details.
    pub weekly_resets_at: Option<Timestamp>,
    /// Active fleet hold deadline, if any.
    pub fleet_hold_until: Option<Timestamp>,
    /// Available and historical grants or credits.
    pub grants: Vec<ResetGrant>,
}

/// Eligibility of one Codex account under automatic dry-pool reset redemption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AutoRedeemStanding {
    /// Whether automatic redemption may spend a credit on this account right now.
    pub armed: bool,
    /// Reason automatic redemption is currently skipped when `armed` is `false`.
    pub exempt_reason: Option<Text>,
    /// Value of spending a credit now as a fraction of a week (floored to 0.01).
    pub credit_value_weeks: Option<f64>,
    /// Days remaining until the natural weekly reset (floored to 0.1).
    pub days_to_reset: Option<f64>,
}

/// Strategy thresholds governing automatic Codex reset redemption.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CodexRedeemPolicy {
    /// Minimum days remaining until natural weekly reset (`0` disables this check).
    pub min_days_to_reset: f64,
    /// Maximum fraction of a single UTC-day reset cohort that may be redeemed
    /// (`1.0` disables this cap).
    pub max_share: f64,
    /// Maximum automatic Codex redemptions in any rolling 24-hour window
    /// (`0` disables this cap).
    pub max_per_day: u32,
}

/// Per-account reset state returned by `GET /v1/resets`.
///
/// `Debug` redacts the account name through [`AccountRef`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountResets {
    /// Account reference.
    pub account: AccountRef,
    /// Account provider.
    pub provider: Provider,
    /// Cached reset details, or `None` if unread during this server run.
    pub details: Option<AccountResetDetails>,
    /// Earliest instant the next manual read is allowed, or `None` if readable
    /// immediately.
    pub readable_at: Option<Timestamp>,
    /// Automatic redemption standing (present for Codex accounts when
    /// `pool.auto_redeem_resets` is enabled).
    pub standing: Option<AutoRedeemStanding>,
}

/// Read-only fleet reset snapshot returned by `GET /v1/resets` without making
/// upstream network calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetsSnapshot {
    /// Whether automatic dry-pool reset redemption is enabled.
    pub auto_redeem_resets: bool,
    /// Active Codex automatic redemption strategy policy.
    pub codex_policy: CodexRedeemPolicy,
    /// Automatic Codex redemptions completed in the rolling last 24 hours.
    pub codex_redeemed_last_24h: u32,
    /// Active Claude fleet hold deadline across memory and persisted state.
    pub claude_fleet_hold_until: Option<Timestamp>,
    /// Active Codex fleet hold deadline.
    pub codex_fleet_hold_until: Option<Timestamp>,
    /// Reset-eligible OAuth accounts in pool order.
    pub accounts: Vec<AccountResets>,
    /// ID of the last event reflected in this snapshot.
    pub last_event: Text,
}

/// Request body of `POST /v1/resets/read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetReadRequest {
    /// Account ID to query for live upstream reset grants or credits.
    pub account: u64,
}

/// Response body of `POST /v1/resets/read`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetReadReply {
    /// Account reference.
    pub account: AccountRef,
    /// Whether an upstream network read was performed (`false` when served from
    /// cache under the 2-minute floor or an upstream `Retry-After`).
    pub read: bool,
    /// Fresh or cached reset details for the account.
    pub details: Option<AccountResetDetails>,
    /// Earliest instant another live read is permitted, if currently rate-floored.
    pub readable_at: Option<Timestamp>,
}

/// Request body of `POST /v1/resets/redeem`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetRedeemRequest {
    /// Account ID to spend a grant or credit on.
    pub account: u64,
    /// Grant or credit ID obtained from `POST /v1/resets/read`.
    pub grant_id: String,
    /// Override an active fleet hold when `true`.
    #[serde(default)]
    pub force: bool,
}

/// Response body of `POST /v1/resets/redeem` on `200 OK`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetRedeemReply {
    /// Account reference.
    pub account: AccountRef,
    /// Account provider.
    pub provider: Provider,
    /// `true` when the reset succeeded (`reset`, `already_used`, or
    /// `already_redeemed`).
    pub redeemed: bool,
    /// Safe one-line summary for CLI output.
    pub message: Text,
    /// Raw upstream verdict string, if received.
    pub result: Option<Text>,
    /// Remaining resets reported by Anthropic, if stated.
    pub resets_left: Option<u32>,
    /// Upstream limit names cleared by Anthropic.
    pub cleared: Vec<Text>,
    /// Count of reset windows reported by Codex, if stated.
    pub windows_reset: Option<u32>,
}
