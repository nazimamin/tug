//! Client sessions, routing decisions, and decision timelines
//! (`GET /v1/sessions`, `GET /v1/sessions/{id}`, `GET /v1/sessions/{id}/timeline`).

use serde::{Deserialize, Serialize};

use crate::account::{AccountRef, CannotServe};
use crate::common::{Family, Provider};
use crate::open::open_enum;
use crate::rules::Rule;
use crate::text::Text;
use crate::time::Timestamp;
use crate::usage::ModelUsage;

/// Response body of `GET /v1/sessions` (with or without `?account=<id>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionList {
    /// Live sessions tracked in memory, ordered by most recent activity first.
    pub sessions: Vec<Session>,
    /// ID of the last event reflected in this list.
    pub last_event: Text,
}

/// Live summary of one client session held in server memory.
///
/// This summary is ephemeral: after a server restart, the list starts empty
/// until sessions send new requests (use `GET /v1/sessions/{id}` to inspect
/// persisted history).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Session {
    /// Client-assigned session ID.
    pub id: Text,
    /// Launch ID of the first request, when started via `tug claude` or
    /// `tug codex`.
    pub launch: Option<u64>,
    /// Working directory of the launcher, when started via `tug claude` or
    /// `tug codex`.
    pub folder: Option<Text>,
    /// Session title read from the client transcript, when available.
    pub title: Option<Text>,
    /// Timestamp of the session's first request.
    pub first_seen: Timestamp,
    /// Timestamp of the session's most recent request.
    pub last_seen: Timestamp,
    /// Whether the session has an in-flight request or sent one within the
    /// last two minutes.
    pub active: bool,
    /// Requests currently in flight for this session.
    pub in_flight: u32,
    /// Total requests seen from this session since server start.
    pub requests: u64,
    /// Active non-expired conversations belonging to this session (for example,
    /// a main conversation plus four subagents counts as five).
    pub conversations: u32,
    /// Per-model placement and token totals observed for this session.
    pub models: Vec<SessionModel>,
    /// Most recent pool routing decision for this session.
    pub last_decision: Option<LastDecision>,
    /// Consecutive failed completion attempts since the last usable reply.
    #[serde(default)]
    pub starved: u32,
}

/// Per-model placement and usage summary for one [`Session`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionModel {
    /// Model ID as requested by the client.
    pub model: Text,
    /// Pool quota family for this model.
    pub family: Family,
    /// Account that handled the last attempt for this model's weekly bucket.
    pub account: Option<AccountRef>,
    /// When the session was placed on `account`.
    pub placed_at: Option<Timestamp>,
    /// Number of requests targeting this model.
    pub requests: u64,
    /// Token totals reported in replies for this model.
    pub tokens: Tokens,
}

/// Token counts reported by upstream provider responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Tokens {
    /// Non-cached input tokens.
    pub input: u64,
    /// Generated output tokens.
    pub output: u64,
    /// Input tokens served from the provider's prompt cache.
    pub cache_read: u64,
    /// Input tokens written into the provider's prompt cache.
    pub cache_creation: u64,
}

/// Most recent pool routing decision for a session, including skipped accounts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LastDecision {
    /// When the routing decision was made.
    pub at: Timestamp,
    /// Outcome of the decision.
    pub answer: DecisionAnswer,
    /// Accounts skipped before reaching `answer`, in evaluation order.
    pub passed_over: Vec<PassedOver>,
}

/// Outcome of a pool routing decision, tagged by `kind`.
///
/// Example:
/// `{"kind":"serve","account":{"id":1795858200001,"name":"work"},"how":"current"}`.
/// Unrecognized `kind` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DecisionAnswer {
    /// Routed the request to an account.
    Serve {
        /// Selected account.
        account: AccountRef,
        /// Routing path that selected `account`.
        how: ServeHow,
    },
    /// Held the request while waiting for an account to become available.
    Wait {
        /// Upper bound on how long the request waits.
        until: Timestamp,
        /// Waiting mechanism used.
        wait: WaitKind,
    },
    /// Answered locally with an error because no account could serve.
    Refuse {
        /// Reason for the local refusal.
        reply: PoolReply,
    },
    /// An unrecognized decision outcome sent by a newer server. Never emitted
    /// by a server.
    #[serde(other)]
    Unknown,
}

open_enum! {
    /// Routing path that selected the serving account for a request.
    pub enum ServeHow {
        /// Served by the provider's current default account.
        Current = "current",
        /// Pool switched its current account to this account.
        Moved = "moved",
        /// Diverted around the current account to another account for this family.
        Diverted = "diverted",
        /// No account appeared eligible, so this account took a probe recheck
        /// request to refresh pool state.
        Recheck = "recheck",
        /// Single-request detour around an account that failed, without moving
        /// the pool's current account.
        Detour = "detour",
        /// Single retry of a headerless HTTP 429 on the same account.
        SameAccount = "same_account",
        /// Every account held the model's family for usage credits, so this
        /// account took the recheck for the oldest hold.
        CreditsRecheck = "credits_recheck",
        /// Served by an account pinned by a rule.
        Pinned = "pinned",
        /// Served by an account reserved for this holder.
        Reserved = "reserved",
        /// Served by an overflow-reserved account because no other account was
        /// available.
        Overflow = "overflow",
        /// Kept an existing conversation on its cordoned account.
        CordonedKeep = "cordoned_keep",
        /// Served via extra-usage fallback (free buffer or paid overage).
        ExtraUsage = "extra_usage",
        /// Placed or kept on an account by session distribution (`even`,
        /// `adaptive`, or `load`).
        Distributed = "distributed",
        /// Kept on its pre-flip account while draining after distribution
        /// turned off.
        Draining = "draining",
        /// Placed by round-robin across eligible accounts for an untagged
        /// request.
        Untagged = "untagged",
        /// Reclaimed from a lower-pressure account toward a soon-expiring
        /// higher-pressure account.
        Reclaimed = "reclaimed",
        /// Preempted onto a lower-pressure account after the current account's
        /// quota rolled over.
        Rollover = "rollover",
    }
    /// An unrecognized routing path sent by a newer server.
    Unknown
}

open_enum! {
    /// Waiting strategy used when holding a request for an available account.
    pub enum WaitKind {
        /// Queued hold up to `pool.hold_seconds` waiting for an account to free up.
        Hold = "hold",
        /// Single short inline wait of at most 15 seconds.
        Inline = "inline",
    }
    /// An unrecognized wait strategy sent by a newer server.
    Unknown
}

open_enum! {
    /// Reason the pool refused a request locally instead of forwarding it.
    pub enum PoolReply {
        /// No eligible account has remaining quota to serve the request.
        Exhausted = "exhausted",
        /// Every candidate account is in a billing refusal cooldown.
        Billing = "billing",
        /// Every candidate account refused the request.
        Refused = "refused",
        /// Every candidate account holds this model's family for usage credits.
        KeptCreditsRefusal = "kept_credits_refusal",
        /// No candidate account had a valid or renewable token.
        Unrenewed = "unrenewed",
        /// Blocked by a per-minute rate limit.
        RateLimited = "rate_limited",
        /// Provider returned a bare rate limit without window headers.
        BareRateLimit = "bare_rate_limit",
        /// Upstream provider could not be reached.
        UpstreamFailed = "upstream_failed",
        /// Refused by a `model.never` block rule.
        ModelBlocked = "model_blocked",
        /// Refused by a main-task `model.only` hold rule.
        ModelHeld = "model_held",
        /// Every matching account is reserved for another holder.
        Reserved = "reserved",
        /// None of the active rule's named accounts can serve right now.
        RuleUnavailable = "rule_unavailable",
        /// The pinned account was removed from the pool.
        PinnedAccountGone = "pinned_account_gone",
        /// The pinned account is in error or cannot serve this provider.
        PinnedAccountError = "pinned_account_error",
        /// Every eligible Codex account reports the model as unsupported.
        ModelUnsupported = "model_unsupported",
        /// The pinned account belongs to a different provider than the request.
        PinnedWrongProvider = "pinned_wrong_provider",
    }
    /// An unrecognized refusal reason sent by a newer server.
    Unknown
}

/// Account evaluated and skipped during a routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PassedOver {
    /// Skipped account reference.
    pub account: AccountRef,
    /// Category of skip reason.
    pub why: PassedOverWhy,
    /// Specific inability reason when `why` is `cannot`.
    pub reason: Option<CannotServe>,
}

open_enum! {
    /// Why an account was passed over during a routing decision.
    pub enum PassedOverWhy {
        /// This request already failed on this account.
        Tried = "tried",
        /// The account cannot serve right now (`reason` explains why).
        Cannot = "cannot",
        /// The account could serve, but the current or a higher-ranked account
        /// was chosen instead.
        Ranked = "ranked",
    }
    /// An unrecognized skip category sent by a newer server.
    Unknown
}

open_enum! {
    /// Role a request played inside its session.
    pub enum Role {
        /// Session's main conversation task.
        Main = "main",
        /// Subagent spawned inside the session.
        Subagent = "subagent",
    }
    /// An unrecognized request role sent by a newer server.
    Unknown
}

/// One skipped account recorded on a persisted [`DecisionRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DecisionPassedOver {
    /// Skipped account reference.
    pub account: AccountRef,
    /// Reason the account was skipped.
    pub reason: Text,
}

/// One routing decision entry returned by `GET /v1/sessions/{id}` and
/// `GET /v1/sessions/{id}/timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DecisionRecord {
    /// Persisted SQLite row ID, or `None` for an in-memory live record.
    pub id: Option<i64>,
    /// Timestamp when the decision was made.
    pub at: Timestamp,
    /// Request correlation ID, when present.
    pub request_id: Option<Text>,
    /// Launch ID, when the request belonged to a registered launch.
    pub launch: Option<u64>,
    /// Request provider.
    pub provider: Provider,
    /// Requested model ID, when named.
    pub model: Option<Text>,
    /// Declared advisor model ID, when present.
    pub advisor_model: Option<Text>,
    /// Request role (`main` or `subagent`).
    pub role: Role,
    /// Serving account, when the request was served.
    pub account: Option<AccountRef>,
    /// Decision outcome (`"serve"`, `"wait"`, or `"refuse"`).
    pub outcome: Text,
    /// Routing path used when served.
    pub how: Option<Text>,
    /// Refusal or move reason detail, when applicable.
    pub reason: Option<Text>,
    /// Whether this decision changed the session's account placement.
    pub moved: bool,
    /// Previous serving account when `moved` is `true`.
    pub from_account: Option<AccountRef>,
    /// Accounts skipped before selecting `account` or refusing.
    pub passed_over: Vec<DecisionPassedOver>,
    /// IDs of rules that governed this decision.
    pub rule_ids: Vec<Text>,
}

/// Response body of `GET /v1/sessions/{id}` combining live state, persisted
/// usage, active rules, and the most recent routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionDetail {
    /// Client session ID.
    pub id: Text,
    /// Client program label (for example `claude-code`).
    pub client: Text,
    /// Registered launch ID, when started under a launch.
    pub launch: Option<u64>,
    /// Working directory, when known.
    pub folder: Option<Text>,
    /// Client process ID, when known.
    pub pid: Option<u32>,
    /// Session title, when known.
    pub title: Option<Text>,
    /// Timestamp when the session was first observed.
    pub first_seen: Timestamp,
    /// Timestamp when the session was last observed.
    pub last_seen: Timestamp,
    /// Whether the session is currently active in memory.
    pub active: bool,
    /// Requests currently in flight.
    pub in_flight: u32,
    /// Total requests seen in the current server run.
    pub requests: u64,
    /// Live conversations tracked in memory.
    pub conversations: u32,
    /// Live in-memory per-model placements and token totals.
    pub models: Vec<SessionModel>,
    /// Persisted per-model usage totals (including estimated cost) across
    /// server restarts.
    pub persisted_usage: Vec<ModelUsage>,
    /// Active rules applying to this session or its launch.
    pub rules: Vec<Rule>,
    /// Most recent routing decision (live or loaded from persisted history).
    pub last_decision: Option<DecisionRecord>,
    /// ID of the last event reflected in this view.
    pub last_event: Text,
}

/// Response body of `GET /v1/sessions/{id}/timeline` carrying a cursor-paged
/// decision trail ordered newest first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SessionTimeline {
    /// Client session ID.
    pub session: Text,
    /// Decision records ordered newest first.
    pub entries: Vec<DecisionRecord>,
    /// Cursor value to pass as `?before=<id>` for the next older page, if more
    /// entries remain.
    pub next_cursor: Option<i64>,
}
