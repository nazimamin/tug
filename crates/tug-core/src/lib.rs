//! Live account pool, request routing orchestration, token lifecycle, and outbound networking.
//!
//! `tug-core` holds the running state of every pooled account behind a single mutex, applies pure
//! routing and quota decisions from `tug-domain`, manages OAuth refresh and sign-in flows, tracks
//! sessions and launches, runs background maintenance jobs, and publishes ordered events and
//! persistence requests.
//!
//! # Request lifecycle
//!
//! For each pooled client request, the proxy opens a [`Flight`] through [`Core::open`] rather than
//! calling `tug-domain` directly:
//!
//! 1. [`Flight::next`] selects an account, verifies its token, acquires an admission slot, and
//!    waits when the pool asks the request to hold.
//! 2. The proxy sends the request using the returned [`Lease`] and reports the response head with
//!    [`Flight::head`].
//! 3. Calling [`Flight::end`] and dropping the flight records final usage and releases the slot.
//!
//! The binary wiring constructs [`Core`] from plain snapshot values via [`Core::start`] and drains
//! the returned [`Save`] channel into `tug-store`.
//!
//! # Token refresh, control API, and sign-in
//!
//! - Tokens approaching expiration or rejected with `401` are refreshed in a detached task that
//!   survives client disconnects. Refreshed credentials are written to disk before any request uses
//!   them.
//! - The control API inspects state through [`Core::server`], [`Core::accounts`],
//!   [`Core::account`], [`Core::sessions`], [`Core::quota`], and [`Core::settings`]. Mutations go
//!   through [`Core::add_account`], [`Core::command`], [`Core::register_launch`], and
//!   [`Core::end_launch`], each waiting for store acknowledgment before taking effect.
//! - [`Core::reload`] reloads the configuration file on demand, and [`Core::edit`] applies
//!   comment-preserving edits before activating them.
//! - Browser and credential-import sign-ins run inside the core via [`Core::start_sign_in`],
//!   [`Core::submit_code`], [`Core::sign_in`], and [`Core::cancel_sign_in`].
//!
//! # Background jobs and outbound networking
//!
//! Background tasks run until [`Core::shutdown`], covering periodic pool upkeep, session title
//! discovery, configuration watching, quota probing, keep-warm scheduling, API credit monitoring,
//! external credential sync, cross-machine sync, and the Tokio runtime stall watchdog.
//!
//! Outbound HTTP, TLS, and proxy tunneling live exclusively in [`net`], accessed through
//! [`Core::net`]. Because [`Flight`] never touches a socket, request routing and retry loops can
//! be tested deterministically on a paused clock without network I/O.
//!
//! # Crate invariants
//!
//! - Never hold the pool mutex across an `.await`.
//! - Read time exclusively from the injected [`Now`] clock.
//! - Write to disk only via [`Save`] messages or off-thread `tug-config` file edits.
//! - Open outbound sockets only inside [`net`], and bind listeners only on loopback during OAuth
//!   sign-in callbacks.
//! - Never include tokens, API keys, email addresses, or message text in logs, errors, events, or
//!   `Debug` output.
//!
//! # Example
//!
//! Driving a pooled request through [`Flight`]:
//!
//! ```no_run
//! # async fn example(core: tug_core::Core, facts: tug_providers::RequestFacts) {
//! use tug_core::{After, End, Head, Step};
//! use tug_providers::PathClass;
//!
//! let mut flight = core.open(&facts, PathClass::Completion, None);
//! loop {
//!     let lease = match flight.next().await {
//!         Step::Send(lease) => lease,
//!         Step::Answer(_reply) => break, // pool-generated response
//!         Step::HeldFull { .. } => break, // 503: hold queue full
//!     };
//!     // Send upstream using `lease.token()`, then report the response head.
//!     let head = Head::TransportFailed { transient: false };
//!     match flight.head(lease, head) {
//!         After::Again => continue,
//!         After::Relay
//!         | After::Answer(_)
//!         | After::OnClientCredential
//!         | After::Cut
//!         | After::Done => break,
//!     }
//! }
//! flight.end(End::ClientLeft { usage: None });
//! drop(flight);
//! # }
//! ```

mod advice;
mod api_call;
mod auth;
mod client_usage;
mod cliproxy;
mod core;
mod credit;
mod drain;
mod error;
mod event;
mod flight;
mod import_sync;
mod jobs;
mod launch;
mod login;
pub mod net;
mod queue;
mod resets;
mod rules_config;
mod save;
mod session;
mod sign_in;
mod sx;
mod sync;
#[cfg(test)]
mod testing;
mod time;
mod view;
mod wait;

pub use crate::advice::AdviceDeclineOutcome;
pub use crate::api_call::{ApiCallInput, ApiCallOutcome};
pub use crate::auth::{
    API_KEY_HEADER, AuthVerdict, ClientKeyEntry, ConnectAuth, KeyRing, ProxyAuth,
    ResolvedDimension, has_forwarding_headers, is_local_host_header, is_local_origin_header,
    is_loopback_ip, is_reserved_dimension_header, loopback_exempt, parse_proxy_authorization,
};
pub use crate::client_usage::{
    CLIENT_USAGE_BODY_VERSION, ClientLimitView, ClientUsageRowView, ClientsUsageView,
    DimensionUsageView, RequestAttribution, UsageCounters, WindowedUsage, current_week_bounds,
    extract_usage_dimensions, sanitize_dimension_value,
};
pub use crate::cliproxy::{CliProxyAuthFilesQuery, CliProxyReply};
pub use crate::core::{Core, Running, Start};
pub use crate::credit::{
    CreditErrorView, CreditIncomplete, CreditSource, CreditUnpricedModel, CreditView,
};
pub use crate::drain::{DrainGuard, DrainState, DrainStatus};
pub use error::Error;
pub use event::{Event, EventId, REPLAY_CAPACITY, Replay, RunId, SharedStr, Stamped, Subscription};
pub use flight::{After, End, Flight, Lease, Step};
pub use jobs::prober::{AccountProbeView, ProbeState, ProbeStatusView};
pub use jobs::warmer::{
    AccountWarmupView, WARMUP_TIMEOUT, WarmupMode, WarmupRunner, WarmupSpec, WarmupState,
    WarmupStatusView,
};
pub use launch::{
    Client, Exit, Launch, LaunchId, LaunchRuleEnd, LaunchRuleSpec, LaunchToken, NewLaunch,
    Registered,
};
pub use login::{Credential, Source};
pub use net::{RoutingCheck, join_base_path};
pub use queue::edit::{Edited, SettingsEdit};
pub use queue::{
    AddAccount, AddedRule, CordonOutcome, NewRule, Outcome, ReleaseOutcome, Reloaded, RulesChanged,
};
pub use resets::{
    AccountResetDetailsView, AccountResetsView, ManualRedeemOutcome, RedeemOutcomeKind,
    ResetGrantKind, ResetGrantView, ResetReadOutcome, ResetsSnapshotView,
};
pub use save::{
    Ack, DecisionSave, NotSaved, PassedOverSave, PruneSave, Save, SaveGate, SessionSave, UsageSave,
};
pub use session::Totals;
pub use sign_in::{
    Failure, Imported, Links, Method, NewSignIn, SignInEnd, SignInId, SignInRouting, SignInStep,
    SignInView, SignedIn, Stage, Started, adopted_name,
};
pub use sx::{SxBalance, SxManager, SxStatus};
pub use sync::{
    CALLBACK_CLIENT_ID, CALLBACK_DEFAULT_BASE, CALLBACK_SCOPE, CallbackLoginState,
    CallbackLoginView, CallbackLogoutView, CallbackStatusView, CallbackSyncReport,
    CallbackSyncSummary, CallbackToken, CallbackUser, SyncTimings,
};
pub use time::{Now, system_time, tokio_time};
pub use tug_config::{
    AccountChoiceConfig, AccountSort, CliProxyApiMode, ClientKeyScope, ClientMode, ConfigSecret,
    ControlConfig, CreditConfig, DisplayConfig, Error as ConfigError, EventLogging, LogLevel,
    MAX_SESSION_TITLES_WIDTH, MIN_SESSION_TITLES_WIDTH, PROBE_MAX_SECONDS, PROBE_MIN_SECONDS,
    Place, ProxyConfig, ReservationConfig, ResolvedUpstreamProxy, ResolvedWarmupSchedule,
    RouteColor, RoutingScheme, RoutingUrl, StandingRuleConfig, SxConfig, SxMode, ThresholdEdit,
    ThresholdKey, UpstreamProxySetting, UpstreamProxySource, UpstreamUrl, ValueSource,
    WARMUP_MAX_SECONDS, WARMUP_MIN_SECONDS, WarmupSchedule, WarmupScheduleMode, WhenConfig,
    create_rolling_warmup_schedule, is_clear_word, is_self_proxy, local_timezone_name,
    mask_routing_url, parse_ends_at_str, validate_warmup_schedule,
};
pub use tug_domain::{
    AccountChoice, AccountId, AccountName, AdaptiveConfig, AdaptiveScoring, AdaptiveStatRow,
    AdviceReason, AdviceRecommendation, AdviceVia, AdvisorEligibility, AffinitySnapshot,
    ApiRateLimit, AuthKind, AutoRedeemStanding, CodexRedeemPolicy, Command, DistributionMode,
    ExpiryRoutingSettings, FallbackTier, Head, MessageId, Model, ModelChoice, ModelPattern,
    NoticeState, OnUnavailable, PoolQuotaReadings, ProfileName, Provider, Readings, RecentModel,
    Reply, Reservation, ReserveOthers, Role, Rule, RuleColor, RuleEnd, RuleEndReason, RuleHolder,
    RuleId, RuleName, RuleScope, SessionAdviceConfig, SessionAdviceOutcome, SessionId,
    StopHookAction, Text, Time, When,
};
pub use tug_providers::{AccessToken, BackendQuota, BackendQuotaWindow, BackendQuotaWindows};
pub use view::forecast::FleetTimelineView;
pub use view::quota::{AccountQuota, BucketSource, PoolBucket, PoolQuota, QuotaBucket, QuotaView};
pub use view::rules::{ReservationView, RouteAccountPreview, RoutePreview, RuleView};
pub use view::session::{ModelView, SessionView};
pub use view::settings::SettingsView;
pub use view::{AccountView, CompactStatusView, CurrentView, LoginView, NextView, ServerView};
