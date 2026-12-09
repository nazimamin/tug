//! Views of active rules, reservations, and standing-rule diagnostics for the
//! control API and status screens.

use tug_domain::{
    AccountChoice, AccountId, AccountName, ActiveReservation, Bucket, Family, Model, ModelChoice,
    ModelPattern, Provider, Request, Rule, RuleColor, RuleId, RuleName, RuleScope, Time,
    active_reservations, next_for, why_not,
};

use crate::core::{Core, State};
use crate::event::EventId;

/// One account's eligibility for a route preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteAccountPreview {
    /// The account ID.
    pub id: AccountId,
    /// The account name.
    pub name: AccountName,
    /// Whether this account can currently serve a sample request on this route.
    pub eligible: bool,
}

/// Derived display view of a standing route (or auto-detected `fable`/`sonnet`
/// family route) for TUI route markers and the switch/pin picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePreview {
    /// Standing rule name or auto-detected family name (`fable` / `sonnet`).
    pub name: RuleName,
    /// Provider this route governs.
    pub provider: Provider,
    /// Model patterns matched by this route.
    pub patterns: Vec<ModelPattern>,
    /// Optional weekly quota bucket override.
    pub bucket: Option<Bucket>,
    /// Optional TUI color tag.
    pub color: Option<RuleColor>,
    /// `true` for auto-detected `fable`/`sonnet` families not yet materialized
    /// as a standing `[[rules]]` entry in `config.toml`.
    pub auto_created: bool,
    /// Standing soft-pin (`accounts.prefer[0]`), when present.
    pub pinned: Option<(AccountId, AccountName)>,
    /// Candidate accounts permitted by this route and their live eligibility.
    pub accounts: Vec<RouteAccountPreview>,
    /// Account that would serve a sample request right now, if any.
    pub target: Option<(AccountId, AccountName)>,
    /// Whether every pattern of this route is shadowed by an active blocklist.
    pub shadowed: bool,
}

/// One active rule together with resolved names for every account it mentions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleView {
    /// The domain rule.
    pub rule: Rule,
    /// Names of every account referenced by this rule, as held at read time.
    pub names: Vec<(AccountId, AccountName)>,
    /// For standing rules: whether this rule's patterns are shadowed by an
    /// active `model.never` blocklist.
    pub shadowed: bool,
    /// For standing rules: the account that would currently serve a sample
    /// matching model.
    pub target: Option<(AccountId, AccountName)>,
}

/// One active reservation together with the reserved account's current name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationView {
    /// The domain reservation snapshot.
    pub reservation: ActiveReservation,
    /// Current name of `reservation.account`, if still in the pool.
    pub account_name: Option<AccountName>,
    /// When the rule holding this reservation was created.
    pub created_at: Time,
}

impl Core {
    /// Every active rule across sessions, launches, profiles, and standing
    /// rules, plus the ID of the last event the view reflects.
    #[must_use]
    pub fn rules(&self) -> (Vec<RuleView>, EventId) {
        self.read(build_rules_view)
    }

    /// One rule by ID, or `None` when not active.
    #[must_use]
    pub fn rule(&self, id: &RuleId) -> (Option<RuleView>, EventId) {
        self.read(|state, now| {
            let blocked = blocked_patterns(state);
            state
                .pool
                .rules()
                .get(id)
                .map(|rule| build_rule_view(state, rule, &blocked, now))
        })
    }

    /// Every active reservation across the pool, oldest first.
    #[must_use]
    pub fn reservations(&self) -> (Vec<ReservationView>, EventId) {
        self.read(|state, now| {
            active_reservations(&state.pool, now)
                .into_iter()
                .map(|reservation| {
                    let account_name = state
                        .pool
                        .account(reservation.account)
                        .map(|a| a.name().clone());
                    let created_at = state
                        .pool
                        .rules()
                        .get(&reservation.rule)
                        .map_or(reservation.last_seen_at, |r| r.created_at);
                    ReservationView {
                        reservation,
                        account_name,
                        created_at,
                    }
                })
                .collect()
        })
    }

    /// Derived route previews for every standing route plus auto-detected
    /// `fable` and `sonnet` families, with live target accounts and per-account
    /// eligibility.
    #[must_use]
    pub fn route_previews(&self) -> (Vec<RoutePreview>, EventId) {
        self.read(build_route_previews)
    }
}

fn build_rules_view(state: &State, now: Time) -> Vec<RuleView> {
    let blocked = blocked_patterns(state);
    state
        .pool
        .rules()
        .all()
        .filter(|rule| !rule.is_expired(now))
        .map(|rule| build_rule_view(state, rule, &blocked, now))
        .collect()
}

fn build_rule_view(state: &State, rule: &Rule, blocked: &[ModelPattern], now: Time) -> RuleView {
    let names = mentioned_names(state, rule);
    let is_standing = matches!(rule.scope, RuleScope::Standing(_));
    let shadowed = is_standing
        && !matches!(rule.model, Some(ModelChoice::Never(_)))
        && !rule.when.models.is_empty()
        && rule
            .when
            .models
            .iter()
            .all(|pat| blocked.iter().any(|b| pat.overlaps_display(b)));
    let target = if is_standing && !shadowed {
        standing_target(state, rule, now)
    } else {
        None
    };
    RuleView {
        rule: rule.clone(),
        names,
        shadowed,
        target,
    }
}

fn blocked_patterns(state: &State) -> Vec<ModelPattern> {
    state
        .pool
        .rules()
        .standing()
        .iter()
        .filter_map(|r| match &r.model {
            Some(ModelChoice::Never(pats)) => Some(pats.iter().cloned()),
            Some(ModelChoice::Only(_)) | None => None,
        })
        .flatten()
        .collect()
}

fn mentioned_names(state: &State, rule: &Rule) -> Vec<(AccountId, AccountName)> {
    let mut ids = Vec::new();
    if let Some(choice) = &rule.accounts {
        let list = match choice {
            AccountChoice::Prefer(list) | AccountChoice::Only(list) => list,
        };
        ids.extend(list.iter().copied());
    }
    if let Some(res) = &rule.reserve
        && !ids.contains(&res.account)
    {
        ids.push(res.account);
    }
    let mut names = Vec::new();
    for id in ids {
        if let Some(account) = state.pool.account(id)
            && !names.iter().any(|(existing, _)| *existing == id)
        {
            names.push((id, account.name().clone()));
        }
    }
    names
}

fn standing_target(state: &State, rule: &Rule, now: Time) -> Option<(AccountId, AccountName)> {
    let provider = rule.when.provider.unwrap_or(Provider::Anthropic);
    let sample = sample_for_rule(provider, rule);
    route_target(state, provider, sample, now)
}

fn route_target(
    state: &State,
    provider: Provider,
    sample: Option<Model>,
    now: Time,
) -> Option<(AccountId, AccountName)> {
    let mut request = Request::new(provider);
    request.model = sample;
    request.completion = true;
    let id = next_for(&state.pool, &request, now)?;
    let name = state.pool.account(id)?.name().clone();
    Some((id, name))
}

fn sample_for_rule(provider: Provider, rule: &Rule) -> Option<Model> {
    tug_providers::known_models()
        .into_iter()
        .find(|m| rule.when.matches(provider, Some(m)))
}

fn build_route_previews(state: &State, now: Time) -> Vec<RoutePreview> {
    let blocked = blocked_patterns(state);
    let mut out = Vec::new();
    for rule in state.pool.rules().standing() {
        let RuleScope::Standing(name) = &rule.scope else {
            continue;
        };
        // Pure blocklist rules (`model.never` with no account/bucket routing)
        // are edited in the blocked-models list rather than the route picker.
        if matches!(rule.model, Some(ModelChoice::Never(_)))
            && rule.accounts.is_none()
            && rule.bucket.is_none()
        {
            continue;
        }
        out.push(standing_route_preview(state, name, rule, &blocked, now));
    }
    append_auto_family_routes(state, &blocked, now, &mut out);
    out
}

fn standing_route_preview(
    state: &State,
    name: &RuleName,
    rule: &Rule,
    blocked: &[ModelPattern],
    now: Time,
) -> RoutePreview {
    let provider = rule.when.provider.unwrap_or(Provider::Anthropic);
    let sample = sample_for_rule(provider, rule);
    let shadowed = !rule.when.models.is_empty()
        && rule
            .when
            .models
            .iter()
            .all(|pat| blocked.iter().any(|b| pat.overlaps_display(b)));
    let pinned = match &rule.accounts {
        Some(AccountChoice::Prefer(list)) => list.first().and_then(|id| {
            let found = state.pool.account(*id)?;
            Some((*id, found.name().clone()))
        }),
        Some(AccountChoice::Only(_)) | None => None,
    };
    let only_ids = match &rule.accounts {
        Some(AccountChoice::Only(list)) => Some(list.as_slice()),
        Some(AccountChoice::Prefer(_)) | None => None,
    };
    let accounts = route_accounts_preview(state, provider, only_ids, sample.as_ref(), now);
    let target = if shadowed {
        None
    } else {
        route_target(state, provider, sample, now)
    };
    RoutePreview {
        name: name.clone(),
        provider,
        patterns: rule.when.models.clone(),
        bucket: rule.bucket,
        color: rule.color,
        auto_created: false,
        pinned,
        accounts,
        target,
        shadowed,
    }
}

fn append_auto_family_routes(
    state: &State,
    blocked: &[ModelPattern],
    now: Time,
    out: &mut Vec<RoutePreview>,
) {
    let anthropic_accounts: Vec<_> = state
        .pool
        .accounts()
        .iter()
        .filter(|a| a.provider() == Provider::Anthropic)
        .collect();
    let has_fable = anthropic_accounts
        .iter()
        .any(|a| a.quota().fable().reading().is_some());
    // Sonnet shares the weekly window; once it tracks its own window, this
    // auto-route activates beside fable.
    let has_sonnet = false;
    let samples = tug_providers::family_sample_models();
    for (present, family, label, glob) in [
        (has_fable, Family::Fable, "fable", "*fable*"),
        (has_sonnet, Family::Sonnet, "sonnet", "*sonnet*"),
    ] {
        if !present {
            continue;
        }
        let Some(sample) = samples.iter().find(|m| m.family() == family).cloned() else {
            continue;
        };
        let already_covered = state.pool.rules().standing().iter().any(|r| {
            !matches!(r.model, Some(ModelChoice::Never(_)))
                && !r.when.models.is_empty()
                && r.when.matches(Provider::Anthropic, Some(&sample))
        });
        if already_covered {
            continue;
        }
        let (Ok(name), Ok(pattern)) = (RuleName::new(label), ModelPattern::new(glob)) else {
            continue;
        };
        let shadowed = blocked.iter().any(|b| pattern.overlaps_display(b));
        let accounts = route_accounts_preview(state, Provider::Anthropic, None, Some(&sample), now);
        let target = if shadowed {
            None
        } else {
            route_target(state, Provider::Anthropic, Some(sample), now)
        };
        out.push(RoutePreview {
            name,
            provider: Provider::Anthropic,
            patterns: vec![pattern],
            bucket: None,
            color: None,
            auto_created: true,
            pinned: None,
            accounts,
            target,
            shadowed,
        });
    }
}

fn route_accounts_preview(
    state: &State,
    provider: Provider,
    only_ids: Option<&[AccountId]>,
    sample: Option<&Model>,
    now: Time,
) -> Vec<RouteAccountPreview> {
    state
        .pool
        .accounts()
        .iter()
        .filter(|a| a.provider() == provider)
        .filter(|a| only_ids.is_none_or(|list| list.contains(&a.id())))
        .map(|a| RouteAccountPreview {
            id: a.id(),
            name: a.name().clone(),
            eligible: why_not(&state.pool, a, sample, None, now).is_none(),
        })
        .collect()
}
