//! Pool settings, account settings, routing thresholds, and domain timing
//! constants.

use std::time::Duration;

use crate::adaptive::{AdaptiveConfig, DistributionMode};
use crate::advice::SessionAdviceConfig;
use crate::cap::{AccountCaps, MaxSpend};
use crate::compact::CompactSettings;
use crate::error::Error;
use crate::id::Text;
use crate::model::Bucket;
use crate::resets::CodexRedeemPolicy;
use crate::rules::ModelPattern;
use crate::time::Time;

// Fixed domain durations and bounds. Tests pass explicit `Time` values instead
// of overriding these constants.

/// How long a spent Fable reading is trusted before `advance` clears it.
pub(crate) const FAMILY_STALE: Duration = Duration::from_secs(30 * 60);
/// How long the provider's overall verdict is trusted.
pub(crate) const STATUS_STALE: Duration = Duration::from_secs(30 * 60);
/// How long a plan that lacks a model family is kept off it after "usage
/// credits are required".
pub(crate) const CREDITS_HOLD_NOT_IN_PLAN: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a spent usage-credits allowance keeps a family off an account.
pub(crate) const CREDITS_HOLD_ALLOWANCE_SPENT: Duration = Duration::from_secs(60 * 60);
/// The most usage-credits holds one account keeps.
pub(crate) const MAX_CREDITS_HOLDS: usize = 32;
/// How long after one recheck request the next may go out, whatever its model.
pub(crate) const RECHECK_EVERY: Duration = Duration::from_secs(60);
/// How long a resting account sits out before it may take the recheck request.
pub(crate) const RECHECK_FLOOR: Duration = Duration::from_secs(60);
/// How much sooner another account's weekly reset must be before it takes the
/// traffic, so jitter in reported resets cannot flap.
pub(crate) const SOONER_MARGIN: Duration = Duration::from_secs(60);
/// The wait the pool's own 429 names when no block has a clock.
pub(crate) const UNTIMED: Duration = Duration::from_secs(60);
/// The longest one sleep of a hold, so that a change only time brings, such as
/// a stale reading or verdict, is picked up within a minute.
pub(crate) const HOLD_SLEEP_MAX: Duration = Duration::from_secs(60);
/// The longest wait a request with no account takes once without a hold.
pub(crate) const INLINE_MAX: Duration = Duration::from_secs(15);
/// How many accounts the pool's 429 names in each group.
pub(crate) const MAX_NAMES: usize = 3;
/// Maximum account name length shown in pool-generated error replies.
pub(crate) const NAME_SHOWN: usize = 64;
/// How long an idle conversation is remembered.
pub(crate) const KNOWN_FOR: Duration = Duration::from_secs(60 * 60);
/// How long after its last request a conversation counts as active.
pub(crate) const ACTIVE_FOR: Duration = Duration::from_secs(2 * 60);
/// How often the conversations are swept of the expired ones.
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// The most conversations kept before the idlest is dropped.
pub(crate) const MAX_CONVERSATIONS: usize = 10_000;
/// The most thread messages a conversation keeps.
pub(crate) const MAX_THREADS: usize = 32;
/// The `retry-after` a 429 that names none, or none that parses, is taken to
/// carry.
pub(crate) const RETRY_AFTER_DEFAULT: i64 = 60;
/// The bounds of a quota rest, in seconds: `retry-after` cut to them.
pub(crate) const REST_SECONDS: (i64, i64) = (1, 3600);
/// The bounds of a per-minute limit's `retry-after`, in seconds, so that a
/// negative one cannot arm a pause in the past.
pub(crate) const LIMIT_SECONDS: (i64, i64) = (1, 300);
/// The longest per-minute limit a request waits out on its account, and the
/// longest pause one sets.
pub(crate) const ABSORB_MAX: i64 = 60;
/// The wait before the one resend of a 429 that carries no `retry-after` and no
/// rate-limit header.
pub(crate) const BARE_RETRY_DELAY: Duration = Duration::from_secs(2);
/// The cooldowns of an entitlement denial: the first, the second, and every
/// later one in a row.
pub(crate) const ENTITLEMENT_COOLDOWNS: [Duration; 3] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];
/// The cooldowns of a Codex model-unsupported 400: 5 minutes, 15 minutes, then
/// an hour for every later refusal in a row.
pub(crate) const MODEL_DENIAL_COOLDOWNS: [Duration; 3] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];
/// The most Codex model-unsupported denials kept per account.
pub(crate) const MAX_MODEL_DENIALS: usize = 32;
/// The most Codex model-scoped weekly buckets kept per account.
pub(crate) const MAX_CODEX_MODEL_BUCKETS: usize = 32;
/// The most Codex model-to-active-limit entries kept per account.
pub(crate) const MAX_CODEX_MODEL_LIMITS: usize = 32;
/// The most dynamic model-scoped weekly buckets kept per account from the
/// Anthropic usage endpoint `limits[]`.
pub(crate) const MAX_SCOPED_WEEKLY: usize = 32;
/// The most recently served models remembered per account.
pub const MAX_RECENT_MODELS: usize = 8;
/// How long a billing refusal keeps an account out.
pub(crate) const BILLING_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// How long an unreachable per-account routing proxy keeps an account out of
/// rotation.
pub(crate) const ROUTING_FAILURE_COOLDOWN: Duration = Duration::from_secs(30);
/// Escalating cooldowns for repeated HTTP 401 rejections on an API-key account:
/// 1 minute, 5 minutes, 15 minutes, then 1 hour ceiling.
pub(crate) const CREDENTIAL_COOLDOWNS: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];
/// The `retry-after` of the pool's 503 when no account whose token could not be
/// renewed has a time to try again.
pub(crate) const UNRENEWED_RETRY: Duration = Duration::from_secs(30);
/// One weekly window duration.
pub(crate) const WEEKLY_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Default idle timeout for a non-permanent reservation.
pub const DEFAULT_RESERVATION_IDLE_SECONDS: u32 = 2 * 60 * 60;
/// Default idle timeout before a non-permanent session rule is pruned.
pub const DEFAULT_RULE_IDLE_DAYS: u32 = 7;

/// The threshold of a bucket that no table names.
const DEFAULT_THRESHOLD: Ratio = Ratio(0.98);
/// Storm control's defaults: on, one request at the switch, one more every 250
/// ms, and no cap after 30 seconds.
const RAMP_DEFAULT: Ramp = Ramp {
    enabled: true,
    start: 1.0,
    step: 1.0,
    every: Duration::from_millis(250),
    window: Duration::from_secs(30),
};

/// Quota threshold ratio in the half-open interval `(0.0, 1.0]`.
///
/// A value of `1.0` disables proactive rotation before a bucket is completely
/// exhausted.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Ratio(f64);

/// Sound because [`Ratio::new`] rejects `NaN` and infinities.
impl Eq for Ratio {}

impl Ratio {
    /// Constructs a validated ratio in `(0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRatio`] when `value` is not finite, is `<= 0.0`,
    /// or is `> 1.0`. Rejecting values outside `(0, 1]` catches percentage inputs
    /// such as `98` and zero thresholds that would disable accounts permanently.
    pub fn new(value: f64) -> Result<Ratio, Error> {
        if value.is_finite() && value > 0.0 && value <= 1.0 {
            Ok(Ratio(value))
        } else {
            Err(Error::InvalidRatio)
        }
    }

    /// The share, above 0 and at most 1.
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }
}

/// The pool's thresholds: one for every bucket, and one for each bucket that
/// has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    default: Ratio,
    five_hour: Option<Ratio>,
    weekly: Option<Ratio>,
    fable: Option<Ratio>,
    sonnet: Option<Ratio>,
    tokens: Option<Ratio>,
    requests: Option<Ratio>,
}

impl Thresholds {
    /// `default` for every bucket, apart from those given their own.
    #[must_use]
    pub fn new(
        default: Ratio,
        five_hour: Option<Ratio>,
        weekly: Option<Ratio>,
        fable: Option<Ratio>,
        sonnet: Option<Ratio>,
    ) -> Thresholds {
        Thresholds {
            default,
            five_hour,
            weekly,
            fable,
            sonnet,
            tokens: None,
            requests: None,
        }
    }

    /// Attaches optional API-key `tokens` and `requests` thresholds.
    #[must_use]
    pub fn with_api_thresholds(self, tokens: Option<Ratio>, requests: Option<Ratio>) -> Thresholds {
        Thresholds {
            tokens,
            requests,
            ..self
        }
    }

    /// The pool's threshold for `bucket`: its own, else the default.
    #[must_use]
    pub fn for_bucket(&self, bucket: Bucket) -> Ratio {
        self.own(bucket).unwrap_or(self.default)
    }

    /// The threshold of every bucket that has none of its own.
    #[must_use]
    pub fn default_ratio(&self) -> Ratio {
        self.default
    }

    /// The threshold `bucket` has of its own, or `None` when it takes the
    /// default. The status screen names an own entry apart from the default.
    #[must_use]
    pub fn own(&self, bucket: Bucket) -> Option<Ratio> {
        match bucket {
            Bucket::FiveHour => self.five_hour,
            Bucket::Weekly => self.weekly,
            Bucket::Fable => self.fable,
            Bucket::Sonnet => self.sonnet,
            Bucket::Tokens => self.tokens,
            Bucket::Requests => self.requests,
        }
    }
}

/// 0.98 for every bucket.
impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds::new(DEFAULT_THRESHOLD, None, None, None, None)
    }
}

/// One account's own thresholds, which come before the pool's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccountThresholds {
    /// The account has none: the pool's apply.
    #[default]
    Inherit,
    /// One threshold for every bucket.
    All(Ratio),
    /// A table, which overrides only what it lists.
    Some(Overrides),
}

impl AccountThresholds {
    /// Resolves the effective threshold for `bucket` on this account.
    ///
    /// Uses a single account-wide ratio when set. Otherwise checks the
    /// account's per-bucket override, then the account table's default, and
    /// finally falls back to the pool threshold. An override table without a
    /// default only overrides the buckets it explicitly lists.
    #[must_use]
    pub fn resolve(&self, bucket: Bucket, pool: &Thresholds) -> Ratio {
        match self {
            AccountThresholds::Inherit => pool.for_bucket(bucket),
            AccountThresholds::All(ratio) => *ratio,
            AccountThresholds::Some(table) => table
                .own(bucket)
                .or(table.default)
                .unwrap_or_else(|| pool.for_bucket(bucket)),
        }
    }
}

/// Masked display label and change fingerprint for a per-account egress proxy
/// (`accounts.<name>.routing`).
///
/// Never holds a raw password: `label` masks userinfo, while `fingerprint`
/// changes whenever any component of the canonical URL (including credentials)
/// changes so reload clears an active routing cooldown.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoutingTag {
    label: Text,
    fingerprint: u64,
}

impl RoutingTag {
    /// Builds a routing tag from its masked display `label` and canonical URL
    /// `fingerprint`.
    #[must_use]
    pub fn new(label: Text, fingerprint: u64) -> RoutingTag {
        RoutingTag { label, fingerprint }
    }

    /// Masked display label (`http://user:***@host:8080`, `socks5h://host:1080`).
    #[must_use]
    pub fn label(&self) -> &Text {
        &self.label
    }

    /// Deterministic fingerprint of the canonical routing URL for change
    /// detection on reload.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// Summary of an account's per-account custom `upstream` URL, carried inside
/// the pure domain model so selection, failover, keep-warm, extra usage,
/// compact-before-switch, and reset eligibility know without importing a URL
/// parser.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UpstreamTag {
    url: Text,
    host: Text,
    local: bool,
}

impl UpstreamTag {
    /// Builds a custom-upstream tag from its sanitized base `url`, lowercase
    /// `host`, and whether `host` resolves to loopback.
    #[must_use]
    pub fn new(url: Text, host: Text, local: bool) -> UpstreamTag {
        UpstreamTag { url, host, local }
    }

    /// Sanitized custom upstream base URL (no userinfo).
    #[must_use]
    pub fn url(&self) -> &Text {
        &self.url
    }

    /// Lowercase hostname of the custom upstream.
    #[must_use]
    pub fn host(&self) -> &Text {
        &self.host
    }

    /// Whether the custom upstream points at loopback (`localhost`, `::1`,
    /// `127.*`).
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.local
    }
}

/// One account's own settings, which the config file owns and nothing else
/// keeps: priority, thresholds, end time (`ends_at`), usage and spend caps
/// (`max_usage`, `max_spend`), extra-usage opt-in flags, per-account
/// auto-redeem opt-out (`auto_redeem_reset`, default `true`), optional
/// per-account model allowlist (`allowed_models`, empty means every model), and
/// optional per-account egress proxy (`routing`). An account the file does not
/// mention has the defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSettings {
    priority: i32,
    thresholds: AccountThresholds,
    ends_at: Option<Time>,
    max_usage: AccountCaps,
    max_spend: Option<MaxSpend>,
    allow_extra_usage: bool,
    prefer_extra_usage: bool,
    auto_redeem_reset: bool,
    allowed_models: Vec<ModelPattern>,
    routing: Option<Box<RoutingTag>>,
    upstream: Option<Box<UpstreamTag>>,
}

impl Default for AccountSettings {
    fn default() -> AccountSettings {
        AccountSettings {
            priority: 0,
            thresholds: AccountThresholds::Inherit,
            ends_at: None,
            max_usage: AccountCaps::None,
            max_spend: None,
            allow_extra_usage: false,
            prefer_extra_usage: false,
            auto_redeem_reset: true,
            allowed_models: Vec::new(),
            routing: None,
            upstream: None,
        }
    }
}

impl AccountSettings {
    /// An account's `priority`, lower preferred, and its own `thresholds`.
    #[must_use]
    pub fn new(priority: i32, thresholds: AccountThresholds) -> AccountSettings {
        AccountSettings {
            priority,
            thresholds,
            ..AccountSettings::default()
        }
    }

    /// Sets when the operator knows this account stops being usable. Ranking
    /// only.
    #[must_use]
    pub fn with_ends_at(self, ends_at: Option<Time>) -> AccountSettings {
        AccountSettings { ends_at, ..self }
    }

    /// Sets the account's hard usage caps.
    #[must_use]
    pub fn with_max_usage(self, max_usage: AccountCaps) -> AccountSettings {
        AccountSettings { max_usage, ..self }
    }

    /// Sets the account's monthly extra-usage spend cap in major currency
    /// units.
    #[must_use]
    pub fn with_max_spend(self, max_spend: Option<MaxSpend>) -> AccountSettings {
        AccountSettings { max_spend, ..self }
    }

    /// Sets whether this Anthropic OAuth account may serve paid overage when
    /// the pool has no included quota left.
    #[must_use]
    pub fn with_allow_extra_usage(self, allow_extra_usage: bool) -> AccountSettings {
        AccountSettings {
            allow_extra_usage,
            ..self
        }
    }

    /// Sets whether this account's extra usage is preferred over metered API
    /// capacity.
    #[must_use]
    pub fn with_prefer_extra_usage(self, prefer_extra_usage: bool) -> AccountSettings {
        AccountSettings {
            prefer_extra_usage,
            ..self
        }
    }

    /// Sets whether automatic reset redemption may spend this account's banked
    /// resets (`accounts[].auto_redeem_reset`, default `true`).
    #[must_use]
    pub fn with_auto_redeem_reset(self, auto_redeem_reset: bool) -> AccountSettings {
        AccountSettings {
            auto_redeem_reset,
            ..self
        }
    }

    /// Restricts this account to requests whose model matches at least one of
    /// `allowed_models` (`accounts.<name>.allowed_models`). An empty list
    /// allows every model.
    #[must_use]
    pub fn with_allowed_models(self, allowed_models: Vec<ModelPattern>) -> AccountSettings {
        AccountSettings {
            allowed_models,
            ..self
        }
    }

    /// Sets the masked per-account egress routing tag (`accounts.<name>.routing`).
    #[must_use]
    pub fn with_routing(self, routing: Option<RoutingTag>) -> AccountSettings {
        AccountSettings {
            routing: routing.map(Box::new),
            ..self
        }
    }

    /// Sets the per-account custom upstream tag.
    #[must_use]
    pub fn with_upstream(self, upstream: Option<UpstreamTag>) -> AccountSettings {
        AccountSettings {
            upstream: upstream.map(Box::new),
            ..self
        }
    }

    /// The priority. Lower is preferred.
    #[must_use]
    pub fn priority(&self) -> i32 {
        self.priority
    }

    /// The account's own thresholds.
    #[must_use]
    pub fn thresholds(&self) -> AccountThresholds {
        self.thresholds
    }

    /// When the operator expects this account to end, if configured.
    #[must_use]
    pub fn ends_at(&self) -> Option<Time> {
        self.ends_at
    }

    /// Hard per-bucket usage cap configuration.
    #[must_use]
    pub fn max_usage(&self) -> AccountCaps {
        self.max_usage
    }

    /// Monthly extra-usage money cap in major currency units, if configured.
    #[must_use]
    pub fn max_spend(&self) -> Option<MaxSpend> {
        self.max_spend
    }

    /// Whether the operator enabled paid extra-usage fallback on this account.
    #[must_use]
    pub fn allow_extra_usage(&self) -> bool {
        self.allow_extra_usage
    }

    /// Whether the operator prefers extra usage on this account over metered
    /// capacity.
    #[must_use]
    pub fn prefer_extra_usage(&self) -> bool {
        self.prefer_extra_usage
    }

    /// Whether automatic reset redemption may spend this account's banked
    /// resets. Defaults to `true`, and `false` opts the account out.
    #[must_use]
    pub fn auto_redeem_reset(&self) -> bool {
        self.auto_redeem_reset
    }

    /// Per-account model allowlist patterns (`accounts.<name>.allowed_models`).
    /// Empty means every model is allowed.
    #[must_use]
    pub fn allowed_models(&self) -> &[ModelPattern] {
        &self.allowed_models
    }

    /// Masked per-account egress routing tag, when configured.
    #[must_use]
    pub fn routing(&self) -> Option<&RoutingTag> {
        self.routing.as_deref()
    }

    /// Per-account custom upstream tag, when configured.
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamTag> {
        self.upstream.as_deref()
    }
}

/// An account's table of thresholds. A bucket it does not list takes the
/// table's default, and with no default the pool's threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overrides {
    default: Option<Ratio>,
    five_hour: Option<Ratio>,
    weekly: Option<Ratio>,
    fable: Option<Ratio>,
    sonnet: Option<Ratio>,
    tokens: Option<Ratio>,
    requests: Option<Ratio>,
}

impl Overrides {
    /// A table with an entry for each bucket given, and `default` for the
    /// others.
    #[must_use]
    pub fn new(
        default: Option<Ratio>,
        five_hour: Option<Ratio>,
        weekly: Option<Ratio>,
        fable: Option<Ratio>,
        sonnet: Option<Ratio>,
    ) -> Overrides {
        Overrides {
            default,
            five_hour,
            weekly,
            fable,
            sonnet,
            tokens: None,
            requests: None,
        }
    }

    /// Attaches optional API-key `tokens` and `requests` overrides.
    #[must_use]
    pub fn with_api_thresholds(self, tokens: Option<Ratio>, requests: Option<Ratio>) -> Overrides {
        Overrides {
            tokens,
            requests,
            ..self
        }
    }

    /// The table's `default`, for every bucket it does not list, or `None`
    /// when it has none and those buckets take the pool's threshold.
    #[must_use]
    pub fn default_ratio(&self) -> Option<Ratio> {
        self.default
    }

    /// The table's own entry for `bucket`, not counting its default.
    #[must_use]
    pub fn own(&self, bucket: Bucket) -> Option<Ratio> {
        match bucket {
            Bucket::FiveHour => self.five_hour,
            Bucket::Weekly => self.weekly,
            Bucket::Fable => self.fable,
            Bucket::Sonnet => self.sonnet,
            Bucket::Tokens => self.tokens,
            Bucket::Requests => self.requests,
        }
    }
}

/// Whether a request's advisor model narrows the accounts that may serve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AdvisorEligibility {
    /// The account must serve the advisor's model as well as the request's.
    #[default]
    Strict,
    /// The advisor's model stops being a filter when honoring it would leave
    /// out accounts that could serve the request.
    Prefer,
}

/// Storm-control ramp limiting concurrent in-flight requests on an account
/// that just started taking traffic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ramp {
    enabled: bool,
    start: f64,
    step: f64,
    every: Duration,
    window: Duration,
}

/// Sound because [`Ramp::new`] rejects `NaN` and infinities.
impl Eq for Ramp {}

impl Ramp {
    /// Builds a ramp starting at `start` concurrent requests, increasing by
    /// `step` after each `every` interval, and lifting completely after
    /// `window`.
    ///
    /// Both `start` and `step` may be fractional.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRamp`] when `start` or `step` is not finite and
    /// positive, or when `every` or `window` is zero.
    pub fn new(
        enabled: bool,
        start: f64,
        step: f64,
        every: Duration,
        window: Duration,
    ) -> Result<Ramp, Error> {
        let count = |n: f64| n.is_finite() && n > 0.0;
        if !count(start) || !count(step) || every.is_zero() || window.is_zero() {
            return Err(Error::InvalidRamp);
        }
        Ok(Ramp {
            enabled,
            start,
            step,
            every,
            window,
        })
    }

    /// Whether storm control is on.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// How many requests may wait at the ramp's start.
    #[must_use]
    pub fn start(&self) -> f64 {
        self.start
    }

    /// How many more may wait after each step.
    #[must_use]
    pub fn step(&self) -> f64 {
        self.step
    }

    /// The length of a step.
    #[must_use]
    pub fn every(&self) -> Duration {
        self.every
    }

    /// How long after its start a ramp ends.
    #[must_use]
    pub fn window(&self) -> Duration {
        self.window
    }
}

/// On, 1, +1 every 250 ms, for 30 seconds.
impl Default for Ramp {
    fn default() -> Ramp {
        RAMP_DEFAULT
    }
}

/// Pool-wide routing and lifecycle settings.
///
/// Starts from [`Settings::default`], with named builder methods (`with_*`) so
/// values of the same type cannot be swapped accidentally:
///
/// ```
/// use tug_domain::{AdvisorEligibility, Settings};
///
/// let settings = Settings::default()
///     .with_advisor(AdvisorEligibility::Prefer)
///     .with_switch_on_session_reset(false)
///     .with_hold_seconds(60);
/// assert!(!settings.prefer_soonest_weekly_reset());
/// assert_eq!(settings.hold().as_secs(), 60);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    thresholds: Thresholds,
    advisor: AdvisorEligibility,
    prefer_soonest_weekly_reset: bool,
    switch_on_session_reset: bool,
    /// Whole seconds, as the config file states them, so that a hold's end is
    /// always a whole millisecond ahead.
    hold_seconds: u32,
    ramp: Ramp,
    /// Seconds of holder inactivity before a non-permanent reservation is
    /// released.
    reservation_idle_seconds: u32,
    /// Days of session inactivity before a non-permanent session rule is
    /// pruned.
    rule_idle_days: u32,
    /// `compact_before_switch` settings. Reloaded live.
    compact_before_switch: CompactSettings,
    /// Session spreading mode (`pool.distribute_sessions`). Reloaded live.
    distribute: DistributionMode,
    /// Adaptive distribution parameters (`pool.adaptive_distribution`). Takes
    /// effect at start.
    adaptive: AdaptiveConfig,
    /// Expiry-pressure routing settings (`pool.expiry_routing`). Reloaded live.
    expiry: ExpiryRoutingSettings,
    /// Persist conversation affinity across restarts (`pool.persist_session_affinity`).
    persist_session_affinity: bool,
    /// Fleet opt-in for automatic reset redemption (`pool.auto_redeem_resets`,
    /// default `false`). Reloaded live.
    auto_redeem_resets: bool,
    /// Codex automatic reset redemption policy (`min_days_to_reset`,
    /// `max_share`, `max_per_day`). Reloaded live.
    codex_redeem_policy: CodexRedeemPolicy,
    /// Session move advice settings (`pool.session_advice`). Reloaded live.
    session_advice: SessionAdviceConfig,
}

/// Expiry-pressure routing configuration.
#[derive(Debug, Clone, Copy)]
pub struct ExpiryRoutingSettings {
    /// Whether expiry-pressure banding and ranking are active (default `false`).
    pub enabled: bool,
    /// Ratio tolerance for top pressure band (`>= 1.0`, default `1.5`).
    pub tolerance: f64,
    /// Whether weekly window rollovers preempt sticky cursors/pins (default `true`).
    pub preempt: bool,
    /// Hours before a deadline within which out-of-band pins are reclaimed
    /// (`0.0` = off, default `0.0`).
    pub reclaim_hours: f64,
    /// Allow reclaim moves across different organizations (default `false`).
    pub reclaim_across_organizations: bool,
}

impl Default for ExpiryRoutingSettings {
    fn default() -> ExpiryRoutingSettings {
        ExpiryRoutingSettings {
            enabled: false,
            tolerance: 1.5,
            preempt: true,
            reclaim_hours: 0.0,
            reclaim_across_organizations: false,
        }
    }
}

impl PartialEq for ExpiryRoutingSettings {
    fn eq(&self, other: &Self) -> bool {
        self.enabled == other.enabled
            && self.tolerance.to_bits() == other.tolerance.to_bits()
            && self.preempt == other.preempt
            && self.reclaim_hours.to_bits() == other.reclaim_hours.to_bits()
            && self.reclaim_across_organizations == other.reclaim_across_organizations
    }
}

impl Eq for ExpiryRoutingSettings {}

impl ExpiryRoutingSettings {
    /// Builds validated expiry-routing settings: finite non-negative
    /// `tolerance` is clamped to `>= 1.0` (`0` clamps to `1.0`, the strictest
    /// band), and `reclaim_hours` must be finite `>= 0.0`.
    /// # Errors
    /// [`Error::InvalidExpiryRouting`] on negative or non-finite numbers.
    pub fn new(
        enabled: bool,
        tolerance: f64,
        preempt: bool,
        reclaim_hours: f64,
        reclaim_across_organizations: bool,
    ) -> Result<ExpiryRoutingSettings, Error> {
        if !tolerance.is_finite() || tolerance < 0.0 {
            return Err(Error::InvalidExpiryRouting(
                "tolerance must be a finite number >= 0",
            ));
        }
        if !reclaim_hours.is_finite() || reclaim_hours < 0.0 {
            return Err(Error::InvalidExpiryRouting(
                "reclaim_hours must be a finite number >= 0",
            ));
        }
        Ok(ExpiryRoutingSettings {
            enabled,
            tolerance: tolerance.max(1.0),
            preempt,
            reclaim_hours: if reclaim_hours == 0.0 {
                0.0
            } else {
                reclaim_hours
            },
            reclaim_across_organizations,
        })
    }
}

impl Settings {
    /// Builds pool settings from the core startup fields.
    ///
    /// Truncates `hold` to whole seconds so hold deadlines fall on whole
    /// millisecond boundaries. Prefer [`Settings::default`] chained with
    /// `with_*` builders in tests and callers that override only a subset of
    /// fields.
    #[must_use]
    pub fn new(
        thresholds: Thresholds,
        advisor: AdvisorEligibility,
        prefer_soonest_weekly_reset: bool,
        switch_on_session_reset: bool,
        hold: Duration,
        ramp: Ramp,
    ) -> Settings {
        Settings {
            thresholds,
            advisor,
            prefer_soonest_weekly_reset,
            switch_on_session_reset,
            hold_seconds: u32::try_from(hold.as_secs()).unwrap_or(u32::MAX),
            ramp,
            reservation_idle_seconds: DEFAULT_RESERVATION_IDLE_SECONDS,
            rule_idle_days: DEFAULT_RULE_IDLE_DAYS,
            compact_before_switch: CompactSettings::disabled(),
            distribute: DistributionMode::Off,
            adaptive: AdaptiveConfig::default(),
            expiry: ExpiryRoutingSettings::default(),
            persist_session_affinity: false,
            auto_redeem_resets: false,
            codex_redeem_policy: CodexRedeemPolicy::default(),
            session_advice: SessionAdviceConfig::default(),
        }
    }

    /// These settings with the pool's `thresholds`.
    #[must_use]
    pub fn with_thresholds(self, thresholds: Thresholds) -> Settings {
        Settings { thresholds, ..self }
    }

    /// These settings with `advisor` deciding whether an advisor narrows the
    /// accounts.
    #[must_use]
    pub fn with_advisor(self, advisor: AdvisorEligibility) -> Settings {
        Settings { advisor, ..self }
    }

    /// These settings with a sooner weekly reset of the same priority taking
    /// the traffic, or not.
    #[must_use]
    pub fn with_prefer_soonest_weekly_reset(self, on: bool) -> Settings {
        Settings {
            prefer_soonest_weekly_reset: on,
            ..self
        }
    }

    /// These settings with a 5-hour reset moving the pool to an account
    /// whose weekly window ends sooner, or not.
    #[must_use]
    pub fn with_switch_on_session_reset(self, on: bool) -> Settings {
        Settings {
            switch_on_session_reset: on,
            ..self
        }
    }

    /// These settings with a request waiting up to `seconds` in all for an
    /// account to come free.
    #[must_use]
    pub fn with_hold_seconds(self, seconds: u32) -> Settings {
        Settings {
            hold_seconds: seconds,
            ..self
        }
    }

    /// These settings with `ramp` as storm control.
    #[must_use]
    pub fn with_ramp(self, ramp: Ramp) -> Settings {
        Settings { ramp, ..self }
    }

    /// These settings with a non-permanent reservation released after `seconds`
    /// of holder inactivity.
    #[must_use]
    pub fn with_reservation_idle_seconds(self, seconds: u32) -> Settings {
        Settings {
            reservation_idle_seconds: seconds,
            ..self
        }
    }

    /// These settings with non-permanent session rules pruned after `days` of
    /// inactivity.
    #[must_use]
    pub fn with_rule_idle_days(self, days: u32) -> Settings {
        Settings {
            rule_idle_days: days,
            ..self
        }
    }

    /// These settings with `compact_before_switch`.
    #[must_use]
    pub fn with_compact_before_switch(self, compact: CompactSettings) -> Settings {
        Settings {
            compact_before_switch: compact,
            ..self
        }
    }

    /// These settings with `pool.distribute_sessions`.
    #[must_use]
    pub fn with_distribute(self, distribute: DistributionMode) -> Settings {
        Settings { distribute, ..self }
    }

    /// These settings with `pool.adaptive_distribution`.
    #[must_use]
    pub fn with_adaptive(self, adaptive: AdaptiveConfig) -> Settings {
        Settings { adaptive, ..self }
    }

    /// These settings with `pool.expiry_routing`.
    #[must_use]
    pub fn with_expiry(self, expiry: ExpiryRoutingSettings) -> Settings {
        Settings { expiry, ..self }
    }

    /// These settings with `pool.persist_session_affinity`.
    #[must_use]
    pub fn with_persist_session_affinity(self, persist: bool) -> Settings {
        Settings {
            persist_session_affinity: persist,
            ..self
        }
    }

    /// These settings with `pool.auto_redeem_resets`.
    #[must_use]
    pub fn with_auto_redeem_resets(self, on: bool) -> Settings {
        Settings {
            auto_redeem_resets: on,
            ..self
        }
    }

    /// These settings with the Codex automatic reset redemption policy.
    #[must_use]
    pub fn with_codex_redeem_policy(self, codex_redeem_policy: CodexRedeemPolicy) -> Settings {
        Settings {
            codex_redeem_policy,
            ..self
        }
    }

    /// These settings with `pool.session_advice`.
    #[must_use]
    pub fn with_session_advice(self, session_advice: SessionAdviceConfig) -> Settings {
        Settings {
            session_advice,
            ..self
        }
    }

    /// The pool's thresholds.
    #[must_use]
    pub fn thresholds(&self) -> &Thresholds {
        &self.thresholds
    }

    /// Whether an advisor narrows the accounts.
    #[must_use]
    pub fn advisor(&self) -> AdvisorEligibility {
        self.advisor
    }

    /// Whether a sooner weekly reset of the same priority takes the traffic.
    #[must_use]
    pub fn prefer_soonest_weekly_reset(&self) -> bool {
        self.prefer_soonest_weekly_reset
    }

    /// Whether a 5-hour reset may move the pool to an account whose weekly
    /// window ends sooner.
    #[must_use]
    pub fn switch_on_session_reset(&self) -> bool {
        self.switch_on_session_reset
    }

    /// How long a request may wait in all for an account to come free, a whole
    /// number of seconds. It takes effect at a restart.
    #[must_use]
    pub fn hold(&self) -> Duration {
        Duration::from_secs(u64::from(self.hold_seconds))
    }

    /// Storm control. It takes effect at a restart.
    #[must_use]
    pub fn ramp(&self) -> &Ramp {
        &self.ramp
    }

    /// How long a non-permanent reservation stands with no request from its
    /// holder before it is released.
    #[must_use]
    pub fn reservation_idle(&self) -> Duration {
        Duration::from_secs(u64::from(self.reservation_idle_seconds))
    }

    /// How long a non-permanent session rule stands with no request from its
    /// session before it is pruned.
    #[must_use]
    pub fn rule_idle(&self) -> Duration {
        Duration::from_secs(u64::from(self.rule_idle_days).saturating_mul(24 * 60 * 60))
    }

    /// Whole seconds configured for `reservation_idle`.
    #[must_use]
    pub fn reservation_idle_seconds(&self) -> u32 {
        self.reservation_idle_seconds
    }

    /// Whole days configured for `rule_idle`.
    #[must_use]
    pub fn rule_idle_days(&self) -> u32 {
        self.rule_idle_days
    }

    /// `compact_before_switch` settings.
    #[must_use]
    pub fn compact_before_switch(&self) -> CompactSettings {
        self.compact_before_switch
    }

    /// Session distribution mode (`pool.distribute_sessions`).
    #[must_use]
    pub fn distribute(&self) -> DistributionMode {
        self.distribute
    }

    /// Startup-only adaptive distribution configuration.
    #[must_use]
    pub fn adaptive(&self) -> &AdaptiveConfig {
        &self.adaptive
    }

    /// Expiry-pressure routing configuration (`pool.expiry_routing`).
    #[must_use]
    pub fn expiry(&self) -> ExpiryRoutingSettings {
        self.expiry
    }

    /// Whether conversation affinity persists across restarts.
    #[must_use]
    pub fn persist_session_affinity(&self) -> bool {
        self.persist_session_affinity
    }

    /// Whether automatic reset redemption is armed at the fleet level.
    #[must_use]
    pub fn auto_redeem_resets(&self) -> bool {
        self.auto_redeem_resets
    }

    /// Codex automatic reset redemption policy.
    #[must_use]
    pub fn codex_redeem_policy(&self) -> CodexRedeemPolicy {
        self.codex_redeem_policy
    }

    /// Session move advice settings (`pool.session_advice`).
    #[must_use]
    pub fn session_advice(&self) -> SessionAdviceConfig {
        self.session_advice
    }

    /// The settings in force after a reload that read `new`: every setting
    /// but the hold, the ramp, and `adaptive_distribution`, which keep the
    /// values the pool started with.
    pub(crate) fn reloaded(&self, new: &Settings) -> Settings {
        Settings {
            hold_seconds: self.hold_seconds,
            ramp: self.ramp,
            adaptive: self.adaptive,
            ..*new
        }
    }
}

/// Tug's defaults: thresholds of 0.98, `Strict`, no preference for a sooner
/// reset, the switch on a 5-hour reset on, no hold, and the default ramp.
impl Default for Settings {
    fn default() -> Settings {
        Settings {
            thresholds: Thresholds::default(),
            advisor: AdvisorEligibility::Strict,
            prefer_soonest_weekly_reset: false,
            switch_on_session_reset: true,
            hold_seconds: 0,
            ramp: Ramp::default(),
            reservation_idle_seconds: DEFAULT_RESERVATION_IDLE_SECONDS,
            rule_idle_days: DEFAULT_RULE_IDLE_DAYS,
            compact_before_switch: CompactSettings::disabled(),
            distribute: DistributionMode::Off,
            adaptive: AdaptiveConfig::default(),
            expiry: ExpiryRoutingSettings::default(),
            persist_session_affinity: false,
            auto_redeem_resets: false,
            codex_redeem_policy: CodexRedeemPolicy::default(),
            session_advice: SessionAdviceConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each setting is given by its own name and lands in its own place,
    /// the two switches included, and the hold is whole seconds, also when
    /// a length with a part of a second is given.
    #[test]
    fn each_setting_is_set_by_its_own_name() {
        let given = Duration::from_micros(2_000_500);
        let kept = Settings::new(
            Thresholds::default(),
            AdvisorEligibility::Strict,
            false,
            true,
            given,
            Ramp::default(),
        );
        assert_eq!(kept.hold(), Duration::from_secs(2));
        let fable = Ratio::new(0.9).unwrap();
        let thresholds = Thresholds::new(DEFAULT_THRESHOLD, None, None, Some(fable), None);
        let ramp = Ramp::new(
            false,
            2.0,
            0.5,
            Duration::from_secs(1),
            Duration::from_secs(9),
        );
        let ramp = ramp.unwrap();
        let only_prefer = Settings::default().with_prefer_soonest_weekly_reset(true);
        let only_switch = Settings::default().with_switch_on_session_reset(false);
        let switches = |s: Settings| (s.prefer_soonest_weekly_reset(), s.switch_on_session_reset());
        assert_eq!(switches(only_prefer), (true, true));
        assert_eq!(switches(only_switch), (false, false));
        let all = Settings::default()
            .with_thresholds(thresholds)
            .with_advisor(AdvisorEligibility::Prefer)
            .with_hold_seconds(90)
            .with_ramp(ramp);
        let found = (*all.thresholds(), all.advisor(), all.hold(), *all.ramp());
        let expected = (
            thresholds,
            AdvisorEligibility::Prefer,
            Duration::from_secs(90),
            ramp,
        );
        assert_eq!(found, expected);
    }
}
