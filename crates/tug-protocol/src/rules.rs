//! Session, launch, profile, and standing routing rules, active reservations,
//! and route previews (`/v1/rules`, `/v1/reservations`, `/v1/routes/preview`).

use serde::{Deserialize, Serialize};

use crate::account::AccountRef;
use crate::common::Provider;
use crate::open::open_enum;
use crate::settings::ThresholdKey;
use crate::text::Text;
use crate::time::Timestamp;

/// Response body of `GET /v1/rules`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleList {
    /// All active rules across sessions, launches, profiles, and standing
    /// config entries.
    pub rules: Vec<Rule>,
    /// ID of the last event reflected in this list.
    pub last_event: Text,
}

/// Response body of `GET /v1/reservations`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReservationList {
    /// All active reservations across the pool, ordered oldest first.
    pub reservations: Vec<Reservation>,
    /// ID of the last event reflected in this list.
    pub last_event: Text,
}

/// Active routing rule returned by the control API.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Rule {
    /// Stable rule identifier.
    pub id: Text,
    /// Traffic scope governed by this rule.
    pub scope: RuleScope,
    /// Optional provider and model filter.
    pub when: RuleWhen,
    /// Account preference or restriction, when configured.
    pub accounts: Option<RuleAccounts>,
    /// Model hold or block constraint, when configured.
    pub model: Option<RuleModel>,
    /// Account reservation held by this rule, when configured.
    pub reserve: Option<RuleReservation>,
    /// Weekly quota bucket override for standing routes, when configured.
    pub bucket: Option<ThresholdKey>,
    /// Behavior when none of the rule's accounts can serve, when configured.
    pub on_unavailable: Option<OnUnavailable>,
    /// Rule expiration policy.
    pub ends: RuleEnd,
    /// When the rule was created or loaded.
    pub created_at: Timestamp,
    /// When the rule last matched traffic or was refreshed.
    pub last_seen_at: Timestamp,
    /// For standing rules: whether every pattern in `when.models` is shadowed
    /// by a standing `model.never` block.
    pub shadowed: bool,
    /// For standing rules: the account that would currently serve a matching
    /// model, if any.
    pub target: Option<AccountRef>,
    /// For standing rules: optional TUI marker color.
    #[serde(default)]
    pub color: Option<RuleColor>,
}

open_enum! {
    /// TUI display color tag for a standing route (`routes[].color`).
    pub enum RuleColor {
        /// Red marker.
        Red = "red",
        /// Green marker.
        Green = "green",
        /// Yellow marker.
        Yellow = "yellow",
        /// Blue marker.
        Blue = "blue",
        /// Magenta marker.
        Magenta = "magenta",
        /// Cyan marker.
        Cyan = "cyan",
    }
    /// An unrecognized color tag sent by a newer server.
    Unknown
}

/// Response body of `GET /v1/routes/preview` listing standing routes and
/// auto-detected model families with live targets and per-account eligibility.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RoutePreviewList {
    /// Standing and auto-detected routes in display order.
    pub routes: Vec<RoutePreview>,
    /// ID of the last event reflected in this preview.
    pub last_event: Text,
}

/// Live preview of one standing or auto-detected route for TUI route markers
/// and per-route switch/pin pickers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RoutePreview {
    /// Standing rule name or auto-detected family name (`fable` or `sonnet`).
    pub name: Text,
    /// Provider governed by this route.
    pub provider: Provider,
    /// Model glob patterns matched by this route.
    pub patterns: Vec<Text>,
    /// Optional weekly quota bucket override.
    pub bucket: Option<ThresholdKey>,
    /// Optional TUI marker color.
    pub color: Option<RuleColor>,
    /// `true` for auto-detected families not yet saved in `config.toml`.
    pub auto_created: bool,
    /// Standing soft-pin (`prefer[0]`), if present.
    pub pinned: Option<AccountRef>,
    /// Candidate accounts permitted by this route and their live eligibility.
    pub accounts: Vec<RouteAccountPreview>,
    /// Account that would serve a sample matching request now, if any.
    pub target: Option<AccountRef>,
    /// Whether every pattern of this route is shadowed by an active blocklist.
    pub shadowed: bool,
}

/// One candidate account and its live eligibility in a [`RoutePreview`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RouteAccountPreview {
    /// Candidate account reference.
    pub account: AccountRef,
    /// Whether this account can currently serve a sample request on the route.
    pub eligible: bool,
}

/// Scope of an active rule, tagged by `kind`.
///
/// Unrecognized `kind` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RuleScope {
    /// Applies to one client session.
    Session {
        /// Client session ID.
        session: Text,
    },
    /// Applies to one registered launch.
    Launch {
        /// Registered launch ID.
        launch: u64,
    },
    /// Applies to launches started under a named profile (and permanently when
    /// its reservation is marked permanent).
    Profile {
        /// Configured profile name.
        profile: Text,
    },
    /// Standing rule loaded from `[[rules]]` in `config.toml`.
    Standing {
        /// Standing rule name.
        name: Text,
    },
    /// An unrecognized scope sent by a newer server. Never emitted by a server.
    #[serde(other)]
    Unknown,
}

/// Scope specified when creating a saved rule via `POST /v1/rules`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RuleScopeSpec {
    /// Scope the rule to one client session ID.
    Session {
        /// Client session ID.
        session: String,
    },
    /// Scope the rule to one registered launch ID.
    Launch {
        /// Registered launch ID.
        launch: u64,
    },
}

/// Provider and model filter of an active rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleWhen {
    /// Provider filter, or `None` to match any provider.
    pub provider: Option<Provider>,
    /// Glob patterns matching model IDs. An empty list matches every model.
    pub models: Vec<Text>,
}

/// Provider and model filter in a rule request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleWhenSpec {
    /// Provider filter, or `None` to match any provider.
    #[serde(default)]
    pub provider: Option<Provider>,
    /// Glob patterns matching model IDs. An empty list matches every model.
    #[serde(default)]
    pub models: Vec<String>,
}

open_enum! {
    /// Whether a rule's account list is a soft preference or a hard allowlist.
    pub enum AccountChoiceKind {
        /// Try listed accounts first, then fall back to less specific rules and
        /// the pool.
        Prefer = "prefer",
        /// Serve only from the listed accounts.
        Only = "only",
    }
    /// An unrecognized choice kind sent by a newer server.
    Unknown
}

open_enum! {
    /// Whether a rule's model constraint is a main-task allowlist or a universal
    /// blocklist.
    pub enum ModelChoiceKind {
        /// Allow only listed models for main-task requests (subagents are exempt).
        Only = "only",
        /// Refuse listed models for main-task, subagent, and advisor requests.
        Never = "never",
    }
    /// An unrecognized model constraint kind sent by a newer server.
    Unknown
}

open_enum! {
    /// How strictly a reservation keeps other sessions off its reserved account.
    pub enum ReserveOthers {
        /// Exclusive: other sessions never use the reserved account or models.
        Never = "never",
        /// Overflow: other sessions use the reserved account only when no other
        /// account is available.
        Overflow = "overflow",
    }
    /// An unrecognized reservation policy sent by a newer server.
    Unknown
}

open_enum! {
    /// Action taken when none of a rule's named accounts can serve a request.
    pub enum OnUnavailable {
        /// Refuse the request immediately.
        Fail = "fail",
        /// Fall back to the rest of the pool (disallowed on `only` rules).
        Pool = "pool",
        /// Wait up to `pool.hold_seconds` for an account reset or blocking rule
        /// to clear.
        Wait = "wait",
    }
    /// An unrecognized unavailable policy sent by a newer server.
    Unknown
}

/// Account choice on an active rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleAccounts {
    /// Soft preference (`prefer`) or hard allowlist (`only`).
    pub kind: AccountChoiceKind,
    /// Ordered list of accounts.
    pub accounts: Vec<AccountRef>,
}

/// Account choice in a rule request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleAccountsSpec {
    /// Soft preference (`prefer`) or hard allowlist (`only`).
    pub kind: AccountChoiceKind,
    /// Ordered list of account IDs.
    pub accounts: Vec<u64>,
}

/// Model constraint on an active rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleModel {
    /// Main-task hold (`only`) or universal block (`never`).
    pub kind: ModelChoiceKind,
    /// Model glob patterns.
    pub patterns: Vec<Text>,
}

/// Model constraint in a rule request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleModelSpec {
    /// Main-task hold (`only`) or universal block (`never`).
    pub kind: ModelChoiceKind,
    /// Model glob patterns.
    pub patterns: Vec<String>,
}

/// Reservation attached to an active rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleReservation {
    /// Reserved account reference.
    pub account: AccountRef,
    /// Narrowed model patterns. An empty list reserves the whole account (or
    /// inherits `when.models`).
    pub models: Vec<Text>,
    /// Whether outsiders are blocked (`never`) or allowed on overflow (`overflow`).
    pub others: ReserveOthers,
    /// Whether this reservation outlasts session exit, idle timeout, and
    /// retention cleanup.
    pub permanent: bool,
}

/// Reservation requested in a rule or launch request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RuleReservationSpec {
    /// Account ID to reserve.
    pub account: u64,
    /// Narrowed model patterns. An empty list inherits `when.models` or
    /// reserves the whole account.
    #[serde(default)]
    pub models: Vec<String>,
    /// Whether outsiders are blocked (`never`) or allowed on overflow (`overflow`).
    pub others: ReserveOthers,
    /// Whether this reservation is permanent.
    #[serde(default)]
    pub permanent: bool,
}

/// Expiration policy of an active rule, tagged by `kind`.
///
/// Unrecognized `kind` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RuleEnd {
    /// Active until explicitly cleared (or idle cleanup if non-permanent).
    Cleared,
    /// Ends when the owning session or launch exits.
    SessionEnd,
    /// Ends at a fixed UTC timestamp.
    At {
        /// Expiration timestamp.
        at: Timestamp,
    },
    /// An unrecognized expiration policy sent by a newer server. Never emitted
    /// by a server.
    #[serde(other)]
    Unknown,
}

/// Expiration policy requested when creating a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RuleEndSpec {
    /// Active until explicitly cleared.
    #[default]
    Cleared,
    /// Ends when the owning session or launch exits.
    SessionEnd,
    /// Ends after `seconds` from creation.
    For {
        /// Lifetime in seconds.
        seconds: u64,
    },
    /// Ends at a fixed UTC timestamp.
    At {
        /// Expiration timestamp.
        at: Timestamp,
    },
}

/// Optional launch-scoped rule attached to `POST /v1/launches`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LaunchRule {
    /// Optional provider and model filter.
    #[serde(default)]
    pub when: RuleWhenSpec,
    /// Optional account choice (`prefer` or `only`).
    #[serde(default)]
    pub accounts: Option<RuleAccountsSpec>,
    /// Optional model hold or block.
    #[serde(default)]
    pub model: Option<RuleModelSpec>,
    /// Optional account reservation.
    #[serde(default)]
    pub reserve: Option<RuleReservationSpec>,
    /// Optional unavailable policy.
    #[serde(default)]
    pub on_unavailable: Option<OnUnavailable>,
    /// Expiration policy for the launch rule.
    #[serde(default)]
    pub ends: RuleEndSpec,
}

/// Request body of `POST /v1/rules`, which responds with `201` [`AddedRule`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewRule {
    /// Target scope (`session` or `launch`).
    pub scope: RuleScopeSpec,
    /// Optional provider and model filter.
    #[serde(default)]
    pub when: RuleWhenSpec,
    /// Optional account choice (`prefer` or `only`).
    #[serde(default)]
    pub accounts: Option<RuleAccountsSpec>,
    /// Optional model hold or block.
    #[serde(default)]
    pub model: Option<RuleModelSpec>,
    /// Optional account reservation.
    #[serde(default)]
    pub reserve: Option<RuleReservationSpec>,
    /// Optional unavailable policy.
    #[serde(default)]
    pub on_unavailable: Option<OnUnavailable>,
    /// Expiration policy for the rule.
    #[serde(default)]
    pub ends: RuleEndSpec,
}

/// Response body of `POST /v1/rules` (`201 Created`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AddedRule {
    /// Newly created rule.
    pub rule: Rule,
    /// For session-scoped rules: whether the server had seen the session
    /// recently (`Some(false)` warns callers without refusing the pin).
    pub session_seen: Option<bool>,
}

/// Request body of `POST /v1/rules/unpin`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnpinRequest {
    /// Session ID to unpin.
    pub session: String,
    /// Optional launch ID whose launch pin should also be cleared.
    #[serde(default)]
    pub launch: Option<u64>,
    /// Optional model patterns to remove. An empty list removes all pins on
    /// the session.
    #[serde(default)]
    pub models: Vec<String>,
}

/// Request body of `POST /v1/rules/unreserve`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnreserveRequest {
    /// Account ID whose reservations should be cleared.
    pub account: u64,
    /// Optional session holder filter.
    #[serde(default)]
    pub session: Option<String>,
    /// Optional model patterns narrowing which reservations to clear.
    #[serde(default)]
    pub models: Vec<String>,
}

/// Request body of `POST /v1/rules/clear-model-hold`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClearModelHoldRequest {
    /// Session ID whose model hold should be cleared.
    pub session: String,
}

/// Response body of `POST /v1/rules/unpin`, `POST /v1/rules/unreserve`, and
/// `POST /v1/rules/clear-model-hold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RulesChanged {
    /// Number of saved rules removed or updated.
    pub changed: u64,
}

/// Owner of an active reservation, tagged by `kind`.
///
/// Unrecognized `kind` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RuleHolder {
    /// Held by a client session.
    Session {
        /// Client session ID.
        session: Text,
    },
    /// Held by a registered launch.
    Launch {
        /// Registered launch ID.
        launch: u64,
    },
    /// Held by a named profile.
    Profile {
        /// Configured profile name.
        profile: Text,
    },
    /// An unrecognized holder kind sent by a newer server. Never emitted by a
    /// server.
    #[serde(other)]
    Unknown,
}

/// One active reservation entry in `GET /v1/reservations`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Reservation {
    /// Rule ID owning this reservation.
    pub rule: Text,
    /// Entity holding the reservation.
    pub holder: RuleHolder,
    /// Reserved account reference.
    pub account: AccountRef,
    /// Reserved model patterns. An empty list reserves the whole account.
    pub models: Vec<Text>,
    /// Whether outsiders are blocked (`never`) or allowed on overflow (`overflow`).
    pub others: ReserveOthers,
    /// Whether the reservation is permanent.
    pub permanent: bool,
    /// When the reservation ends.
    pub ends: RuleEnd,
    /// When the reservation was created.
    pub created_at: Timestamp,
    /// When the reservation last matched traffic or was refreshed.
    pub last_seen_at: Timestamp,
}
