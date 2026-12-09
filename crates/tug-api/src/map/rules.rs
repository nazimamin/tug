//! Mapping between domain/core rules & reservations and `tug-protocol` wire
//! types (`GET/POST /v1/rules`, `GET/DELETE /v1/rules/{id}`,
//! `GET /v1/reservations`).

use std::time::Duration;

use tug_core::{
    AccountChoice, AccountId, AccountName, AddedRule as CoreAddedRule, Core, EventId, LaunchId,
    LaunchRuleEnd, LaunchRuleSpec, ModelChoice, ModelPattern, NewRule as CoreNewRule,
    OnUnavailable as DomainUnavailable, ProfileName, Provider as DomainProvider, Reservation,
    ReservationView, ReserveOthers as DomainOthers, RouteAccountPreview as CoreRouteAccount,
    RouteColor as ConfigColor, RoutePreview as CoreRoutePreview, Rule as DomainRule,
    RuleColor as DomainColor, RuleEnd as DomainEnd, RuleHolder as DomainHolder, RuleId,
    RuleScope as DomainScope, RuleView, SessionId, Time, When,
};
use tug_protocol::{
    AccountChoiceKind, AccountRef, AddedRule, ErrorCode, LaunchRule, ModelChoiceKind, NewRule,
    OnUnavailable, Provider, Reservation as WireReservation, ReservationList, ReserveOthers,
    RouteAccountPreview, RoutePreview, RoutePreviewList, Rule, RuleAccounts, RuleAccountsSpec,
    RuleColor, RuleEnd, RuleEndSpec, RuleHolder, RuleList, RuleModel, RuleModelSpec,
    RuleReservation, RuleReservationSpec, RuleScope, RuleScopeSpec, RuleWhen, RuleWhenSpec, Text,
};

use super::account::named;
use super::settings::key_of;
use super::{provider, timestamp, unsupported};
use crate::reply::Refused;

/// `GET /v1/rules`.
pub(crate) fn list(views: &[RuleView], last: EventId) -> RuleList {
    RuleList {
        rules: views.iter().map(rule).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

/// One active rule on the wire.
pub(crate) fn rule(view: &RuleView) -> Rule {
    let name_of = |id: AccountId| -> Option<AccountName> {
        view.names
            .iter()
            .find_map(|(known, name)| (*known == id).then(|| name.clone()))
    };
    map_rule(
        &view.rule,
        name_of,
        view.shadowed,
        view.target
            .as_ref()
            .map(|(id, name)| named(*id, Some(name))),
    )
}

/// Reply of `POST /v1/rules`. Falls back to mapping `&added.rule` directly if
/// a very short-lived rule expired before the view read.
pub(crate) fn added(core: &Core, added: &CoreAddedRule, view: Option<&RuleView>) -> AddedRule {
    let rule = match view {
        Some(view) => rule(view),
        None => map_rule(
            &added.rule,
            |id| core.account(id).map(|(v, _)| v.account().name().clone()),
            false,
            None,
        ),
    };
    AddedRule {
        rule,
        session_seen: added.session_seen,
    }
}

fn map_rule(
    r: &DomainRule,
    name_of: impl Fn(AccountId) -> Option<AccountName>,
    shadowed: bool,
    target: Option<AccountRef>,
) -> Rule {
    Rule {
        id: Text::new(r.id.as_str()),
        scope: scope(&r.scope),
        when: RuleWhen {
            provider: r.when.provider.map(provider),
            models: r
                .when
                .models
                .iter()
                .map(|p| Text::new(p.as_str()))
                .collect(),
        },
        accounts: r.accounts.as_ref().map(|c| accounts_out(c, &name_of)),
        model: r.model.as_ref().map(model_out),
        reserve: r.reserve.as_ref().map(|res| reserve_out(res, &name_of)),
        bucket: r.bucket.map(key_of),
        on_unavailable: r.on_unavailable.map(on_unavailable_out),
        ends: ends_out(r.ends),
        created_at: timestamp(r.created_at),
        last_seen_at: timestamp(r.last_seen_at),
        shadowed,
        target,
        color: r.color.map(rule_color_out),
    }
}

/// `GET /v1/routes/preview`.
pub(crate) fn route_previews(views: &[CoreRoutePreview], last: EventId) -> RoutePreviewList {
    RoutePreviewList {
        routes: views.iter().map(route_preview).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

fn route_preview(view: &CoreRoutePreview) -> RoutePreview {
    RoutePreview {
        name: Text::new(view.name.as_str()),
        provider: provider(view.provider),
        patterns: view
            .patterns
            .iter()
            .map(|p| Text::new(p.as_str()))
            .collect(),
        bucket: view.bucket.map(key_of),
        color: view.color.map(rule_color_out),
        auto_created: view.auto_created,
        pinned: view
            .pinned
            .as_ref()
            .map(|(id, name)| named(*id, Some(name))),
        accounts: view.accounts.iter().map(route_account_preview).collect(),
        target: view
            .target
            .as_ref()
            .map(|(id, name)| named(*id, Some(name))),
        shadowed: view.shadowed,
    }
}

fn route_account_preview(view: &CoreRouteAccount) -> RouteAccountPreview {
    RouteAccountPreview {
        account: named(view.id, Some(&view.name)),
        eligible: view.eligible,
    }
}

pub(crate) fn rule_color_out(color: DomainColor) -> RuleColor {
    match color {
        DomainColor::Red => RuleColor::Red,
        DomainColor::Green => RuleColor::Green,
        DomainColor::Yellow => RuleColor::Yellow,
        DomainColor::Blue => RuleColor::Blue,
        DomainColor::Magenta => RuleColor::Magenta,
        DomainColor::Cyan => RuleColor::Cyan,
    }
}

pub(crate) fn rule_color_in(color: RuleColor) -> Result<ConfigColor, Refused> {
    match color {
        RuleColor::Red => Ok(ConfigColor::Red),
        RuleColor::Green => Ok(ConfigColor::Green),
        RuleColor::Yellow => Ok(ConfigColor::Yellow),
        RuleColor::Blue => Ok(ConfigColor::Blue),
        RuleColor::Magenta => Ok(ConfigColor::Magenta),
        RuleColor::Cyan => Ok(ConfigColor::Cyan),
        RuleColor::Unknown | _ => Err(unsupported("this server does not know that route color")),
    }
}

/// `GET /v1/reservations`.
pub(crate) fn reservations(views: &[ReservationView], last: EventId) -> ReservationList {
    ReservationList {
        reservations: views.iter().map(reservation).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

fn reservation(view: &ReservationView) -> WireReservation {
    let r = &view.reservation;
    WireReservation {
        rule: Text::new(r.rule.as_str()),
        holder: holder_out(&r.holder),
        account: named(r.account, view.account_name.as_ref()),
        models: r.models.iter().map(|p| Text::new(p.as_str())).collect(),
        others: others_out(r.others),
        permanent: r.permanent,
        ends: ends_out(r.ends),
        created_at: timestamp(view.created_at),
        last_seen_at: timestamp(r.last_seen_at),
    }
}

fn scope(scope: &DomainScope) -> RuleScope {
    match scope {
        DomainScope::Session(s) => RuleScope::Session {
            session: Text::new(s.as_str()),
        },
        DomainScope::Launch(l) => RuleScope::Launch {
            launch: u64::from(*l),
        },
        DomainScope::Profile(p) => RuleScope::Profile {
            profile: Text::new(p.as_str()),
        },
        DomainScope::Standing(n) => RuleScope::Standing {
            name: Text::new(n.as_str()),
        },
    }
}

fn holder_out(holder: &DomainHolder) -> RuleHolder {
    match holder {
        DomainHolder::Session(s) => RuleHolder::Session {
            session: Text::new(s.as_str()),
        },
        DomainHolder::Launch(l) => RuleHolder::Launch {
            launch: u64::from(*l),
        },
        DomainHolder::Profile(p) => RuleHolder::Profile {
            profile: Text::new(p.as_str()),
        },
    }
}

fn accounts_out(
    choice: &AccountChoice,
    name_of: impl Fn(AccountId) -> Option<AccountName>,
) -> RuleAccounts {
    let (kind, ids) = match choice {
        AccountChoice::Prefer(ids) => (AccountChoiceKind::Prefer, ids),
        AccountChoice::Only(ids) => (AccountChoiceKind::Only, ids),
    };
    RuleAccounts {
        kind,
        accounts: ids
            .iter()
            .map(|id| AccountRef {
                id: u64::from(*id),
                name: name_of(*id).map(|n| Text::new(n.as_str())),
            })
            .collect(),
    }
}

fn model_out(choice: &ModelChoice) -> RuleModel {
    let (kind, pats) = match choice {
        ModelChoice::Only(pats) => (ModelChoiceKind::Only, pats),
        ModelChoice::Never(pats) => (ModelChoiceKind::Never, pats),
    };
    RuleModel {
        kind,
        patterns: pats.iter().map(|p| Text::new(p.as_str())).collect(),
    }
}

fn reserve_out(
    res: &Reservation,
    name_of: impl Fn(AccountId) -> Option<AccountName>,
) -> RuleReservation {
    let name = name_of(res.account);
    RuleReservation {
        account: named(res.account, name.as_ref()),
        models: res.models.iter().map(|p| Text::new(p.as_str())).collect(),
        others: others_out(res.others),
        permanent: res.permanent,
    }
}

fn others_out(others: DomainOthers) -> ReserveOthers {
    match others {
        DomainOthers::Never => ReserveOthers::Never,
        DomainOthers::Overflow => ReserveOthers::Overflow,
    }
}

fn on_unavailable_out(policy: DomainUnavailable) -> OnUnavailable {
    match policy {
        DomainUnavailable::Fail => OnUnavailable::Fail,
        DomainUnavailable::Pool => OnUnavailable::Pool,
        DomainUnavailable::Wait => OnUnavailable::Wait,
    }
}

fn ends_out(ends: DomainEnd) -> RuleEnd {
    match ends {
        DomainEnd::Cleared => RuleEnd::Cleared,
        DomainEnd::SessionEnd => RuleEnd::SessionEnd,
        DomainEnd::At(at) => RuleEnd::At { at: timestamp(at) },
    }
}

// ------------------------------------------------------------ request parsing

/// Parses a `POST /v1/rules` body into a [`CoreNewRule`].
pub(crate) fn new_rule(new: NewRule) -> Result<CoreNewRule, Refused> {
    let scope = match new.scope {
        RuleScopeSpec::Session { session } => DomainScope::Session(session_id(&session)?),
        RuleScopeSpec::Launch { launch } => DomainScope::Launch(LaunchId::from(launch)),
        _ => return Err(unsupported("this server does not know that rule scope")),
    };
    Ok(CoreNewRule {
        scope,
        when: when_in(new.when)?,
        accounts: new.accounts.map(accounts_in).transpose()?,
        model: new.model.map(model_in).transpose()?,
        reserve: new.reserve.map(reserve_in).transpose()?,
        on_unavailable: new.on_unavailable.map(on_unavailable_in).transpose()?,
        ends: ends_in(new.ends)?,
    })
}

/// Parses an optional `LaunchRule` attached to `POST /v1/launches`.
pub(crate) fn launch_rule(rule: LaunchRule) -> Result<LaunchRuleSpec, Refused> {
    Ok(LaunchRuleSpec {
        when: when_in(rule.when)?,
        accounts: rule.accounts.map(accounts_in).transpose()?,
        model: rule.model.map(model_in).transpose()?,
        reserve: rule.reserve.map(reserve_in).transpose()?,
        on_unavailable: rule.on_unavailable.map(on_unavailable_in).transpose()?,
        ends: ends_in(rule.ends)?,
    })
}

pub(crate) fn rule_id(raw: &str) -> Result<RuleId, Refused> {
    RuleId::try_from(raw)
        .map_err(|error| Refused::new(ErrorCode::InvalidRule, Some(Text::new(&error.to_string()))))
}

pub(crate) fn session_id(raw: &str) -> Result<SessionId, Refused> {
    SessionId::try_from(raw)
        .map_err(|error| Refused::new(ErrorCode::InvalidRule, Some(Text::new(&error.to_string()))))
}

pub(crate) fn profile_name(raw: &str) -> Result<ProfileName, Refused> {
    ProfileName::new(raw)
        .map_err(|error| Refused::new(ErrorCode::InvalidRule, Some(Text::new(&error.to_string()))))
}

pub(crate) fn patterns(raw: Vec<String>) -> Result<Vec<ModelPattern>, Refused> {
    raw.iter()
        .map(|p| {
            ModelPattern::new(p).map_err(|error| {
                Refused::new(ErrorCode::InvalidRule, Some(Text::new(&error.to_string())))
            })
        })
        .collect()
}

pub(crate) fn provider_in(provider: Provider) -> Result<DomainProvider, Refused> {
    match provider {
        Provider::Anthropic => Ok(DomainProvider::Anthropic),
        Provider::Codex => Ok(DomainProvider::Codex),
        Provider::Unknown | _ => Err(unsupported("this server does not serve that provider")),
    }
}

pub(crate) fn when_in(when: RuleWhenSpec) -> Result<When, Refused> {
    Ok(When {
        provider: when.provider.map(provider_in).transpose()?,
        models: patterns(when.models)?,
    })
}

fn accounts_in(spec: RuleAccountsSpec) -> Result<AccountChoice, Refused> {
    let ids: Vec<AccountId> = spec.accounts.into_iter().map(AccountId::from).collect();
    match spec.kind {
        AccountChoiceKind::Prefer => Ok(AccountChoice::Prefer(ids)),
        AccountChoiceKind::Only => Ok(AccountChoice::Only(ids)),
        AccountChoiceKind::Unknown | _ => {
            Err(unsupported("this server does not know that account choice"))
        }
    }
}

pub(crate) fn model_in(spec: RuleModelSpec) -> Result<ModelChoice, Refused> {
    let pats = patterns(spec.patterns)?;
    match spec.kind {
        ModelChoiceKind::Only => Ok(ModelChoice::Only(pats)),
        ModelChoiceKind::Never => Ok(ModelChoice::Never(pats)),
        ModelChoiceKind::Unknown | _ => {
            Err(unsupported("this server does not know that model choice"))
        }
    }
}

fn reserve_in(spec: RuleReservationSpec) -> Result<Reservation, Refused> {
    Ok(Reservation {
        account: AccountId::from(spec.account),
        models: patterns(spec.models)?,
        others: others_in(spec.others)?,
        permanent: spec.permanent,
    })
}

pub(crate) fn others_in(others: ReserveOthers) -> Result<DomainOthers, Refused> {
    match others {
        ReserveOthers::Never => Ok(DomainOthers::Never),
        ReserveOthers::Overflow => Ok(DomainOthers::Overflow),
        ReserveOthers::Unknown | _ => Err(unsupported(
            "this server does not know that reservation mode",
        )),
    }
}

pub(crate) fn on_unavailable_in(policy: OnUnavailable) -> Result<DomainUnavailable, Refused> {
    match policy {
        OnUnavailable::Fail => Ok(DomainUnavailable::Fail),
        OnUnavailable::Pool => Ok(DomainUnavailable::Pool),
        OnUnavailable::Wait => Ok(DomainUnavailable::Wait),
        OnUnavailable::Unknown | _ => Err(unsupported(
            "this server does not know that unavailability policy",
        )),
    }
}

fn ends_in(ends: RuleEndSpec) -> Result<LaunchRuleEnd, Refused> {
    match ends {
        RuleEndSpec::Cleared => Ok(LaunchRuleEnd::Cleared),
        RuleEndSpec::SessionEnd => Ok(LaunchRuleEnd::SessionEnd),
        RuleEndSpec::For { seconds } => {
            if seconds == 0 {
                return Err(Refused::new(
                    ErrorCode::InvalidRule,
                    Some(Text::new("rule duration must be greater than zero")),
                ));
            }
            Ok(LaunchRuleEnd::For(Duration::from_secs(seconds)))
        }
        RuleEndSpec::At { at } => Ok(LaunchRuleEnd::At(Time::from_millis(at.unix_millis()))),
        _ => Err(unsupported("this server does not know that rule ending")),
    }
}
