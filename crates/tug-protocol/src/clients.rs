//! Per-client-key usage, custom header usage dimensions, and weekly USD
//! spending limits (`GET /v1/clients`).

use serde::{Deserialize, Serialize};

use crate::text::Text;
use crate::time::Timestamp;

/// Weekly USD spending status for one client key configured with a spending cap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientLimitStatus {
    /// Configured client key name.
    pub name: Text,
    /// Configured weekly spending cap in USD.
    pub weekly_usd: f64,
    /// Amount spent so far in the current Monday-UTC week, in USD.
    pub spent_usd: f64,
    /// Remaining spend in USD, clamped at `0.0`.
    pub remaining_usd: f64,
    /// Next Monday `00:00:00.000Z` weekly reset timestamp.
    pub resets_at: Timestamp,
}

/// Request, connection, and token counts for one client key or dimension value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientUsageCounters {
    /// Completed or initiated proxy requests.
    pub requests: u64,
    /// Established WebSocket connections (`101`, tracked on client keys only).
    pub connections: u64,
    /// Non-cached input tokens reported by upstream.
    pub input_tokens: u64,
    /// Output tokens reported by upstream.
    pub output_tokens: u64,
}

/// Sliding 5-hour and 24-hour usage counters for one client or dimension row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientUsageWindows {
    /// Usage across the last 5 hours (plus at most one partial 15-minute slot).
    pub five_hour: ClientUsageCounters,
    /// Usage across the last 24 hours (plus at most one partial 15-minute slot).
    pub twenty_four_hour: ClientUsageCounters,
}

/// Lifetime and windowed usage counters for one client key or dimension value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientUsageRow {
    /// Client key name or sanitized dimension value (`"(other)"` after the
    /// cardinality cap).
    pub name: Text,
    /// Lifetime counters since persistence began.
    pub total: ClientUsageCounters,
    /// Timestamp of the most recent activity, if any.
    pub last_used: Option<Timestamp>,
    /// Sliding 5-hour and 24-hour counters, or `None` when idle across both
    /// windows.
    pub windows: Option<ClientUsageWindows>,
}

/// Usage breakdown table for one configured custom header dimension.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageDimensionTable {
    /// Configured dimension name.
    pub name: Text,
    /// Rows sorted by total tokens descending, then requests descending, then
    /// name ascending.
    pub rows: Vec<ClientUsageRow>,
}

/// Response body of `GET /v1/clients`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClientsUsage {
    /// Per-client-key usage rows.
    pub clients: Vec<ClientUsageRow>,
    /// Per-dimension usage tables.
    pub dimensions: Vec<UsageDimensionTable>,
    /// Weekly USD spending status for each client key with a weekly cap.
    pub limits: Vec<ClientLimitStatus>,
    /// ID of the last event reflected in this snapshot.
    pub last_event: Text,
}
