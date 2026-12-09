//! Generated JSON Schema for `config.toml` (`schemas/config.schema.json`),
//! derived directly from mirror structs via `schemars` so `tug config schema`
//! and `cargo xtask ci` cannot drift from the validator.

#![allow(dead_code)]

use std::collections::BTreeMap;

use schemars::{JsonSchema, schema_for};
use serde::Serialize;

/// Renders the pretty-printed JSON Schema for Tug's `config.toml`, ending with
/// a trailing newline.
#[must_use]
pub fn json_schema() -> String {
    let schema = schema_for!(ConfigSchema);
    let mut rendered = serde_json::to_string_pretty(&schema).unwrap_or_else(|_| "{}".to_owned());
    rendered.push('\n');
    rendered
}

/// Top-level `config.toml` settings file for Tug.
#[derive(Debug, Serialize, JsonSchema)]
#[schemars(title = "Tug Configuration")]
#[serde(deny_unknown_fields)]
struct ConfigSchema {
    /// Enables the `[test]` table. Must be `true` whenever `[test]` contains keys.
    #[serde(default)]
    testing: Option<bool>,
    /// Pool rotation, hold, storm-ramp, and retention settings.
    #[serde(default)]
    pool: Option<PoolSchema>,
    /// Local HTTP/CONNECT proxy listener, privacy, remote auth, logging, timeout, and title settings.
    #[serde(default)]
    proxy: Option<ProxySchema>,
    /// Optional `sx.org` residential proxy settings.
    #[serde(default)]
    sx: Option<SxSchema>,
    /// Optional TCP control API and static web dashboard listener (off by default).
    #[serde(default)]
    control: Option<ControlSchema>,
    /// Terminal dashboard presentation settings.
    #[serde(default)]
    display: Option<DisplaySchema>,
    /// Per-account overrides keyed by account name.
    #[serde(default)]
    accounts: Option<BTreeMap<String, AccountSchema>>,
    /// Reusable named rule profiles (`tug claude --profile <name>`).
    #[serde(default)]
    profiles: Option<BTreeMap<String, ProfileSchema>>,
    /// Standing pool routing and model-blocklist rules (`[[rules]]`).
    #[serde(default)]
    rules: Option<Vec<StandingRuleSchema>>,
    /// Test-only overrides (refused unless `testing = true`).
    #[serde(default)]
    test: Option<TestSchema>,
}

/// A threshold ratio in `(0, 1]`, or a per-bucket table of ratios.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum SwitchThresholdSchema {
    /// One threshold ratio for every quota bucket (above 0 and at most 1).
    Single(f64),
    /// Per-bucket threshold ratios with an optional `default` fallback.
    ByBucket(ThresholdTableSchema),
}

/// Per-bucket switch thresholds.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ThresholdTableSchema {
    /// Fallback threshold ratio for buckets not listed individually.
    default: Option<f64>,
    /// Threshold ratio for the 5-hour session window.
    unified5h: Option<f64>,
    /// Threshold ratio for the shared 7-day weekly window.
    unified7d: Option<f64>,
    /// Threshold ratio for the Sonnet 7-day weekly window.
    unified7d_sonnet: Option<f64>,
    /// Threshold ratio for the Fable 7-day weekly window.
    unified7d_fable: Option<f64>,
    /// Threshold ratio for the per-minute API-key tokens bucket.
    tokens: Option<f64>,
    /// Threshold ratio for the per-minute API-key requests bucket.
    requests: Option<f64>,
}

/// How an advisor request treats accounts missing advisor eligibility.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum AdvisorEligibilitySchema {
    /// Require advisor-eligible accounts only.
    Strict,
    /// Prefer advisor-eligible accounts, falling back if none are available.
    Prefer,
}

/// `[pool.storm_ramp]` concurrency ramp settings after a cold start or reset.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StormRampSchema {
    /// Whether the post-reset concurrency ramp is enabled (default `true`).
    enabled: Option<bool>,
    /// Initial concurrency limit at the start of the ramp (above 0, default `1`).
    start: Option<f64>,
    /// Concurrency added at each ramp step (above 0, default `1`).
    step: Option<f64>,
    /// Step interval in milliseconds (`1..=2147483647`, default `250`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    step_ms: Option<i32>,
    /// Ramp window duration in milliseconds (`1..=2147483647`, default `30000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    window_ms: Option<i32>,
}

/// `pool.compact_before_switch` setting: boolean or table of tuning parameters.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum CompactBeforeSwitchSchema {
    /// Enable (`true`) or disable (`false`) with default parameters.
    Flag(bool),
    /// Fine-grained compaction trigger parameters.
    Table(CompactBeforeSwitchTableSchema),
}

/// `[pool.compact_before_switch]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompactBeforeSwitchTableSchema {
    /// Enable or disable compaction before switch (defaults to `true` when table is written).
    enabled: Option<bool>,
    /// Margin below switch threshold in `(0, 1)` (default `0.04`).
    margin: Option<f64>,
    /// Minimum request body size in bytes (`1..=2147483647`, default `400000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    min_body_bytes: Option<i32>,
    /// Per-conversation cooldown in seconds (`1..=2147483647`, default `1800`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    cooldown_seconds: Option<i32>,
}

/// `pool.distribute_sessions` setting: string mode or boolean alias.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum DistributeSessionsSchema {
    /// Mode name (`"off"`, `"even"`, `"adaptive"`, or `"load"`).
    Mode(DistributionModeSchema),
    /// Boolean alias (`true` = `"even"`, `false` = `"off"`).
    Flag(bool),
}

/// Session-distribution strategy name.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum DistributionModeSchema {
    /// Follow the single pool cursor (default).
    Off,
    /// Spread new conversations by active session count.
    Even,
    /// Score candidates by remaining credit, burn-rate taper, and learned concurrency.
    Adaptive,
    /// Spread new conversations by 10-minute routed request count.
    Load,
}

/// Adaptive placement scoring mode.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum AdaptiveScoringSchema {
    /// Concentrate onto accounts with the least remaining weighted headroom (default).
    Burndown,
    /// Place new conversations proportionally to expiry pressure.
    Pressure,
}

/// `[pool.adaptive_distribution]` tuning parameters (validated at startup).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AdaptiveDistributionSchema {
    /// Maximum gap between burn-rate readings before rebaselining in ms (`1..=2147483647`, default `900000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    max_sample_age_ms: Option<i32>,
    /// Burn-rate projection horizon for taper reserve in ms (`1..=2147483647`, default `1800000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    lookahead_ms: Option<i32>,
    /// Measurement window for one burn-rate sample in ms (`1..=2147483647`, default `300000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    burn_window_ms: Option<i32>,
    /// EWMA smoothing weight for burn-rate updates in `(0, 1]` (default `0.3`).
    burn_alpha: Option<f64>,
    /// Floor on taper reserve in `[0, 1]` (default `0.01`).
    min_reserve: Option<f64>,
    /// Ceiling on taper reserve in `[0, 1]` (default `0.2`).
    max_reserve: Option<f64>,
    /// Cold-start burn rate in utilization per ms (`>= 0`, default `0.05 / 3600000`).
    initial_burn_rate: Option<f64>,
    /// Cold-start concurrency cap (`> 0`, default `6`).
    initial_conc_cap: Option<f64>,
    /// Minimum learned concurrency cap (`> 0`, default `1`).
    min_conc_cap: Option<f64>,
    /// Maximum learned concurrency cap (`> 0`, default `64`).
    max_conc_cap: Option<f64>,
    /// EWMA backoff weight on rate-limit throttle in `(0, 1]` (default `0.5`).
    conc_backoff: Option<f64>,
    /// Target fraction of throttling load on backoff in `(0, 1]` (default `0.75`).
    conc_backoff_to: Option<f64>,
    /// EWMA growth weight on clean completion at cap in `(0, 1]` (default `0.05`).
    conc_growth: Option<f64>,
    /// Upper bound on burn-down boost (`>= 1`, default `4`).
    max_burn_boost: Option<f64>,
    /// Placement scoring strategy (`"burndown"` or `"pressure"`, default `"burndown"`).
    scoring: Option<AdaptiveScoringSchema>,
    /// Scale pressure placement score by remaining 5-hour headroom (default `false`).
    pressure_five_hour: Option<bool>,
    /// Soft margin below 5-hour cap/1.0 in `[0, 1]` holding new placements off (default `0`).
    five_hour_soft_margin: Option<f64>,
}

/// `[pool.expiry_routing]` weekly pressure banding, rollover preemption, and reclaim settings.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ExpiryRoutingSchema {
    /// Enable weekly expiry-pressure banding and tiebreaking (default `false`).
    enabled: Option<bool>,
    /// Pressure ratio tolerance from the top candidate (`>= 0`, values below `1` clamp to `1`, default `1.5`).
    tolerance: Option<f64>,
    /// Preempt sticky cursor and session pins when their governing weekly window rolls over (default `true`).
    preempt: Option<bool>,
    /// Reclaim window in hours to pull out-of-band pinned conversations toward expiring quota (`0` = off, default `0`).
    reclaim_hours: Option<f64>,
    /// Allow reclaim to move conversations across different organizations (default `false`).
    reclaim_across_organizations: Option<bool>,
}

/// Keep-warm schedule mode (`"reset"` or `"rolling"`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum WarmupScheduleModeSchema {
    /// Daily target reset wall time.
    Reset,
    /// Fixed 5-hour rolling cadence from an anchor reset.
    Rolling,
}

/// `[pool.warmup_schedule]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WarmupScheduleSchema {
    /// Schedule mode (`"reset"` or `"rolling"`, default `"reset"`).
    mode: Option<WarmupScheduleModeSchema>,
    /// Target reset wall time formatted as `HH:MM` (`00:00`..=`23:59`).
    reset_time: String,
    /// Canonical IANA timezone name (e.g. `"America/New_York"` or `"UTC"`).
    timezone: String,
    /// ISO 8601 UTC timestamp of the anchor reset (required for `"rolling"`, forbidden for `"reset"`).
    anchor_reset_at: Option<String>,
}

/// `[pool.session_advice]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionAdviceSchema {
    /// Enable session move advice across statusline, Stop hook, and `/switch` (default `false`).
    enabled: Option<bool>,
    /// Maximum context tokens for which move advice is offered (`1..=2147483647`, default `150000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    max_context_tokens: Option<i32>,
    /// Cooldown in minutes after a session pin or decline (`1..=2147483647`, default `60`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    cooldown_minutes: Option<i32>,
    /// When `true`, the Claude Code Stop hook blocks once on out-of-band advice to ask the user (default `false`).
    ask: Option<bool>,
}

/// `[pool]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PoolSchema {
    /// Quota utilization ratio above which Tug rotates to another account (default `0.98`).
    switch_threshold: Option<SwitchThresholdSchema>,
    /// Seconds to hold requests when all accounts are resting (`0..=2147423`, default `0`).
    #[schemars(range(min = 0, max = 2_147_423))]
    hold_seconds: Option<u32>,
    /// Prefer the account whose weekly window resets soonest (default `false`).
    prefer_soonest_weekly_reset: Option<bool>,
    /// Switch current account when another account's 5-hour window resets (default `true`).
    switch_on_session_reset: Option<bool>,
    /// Advisor eligibility policy (`"strict"` or `"prefer"`, default `"strict"`).
    advisor_eligibility: Option<AdvisorEligibilitySchema>,
    /// Concurrency ramp settings after a reset.
    storm_ramp: Option<StormRampSchema>,
    /// Maximum concurrent held requests (`1..=4294967295`, default `256`).
    #[schemars(range(min = 1))]
    max_held: Option<u32>,
    /// Idle timeout in seconds for session reservations (`1..=2147483647`, default `7200`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    reservation_idle_seconds: Option<i32>,
    /// Idle days before pruning inactive session rules (`1..=3650`, default `7`).
    #[schemars(range(min = 1, max = 3650))]
    rule_idle_days: Option<u32>,
    /// Days to retain routing decision records in `state.db` (`1..=3650`, default `14`).
    #[schemars(range(min = 1, max = 3650))]
    decision_retention_days: Option<u32>,
    /// Days to retain raw usage ledger rows in `state.db` (`1..=3650`, default `90`).
    #[schemars(range(min = 1, max = 3650))]
    usage_retention_days: Option<u32>,
    /// Periodic zero-spend quota probe interval in seconds (`0` = off, or `30..=604800`, default `300`).
    #[schemars(range(min = 0, max = 604_800))]
    quota_probe_seconds: Option<u32>,
    /// Whether the periodic quota probe also polls disabled accounts (default `false`).
    probe_disabled_accounts: Option<bool>,
    /// Prompt long conversations to compact on the cached account shortly before switching (default `false`).
    compact_before_switch: Option<CompactBeforeSwitchSchema>,
    /// Session-distribution strategy (`"off"`, `"even"`, `"adaptive"`, `"load"`, or boolean, default `"off"`).
    distribute_sessions: Option<DistributeSessionsSchema>,
    /// Persist conversation affinity pins, rollover baselines, and 10-minute load counts in SQLite (default `false`).
    persist_session_affinity: Option<bool>,
    /// Tuning parameters for `distribute_sessions = "adaptive"` (startup-only).
    adaptive_distribution: Option<AdaptiveDistributionSchema>,
    /// Weekly expiry-pressure banding, rollover preemption, and reclaim settings.
    expiry_routing: Option<ExpiryRoutingSchema>,
    /// Interval keep-warm cadence in seconds (`0` = off, or `60..=604800`, default `0`).
    #[schemars(range(min = 0, max = 604_800))]
    warmup_seconds: Option<u32>,
    /// Daily `reset` or 5-hour `rolling` keep-warm schedule.
    warmup_schedule: Option<WarmupScheduleSchema>,
    /// Fleet opt-in to spend banked usage-limit resets when the pool runs dry (default `false`).
    auto_redeem_resets: Option<bool>,
    /// Minimum days left until natural weekly reset before Codex auto-redeem spends a credit (`>= 0`, default `0`).
    auto_redeem_min_days_to_reset: Option<f64>,
    /// Maximum fraction of one UTC-day Codex reset cohort that may be redeemed in `(0, 1]` (default `1`).
    auto_redeem_max_share: Option<f64>,
    /// Maximum automatic Codex reset redemptions in any rolling 24-hour window (`0` = off, default `0`).
    auto_redeem_max_per_day: Option<u32>,
    /// Session move advice settings (`statusline`, Stop hook, `/switch`).
    session_advice: Option<SessionAdviceSchema>,
}

/// Default client wiring mode for `tug claude`, `tug codex`, and `tug env`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ClientModeSchema {
    /// Intercept provider hosts over HTTPS CONNECT with Tug's local CA.
    Mitm,
    /// Point the client base URL directly at the local HTTP proxy.
    BaseUrl,
}

/// Handling of Claude Code telemetry event-logging requests.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum EventLoggingSchema {
    /// Forward telemetry and hide it from activity and usage.
    Hide,
    /// Answer locally without forwarding upstream.
    Block,
    /// Forward telemetry and display it like regular traffic.
    Show,
}

/// `[proxy.session_titles]` subtable.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SessionTitlesSchema {
    /// Read session titles from client transcripts (default `true`).
    enabled: Option<bool>,
    /// Column width of session title tags in the TUI activity pane (`6..=64`, default `18`).
    #[schemars(range(min = 6, max = 64))]
    width: Option<u16>,
    /// Absolute path to Claude Code's projects folder (default `~/.claude/projects`).
    projects_dir: Option<String>,
}

/// Client key access scope (`"full"`, `"read"`, or `"inference"`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ClientKeyScopeSchema {
    /// Proxy inference, read control API, CLIProxyAPI, and operational actions (default).
    Full,
    /// Proxy inference, read-only control API, and CLIProxyAPI.
    Read,
    /// Proxy inference forwarding only.
    Inference,
}

/// One named client key entry in `[[proxy.client_keys]]`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClientKeySchema {
    /// Display name for usage attribution and weekly limit tracking (1..=64 chars).
    name: String,
    /// Secret key value presented by the client.
    key: String,
    /// Access scope (`"full"`, `"read"`, or `"inference"`, default `"full"`).
    scope: Option<ClientKeyScopeSchema>,
    /// Optional weekly USD spending limit (`>= 0.01`, resets Monday 00:00 UTC).
    weekly_usd: Option<f64>,
}

/// One custom usage dimension entry in `[[proxy.usage_dimensions]]`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UsageDimensionSchema {
    /// Dimension name (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`).
    name: String,
    /// Non-reserved HTTP header name read for attribution and stripped before forwarding upstream.
    header: String,
}

/// Detail level for opt-in per-request logging (`proxy.log_level`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum LogLevelSchema {
    /// Do not write request log files.
    Off,
    /// Write metadata and redacted headers only.
    Headers,
    /// Write metadata, redacted headers, and capped bodies (default).
    Body,
}

/// Mode for the CLIProxyAPI-compatible usage API (`proxy.cliproxy_api`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum CliProxyApiSchema {
    /// Off (default).
    Off,
    /// Read-only observed quota synthesis under `/v0/management/*`.
    Read,
}

/// Fleet upstream proxy value: an `http://` proxy URL string or `false` to disable env fallback.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum UpstreamProxySchema {
    /// Explicit `false` disables fleet upstream proxying and ignores `HTTPS_PROXY` / `ALL_PROXY`.
    Disabled(bool),
    /// HTTP `CONNECT` proxy URL (`http://[user:pass@]host[:port]`).
    Url(String),
}

/// `sx.org` residential proxy mode (`"off"`, `"429"`, or `"always"`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum SxModeSchema {
    /// Disabled (preserves stored `api_key`).
    Off,
    /// Connect directly by default, and retry through `sx.org` after non-quota 429 responses.
    #[serde(rename = "429")]
    On429,
    /// Route all unrouted upstream requests through `sx.org`.
    Always,
}

/// `[sx]` table: optional `sx.org` residential proxy configuration.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SxSchema {
    /// `sx.org` API key (never returned in status or API replies).
    api_key: Option<String>,
    /// Routing policy (`"off"`, `"429"`, or `"always"`, default `"always"` when `api_key` is set).
    mode: Option<SxModeSchema>,
}

/// `[control]` table: optional TCP control API and static web dashboard listener.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ControlSchema {
    /// Enable the TCP control listener (default `false`).
    enabled: Option<bool>,
    /// Bind IP address (default `"127.0.0.1"`). Non-loopback addresses require `proxy.api_key` or `proxy.client_keys`.
    host: Option<String>,
    /// TCP port (`0..=65535`, `0` chooses an ephemeral port, default `3458`).
    port: Option<u16>,
}

/// `[proxy]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProxySchema {
    /// Proxy TCP port (`0..=65535`, `0` chooses an ephemeral port, default `3457`).
    port: Option<u16>,
    /// Bind IP address (default `"127.0.0.1"`).
    host: Option<String>,
    /// Default client wiring mode (`"mitm"` or `"base-url"`, default `"mitm"`).
    default_client_mode: Option<ClientModeSchema>,
    /// Never MITM-intercept the Codex host so desktop apps pass through untouched (default `false`).
    terminal_only: Option<bool>,
    /// Restrict intercepted TLS connections to HTTP/1.1 ALPN (default `false`).
    http1_only: Option<bool>,
    /// Maximum request body size in bytes (`0` for unlimited, default `67108864`).
    max_body_bytes: Option<u64>,
    /// Telemetry event-logging mode (`"hide"`, `"block"`, or `"show"`, default `"hide"`).
    event_logging: Option<EventLoggingSchema>,
    /// Forward `cookie`/`set-cookie` headers across pooled requests (default `false`).
    forward_cookies: Option<bool>,
    /// Strip overage and upgrade-path rate-limit headers on client replies (default `true`).
    strip_overage_headers: Option<bool>,
    /// Strip provider organization identifier headers on client replies (default `true`).
    strip_org_header: Option<bool>,
    /// Rewrite unified rate-limit headers on unpinned `< 400` replies to pool-wide headroom (default `false`).
    pool_quota_headers: Option<bool>,
    /// Upstream response-headers timeout in milliseconds (`1..=2147483647`, default `120000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    upstream_headers_timeout_ms: Option<i32>,
    /// Upstream response-body idle timeout in milliseconds (`1..=2147483647`, default `120000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    upstream_body_timeout_ms: Option<i32>,
    /// Maximum concurrent upstream connections per origin (`1..=4294967295`, default `256`).
    #[schemars(range(min = 1))]
    upstream_max_sockets: Option<u32>,
    /// Maximum requests queued for an upstream connection (`0` for no queue, default `64`).
    upstream_max_queue: Option<u32>,
    /// Upstream admission queue timeout in milliseconds (`1..=2147483647`, default `5000`).
    #[schemars(range(min = 1, max = 2_147_483_647))]
    upstream_queue_timeout_ms: Option<i32>,
    /// Session title discovery and display width settings.
    session_titles: Option<SessionTitlesSchema>,
    /// Seconds to drain in-flight requests on `SIGTERM` / `SIGINT` / `SIGHUP` (`0` = off, up to `86400`, default `0`).
    drain_timeout_seconds: Option<f64>,
    /// Optional operator key authenticating remote proxy and TCP control clients.
    api_key: Option<String>,
    /// Exempt unforwarded loopback requests from key authentication (default `true`).
    trust_loopback: Option<bool>,
    /// Named scoped client keys with optional weekly USD spend limits.
    client_keys: Option<Vec<ClientKeySchema>>,
    /// Custom request headers tracked for usage attribution and stripped upstream.
    usage_dimensions: Option<Vec<UsageDimensionSchema>>,
    /// Optional folder for per-request `.log` files (off by default).
    log_dir: Option<String>,
    /// Detail written to per-request log files (`"off"`, `"headers"`, or `"body"`, default `"body"`).
    log_level: Option<LogLevelSchema>,
    /// Per-direction request log body cap in bytes (`0` = unlimited, default `262144`).
    log_max_body_bytes: Option<u64>,
    /// Hours before expired request logs are removed (`0` = keep forever, default `72`).
    log_retention_hours: Option<u64>,
    /// CLIProxyAPI-compatible read-only usage API mode (`"off"` or `"read"`, default `"off"`).
    cliproxy_api: Option<CliProxyApiSchema>,
    /// Fleet HTTP `CONNECT` proxy URL (`http://[user:pass@]host[:port]`), or `false` to disable env fallback.
    upstream_proxy: Option<UpstreamProxySchema>,
    /// Comma-separated hostnames or domain suffixes that bypass `proxy.upstream_proxy`.
    no_proxy: Option<String>,
    /// Optional global custom Anthropic upstream base URL (with optional path prefix).
    upstream: Option<String>,
    /// Whether a custom global `proxy.upstream` preserves Anthropic message-thread state (default `false`).
    message_threads: Option<bool>,
    /// Synthesize unified rate-limit headers from probed third-party backend windows when absent (default `false`).
    synthesize_quota_headers: Option<bool>,
}

/// Account sort mode in the terminal dashboard.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum AccountSortSchema {
    /// Arranged display order (`accounts.<name>.display_order`, then store order).
    Arranged,
    /// Soonest 5-hour session reset first.
    SessionReset,
    /// Soonest shared weekly reset first.
    WeeklyReset,
    /// Soonest Sonnet weekly reset first.
    SonnetReset,
    /// Soonest Fable weekly reset first.
    FableReset,
}

/// `[display]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DisplaySchema {
    /// Show percentage alongside reset time inside quota bars when width fits (default `false`).
    quota_bar_percent: Option<bool>,
    /// Stretch a single-window quota bar across both bar columns (default `true`).
    quota_bar_stretch: Option<bool>,
    /// How accounts sort inside each TUI provider pane (default `"arranged"`).
    account_sort: Option<AccountSortSchema>,
}

/// Account end time: an ISO 8601 date/date-time string or positive epoch milliseconds.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum EndsAtSchema {
    /// ISO 8601 date (`YYYY-MM-DD`, local midnight) or date-time string.
    Text(String),
    /// Positive epoch milliseconds (`1..=8640000000000000`).
    EpochMs(i64),
}

/// A hard usage cap (`>= 0`), or a per-bucket table of caps.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
enum MaxUsageSchema {
    /// One cap applying to every quota bucket (`0` stops immediately, values above `1` cap overage).
    Single(f64),
    /// Per-bucket usage caps with an optional `default` fallback.
    ByBucket(MaxUsageTableSchema),
}

/// Per-bucket hard usage caps.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MaxUsageTableSchema {
    /// Fallback cap for buckets not listed individually.
    default: Option<f64>,
    /// Cap for the 5-hour session window.
    unified5h: Option<f64>,
    /// Cap for the shared 7-day weekly window.
    unified7d: Option<f64>,
    /// Cap for the Sonnet 7-day weekly window.
    unified7d_sonnet: Option<f64>,
    /// Cap for the Fable 7-day weekly window.
    unified7d_fable: Option<f64>,
    /// Cap for API-key token rate limits.
    tokens: Option<f64>,
    /// Cap for API-key request rate limits.
    requests: Option<f64>,
}

/// API credit / pay-as-you-go spend settings (`[accounts.<name>.credit]`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreditSchema {
    /// Optional positive monthly credit allowance in USD (e.g. `200` for `$200.00`).
    /// Omit to track monthly cycle spend in pay-as-you-go mode without a cap.
    amount: Option<f64>,
    /// Currency code (`"USD"`, default `"USD"`).
    currency: Option<String>,
    /// Optional anchor date (`YYYY-MM-DD`) whose day of month sets when the cycle
    /// renews at 00:00 UTC (defaults to the 1st of each UTC month).
    cycle_start: Option<String>,
    /// Optional Anthropic Admin API key (`sk-ant-admin...`) for authoritative cost-report reads.
    admin_key: Option<String>,
    /// Admin Cost Report refresh interval in minutes (`1..=1440`, default `15`).
    refresh_minutes: Option<u32>,
    /// Optional workspace scope for Admin Cost Report filtering: `"auto"` (use
    /// the workspace ID captured from this account's API responses), `"default"`
    /// (organization Default Workspace), or an explicit workspace ID (`wrkspc_...`).
    workspace_id: Option<String>,
}

/// `[accounts.<name>]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AccountSchema {
    /// Account priority: lower values are preferred first (default `0`).
    priority: Option<i32>,
    /// Optional TUI display order within the account's provider pane.
    display_order: Option<i32>,
    /// Per-account switch threshold override.
    switch_threshold: Option<SwitchThresholdSchema>,
    /// Deprecated per-account model patterns (prefer `[[rules]]`).
    models: Option<Vec<String>>,
    /// Per-account model allowlist patterns. When non-empty, this account only
    /// serves requests whose model matches at least one pattern.
    allowed_models: Option<Vec<String>>,
    /// When the operator expects this account to end (ranking only).
    ends_at: Option<EndsAtSchema>,
    /// Hard per-bucket usage cap (`>= 0`, or per-bucket table).
    max_usage: Option<MaxUsageSchema>,
    /// Hard monthly extra-usage spend cap in major currency units (`>= 0`).
    max_spend: Option<f64>,
    /// Allow paid extra-usage fallback when no included quota remains (default `false`).
    allow_extra_usage: Option<bool>,
    /// Prefer extra usage on this account ahead of metered API capacity (default `false`).
    prefer_extra_usage: Option<bool>,
    /// Allow automatic reset redemption to spend this account's banked resets (default `true`).
    auto_redeem_reset: Option<bool>,
    /// Per-account egress proxy URL (`http://`, `socks4://`, `socks4a://`, `socks5://`, or `socks5h://`).
    routing: Option<String>,
    /// Optional per-account custom Anthropic-compatible upstream base URL.
    upstream: Option<String>,
    /// Exact requested-to-upstream model ID rewrite map.
    model_map: Option<std::collections::BTreeMap<String, String>>,
    /// Request body fields to drop (`field`, `cache_control.<subfield>`, or `content.<block_type>`).
    strip_request_fields: Option<Vec<String>>,
    /// Whether this account's custom upstream preserves Anthropic message-thread state (default `false`).
    message_threads: Option<bool>,
    /// Prepaid API credit tracking settings (direct Anthropic API-key accounts with no `upstream` only).
    credit: Option<CreditSchema>,
    /// External credentials file path (`~/.claude/.credentials.json` or `~/.codex/auth.json`) synced automatically into this account.
    import_from: Option<String>,
}

/// Provider filter value.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ProviderSchema {
    /// Anthropic Claude subscription accounts.
    Anthropic,
    /// OpenAI Codex subscription accounts.
    Codex,
}

/// `when` filter inside a profile or standing rule.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WhenSchema {
    /// Optional provider filter (`"anthropic"` or `"codex"`).
    provider: Option<ProviderSchema>,
    /// Model glob patterns (empty matches every model).
    models: Option<Vec<String>>,
}

/// `accounts` selection inside a profile or standing rule.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AccountChoiceSchema {
    /// Soft pin: prefer these accounts in order before other pool accounts.
    prefer: Option<Vec<String>>,
    /// Hard pin or standing route: restrict matching requests to these accounts.
    only: Option<Vec<String>>,
}

/// `model` constraint inside a profile or standing rule.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ModelChoiceSchema {
    /// Allow only matching models (requires `when.provider` on standing rules).
    only: Option<Vec<String>>,
    /// Block matching models.
    never: Option<Vec<String>>,
}

/// Other-session policy on a reservation.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ReserveOthersSchema {
    /// Other sessions never use the reserved account for the reserved models.
    Never,
    /// Other sessions may overflow onto the reserved account only if no other account can serve.
    Overflow,
}

/// `reserve` block inside `[profiles.<name>]`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReserveSchema {
    /// Account name reserved by this profile.
    account: String,
    /// Model patterns covered by the reservation (defaults to `when.models` or whole account).
    models: Option<Vec<String>>,
    /// Policy for other sessions (`"never"` or `"overflow"`, default `"never"`).
    others: Option<ReserveOthersSchema>,
    /// Keep the reservation active even with zero running launches (default `false`).
    permanent: Option<bool>,
}

/// Behavior when selected accounts are unavailable.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum OnUnavailableSchema {
    /// Fail immediately.
    Fail,
    /// Fall back to the rest of the pool (soft pins and reservations only).
    Pool,
    /// Hold until an eligible account becomes available.
    Wait,
}

/// Lifetime trigger for a profile launch.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ProfileUntilSchema {
    /// End when the launched client exits (default).
    Exit,
    /// Persist until explicitly cleared.
    Cleared,
}

/// `[profiles.<name>]` table.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProfileSchema {
    /// Request filter (`provider` and/or `models`).
    when: Option<WhenSchema>,
    /// Account preference or restriction.
    accounts: Option<AccountChoiceSchema>,
    /// Model allowlist or blocklist.
    model: Option<ModelChoiceSchema>,
    /// Shared profile account reservation.
    reserve: Option<ReserveSchema>,
    /// Unavailable-account behavior (`"fail"`, `"pool"`, or `"wait"`).
    on_unavailable: Option<OnUnavailableSchema>,
    /// Time limit such as `"2h"`, `"30m"`, or `"7d"`.
    #[serde(rename = "for")]
    for_duration: Option<String>,
    /// Explicit ending policy (`"exit"` or `"cleared"`, default `"exit"`).
    until: Option<ProfileUntilSchema>,
}

/// Weekly quota bucket override on a standing rule.
#[derive(Debug, Serialize, JsonSchema)]
enum BucketSchema {
    /// Fable weekly quota bucket.
    #[serde(rename = "unified7d_fable")]
    Unified7dFable,
    /// Sonnet weekly quota bucket.
    #[serde(rename = "unified7d_sonnet")]
    Unified7dSonnet,
    /// Shared weekly quota bucket.
    #[serde(rename = "unified7d")]
    Unified7d,
}

/// Standing rule display color in the terminal dashboard.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum RouteColorSchema {
    /// Red marker tint.
    Red,
    /// Green marker tint.
    Green,
    /// Yellow marker tint.
    Yellow,
    /// Blue marker tint.
    Blue,
    /// Magenta marker tint.
    Magenta,
    /// Cyan marker tint.
    Cyan,
}

/// `[[rules]]` standing rule entry.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StandingRuleSchema {
    /// Unique rule name (defaults to `route-<n>`).
    name: Option<String>,
    /// Request filter (`provider` and/or `models`).
    when: Option<WhenSchema>,
    /// Account preference or restriction.
    accounts: Option<AccountChoiceSchema>,
    /// Model allowlist or blocklist.
    model: Option<ModelChoiceSchema>,
    /// Weekly quota bucket override.
    bucket: Option<BucketSchema>,
    /// Unavailable-account behavior (`"fail"`, `"pool"`, or `"wait"`).
    on_unavailable: Option<OnUnavailableSchema>,
    /// Optional marker color in the terminal dashboard.
    color: Option<RouteColorSchema>,
}

/// `[test]` table (accepted only when `testing = true`).
#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TestSchema {
    /// Override origin for Anthropic model requests.
    upstream: Option<String>,
    /// Override origin for Codex model requests.
    codex_upstream: Option<String>,
    /// Override origin for `callback.net` cross-machine token sync.
    callback_upstream: Option<String>,
    /// Override origin for `sx.org` REST API calls in tests.
    sx_api_base: Option<String>,
    /// Override origin for Anthropic Admin API cost-report calls in tests.
    cost_report_upstream: Option<String>,
    /// Allow forwarding and `CONNECT` tunnels to loopback addresses (default `false`).
    allow_loopback: Option<bool>,
    /// Override endpoint for Anthropic OAuth token exchange and refresh.
    token_endpoint: Option<String>,
    /// Override endpoint for Codex OAuth token exchange and refresh.
    codex_token_endpoint: Option<String>,
    /// Absolute path to a state seed file for empty state directories.
    seed: Option<String>,
    /// Absolute path to a test keychain helper binary.
    keychain_binary: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::keys::KEYS;

    fn resolve<'a>(root: &'a Value, node: &'a Value) -> &'a Value {
        if let Some(reference) = node.get("$ref").and_then(Value::as_str)
            && let Some(name) = reference.strip_prefix("#/$defs/")
            && let Some(target) = root.get("$defs").and_then(|defs| defs.get(name))
        {
            return target;
        }
        node
    }

    fn descend<'a>(root: &'a Value, node: &'a Value, segment: &str) -> Option<&'a Value> {
        let node = resolve(root, node);
        if segment == "*"
            && let Some(additional) = node.get("additionalProperties")
            && additional.is_object()
        {
            return Some(additional);
        }
        if let Some(props) = node.get("properties").and_then(Value::as_object)
            && let Some(next) = props.get(segment)
        {
            return Some(next);
        }
        if let Some(items) = node.get("items") {
            return descend(root, items, segment);
        }
        for combiner in ["anyOf", "oneOf"] {
            if let Some(branches) = node.get(combiner).and_then(Value::as_array) {
                for branch in branches {
                    if let Some(found) = descend(root, branch, segment) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    #[test]
    fn schema_covers_every_key_in_the_keys_table() {
        let text = json_schema();
        assert!(text.ends_with('\n'));
        let root: Value = serde_json::from_str(&text).unwrap();
        assert!(root.get("$schema").is_some(), "missing $schema");
        assert_eq!(
            root.get("title").and_then(Value::as_str),
            Some("Tug Configuration")
        );
        for key in KEYS {
            let mut cursor = &root;
            for segment in key.path.split('.') {
                cursor = descend(&root, cursor, segment).unwrap_or_else(|| {
                    panic!(
                        "schema is missing `{}` (failed at segment `{segment}`)",
                        key.path
                    )
                });
            }
        }
    }
}
