//! Server-sent event payloads streamed by `GET /v1/events`.
//!
//! Each SSE frame carries either a `reset` notice, a [`Hello`] frame, or one
//! [`Event`] as JSON. Events identify accounts by numeric ID only and never
//! carry account names, email addresses, credentials, URLs, file paths, or
//! prompt/reply text.

use serde::{Deserialize, Serialize};

use crate::account::{AccountErrorCode, FallbackTier};
use crate::common::{Family, Provider};
use crate::open::open_enum;
use crate::session::Tokens;
use crate::text::Text;
use crate::time::Timestamp;

/// Single event frame payload from `GET /v1/events`.
///
/// Example:
/// `{"id":"7f3a09c2:4813","at":"2026-11-28T09:30:00.000Z","type":"account.resting","account":1795858200001,"until":"2026-11-28T14:00:00.000Z"}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Event {
    /// Monotonic event ID formatted as `<run>:<seq>`. Consumers skip events at
    /// or before the `last_event` of their current snapshot.
    pub id: Text,
    /// Timestamp when the event occurred.
    pub at: Timestamp,
    /// Event discriminator (`type`) and payload fields, flattened at the root.
    #[serde(flatten)]
    pub kind: EventKind,
}

/// Discriminated event payload tagged by `type`.
///
/// Unrecognized `type` values from newer servers deserialize as `Unknown` and
/// drop unknown fields while preserving `id` and `at` on [`Event`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type")]
#[non_exhaustive]
pub enum EventKind {
    /// `window.reset`: a quota window cleared at its reset boundary.
    #[serde(rename = "window.reset")]
    WindowReset {
        /// Account ID.
        account: u64,
        /// Bucket that reset.
        bucket: BucketName,
    },
    /// `reading.stale`: an exhausted reading that went unconfirmed for 30
    /// minutes was cleared.
    #[serde(rename = "reading.stale")]
    ReadingStale {
        /// Account ID.
        account: u64,
        /// Bucket whose reading cleared.
        bucket: BucketName,
    },
    /// `verdict.stale`: a provider quota verdict expired 30 minutes after it
    /// was reported.
    #[serde(rename = "verdict.stale")]
    VerdictStale {
        /// Account ID.
        account: u64,
    },
    /// `account.resting`: a shared-window rate limit put the account into rest.
    #[serde(rename = "account.resting")]
    Resting {
        /// Account ID.
        account: u64,
        /// When the rest expires.
        until: Timestamp,
    },
    /// `account.paused`: a per-minute rate limit paused the account briefly.
    #[serde(rename = "account.paused")]
    Paused {
        /// Account ID.
        account: u64,
        /// When the pause expires.
        until: Timestamp,
    },
    /// `account.rest_ended`: an account left its resting cooldown.
    #[serde(rename = "account.rest_ended")]
    RestEnded {
        /// Account ID.
        account: u64,
        /// How the rest ended.
        how: RestEnd,
    },
    /// `account.entitlement_denied`: the provider denied organization sign-ins
    /// and placed the account in cooldown.
    #[serde(rename = "account.entitlement_denied")]
    EntitlementDenied {
        /// Account ID.
        account: u64,
        /// When the cooldown expires.
        until: Timestamp,
        /// Consecutive denials in this streak.
        count: u32,
    },
    /// `account.entitlement_cleared`: an account's entitlement denial streak cleared.
    #[serde(rename = "account.entitlement_cleared")]
    EntitlementCleared {
        /// Account ID.
        account: u64,
    },
    /// `account.billing_refused`: the provider refused billing and placed the
    /// account in cooldown.
    #[serde(rename = "account.billing_refused")]
    BillingRefused {
        /// Account ID.
        account: u64,
        /// When the cooldown expires.
        until: Timestamp,
    },
    /// `account.routing_failed`: the account's per-account routing proxy could
    /// not be reached and entered failover cooldown.
    #[serde(rename = "account.routing_failed")]
    RoutingFailed {
        /// Account ID.
        account: u64,
        /// When the cooldown expires.
        until: Timestamp,
    },
    /// `account.credential_rejected`: an API-key account received HTTP 401 and
    /// entered the escalating cooldown ladder.
    #[serde(rename = "account.credential_rejected")]
    CredentialRejected {
        /// Account ID.
        account: u64,
        /// When the cooldown expires.
        until: Timestamp,
        /// Consecutive HTTP 401 rejections in this streak.
        count: u32,
    },
    /// `account.credits_held`: a model family was held off an account because
    /// its plan requires usage credits.
    #[serde(rename = "account.credits_held")]
    CreditsHeld {
        /// Account ID.
        account: u64,
        /// Held model family.
        family: Family,
        /// When the hold expires.
        until: Timestamp,
    },
    /// `account.credits_hold_ended`: a usage-credits hold ended on an account.
    #[serde(rename = "account.credits_hold_ended")]
    CreditsHoldEnded {
        /// Account ID.
        account: u64,
        /// Released model family.
        family: Family,
        /// Whether the hold record was removed completely.
        removed: bool,
    },
    /// `account.errored`: an account entered a blocking error state.
    #[serde(rename = "account.errored")]
    Errored {
        /// Account ID.
        account: u64,
        /// Machine-readable error code.
        code: AccountErrorCode,
    },
    /// `account.recovered`: an account exited its error state.
    #[serde(rename = "account.recovered")]
    Recovered {
        /// Account ID.
        account: u64,
    },
    /// `account.added`: a new account joined the pool.
    #[serde(rename = "account.added")]
    Added {
        /// Account ID.
        account: u64,
    },
    /// `account.removed`: an account was removed from the pool.
    #[serde(rename = "account.removed")]
    Removed {
        /// Account ID.
        account: u64,
    },
    /// `account.renamed`: an account was renamed.
    #[serde(rename = "account.renamed")]
    Renamed {
        /// Account ID.
        account: u64,
    },
    /// `account.enabled`: the operator enabled an account for rotation.
    #[serde(rename = "account.enabled")]
    Enabled {
        /// Account ID.
        account: u64,
    },
    /// `account.disabled`: the operator disabled an account from rotation.
    #[serde(rename = "account.disabled")]
    Disabled {
        /// Account ID.
        account: u64,
    },
    /// `account.priority_changed`: an account's priority changed.
    #[serde(rename = "account.priority_changed")]
    PriorityChanged {
        /// Account ID.
        account: u64,
    },
    /// `account.switched`: the operator manually selected a current account.
    #[serde(rename = "account.switched")]
    Switched {
        /// Selected account ID.
        account: u64,
    },
    /// `account.choice_released`: a pool move superseded the operator's manual
    /// account choice.
    #[serde(rename = "account.choice_released")]
    ChoiceReleased {
        /// Previously chosen account ID.
        account: u64,
    },
    /// `pool.moved`: a provider's current default account changed.
    #[serde(rename = "pool.moved")]
    Moved {
        /// Provider whose current account moved.
        provider: Provider,
        /// Previous current account ID, if any.
        from: Option<u64>,
        /// New current account ID.
        to: u64,
        /// Reason for the move.
        why: MoveReason,
    },
    /// `pool.diverted`: requests for one model family were routed around the
    /// current account to another account.
    #[serde(rename = "pool.diverted")]
    Diverted {
        /// Diverted model family.
        family: Family,
        /// Destination account ID.
        to: u64,
        /// Current account ID being bypassed.
        around: u64,
    },
    /// `pool.recheck_sent`: one probe request went to an ineligible account to
    /// refresh stale pool state.
    #[serde(rename = "pool.recheck_sent")]
    RecheckSent {
        /// Account ID rechecked.
        account: u64,
        /// Whether the account was in a resting state.
        resting: bool,
    },
    /// `pool.routed_without_advisor`: no account could satisfy both the main
    /// and advisor models, so the request was routed on its main model alone.
    #[serde(rename = "pool.routed_without_advisor")]
    RoutedWithoutAdvisor {
        /// Advisor model that was relaxed.
        model: Text,
        /// Whether an account was found for the main request model.
        served: bool,
    },
    /// `pool.narrowing_changed`: the most recent advisor-model narrowing
    /// snapshot updated for a provider.
    #[serde(rename = "pool.narrowing_changed")]
    NarrowingChanged {
        /// Provider whose narrowing snapshot changed.
        provider: Provider,
    },
    /// `settings.reloaded`: `config.toml` was reloaded and applied.
    #[serde(rename = "settings.reloaded")]
    Reloaded,
    /// `settings.reload_refused`: `config.toml` failed validation and previous
    /// settings remain active.
    #[serde(rename = "settings.reload_refused")]
    ReloadRefused,
    /// `settings.restart_needed`: a config key changed that takes effect on
    /// the next server restart.
    #[serde(rename = "settings.restart_needed")]
    RestartNeeded {
        /// Dotted config key (such as `pool.hold_seconds`).
        key: Text,
    },
    /// `session.seen`: a client session sent its first request.
    #[serde(rename = "session.seen")]
    SessionSeen {
        /// Client session ID.
        session: Text,
        /// Launch ID that originated the first request, if known.
        launch: Option<u64>,
    },
    /// `session.titled`: a session's title was discovered or updated.
    #[serde(rename = "session.titled")]
    SessionTitled {
        /// Client session ID.
        session: Text,
    },
    /// `launch.registered`: a launcher registered a new coding-agent process.
    #[serde(rename = "launch.registered")]
    LaunchRegistered {
        /// Registered launch ID.
        launch: u64,
    },
    /// `launch.ended`: a registered launch process exited.
    #[serde(rename = "launch.ended")]
    LaunchEnded {
        /// Launch ID.
        launch: u64,
        /// Process exit code, when it exited normally.
        exit_code: Option<i32>,
        /// Signal number, when killed by a signal.
        signal: Option<i32>,
    },
    /// `launch.unknown_token`: an incoming proxy request carried an
    /// unrecognized launch token.
    #[serde(rename = "launch.unknown_token")]
    UnknownLaunchToken,
    /// `login.renewed`: an account's OAuth tokens were refreshed.
    #[serde(rename = "login.renewed")]
    LoginRenewed {
        /// Account ID.
        account: u64,
    },
    /// `login.not_saved`: renewed tokens are active in memory but could not yet
    /// be persisted to disk.
    #[serde(rename = "login.not_saved")]
    CredentialNotSaved {
        /// Account ID.
        account: u64,
    },
    /// `login.replaced`: a sign-in replaced an account's stored tokens.
    #[serde(rename = "login.replaced")]
    LoginReplaced {
        /// Account ID.
        account: u64,
    },
    /// `login.renewal_held`: token renewal paused after a refresh failure.
    #[serde(rename = "login.renewal_held")]
    RenewalHeld {
        /// Account ID.
        account: u64,
        /// When renewal retries resume.
        until: Timestamp,
    },
    /// `login.lapsing`: an account's refresh token is approaching expiration.
    #[serde(rename = "login.lapsing")]
    LoginLapsing {
        /// Account ID.
        account: u64,
        /// When the refresh token expires.
        lapses_at: Timestamp,
    },
    /// `sign_in.started`: an interactive sign-in flow started.
    #[serde(rename = "sign_in.started")]
    SignInStarted {
        /// Sign-in ID.
        sign_in: u64,
    },
    /// `sign_in.ended`: a sign-in flow reached a terminal state.
    #[serde(rename = "sign_in.ended")]
    SignInEnded {
        /// Sign-in ID.
        sign_in: u64,
        /// Terminal outcome.
        outcome: SignInEnd,
    },
    /// `account.cordoned`: the operator cordoned an account.
    #[serde(rename = "account.cordoned")]
    Cordoned {
        /// Account ID.
        account: u64,
    },
    /// `account.uncordoned`: the operator uncordoned an account.
    #[serde(rename = "account.uncordoned")]
    Uncordoned {
        /// Account ID.
        account: u64,
    },
    /// `account.released`: pinned conversation placements were released from an
    /// account.
    #[serde(rename = "account.released")]
    Released {
        /// Account ID.
        account: u64,
        /// Number of unique conversations released.
        released: u32,
    },
    /// `rule.added`: a routing rule was created or loaded.
    #[serde(rename = "rule.added")]
    RuleAdded {
        /// Rule ID.
        rule: Text,
    },
    /// `rule.updated`: a routing rule was modified in place.
    #[serde(rename = "rule.updated")]
    RuleUpdated {
        /// Rule ID.
        rule: Text,
    },
    /// `rule.ended`: a routing rule expired or was removed.
    #[serde(rename = "rule.ended")]
    RuleEnded {
        /// Rule ID.
        rule: Text,
        /// Reason the rule ended.
        why: RuleEndReason,
    },
    /// `reservation.released`: an account reservation was released from a rule.
    #[serde(rename = "reservation.released")]
    ReservationReleased {
        /// Rule ID.
        rule: Text,
        /// Reserved account ID.
        account: u64,
        /// Reason the reservation ended.
        why: RuleEndReason,
    },
    /// `usage.recorded`: a pooled request completed and its usage was logged.
    #[serde(rename = "usage.recorded")]
    UsageRecorded {
        /// Upstream provider (defaults to `None` when decoding revision 5 or 6
        /// frames).
        #[serde(default)]
        provider: Option<Provider>,
        /// Serving account ID, or `None` for a local pool HTTP 429 refusal.
        account: Option<u64>,
        /// Client session ID, when present.
        session: Option<Text>,
        /// Model label.
        model: Text,
        /// Reasoning effort label, when present.
        effort: Option<Text>,
        /// Final HTTP status code.
        status: u16,
        /// Token and prompt-cache counts.
        tokens: Tokens,
        /// Estimated API-equivalent cost in microdollars, when priced.
        cost_micro: Option<u64>,
    },
    /// `account.model_denied`: a Codex account refused a model and entered
    /// per-model backoff.
    #[serde(rename = "account.model_denied")]
    ModelDenied {
        /// Account ID.
        account: u64,
        /// Refused model ID.
        model: Text,
        /// When the backoff expires.
        until: Timestamp,
        /// Consecutive denials observed for this model.
        count: u32,
    },
    /// `account.model_denial_cleared`: a 2xx completion cleared one model
    /// denial on an account.
    #[serde(rename = "account.model_denial_cleared")]
    ModelDenialCleared {
        /// Account ID.
        account: u64,
        /// Model restored to rotation.
        model: Text,
    },
    /// `account.model_denials_cleared`: a Codex plan change cleared all model
    /// denials on an account.
    #[serde(rename = "account.model_denials_cleared")]
    ModelDenialsCleared {
        /// Account ID.
        account: u64,
    },
    /// `request.started`: a pooled request was admitted to an account and
    /// dispatched upstream.
    #[serde(rename = "request.started")]
    RequestStarted {
        /// Monotonic flight ID pairing `request.started` and `request.finished`.
        flight_id: u64,
        /// Upstream provider.
        provider: Provider,
        /// Account serving this attempt.
        account: u64,
        /// Client session ID, when known.
        session: Option<Text>,
        /// Requested model, when known.
        model: Option<Text>,
        /// Reasoning effort label, when present.
        effort: Option<Text>,
        /// HTTP method (`POST`, `GET`, etc.).
        method: Option<Text>,
        /// Sanitized request path shape.
        path: Option<Text>,
        /// Whether this request was routed by a pin or reservation.
        pinned: bool,
    },
    /// `request.finished`: a pooled request settled (completed, refused,
    /// failed, or aborted).
    #[serde(rename = "request.finished")]
    RequestFinished {
        /// Monotonic flight ID pairing `request.started` and `request.finished`.
        flight_id: u64,
        /// Upstream provider.
        provider: Provider,
        /// Serving account ID, or `None` for an unserved refusal.
        account: Option<u64>,
        /// Client session ID, when known.
        session: Option<Text>,
        /// Requested model, when known.
        model: Option<Text>,
        /// Reasoning effort label, when present.
        effort: Option<Text>,
        /// HTTP method (`POST`, `GET`, etc.).
        method: Option<Text>,
        /// Sanitized request path shape.
        path: Option<Text>,
        /// Whether this request was routed by a pin or reservation.
        pinned: bool,
        /// Final HTTP status (`499` for client abort, `502` for cut stream).
        status: u16,
        /// Sanitized upstream error type (at most 32 ASCII chars), when present.
        error_type: Option<Text>,
        /// Token and prompt-cache counts.
        tokens: Tokens,
        /// End-to-end duration in milliseconds.
        duration_ms: u64,
    },
    /// `account.subscription_lost`: a profile recheck stopped showing an
    /// account's Max or Pro subscription.
    #[serde(rename = "account.subscription_lost")]
    SubscriptionLost {
        /// Account ID.
        account: u64,
        /// Plan name that disappeared (for example `"Max"` or `"Pro"`).
        plan: Text,
    },
    /// `account.subscription_restored`: a profile recheck showed an account's
    /// Max or Pro subscription again.
    #[serde(rename = "account.subscription_restored")]
    SubscriptionRestored {
        /// Account ID.
        account: u64,
        /// Restored plan name.
        plan: Text,
    },
    /// `account.spend_enabled`: a quota probe observed paid extra-usage billing
    /// enabled on an account.
    #[serde(rename = "account.spend_enabled")]
    SpendEnabled {
        /// Account ID.
        account: u64,
    },
    /// `account.spend_started`: a quota probe observed paid overage spend cross
    /// from zero to positive.
    #[serde(rename = "account.spend_started")]
    SpendStarted {
        /// Account ID.
        account: u64,
    },
    /// `account.family_quota_confirmed`: a quota probe confirmed a previously
    /// exhausted family weekly bucket is usable again.
    #[serde(rename = "account.family_quota_confirmed")]
    FamilyQuotaConfirmed {
        /// Account ID.
        account: u64,
        /// Confirmed family bucket (`fable` or `sonnet`).
        bucket: BucketName,
    },
    /// `probe.finished`: a periodic or on-demand quota probe cycle completed.
    #[serde(rename = "probe.finished")]
    ProbeFinished {
        /// Number of accounts probed successfully.
        ok: u32,
        /// Number of accounts whose probe failed or timed out.
        failed: u32,
    },
    /// `pool.extra_usage_entered`: the pool entered extra-usage fallback on an
    /// account.
    #[serde(rename = "pool.extra_usage_entered")]
    ExtraUsageEntered {
        /// Account serving fallback traffic.
        account: u64,
        /// Fallback tier (free buffer or paid overage).
        tier: FallbackTier,
        /// `true` for a single-request detour hop rather than a full move.
        hop: bool,
        /// Scoped request model, if any.
        model: Option<Text>,
    },
    /// `pool.extra_usage_left`: the pool exited extra-usage fallback on an
    /// account.
    #[serde(rename = "pool.extra_usage_left")]
    ExtraUsageLeft {
        /// Account whose fallback episode ended.
        account: u64,
        /// Fallback tier that ended.
        tier: FallbackTier,
        /// Scoped request model, if any.
        model: Option<Text>,
    },
    /// `warmup.finished`: a periodic, scheduled, or on-demand keep-warm sweep
    /// completed.
    #[serde(rename = "warmup.finished")]
    WarmupFinished {
        /// Number of accounts warmed successfully.
        warmed: u32,
        /// Number of accounts whose warm-up failed or timed out.
        failed: u32,
        /// Number of eligible accounts skipped before spawning.
        skipped: u32,
    },
    /// `resets.redeemed`: a banked Claude reset grant or Codex reset credit was
    /// redeemed.
    #[serde(rename = "resets.redeemed")]
    ResetRedeemed {
        /// Account that redeemed the reset.
        account: u64,
        /// Account provider (`anthropic` or `codex`).
        provider: Provider,
        /// `true` for manual redemptions and `false` for automatic dry-pool
        /// redemption.
        manual: bool,
    },
    /// `server.draining`: the server entered graceful drain mode and rejects
    /// new proxy requests with HTTP 503 while in-flight requests complete.
    #[serde(rename = "server.draining")]
    ServerDraining {
        /// Number of proxy requests in flight when draining started.
        in_flight: u32,
    },
    /// `server.drain_lifted`: graceful drain mode was cancelled and the proxy
    /// accepts new requests again.
    #[serde(rename = "server.drain_lifted")]
    ServerDrainLifted,
    /// An unrecognized event type sent by a newer server. Its payload fields
    /// are dropped while `id` and `at` still decode. Never emitted by a server.
    #[serde(other, rename = "unknown")]
    Unknown,
}

open_enum! {
    /// Reason a routing rule or reservation ended.
    pub enum RuleEndReason {
        /// Fixed deadline elapsed.
        Expired = "expired",
        /// Idle timeout elapsed without matching traffic.
        Idle = "idle",
        /// Owning client session exited.
        SessionEnded = "session_ended",
        /// Owning registered launch exited.
        LaunchEnded = "launch_ended",
        /// Cleared explicitly by the operator.
        Cleared = "cleared",
        /// Preempted by a profile reservation during config reload.
        Preempted = "preempted",
        /// Target account was removed from the pool.
        AccountRemoved = "account_removed",
    }
    /// An unrecognized end reason sent by a newer server.
    Unknown
}

open_enum! {
    /// Quota or rate-limit bucket identifier referenced in events.
    pub enum BucketName {
        /// Shared 5-hour session bucket.
        FiveHour = "five_hour",
        /// Shared 7-day weekly bucket.
        Weekly = "weekly",
        /// Fable-specific weekly bucket.
        Fable = "fable",
        /// Sonnet-specific weekly bucket.
        Sonnet = "sonnet",
        /// API-key per-minute token bucket.
        Tokens = "tokens",
        /// API-key per-minute request bucket.
        Requests = "requests",
    }
    /// An unrecognized bucket name sent by a newer server.
    Unknown
}

open_enum! {
    /// How an account exited its resting cooldown.
    pub enum RestEnd {
        /// Rest deadline expired.
        Expired = "expired",
        /// Account returned a non-rate-limit response, proving the rest cleared.
        Replied = "replied",
    }
    /// An unrecognized rest end reason sent by a newer server.
    Unknown
}

open_enum! {
    /// Reason a provider's current default account changed.
    pub enum MoveReason {
        /// Pool initialized on the highest-ranked account.
        Start = "start",
        /// Current account became ineligible, or an initial weekly reading
        /// triggered re-ranking.
        Rotation = "rotation",
        /// An account with higher priority (lower priority number) became
        /// eligible.
        Priority = "priority",
        /// An equal-priority account whose weekly window resets more than a
        /// minute sooner became eligible.
        SoonerReset = "sooner_reset",
        /// An account's 5-hour window reset and its weekly window resets
        /// sooner than the current account's.
        FiveHourReset = "five_hour_reset",
        /// A probe recheck request moved traffic to this account.
        Recheck = "recheck",
        /// All accounts were unavailable and this account's reset time passed.
        Revived = "revived",
        /// Operator selected this account manually via `tug switch`.
        Switch = "switch",
    }
    /// An unrecognized move reason sent by a newer server.
    Unknown
}

open_enum! {
    /// Terminal outcome of an interactive sign-in flow.
    pub enum SignInEnd {
        /// Account signed in and persisted.
        SignedIn = "signed_in",
        /// Sign-in failed and nothing was saved.
        Failed = "failed",
        /// Sign-in was cancelled.
        Cancelled = "cancelled",
    }
    /// An unrecognized sign-in outcome sent by a newer server.
    Unknown
}

/// Payload of the SSE `hello` frame establishing the stream cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Hello {
    /// Run prefix shared by every event ID emitted during this server run.
    pub run: Text,
    /// ID of the server's latest event. Subsequent events follow this cursor.
    pub last_event: Text,
    /// Active `/v1` API revision served by the server.
    pub api_revision: u32,
}
