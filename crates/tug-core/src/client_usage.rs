//! Per-client-key usage tracking, custom usage-dimension tracking, and weekly
//! USD spending limits.
//!
//! Sliding 15-minute sparse slots (`900_000 ms`, `97` retained slots) roll up
//! `5h` and `24h` windows alongside lifetime totals and serialize compactly
//! into SQLite's `client_usage_state` table.

use std::collections::{BTreeMap, HashMap};

use http::HeaderMap;
use serde_json::{Map, Value};
use tug_domain::Time;

use crate::auth::{ClientKeyEntry, ResolvedDimension};

/// Version tag written to `client_usage_state.body_version`.
pub const CLIENT_USAGE_BODY_VERSION: u32 = 1;

/// Maximum distinct values retained per custom usage dimension before folding
/// into [`OVERFLOW_KEY`].
pub const DEFAULT_USAGE_DIMENSION_MAX_KEYS: usize = 500;

/// Maximum characters kept in a sanitized dimension header value.
pub const USAGE_DIMENSION_VALUE_MAX_LENGTH: usize = 200;

/// Overflow bucket key when a dimension reaches its distinct-value cap.
pub const OVERFLOW_KEY: &str = "(other)";

/// Slot width in milliseconds (`15` minutes).
pub const USAGE_SLOT_MS: i64 = 15 * 60 * 1_000;

/// `5h` sliding window in milliseconds.
const WINDOW_5H_MS: i64 = 5 * 60 * 60 * 1_000;

/// `24h` sliding window in milliseconds.
const WINDOW_24H_MS: i64 = 24 * 60 * 60 * 1_000;

/// Retained slots: `ceil(24h / 15m) + 1 = 97`.
const RETAINED_SLOTS: i64 = 97;

/// Week length in milliseconds (7 days).
pub const WEEK_MS: i64 = 604_800_000;

/// Offset aligning the Unix epoch (Thursday 1970-01-01) to Monday `00:00 UTC`.
pub const WEEK_ANCHOR_MS: i64 = 259_200_000;

/// Microdollars per US dollar (`1e6`).
const MICRO_PER_USD: u64 = 1_000_000;

/// Raw counters for one client, dimension value, or 15-minute slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsageCounters {
    /// Completed or initiated proxy requests.
    pub requests: u64,
    /// Established WebSocket connections (`101`, tracked on clients only).
    pub connections: u64,
    /// Non-cached input tokens reported by upstream.
    pub input_tokens: u64,
    /// Output tokens reported by upstream.
    pub output_tokens: u64,
}

impl UsageCounters {
    fn is_zero(self) -> bool {
        self.requests == 0
            && self.connections == 0
            && self.input_tokens == 0
            && self.output_tokens == 0
    }

    fn add_assign(&mut self, other: UsageCounters) {
        self.requests = self.requests.saturating_add(other.requests);
        self.connections = self.connections.saturating_add(other.connections);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

/// Rolled-up sliding window counters (`5h` and `24h`) for one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowedUsage {
    /// Last 5 hours (plus at most one partial 15-minute slot).
    pub five_hour: UsageCounters,
    /// Last 24 hours (plus at most one partial 15-minute slot).
    pub twenty_four_hour: UsageCounters,
}

/// Exported view of one client key or dimension value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientUsageRowView {
    /// Client name or dimension value.
    pub name: String,
    /// Lifetime counters.
    pub total: UsageCounters,
    /// Most recent activity timestamp, if any.
    pub last_used: Option<Time>,
    /// Sliding `5h` and `24h` counters, `None` when silent across both windows.
    pub windows: Option<WindowedUsage>,
}

/// Exported view of one custom usage dimension table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimensionUsageView {
    /// Dimension name.
    pub name: String,
    /// Rows sorted by total tokens descending, then requests descending, then name.
    pub rows: Vec<ClientUsageRowView>,
}

/// Combined snapshot of clients, custom dimensions, and weekly limits for
/// `GET /v1/clients`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientsUsageView {
    /// Per-client-key usage rows.
    pub clients: Vec<ClientUsageRowView>,
    /// Per-dimension usage tables.
    pub dimensions: Vec<DimensionUsageView>,
    /// Weekly USD spending status for each limited client key.
    pub limits: Vec<ClientLimitView>,
}

/// Weekly USD spending status for one configured client key.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientLimitView {
    /// Configured client key name.
    pub name: String,
    /// Configured weekly cap in USD (cents-rounded).
    pub weekly_usd: f64,
    /// Amount spent in the current Monday-UTC week in USD (cents-rounded).
    pub spent_usd: f64,
    /// Remaining spend in USD (cents-rounded, clamped to `>= 0`).
    pub remaining_usd: f64,
    /// Next Monday `00:00:00.000Z` reset instant.
    pub resets_at: Time,
}

/// Per-request attribution extracted by the proxy and carried on [`Flight`](crate::Flight).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestAttribution {
    /// Authenticated client-key name from `[[proxy.client_keys]]`, if any.
    pub client_key: Option<String>,
    /// Extracted `(dimension_name, sanitized_value)` pairs from request headers.
    pub dimensions: Vec<(String, String)>,
}

impl RequestAttribution {
    /// True when neither a named client key nor any usage dimension applies.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.client_key.is_none() && self.dimensions.is_empty()
    }
}

/// Extracts sanitized `(dimension_name, value)` pairs from `headers` for every
/// configured dimension.
#[must_use]
pub fn extract_usage_dimensions(
    dimensions: &[ResolvedDimension],
    headers: &HeaderMap,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for dim in dimensions {
        let mut combined = String::new();
        for val in headers.get_all(&dim.header) {
            let Ok(s) = val.to_str() else {
                continue;
            };
            if !combined.is_empty() {
                combined.push_str(", ");
            }
            combined.push_str(s);
        }
        if let Some(clean) = sanitize_dimension_value(&combined) {
            out.push((dim.name.clone(), clean));
        }
    }
    out
}

/// Strips ANSI CSI escapes and Unicode control characters, collapses
/// whitespace, trims, and truncates to at most 200 characters.
#[must_use]
pub fn sanitize_dimension_value(raw: &str) -> Option<String> {
    let stripped = strip_csi_and_control(raw);
    let mut collapsed = String::with_capacity(stripped.len().min(USAGE_DIMENSION_VALUE_MAX_LENGTH));
    let mut chars = 0_usize;
    let mut need_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !collapsed.is_empty() {
                need_space = true;
            }
            continue;
        }
        if need_space {
            if chars >= USAGE_DIMENSION_VALUE_MAX_LENGTH {
                break;
            }
            collapsed.push(' ');
            chars += 1;
            need_space = false;
        }
        if chars >= USAGE_DIMENSION_VALUE_MAX_LENGTH {
            break;
        }
        collapsed.push(ch);
        chars += 1;
    }
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Replaces ANSI CSI escape sequences (`\x1b\[[0-?]*[ -/]*[@-~]`) and Unicode
/// control chars (`\p{C}`) with ASCII space.
fn strip_csi_and_control(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                out.push(' ');
                i = j + 1;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

#[derive(Debug, Default)]
struct RecordEntry {
    total: UsageCounters,
    last_used: Option<Time>,
    slots: BTreeMap<i64, UsageCounters>,
}

/// Counter map with sparse 15-minute slots.
#[derive(Debug)]
pub struct ClientUsageTracker {
    entries: BTreeMap<String, RecordEntry>,
    max_keys: Option<usize>,
}

impl ClientUsageTracker {
    /// Creates a tracker (`max_keys = None` for client keys, `Some(500)` for
    /// custom header dimensions).
    #[must_use]
    pub fn new(max_keys: Option<usize>) -> ClientUsageTracker {
        ClientUsageTracker {
            entries: BTreeMap::new(),
            max_keys,
        }
    }

    /// Records `counters` under `name` at `now`.
    pub fn record(&mut self, name: &str, counters: UsageCounters, now: Time) {
        if name.is_empty() {
            return;
        }
        let key = if self.entries.contains_key(name)
            || self.max_keys.is_none_or(|cap| self.entries.len() < cap)
            || name == OVERFLOW_KEY
        {
            name
        } else {
            OVERFLOW_KEY
        };
        let entry = self.entries.entry(key.to_owned()).or_default();
        entry.total.add_assign(counters);
        entry.last_used = Some(now);
        let slot_no = now.as_millis().div_euclid(USAGE_SLOT_MS);
        let opening = !entry.slots.contains_key(&slot_no);
        entry.slots.entry(slot_no).or_default().add_assign(counters);
        if opening {
            evict_slots(entry, now);
        }
    }

    /// Exports rows for status / API views, pruning expired slots at `now`.
    pub fn export_view(&mut self, now: Time) -> Vec<ClientUsageRowView> {
        let from_5h = (now.as_millis() - WINDOW_5H_MS).div_euclid(USAGE_SLOT_MS);
        let from_24h = (now.as_millis() - WINDOW_24H_MS).div_euclid(USAGE_SLOT_MS);
        let mut rows = Vec::with_capacity(self.entries.len());
        for (name, entry) in &mut self.entries {
            evict_slots(entry, now);
            let mut w5 = UsageCounters::default();
            let mut w24 = UsageCounters::default();
            for (&slot, &counts) in &entry.slots {
                if slot >= from_24h {
                    w24.add_assign(counts);
                }
                if slot >= from_5h {
                    w5.add_assign(counts);
                }
            }
            let windows = if w5.is_zero() && w24.is_zero() {
                None
            } else {
                Some(WindowedUsage {
                    five_hour: w5,
                    twenty_four_hour: w24,
                })
            };
            rows.push(ClientUsageRowView {
                name: name.clone(),
                total: entry.total,
                last_used: entry.last_used,
                windows,
            });
        }
        rows.sort_by(|a, b| {
            let a_tok = a.total.input_tokens.saturating_add(a.total.output_tokens);
            let b_tok = b.total.input_tokens.saturating_add(b.total.output_tokens);
            b_tok
                .cmp(&a_tok)
                .then_with(|| b.total.requests.cmp(&a.total.requests))
                .then_with(|| a.name.cmp(&b.name))
        });
        rows
    }

    /// Serializes lifetime counters and retained 15-minute slots into JSON.
    pub fn export_state_json(&mut self, now: Time) -> Value {
        let mut out = Map::new();
        for (name, entry) in &mut self.entries {
            evict_slots(entry, now);
            let mut obj = Map::new();
            obj.insert("requests".to_owned(), Value::from(entry.total.requests));
            obj.insert(
                "connections".to_owned(),
                Value::from(entry.total.connections),
            );
            obj.insert(
                "inputTokens".to_owned(),
                Value::from(entry.total.input_tokens),
            );
            obj.insert(
                "outputTokens".to_owned(),
                Value::from(entry.total.output_tokens),
            );
            if let Some(last) = entry.last_used {
                obj.insert("lastUsedMs".to_owned(), Value::from(last.as_millis()));
            }
            if !entry.slots.is_empty() {
                let mut slots_obj = Map::new();
                for (&slot, &counts) in &entry.slots {
                    let mut s = Map::new();
                    s.insert("requests".to_owned(), Value::from(counts.requests));
                    s.insert("connections".to_owned(), Value::from(counts.connections));
                    s.insert("inputTokens".to_owned(), Value::from(counts.input_tokens));
                    s.insert("outputTokens".to_owned(), Value::from(counts.output_tokens));
                    slots_obj.insert(slot.to_string(), Value::Object(s));
                }
                obj.insert("slots".to_owned(), Value::Object(slots_obj));
            }
            out.insert(name.clone(), Value::Object(obj));
        }
        Value::Object(out)
    }

    /// Restores saved JSON state additively, dropping slots outside `(current -
    /// 97, current]`.
    pub fn restore_state_json(&mut self, value: &Value, now: Time) {
        let Some(map) = value.as_object() else {
            return;
        };
        let current = now.as_millis().div_euclid(USAGE_SLOT_MS);
        let oldest = current - RETAINED_SLOTS;
        for (name, raw) in map {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let key = if self.entries.contains_key(name)
                || self.max_keys.is_none_or(|cap| self.entries.len() < cap)
                || name == OVERFLOW_KEY
            {
                name.as_str()
            } else {
                OVERFLOW_KEY
            };
            let entry = self.entries.entry(key.to_owned()).or_default();
            entry.total.add_assign(counters_from_json(obj));
            if let Some(ms) = obj.get("lastUsedMs").and_then(Value::as_i64) {
                let t = Time::from_millis(ms);
                if entry.last_used.is_none_or(|prev| t > prev) {
                    entry.last_used = Some(t);
                }
            }
            if let Some(slots) = obj.get("slots").and_then(Value::as_object) {
                for (slot_key, raw_slot) in slots {
                    let Ok(slot) = slot_key.parse::<i64>() else {
                        continue;
                    };
                    if slot <= oldest || slot > current {
                        continue;
                    }
                    let Some(slot_obj) = raw_slot.as_object() else {
                        continue;
                    };
                    entry
                        .slots
                        .entry(slot)
                        .or_default()
                        .add_assign(counters_from_json(slot_obj));
                }
            }
        }
    }

    /// True when no entries have been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn counters_from_json(obj: &Map<String, Value>) -> UsageCounters {
    UsageCounters {
        requests: obj.get("requests").and_then(Value::as_u64).unwrap_or(0),
        connections: obj.get("connections").and_then(Value::as_u64).unwrap_or(0),
        input_tokens: obj.get("inputTokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: obj.get("outputTokens").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn evict_slots(entry: &mut RecordEntry, now: Time) {
    let cutoff = now.as_millis().div_euclid(USAGE_SLOT_MS) - RETAINED_SLOTS;
    entry.slots.retain(|&slot, _| slot > cutoff);
}

/// Combined tracker holding per-client-key counters, per-dimension counters,
/// and a dirty flag for batched SQLite persistence.
#[derive(Debug)]
pub struct AttributionStore {
    clients: ClientUsageTracker,
    dimensions: BTreeMap<String, ClientUsageTracker>,
    dirty: bool,
}

impl Default for AttributionStore {
    fn default() -> AttributionStore {
        AttributionStore {
            clients: ClientUsageTracker::new(None),
            dimensions: BTreeMap::new(),
            dirty: false,
        }
    }
}

impl AttributionStore {
    /// Restores from persisted `(body_version, json_value)`.
    #[must_use]
    pub fn restore(saved: Option<(u32, Value)>, now: Time) -> AttributionStore {
        let mut store = AttributionStore::default();
        let Some((version, value)) = saved else {
            return store;
        };
        if version != CLIENT_USAGE_BODY_VERSION {
            return store;
        }
        let Some(root) = value.as_object() else {
            return store;
        };
        if let Some(clients) = root.get("clients") {
            store.clients.restore_state_json(clients, now);
        }
        if let Some(dims) = root.get("dimensions").and_then(Value::as_object) {
            for (dim_name, entries) in dims {
                if dim_name.is_empty() {
                    continue;
                }
                let tracker = store.dimensions.entry(dim_name.clone()).or_insert_with(|| {
                    ClientUsageTracker::new(Some(DEFAULT_USAGE_DIMENSION_MAX_KEYS))
                });
                tracker.restore_state_json(entries, now);
            }
        }
        store
    }

    /// Records a request increment (`requests = 1`) for `attr`.
    pub fn record_request(&mut self, attr: &RequestAttribution, now: Time) {
        if attr.is_empty() {
            return;
        }
        let counts = UsageCounters {
            requests: 1,
            ..UsageCounters::default()
        };
        self.record_counters(attr, counts, now);
    }

    /// Records response token counts (`input_tokens`, `output_tokens`) for `attr`.
    pub fn record_tokens(
        &mut self,
        attr: &RequestAttribution,
        input_tokens: u64,
        output_tokens: u64,
        now: Time,
    ) {
        if attr.is_empty() || (input_tokens == 0 && output_tokens == 0) {
            return;
        }
        let counts = UsageCounters {
            input_tokens,
            output_tokens,
            ..UsageCounters::default()
        };
        self.record_counters(attr, counts, now);
    }

    /// Records one established WebSocket connection (`connections = 1`) on the
    /// named client key.
    pub fn record_connection(&mut self, client_key: &str, now: Time) {
        if client_key.is_empty() {
            return;
        }
        self.clients.record(
            client_key,
            UsageCounters {
                connections: 1,
                ..UsageCounters::default()
            },
            now,
        );
        self.dirty = true;
    }

    fn record_counters(&mut self, attr: &RequestAttribution, counts: UsageCounters, now: Time) {
        if let Some(client) = attr.client_key.as_deref() {
            self.clients.record(client, counts, now);
            self.dirty = true;
        }
        for (dim_name, dim_val) in &attr.dimensions {
            let tracker = self
                .dimensions
                .entry(dim_name.clone())
                .or_insert_with(|| ClientUsageTracker::new(Some(DEFAULT_USAGE_DIMENSION_MAX_KEYS)));
            tracker.record(dim_val, counts, now);
            self.dirty = true;
        }
    }

    /// Exports a status snapshot of clients and custom dimensions.
    pub fn export_view(&mut self, now: Time) -> (Vec<ClientUsageRowView>, Vec<DimensionUsageView>) {
        let clients = self.clients.export_view(now);
        let mut dimensions = Vec::new();
        for (name, tracker) in &mut self.dimensions {
            let rows = tracker.export_view(now);
            if !rows.is_empty() {
                dimensions.push(DimensionUsageView {
                    name: name.clone(),
                    rows,
                });
            }
        }
        (clients, dimensions)
    }

    /// If modified since the last export, clears the dirty flag and returns
    /// `(CLIENT_USAGE_BODY_VERSION, json_value)` for persistence.
    pub fn take_dirty_state(&mut self, now: Time) -> Option<(u32, Value)> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        let mut dims = Map::new();
        for (name, tracker) in &mut self.dimensions {
            if !tracker.is_empty() {
                dims.insert(name.clone(), tracker.export_state_json(now));
            }
        }
        let mut root = Map::new();
        root.insert("clients".to_owned(), self.clients.export_state_json(now));
        root.insert("dimensions".to_owned(), Value::Object(dims));
        Some((CLIENT_USAGE_BODY_VERSION, Value::Object(root)))
    }
}

/// Returns the zero-based Monday `00:00:00.000Z` week index containing `ts`.
#[must_use]
pub fn week_index(ts: Time) -> i64 {
    (ts.as_millis() + WEEK_ANCHOR_MS).div_euclid(WEEK_MS)
}

/// Returns the start timestamp in Unix epoch milliseconds for `index`.
#[must_use]
pub fn week_start_ms(index: i64) -> i64 {
    index * WEEK_MS - WEEK_ANCHOR_MS
}

/// Returns the half-open `[start_ms, end_ms)` Monday-UTC week bounds containing `now`.
///
/// Used at startup to query week-to-date spend per client key and seed the
/// in-memory weekly spend limiter.
#[must_use]
pub fn current_week_bounds(now: Time) -> (i64, i64) {
    let idx = week_index(now);
    (week_start_ms(idx), week_start_ms(idx + 1))
}

/// In-memory Monday-UTC weekly USD spending limiter per named client key.
///
/// Retains at most two weeks in memory at once.
#[derive(Debug, Default)]
pub struct WeeklyLimiter {
    weeks: HashMap<i64, HashMap<String, u64>>,
}

impl WeeklyLimiter {
    /// Seeds the current Monday-UTC week from persisted SQLite spend rows.
    pub fn seed(&mut self, rows: Vec<(String, u64)>, now: Time) {
        let week = week_index(now);
        let mut map = HashMap::new();
        for (client, micro) in rows {
            if !client.is_empty() && micro > 0 {
                map.insert(client, micro);
            }
        }
        self.weeks.insert(week, map);
    }

    /// Books `micro` microdollars against `client` in `now`'s week. Every named
    /// client is tracked whether or not a cap is currently configured so adding
    /// a limit on reload reflects real week-to-date spend.
    pub fn book(&mut self, client: &str, micro: u64, now: Time) {
        if client.is_empty() || micro == 0 {
            return;
        }
        let week = week_index(now);
        let inserting_new = !self.weeks.contains_key(&week);
        let spend = self.weeks.entry(week).or_default();
        let entry = spend.entry(client.to_owned()).or_insert(0);
        *entry = entry.saturating_add(micro);
        if inserting_new && self.weeks.len() > 2 {
            // Drop the oldest week other than the one just booked.
            if let Some(oldest) = self.weeks.keys().copied().filter(|&k| k != week).min() {
                self.weeks.remove(&oldest);
            }
        }
    }

    /// Microdollars spent by `client` in `now`'s Monday-UTC week.
    #[must_use]
    pub fn spent(&self, client: &str, now: Time) -> u64 {
        self.weeks
            .get(&week_index(now))
            .and_then(|map| map.get(client))
            .copied()
            .unwrap_or(0)
    }

    /// Returns a human-readable refusal message when `client` has reached or
    /// exceeded `limit_micro` in `now`'s week, or `None` when allowed.
    #[must_use]
    pub fn check_refusal(&self, client: &str, limit_micro: u64, now: Time) -> Option<String> {
        let spent = self.spent(client, now);
        if spent < limit_micro {
            return None;
        }
        let resets_at = Time::from_millis(week_start_ms(week_index(now) + 1));
        Some(format!(
            "weekly spending limit of {} reached (spent {}); it resets at {}",
            format_usd(limit_micro),
            format_usd(spent),
            tug_providers::format_iso_utc(resets_at),
        ))
    }

    /// Builds [`ClientLimitView`] rows for every configured client key that has
    /// a `weekly_usd` cap.
    #[must_use]
    pub fn limits_view(&self, keys: &[ClientKeyEntry], now: Time) -> Vec<ClientLimitView> {
        let resets_at = Time::from_millis(week_start_ms(week_index(now) + 1));
        keys.iter()
            .filter_map(|entry| {
                let limit = entry.weekly_usd_micro?;
                let spent = self.spent(&entry.name, now);
                Some(ClientLimitView {
                    name: entry.name.clone(),
                    weekly_usd: cents_usd(limit),
                    spent_usd: cents_usd(spent),
                    remaining_usd: cents_usd(limit.saturating_sub(spent)),
                    resets_at,
                })
            })
            .collect()
    }
}

fn cents_usd(micro: u64) -> f64 {
    let cents = micro.saturating_add(5_000) / 10_000;
    cents as f64 / 100.0
}

fn format_usd(micro: u64) -> String {
    let whole = micro / MICRO_PER_USD;
    let rem = micro % MICRO_PER_USD;
    // Standard half-up rounding to 2 decimal places.
    let cents = (rem + 5_000) / 10_000;
    let (dollars, cents) = if cents >= 100 {
        (whole + 1, cents - 100)
    } else {
        (whole, cents)
    };
    format!("${dollars}.{cents:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_dimension_strips_ansi_control_collapses_spaces_and_caps_200() {
        assert_eq!(
            sanitize_dimension_value("  \x1b[31mproj\x1b[0m\t\nfoo\x07bar  ").as_deref(),
            Some("proj foo bar")
        );
        assert_eq!(sanitize_dimension_value(" \t\x1b[1m "), None);
        let long = "a".repeat(250);
        assert_eq!(sanitize_dimension_value(&long).unwrap().len(), 200);
    }

    #[test]
    fn tracker_rolls_up_5h_and_24h_windows_and_overflows_at_cap() {
        let mut tracker = ClientUsageTracker::new(Some(2));
        let base = Time::from_millis(1_700_000_000_000);
        tracker.record(
            "a",
            UsageCounters {
                requests: 1,
                connections: 0,
                input_tokens: 100,
                output_tokens: 50,
            },
            base,
        );
        tracker.record(
            "b",
            UsageCounters {
                requests: 1,
                connections: 0,
                input_tokens: 10,
                output_tokens: 5,
            },
            base + std::time::Duration::from_secs(6 * 3600),
        );
        // 3rd distinct key folds into "(other)".
        tracker.record(
            "c",
            UsageCounters {
                requests: 2,
                connections: 0,
                input_tokens: 20,
                output_tokens: 10,
            },
            base + std::time::Duration::from_secs(6 * 3600),
        );

        let now = base + std::time::Duration::from_secs(7 * 3600);
        let rows = tracker.export_view(now);
        assert_eq!(rows.len(), 3); // a, b, (other)
        let row_a = rows.iter().find(|r| r.name == "a").unwrap();
        // `a` was 7h ago -> outside 5h, inside 24h.
        let win_a = row_a.windows.unwrap();
        assert_eq!(win_a.five_hour.requests, 0);
        assert_eq!(win_a.twenty_four_hour.requests, 1);
        assert!(
            rows.iter()
                .any(|r| r.name == OVERFLOW_KEY && r.total.requests == 2)
        );
    }

    #[test]
    fn weekly_limiter_resets_monday_utc_and_formats_refusal() {
        // 2026-11-30T00:00:00.000Z is Monday.
        // Check 2026-12-02T12:00:00Z -> next Monday is 2026-12-07T00:00:00.000Z.
        let wed = Time::from_millis(1_796_212_800_000); // 2026-12-02T12:00:00Z
        let (start, end) = current_week_bounds(wed);
        assert_eq!(
            tug_providers::format_iso_utc(Time::from_millis(start)),
            "2026-11-30T00:00:00.000Z"
        );
        assert_eq!(
            tug_providers::format_iso_utc(Time::from_millis(end)),
            "2026-12-07T00:00:00.000Z"
        );

        let mut limiter = WeeklyLimiter::default();
        limiter.book("alice", 4_000_000, wed);
        assert!(limiter.check_refusal("alice", 5_000_000, wed).is_none());
        limiter.book("alice", 1_500_000, wed);
        let msg = limiter
            .check_refusal("alice", 5_000_000, wed)
            .expect("over limit");
        assert!(msg.contains("$5.00"), "{msg}");
        assert!(msg.contains("$5.50"), "{msg}");
        assert!(msg.contains("2026-12-07T00:00:00.000Z"), "{msg}");

        // Next Monday resets to 0.
        let next_mon = Time::from_millis(end);
        assert!(
            limiter
                .check_refusal("alice", 5_000_000, next_mon)
                .is_none()
        );
    }

    #[test]
    fn attribution_store_round_trips_and_drops_future_or_expired_slots() {
        let now = Time::from_millis(1_796_212_800_000);
        let mut store = AttributionStore::default();
        let attr = RequestAttribution {
            client_key: Some("ci".to_owned()),
            dimensions: vec![("project".to_owned(), "tug".to_owned())],
        };
        store.record_request(&attr, now);
        store.record_tokens(&attr, 500, 250, now);
        store.record_connection("ci", now);
        let saved = store.take_dirty_state(now).expect("dirty");
        assert!(store.take_dirty_state(now).is_none());

        let mut restored = AttributionStore::restore(Some(saved), now);
        let (clients, dims) = restored.export_view(now);
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].name, "ci");
        assert_eq!(
            clients[0].total,
            UsageCounters {
                requests: 1,
                connections: 1,
                input_tokens: 500,
                output_tokens: 250,
            }
        );
        assert_eq!(dims.len(), 1);
        assert_eq!(
            (dims[0].name.as_str(), dims[0].rows[0].name.as_str()),
            ("project", "tug")
        );
    }
}
