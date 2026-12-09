//! Per-account and weighted pool-wide quota summaries (`GET /v1/quota`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::{
    AccountCredit, AccountRef, AccountState, ApiQuota, AuthKind, BackendQuota, CodexBucket,
    ResetCredits, Spend, SubscriptionLost,
};
use crate::common::Provider;
use crate::open::open_enum;
use crate::probe::{FleetForecast, FleetTimeline, OutsideSpend, WindowForecast};
use crate::text::Text;
use crate::time::Timestamp;

fn default_provider() -> Provider {
    Provider::Anthropic
}

/// Response body of `GET /v1/quota`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QuotaSummary {
    /// Per-account quota snapshots in pool order.
    pub accounts: Vec<AccountQuota>,
    /// Weighted pool totals computed across accounts with known plan weights.
    pub pool: PoolQuota,
    /// Accounts whose plan tier has no known weight and are excluded from pool
    /// totals.
    pub unknown_tiers: Vec<UnknownTier>,
    /// Fleet-wide outage forecast from stored quota history, when available.
    #[serde(default)]
    pub fleet_forecast: Option<FleetForecast>,
    /// Week-ahead fleet simulation timeline (1.0x and 1.25x load), when
    /// available.
    #[serde(default)]
    pub fleet_timeline: Option<FleetTimeline>,
    /// ID of the last event reflected in this summary.
    pub last_event: Text,
}

/// Quota snapshot for a single account in [`QuotaSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountQuota {
    /// Account reference (redacts name in `Debug`).
    pub account: AccountRef,
    /// Whether the account is disabled by the operator.
    pub disabled: bool,
    /// Health state (`ok`, `resting`, or `error`).
    pub state: AccountState,
    /// Subscription plan tier and relative capacity weight.
    pub tier: Tier,
    /// Whether the plan meters a 5-hour window (`false` once confirmed absent,
    /// `None` before observed).
    pub five_hour_window: Option<bool>,
    /// Whether the plan meters a weekly window (`false` once confirmed absent,
    /// `None` before observed).
    pub weekly_window: Option<bool>,
    /// Standard 5-hour and weekly quota buckets.
    pub buckets: Buckets,
    /// Upstream provider (defaults to `anthropic` when reading replies from
    /// servers before revision 7).
    #[serde(default = "default_provider")]
    pub provider: Provider,
    /// Authentication mode (`oauth` or `api_key`).
    #[serde(default)]
    pub auth_kind: AuthKind,
    /// Codex subscription tier (`plus`, `pro`, `team`, etc.), when known.
    #[serde(default)]
    pub codex_plan_type: Option<Text>,
    /// Named Codex model-family weekly buckets, when observed.
    #[serde(default)]
    pub codex_buckets: Vec<CodexBucket>,
    /// Paid extra-usage spend readout from Anthropic's usage probe, if present.
    #[serde(default)]
    pub spend: Option<Spend>,
    /// Banked usage-limit reset counts (never carries grant IDs).
    #[serde(default)]
    pub reset_credits: Option<ResetCredits>,
    /// Active plan-lapse notice if a profile recheck no longer showed a paid
    /// subscription plan.
    #[serde(default)]
    pub subscription_lost: Option<SubscriptionLost>,
    /// Outside-proxy weekly spend floors keyed by canonical bucket name.
    #[serde(default)]
    pub outside_spend: BTreeMap<String, OutsideSpend>,
    /// Per-window smoothed burn-rate forecasts keyed by canonical weekly bucket.
    #[serde(default)]
    pub forecast: BTreeMap<String, WindowForecast>,
    /// Per-minute token and request rate-limit state for API-key accounts.
    #[serde(default)]
    pub api: Option<ApiQuota>,
    /// Custom upstream base URL (`accounts.<name>.upstream`), if configured.
    #[serde(default)]
    pub upstream: Option<Text>,
    /// Whether `upstream` targets a local or loopback address.
    #[serde(default)]
    pub is_local_upstream: bool,
    /// Prepaid API credit snapshot (`accounts.<name>.credit`), when configured
    /// on a direct Anthropic API-key account.
    #[serde(default)]
    pub credit: Option<AccountCredit>,
    /// Latest probed third-party backend quota or balance snapshot, if any.
    #[serde(default)]
    pub backend_quota: Option<BackendQuota>,
}

/// Subscription plan tier metadata and its relative capacity weight.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Tier {
    /// Rate-limit tier string reported by the provider.
    pub rate_limit_tier: Option<Text>,
    /// Team seat tier string reported by the provider.
    pub seat_tier: Option<Text>,
    /// Capacity multiplier relative to the base plan (`1`, `5`, or `20`), or
    /// `None` if the tier is unrecognized.
    pub weight: Option<u32>,
}

/// Standard quota buckets for one account. Each field is `None` until observed.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Buckets {
    /// Shared 5-hour session bucket.
    pub five_hour: Option<Bucket>,
    /// Shared 7-day weekly bucket.
    pub weekly: Option<Bucket>,
    /// Sonnet-specific weekly bucket.
    pub sonnet: Option<Bucket>,
    /// Fable-specific weekly bucket.
    pub fable: Option<Bucket>,
}

/// Single quota bucket reading for an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Bucket {
    /// Share of the bucket used (`0.0..=1.0+`).
    pub used: f64,
    /// Share remaining (`max(0.0, 1.0 - used)`).
    pub remaining: f64,
    /// When the bucket resets, if known.
    pub resets_at: Option<Timestamp>,
    /// When this reading was observed, if known.
    pub seen_at: Option<Timestamp>,
    /// Whether this reading came from the bucket itself or fell back to the
    /// shared weekly bucket.
    pub source: BucketSource,
}

open_enum! {
    /// Origin of a [`Bucket`] utilization reading.
    pub enum BucketSource {
        /// Direct reading from the bucket itself.
        Own = "own",
        /// Inherited from the shared weekly bucket because the family bucket
        /// has no independent reading yet.
        Weekly = "weekly",
    }
    /// An unrecognized bucket source sent by a newer server.
    Unknown
}

/// Weighted pool-wide quota totals across standard buckets.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolQuota {
    /// Shared 5-hour session bucket across the pool.
    pub five_hour: Option<PoolBucket>,
    /// Shared weekly bucket across the pool.
    pub weekly: Option<PoolBucket>,
    /// Sonnet weekly bucket across the pool.
    pub sonnet: Option<PoolBucket>,
    /// Fable weekly bucket across the pool.
    pub fable: Option<PoolBucket>,
}

/// Weighted pool aggregate for one bucket across accounts with both a known
/// plan weight and a reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PoolBucket {
    /// Sum of plan weights across counted accounts.
    pub capacity_weight: f64,
    /// Sum of `used * weight` across counted accounts.
    pub used_weight: f64,
    /// Remaining capacity weight (`capacity_weight - used_weight`, clamped).
    pub remaining_weight: f64,
    /// Weighted fraction of pool capacity used.
    pub used: f64,
    /// Weighted fraction of pool capacity remaining.
    pub remaining: f64,
    /// Number of accounts included in this aggregate.
    pub known_accounts: u32,
    /// Soonest reset timestamp among counted accounts, if known.
    pub next_reset_at: Option<Timestamp>,
    /// For the 5-hour bucket only: count of weighted accounts whose plan
    /// meters no 5-hour window and that have no reading. Helps distinguish an
    /// exhausted 5-hour pool from one mostly exempt from 5-hour limits.
    pub exempt_accounts: Option<u32>,
    /// For the 5-hour bucket only: combined plan weight of exempt accounts.
    pub exempt_weight: Option<f64>,
}

/// Account excluded from weighted pool totals because its plan tier weight is
/// unknown.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnknownTier {
    /// Account reference (redacts name in `Debug`).
    pub account: AccountRef,
    /// Unmapped rate-limit tier reported by the provider.
    pub rate_limit_tier: Option<Text>,
    /// Unmapped team seat tier reported by the provider.
    pub seat_tier: Option<Text>,
}
