//! Account state: identity, quota readings, health, cooldowns, and request
//! pacing.

use std::num::NonZeroU32;
use std::time::Duration;

use crate::cap::{AccountCaps, MaxSpend};
use crate::changes::{Changes, Event, Unblocked};
use crate::id::{AccountId, AccountName, Link, ModelId, Text};
use crate::model::{AuthKind, Family, Model, Provider};
use crate::quota::{Quota, bound_text};
use crate::rules::ModelPattern;
use crate::settings::{
    AccountSettings, AccountThresholds, CREDENTIAL_COOLDOWNS, CREDITS_HOLD_ALLOWANCE_SPENT,
    CREDITS_HOLD_NOT_IN_PLAN, ENTITLEMENT_COOLDOWNS, MAX_CREDITS_HOLDS, MAX_MODEL_DENIALS,
    MODEL_DENIAL_COOLDOWNS, ROUTING_FAILURE_COOLDOWN, RoutingTag, UpstreamTag,
};
use crate::time::Time;

/// An account as the pool takes it in: its identity, which the store keeps,
/// and its own settings, which the config file keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAccount {
    id: AccountId,
    provider: Provider,
    auth_kind: AuthKind,
    name: AccountName,
    settings: AccountSettings,
    plan: Plan,
}

impl NewAccount {
    /// Creates a new account description with `id`, `provider`, `name`,
    /// `settings`, and `plan`.
    ///
    /// Defaults to [`AuthKind::OAuth`]. Call [`Self::with_auth_kind`] for an
    /// API-key account.
    #[must_use]
    pub fn new(
        id: AccountId,
        provider: Provider,
        name: AccountName,
        settings: AccountSettings,
        plan: Plan,
    ) -> NewAccount {
        NewAccount {
            id,
            provider,
            auth_kind: AuthKind::OAuth,
            name,
            settings,
            plan,
        }
    }

    /// Sets how this account authenticates (`AuthKind::OAuth` or `AuthKind::ApiKey`).
    #[must_use]
    pub fn with_auth_kind(mut self, auth_kind: AuthKind) -> NewAccount {
        self.auth_kind = auth_kind;
        self
    }

    /// The account's ID.
    #[must_use]
    pub fn id(&self) -> AccountId {
        self.id
    }

    /// Who serves the account.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// How this account authenticates (`OAuth` or `ApiKey`).
    #[must_use]
    pub fn auth_kind(&self) -> AuthKind {
        self.auth_kind
    }

    /// Whether this account is a subscription login.
    #[must_use]
    pub fn is_subscription(&self) -> bool {
        self.auth_kind.is_subscription()
    }

    /// The account's name.
    #[must_use]
    pub fn name(&self) -> &AccountName {
        &self.name
    }

    /// The account's plan.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
}

/// What the store kept for one account between runs: its quota, its cordon
/// state, and the things that keep it out of rotation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Saved {
    quota: Quota,
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
    credits: Vec<CreditsHold>,
    model_denials: Vec<ModelDenial>,
    cordoned_at: Option<Time>,
    subscription_lost: Option<SubscriptionLost>,
}

impl Saved {
    /// What the store kept. The default is an account with nothing saved.
    #[must_use]
    pub fn new(
        quota: Quota,
        health: Health,
        entitlement: Option<Entitlement>,
        billing_until: Option<Time>,
        credits: Vec<CreditsHold>,
    ) -> Saved {
        Saved {
            quota,
            health,
            entitlement,
            billing_until,
            credits,
            model_denials: Vec::new(),
            cordoned_at: None,
            subscription_lost: None,
        }
    }

    /// Marks the restored account as cordoned since `since` (or uncordoned
    /// when `None`).
    #[must_use]
    pub fn with_cordoned_at(mut self, since: Option<Time>) -> Saved {
        self.cordoned_at = since;
        self
    }

    /// Attaches persisted Codex model-unsupported denials to this restored
    /// account.
    #[must_use]
    pub fn with_model_denials(mut self, denials: Vec<ModelDenial>) -> Saved {
        self.model_denials = denials;
        self
    }

    /// Attaches a persisted plan-lapse notice to this restored account.
    #[must_use]
    pub fn with_subscription_lost(mut self, lost: Option<SubscriptionLost>) -> Saved {
        self.subscription_lost = lost;
        self
    }

    /// When the account was cordoned, if persisted as cordoned.
    #[must_use]
    pub fn cordoned_at(&self) -> Option<Time> {
        self.cordoned_at
    }

    /// Saved Codex model-unsupported denials.
    #[must_use]
    pub fn model_denials(&self) -> &[ModelDenial] {
        &self.model_denials
    }

    /// Saved plan-lapse notice, if any.
    #[must_use]
    pub fn subscription_lost(&self) -> Option<&SubscriptionLost> {
        self.subscription_lost.as_ref()
    }
}

/// Recorded when an Anthropic OAuth profile recheck no longer shows the Max or
/// Pro subscription the account previously held. Informational only: upstream
/// answers still decide whether the account serves.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubscriptionLost {
    plan: Text,
    since: Time,
}

impl SubscriptionLost {
    /// Builds a plan-lapse record for `plan` first observed at `since`.
    #[must_use]
    pub fn new(plan: Text, since: Time) -> SubscriptionLost {
        SubscriptionLost { plan, since }
    }

    /// The plan name previously held (e.g. `"Max"` or `"Pro"`).
    #[must_use]
    pub fn plan(&self) -> &Text {
        &self.plan
    }

    /// When the lapse was first observed.
    #[must_use]
    pub fn since(&self) -> Time {
        self.since
    }
}

/// An account's plan, as its sign-in profile or Codex headers reported it. The
/// domain shows it and compares it, and never reads a plan's name to make a
/// choice.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Plan {
    organization_type: Option<Text>,
    rate_limit_tier: Option<Text>,
    seat_tier: Option<Text>,
    max: Option<bool>,
    pro: Option<bool>,
    codex_plan_type: Option<Text>,
}

impl Plan {
    /// The Anthropic plan as reported. A field the profile did not give is `None`.
    #[must_use]
    pub fn new(
        organization_type: Option<Text>,
        rate_limit_tier: Option<Text>,
        seat_tier: Option<Text>,
        max: Option<bool>,
        pro: Option<bool>,
    ) -> Plan {
        Plan {
            organization_type,
            rate_limit_tier,
            seat_tier,
            max,
            pro,
            codex_plan_type: None,
        }
    }

    /// A Codex subscription plan with the reported ChatGPT `plan_type`
    /// (`plus`, `pro`, `team`, `free`, etc.).
    #[must_use]
    pub fn codex(plan_type: Option<Text>) -> Plan {
        Plan {
            codex_plan_type: plan_type.and_then(|t| bound_text(t.as_str(), 64)),
            ..Plan::default()
        }
    }

    /// Attaches a Codex plan type to this plan.
    #[must_use]
    pub fn with_codex_plan_type(mut self, plan_type: Option<Text>) -> Plan {
        self.codex_plan_type = plan_type.and_then(|t| bound_text(t.as_str(), 64));
        self
    }

    /// The organization's type.
    #[must_use]
    pub fn organization_type(&self) -> Option<&Text> {
        self.organization_type.as_ref()
    }

    /// The rate-limit tier.
    #[must_use]
    pub fn rate_limit_tier(&self) -> Option<&Text> {
        self.rate_limit_tier.as_ref()
    }

    /// The seat tier.
    #[must_use]
    pub fn seat_tier(&self) -> Option<&Text> {
        self.seat_tier.as_ref()
    }

    /// Whether the account has Claude Max.
    #[must_use]
    pub fn max(&self) -> Option<bool> {
        self.max
    }

    /// Whether the account has Claude Pro.
    #[must_use]
    pub fn pro(&self) -> Option<bool> {
        self.pro
    }

    /// The Codex subscription plan tier reported for a Codex account (from
    /// the provider's plan-type header or the sign-in JWT).
    #[must_use]
    pub fn codex_plan_type(&self) -> Option<&Text> {
        self.codex_plan_type.as_ref()
    }

    /// The plan after a profile reported `given`, whether the Anthropic plan
    /// changed in a way that drops usage-credits holds, and whether the Codex
    /// plan type changed from a known value in a way that clears model denials.
    pub(crate) fn merged(&self, given: &Plan) -> (Plan, bool, bool) {
        let mut tier_changed = false;
        let mut take = |old: &Option<Text>, new: &Option<Text>| match new {
            Some(new) => {
                tier_changed |= old.as_ref() != Some(new);
                Some(new.clone())
            }
            None => old.clone(),
        };
        let codex_next = given
            .codex_plan_type
            .as_ref()
            .and_then(|t| bound_text(t.as_str(), 64));
        let codex_changed = self.codex_plan_type.is_some()
            && codex_next.is_some()
            && self.codex_plan_type != codex_next;
        let merged = Plan {
            organization_type: take(&self.organization_type, &given.organization_type),
            rate_limit_tier: take(&self.rate_limit_tier, &given.rate_limit_tier),
            seat_tier: take(&self.seat_tier, &given.seat_tier),
            max: given.max.or(self.max),
            pro: given.pro.or(self.pro),
            codex_plan_type: codex_next.or_else(|| self.codex_plan_type.clone()),
        };
        let clears_credits = tier_changed || merged.named() != self.named();
        (merged, clears_credits, codex_changed)
    }

    /// The plan the Max and Pro flags name.
    pub(crate) fn named(&self) -> Option<&'static str> {
        if self.max == Some(true) {
            Some("Max")
        } else if self.pro == Some(true) {
            Some("Pro")
        } else {
            None
        }
    }
}

/// Account availability health: healthy, temporarily resting, or in a permanent
/// error state.
///
/// Encoding these states in one enum ensures a rest always carries both `since`
/// and `until`, an error always carries an [`ErrorReason`], and an errored
/// account cannot simultaneously hold an active rest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Health {
    /// Nothing is wrong.
    #[default]
    Ok,
    /// A 429 refused the 5-hour or the shared weekly window. The account
    /// serves nothing until `until`. From `since` plus a minute it may take
    /// the recheck request.
    Resting {
        /// When the rest ends.
        until: Time,
        /// When it began.
        since: Time,
    },
    /// The account cannot serve until a command or a new sign-in repairs it.
    /// Time never ends it.
    Error(ErrorReason),
}

/// Why an account is in error.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ErrorReason {
    code: ErrorCode,
    detail: Text,
    since: Time,
    link: Option<Link>,
}

impl ErrorReason {
    /// The error `code`, with the provider's `detail`, that began at `since`.
    /// `link` is where the provider asks the operator to act, when it gave
    /// one.
    #[must_use]
    pub fn new(code: ErrorCode, detail: Text, since: Time, link: Option<Link>) -> ErrorReason {
        ErrorReason {
            code,
            detail,
            since,
            link,
        }
    }

    /// What kind of error it is.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    /// The provider's message.
    #[must_use]
    pub fn detail(&self) -> &Text {
        &self.detail
    }

    /// When the account went into error.
    #[must_use]
    pub fn since(&self) -> Time {
        self.since
    }

    /// Where the provider asks the operator to act.
    #[must_use]
    pub fn link(&self) -> Option<&Link> {
        self.link.as_ref()
    }
}

/// What put an account in error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// The provider refused to renew the login.
    RefreshRejected,
    /// A 401 on a login that cannot be renewed.
    CredentialRejected,
    /// The provider refused the account itself.
    Refused(RefusalCode),
}

/// Why the provider refused an account, from the code in its 400 or 403.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalCode {
    /// The account must verify its identity.
    VerificationRequired,
    /// The account is on hold.
    AccountOnHold,
    /// The organization is on hold.
    OrganizationOnHold,
    /// The organization is disabled.
    OrganizationDisabled,
    /// The endpoint is restricted in the account's region.
    RestrictedRegimeEndpoint,
    /// The request came from outside the organization's allowed addresses.
    IpNotInAllowedRange,
}

/// The provider's denial of an organization's sign-ins, and the cooldown it
/// started. The record outlives its cooldown: re-admission is not recovery, a
/// served request is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entitlement {
    pub(crate) until: Option<Time>,
    detail: Option<Text>,
    since: Time,
    count: u32,
}

impl Entitlement {
    /// A record of `count` denials in a row, the first at `since`, with a
    /// cooldown until `until`, or none once it has lapsed.
    #[must_use]
    pub fn new(
        until: Option<Time>,
        detail: Option<Text>,
        since: Time,
        count: NonZeroU32,
    ) -> Entitlement {
        Entitlement {
            until,
            detail,
            since,
            count: count.get(),
        }
    }

    /// When the cooldown ends, or `None` once it has.
    #[must_use]
    pub fn until(&self) -> Option<Time> {
        self.until
    }

    /// The provider's message.
    #[must_use]
    pub fn detail(&self) -> Option<&Text> {
        self.detail.as_ref()
    }

    /// When the first denial in a row came.
    #[must_use]
    pub fn since(&self) -> Time {
        self.since
    }

    /// How many denials came in a row.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }
}

/// A model family an account's plan answered with "usage credits are required".
/// It holds the family off the account until `until`, and the record stays
/// after that until a request for the family is served.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CreditsHold {
    pub(crate) key: CreditsKey,
    model: ModelId,
    reason: CreditsReason,
    detail: Option<Text>,
    since: Time,
    count: u32,
    pub(crate) until: Option<Time>,
    pub(crate) order: u64,
    /// The account's `credits_epoch` when the hold was armed. Not saved, so 0
    /// after a restart: the old process has no live requests to compare
    /// against.
    pub(crate) epoch: u32,
}

impl CreditsHold {
    /// Builds a restored usage-credits hold for `model`'s family.
    ///
    /// Records `count` consecutive refusals starting at `since`, held until
    /// `until` (or `None` once lapsed). `order` determines recheck priority
    /// among the account's holds, oldest first.
    #[must_use]
    pub fn new(
        model: &Model,
        reason: CreditsReason,
        detail: Option<Text>,
        since: Time,
        count: NonZeroU32,
        until: Option<Time>,
        order: u64,
    ) -> CreditsHold {
        CreditsHold {
            key: CreditsKey::for_model(model),
            model: model.id().clone(),
            reason,
            detail,
            since,
            count: count.get(),
            until,
            order,
            epoch: 0,
        }
    }

    /// What the hold is keyed by.
    #[must_use]
    pub fn key(&self) -> &CreditsKey {
        &self.key
    }

    /// The model the last refusal named.
    #[must_use]
    pub fn model(&self) -> &ModelId {
        &self.model
    }

    /// Why the plan refused.
    #[must_use]
    pub fn reason(&self) -> CreditsReason {
        self.reason
    }

    /// The provider's message.
    #[must_use]
    pub fn detail(&self) -> Option<&Text> {
        self.detail.as_ref()
    }

    /// When the first refusal in a row came.
    #[must_use]
    pub fn since(&self) -> Time {
        self.since
    }

    /// How many refusals came in a row.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }

    /// When the hold ends, or `None` once it has.
    #[must_use]
    pub fn until(&self) -> Option<Time> {
        self.until
    }

    /// The hold's place in the pool's order of holds. Lower is older.
    #[must_use]
    pub fn order(&self) -> u64 {
        self.order
    }
}

/// What a usage-credits hold is keyed by: the family of a known model, or the
/// exact ID of a model of no known family. The only way to build one is from a
/// model, so a family key for an unknown model, or a model key for a known
/// family, cannot exist.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CreditsKey(Key);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Family(Family),
    Model(ModelId),
}

impl CreditsKey {
    /// The key a refusal for `model` is kept under.
    #[must_use]
    pub fn for_model(model: &Model) -> CreditsKey {
        match model.family() {
            Family::Other => CreditsKey(Key::Model(model.id().clone())),
            family @ (Family::Fable | Family::Sonnet | Family::Opus | Family::Haiku) => {
                CreditsKey(Key::Family(family))
            }
        }
    }

    /// The family the key holds, [`Family::Other`] for a model key.
    #[must_use]
    pub fn family(&self) -> Family {
        match &self.0 {
            Key::Family(family) => *family,
            Key::Model(_) => Family::Other,
        }
    }

    /// The exact model the key holds, when it is a model of no known family.
    #[must_use]
    pub fn model(&self) -> Option<&ModelId> {
        match &self.0 {
            Key::Family(_) => None,
            Key::Model(id) => Some(id),
        }
    }

    /// Whether a refusal for `model` would be kept under this key: the same
    /// answer as comparing with [`CreditsKey::for_model`], without building
    /// a key.
    pub(crate) fn matches(&self, model: &Model) -> bool {
        match &self.0 {
            Key::Family(family) => model.family() == *family,
            Key::Model(id) => model.family() == Family::Other && model.id() == id,
        }
    }
}

/// Why a plan wants usage credits for a family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CreditsReason {
    /// The plan does not include the family. It is asked again daily.
    NotInPlan,
    /// The plan's included allowance for the family is spent. It is asked
    /// again hourly.
    AllowanceSpent,
}

impl CreditsReason {
    /// How long a refusal for this reason holds the family off the account.
    pub(crate) fn hold(self) -> Duration {
        match self {
            CreditsReason::NotInPlan => CREDITS_HOLD_NOT_IN_PLAN,
            CreditsReason::AllowanceSpent => CREDITS_HOLD_ALLOWANCE_SPENT,
        }
    }
}

/// A model refused by an account's ChatGPT plan with a Codex 400 error.
///
/// The record outlives its cooldown so another denial on re-admission steps up
/// the `[5m, 15m, 1h]` ladder. A 2xx completion for that model or a Codex plan
/// change clears it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelDenial {
    pub(crate) model: ModelId,
    pub(crate) until: Option<Time>,
    detail: Option<Text>,
    since: Time,
    count: u32,
    /// The account's `model_denial_epoch` when this denial was armed. Not
    /// persisted, so 0 after restart.
    pub(crate) epoch: u32,
}

impl ModelDenial {
    /// Builds a model denial record (used when restoring from the store).
    #[must_use]
    pub fn new(
        model: ModelId,
        until: Option<Time>,
        detail: Option<Text>,
        since: Time,
        count: NonZeroU32,
    ) -> ModelDenial {
        ModelDenial {
            model,
            until,
            detail,
            since,
            count: count.get(),
            epoch: 0,
        }
    }

    /// The exact model ID refused by this account's plan.
    #[must_use]
    pub fn model(&self) -> &ModelId {
        &self.model
    }

    /// When the cooldown ends, or `None` once it has lapsed.
    #[must_use]
    pub fn until(&self) -> Option<Time> {
        self.until
    }

    /// Upstream's cleaned error message, when captured.
    #[must_use]
    pub fn detail(&self) -> Option<&Text> {
        self.detail.as_ref()
    }

    /// When the first denial in this run came.
    #[must_use]
    pub fn since(&self) -> Time {
        self.since
    }

    /// How many denials came in a row.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }
}

/// One recently served model observed on an account, kept in memory for status
/// and TUI display.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecentModel {
    /// The model ID served.
    pub model: ModelId,
    /// When it was last observed.
    pub at: Time,
}

/// How requests are paced onto an account. None of it is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Pace {
    pub(crate) waiting: u32,
    pub(crate) ramp_from: Option<Time>,
    pub(crate) paused_until: Option<Time>,
}

impl Pace {
    /// How many requests have a slot and wait for their reply's head.
    #[must_use]
    pub fn waiting(&self) -> u32 {
        self.waiting
    }

    /// When the storm ramp began. It may be ahead of now: a ramp armed for
    /// the end of a pause.
    #[must_use]
    pub fn ramp_from(&self) -> Option<Time> {
        self.ramp_from
    }

    /// When a per-minute pause ends.
    #[must_use]
    pub fn paused_until(&self) -> Option<Time> {
        self.paused_until
    }
}

/// One account of the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub(crate) id: AccountId,
    pub(crate) provider: Provider,
    pub(crate) auth_kind: AuthKind,
    pub(crate) name: AccountName,
    pub(crate) priority: i32,
    pub(crate) disabled: bool,
    /// When the operator cordoned the account (`None` when not cordoned).
    /// Stored in `state.db` beside `disabled` so pre-cordon pins stay valid
    /// across restarts.
    pub(crate) cordoned_at: Option<Time>,
    pub(crate) thresholds: AccountThresholds,
    /// When the operator expects this account to stop being usable. Ranking
    /// only.
    pub(crate) ends_at: Option<Time>,
    /// Hard per-bucket usage cap.
    pub(crate) max_usage: AccountCaps,
    /// Hard monthly extra-usage money cap.
    pub(crate) max_spend: Option<MaxSpend>,
    /// Whether this Anthropic OAuth account may serve paid overage.
    pub(crate) allow_extra_usage: bool,
    /// Whether this account's extra usage is preferred over metered API
    /// capacity.
    pub(crate) prefer_extra_usage: bool,
    /// Whether automatic reset redemption may spend this account's banked
    /// resets (`accounts[].auto_redeem_reset`, default `true`).
    pub(crate) auto_redeem_reset: bool,
    /// Per-account model allowlist (`accounts.<name>.allowed_models`).
    ///
    /// Empty allows every model. Non-empty bars this account from serving any
    /// model that does not match at least one pattern.
    pub(crate) allowed_models: Vec<ModelPattern>,
    /// Masked per-account egress proxy tag (`accounts.<name>.routing`).
    pub(crate) routing: Option<RoutingTag>,
    /// Per-account custom upstream tag.
    pub(crate) upstream: Option<UpstreamTag>,
    /// Ephemeral cooldown armed when this account's routing proxy cannot be
    /// reached. Never persisted.
    pub(crate) routing_failed_until: Option<Time>,
    pub(crate) plan: Plan,
    pub(crate) quota: Quota,
    pub(crate) health: Health,
    pub(crate) entitlement: Option<Entitlement>,
    /// Counts entitlement denials and never goes back.
    pub(crate) entitlement_epoch: u32,
    pub(crate) billing_until: Option<Time>,
    /// Ephemeral 401 credential-rejection cooldown on API-key accounts. Never
    /// persisted.
    pub(crate) credential_until: Option<Time>,
    /// Consecutive 401 rejections on an API-key account, driving the `[60s,
    /// 300s, 900s, 3600s]` ladder.
    ///
    /// Ephemeral and never persisted. Reset by any `< 400` reply, enable, or
    /// credential replacement.
    pub(crate) credential_rejections: u32,
    pub(crate) credits: Vec<CreditsHold>,
    /// Counts usage-credits refusals and never goes back.
    pub(crate) credits_epoch: u32,
    /// Codex models refused by this account's ChatGPT plan, in LRU recency
    /// order.
    pub(crate) model_denials: Vec<ModelDenial>,
    /// Counts model denials and never goes back.
    pub(crate) model_denial_epoch: u32,
    pub(crate) pace: Pace,
    pub(crate) awaiting_weekly: bool,
    pub(crate) rerank_due: bool,
    pub(crate) five_hour_reset_seen: bool,
    /// Set when an Anthropic profile recheck no longer reports the Max/Pro plan
    /// this account held.
    pub(crate) subscription_lost: Option<SubscriptionLost>,
    /// Organization UUID from credentials/profile, for same-org reclaim checks.
    /// Never persisted here.
    pub(crate) org_uuid: Option<Text>,
    /// Organization name fallback for `same_org`. Never persisted here.
    pub(crate) org_name: Option<Text>,
    /// Relative subscription plan capacity weight (`1`, `5`, `20`), supplied
    /// by `tug-providers::plan_weight` for adaptive burndown scoring.
    pub(crate) plan_weight: Option<u32>,
}

impl Account {
    /// The account `new` as the store hands it to [`Pool::new`](crate::Pool::new),
    /// with what was `saved` for it. Its settings are the config file's.
    ///
    /// Nothing that is not saved survives: the discovery flags, the pacing and
    /// all refusal epochs start afresh. The account awaits its first weekly
    /// reading unless the saved quota already knows when the weekly window
    /// resets. At most 32 usage-credits holds are kept, the first 32 saved, and
    /// a later hold under the key of an earlier one replaces it. At most 32
    /// model denials are kept.
    #[must_use]
    pub fn restore(new: NewAccount, disabled: bool, saved: Saved) -> Account {
        let has_upstream = new.settings.upstream().is_some();
        let allow_extra_usage = new.settings.allow_extra_usage()
            && new.provider == Provider::Anthropic
            && new.auth_kind == AuthKind::OAuth
            && !has_upstream;
        let prefer_extra_usage = allow_extra_usage && new.settings.prefer_extra_usage();
        Account {
            id: new.id,
            provider: new.provider,
            auth_kind: new.auth_kind,
            name: new.name,
            priority: new.settings.priority(),
            disabled,
            cordoned_at: saved.cordoned_at,
            thresholds: new.settings.thresholds(),
            ends_at: new.settings.ends_at(),
            max_usage: new.settings.max_usage(),
            max_spend: new.settings.max_spend(),
            allow_extra_usage,
            prefer_extra_usage,
            auto_redeem_reset: new.settings.auto_redeem_reset(),
            allowed_models: new.settings.allowed_models().to_vec(),
            routing: new.settings.routing().cloned(),
            upstream: new.settings.upstream().cloned(),
            routing_failed_until: None,
            plan: new.plan,
            awaiting_weekly: new.auth_kind == AuthKind::OAuth
                && !has_upstream
                && saved.quota.weekly.resets_at.is_none(),
            quota: saved.quota,
            health: saved.health,
            entitlement: saved.entitlement,
            entitlement_epoch: 0,
            billing_until: saved.billing_until,
            credential_until: None,
            credential_rejections: 0,
            credits: restored_holds(saved.credits),
            credits_epoch: 0,
            model_denials: restored_model_denials(saved.model_denials),
            model_denial_epoch: 0,
            pace: Pace::default(),
            rerank_due: false,
            five_hour_reset_seen: false,
            subscription_lost: saved.subscription_lost,
            org_uuid: None,
            org_name: None,
            plan_weight: None,
        }
    }

    /// Relative subscription plan weight (`1`, `5`, `20`), if mapped.
    #[must_use]
    pub fn plan_weight(&self) -> Option<u32> {
        self.plan_weight
    }

    /// Sets the relative subscription plan weight (for adaptive burndown).
    pub fn set_plan_weight(&mut self, weight: Option<u32>) {
        self.plan_weight = weight.filter(|&w| w > 0);
    }

    /// Sets the organization identity fields used by same-org reclaim checks.
    pub fn set_org(&mut self, org_uuid: Option<Text>, org_name: Option<Text>) {
        self.org_uuid = org_uuid;
        self.org_name = org_name;
    }

    /// Whether two accounts are known to share one organization: compares
    /// `org_uuid` when both have one, else `org_name` when both have one, else
    /// `None` (unknown).
    #[must_use]
    pub fn same_org(&self, other: &Account) -> Option<bool> {
        if let (Some(a), Some(b)) = (&self.org_uuid, &other.org_uuid) {
            return Some(a == b);
        }
        if let (Some(a), Some(b)) = (&self.org_name, &other.org_name) {
            return Some(a == b);
        }
        None
    }

    /// The account's ID.
    #[must_use]
    pub fn id(&self) -> AccountId {
        self.id
    }

    /// Who serves the account.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// How this account authenticates (`OAuth` or `ApiKey`).
    #[must_use]
    pub fn auth_kind(&self) -> AuthKind {
        self.auth_kind
    }

    /// Whether this account is a subscription login.
    #[must_use]
    pub fn is_subscription(&self) -> bool {
        self.auth_kind.is_subscription()
    }

    /// Per-account model allowlist (`accounts.<name>.allowed_models`). Empty
    /// allows every model.
    #[must_use]
    pub fn allowed_models(&self) -> &[ModelPattern] {
        &self.allowed_models
    }

    /// Whether this account's own `allowed_models` permits `model`.
    /// True when `allowed_models` is empty or when no specific model is given
    /// (such as whole-account eligibility checks).
    #[must_use]
    pub fn allows_model(&self, model: Option<&Model>) -> bool {
        if self.allowed_models.is_empty() {
            return true;
        }
        model.is_none_or(|m| {
            self.allowed_models
                .iter()
                .any(|pat| pat.matches(m.id().as_str()))
        })
    }

    /// The account's name.
    #[must_use]
    pub fn name(&self) -> &AccountName {
        &self.name
    }

    /// The account's priority. Lower is preferred.
    #[must_use]
    pub fn priority(&self) -> i32 {
        self.priority
    }

    /// Whether the operator took the account out of rotation.
    #[must_use]
    pub fn disabled(&self) -> bool {
        self.disabled
    }

    /// Whether the operator cordoned the account against new work and new pins.
    #[must_use]
    pub fn cordoned(&self) -> bool {
        self.cordoned_at.is_some()
    }

    /// When the operator cordoned the account, or `None` when not cordoned.
    #[must_use]
    pub fn cordoned_at(&self) -> Option<Time> {
        self.cordoned_at
    }

    /// The account's own thresholds.
    #[must_use]
    pub fn thresholds(&self) -> AccountThresholds {
        self.thresholds
    }

    /// When the operator expects this account to stop being usable (`ends_at`).
    #[must_use]
    pub fn ends_at(&self) -> Option<Time> {
        self.ends_at
    }

    /// Hard per-bucket usage cap configuration (`max_usage`).
    #[must_use]
    pub fn max_usage(&self) -> AccountCaps {
        self.max_usage
    }

    /// Monthly extra-usage money cap in major currency units (`max_spend`).
    #[must_use]
    pub fn max_spend(&self) -> Option<MaxSpend> {
        self.max_spend
    }

    /// Whether this account is eligible for paid extra-usage fallback.
    #[must_use]
    pub fn allow_extra_usage(&self) -> bool {
        self.allow_extra_usage
    }

    /// Whether this account prefers extra usage ahead of metered capacity.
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

    /// The account's plan.
    #[must_use]
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// What the provider last said about the account's quota.
    #[must_use]
    pub fn quota(&self) -> &Quota {
        &self.quota
    }

    /// Whether the account is resting or in error.
    #[must_use]
    pub fn health(&self) -> &Health {
        &self.health
    }

    /// The record of entitlement denials, while it lasts.
    #[must_use]
    pub fn entitlement(&self) -> Option<&Entitlement> {
        self.entitlement.as_ref()
    }

    /// When a billing refusal's cooldown ends.
    #[must_use]
    pub fn billing_until(&self) -> Option<Time> {
        self.billing_until
    }

    /// When an API-key 401 credential-rejection cooldown ends (ephemeral).
    #[must_use]
    pub fn credential_until(&self) -> Option<Time> {
        self.credential_until
    }

    /// Masked per-account egress routing description, when configured.
    #[must_use]
    pub fn routing(&self) -> Option<&Text> {
        self.routing.as_ref().map(RoutingTag::label)
    }

    /// Whether this account has a per-account egress routing proxy configured.
    #[must_use]
    pub fn has_routing(&self) -> bool {
        self.routing.is_some()
    }

    /// Per-account custom upstream tag, when configured (`accounts.<name>.upstream`).
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamTag> {
        self.upstream.as_ref()
    }

    /// Whether this account targets a per-account custom `upstream`.
    #[must_use]
    pub fn has_custom_upstream(&self) -> bool {
        self.upstream.is_some()
    }

    /// Whether this account's custom `upstream` points at loopback.
    #[must_use]
    pub fn is_local_upstream(&self) -> bool {
        self.upstream.as_ref().is_some_and(UpstreamTag::is_local)
    }

    /// Effective lowercase upstream hostname for this account, falling back to
    /// `default_host` when no per-account `upstream` is set.
    #[must_use]
    pub fn effective_upstream_host<'a>(&'a self, default_host: &'a str) -> &'a str {
        self.upstream
            .as_ref()
            .map_or(default_host, |tag| tag.host().as_str())
    }

    /// When a per-account routing-proxy failure cooldown ends (ephemeral).
    #[must_use]
    pub fn routing_failed_until(&self) -> Option<Time> {
        self.routing_failed_until
    }

    /// Consecutive 401 rejections on an API-key account (ephemeral).
    #[must_use]
    pub fn credential_rejections(&self) -> u32 {
        self.credential_rejections
    }

    /// The usage-credits holds, at most 32.
    #[must_use]
    pub fn credits(&self) -> &[CreditsHold] {
        &self.credits
    }

    /// Codex model-unsupported denials in LRU recency order, at most 32.
    #[must_use]
    pub fn model_denials(&self) -> &[ModelDenial] {
        &self.model_denials
    }

    /// How requests are paced onto the account.
    #[must_use]
    pub fn pace(&self) -> &Pace {
        &self.pace
    }

    /// Recorded plan-lapse notice when an Anthropic OAuth profile recheck no
    /// longer reports the Max or Pro plan.
    #[must_use]
    pub fn subscription_lost(&self) -> Option<&SubscriptionLost> {
        self.subscription_lost.as_ref()
    }

    /// Transitions the account into [`Health::Error`] with `code` at `now`,
    /// dropping any active rest, and returns whether state changed.
    ///
    /// Account-refusal errors take precedence over all subsequent errors so a
    /// stale token failure never masks the refusal requiring operator action.
    /// Duplicate error codes and `CredentialRejected` on an already-errored
    /// account are ignored so concurrent failures report once.
    pub(crate) fn fail(
        &mut self,
        code: ErrorCode,
        detail: Text,
        link: Option<Link>,
        now: Time,
        events: &mut Vec<Event>,
    ) -> bool {
        let kept = match (&self.health, code) {
            (Health::Ok | Health::Resting { .. }, _) => false,
            (Health::Error(_), ErrorCode::CredentialRejected) => true,
            (Health::Error(old), ErrorCode::RefreshRejected | ErrorCode::Refused(_)) => {
                matches!(old.code, ErrorCode::Refused(_)) || old.code == code
            }
        };
        if kept {
            return false;
        }
        self.health = Health::Error(ErrorReason::new(code, detail, now, link));
        events.push(Event::Errored {
            account: self.id,
            code,
        });
        true
    }

    /// Arms or escalates the ephemeral 401 cooldown on an API-key account along
    /// `[60s, 300s, 900s, 3600s]`. Concurrent in-flight 401s arriving while a
    /// cooldown is already active (`now < until`) are deduplicated so a single
    /// burst only steps one rung. Never puts the account into permanent
    /// `Health::Error`.
    pub(crate) fn reject_credential(&mut self, now: Time, events: &mut Vec<Event>) -> bool {
        if self.credential_until.is_some_and(|until| now < until) {
            return false;
        }
        let idx = (self.credential_rejections as usize).min(CREDENTIAL_COOLDOWNS.len() - 1);
        let cooldown = CREDENTIAL_COOLDOWNS[idx];
        self.credential_rejections = self.credential_rejections.saturating_add(1);
        let until = now + cooldown;
        self.credential_until = Some(until);
        events.push(Event::CredentialRejected {
            account: self.id,
            until,
            count: self.credential_rejections,
        });
        true
    }

    /// Clears any active 401 cooldown and resets the escalation counter back to
    /// 0. Called on any `< 400` reply, `Command::Enable`, `Command::SignedIn`,
    /// or `Command::CredentialReplaced`.
    pub(crate) fn clear_credential_rejected(&mut self, unblocked: &mut Unblocked) -> bool {
        let was_blocked = self.credential_until.take().is_some();
        let had_count = self.credential_rejections > 0;
        self.credential_rejections = 0;
        if was_blocked {
            unblocked.mark_shared();
        }
        was_blocked || had_count
    }

    /// Arms or extends the ephemeral 30-second cooldown when this account's
    /// routing proxy fails. Never puts the account into `Health::Error`.
    pub(crate) fn mark_routing_failed(&mut self, now: Time, events: &mut Vec<Event>) -> Time {
        let ends = now + ROUTING_FAILURE_COOLDOWN;
        let until = self.routing_failed_until.map_or(ends, |old| old.max(ends));
        self.routing_failed_until = Some(until);
        events.push(Event::RoutingFailed {
            account: self.id,
            until,
        });
        until
    }

    /// Clears any active routing-proxy failure cooldown.
    pub(crate) fn clear_routing_failed(&mut self, unblocked: &mut Unblocked) -> bool {
        let was_blocked = self.routing_failed_until.take().is_some();
        if was_blocked {
            unblocked.mark_shared();
        }
        was_blocked
    }

    /// Records an entitlement denial for a request sent under `sent_epoch` and
    /// returns whether it advanced the cooldown ladder.
    ///
    /// Denials from requests sent before the latest counted denial are ignored
    /// as duplicates. Otherwise the count increments, the cooldown steps up
    /// without shortening an existing deadline, and the original `since`
    /// timestamp is preserved alongside the newest detail.
    pub(crate) fn deny_entitlement(
        &mut self,
        sent_epoch: u32,
        detail: Option<&Text>,
        now: Time,
        events: &mut Vec<Event>,
    ) -> bool {
        if sent_epoch < self.entitlement_epoch {
            return false;
        }
        let prior = self.entitlement.take();
        let count = prior
            .as_ref()
            .map_or(1, |prior| prior.count.saturating_add(1));
        let ends = now + entitlement_cooldown(count);
        let until = prior
            .as_ref()
            .and_then(|prior| prior.until)
            .map_or(ends, |old| old.max(ends));
        self.entitlement_epoch = self.entitlement_epoch.saturating_add(1);
        self.entitlement = Some(Entitlement {
            until: Some(until),
            detail: detail
                .cloned()
                .or_else(|| prior.as_ref().and_then(|prior| prior.detail.clone())),
            since: prior.as_ref().map_or(now, |prior| prior.since),
            count,
        });
        events.push(Event::EntitlementDenied {
            account: self.id,
            until,
            count,
        });
        true
    }

    /// Clears the entitlement denial record on a completion sent at or after
    /// the latest denial epoch, returning whether state changed.
    ///
    /// The epoch never resets so an earlier in-flight 403 cannot re-arm a
    /// stale denial after recovery.
    pub(crate) fn clear_entitlement(
        &mut self,
        sent_epoch: u32,
        events: &mut Vec<Event>,
        unblocked: &mut Unblocked,
    ) -> bool {
        if self.entitlement.is_none() || sent_epoch < self.entitlement_epoch {
            return false;
        }
        if let Some(cleared) = self.entitlement.take()
            && cleared.until.is_some()
        {
            unblocked.mark_shared();
        }
        events.push(Event::EntitlementCleared { account: self.id });
        true
    }

    /// Arms or extends a usage-credits hold for `model`'s family under `reason`
    /// with the pool's next `order`.
    ///
    /// Extends without shortening an existing hold, increments the consecutive
    /// refusal count while preserving `since`, and advances `credits_epoch` so
    /// only a later completion can clear it. When already at 32 holds, evicts
    /// the oldest hold keyed by an exact unknown model.
    pub(crate) fn hold_credits(
        &mut self,
        model: &Model,
        reason: CreditsReason,
        detail: &Text,
        order: u64,
        now: Time,
        changes: &mut Changes,
    ) {
        let key = CreditsKey::for_model(model);
        let ends = now + reason.hold();
        self.credits_epoch = self.credits_epoch.saturating_add(1);
        let epoch = self.credits_epoch;
        let until = match self.credits.iter_mut().find(|hold| hold.key == key) {
            Some(hold) => {
                let until = hold.until.map_or(ends, |old| old.max(ends));
                hold.model = model.id().clone();
                hold.reason = reason;
                hold.detail = Some(detail.clone());
                hold.count = hold.count.saturating_add(1);
                hold.until = Some(until);
                hold.order = order;
                hold.epoch = epoch;
                until
            }
            None => {
                self.make_room(changes);
                self.credits.push(CreditsHold {
                    key: key.clone(),
                    model: model.id().clone(),
                    reason,
                    detail: Some(detail.clone()),
                    since: now,
                    count: 1,
                    until: Some(ends),
                    order,
                    epoch,
                });
                ends
            }
        };
        changes.events.push(Event::CreditsHeld {
            account: self.id,
            key,
            until,
        });
    }

    /// Drops the oldest hold keyed by an exact model, the first of them on a
    /// tie, when the account already keeps 32.
    fn make_room(&mut self, changes: &mut Changes) {
        if self.credits.len() < MAX_CREDITS_HOLDS {
            return;
        }
        let oldest = self
            .credits
            .iter()
            .enumerate()
            .filter(|(_, hold)| hold.key.model().is_some())
            .min_by_key(|(_, hold)| hold.order)
            .map(|(index, _)| index);
        if let Some(index) = oldest {
            let dropped = self.credits.remove(index);
            changes.unblocked.mark_credits(&dropped.key);
            changes.events.push(Event::CreditsHoldEnded {
                account: self.id,
                key: dropped.key,
                removed: true,
            });
        }
    }

    /// Removes any usage-credits hold matching `model` when `sent_epoch` is at
    /// or after the hold's epoch, returning whether a hold was cleared.
    pub(crate) fn clear_credits(
        &mut self,
        model: Option<&Model>,
        sent_epoch: u32,
        events: &mut Vec<Event>,
        unblocked: &mut Unblocked,
    ) -> bool {
        let Some(model) = model else {
            return false;
        };
        let Some(index) = self
            .credits
            .iter()
            .position(|hold| hold.key.matches(model) && sent_epoch >= hold.epoch)
        else {
            return false;
        };
        let cleared = self.credits.remove(index);
        if cleared.until.is_some() {
            unblocked.mark_credits(&cleared.key);
        }
        events.push(Event::CreditsHoldEnded {
            account: self.id,
            key: cleared.key,
            removed: true,
        });
        true
    }

    /// Moves active usage-credits holds matching `models` to the back of the
    /// recheck order without extending their deadlines, returning whether any
    /// moved.
    pub(crate) fn defer_credits(
        &mut self,
        models: [Option<&Model>; 2],
        order: u64,
        now: Time,
    ) -> bool {
        let mut moved = false;
        for hold in &mut self.credits {
            let held = hold.until.is_some_and(|until| until > now);
            if held && models.iter().flatten().any(|model| hold.key.matches(model)) {
                hold.order = order;
                moved = true;
            }
        }
        moved
    }

    /// Whether a hold in force for `models` would move to the back of the
    /// recheck order.
    pub(crate) fn defers_credits(&self, models: [Option<&Model>; 2], now: Time) -> bool {
        self.credits.iter().any(|hold| {
            hold.until.is_some_and(|until| until > now)
                && models.iter().flatten().any(|model| hold.key.matches(model))
        })
    }

    /// Records a Codex model-unsupported 400 for `model` sent under
    /// `sent_epoch`, stepping up `[5m, 15m, 1h]` and evicting the oldest entry
    /// at cap 32.
    pub(crate) fn deny_model(
        &mut self,
        model: &ModelId,
        sent_epoch: u32,
        detail: Option<&Text>,
        now: Time,
        events: &mut Vec<Event>,
    ) -> bool {
        if !is_model_denial_key(model.as_str()) {
            return false;
        }
        let existing_idx = self.model_denials.iter().position(|d| d.model == *model);
        if let Some(idx) = existing_idx
            && sent_epoch < self.model_denials[idx].epoch
        {
            return false;
        }
        let prior = existing_idx.map(|idx| self.model_denials.remove(idx));
        let count = prior.as_ref().map_or(1, |p| p.count.saturating_add(1));
        let ends = now + model_denial_cooldown(count);
        let until = prior
            .as_ref()
            .and_then(|p| p.until)
            .map_or(ends, |old| old.max(ends));
        while self.model_denials.len() >= MAX_MODEL_DENIALS {
            self.model_denials.remove(0);
        }
        self.model_denial_epoch = self.model_denial_epoch.saturating_add(1);
        let epoch = self.model_denial_epoch;
        self.model_denials.push(ModelDenial {
            model: model.clone(),
            until: Some(until),
            detail: detail
                .cloned()
                .or_else(|| prior.as_ref().and_then(|p| p.detail.clone())),
            since: prior.as_ref().map_or(now, |p| p.since),
            count,
            epoch,
        });
        events.push(Event::ModelDenied {
            account: self.id,
            model: model.clone(),
            until,
            count,
        });
        true
    }

    /// Clears a Codex model denial for `model` on a 2xx completion sent at or
    /// after its denial epoch.
    pub(crate) fn clear_model_denied(
        &mut self,
        model: Option<&ModelId>,
        sent_epoch: u32,
        events: &mut Vec<Event>,
        unblocked: &mut Unblocked,
    ) -> bool {
        let Some(model) = model else {
            return false;
        };
        if !is_model_denial_key(model.as_str()) {
            return false;
        }
        let Some(idx) = self
            .model_denials
            .iter()
            .position(|d| d.model == *model && sent_epoch >= d.epoch)
        else {
            return false;
        };
        let cleared = self.model_denials.remove(idx);
        if cleared.until.is_some() {
            unblocked.mark_shared();
        }
        events.push(Event::ModelDenialCleared {
            account: self.id,
            model: cleared.model,
        });
        true
    }

    /// Updates `plan.codex_plan_type` from the provider's plan-type header,
    /// clearing all learned model denials when a known plan changes. Returns
    /// `(plan_changed, denials_cleared, active_denial_unblocked)`.
    pub(crate) fn set_codex_plan_type(&mut self, raw: &Text) -> (bool, bool, bool) {
        let Some(next) = bound_text(raw.as_str(), 64) else {
            return (false, false, false);
        };
        let prior = self.plan.codex_plan_type.clone();
        if prior.as_ref() == Some(&next) {
            return (false, false, false);
        }
        self.plan.codex_plan_type = Some(next);
        if prior.is_some() && !self.model_denials.is_empty() {
            let unblocked = self.model_denials.iter().any(|d| d.until.is_some());
            self.model_denials.clear();
            return (true, true, unblocked);
        }
        (true, false, false)
    }

    /// Clears all learned Codex model denials after a plan change.
    pub(crate) fn clear_all_model_denials(
        &mut self,
        events: &mut Vec<Event>,
        unblocked: &mut Unblocked,
    ) -> bool {
        if self.model_denials.is_empty() {
            return false;
        }
        if self.model_denials.iter().any(|d| d.until.is_some()) {
            unblocked.mark_shared();
        }
        self.model_denials.clear();
        events.push(Event::ModelDenialsCleared { account: self.id });
        true
    }
}

/// Whether `raw` is a valid exact key for a Codex model denial.
pub(crate) fn is_model_denial_key(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The cooldown of the `count`th model denial in a row: 5 minutes, 15, then an
/// hour for every later one.
fn model_denial_cooldown(count: u32) -> Duration {
    let [first, second, later] = MODEL_DENIAL_COOLDOWNS;
    match count {
        0 | 1 => first,
        2 => second,
        _ => later,
    }
}

/// The saved model denials an account keeps: up to 32 valid keys in order,
/// with a later entry for the same model replacing an earlier one.
fn restored_model_denials(saved: Vec<ModelDenial>) -> Vec<ModelDenial> {
    let mut kept: Vec<ModelDenial> = Vec::with_capacity(saved.len().min(MAX_MODEL_DENIALS));
    for mut denial in saved {
        if !is_model_denial_key(denial.model.as_str()) {
            continue;
        }
        denial.epoch = 0;
        if let Some(pos) = kept.iter().position(|d| d.model == denial.model) {
            kept.remove(pos);
        }
        if kept.len() >= MAX_MODEL_DENIALS {
            kept.remove(0);
        }
        kept.push(denial);
    }
    kept
}

/// The cooldown of the `count`th entitlement denial in a row: 5 minutes, 15,
/// then an hour for every later one.
fn entitlement_cooldown(count: u32) -> Duration {
    let [first, second, later] = ENTITLEMENT_COOLDOWNS;
    match count {
        0 | 1 => first,
        2 => second,
        _ => later,
    }
}

/// The saved holds an account keeps: the first 32, with a later hold under an
/// earlier one's key in its place.
fn restored_holds(saved: Vec<CreditsHold>) -> Vec<CreditsHold> {
    let mut holds: Vec<CreditsHold> = Vec::with_capacity(saved.len().min(MAX_CREDITS_HOLDS));
    for hold in saved.into_iter().take(MAX_CREDITS_HOLDS) {
        match holds.iter_mut().find(|kept| kept.key == hold.key) {
            Some(kept) => *kept = hold,
            None => holds.push(hold),
        }
    }
    holds
}
