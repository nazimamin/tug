//! Account resource mappings for `/v1/accounts/*` requests, replies, and
//! cross-resource `AccountRef` values.

use serde_json::{Value, json};
use tug_core::{
    AccessToken, AccountId, AccountName, AccountView, ApiRateLimit, AuthKind as DomainAuthKind,
    BackendQuota as CoreBackendQuota, BackendQuotaWindow as CoreBackendQuotaWindow,
    BackendQuotaWindows as CoreBackendQuotaWindows, CordonOutcome,
    CreditSource as CoreCreditSource, CreditView, EventId, LoginView, ReleaseOutcome, RoutingUrl,
    Source as CoreSource, Time, UpstreamUrl,
};
use tug_domain::{
    AccountCaps as DomainCaps, AccountThresholds as DomainThresholds, Bucket,
    CodexModelBucket as DomainCodexBucket, CodexModelLimit as DomainCodexLimit,
    CreditsHold as DomainHold, CreditsReason as DomainReason, Eligibility,
    Entitlement as DomainEntitlement, ErrorCode as DomainCode, FallbackTier as DomainFallbackTier,
    Health, MaxSpend, ModelDenial as DomainDenial, Plan as DomainPlan, Provider as DomainProvider,
    Quota as DomainQuota, Reason, RecentModel as DomainRecentModel, RefusalCode,
    Verdict as DomainVerdict, Window,
};
use tug_protocol::{
    Account, AccountCredit, AccountErrorCode, AccountList, AccountRef, AccountState, AddAccount,
    ApiQuota, AuthKind, BackendQuota, BackendQuotaWindow, BackendQuotaWindows, CannotServe,
    CodexBucket, CodexModelLimit, Cordoned, CreditError, CreditIncomplete, CreditSource,
    CreditUnpricedModel, CreditsHold, CreditsReason, Entitlement, ErrorCode, FallbackTier,
    FamilyServes, Identity, Login, ModelDenial, Plan, Provider, Quota, QuotaVerdict, QuotaWindow,
    RecentModel, Released, Secret, Source, SwitchReason, Switched, Text, ThresholdKey, Thresholds,
    UsageCap, Verdict,
};

use super::problem::invalid_credential;
use super::{family, optional_timestamp, provider, timestamp, unsupported};
use crate::reply::Refused;

/// The version of the credential's body the core reads
/// ([`tug_core::Credential::from_stored`]).
const CREDENTIAL_BODY: u32 = 1;
/// The command that repairs an Anthropic account in error.
const REMEDY_ANTHROPIC: &str = "tug login";
/// The command that repairs a long-lived Anthropic account in error.
const REMEDY_LONG_LIVED: &str = "tug login --long-lived";
/// The command that repairs a Codex account in error.
const REMEDY_CODEX: &str = "tug login --codex";
/// The command that repairs an API-key account in error.
const REMEDY_API_KEY: &str = "tug accounts set-key";

/// `GET /v1/accounts`.
pub(crate) fn list(views: &[AccountView], last: EventId) -> AccountList {
    AccountList {
        accounts: views.iter().map(one).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

/// One account, from its view: never a token.
pub(crate) fn one(view: &AccountView) -> Account {
    let account = view.account();
    let long_lived = view.login().is_some_and(LoginView::long_lived);
    Account {
        id: u64::from(account.id()),
        name: Text::new(account.name().as_str()),
        provider: provider(account.provider()),
        auth_kind: auth_kind(account.auth_kind()),
        priority: account.priority(),
        disabled: account.disabled(),
        current: view.current(),
        state: state(
            account.provider(),
            account.auth_kind(),
            long_lived,
            account.health(),
        ),
        cannot_serve: view.cannot_serve().map(cannot_serve),
        quota: quota(account.quota()),
        login: view.login().map(login),
        source: view.source().map(source),
        identity: view.identity().map(|(identity, email)| Identity {
            email: email.map(|email| Text::new(email.as_str())),
            account_uuid: identity.account().map(|uuid| Text::new(uuid.as_str())),
            org_uuid: identity.org().map(|uuid| Text::new(uuid.as_str())),
            org_name: identity.org_name().map(|name| Text::new(name.as_str())),
            workspace_id: identity.workspace_id().map(|id| Text::new(id.as_str())),
            codex_account_id: identity.codex_account_id().map(|id| Text::new(id.as_str())),
            codex_user_id: identity.codex_user_id().map(|id| Text::new(id.as_str())),
        }),
        plan: plan(account.plan()),
        switch_threshold: thresholds(view.thresholds()),
        entitlement: account.entitlement().map(entitlement),
        billing_until: optional_timestamp(account.billing_until()),
        credential_until: optional_timestamp(account.credential_until()),
        credential_rejections: account.credential_rejections(),
        credits: account.credits().iter().map(credits).collect(),
        serves: view
            .serves()
            .iter()
            .map(|(served, reason)| FamilyServes {
                family: family(*served),
                cannot_serve: reason.map(cannot_serve),
            })
            .collect(),
        cordoned_at: optional_timestamp(view.cordoned_at()),
        cordon_remaining: view.cordon_remaining(),
        display_order: view.display_order(),
        recent_models: view.recent_models().iter().map(recent_model).collect(),
        model_denials: account.model_denials().iter().map(model_denial).collect(),
        subscription_lost: account
            .subscription_lost()
            .map(super::probe::subscription_lost),
        outside_spend: super::probe::outside_spend_map(view.outside_spend()),
        forecast: super::probe::window_forecast_map(view.forecast()),
        ends_at: optional_timestamp(account.ends_at()),
        max_usage: usage_cap(account.max_usage()),
        max_spend: account.max_spend().map(MaxSpend::value),
        allow_extra_usage: account.allow_extra_usage(),
        prefer_extra_usage: account.prefer_extra_usage(),
        on_extra_usage: view.on_extra_usage(),
        fallback_tier: view.fallback_tier().map(fallback_tier),
        auto_redeem_reset: account.auto_redeem_reset(),
        allowed_models: account
            .allowed_models()
            .iter()
            .map(|p| Text::new(p.as_str()))
            .collect(),
        routing: view.routing().map(|t| Text::new(t.as_str())),
        routing_failed_until: optional_timestamp(view.routing_failed_until()),
        upstream: view.upstream().map(|t| Text::new(t.as_str())),
        is_local_upstream: view.is_local_upstream(),
        message_threads: view.message_threads(),
        credit: view.credit().map(credit_out),
        backend_quota: view.backend_quota().map(backend_quota_out),
        import_from: view.import_from().map(Text::new),
    }
}

/// Maps a core [`CreditView`] into wire [`AccountCredit`]. Never carries
/// `admin_key`.
pub(crate) fn credit_out(view: &CreditView) -> AccountCredit {
    let source = match view.source {
        CoreCreditSource::Admin => CreditSource::Admin,
        CoreCreditSource::Local => CreditSource::Local,
    };
    let incomplete = view.incomplete.as_ref().map(|inc| CreditIncomplete {
        replies: inc.replies,
        models: inc
            .models
            .iter()
            .map(|m| CreditUnpricedModel {
                model: Text::new(&m.model),
                replies: m.replies,
                reason: Text::new(&m.reason),
            })
            .collect(),
    });
    let error = view.error.as_ref().map(|err| CreditError {
        kind: Text::new(&err.kind),
        status: err.status,
        message: Text::new(&err.message),
        at: timestamp(err.at),
    });
    AccountCredit {
        source,
        estimate: view.estimate,
        upper_bound: view.upper_bound,
        currency: Text::new(&view.currency),
        exponent: view.exponent,
        amount_minor: view.amount_minor,
        spent_minor: view.spent_minor,
        remaining_minor: view.remaining_minor,
        exceeded_minor: view.exceeded_minor,
        used_fraction: view.used_fraction,
        workspace_id: view.workspace_id.as_deref().map(Text::new),
        cycle_start: timestamp(view.cycle_start),
        cycle_end: timestamp(view.cycle_end),
        as_of: optional_timestamp(view.as_of),
        tracked_since: optional_timestamp(view.tracked_since),
        last_reply_at: optional_timestamp(view.last_reply_at),
        replies: view.replies,
        next_refresh_at: optional_timestamp(view.next_refresh_at),
        incomplete,
        error,
    }
}

fn backend_window_out(win: &CoreBackendQuotaWindow) -> BackendQuotaWindow {
    BackendQuotaWindow {
        utilization: win.utilization,
        reset_at: optional_timestamp(win.reset_at_ms.map(Time::from_millis)),
    }
}

fn backend_windows_out(wins: &CoreBackendQuotaWindows) -> BackendQuotaWindows {
    BackendQuotaWindows {
        five_hour: wins.five_hour.as_ref().map(backend_window_out),
        weekly: wins.weekly.as_ref().map(backend_window_out),
        monthly: wins.monthly.as_ref().map(backend_window_out),
    }
}

/// Maps a probed third-party backend quota snapshot into wire [`BackendQuota`].
pub(crate) fn backend_quota_out(view: &CoreBackendQuota) -> BackendQuota {
    BackendQuota {
        label: Text::new(&view.label),
        text: Text::new(&view.text),
        utilization: view.utilization,
        at: timestamp(Time::from_millis(view.at_ms)),
        windows: view.windows.as_ref().map(backend_windows_out),
    }
}

/// The reply of `POST /v1/accounts/{id}/cordon` and `.../uncordon`.
pub(crate) fn cordoned(outcome: &CordonOutcome) -> Cordoned {
    Cordoned {
        account: one(&outcome.account),
        cordoned: outcome.cordoned,
        remaining: outcome.remaining,
        in_service: super::count(outcome.in_service),
    }
}

/// The reply of `POST /v1/accounts/{id}/release`.
pub(crate) fn released(outcome: &ReleaseOutcome) -> Released {
    Released {
        account: one(&outcome.account),
        released: outcome.released,
        still_current: outcome.still_current,
    }
}

/// Maps domain `AuthKind` to the wire enum.
pub(crate) fn auth_kind(kind: DomainAuthKind) -> AuthKind {
    match kind {
        DomainAuthKind::OAuth => AuthKind::OAuth,
        DomainAuthKind::ApiKey => AuthKind::ApiKey,
    }
}

/// Maps domain per-minute API rate limits to the wire `ApiQuota`.
pub(crate) fn api_quota(limit: &ApiRateLimit) -> ApiQuota {
    ApiQuota {
        tokens_limit: limit.tokens_limit(),
        tokens_remaining: limit.tokens_remaining(),
        requests_limit: limit.requests_limit(),
        requests_remaining: limit.requests_remaining(),
        resets_at: optional_timestamp(limit.resets_at()),
        requests_resets_at: optional_timestamp(limit.requests_resets_at()),
        input_tokens_limit: limit.input_tokens_limit(),
        input_tokens_remaining: limit.input_tokens_remaining(),
        input_tokens_resets_at: optional_timestamp(limit.input_tokens_resets_at()),
        output_tokens_limit: limit.output_tokens_limit(),
        output_tokens_remaining: limit.output_tokens_remaining(),
        output_tokens_resets_at: optional_timestamp(limit.output_tokens_resets_at()),
    }
}

/// Whether an account is resting or in error. An error carries the
/// provider-specific command that repairs it.
pub(crate) fn state(
    provider: DomainProvider,
    auth: DomainAuthKind,
    long_lived: bool,
    health: &Health,
) -> AccountState {
    let remedy = match (provider, auth, long_lived) {
        (_, DomainAuthKind::ApiKey, _) => REMEDY_API_KEY,
        (DomainProvider::Anthropic, DomainAuthKind::OAuth, true) => REMEDY_LONG_LIVED,
        (DomainProvider::Anthropic, DomainAuthKind::OAuth, false) => REMEDY_ANTHROPIC,
        (DomainProvider::Codex, DomainAuthKind::OAuth, _) => REMEDY_CODEX,
    };
    match health {
        Health::Ok => AccountState::Ok,
        Health::Resting { until, since: _ } => AccountState::Resting {
            until: timestamp(*until),
        },
        Health::Error(reason) => AccountState::Error {
            code: error_code(reason.code()),
            detail: Text::new(reason.detail().as_str()),
            since: Some(timestamp(reason.since())),
            link: reason.link().map(|link| Text::new(link.as_str())),
            remedy: Some(Text::new(remedy)),
        },
    }
}

fn quota(quota: &DomainQuota) -> Quota {
    let verdict = quota.verdict().map(|seen| QuotaVerdict {
        value: verdict(seen.value()),
        seen_at: timestamp(seen.at()),
    });
    Quota {
        five_hour: window(quota.five_hour()),
        weekly: window(quota.weekly()),
        fable: window(quota.fable()),
        sonnet: window(quota.sonnet()),
        five_hour_stated: quota.five_hour_stated(),
        weekly_stated: quota.weekly_stated(),
        verdict,
        codex_buckets: quota.codex_buckets().iter().map(codex_bucket).collect(),
        codex_model_limits: quota
            .codex_model_limits()
            .iter()
            .map(codex_model_limit)
            .collect(),
        scoped_weekly: quota
            .scoped_weekly()
            .iter()
            .map(super::probe::scoped_weekly)
            .collect(),
        spend: quota.spend().map(super::probe::spend),
        reset_credits: quota.reset_credits().map(super::probe::reset_credits),
        api: quota.api().map(api_quota),
    }
}

pub(crate) fn codex_bucket(bucket: &DomainCodexBucket) -> CodexBucket {
    CodexBucket {
        slug: Text::new(bucket.slug().as_str()),
        name: Text::new(bucket.name().as_str()),
        used: bucket.used().value(),
        resets_at: optional_timestamp(bucket.resets_at()),
        seen_at: timestamp(bucket.seen_at()),
    }
}

fn codex_model_limit(limit: &DomainCodexLimit) -> CodexModelLimit {
    CodexModelLimit {
        model: Text::new(limit.model().as_str()),
        limit: Text::new(limit.limit().as_str()),
    }
}

fn recent_model(recent: &DomainRecentModel) -> RecentModel {
    RecentModel {
        model: Text::new(recent.model.as_str()),
        at: timestamp(recent.at),
    }
}

fn model_denial(denial: &DomainDenial) -> ModelDenial {
    ModelDenial {
        model: Text::new(denial.model().as_str()),
        detail: denial.detail().map(|detail| Text::new(detail.as_str())),
        since: timestamp(denial.since()),
        count: denial.count(),
        until: optional_timestamp(denial.until()),
    }
}

fn window(window: &Window) -> QuotaWindow {
    let reading = window.reading();
    QuotaWindow {
        used: reading.map(|seen| seen.value().value()),
        resets_at: optional_timestamp(window.resets_at()),
        seen_at: optional_timestamp(reading.map(|seen| seen.at())),
    }
}

fn verdict(verdict: DomainVerdict) -> Verdict {
    match verdict {
        DomainVerdict::Allowed => Verdict::Allowed,
        DomainVerdict::AllowedWarning => Verdict::AllowedWarning,
        DomainVerdict::Rejected => Verdict::Rejected,
        DomainVerdict::Unknown => Verdict::Unknown,
    }
}

fn login(view: &LoginView) -> Login {
    Login {
        expires_at: timestamp(view.expires_at()),
        refresh_expires_at: optional_timestamp(view.refresh_expires_at()),
        renewed_at: optional_timestamp(view.renewed_at()),
        renewable: view.renewable(),
        long_lived: view.long_lived(),
        held_until: optional_timestamp(view.held_until()),
        unsaved: view.unsaved(),
    }
}

fn source(source: CoreSource) -> Source {
    match source {
        CoreSource::Login => Source::Login,
        CoreSource::Import => Source::Import,
    }
}

fn plan(plan: &DomainPlan) -> Plan {
    let text = |text: Option<&tug_domain::Text>| text.map(|text| Text::new(text.as_str()));
    Plan {
        organization_type: text(plan.organization_type()),
        rate_limit_tier: text(plan.rate_limit_tier()),
        seat_tier: text(plan.seat_tier()),
        max: plan.max(),
        pro: plan.pro(),
        codex_plan_type: text(plan.codex_plan_type()),
    }
}

/// An account's own thresholds, as the config file gives them, or `None`
/// when it takes the pool's.
fn thresholds(own: DomainThresholds) -> Option<Thresholds> {
    match own {
        DomainThresholds::Inherit => None,
        DomainThresholds::All(ratio) => Some(Thresholds::from_iter([(
            ThresholdKey::Default,
            ratio.value(),
        )])),
        DomainThresholds::Some(table) => {
            let default = table
                .default_ratio()
                .map(|ratio| (ThresholdKey::Default, ratio.value()));
            let entries = super::settings::entries(|bucket| table.own(bucket));
            Some(default.into_iter().chain(entries).collect())
        }
    }
}

fn entitlement(record: &DomainEntitlement) -> Entitlement {
    Entitlement {
        detail: record.detail().map(|detail| Text::new(detail.as_str())),
        since: timestamp(record.since()),
        count: record.count(),
        until: optional_timestamp(record.until()),
    }
}

fn credits(hold: &DomainHold) -> CreditsHold {
    CreditsHold {
        family: family(hold.key().family()),
        model: Text::new(hold.model().as_str()),
        reason: match hold.reason() {
            DomainReason::NotInPlan => CreditsReason::NotInPlan,
            DomainReason::AllowanceSpent => CreditsReason::AllowanceSpent,
        },
        detail: hold.detail().map(|detail| Text::new(detail.as_str())),
        since: timestamp(hold.since()),
        count: hold.count(),
        until: optional_timestamp(hold.until()),
    }
}

/// The reply of a switch to `account`: whether traffic follows it, and why not,
/// as answers. `name_of` names an account that outranks it.
pub(crate) fn switched(
    account: Account,
    eligibility: Eligibility,
    name_of: impl Fn(AccountId) -> Option<AccountName>,
) -> Switched {
    let (eligible, reason, outranked_by) = match eligibility {
        Eligibility::Eligible => (true, None, None),
        Eligibility::Cannot(reason) => (false, Some(switch_reason(reason)), None),
        Eligibility::OutrankedByPriority(by) => {
            (false, Some(SwitchReason::OutrankedByPriority), Some(by))
        }
        Eligibility::OutrankedByReset(by) => {
            (false, Some(SwitchReason::OutrankedByReset), Some(by))
        }
    };
    Switched {
        account,
        eligible,
        reason,
        outranked_by: outranked_by.map(|by| named(by, name_of(by).as_ref())),
    }
}

/// An account's hard usage cap (`accounts.<name>.max_usage`), or `None` when
/// uncapped.
fn usage_cap(caps: DomainCaps) -> Option<UsageCap> {
    match caps {
        DomainCaps::None => None,
        DomainCaps::All(cap) => Some(UsageCap {
            all: Some(cap.value()),
            ..UsageCap::default()
        }),
        DomainCaps::Some(table) => Some(UsageCap {
            all: None,
            default: table.default_cap().map(tug_domain::Cap::value),
            unified5h: table.own(Bucket::FiveHour).map(tug_domain::Cap::value),
            unified7d: table.own(Bucket::Weekly).map(tug_domain::Cap::value),
            unified7d_sonnet: table.own(Bucket::Sonnet).map(tug_domain::Cap::value),
            unified7d_fable: table.own(Bucket::Fable).map(tug_domain::Cap::value),
            tokens: table.tokens().map(tug_domain::Cap::value),
            requests: table.requests().map(tug_domain::Cap::value),
        }),
    }
}

/// An account's extra-usage fallback tier on the wire.
pub(crate) fn fallback_tier(tier: DomainFallbackTier) -> FallbackTier {
    match tier {
        DomainFallbackTier::Free => FallbackTier::Free,
        DomainFallbackTier::Paid => FallbackTier::Paid,
    }
}

/// A reason an account cannot serve, as the reason traffic will not follow
/// a switch to it.
fn switch_reason(reason: Reason) -> SwitchReason {
    match reason {
        Reason::Disabled => SwitchReason::Disabled,
        Reason::SpendCapped => SwitchReason::SpendCapped,
        Reason::Capped => SwitchReason::Capped,
        Reason::Entitlement => SwitchReason::Entitlement,
        Reason::CreditsRequired => SwitchReason::CreditsRequired,
        Reason::Routing => SwitchReason::Routing,
        Reason::Credential => SwitchReason::Credential,
        Reason::Billing => SwitchReason::Billing,
        Reason::Resting => SwitchReason::Resting,
        Reason::Error => SwitchReason::Error,
        Reason::Quota => SwitchReason::Quota,
        Reason::UpstreamRejected => SwitchReason::UpstreamRejected,
        Reason::AdvisorCapped => SwitchReason::AdvisorCapped,
        Reason::AdvisorQuota => SwitchReason::AdvisorQuota,
        Reason::Route => SwitchReason::Route,
        Reason::AdvisorRoute => SwitchReason::AdvisorRoute,
        Reason::Reserved => SwitchReason::Reserved,
        Reason::Cordoned => SwitchReason::Cordoned,
        Reason::ModelUnsupported => SwitchReason::ModelUnsupported,
    }
}

/// An account named in a reply, by its ID and its name. An account the
/// pool no longer has, which a session's last decision can still name, has
/// no name to give: `None`, on the wire `null`.
pub(crate) fn named(id: AccountId, name: Option<&AccountName>) -> AccountRef {
    AccountRef {
        id: u64::from(id),
        name: name.map(|name| Text::new(name.as_str())),
    }
}

/// The first reason an account cannot serve, on the wire.
pub(crate) fn cannot_serve(reason: Reason) -> CannotServe {
    match reason {
        Reason::Disabled => CannotServe::Disabled,
        Reason::SpendCapped => CannotServe::SpendCapped,
        Reason::Capped => CannotServe::Capped,
        Reason::Entitlement => CannotServe::Entitlement,
        Reason::CreditsRequired => CannotServe::CreditsRequired,
        Reason::Routing => CannotServe::Routing,
        Reason::Credential => CannotServe::Credential,
        Reason::Billing => CannotServe::Billing,
        Reason::Resting => CannotServe::Resting,
        Reason::Error => CannotServe::Error,
        Reason::Quota => CannotServe::Quota,
        Reason::UpstreamRejected => CannotServe::UpstreamRejected,
        Reason::AdvisorCapped => CannotServe::AdvisorCapped,
        Reason::AdvisorQuota => CannotServe::AdvisorQuota,
        Reason::Route => CannotServe::Route,
        Reason::AdvisorRoute => CannotServe::AdvisorRoute,
        Reason::Reserved => CannotServe::Reserved,
        Reason::Cordoned => CannotServe::Cordoned,
        Reason::ModelUnsupported => CannotServe::ModelUnsupported,
    }
}

/// Why an account is in error, on the wire, under the words the store keeps
/// it under (`tug-store/src/codec.rs`): a refusal of the account by the
/// provider's own code.
pub(crate) fn error_code(code: DomainCode) -> AccountErrorCode {
    match code {
        DomainCode::RefreshRejected => AccountErrorCode::RefreshRejected,
        DomainCode::CredentialRejected => AccountErrorCode::CredentialRejected,
        DomainCode::Refused(refusal) => match refusal {
            RefusalCode::VerificationRequired => AccountErrorCode::VerificationRequired,
            RefusalCode::AccountOnHold => AccountErrorCode::AccountOnHold,
            RefusalCode::OrganizationOnHold => AccountErrorCode::OrganizationOnHold,
            RefusalCode::OrganizationDisabled => AccountErrorCode::OrganizationDisabled,
            RefusalCode::RestrictedRegimeEndpoint => AccountErrorCode::RestrictedRegimeEndpoint,
            RefusalCode::IpNotInAllowedRange => AccountErrorCode::IpNotInAllowedRange,
        },
    }
}

/// Validates an API key handed in by a request (`POST /v1/accounts` with
/// `auth_kind: "api_key"` or `PUT /v1/accounts/{id}/credential`).
pub(crate) fn api_key(secret: &Secret) -> Result<AccessToken, Refused> {
    AccessToken::new(secret.expose().trim()).map_err(|_| {
        Refused::new(
            ErrorCode::InvalidCredential,
            Some(Text::new("its api_key cannot be used")),
        )
    })
}

/// `POST /v1/accounts`: the account to add, with its credential built as
/// the store keeps one, body version 1 (or an API-key credential when
/// `auth_kind` is `api_key`), plus an optional initial per-account routing URL.
pub(crate) fn add_account(
    new: AddAccount,
) -> Result<(tug_core::AddAccount, Option<RoutingUrl>), Refused> {
    let AddAccount {
        name,
        provider,
        auth_kind,
        credential,
        identity,
        plan: new_plan,
        priority,
        routing,
        upstream,
    } = new;
    let routing = parse_optional_routing(routing.as_ref())?;
    let upstream = upstream
        .as_deref()
        .map(|raw| {
            UpstreamUrl::parse(raw)
                .map_err(|msg| Refused::new(ErrorCode::BadRequest, Some(Text::new(msg))))
        })
        .transpose()?;
    let name = self::name(&name)?;
    let provider = match provider {
        Provider::Anthropic => tug_core::Provider::Anthropic,
        Provider::Codex => tug_core::Provider::Codex,
        Provider::Unknown | _ => {
            return Err(unsupported("this server does not serve that provider"));
        }
    };
    let auth_kind = match auth_kind {
        AuthKind::OAuth => DomainAuthKind::OAuth,
        AuthKind::ApiKey => DomainAuthKind::ApiKey,
        AuthKind::Unknown | _ => {
            return Err(unsupported("this server does not serve that auth kind"));
        }
    };
    let (credential, plan) = match auth_kind {
        DomainAuthKind::ApiKey => {
            if credential.refresh_token.is_some() {
                return Err(Refused::new(
                    ErrorCode::InvalidCredential,
                    Some(Text::new("an api-key account takes no refresh token")),
                ));
            }
            let key = api_key(&credential.access_token)?;
            (tug_core::Credential::api_key(key), DomainPlan::default())
        }
        DomainAuthKind::OAuth => {
            let identity = identity.unwrap_or_default();
            let domain_text = |s: Option<String>| s.as_deref().and_then(tug_domain::Text::new);
            let plan = match provider {
                tug_core::Provider::Anthropic => match new_plan {
                    Some(p) => DomainPlan::new(
                        domain_text(p.organization_type),
                        domain_text(p.rate_limit_tier),
                        domain_text(p.seat_tier),
                        p.max,
                        p.pro,
                    ),
                    None => DomainPlan::default(),
                },
                tug_core::Provider::Codex => {
                    let codex_plan = new_plan
                        .and_then(|p| p.codex_plan_type)
                        .or_else(|| identity.codex_plan_type.clone());
                    DomainPlan::codex(domain_text(codex_plan))
                }
            };
            let body = json!({
                "refresh_expires_at": credential
                    .refresh_expires_at
                    .map_or(Value::Null, |at| Value::from(at.unix_millis())),
                "account_uuid": identity.account_uuid,
                "org_uuid": identity.org_uuid,
                "org_name": identity.org_name,
                "codex_account_id": identity.codex_account_id,
                "codex_user_id": identity.codex_user_id,
                "email": identity.email,
            });
            let cred = tug_core::Credential::from_stored(
                credential.access_token.expose(),
                credential.refresh_token.as_ref().map(Secret::expose),
                Time::from_millis(credential.expires_at.unix_millis()),
                CREDENTIAL_BODY,
                &body,
            )
            .map_err(invalid_credential)?;
            (cred, plan)
        }
    };
    Ok((
        tug_core::AddAccount {
            name,
            provider,
            auth_kind,
            credential,
            plan,
            priority,
            upstream,
        },
        routing,
    ))
}

/// Parses an optional routing proxy secret into `Option<RoutingUrl>`, returning
/// `400 invalid_routing` with a password-masked detail on malformed input.
pub(crate) fn parse_optional_routing(raw: Option<&Secret>) -> Result<Option<RoutingUrl>, Refused> {
    let Some(secret) = raw else {
        return Ok(None);
    };
    RoutingUrl::parse(secret.expose())
        .map_err(|err| Refused::new(ErrorCode::InvalidRouting, Some(Text::new(&err))))
}

/// An account's name as a request gives it, or `invalid_name` with the
/// rule it breaks.
pub(crate) fn name(name: &str) -> Result<AccountName, Refused> {
    AccountName::new(name)
        .map_err(|error| Refused::new(ErrorCode::InvalidName, Some(Text::new(&error.to_string()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every refusal code of the domain, once each. The `match` has no
    /// catch-all, so a new code stops the build here until it is listed.
    fn refusals() -> [RefusalCode; 6] {
        let all = [
            RefusalCode::VerificationRequired,
            RefusalCode::AccountOnHold,
            RefusalCode::OrganizationOnHold,
            RefusalCode::OrganizationDisabled,
            RefusalCode::RestrictedRegimeEndpoint,
            RefusalCode::IpNotInAllowedRange,
        ];
        for code in all {
            match code {
                RefusalCode::VerificationRequired
                | RefusalCode::AccountOnHold
                | RefusalCode::OrganizationOnHold
                | RefusalCode::OrganizationDisabled
                | RefusalCode::RestrictedRegimeEndpoint
                | RefusalCode::IpNotInAllowedRange => {}
            }
        }
        all
    }

    /// Each reason and error code of the domain has its own case on the
    /// wire, by the words the store keeps it under.
    #[test]
    fn each_reason_and_error_has_its_own_case_on_the_wire() {
        let reasons = [
            Reason::Disabled,
            Reason::SpendCapped,
            Reason::Capped,
            Reason::Entitlement,
            Reason::CreditsRequired,
            Reason::Routing,
            Reason::Credential,
            Reason::Billing,
            Reason::Resting,
            Reason::Error,
            Reason::Quota,
            Reason::UpstreamRejected,
            Reason::AdvisorCapped,
            Reason::AdvisorQuota,
            Reason::Route,
            Reason::AdvisorRoute,
            Reason::Reserved,
            Reason::Cordoned,
            Reason::ModelUnsupported,
        ];
        let cases: Vec<CannotServe> = reasons.into_iter().map(cannot_serve).collect();
        assert_eq!(cases, CannotServe::KNOWN);
        let errors = [DomainCode::RefreshRejected, DomainCode::CredentialRejected]
            .into_iter()
            .chain(refusals().into_iter().map(DomainCode::Refused));
        let codes: Vec<&str> = errors.map(|code| error_code(code).as_str()).collect();
        // The store's words for the same codes (`tug-store/src/codec.rs`).
        assert_eq!(
            codes,
            [
                "refresh_rejected",
                "credential_rejected",
                "verification_required",
                "account_on_hold",
                "organization_on_hold",
                "organization_disabled",
                "restricted_regime_endpoint",
                "ip_not_in_allowed_range",
            ]
        );
        assert_eq!(codes.len(), AccountErrorCode::KNOWN.len());
    }
}
