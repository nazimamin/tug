//! Wire types for Tug's `/v1` control API.
//!
//! Both the server (`tug-api`) and its clients (`tug-client`, the CLI, and the
//! terminal dashboard) exchange these JSON types over HTTP/1.1 on the local
//! Unix socket or an optional TCP control listener.
//!
//! This crate contains data types and lightweight validation helpers only. It
//! performs no network or filesystem I/O and has no dependencies on other
//! workspace crates, keeping the wire contract independent of internal core
//! and domain refactoring. [`SocketPathTooLong::check`] enforces the platform
//! Unix socket path limit so servers and clients reject oversized paths with
//! the same error.
//!
//! ## Wire conventions
//!
//! - **Timestamps and IDs**: Every instant uses [`Timestamp`], formatted as
//!   UTC RFC 3339 with millisecond precision. Numeric IDs stay below `2^53` so
//!   JavaScript clients read them without losing precision.
//! - **Additive evolution**: Changes within `/v1` are strictly additive.
//!   Readers ignore unknown fields, [`API_REVISION`] tracks schema additions,
//!   and consumers check [`ServerState::capabilities`] to discover what a
//!   server supports.
//! - **Open response enums, closed request enums**: Every enum returned in a
//!   response or event deserializes unrecognized wire values as its `Unknown`
//!   variant (for example [`ErrorCode::Unknown`] or [`Family::Unknown`]) so
//!   older clients keep working against newer servers. Tagged enums with
//!   payloads (such as [`AccountState`] and [`EventKind`]) likewise fall back
//!   to `Unknown` and discard unrecognized fields. Each open string enum
//!   exposes its known variants via `KNOWN` and its wire string via `as_str`.
//!   Request-only enums such as [`SettingsEdit`] stay closed so the server
//!   rejects unknown operations.
//! - **Typed status codes**: Reasons, states, and outcomes are always modeled
//!   as enums rather than free-form strings.
//! - **Base schema and defaults**: Revision 3 is the base `/v1` schema. Every
//!   base response field is always serialized (including `null`, except
//!   [`Problem::detail`]). Fields added after revision 3 carry
//!   `#[serde(default)]` so newer readers can decode replies from older
//!   servers.
//! - **Secrets are write-only**: Account credentials are submitted on write
//!   routes and never returned. Sensitive strings use [`Secret`], whose `Debug`
//!   implementation prints `[redacted]`. The only bearer token returned in a
//!   reply is a new launch token in [`Launch`], returned once on creation.
//! - **Terminal-safe text**: Display strings in responses use [`Text`], which
//!   strips terminal escape sequences and control, format, or private-use
//!   characters at deserialization time. The single raw `String` exception in
//!   responses is [`ProxyState::authority_certificate`], a filesystem path that
//!   callers forward verbatim, plus raw upstream response bodies in
//!   [`ApiCallResponse`]. Request strings remain `String` because the server
//!   validates them directly.
//! - **Flattened tags**: Tagged sub-objects sit alongside their parent fields
//!   rather than inside a nested object of the same name (for example
//!   `{"id":7,"renewed":false,"state":"waiting","gives_up_at":"2026-11-28T09:32:00.000Z"}`).
//! - **Structured errors**: Every non-2xx reply is a [`Problem`] document
//!   (RFC 9457) whose [`ErrorCode`] clients match on programmatically.
//!
//! ## Feature flags
//!
//! - `openapi` (off by default): derives `utoipa::ToSchema` for every wire
//!   type so `tug-api` can generate `schemas/openapi.json`.
//!
//! ## Example
//!
//! Registering a launch with `tug claude` returns a one-time launch token, and
//! any API refusal decodes into a typed [`Problem`]:
//!
//! ```
//! use tug_protocol::{Client, ClientMode, ErrorCode, Launch, NewLaunch, Problem};
//!
//! let new = NewLaunch {
//!     client: Client::ClaudeCode,
//!     cwd: "/work/tug".to_owned(),
//!     pid: 4242,
//!     mode: ClientMode::Mitm,
//!     claude_config_dir: None,
//!     profile: None,
//!     rule: None,
//! };
//! assert_eq!(
//!     serde_json::to_string(&new)?,
//!     r#"{"client":"claude-code","cwd":"/work/tug","pid":4242,"mode":"mitm","claude_config_dir":null}"#,
//! );
//!
//! let launch: Launch = serde_json::from_str(r#"{"id":1795858200000,"token":"5e1f"}"#)?;
//! assert_eq!(launch.token.expose(), "5e1f");
//! assert_eq!(format!("{launch:?}"), "Launch { id: 1795858200000, token: [redacted] }");
//!
//! let problem: Problem = serde_json::from_str(
//!     r#"{"status":404,"code":"unknown_launch","title":"no launch has this ID"}"#,
//! )?;
//! assert_eq!(problem.code, ErrorCode::UnknownLaunch);
//! # Ok::<(), serde_json::Error>(())
//! ```

mod account;
mod advice;
mod api_call;
mod callback;
mod clients;
mod common;
mod error;
mod event;
mod launch;
mod open;
mod probe;
mod problem;
mod quota;
mod resets;
mod rules;
mod server;
mod session;
mod settings;
mod sign_in;
mod socket;
mod text;
mod time;
mod usage;
mod warmup;

pub use account::{
    Account, AccountCredit, AccountErrorCode, AccountList, AccountRef, AccountRemoved,
    AccountState, AddAccount, ApiQuota, AuthKind, BackendQuota, BackendQuotaWindow,
    BackendQuotaWindows, CannotServe, CheckRoutingReply, CheckRoutingRequest, CodexBucket,
    CodexModelLimit, Cordoned, CreditError, CreditIncomplete, CreditSource, CreditUnpricedModel,
    CreditsHold, CreditsReason, Entitlement, FallbackTier, FamilyServes, Identity, Login,
    ModelDenial, NewCredential, NewIdentity, NewPlan, Plan, Quota, QuotaVerdict, QuotaWindow,
    RecentModel, Released, RenameAccount, ReplaceCredential, ResetCredits, ScopedWeekly,
    SetAccountRouting, Source, Spend, SubscriptionLost, SwitchReason, Switched, UsageCap, Verdict,
};
pub use advice::{
    AdviceDeclineReply, AdviceReason, AdviceRecommendation, AdviceVia, SessionAdvice,
    SessionAdviceSettings, StopHookAction,
};
pub use api_call::{ApiCallRequest, ApiCallResponse, ApiHeader};
pub use callback::{
    CallbackLogin, CallbackLoginRequest, CallbackLoginState, CallbackLogoutReply, CallbackStatus,
    CallbackSyncReply, CallbackSyncSummary, CallbackUser,
};
pub use clients::{
    ClientLimitStatus, ClientUsageCounters, ClientUsageRow, ClientUsageWindows, ClientsUsage,
    UsageDimensionTable,
};
pub use common::{Client, ClientMode, Family, Provider};
pub use error::Error;
pub use event::{
    BucketName, Event, EventKind, Hello, MoveReason, RestEnd, RuleEndReason, SignInEnd,
};
pub use launch::{Launch, LaunchEnd, NewLaunch};
pub use probe::{
    AccountProbe, AccountTimeline, AccountTimelineState, BoundBy, BusierTimeline, FleetForecast,
    FleetTimeline, Outage, OutsideSpend, OutsideSpendState, ProbeState, ProbeStatus,
    WindowForecast,
};
pub use problem::{ErrorCode, Problem};
pub use quota::{
    AccountQuota, Bucket, BucketSource, Buckets, PoolBucket, PoolQuota, QuotaSummary, Tier,
    UnknownTier,
};
pub use resets::{
    AccountResetDetails, AccountResets, AutoRedeemStanding, CodexRedeemPolicy, ResetGrant,
    ResetGrantKind, ResetReadReply, ResetReadRequest, ResetRedeemReply, ResetRedeemRequest,
    ResetsSnapshot,
};
pub use rules::{
    AccountChoiceKind, AddedRule, ClearModelHoldRequest, LaunchRule, ModelChoiceKind, NewRule,
    OnUnavailable, Reservation, ReservationList, ReserveOthers, RouteAccountPreview, RoutePreview,
    RoutePreviewList, Rule, RuleAccounts, RuleAccountsSpec, RuleColor, RuleEnd, RuleEndSpec,
    RuleHolder, RuleList, RuleModel, RuleModelSpec, RuleReservation, RuleReservationSpec,
    RuleScope, RuleScopeSpec, RuleWhen, RuleWhenSpec, RulesChanged, UnpinRequest, UnreserveRequest,
};
pub use server::{
    AdaptiveAccountStats, CallerInfo, CallerKind, CompactStatus, Counts, CurrentAccount,
    DrainReply, DrainStatus, Narrowing, NextAccount, ProxyState, ServerState, SessionCounts,
};
pub use session::{
    DecisionAnswer, DecisionPassedOver, DecisionRecord, LastDecision, PassedOver, PassedOverWhy,
    PoolReply, Role, ServeHow, Session, SessionDetail, SessionList, SessionModel, SessionTimeline,
    Tokens, WaitKind,
};
pub use settings::{
    AccountSort, AdaptiveScoring, AdaptiveSettings, AdvisorEligibility, CliProxyApiMode,
    ClientKeyScope, ClientKeySummary, CompactSettings, ControlSettings, DisplaySettings,
    DistributionMode, EventLogging, ExpiryRoutingSettings, LogLevel, Place, PoolSettings,
    ProxySettings, SessionTitleSettings, Settings, SettingsChanged, SettingsEdit, SettingsFile,
    SettingsPatch, SxBalance, SxMode, SxStatus, ThresholdKey, Thresholds, UpstreamProxyStatus,
    UsageDimensionView, ValueSource,
};
pub use sign_in::{
    NewSignIn, PastedCode, SignIn, SignInFailure, SignInMethod, SignInOutcome, SignInStarted,
    SignInState, SignInStep,
};
pub use socket::{SOCKET_PATH_MAX, SocketPathTooLong};
pub use text::{Secret, Text};
pub use time::Timestamp;
pub use usage::{ModelUsage, UsageGroupBy, UsageRow, UsageSummary, UsageTotals, UsageWindow};
pub use warmup::{
    AccountWarmup, ResolvedWarmupSchedule, WarmupMode, WarmupSchedule, WarmupScheduleMode,
    WarmupScheduleSpec, WarmupState, WarmupStatus,
};

/// Current additive revision of the `/v1` control API schema.
///
/// Increments by one with each additive change to the `/v1` wire contract.
/// Existing fields and routes within `/v1` are never removed. Consumers inspect
/// [`ServerState::capabilities`] to check which routes a running server
/// exposes.
///
/// ## Revision history
///
/// - **Revision 3 (base schema)**: Establishes the core `/v1` contract for
///   server status, account actions, sessions, quota summaries, settings and
///   config edits, sign-in flows, the SSE event stream, and typed [`ErrorCode`]
///   values. Every base response field is serialized unconditionally, every
///   response enum is open, and fields added in later revisions default on
///   deserialization.
/// - **Revision 4**: Adds runtime watchdog metrics ([`ServerState::stall_count`]
///   and [`ServerState::max_lag_ms`]).
/// - **Revision 5**: Adds session control: account cordon, uncordon, and
///   release ([`Account::cordoned_at`], [`Account::cordon_remaining`]), rules
///   and reservations (`/v1/rules`, `/v1/reservations`, [`NewLaunch::profile`],
///   [`NewLaunch::rule`], and standing-rule or profile-reservation
///   [`SettingsEdit`] variants), session detail and cursor-paged decision
///   timelines (`/v1/sessions/{id}`, `/v1/sessions/{id}/timeline`), persisted
///   usage summaries (`/v1/usage`), and their matching events and error codes.
/// - **Revision 6**: Adds the optional `models` filter on
///   [`SettingsEdit::RemoveProfileReservation`] and documents rule and profile
///   refusals on `POST /v1/launches`.
/// - **Revision 7**: Adds Codex provider and client support
///   ([`Provider::Codex`], [`Client::Codex`], Codex identity, plan, quota, and
///   model-denial fields, and [`NewSignIn::provider`]), 4,096-event SSE replay
///   (`Last-Event-ID` and `?after=`) with structured request lifecycle and
///   model-denial events, `GET /v1/routes/preview` with [`RuleColor`], and
///   expanded proxy, display, and provenance settings ([`Settings::proxy`],
///   [`Settings::display`], [`Settings::sources`], plus matching
///   [`SettingsEdit`] variants).
/// - **Revision 8**: Adds zero-spend quota probing (`POST /v1/probe` returning
///   [`ProbeStatus`], [`ServerState::probe`]), outside-proxy spend tracking,
///   per-window burn-rate forecasts, fleet outage forecasts and week-ahead
///   timelines (`fleet_forecast`, `fleet_timeline` on [`ServerState`] and
///   [`QuotaSummary`]), additional quota fields (`sonnet`, `scoped_weekly`,
///   `spend`, `reset_credits` on [`Quota`]), account lapse and forecast fields
///   (`subscription_lost`, `outside_spend`, `forecast` on [`Account`] and
///   [`AccountQuota`]), [`NewPlan`] on [`AddAccount`], and probe settings on
///   [`PoolSettings`] and [`SettingsEdit`].
/// - **Revision 9**: Adds API-key accounts ([`AuthKind`], [`ApiQuota`] on
///   [`Quota`] and [`AccountQuota`], [`Account::credential_until`],
///   [`Account::credential_rejections`], [`AddAccount::auth_kind`],
///   [`AddAccount::priority`], `PUT /v1/accounts/{id}/credential` with
///   [`ReplaceCredential`], [`CannotServe::Credential`],
///   [`SwitchReason::Credential`], [`EventKind::CredentialRejected`], `Tokens`
///   and `Requests` on [`BucketName`] and [`ThresholdKey`], and
///   [`ErrorCode::ApiKeyProviderUnsupported`] / [`ErrorCode::NotApiKeyAccount`]).
/// - **Revision 10**: Adds graceful proxy drain (`POST /v1/server/drain`,
///   `POST /v1/server/undrain`, [`DrainStatus`], [`DrainReply`],
///   [`ServerState::drain`], [`ServerState::drain_timeout_seconds`],
///   [`EventKind::ServerDraining`], [`EventKind::ServerDrainLifted`]), client
///   keys, custom usage dimensions, weekly USD limits (`GET /v1/clients`,
///   [`ClientsUsage`], [`ClientLimitStatus`], [`ServerState::client_limits`]),
///   per-request file logging, and TCP control settings on [`ProxySettings`]
///   and [`Settings::control`].
/// - **Revision 11**: Adds per-account model allowlists
///   ([`Account::allowed_models`], [`SettingsEdit::AllowedModels`]) and
///   optional provider narrowing on rules ([`RuleWhen::provider`],
///   [`RuleWhenSpec::provider`]).
/// - **Revision 12**: Adds egress routing: per-account proxy routing
///   ([`Account::routing`], [`Account::routing_failed_until`],
///   `PUT /v1/accounts/{id}/routing`, `POST /v1/routing/check`,
///   [`AddAccount::routing`], [`NewSignIn::routing`],
///   [`ApiCallResponse::routing`], [`CannotServe::Routing`],
///   [`SwitchReason::Routing`], [`EventKind::RoutingFailed`],
///   [`ErrorCode::InvalidRouting`]), fleet upstream proxy configuration
///   ([`UpstreamProxyStatus`], [`ProxySettings`] proxy fields,
///   [`SettingsEdit::UpstreamProxy`], [`SettingsEdit::NoProxy`]), and `sx.org`
///   residential proxy support ([`SxMode`], [`SxStatus`], [`SxBalance`],
///   `GET /v1/sx/balance`, [`SettingsEdit::SxMode`],
///   [`SettingsEdit::SxApiKey`], [`SettingsEdit::ClearSxApiKey`]).
/// - **Revision 13**: Adds custom upstream backends, prepaid API credit
///   tracking, and third-party backend quota snapshots (`upstream`,
///   `is_local_upstream`, `message_threads`, `credit`, and `backend_quota` on
///   [`Account`], matching fields on [`AccountQuota`], [`AddAccount`], and
///   [`ProxySettings`], plus [`AccountCredit`], [`CreditSource`],
///   [`CreditUnpricedModel`], [`CreditIncomplete`], [`CreditError`],
///   [`BackendQuota`], [`BackendQuotaWindow`], and [`BackendQuotaWindows`]).
/// - **Revision 14**: Adds paste-only and long-lived OAuth sign-in methods and
///   external credential sync ([`SignInMethod::Paste`],
///   [`SignInMethod::LongLived`], [`SignInFailure::ShortLivedGrant`],
///   [`Login::long_lived`], and [`Account::import_from`]).
/// - **Revision 15**: Adds split input/output per-minute rate-limit ceilings
///   and dedicated RPM reset timestamps on [`ApiQuota`], observed API
///   workspace IDs ([`Identity::workspace_id`]), pay-as-you-go spend mode
///   (optional [`AccountCredit::amount_minor`]), and workspace-scoped Admin
///   Cost Report filtering ([`AccountCredit::workspace_id`]).
pub const API_REVISION: u32 = 15;
