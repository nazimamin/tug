//! Persisted usage totals, token and prompt-cache breakdowns, and estimated
//! API-equivalent USD cost (`GET /v1/usage`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::account::Redacted;
use crate::open::open_enum;
use crate::text::Text;

open_enum! {
    /// Grouping dimension for `GET /v1/usage` rows.
    pub enum UsageGroupBy {
        /// Group by client session ID.
        Session = "session",
        /// Group by serving account ID.
        Account = "account",
        /// Group by normalized model ID.
        Model = "model",
        /// Group by client label (for example `claude-code`).
        Client = "client",
    }
    /// An unrecognized grouping dimension sent by a newer server.
    Unknown
}

open_enum! {
    /// Aggregation time window for `GET /v1/usage`.
    pub enum UsageWindow {
        /// Rolling last five hours.
        FiveHour = "5h",
        /// Rolling last seven days.
        SevenDay = "7d",
        /// Rolling last thirty days.
        ThirtyDay = "30d",
        /// All retained persisted history.
        All = "all",
    }
    /// An unrecognized aggregation window sent by a newer server.
    Unknown
}

/// Aggregate request, token, prompt-cache, and estimated API-equivalent cost
/// totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageTotals {
    /// Number of recorded requests.
    pub requests: u64,
    /// Combined token total (`input + output + cache_read + cache_creation`).
    pub tokens: u64,
    /// Non-cached input tokens.
    pub input: u64,
    /// Generated output tokens.
    pub output: u64,
    /// Prompt-cache read tokens.
    pub cache_read: u64,
    /// Prompt-cache creation tokens.
    pub cache_creation: u64,
    /// Estimated API-equivalent cost in microdollars (`1e-6` USD) across
    /// priced requests.
    pub cost_micro: u64,
    /// Number of requests whose model had no entry in the pricing table.
    pub unpriced_requests: u64,
}

/// Persisted usage totals for one model inside a session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ModelUsage {
    /// Normalized model identifier.
    pub model: Text,
    /// Aggregate totals for this model.
    pub totals: UsageTotals,
}

/// One grouped row returned by `GET /v1/usage`.
///
/// `Debug` redacts `label` because account-grouped rows carry the account name,
/// which is often an email address.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageRow {
    /// Group key (session ID, numeric account ID string, model label, or
    /// client label).
    pub key: Text,
    /// Resolved account display name when `key` is an account ID still in the
    /// pool.
    pub label: Option<Text>,
    /// Aggregate totals for this group.
    pub totals: UsageTotals,
}

impl fmt::Debug for UsageRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageRow")
            .field("key", &self.key)
            .field("label", &self.label.as_ref().map(|_| Redacted))
            .field("totals", &self.totals)
            .finish()
    }
}

/// Response body of `GET /v1/usage`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageSummary {
    /// Grouping dimension applied to `rows`.
    pub group_by: UsageGroupBy,
    /// Time window aggregated.
    pub window: UsageWindow,
    /// Unpaged overall totals across the entire window.
    pub totals: UsageTotals,
    /// Grouped rows sorted by total tokens descending, then requests
    /// descending, then key ascending.
    pub rows: Vec<UsageRow>,
    /// Opaque pagination cursor to pass as `?cursor=<n>` for the next page,
    /// when more rows exist.
    pub next_cursor: Option<u64>,
}
