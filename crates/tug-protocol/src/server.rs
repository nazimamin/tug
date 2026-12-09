//! Server status, proxy endpoint details, and graceful drain control
//! (`GET /v1/server`, `POST /v1/server/drain`, `POST /v1/server/undrain`).

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use crate::account::AccountRef;
use crate::callback::CallbackSyncSummary;
use crate::clients::ClientLimitStatus;
use crate::common::{ClientMode, Family, Provider};
use crate::open::open_enum;
use crate::probe::{FleetForecast, FleetTimeline, ProbeStatus};
use crate::settings::{
    AdaptiveScoring, ClientKeyScope, DistributionMode, ExpiryRoutingSettings, SxStatus, Thresholds,
    UpstreamProxyStatus,
};
use crate::text::Text;
use crate::time::Timestamp;
use crate::warmup::WarmupStatus;

/// Response body of `GET /v1/server` describing the running server, proxy
/// listener, current accounts, runtime counters, and background subsystems.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ServerState {
    /// Server binary version string (for example `0.1.0`).
    pub version: Text,
    /// Revision of the `/v1` API served ([`API_REVISION`](crate::API_REVISION)
    /// of the server's `tug-protocol`).
    pub api_revision: u32,
    /// Feature capability identifiers supported by this server (such as
    /// `"accounts.add"` and `"launches"`). Clients check capabilities before
    /// relying on optional routes.
    pub capabilities: Vec<Text>,
    /// Server process ID.
    pub pid: u32,
    /// Timestamp when the server started.
    pub started_at: Timestamp,
    /// Run identifier prefix for every event ID emitted during this server
    /// lifetime. Changes on each restart.
    pub run: Text,
    /// Whether `testing = true` is set in `config.toml`.
    pub testing: bool,
    /// Proxy listener configuration for launched clients.
    pub proxy: ProxyState,
    /// Current default account for each provider.
    pub current: Vec<CurrentAccount>,
    /// Live request, connection, and persistence counters.
    pub counts: Counts,
    /// Validation error explaining why `config.toml` on disk could not be
    /// applied on reload, if any.
    pub config_fault: Option<Text>,
    /// Active pool switch thresholds. Always contains the `default` entry.
    pub thresholds: Thresholds,
    /// Next account that would serve each model family: one entry for `opus`
    /// (representing models governed by the shared weekly bucket) and one for
    /// `fable` once any account holds a Fable reading.
    pub next: Vec<NextAccount>,
    /// Most recent advisor model that narrowed eligible accounts, per provider.
    pub narrowing: Vec<Narrowing>,
    /// Known and active client session counts.
    pub sessions: SessionCounts,
    /// ID of the last event reflected in this state snapshot.
    pub last_event: Text,
    /// Number of runtime event-loop stalls detected by the watchdog since start.
    #[serde(default)]
    pub stall_count: u64,
    /// Longest runtime scheduling lag recorded by the watchdog since start, in
    /// milliseconds.
    #[serde(default)]
    pub max_lag_ms: u64,
    /// Background and on-demand quota prober status (present from revision 8).
    #[serde(default)]
    pub probe: Option<ProbeStatus>,
    /// Fleet-wide outage forecast from stored quota history, when available.
    #[serde(default)]
    pub fleet_forecast: Option<FleetForecast>,
    /// Week-ahead fleet simulation timeline (1.0x and 1.25x load), when
    /// available.
    #[serde(default)]
    pub fleet_timeline: Option<FleetTimeline>,
    /// Live `pool.compact_before_switch` settings and prompt count.
    #[serde(default)]
    pub compact_before_switch: Option<CompactStatus>,
    /// Active session distribution mode (`off`, `even`, `adaptive`, or `load`).
    #[serde(default)]
    pub distribute_mode: DistributionMode,
    /// Conversations currently draining pre-flip affinity after distribution
    /// was turned off.
    #[serde(default)]
    pub draining_count: u32,
    /// Per-account adaptive distribution scoring breakdown when
    /// `distribute_mode` is `adaptive` (empty in other modes).
    #[serde(default)]
    pub adaptive: Vec<AdaptiveAccountStats>,
    /// Active expiry-aware pressure routing configuration.
    #[serde(default)]
    pub expiry_routing: Option<ExpiryRoutingSettings>,
    /// Background and on-demand keep-warm scheduler status.
    #[serde(default)]
    pub warmup: Option<WarmupStatus>,
    /// Summary of cross-machine `callback.net` OAuth token sync.
    #[serde(default)]
    pub callback_sync: Option<CallbackSyncSummary>,
    /// Graceful proxy drain state (`draining`, `since`, `in_flight`).
    #[serde(default)]
    pub drain: DrainStatus,
    /// Startup-configured `proxy.drain_timeout_seconds`, or `None` when disabled.
    #[serde(default)]
    pub drain_timeout_seconds: Option<f64>,
    /// Weekly USD spending status for each client key with a weekly cap.
    #[serde(default)]
    pub client_limits: Vec<ClientLimitStatus>,
    /// Authenticated caller identity and refused actions (used by UIs such as
    /// the web dashboard to gate controls).
    #[serde(default)]
    pub caller: Option<CallerInfo>,
    /// URL of the optional TCP control listener (for example
    /// `http://127.0.0.1:3458`), or `None` when disabled.
    #[serde(default)]
    pub control_url: Option<Text>,
    /// Highest consecutive failed completion count among active sessions.
    #[serde(default)]
    pub starved_max: u32,
    /// Effective resolved fleet upstream proxy (never exposes proxy passwords).
    #[serde(default)]
    pub upstream_proxy: Option<UpstreamProxyStatus>,
    /// Live `sx.org` residential proxy status (never exposes API keys).
    #[serde(default)]
    pub sx: Option<SxStatus>,
}

open_enum! {
    /// Authentication role of the caller invoking the control API.
    pub enum CallerKind {
        /// Operator API key, trusted loopback without a client key, or local
        /// Unix socket connection.
        Operator = "operator",
        /// Named client key with restricted scope.
        Client = "client",
    }
    /// An unrecognized caller kind sent by a newer server.
    Unknown
}

/// Caller identity and access scope reported by `GET /v1/server`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CallerInfo {
    /// Whether the caller authenticated as an operator or a named client key.
    pub kind: CallerKind,
    /// Client key name when `kind` is `client`, or `None` for an operator.
    pub client: Option<Text>,
    /// Effective scope for a named client key, or `None` for an operator.
    pub scope: Option<ClientKeyScope>,
    /// Control actions refused to this caller, for UI capability gating.
    pub refused: Vec<Text>,
}

/// Graceful proxy drain state returned by `GET /v1/server`,
/// `POST /v1/server/drain`, and `POST /v1/server/undrain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DrainStatus {
    /// Whether the proxy is rejecting new requests with HTTP 503 while
    /// in-flight requests finish.
    pub draining: bool,
    /// When drain mode started, or `None` when serving normally.
    pub since: Option<Timestamp>,
    /// Proxy requests currently in flight.
    pub in_flight: u32,
}

/// Response body of `POST /v1/server/drain` and `POST /v1/server/undrain`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DrainReply {
    /// Resulting drain state.
    pub drain: DrainStatus,
    /// ID of the last event reflected in this reply.
    pub last_event: Text,
}

/// Per-account adaptive distribution scoring breakdown included in
/// `GET /v1/server`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AdaptiveAccountStats {
    /// Account ID.
    pub account: u64,
    /// Account provider.
    pub provider: Provider,
    /// Requested weekly bucket key (`unified7d`, `unified7dFable`, or
    /// `unified7dSonnet`).
    pub bucket: Text,
    /// Tighter governing window key that determined `utilization`.
    pub window: Text,
    /// Whether this account is in the competing top-priority tier.
    pub competing: bool,
    /// Active conversations currently pinned to this account.
    pub sessions: u32,
    /// Requests currently in flight on this account.
    pub in_flight: u32,
    /// Governing window utilization, or `None` when unknown.
    pub utilization: Option<f64>,
    /// Remaining headroom below this account's switch threshold.
    pub headroom: f64,
    /// Effective switch threshold for `bucket`.
    pub threshold: f64,
    /// Mapped relative subscription capacity weight, or `None` when unmapped.
    pub plan_weight: Option<u32>,
    /// Adaptive headroom taper reserve fraction.
    pub reserve: f64,
    /// Learned adaptive (AIMD) concurrency cap.
    pub conc_cap: f64,
    /// Active adaptive scoring strategy (`burndown` or `pressure`).
    pub scoring: AdaptiveScoring,
    /// Expiry placement pressure when `scoring` is `pressure`.
    pub placement_pressure: Option<f64>,
    /// 5-hour headroom scaling factor when `scoring` is `pressure` and enabled.
    pub five_hour_factor: Option<f64>,
    /// Combined candidate placement score (higher wins).
    pub score: f64,
    /// Normalized share (`score / total_score`), or `None` when total is `<= 0`.
    pub weight: Option<f64>,
    /// Whether this account would win the next placement.
    pub next: bool,
}

/// Live `pool.compact_before_switch` configuration and counter.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CompactStatus {
    /// Whether `compact_before_switch` is currently enabled.
    pub enabled: bool,
    /// Margin below switch threshold in `(0, 1)`.
    pub margin: f64,
    /// Minimum request body length in bytes required to trigger compaction.
    pub min_body_bytes: u64,
    /// Per-conversation cooldown in seconds.
    pub cooldown_seconds: u64,
    /// Number of compaction HTTP 400 replies issued since server start.
    pub asked: u64,
}

/// Proxy listener details needed by launched clients (`tug claude` and
/// `tug codex`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ProxyState {
    /// Address the proxy listens on (for example `"127.0.0.1:3457"`).
    #[cfg_attr(feature = "openapi", schema(value_type = String, example = "127.0.0.1:3457"))]
    pub address: SocketAddr,
    /// Default connection mode used when a launcher specifies none.
    pub default_client_mode: ClientMode,
    /// Maximum seconds a request may be held waiting for an account (`0` when
    /// holding is disabled). Client timeouts should exceed this value.
    pub hold_seconds: u64,
    /// Filesystem path to the local CA certificate (`ca.pem`) trusted in MITM
    /// mode. Kept as a raw `String` rather than [`Text`] so callers forward
    /// the path verbatim without sanitization altering valid path characters.
    pub authority_certificate: String,
    /// Timestamp after which a server restart generates a renewed CA
    /// certificate chain.
    pub authority_renews_from: Timestamp,
}

/// Current default account serving unpinned traffic for one provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CurrentAccount {
    /// Provider.
    pub provider: Provider,
    /// Current account, or `None` if the provider has none.
    pub account: Option<AccountRef>,
    /// Whether this account was explicitly chosen via `tug switch` rather than
    /// automatic pool ranking.
    pub chosen: bool,
}

/// Live request, connection, and persistence health counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Counts {
    /// Total accounts in the pool.
    pub accounts: u32,
    /// Proxy requests currently in flight.
    pub requests_in_flight: u32,
    /// Requests currently held waiting for an available account.
    pub requests_held: u32,
    /// Active upstream connections.
    pub upstream_active: u32,
    /// Requests queued for an upstream connection slot.
    pub upstream_queued: u32,
    /// State change records dropped since start because the server's channel
    /// to the store was full.
    pub dropped_records: u64,
    /// State change records dropped by the store since start because its disk
    /// writer queue was full.
    pub store_dropped_records: u64,
    /// State change records lost since start because disk persistence failed
    /// or the store writer stopped.
    pub store_failed_records: u64,
    /// Accounts whose renewed tokens are active in memory but not yet written
    /// to disk.
    pub credentials_unsaved: u32,
}

/// Account that would serve the next request for a given provider and model
/// family.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NextAccount {
    /// Provider.
    pub provider: Provider,
    /// Model family.
    pub family: Family,
    /// Selected account, or `None` if no account can currently serve this family.
    pub account: Option<AccountRef>,
}

/// Most recent advisor-model eligibility narrowing observed for a provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Narrowing {
    /// Provider.
    pub provider: Provider,
    /// Advisor model that narrowed the eligible candidate set.
    pub model: Text,
    /// Number of accounts able to serve the advisor model.
    pub eligible: u32,
    /// Total accounts evaluated.
    pub of: u32,
    /// Timestamp when this narrowing was observed.
    pub at: Timestamp,
}

/// Known and active client session totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionCounts {
    /// Total client sessions remembered in memory.
    pub known: u32,
    /// Sessions with an in-flight request or activity within the last two
    /// minutes.
    pub active: u32,
}
