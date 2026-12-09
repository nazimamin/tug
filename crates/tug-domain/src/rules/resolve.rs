//! Rule settlement (`Constraints`): evaluates active rules once per request
//! before the chooser walks accounts.

use crate::id::{AccountId, ModelId, RuleId};
use crate::model::{Bucket, Model, Provider};
use crate::pool::Pool;
use crate::request::{Request, Role};
use crate::rules::{
    AccountChoice, ModelChoice, ModelPattern, OnUnavailable, ReserveOthers, Rule, RuleEnd,
    RuleHolder, RuleScope,
};
use crate::settings::AdvisorEligibility;
use crate::time::Time;

/// Result of settling all active rules for one request before account walking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Constraints {
    /// Refused by a `model.never` rule (main, subagent, or advisor).
    ModelBlocked {
        model: ModelId,
        pattern: ModelPattern,
        rule: RuleId,
    },
    /// Refused by a `model.only` hold on a main-task request.
    ModelHeld {
        model: ModelId,
        allowed: Vec<ModelPattern>,
        rule: RuleId,
    },
    /// Model allowed. Proceed to account selection under these constraints.
    Active(ActiveConstraints),
}

/// Account-level constraints settled from active rules for one request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ActiveConstraints {
    /// Whether any rule was in force for this request.
    pub(crate) has_rules: bool,
    /// IDs of rules that matched and governed this request (for decision trail).
    pub(crate) rule_ids: Vec<RuleId>,
    /// The `Only` restriction that terminated scope reading, if any.
    pub(crate) only: Option<OnlyConstraint>,
    /// Ordered preferred accounts (from `Prefer` and the holder's own
    /// reservations), each paired with its rule's `created_at` and whether the
    /// rule is a pin/reservation (`true` for session/launch/profile, `false`
    /// for standing rules) for pre-cordon checks.
    pub(crate) preferred: Vec<(AccountId, Time, bool)>,
    /// Unavailable policy from the most specific `Prefer` or own reservation
    /// when no `Only` stopped the reading.
    pub(crate) prefer_on_unavailable: Option<(OnUnavailable, RuleId)>,
    /// Weekly bucket override from the first matching standing rule setting one.
    pub(crate) bucket_override: Option<Bucket>,
    /// Accounts removed by another holder's exclusive reservation.
    pub(crate) exclusively_reserved: Vec<ReservedBlock>,
    /// Accounts marked as last resort by another holder's overflow reservation.
    pub(crate) overflow_reserved: Vec<AccountId>,
    /// Soonest `ends_at > now` among rules that excluded an account for this
    /// request, so a waiting request wakes when that rule ends.
    pub(crate) earliest_rule_end: Option<Time>,
}

/// An `Only` account list that stopped scope reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OnlyConstraint {
    /// Allowed accounts (including any higher-scope `Prefer` accounts).
    pub(crate) accounts: Vec<AccountId>,
    /// The rule that imposed this `Only`.
    pub(crate) rule: RuleId,
    /// When the rule was created (for pre-cordon pin eligibility).
    pub(crate) created_at: Time,
    /// True for session, launch, or profile hard pins. False for standing
    /// routes.
    pub(crate) is_hard_pin: bool,
    /// Unavailable policy: `Some(Fail | Wait)` for hard pins, or `None` for
    /// standing rules unless explicitly set.
    pub(crate) on_unavailable: Option<OnUnavailable>,
}

/// An account excluded by another holder's exclusive reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReservedBlock {
    pub(crate) account: AccountId,
    pub(crate) rule: RuleId,
    pub(crate) holder: RuleHolder,
    pub(crate) until: Option<Time>,
}

impl ActiveConstraints {
    /// Empty constraints when the pool holds no rules at all (zero allocation).
    #[must_use]
    pub(crate) fn empty() -> ActiveConstraints {
        ActiveConstraints::default()
    }

    /// Whether `account` is allowed by any `Only` constraint (or no `Only` is
    /// in force). Higher-scope `Prefer` accounts stay allowed even when a less
    /// specific `Only` leaves them out.
    #[must_use]
    pub(crate) fn allows_account(&self, account: AccountId) -> bool {
        match &self.only {
            Some(only) => {
                only.accounts.contains(&account)
                    || self.preferred.iter().any(|(pref, _, _)| *pref == account)
            }
            None => true,
        }
    }

    /// Whether `account` is excluded by another holder's exclusive reservation.
    #[must_use]
    pub(crate) fn exclusive_block(&self, account: AccountId) -> Option<&ReservedBlock> {
        self.exclusively_reserved
            .iter()
            .find(|b| b.account == account)
    }

    /// Whether `account` is marked last-resort by an overflow reservation.
    #[must_use]
    pub(crate) fn is_last_resort(&self, account: AccountId) -> bool {
        self.overflow_reserved.contains(&account)
    }

    /// Position of `account` in `preferred` (smaller ranks earlier).
    #[must_use]
    pub(crate) fn prefer_rank(&self, account: AccountId) -> Option<usize> {
        self.preferred.iter().position(|(id, _, _)| *id == account)
    }

    /// Whether this request is governed by a hard pin (`Session`/`Launch`/`Profile` `Only`).
    #[must_use]
    pub(crate) fn is_hard_pinned(&self) -> bool {
        self.only.as_ref().is_some_and(|only| only.is_hard_pin)
    }

    /// Whether `account` itself is explicitly named in a hard pin (`Only`),
    /// as distinct from a higher-scope soft `Prefer`.
    #[must_use]
    pub(crate) fn is_hard_pinned_account(&self, account: AccountId) -> bool {
        self.only
            .as_ref()
            .is_some_and(|only| only.is_hard_pin && only.accounts.contains(&account))
    }

    /// Whether `account` was pinned by a session/launch/profile rule created
    /// strictly before `cordoned_at`. Standing rules never bypass a cordon for
    /// new conversations.
    #[must_use]
    pub(crate) fn pre_cordon_pin(&self, account: AccountId, cordoned_at: Time) -> bool {
        if let Some(only) = &self.only
            && only.is_hard_pin
            && only.accounts.contains(&account)
            && only.created_at < cordoned_at
        {
            return true;
        }
        self.preferred
            .iter()
            .any(|(id, created, is_pin)| *is_pin && *id == account && *created < cordoned_at)
    }

    /// Returns whether `account` passes settled rule filters (allowed by any
    /// `Only` constraint and not exclusively reserved by another holder).
    #[must_use]
    pub(crate) fn survives_rule_filters(&self, account: AccountId) -> bool {
        self.allows_account(account) && self.exclusive_block(account).is_none()
    }

    /// Whether the governing rule asked to wait (`on_unavailable = wait`) when
    /// its accounts are unavailable.
    #[must_use]
    pub(crate) fn wants_wait(&self) -> bool {
        if let Some(only) = &self.only {
            return only.on_unavailable == Some(OnUnavailable::Wait);
        }
        self.prefer_on_unavailable
            .as_ref()
            .is_some_and(|(policy, _)| *policy == OnUnavailable::Wait)
    }
}

/// Settles all active rules in `pool` for `request` at `now`.
///
/// Fast path: returns `Constraints::Active(empty)` with zero allocations when
/// `pool.rules.is_empty()`.
#[must_use]
pub(crate) fn resolve(pool: &Pool, request: &Request, now: Time) -> Constraints {
    if pool.rules.is_empty() {
        return Constraints::Active(ActiveConstraints::empty());
    }
    let ordered = collect_scoped_rules(pool, request, now);
    if let Some(refusal) = check_model_rules(&ordered, request) {
        return refusal;
    }
    let mut active = settle_accounts(&ordered, pool, request, now);
    apply_other_reservations(pool, request, now, &mut active);
    Constraints::Active(active)
}

/// Collects all active rules whose scope applies to `request`, ordered from
/// most specific to least specific
/// 1. Session rules (model-specific before wildcard, newer before older)
/// 2. Launch rule
/// 3. Profile rule
/// 4. Standing rules in config file order
fn collect_scoped_rules<'a>(pool: &'a Pool, request: &Request, now: Time) -> Vec<&'a Rule> {
    let mut out = Vec::new();
    if let Some(session) = request.session() {
        let mut session_rules: Vec<&Rule> = pool
            .rules
            .session(session)
            .iter()
            .filter(|r| !r.is_expired(now))
            .collect();
        // Model-specific beats all-model; newer (created_at, order) beats older.
        session_rules.sort_by(|a, b| {
            b.when
                .is_model_specific()
                .cmp(&a.when.is_model_specific())
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.order.cmp(&a.order))
        });
        out.extend(session_rules);
    }
    if let Some(launch) = request.launch
        && let Some(rule) = pool.rules.launch(launch).filter(|r| !r.is_expired(now))
    {
        out.push(rule);
    }
    if let Some(profile) = &request.profile
        && let Some(rule) = pool.rules.profile(profile).filter(|r| !r.is_expired(now))
    {
        out.push(rule);
    }
    for rule in pool.rules.standing() {
        if !rule.is_expired(now) {
            out.push(rule);
        }
    }
    out
}

/// Checks additive `model.never` rules across all matching scopes (covering
/// both request model and advisor model), then checks the most specific
/// `model.only` rule for [`Role::Main`] requests.
fn check_model_rules(ordered: &[&Rule], request: &Request) -> Option<Constraints> {
    let model = request.model.as_ref();
    let advisor = request.advisor.as_ref();
    for rule in ordered {
        let Some(ModelChoice::Never(patterns)) = &rule.model else {
            continue;
        };
        if !rule.when.matches_either(request.provider, model, advisor) {
            continue;
        }
        if let Some(hit) = first_matching_model(patterns, [model, advisor]) {
            return Some(Constraints::ModelBlocked {
                model: hit.0,
                pattern: hit.1,
                rule: rule.id.clone(),
            });
        }
    }
    if request.role != Role::Main {
        return None;
    }
    let req_model = model?;
    for rule in ordered {
        let Some(ModelChoice::Only(patterns)) = &rule.model else {
            continue;
        };
        if !rule.when.matches(request.provider, Some(req_model)) {
            continue;
        }
        let allowed = patterns.iter().any(|p| p.matches(req_model.id().as_str()));
        if !allowed {
            return Some(Constraints::ModelHeld {
                model: req_model.id().clone(),
                allowed: patterns.clone(),
                rule: rule.id.clone(),
            });
        }
        // Most specific `model.only` matched and allowed the model.
        return None;
    }
    None
}

fn first_matching_model(
    patterns: &[ModelPattern],
    candidates: [Option<&Model>; 2],
) -> Option<(ModelId, ModelPattern)> {
    for candidate in candidates.into_iter().flatten() {
        if let Some(pat) = patterns.iter().find(|p| p.matches(candidate.id().as_str())) {
            return Some((candidate.id().clone(), pat.clone()));
        }
    }
    None
}

/// Settles `accounts` (`Prefer` and `Only`), the holder's own reservation
/// preference, `bucket_override`, and `on_unavailable` in scope order.
fn settle_accounts(
    ordered: &[&Rule],
    pool: &Pool,
    request: &Request,
    now: Time,
) -> ActiveConstraints {
    let mut active = ActiveConstraints::default();
    let model = request.model.as_ref();
    let advisor = request.advisor.as_ref();
    let strict_advisor = pool.settings.advisor() == AdvisorEligibility::Strict;
    let mut stopped = false;

    for rule in ordered {
        if !rule.when.matches(request.provider, model) {
            continue;
        }
        if active.bucket_override.is_none() && rule.bucket.is_some() {
            active.bucket_override = rule.bucket;
            note_rule(&mut active, &rule.id);
        }
        if stopped {
            continue;
        }
        if let Some(choice) = &rule.accounts {
            note_rule(&mut active, &rule.id);
            match choice {
                AccountChoice::Only(list) => {
                    apply_only(&mut active, rule, list);
                    stopped = true;
                }
                AccountChoice::Prefer(list) => {
                    apply_prefer(&mut active, rule, list);
                }
            }
        }
        if let Some(res) = &rule.reserve
            && pool.rules.is_reservation_active(rule, now)
            && reservation_covers(rule, model, advisor, strict_advisor)
        {
            // When the same rule also imposes `accounts = Only(list)`, the
            // reservation cannot escape that `Only` list.
            let allowed_here = !stopped
                || active
                    .only
                    .as_ref()
                    .is_some_and(|only| only.accounts.contains(&res.account));
            if allowed_here {
                note_rule(&mut active, &rule.id);
                // Holder's own reservation acts as `Prefer([res.account])` at
                // this scope after any explicit choice.
                push_preferred(&mut active.preferred, res.account, rule.created_at, true);
                if !stopped && active.prefer_on_unavailable.is_none() {
                    let policy = rule.on_unavailable.unwrap_or(OnUnavailable::Pool);
                    active.prefer_on_unavailable = Some((policy, rule.id.clone()));
                }
            }
        }
    }
    active
}

fn apply_only(active: &mut ActiveConstraints, rule: &Rule, list: &[AccountId]) {
    let is_hard_pin = !matches!(rule.scope, RuleScope::Standing(_));
    let on_unavailable = if is_hard_pin {
        Some(rule.on_unavailable.unwrap_or(OnUnavailable::Fail))
    } else {
        rule.on_unavailable
    };
    active.only = Some(OnlyConstraint {
        accounts: list.to_vec(),
        rule: rule.id.clone(),
        created_at: rule.created_at,
        is_hard_pin,
        on_unavailable,
    });
}

fn apply_prefer(active: &mut ActiveConstraints, rule: &Rule, list: &[AccountId]) {
    let is_pin = !matches!(rule.scope, RuleScope::Standing(_));
    for &id in list {
        push_preferred(&mut active.preferred, id, rule.created_at, is_pin);
    }
    if active.prefer_on_unavailable.is_none() && is_pin {
        let policy = rule.on_unavailable.unwrap_or(OnUnavailable::Pool);
        active.prefer_on_unavailable = Some((policy, rule.id.clone()));
    }
}

fn push_preferred(
    list: &mut Vec<(AccountId, Time, bool)>,
    account: AccountId,
    created_at: Time,
    is_pin: bool,
) {
    if let Some(existing) = list.iter_mut().find(|(id, _, _)| *id == account) {
        if is_pin && !existing.2 {
            existing.1 = created_at;
            existing.2 = true;
        }
    } else {
        list.push((account, created_at, is_pin));
    }
}

fn note_rule(active: &mut ActiveConstraints, id: &RuleId) {
    active.has_rules = true;
    if !active.rule_ids.contains(id) {
        active.rule_ids.push(id.clone());
    }
}

/// Removes accounts exclusively reserved by another holder and marks
/// overflow-reserved accounts as last resort.
///
/// Iterates oldest-first so a newly seen model matching two reservations
/// belongs to the older one. Tracks model and advisor ownership separately so
/// another holder's advisor reservation is still honored when this request's
/// holder reserves the main model on the same account.
fn apply_other_reservations(
    pool: &Pool,
    request: &Request,
    now: Time,
    active: &mut ActiveConstraints,
) {
    let strict_advisor = pool.settings.advisor() == AdvisorEligibility::Strict;
    let model = request.model.as_ref();
    let advisor = request.advisor.as_ref();
    let mut claimed_model: Vec<AccountId> = Vec::new();
    let mut claimed_advisor: Vec<AccountId> = Vec::new();

    for id in &pool.rules.reservations {
        let Some(rule) = pool.rules.get(id) else {
            continue;
        };
        if !pool.rules.is_reservation_active(rule, now) {
            continue;
        }
        let Some(res) = &rule.reserve else {
            continue;
        };
        if pool
            .account(res.account)
            .is_none_or(|a| a.provider != request.provider)
        {
            continue;
        }
        let covers_main =
            reservation_matches_one(rule, model) && !claimed_model.contains(&res.account);
        let covers_adv = strict_advisor
            && advisor.is_some()
            && reservation_matches_one(rule, advisor)
            && !claimed_advisor.contains(&res.account);
        if !covers_main && !covers_adv {
            continue;
        }
        if covers_main {
            claimed_model.push(res.account);
        }
        if covers_adv {
            claimed_advisor.push(res.account);
        }
        if matches_request_holder(rule, request) {
            continue;
        }
        record_other_reservation(rule, res.account, res.others, now, active);
    }
}

fn record_other_reservation(
    rule: &Rule,
    account: AccountId,
    others: ReserveOthers,
    now: Time,
    active: &mut ActiveConstraints,
) {
    let Some(holder) = rule.holder() else {
        return;
    };
    let until = match rule.ends {
        RuleEnd::At(t) if t > now => Some(t),
        RuleEnd::At(_) | RuleEnd::Cleared | RuleEnd::SessionEnd => None,
    };
    note_rule(active, &rule.id);
    match others {
        ReserveOthers::Never => {
            if let Some(t) = until {
                active.earliest_rule_end =
                    Some(active.earliest_rule_end.map_or(t, |prev| prev.min(t)));
            }
            if !active
                .exclusively_reserved
                .iter()
                .any(|b| b.account == account)
            {
                active.exclusively_reserved.push(ReservedBlock {
                    account,
                    rule: rule.id.clone(),
                    holder,
                    until,
                });
            }
        }
        ReserveOthers::Overflow => {
            if !active.overflow_reserved.contains(&account) {
                active.overflow_reserved.push(account);
            }
        }
    }
}

fn reservation_matches_one(rule: &Rule, model: Option<&Model>) -> bool {
    let patterns = rule.reservation_models();
    if patterns.is_empty() || patterns.iter().any(ModelPattern::matches_all) {
        return true;
    }
    model.is_some_and(|m| patterns.iter().any(|p| p.matches(m.id().as_str())))
}

fn matches_request_holder(rule: &Rule, request: &Request) -> bool {
    match &rule.scope {
        RuleScope::Session(id) => request.session() == Some(id),
        RuleScope::Launch(id) => request.launch == Some(*id),
        RuleScope::Profile(name) => request.profile.as_ref() == Some(name),
        RuleScope::Standing(_) => false,
    }
}

/// Returns whether `rule`'s reservation covers `model` (and `advisor` when
/// `strict_advisor` is true).
pub(crate) fn reservation_covers(
    rule: &Rule,
    model: Option<&Model>,
    advisor: Option<&Model>,
    strict_advisor: bool,
) -> bool {
    let patterns = rule.reservation_models();
    if patterns.is_empty() || patterns.iter().any(ModelPattern::matches_all) {
        return true;
    }
    let matches_model =
        |m: Option<&Model>| m.is_some_and(|m| patterns.iter().any(|p| p.matches(m.id().as_str())));
    matches_model(model) || (strict_advisor && matches_model(advisor))
}

/// Checks whether standing rules allow `account` for `model` (used for
/// standalone `why_not` / `reason` and advisor-route checks).
pub(crate) fn standing_route_allows(
    pool: &Pool,
    account: AccountId,
    provider: Provider,
    model: Option<&Model>,
    now: Time,
) -> bool {
    for rule in pool.rules.standing() {
        if rule.is_expired(now) || !rule.when.matches(provider, model) {
            continue;
        }
        if let Some(AccountChoice::Only(accounts)) = &rule.accounts {
            return accounts.contains(&account);
        }
    }
    true
}

/// Returns the weekly bucket override from the first matching standing rule, if
/// any.
pub(crate) fn standing_bucket_override(
    pool: &Pool,
    provider: Provider,
    model: Option<&Model>,
    now: Time,
) -> Option<Bucket> {
    for rule in pool.rules.standing() {
        if rule.is_expired(now) || !rule.when.matches(provider, model) {
            continue;
        }
        if let Some(bucket) = rule.bucket {
            return Some(bucket);
        }
    }
    None
}
