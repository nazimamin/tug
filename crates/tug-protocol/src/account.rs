//! Account listings, creation, credential rotation, routing, and lifecycle
//! actions (`/v1/accounts` and `/v1/accounts/{id}/*`).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::common::{Family, Provider};
use crate::open::open_enum;
use crate::probe::{OutsideSpend, WindowForecast};
use crate::settings::Thresholds;
use crate::text::{Secret, Text};
use crate::time::Timestamp;

/// Response body of `GET /v1/accounts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountList {
    /// All accounts in the pool, in pool order.
    pub accounts: Vec<Account>,
    /// ID of the last event reflected in this list.
    pub last_event: Text,
}

/// Public view of one pooled account.
///
/// Never contains OAuth tokens or API keys. `Debug` prints `[redacted]` for
/// `name` because account names are often email addresses.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Account {
    /// Stable numeric account ID, never reused after removal.
    pub id: u64,
    /// Account display name (redacted in `Debug`).
    pub name: Text,
    /// Upstream provider this account belongs to.
    pub provider: Provider,
    /// Authentication mode (`oauth` or `api_key`).
    #[serde(default)]
    pub auth_kind: AuthKind,
    /// Routing priority where lower numbers are preferred.
    pub priority: i32,
    /// Whether the operator has disabled this account.
    pub disabled: bool,
    /// Whether this account is currently its provider's default account.
    pub current: bool,
    /// Current health state (`ok`, `resting`, or `error`).
    pub state: AccountState,
    /// First reason this account cannot serve requests right now, or `None`
    /// when it is eligible.
    pub cannot_serve: Option<CannotServe>,
    /// Observed quota windows, spend readouts, and rate limits.
    pub quota: Quota,
    /// OAuth login lifecycle timestamps, when this account has an OAuth login.
    pub login: Option<Login>,
    /// How this account's credential was acquired (`login` or `import`), or
    /// `None` for accounts created via `POST /v1/accounts`.
    pub source: Option<Source>,
    /// Provider identity metadata decoded from the credential, or `None` if
    /// unavailable.
    pub identity: Option<Identity>,
    /// Subscription plan and tier metadata reported by the provider.
    pub plan: Plan,
    /// Per-account switch thresholds from `config.toml`, when configured.
    ///
    /// A scalar config threshold appears as `default` alone. Any bucket omitted
    /// from a per-bucket table falls back to the pool threshold.
    pub switch_threshold: Option<Thresholds>,
    /// Active organization sign-in denial state, while blocking traffic.
    pub entitlement: Option<Entitlement>,
    /// When the cooldown after an upstream billing refusal expires, if active.
    pub billing_until: Option<Timestamp>,
    /// When the cooldown after an API-key HTTP 401 rejection expires, if active.
    #[serde(default)]
    pub credential_until: Option<Timestamp>,
    /// Consecutive API-key HTTP 401 rejections driving the escalating cooldown
    /// ladder.
    #[serde(default)]
    pub credential_rejections: u32,
    /// Model families currently held off this account because its plan
    /// requires usage credits for them.
    pub credits: Vec<CreditsHold>,
    /// Per-family serving eligibility (Opus, plus Fable once the account holds
    /// a Fable quota reading).
    pub serves: Vec<FamilyServes>,
    /// Timestamp when the operator cordoned this account, or `None` when
    /// uncordoned.
    #[serde(default)]
    pub cordoned_at: Option<Timestamp>,
    /// Remaining live conversations or in-flight work draining off this
    /// account (`0` when safe to disable or remove).
    #[serde(default)]
    pub cordon_remaining: u32,
    /// Explicit display order from `accounts.<name>.display_order`, when set.
    #[serde(default)]
    pub display_order: Option<i32>,
    /// Most recently served models on this account, newest first (up to 8).
    #[serde(default)]
    pub recent_models: Vec<RecentModel>,
    /// Active or remembered Codex model-unsupported denials on this account.
    #[serde(default)]
    pub model_denials: Vec<ModelDenial>,
    /// Active plan-lapse notice when a profile recheck stopped showing the
    /// account's Max or Pro subscription.
    #[serde(default)]
    pub subscription_lost: Option<SubscriptionLost>,
    /// Tracked outside-proxy weekly spend floors keyed by canonical bucket.
    #[serde(default)]
    pub outside_spend: BTreeMap<String, OutsideSpend>,
    /// Per-window smoothed burn-rate forecasts keyed by canonical weekly bucket.
    #[serde(default)]
    pub forecast: BTreeMap<String, WindowForecast>,
    /// Operator-configured account end time (`accounts.<name>.ends_at`), when set.
    #[serde(default)]
    pub ends_at: Option<Timestamp>,
    /// Per-account hard usage cap (`accounts.<name>.max_usage`), when set.
    #[serde(default)]
    pub max_usage: Option<UsageCap>,
    /// Per-account monthly extra-usage spend cap (`accounts.<name>.max_spend`)
    /// in major currency units, when set.
    #[serde(default)]
    pub max_spend: Option<f64>,
    /// Whether paid extra-usage fallback is enabled (`accounts.<name>.allow_extra_usage`).
    #[serde(default)]
    pub allow_extra_usage: bool,
    /// Whether extra usage is preferred ahead of metered API capacity
    /// (`accounts.<name>.prefer_extra_usage`).
    #[serde(default)]
    pub prefer_extra_usage: bool,
    /// Whether this account is currently serving traffic on paid extra-usage
    /// fallback.
    #[serde(default)]
    pub on_extra_usage: bool,
    /// Extra-usage fallback tier (`free` or `paid`) when eligible for fallback.
    #[serde(default)]
    pub fallback_tier: Option<FallbackTier>,
    /// Whether automatic dry-pool reset redemption may spend grants or credits
    /// on this account (`accounts.<name>.auto_redeem_reset`, default `true`).
    #[serde(default = "default_true")]
    pub auto_redeem_reset: bool,
    /// Per-account model allowlist patterns (`accounts.<name>.allowed_models`).
    /// An empty list allows every model.
    #[serde(default)]
    pub allowed_models: Vec<Text>,
    /// Masked per-account egress routing proxy URL (`accounts.<name>.routing`),
    /// when configured. Never contains a proxy password.
    #[serde(default)]
    pub routing: Option<Text>,
    /// Ephemeral cooldown expiration when this account's routing proxy could
    /// not be reached, or `None`.
    #[serde(default)]
    pub routing_failed_until: Option<Timestamp>,
    /// Per-account custom upstream base URL (`accounts.<name>.upstream`), when
    /// configured.
    #[serde(default)]
    pub upstream: Option<Text>,
    /// Whether `upstream` targets a local or loopback address.
    #[serde(default)]
    pub is_local_upstream: bool,
    /// Whether this account's custom upstream preserves Anthropic
    /// message-thread state (`accounts.<name>.message_threads`).
    #[serde(default)]
    pub message_threads: bool,
    /// Prepaid API credit or spend snapshot (`accounts.<name>.credit`), when
    /// configured on a direct Anthropic API-key account. Never carries
    /// `admin_key`.
    #[serde(default)]
    pub credit: Option<AccountCredit>,
    /// Latest probed third-party backend quota or balance snapshot, if any.
    #[serde(default)]
    pub backend_quota: Option<BackendQuota>,
    /// External credential file path watched for automatic sync
    /// (`accounts.<name>.import_from`), when configured.
    #[serde(default)]
    pub import_from: Option<Text>,
}

const fn default_true() -> bool {
    true
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("id", &self.id)
            .field("name", &Redacted)
            .field("provider", &self.provider)
            .field("auth_kind", &self.auth_kind)
            .field("priority", &self.priority)
            .field("disabled", &self.disabled)
            .field("current", &self.current)
            .field("state", &self.state)
            .field("cannot_serve", &self.cannot_serve)
            .field("quota", &self.quota)
            .field("login", &self.login)
            .field("source", &self.source)
            .field("identity", &self.identity)
            .field("plan", &self.plan)
            .field("switch_threshold", &self.switch_threshold)
            .field("entitlement", &self.entitlement)
            .field("billing_until", &self.billing_until)
            .field("credential_until", &self.credential_until)
            .field("credential_rejections", &self.credential_rejections)
            .field("credits", &self.credits)
            .field("serves", &self.serves)
            .field("cordoned_at", &self.cordoned_at)
            .field("cordon_remaining", &self.cordon_remaining)
            .field("display_order", &self.display_order)
            .field("recent_models", &self.recent_models)
            .field("model_denials", &self.model_denials)
            .field("subscription_lost", &self.subscription_lost)
            .field("outside_spend", &self.outside_spend)
            .field("forecast", &self.forecast)
            .field("ends_at", &self.ends_at)
            .field("max_usage", &self.max_usage)
            .field("max_spend", &self.max_spend)
            .field("allow_extra_usage", &self.allow_extra_usage)
            .field("prefer_extra_usage", &self.prefer_extra_usage)
            .field("on_extra_usage", &self.on_extra_usage)
            .field("fallback_tier", &self.fallback_tier)
            .field("auto_redeem_reset", &self.auto_redeem_reset)
            .field("allowed_models", &self.allowed_models)
            .field("routing", &self.routing)
            .field("routing_failed_until", &self.routing_failed_until)
            .field("upstream", &self.upstream)
            .field("is_local_upstream", &self.is_local_upstream)
            .field("message_threads", &self.message_threads)
            .field("credit", &self.credit)
            .field("backend_quota", &self.backend_quota)
            .field("import_from", &self.import_from)
            .finish()
    }
}

open_enum! {
    /// Data source of a prepaid API credit reading (`accounts.<name>.credit`).
    pub enum CreditSource {
        /// Authoritative organization spend from Anthropic's Admin API cost report.
        Admin = "admin",
        /// Local estimate calculated from replies served through this proxy.
        Local = "local",
    }
    /// An unrecognized credit source sent by a newer server.
    Unknown
}

/// Model that could not be priced locally during a prepaid credit cycle.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreditUnpricedModel {
    /// Model ID (or `"(other models)"` once the model list cap is reached).
    pub model: Text,
    /// Number of unpriced replies on this model in the current cycle.
    pub replies: u64,
    /// Pricing table reason (for example `"no price for this model"`).
    pub reason: Text,
}

/// Summary of unpriced replies making a local credit estimate incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreditIncomplete {
    /// Total unpriced replies in the current cycle.
    pub replies: u64,
    /// Per-model breakdown of unpriced replies.
    pub models: Vec<CreditUnpricedModel>,
}

/// Most recent Admin API cost-report error (never contains the admin key).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreditError {
    /// Error category (`"credential"`, `"http"`, `"network"`, or `"parse"`).
    pub kind: Text,
    /// Upstream HTTP status code when one was received.
    pub status: Option<u16>,
    /// Safe sanitized error summary.
    pub message: Text,
    /// Timestamp when the error occurred.
    pub at: Timestamp,
}

/// Prepaid API credit or pay-as-you-go spend snapshot (`accounts.<name>.credit`).
///
/// Never carries `admin_key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountCredit {
    /// Reading source (`admin` or `local`).
    pub source: CreditSource,
    /// `true` when `source` is [`CreditSource::Local`].
    pub estimate: bool,
    /// `true` when `source` is [`CreditSource::Local`] (remaining allowance is
    /// an upper bound because off-proxy spend is unseen).
    pub upper_bound: bool,
    /// ISO currency code (for example `"USD"`).
    pub currency: Text,
    /// Decimal places per major currency unit (for example `2` for cents).
    pub exponent: u8,
    /// Monthly credit allowance in minor units (US cents), or `None` in
    /// pay-as-you-go spend mode.
    #[serde(default)]
    pub amount_minor: Option<i64>,
    /// Spent minor units in the current cycle, or `None` before the first admin read.
    pub spent_minor: Option<i64>,
    /// Remaining minor units clamped at `0`, or `None` in pay-as-you-go mode
    /// or before the first admin read.
    pub remaining_minor: Option<i64>,
    /// Minor units spent past `amount_minor` (`0` when within allowance), or `None`.
    pub exceeded_minor: Option<i64>,
    /// `spent_minor / amount_minor` fraction, or `None` in pay-as-you-go mode.
    pub used_fraction: Option<f64>,
    /// Optional workspace scope for Admin Cost Report filtering (`"default"`,
    /// `"auto"`, or a workspace ID such as `wrkspc_...`), or `None` for
    /// org-wide totals.
    #[serde(default)]
    pub workspace_id: Option<Text>,
    /// Inclusive UTC start of the current monthly cycle.
    pub cycle_start: Timestamp,
    /// Exclusive UTC end of the current monthly cycle.
    pub cycle_end: Timestamp,
    /// Timestamp of the reading, if available.
    pub as_of: Option<Timestamp>,
    /// When the local ledger began tracking this cycle (`None` in admin mode).
    pub tracked_since: Option<Timestamp>,
    /// Timestamp of the last reply booked locally (`None` in admin mode).
    pub last_reply_at: Option<Timestamp>,
    /// Number of replies booked locally in this cycle (`None` in admin mode).
    pub replies: Option<u64>,
    /// Scheduled time of the next Admin API refresh (`None` in local mode).
    pub next_refresh_at: Option<Timestamp>,
    /// Present when one or more local replies could not be priced.
    pub incomplete: Option<CreditIncomplete>,
    /// Present when the last Admin API read failed.
    pub error: Option<CreditError>,
}

/// One structured quota window reported by a third-party custom upstream.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BackendQuotaWindow {
    /// Used fraction in `0.0..=1.0`.
    pub utilization: f64,
    /// Optional window reset timestamp.
    pub reset_at: Option<Timestamp>,
}

/// Structured quota windows reported by a third-party custom upstream.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BackendQuotaWindows {
    /// Five-hour session window.
    pub five_hour: Option<BackendQuotaWindow>,
    /// Weekly window.
    pub weekly: Option<BackendQuotaWindow>,
    /// Monthly window.
    pub monthly: Option<BackendQuotaWindow>,
}

/// Normalized quota or balance reading for a third-party custom upstream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BackendQuota {
    /// Short row label (`"Balance"` or `"Plan"`).
    pub label: Text,
    /// Human-readable summary (for example `"$26.11"` or `"5h 40%"`).
    pub text: Text,
    /// Governing used fraction in `0.0..=1.0` for percentage-based backends.
    pub utilization: Option<f64>,
    /// Timestamp of this reading.
    pub at: Timestamp,
    /// Structured windows when the backend publishes them.
    pub windows: Option<BackendQuotaWindows>,
}

/// Per-account hard usage cap (`accounts.<name>.max_usage`), specified either
/// as a scalar across every bucket (`all`) or per-bucket overrides.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UsageCap {
    /// Single cap applied across every bucket when configured as a scalar.
    #[serde(default)]
    pub all: Option<f64>,
    /// Fallback cap for unlisted buckets in a per-bucket table.
    #[serde(default)]
    pub default: Option<f64>,
    /// Cap for the 5-hour session window.
    #[serde(default)]
    pub unified5h: Option<f64>,
    /// Cap for the shared 7-day weekly window.
    #[serde(default)]
    pub unified7d: Option<f64>,
    /// Cap for Sonnet's 7-day weekly window.
    #[serde(default)]
    pub unified7d_sonnet: Option<f64>,
    /// Cap for Fable's 7-day weekly window.
    #[serde(default)]
    pub unified7d_fable: Option<f64>,
    /// Cap for API-key token rate limits.
    #[serde(default)]
    pub tokens: Option<f64>,
    /// Cap for API-key request rate limits.
    #[serde(default)]
    pub requests: Option<f64>,
}

open_enum! {
    /// Extra-usage fallback tier used when normal pool capacity is exhausted.
    pub enum FallbackTier {
        /// Included quota remaining between switch threshold and `1.0`.
        Free = "free",
        /// Paid extra-usage overage (`allow_extra_usage = true`).
        Paid = "paid",
    }
    /// An unrecognized fallback tier sent by a newer server.
    Unknown
}

/// Health state of an account, tagged by `kind`.
///
/// Example: `{"kind":"resting","until":"2026-11-28T09:30:00.000Z"}`.
/// Unrecognized `kind` tags from newer servers deserialize as `Unknown` and
/// drop unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccountState {
    /// Account is healthy.
    Ok,
    /// Account hit a rate limit and rests until `until`.
    Resting {
        /// Timestamp when the rest ends.
        until: Timestamp,
    },
    /// Account is blocked in an error state until repaired by a command or new
    /// sign-in.
    Error {
        /// Machine-readable error code.
        code: AccountErrorCode,
        /// Sanitized message reported by the provider.
        detail: Text,
        /// Timestamp when the error state began.
        since: Option<Timestamp>,
        /// Provider repair URL, when one was supplied.
        link: Option<Text>,
        /// Suggested CLI repair command (such as `tug login`).
        remedy: Option<Text>,
    },
    /// An unrecognized state sent by a newer server. Never emitted by a server.
    #[serde(other)]
    Unknown,
}

open_enum! {
    /// Machine-readable reason an account entered [`AccountState::Error`].
    pub enum AccountErrorCode {
        /// Provider rejected OAuth token refresh.
        RefreshRejected = "refresh_rejected",
        /// Provider returned HTTP 401 on a non-renewable credential.
        CredentialRejected = "credential_rejected",
        /// Provider requires account identity verification.
        VerificationRequired = "verification_required",
        /// Provider placed the account on hold.
        AccountOnHold = "account_on_hold",
        /// Provider placed the organization on hold.
        OrganizationOnHold = "organization_on_hold",
        /// Provider disabled the organization.
        OrganizationDisabled = "organization_disabled",
        /// Endpoint is restricted in the account's region.
        RestrictedRegimeEndpoint = "restricted_regime_endpoint",
        /// Request originated outside the organization's allowed IP range.
        IpNotInAllowedRange = "ip_not_in_allowed_range",
    }
    /// An unrecognized error code sent by a newer server.
    Unknown
}

open_enum! {
    /// Upstream authentication mechanism for an account.
    pub enum AuthKind {
        /// OAuth subscription credentials using bearer tokens.
        OAuth = "oauth",
        /// Direct provider API key authentication.
        ApiKey = "api_key",
    }
    /// An unrecognized authentication kind sent by a newer server.
    Unknown
}

#[allow(clippy::derivable_impls)]
impl Default for AuthKind {
    fn default() -> AuthKind {
        AuthKind::OAuth
    }
}

impl AuthKind {
    fn is_oauth(&self) -> bool {
        *self == AuthKind::OAuth
    }
}

/// Per-minute rate-limit readings reported for an Anthropic API-key account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApiQuota {
    /// Combined per-minute token limit (`> 0`), if known.
    pub tokens_limit: Option<u64>,
    /// Remaining combined tokens in the current minute window, if known.
    pub tokens_remaining: Option<i64>,
    /// Per-minute request limit (`> 0`), if known.
    pub requests_limit: Option<u64>,
    /// Remaining requests in the current minute window, if known.
    pub requests_remaining: Option<i64>,
    /// Primary per-minute rate-limit reset time, if known.
    pub resets_at: Option<Timestamp>,
    /// Dedicated reset time for the requests-per-minute bucket, if known.
    #[serde(default)]
    pub requests_resets_at: Option<Timestamp>,
    /// Per-minute input token limit (input tokens per minute, `> 0`), if known.
    #[serde(default)]
    pub input_tokens_limit: Option<u64>,
    /// Remaining input tokens in the current minute window, if known.
    #[serde(default)]
    pub input_tokens_remaining: Option<i64>,
    /// Reset time for the input-tokens-per-minute bucket, if known.
    #[serde(default)]
    pub input_tokens_resets_at: Option<Timestamp>,
    /// Per-minute output token limit (output tokens per minute, `> 0`), if known.
    #[serde(default)]
    pub output_tokens_limit: Option<u64>,
    /// Remaining output tokens in the current minute window, if known.
    #[serde(default)]
    pub output_tokens_remaining: Option<i64>,
    /// Reset time for the output-tokens-per-minute bucket, if known.
    #[serde(default)]
    pub output_tokens_resets_at: Option<Timestamp>,
}

/// Quota windows, extra-usage spend readout, banked reset counts, and API rate
/// limits for one account.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Quota {
    /// Shared 5-hour session window.
    pub five_hour: QuotaWindow,
    /// Shared 7-day weekly window.
    pub weekly: QuotaWindow,
    /// Fable-specific weekly window.
    pub fable: QuotaWindow,
    /// Sonnet-specific weekly window, when reported by the usage probe.
    #[serde(default)]
    pub sonnet: QuotaWindow,
    /// Whether the plan meters a 5-hour window (`false` once confirmed absent,
    /// `None` before observed).
    pub five_hour_stated: Option<bool>,
    /// Whether the plan meters a weekly window (`false` once confirmed absent,
    /// `None` before observed).
    pub weekly_stated: Option<bool>,
    /// Most recent overall quota verdict reported by the provider.
    pub verdict: Option<QuotaVerdict>,
    /// Named Codex model-family weekly buckets, when observed.
    #[serde(default)]
    pub codex_buckets: Vec<CodexBucket>,
    /// Codex model-to-active-limit mappings learned from response headers.
    #[serde(default)]
    pub codex_model_limits: Vec<CodexModelLimit>,
    /// Dynamic model-scoped weekly buckets reported by Anthropic's usage probe.
    #[serde(default)]
    pub scoped_weekly: Vec<ScopedWeekly>,
    /// Paid extra-usage spend readout from Anthropic's usage probe, if present.
    #[serde(default)]
    pub spend: Option<Spend>,
    /// Banked usage-limit reset counts (never carries grant IDs).
    #[serde(default)]
    pub reset_credits: Option<ResetCredits>,
    /// Per-minute token and request rate-limit state for API-key accounts.
    #[serde(default)]
    pub api: Option<ApiQuota>,
}

/// One dynamic model-scoped weekly bucket reported by Anthropic's usage probe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ScopedWeekly {
    /// Lowercased family name reported upstream.
    pub family: Text,
    /// Utilization and reset reading for this family.
    pub window: QuotaWindow,
}

/// Paid extra-usage overage spend block reported by Anthropic's usage probe.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Spend {
    /// Whether paid overage billing is enabled on this account.
    pub enabled: bool,
    /// Spend used in minor currency units (for example cents), if stated.
    pub used_minor: Option<i64>,
    /// Monthly spend limit in minor currency units, if stated.
    pub limit_minor: Option<i64>,
    /// ISO currency code (for example `"USD"`), if stated.
    pub currency: Option<Text>,
    /// Decimal places per major currency unit (`0..=6`), if stated.
    pub exponent: Option<i32>,
    /// Whether the user explicitly disabled extra usage.
    pub user_disabled: bool,
    /// Upstream disabled reason, if stated.
    pub disabled_reason: Option<Text>,
}

/// Summary of banked usage-limit reset counts (grant IDs never appear here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResetCredits {
    /// Total live resets held (`0..=99`).
    pub available: u8,
    /// Subset spendable right now (`0..=99`), if stated.
    pub applicable: Option<u8>,
    /// Soonest expiration among general grants, if any.
    pub expires_at: Option<Timestamp>,
    /// Subset of `available` that clears only the Fable weekly bucket (`0..=99`).
    pub fable: u8,
    /// Soonest expiration among Fable-only grants, if any.
    pub fable_expires_at: Option<Timestamp>,
    /// Timestamp when these counts were last read.
    pub seen_at: Timestamp,
}

/// Persisted notice recorded when a profile recheck stops showing a paid
/// subscription plan.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SubscriptionLost {
    /// Plan that disappeared (for example `"Max"` or `"Pro"`).
    pub plan: Text,
    /// Timestamp when the lapse was first observed.
    pub since: Timestamp,
}

/// Named Codex model-family weekly bucket reported in response headers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CodexBucket {
    /// Header slug identifying the model family.
    pub slug: Text,
    /// Human display label for the bucket.
    pub name: Text,
    /// Share of the weekly window used (`0.0..=1.0+`).
    pub used: f64,
    /// When the weekly window resets, if stated.
    pub resets_at: Option<Timestamp>,
    /// When this reading was observed.
    pub seen_at: Timestamp,
}

/// Learned mapping from a Codex model ID to its active limit identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CodexModelLimit {
    /// Lowercased model ID.
    pub model: Text,
    /// Lowercased active limit identifier.
    pub limit: Text,
}

/// Recently served model entry recorded on an account.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecentModel {
    /// Model ID served.
    pub model: Text,
    /// Timestamp when this model was last served.
    pub at: Timestamp,
}

/// Model refused by a Codex subscription plan, with backoff state.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ModelDenial {
    /// Refused model ID.
    pub model: Text,
    /// Sanitized provider message, when recorded.
    pub detail: Option<Text>,
    /// Timestamp of the first denial in the current streak.
    pub since: Timestamp,
    /// Consecutive denials observed for this model.
    pub count: u32,
    /// When the backoff expires, or `None` once expired.
    pub until: Option<Timestamp>,
}

/// Observed utilization and reset timestamp for a single quota window.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QuotaWindow {
    /// Share of the window used as last reported by the provider (may exceed `1.0`).
    pub used: Option<f64>,
    /// Timestamp when the window resets, if known.
    pub resets_at: Option<Timestamp>,
    /// Timestamp when `used` was observed, if known.
    pub seen_at: Option<Timestamp>,
}

/// Overall quota verdict reported by the provider, with its observation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QuotaVerdict {
    /// Provider verdict.
    pub value: Verdict,
    /// Timestamp when the provider reported `value`.
    pub seen_at: Timestamp,
}

open_enum! {
    /// Provider quota verdict for an account.
    pub enum Verdict {
        /// Requests are allowed.
        Allowed = "allowed",
        /// Requests are allowed, though a quota limit is approaching.
        AllowedWarning = "allowed_warning",
        /// A shared quota window is exhausted.
        Rejected = "rejected",
    }
    /// An unrecognized verdict reported by the provider or added by a newer
    /// server.
    Unknown
}

/// OAuth login lifecycle timestamps for an account.
///
/// Tokens are never returned by the control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Login {
    /// Timestamp when the access token expires.
    pub expires_at: Timestamp,
    /// Timestamp when the refresh token expires, if stated by the provider.
    pub refresh_expires_at: Option<Timestamp>,
    /// Timestamp when the server last renewed this login.
    pub renewed_at: Option<Timestamp>,
    /// Whether a refresh token is stored so the server can renew this login.
    pub renewable: bool,
    /// Whether this login uses an inference-only 1-year long-lived token
    /// (`tug login --long-lived`).
    #[serde(default)]
    pub long_lived: bool,
    /// Deadline until which renewal attempts pause after a failure.
    pub held_until: Option<Timestamp>,
    /// Whether renewed tokens are active in memory but not yet written to disk.
    pub unsaved: bool,
}

open_enum! {
    /// Origin of an account's stored credential.
    pub enum Source {
        /// Interactive sign-in (`tug login`).
        Login = "login",
        /// Imported from an existing local CLI login (`tug import`).
        Import = "import",
    }
    /// An unrecognized credential source sent by a newer server.
    Unknown
}

/// Account identity metadata decoded from provider profiles or tokens.
///
/// `Debug` redacts `email`.
#[derive(Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Identity {
    /// Account email address (redacted in `Debug`).
    pub email: Option<Text>,
    /// Provider account UUID.
    pub account_uuid: Option<Text>,
    /// Organization UUID.
    pub org_uuid: Option<Text>,
    /// Organization display name.
    pub org_name: Option<Text>,
    /// Workspace ID observed on direct Anthropic API responses (for example
    /// `wrkspc_...`).
    #[serde(default)]
    pub workspace_id: Option<Text>,
    /// Codex subscription account ID, when present.
    #[serde(default)]
    pub codex_account_id: Option<Text>,
    /// Codex subscription user ID, when present.
    #[serde(default)]
    pub codex_user_id: Option<Text>,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("email", &self.email.as_ref().map(|_| Redacted))
            .field(
                "account_uuid",
                &self.account_uuid.as_ref().map(Text::as_str),
            )
            .field("org_uuid", &self.org_uuid.as_ref().map(Text::as_str))
            .field("org_name", &self.org_name.as_ref().map(Text::as_str))
            .field(
                "workspace_id",
                &self.workspace_id.as_ref().map(Text::as_str),
            )
            .field(
                "codex_account_id",
                &self.codex_account_id.as_ref().map(Text::as_str),
            )
            .field(
                "codex_user_id",
                &self.codex_user_id.as_ref().map(Text::as_str),
            )
            .finish()
    }
}

/// Subscription plan and tier metadata reported by the provider profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Plan {
    /// Organization type string (for example `claude_max`).
    pub organization_type: Option<Text>,
    /// Rate-limit tier string (for example `default_claude_max_20x`).
    pub rate_limit_tier: Option<Text>,
    /// Seat tier string on a team plan.
    pub seat_tier: Option<Text>,
    /// Whether this account is on a Claude Max plan.
    pub max: Option<bool>,
    /// Whether this account is on a Claude Pro plan.
    pub pro: Option<bool>,
    /// Codex plan tier (`plus`, `pro`, `team`, `free`, etc.), when known.
    #[serde(default)]
    pub codex_plan_type: Option<Text>,
}

/// Provider denial tracking for an account's organization sign-ins.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Entitlement {
    /// Sanitized provider message, when available.
    pub detail: Option<Text>,
    /// Timestamp of the first denial in the current streak.
    pub since: Timestamp,
    /// Consecutive denials observed.
    pub count: u32,
    /// Timestamp when the cooldown ends, if active.
    pub until: Option<Timestamp>,
}

/// Hold placed on a model family when an account's plan requires usage credits
/// for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreditsHold {
    /// Held model family.
    pub family: Family,
    /// Model ID from the refused request.
    pub model: Text,
    /// Reason usage credits are required.
    pub reason: CreditsReason,
    /// Sanitized provider message, when available.
    pub detail: Option<Text>,
    /// Timestamp of the first refusal.
    pub since: Timestamp,
    /// Total refusals observed during this hold.
    pub count: u32,
    /// Timestamp when the hold expires and the family is retried.
    pub until: Option<Timestamp>,
}

open_enum! {
    /// Reason a plan requires usage credits for a model family.
    pub enum CreditsReason {
        /// Plan does not include this model family (rechecked daily).
        NotInPlan = "not_in_plan",
        /// Included allowance for this family is spent (rechecked hourly).
        AllowanceSpent = "allowance_spent",
    }
    /// An unrecognized credits reason sent by a newer server.
    Unknown
}

/// Serving eligibility of an account for one model family.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FamilyServes {
    /// Model family.
    pub family: Family,
    /// First blocking reason, or `None` when the account can serve this family.
    pub cannot_serve: Option<CannotServe>,
}

open_enum! {
    /// First reason an account cannot currently serve a request, ordered by
    /// routing precedence.
    pub enum CannotServe {
        /// Disabled by the operator.
        Disabled = "disabled",
        /// Monthly extra-usage spend cap (`max_spend`) reached.
        SpendCapped = "spend_capped",
        /// Required quota bucket reached its hard usage cap (`max_usage`).
        Capped = "capped",
        /// Cooling down after organization sign-in denials.
        Entitlement = "entitlement",
        /// Plan requires usage credits for the requested model family.
        CreditsRequired = "credits_required",
        /// Cooling down after failing to reach its per-account routing proxy.
        Routing = "routing",
        /// Cooling down after an upstream HTTP 401 API-key rejection.
        Credential = "credential",
        /// Cooling down after an upstream billing refusal.
        Billing = "billing",
        /// Resting after an upstream rate limit.
        Resting = "resting",
        /// Blocked in an error state requiring operator repair or re-login.
        Error = "error",
        /// Required quota bucket reached its switch threshold.
        Quota = "quota",
        /// Provider reports overall quota verdict as rejected.
        UpstreamRejected = "upstream_rejected",
        /// Advisor model's weekly bucket reached its hard usage cap.
        AdvisorCapped = "advisor_capped",
        /// Advisor model's weekly bucket reached its switch threshold.
        AdvisorQuota = "advisor_quota",
        /// Excluded by a standing route or per-account `allowed_models`.
        Route = "route",
        /// Excluded by a standing route for the advisor model.
        AdvisorRoute = "advisor_route",
        /// Reserved for another session, launch, or profile holder.
        Reserved = "reserved",
        /// Cordoned by the operator and accepting no new conversations.
        Cordoned = "cordoned",
        /// Account's Codex plan does not support the requested model.
        ModelUnsupported = "model_unsupported",
    }
    /// An unrecognized blocking reason sent by a newer server.
    Unknown
}

/// Request body of `POST /v1/accounts` (`201` [`Account`]) to register an
/// account with existing credentials.
///
/// The server stores the credentials without making any network calls.
/// `Debug` redacts `name`, `credential`, `identity.email`, and `routing`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AddAccount {
    /// Account display name (redacted in `Debug`).
    pub name: String,
    /// Upstream provider.
    pub provider: Provider,
    /// Authentication mode (`oauth` by default, or `api_key`).
    #[serde(default, skip_serializing_if = "AuthKind::is_oauth")]
    pub auth_kind: AuthKind,
    /// OAuth tokens (or the API key inside `access_token` when `auth_kind` is
    /// `api_key`).
    pub credential: NewCredential,
    /// Optional provider identity metadata.
    pub identity: Option<NewIdentity>,
    /// Optional plan and tier metadata to preserve on import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<NewPlan>,
    /// Optional initial priority written atomically to `config.toml` before
    /// the account joins the pool (for example `100` for `tug login --api-key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Optional initial per-account egress routing proxy URL written to
    /// `config.toml`. Redacted in `Debug` and never returned raw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Secret>,
    /// Optional per-account custom upstream base URL (`accounts.<name>.upstream`,
    /// written to `config.toml` for `tug login --backend URL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

/// Request body of `PUT /v1/accounts/{id}/routing` (`200` [`Account`]) to set
/// or clear `accounts.<name>.routing`.
///
/// `Debug` redacts `routing` so proxy passwords never appear in logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SetAccountRouting {
    /// Proxy URL, or `None` / clear keyword (`none`, `off`, or `-`) to clear.
    #[serde(default)]
    pub routing: Option<Secret>,
}

/// Request body of `POST /v1/routing/check` (`200` [`CheckRoutingReply`]) to
/// verify tunneling (and TLS handshake for `https` origins) through a routing
/// proxy without sending an HTTP request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CheckRoutingRequest {
    /// Candidate routing proxy URL to test (redacted in `Debug`). Omit when
    /// testing an existing account's stored routing via `account`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Secret>,
    /// Existing account ID whose stored routing proxy should be probed without
    /// disclosing its password to the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<u64>,
    /// Target provider whose upstream origin to probe (defaults to the
    /// account's provider or Anthropic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
}

/// Response body of `POST /v1/routing/check`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CheckRoutingReply {
    /// Whether the tunnel (and TLS handshake for `https`) succeeded.
    pub ok: bool,
    /// Target `host[:port]` probed.
    pub host: Text,
    /// Round-trip duration in milliseconds when `ok` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    /// Masked failure detail when `ok` is `false` (never contains a proxy
    /// password).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Text>,
}

/// Request body of `PUT /v1/accounts/{id}/credential` (`200` [`Account`]) to
/// rotate an API-key account's key in place and clear error, 401 cooldown, and
/// billing holds.
///
/// `Debug` redacts `api_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReplaceCredential {
    /// Replacement provider API key (write-only, never returned by the API).
    pub api_key: Secret,
}

/// Optional plan metadata supplied when adding an account via `POST /v1/accounts`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewPlan {
    /// Organization type (for example `"claude_max"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_type: Option<String>,
    /// Rate-limit tier (for example `"default_claude_max_20x"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_tier: Option<String>,
    /// Team seat tier, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_tier: Option<String>,
    /// Whether the account has Claude Max.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<bool>,
    /// Whether the account has Claude Pro.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pro: Option<bool>,
    /// Codex plan tier (`plus`, `pro`, `team`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_plan_type: Option<String>,
}

impl fmt::Debug for AddAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddAccount")
            .field("name", &Redacted)
            .field("provider", &self.provider)
            .field("auth_kind", &self.auth_kind)
            .field("credential", &self.credential)
            .field("identity", &self.identity)
            .field("plan", &self.plan)
            .field("priority", &self.priority)
            .field("routing", &self.routing)
            .field("upstream", &self.upstream)
            .finish()
    }
}

/// Credentials submitted when creating or importing an account.
///
/// Write-only on the wire. Token fields are redacted in `Debug`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewCredential {
    /// Access token (or API key when `auth_kind` is `api_key`).
    pub access_token: Secret,
    /// Refresh token, when available.
    pub refresh_token: Option<Secret>,
    /// Expiration timestamp of `access_token`.
    pub expires_at: Timestamp,
    /// Expiration timestamp of `refresh_token`, when known.
    pub refresh_expires_at: Option<Timestamp>,
}

/// Optional identity metadata supplied when creating or importing an account.
///
/// `Debug` redacts `email`.
#[derive(Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NewIdentity {
    /// Provider account UUID.
    #[serde(default)]
    pub account_uuid: Option<String>,
    /// Organization UUID.
    #[serde(default)]
    pub org_uuid: Option<String>,
    /// Organization display name.
    #[serde(default)]
    pub org_name: Option<String>,
    /// Account email address (redacted in `Debug`).
    #[serde(default)]
    pub email: Option<String>,
    /// Codex subscription account ID, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_account_id: Option<String>,
    /// Codex subscription user ID, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_user_id: Option<String>,
    /// Codex plan tier (`plus`, `pro`, `team`, etc.), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_plan_type: Option<String>,
}

impl fmt::Debug for NewIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewIdentity")
            .field("account_uuid", &self.account_uuid)
            .field("org_uuid", &self.org_uuid)
            .field("org_name", &self.org_name)
            .field("email", &self.email.as_ref().map(|_| Redacted))
            .field("codex_account_id", &self.codex_account_id)
            .field("codex_user_id", &self.codex_user_id)
            .field("codex_plan_type", &self.codex_plan_type)
            .finish()
    }
}

/// Placeholder formatted as `[redacted]` in manual `Debug` implementations.
pub(crate) struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Lightweight account reference embedded in other responses.
///
/// Accounts that have been removed from the pool (for example, those still
/// cited in session history) carry their numeric `id` with `name: null`.
/// `Debug` redacts `name`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountRef {
    /// Stable numeric account ID.
    pub id: u64,
    /// Account display name, or `None` if the account was removed from the pool.
    pub name: Option<Text>,
}

impl fmt::Debug for AccountRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountRef")
            .field("id", &self.id)
            .field("name", &self.name.as_ref().map(|_| Redacted))
            .finish()
    }
}

/// Response body of `DELETE /v1/accounts/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AccountRemoved {
    /// Reference to the removed account as it was named prior to deletion.
    pub account: AccountRef,
    /// `true` if the account's `[accounts.<name>]` table remained in
    /// `config.toml` because another process held the config lock or the file
    /// could not be edited. A future account reusing that name inherits those
    /// table settings unless cleaned up.
    pub table_left: bool,
}

/// Request body of `POST /v1/accounts/{id}/rename`, which returns the updated
/// [`Account`].
///
/// `Debug` redacts `name`.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RenameAccount {
    /// New account name (redacted in `Debug`).
    pub name: String,
}

impl fmt::Debug for RenameAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenameAccount")
            .field("name", &Redacted)
            .finish()
    }
}

/// Response body of `POST /v1/accounts/{id}/switch`.
///
/// The manual switch is recorded regardless of account health, and `eligible`
/// reports whether pool traffic will actually route to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Switched {
    /// Account state after recording the switch.
    pub account: Account,
    /// Whether the pool will route unpinned traffic to this account.
    pub eligible: bool,
    /// Why traffic will not route to this account when `eligible` is `false`.
    pub reason: Option<SwitchReason>,
    /// Account that outranks this one and will take traffic instead, when
    /// applicable.
    pub outranked_by: Option<AccountRef>,
}

open_enum! {
    /// Reason a manually switched account will not receive traffic immediately.
    pub enum SwitchReason {
        /// Disabled by the operator.
        Disabled = "disabled",
        /// Monthly extra-usage spend cap (`max_spend`) reached.
        SpendCapped = "spend_capped",
        /// Required quota bucket reached its hard usage cap (`max_usage`).
        Capped = "capped",
        /// Cooling down after organization sign-in denials.
        Entitlement = "entitlement",
        /// Plan requires usage credits.
        CreditsRequired = "credits_required",
        /// Cooling down after failing to reach its per-account routing proxy.
        Routing = "routing",
        /// Cooling down after an upstream HTTP 401 API-key rejection.
        Credential = "credential",
        /// Cooling down after an upstream billing refusal.
        Billing = "billing",
        /// Resting after an upstream rate limit.
        Resting = "resting",
        /// Blocked in an error state.
        Error = "error",
        /// Required quota bucket reached its switch threshold.
        Quota = "quota",
        /// Provider reports overall quota verdict as rejected.
        UpstreamRejected = "upstream_rejected",
        /// Advisor model's weekly bucket reached its hard usage cap.
        AdvisorCapped = "advisor_capped",
        /// Advisor model's weekly bucket reached its switch threshold.
        AdvisorQuota = "advisor_quota",
        /// Excluded by a standing route or per-account `allowed_models`.
        Route = "route",
        /// Excluded by a standing route for the advisor model.
        AdvisorRoute = "advisor_route",
        /// Reserved for another holder.
        Reserved = "reserved",
        /// Cordoned by the operator and accepting no new conversations.
        Cordoned = "cordoned",
        /// Account's Codex plan does not support the requested model.
        ModelUnsupported = "model_unsupported",
        /// Another eligible account has higher priority (`outranked_by` names it).
        OutrankedByPriority = "outranked_by_priority",
        /// Another eligible account of equal priority resets its weekly window
        /// sooner (`outranked_by` names it).
        OutrankedByReset = "outranked_by_reset",
    }
    /// An unrecognized switch reason sent by a newer server.
    Unknown
}

/// Response body of `POST /v1/accounts/{id}/cordon` and
/// `POST /v1/accounts/{id}/uncordon`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Cordoned {
    /// Updated account state.
    pub account: Account,
    /// Whether the account is now cordoned.
    pub cordoned: bool,
    /// Remaining live conversations or in-flight work draining off this
    /// account (`0` when safe to disable or remove).
    pub remaining: u32,
    /// Number of enabled, uncordoned, non-errored accounts still in service
    /// for this provider (`0` warns the operator).
    pub in_service: u32,
}

/// Response body of `POST /v1/accounts/{id}/release`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Released {
    /// Account state after releasing pinned placements.
    pub account: Account,
    /// Number of unique conversation placements released from this account.
    pub released: u32,
    /// Whether this account remains its provider's current account.
    pub still_current: bool,
}
