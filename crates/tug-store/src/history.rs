//! Persisted session metadata, decision trail rows, usage ledger entries, and
//! read-only query types.

use serde::{Deserialize, Serialize};
use tug_domain::{AccountId, LaunchId, Provider, Role, RuleId, SessionId, Text, Time};

/// Maximum length of normalized dimension labels (`model`, `effort`, `client`)
/// stored in `usage_ledger` and `decisions`.
pub const MAX_LABEL_CHARS: usize = 128;

/// Cap on distinct stored `model` labels in `usage_ledger` before folding into
/// [`OTHER_MODEL_LABEL`].
pub const MAX_DISTINCT_MODELS: usize = 256;

/// Sentinel model label used when a request named no model.
pub const UNKNOWN_MODEL_LABEL: &str = "(unknown)";

/// Sentinel model label used once [`MAX_DISTINCT_MODELS`] distinct models are
/// already present in `usage_ledger`.
pub const OTHER_MODEL_LABEL: &str = "(other)";

/// Normalizes a label (`model`, `effort`, `client`) by trimming control
/// characters and capping length to [`MAX_LABEL_CHARS`].
#[must_use]
pub fn normalize_label(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect()
}

/// One persisted row of the `sessions` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    /// Client session ID.
    pub id: SessionId,
    /// Client label (e.g. `"claude-code"`).
    pub client: String,
    /// Associated launch ID if started via `tug claude` / `tug env`.
    pub launch_id: Option<LaunchId>,
    /// Working folder of the session, if known.
    pub folder: Option<Text>,
    /// Client process ID, if known (from launch or `<config>/sessions/<pid>.json`).
    pub pid: Option<u32>,
    /// Client process start time (for PID-reuse protection).
    pub pid_started_at: Option<Time>,
    /// Session title from transcript or sidecar.
    pub title: Option<Text>,
    /// First time the session was seen.
    pub first_seen_at: Time,
    /// Most recent time the session was seen.
    pub last_seen_at: Time,
}

/// One passed-over account recorded inside `decisions.passed_over_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedOverRow {
    /// Account ID that was passed over.
    pub account_id: u64,
    /// Explanation of why this account was skipped.
    pub reason: String,
}

/// One decision trail entry queued for insertion into `decisions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionEntry {
    /// Timestamp of the decision.
    pub ts: Time,
    /// Correlation request ID, if any.
    pub request_id: Option<String>,
    /// Client session ID, if any.
    pub session_id: Option<SessionId>,
    /// Launch ID, if any.
    pub launch_id: Option<LaunchId>,
    /// Provider that evaluated the routing decision.
    pub provider: Provider,
    /// Request model ID, if any.
    pub model: Option<String>,
    /// Advisor model ID, if any.
    pub advisor_model: Option<String>,
    /// Main task or subagent.
    pub role: Role,
    /// Chosen account ID (`None` for wait or refusal).
    pub account_id: Option<AccountId>,
    /// `"serve"`, `"wait"`, or `"refuse"`.
    pub outcome_kind: String,
    /// How it was served (e.g. `"current"`, `"moved"`, `"pinned"`, `"reserved"`).
    pub how: Option<String>,
    /// Reason string (e.g. move why or refusal summary).
    pub reason: Option<String>,
    /// Whether the session's placement changed compared to its previous decision.
    pub moved: bool,
    /// Previous account ID when `moved` is true.
    pub from_account_id: Option<AccountId>,
    /// Passed-over accounts and their reasons.
    pub passed_over: Vec<PassedOverRow>,
    /// IDs of rules that governed this decision.
    pub rule_ids: Vec<RuleId>,
}

/// One persisted decision row read back by [`StoreReader`](crate::StoreReader).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRow {
    /// SQLite row ID (used as descending pagination cursor).
    pub id: i64,
    /// The decision data.
    pub entry: DecisionEntry,
}

/// Cursor-paged timeline result from [`StoreReader::session_timeline`](crate::StoreReader::session_timeline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelinePage {
    /// Decisions in newest-first order.
    pub rows: Vec<DecisionRow>,
    /// Cursor (`id` of last returned row) to pass as `before_id` for the next page.
    pub next_cursor: Option<i64>,
}

/// One usage ledger row queued for insertion into `usage_ledger`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEntry {
    /// Completion timestamp.
    pub ts: Time,
    /// Correlation request ID, if any.
    pub request_id: Option<String>,
    /// Client session ID, if any.
    pub session_id: Option<SessionId>,
    /// Serving account ID (`None` for unserved pool 429s).
    pub account_id: Option<AccountId>,
    /// Provider that served or rejected the request.
    pub provider: Provider,
    /// Client label (for example `"claude-code"`).
    pub client: String,
    /// Model label, normalized to [`MAX_LABEL_CHARS`] characters. Empty labels
    /// are stored as [`UNKNOWN_MODEL_LABEL`].
    pub model: String,
    /// Reasoning effort from `output_config.effort`, if any.
    pub effort: Option<String>,
    /// HTTP status code (`502` cut stream, `499` client abort, `429` unserved, etc.).
    pub status: u16,
    /// Non-cached input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Prompt-cache read tokens.
    pub cache_read_tokens: u64,
    /// Prompt-cache creation tokens.
    pub cache_write_tokens: u64,
    /// Total tokens (`input + output + cache_read + cache_write`).
    pub tokens: u64,
    /// Estimated API-equivalent cost in microdollars (`1e-6` USD), `None` for unpriced models.
    pub cost_micro: Option<u64>,
    /// Authenticated client-key name from `[[proxy.client_keys]]`, if any.
    pub client_key: Option<String>,
    /// True when the request was refused by a weekly USD client cap (`403`).
    pub capped: bool,
}

/// Cutoffs for daily retention pruning (`PruneHistory`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneCutoff {
    /// Delete `decisions` rows with `ts < decisions_before`.
    pub decisions_before: Time,
    /// Delete `usage_ledger` rows with `ts < usage_before`.
    pub usage_before: Time,
    /// Delete ended `rules` rows with `ended_at < ended_rules_before`.
    pub ended_rules_before: Time,
    /// Delete `sessions` rows with `last_seen_at < sessions_before`.
    pub sessions_before: Time,
}

/// Grouping dimension for [`StoreReader::usage_summary`](crate::StoreReader::usage_summary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageGroupBy {
    /// Group by `session_id` (falling back to `"(none)"`).
    Session,
    /// Group by `account_id` (falling back to `"(unserved)"`).
    Account,
    /// Group by `model`.
    Model,
    /// Group by `client`.
    Client,
}

/// Query parameters for [`StoreReader::usage_summary`](crate::StoreReader::usage_summary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageQuery {
    /// Lower timestamp bound (inclusive), or `None` for all retained history.
    pub since: Option<Time>,
    /// Upper timestamp bound (inclusive), or `None` for unbounded.
    pub until: Option<Time>,
    /// Dimension to group rows by.
    pub group_by: UsageGroupBy,
    /// Optional offset cursor (row index in sorted breakdown).
    pub cursor: Option<usize>,
    /// Maximum breakdown rows per page.
    pub limit: usize,
}

/// Aggregate totals across a usage query window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsageTotals {
    /// Number of recorded requests.
    pub requests: u64,
    /// Total tokens (`input + output + cache_read + cache_write`).
    pub tokens: u64,
    /// Non-cached input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Prompt-cache read tokens.
    pub cache_read_tokens: u64,
    /// Prompt-cache creation tokens.
    pub cache_write_tokens: u64,
    /// Sum of priced requests' estimated cost in microdollars.
    pub cost_micro: u64,
    /// Count of requests whose model had no price row (`cost_micro IS NULL`).
    pub unpriced_requests: u64,
}

/// One grouped breakdown row in a [`UsagePage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageBucketRow {
    /// Group key (session ID, account ID string, model label, or client label).
    pub key: String,
    /// Totals for this group.
    pub totals: UsageTotals,
}

/// Paged aggregation result returned by [`StoreReader::usage_summary`](crate::StoreReader::usage_summary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsagePage {
    /// Overall totals across the window (unpaged).
    pub totals: UsageTotals,
    /// Grouped breakdown sorted by `tokens DESC, requests DESC, key ASC`.
    pub rows: Vec<UsageBucketRow>,
    /// Next offset cursor when more rows exist.
    pub next_cursor: Option<usize>,
}

/// Per-account usage summary for `tug status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsageRow {
    /// Account ID for this summary row.
    pub account_id: AccountId,
    /// Totals for this account.
    pub totals: UsageTotals,
}

/// Per-model usage summary for one session (`tug sessions show`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageRow {
    /// Model label.
    pub model: String,
    /// Totals for this model within the session.
    pub totals: UsageTotals,
}
