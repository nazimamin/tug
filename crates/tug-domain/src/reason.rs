//! Why an account cannot serve a request: the first reason from a fixed list.

use crate::account::{Account, Health};
use crate::cap::{CapExceeded, cap_exceeded, family_cap_exceeded};
use crate::model::{Bucket, Model};
use crate::pool::Pool;
use crate::quota::{Verdict, credits_held, family_spent_for, model_denied, over_for};
use crate::rules::ActiveConstraints;
use crate::rules::resolve::{standing_bucket_override, standing_route_allows};
use crate::time::Time;

/// Why an account cannot serve a request.
///
/// Variants are ordered in the exact precedence tested by [`why_not`](crate::why_not).
/// Status output and pool error replies rely on this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The operator disabled the account.
    Disabled,
    /// The account reached its monthly `max_spend` cap and is not provably on
    /// included quota.
    SpendCapped,
    /// A reading is at or over the operator's hard `max_usage` cap.
    Capped,
    /// The provider denied the organization's sign-ins, and the cooldown has
    /// not ended.
    Entitlement,
    /// The account's ChatGPT plan refused this model with a Codex 400, and the
    /// cooldown has not ended.
    ModelUnsupported,
    /// The plan wants usage credits for the model's or the advisor's family.
    CreditsRequired,
    /// The account's per-account routing proxy could not be reached, and the
    /// 30-second cooldown has not ended.
    Routing,
    /// The provider rejected the account's API key (401), and the escalating
    /// cooldown has not ended.
    Credential,
    /// The provider refused the account's billing a moment ago.
    Billing,
    /// A 429 refused a shared window, and the rest has not ended.
    Resting,
    /// The account is in error.
    Error,
    /// A reading is at or over its threshold for this model.
    Quota,
    /// The provider's last verdict was `rejected`.
    UpstreamRejected,
    /// A standing route or rule restricts this model to other accounts.
    Route,
    /// The advisor's own family bucket is at its `max_usage` cap.
    AdvisorCapped,
    /// The advisor's own family bucket is spent.
    AdvisorQuota,
    /// A standing route restricts the advisor's model to other accounts.
    AdvisorRoute,
    /// Another holder holds an exclusive reservation on this account for this
    /// model.
    Reserved,
    /// The operator cordoned the account against new work.
    Cordoned,
}

/// The first reason `account` cannot serve a request for `model` with
/// `advisor` at `now`, or `None` when it can.
///
/// It is a read and changes nothing. The cooldowns, the rest and the holds
/// compare their end with `now`, so they are right on any pool. The
/// readings and the verdict are taken as they are, so call
/// [`advance`](fn@crate::advance) first: after it, a window whose reset has
/// passed no longer counts.
#[must_use]
pub fn reason(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> Option<Reason> {
    let bucket_override = standing_bucket_override(pool, account.provider, model, now);
    find_reason(
        pool,
        account,
        model,
        advisor,
        bucket_override,
        None,
        false,
        now,
    )
}

/// Like [`reason`], evaluated under settled request `constraints` (honoring
/// hard-pin rules, exclusive reservations, pre-cordon pins, and standing-rule
/// bucket overrides).
pub(crate) fn reason_with_constraints(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    constraints: &ActiveConstraints,
    now: Time,
) -> Option<Reason> {
    let bucket_override = constraints
        .bucket_override
        .or_else(|| standing_bucket_override(pool, account.provider, model, now));
    find_reason(
        pool,
        account,
        model,
        advisor,
        bucket_override,
        Some(constraints),
        false,
        now,
    )
}

/// [`reason`] without its usage-credits row: the reason an account may not take
/// the recheck of a usage-credits hold, which goes to an account that holds the
/// family on purpose.
pub(crate) fn reason_for_recheck(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    constraints: Option<&ActiveConstraints>,
    now: Time,
) -> Option<Reason> {
    let bucket_override = constraints
        .and_then(|c| c.bucket_override)
        .or_else(|| standing_bucket_override(pool, account.provider, model, now));
    find_reason(
        pool,
        account,
        model,
        advisor,
        bucket_override,
        constraints,
        true,
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn find_reason(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    bucket_override: Option<Bucket>,
    constraints: Option<&ActiveConstraints>,
    recheck_family: bool,
    now: Time,
) -> Option<Reason> {
    if let Some(why) = pre_quota_reason(
        account,
        model,
        advisor,
        bucket_override,
        constraints,
        recheck_family,
        now,
    ) {
        return Some(why);
    }
    if let Some(why) =
        quota_and_route_reason(pool, account, model, bucket_override, constraints, now)
    {
        return Some(why);
    }
    if let Some(why) = advisor_reason(pool, account, advisor, constraints, now) {
        return Some(why);
    }
    if constraints.is_some_and(|c| c.exclusive_block(account.id).is_some()) {
        return Some(Reason::Reserved);
    }
    if account
        .cordoned_at
        .is_some_and(|at| !constraints.is_some_and(|c| c.pre_cordon_pin(account.id, at)))
    {
        return Some(Reason::Cordoned);
    }
    None
}

fn pre_quota_reason(
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    bucket_override: Option<Bucket>,
    constraints: Option<&ActiveConstraints>,
    recheck_family: bool,
    now: Time,
) -> Option<Reason> {
    let ahead = |until: Option<Time>| until.is_some_and(|until| until > now);
    if account.disabled && !constraints.is_some_and(|c| c.is_hard_pinned_account(account.id)) {
        return Some(Reason::Disabled);
    }
    match cap_exceeded(account, model, bucket_override) {
        Some(CapExceeded::Spend) => return Some(Reason::SpendCapped),
        Some(CapExceeded::Bucket(_) | CapExceeded::ScopedWeekly) => return Some(Reason::Capped),
        None => {}
    }
    if ahead(account.entitlement.as_ref().and_then(|e| e.until)) {
        return Some(Reason::Entitlement);
    }
    if model_denied(account, model, now) {
        return Some(Reason::ModelUnsupported);
    }
    if !recheck_family && (credits_held(account, model, now) || credits_held(account, advisor, now))
    {
        return Some(Reason::CreditsRequired);
    }
    if ahead(account.routing_failed_until) {
        return Some(Reason::Routing);
    }
    if ahead(account.credential_until) {
        return Some(Reason::Credential);
    }
    if ahead(account.billing_until) {
        return Some(Reason::Billing);
    }
    if matches!(account.health, Health::Resting { until, .. } if until > now) {
        return Some(Reason::Resting);
    }
    if matches!(account.health, Health::Error(_)) {
        return Some(Reason::Error);
    }
    None
}

fn quota_and_route_reason(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    constraints: Option<&ActiveConstraints>,
    now: Time,
) -> Option<Reason> {
    let thresholds = pool.settings.thresholds();
    if over_for(thresholds, account, model, bucket_override).is_some() {
        return Some(Reason::Quota);
    }
    if account
        .quota
        .verdict
        .is_some_and(|verdict| verdict.value == Verdict::Rejected)
    {
        return Some(Reason::UpstreamRejected);
    }
    if !account.allows_model(model) {
        return Some(Reason::Route);
    }
    let route_ok = match constraints {
        Some(c) => c.allows_account(account.id),
        None => standing_route_allows(pool, account.id, account.provider, model, now),
    };
    if !route_ok {
        return Some(Reason::Route);
    }
    None
}

fn advisor_reason(
    pool: &Pool,
    account: &Account,
    advisor: Option<&Model>,
    constraints: Option<&ActiveConstraints>,
    now: Time,
) -> Option<Reason> {
    let adv = advisor?;
    let adv_bucket = standing_bucket_override(pool, account.provider, Some(adv), now);
    // Advisor spend caps report `SpendCapped`, while advisor usage caps report
    // `AdvisorCapped`.
    match family_cap_exceeded(account, Some(adv), adv_bucket) {
        Some(CapExceeded::Spend) => return Some(Reason::SpendCapped),
        Some(CapExceeded::Bucket(_) | CapExceeded::ScopedWeekly) => {
            return Some(Reason::AdvisorCapped);
        }
        None => {}
    }
    if family_spent_for(pool.settings.thresholds(), account, Some(adv), adv_bucket) {
        return Some(Reason::AdvisorQuota);
    }
    if !account.allows_model(Some(adv)) {
        return Some(Reason::AdvisorRoute);
    }
    if !constraints.is_some_and(|c| c.is_hard_pinned_account(account.id))
        && !standing_route_allows(pool, account.id, account.provider, Some(adv), now)
    {
        return Some(Reason::AdvisorRoute);
    }
    None
}
