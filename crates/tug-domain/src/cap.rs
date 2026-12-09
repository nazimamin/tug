//! Per-account usage caps (`accounts[].max_usage`) and monthly extra-usage
//! spend caps (`accounts[].max_spend`).

use std::cmp::Ordering;
use std::time::Duration;

use crate::account::Account;
use crate::error::Error;
use crate::model::{Bucket, Model};
use crate::pool::Pool;
use crate::quota::{
    ScopedWeekly, Spend, Used, Verdict, credits_held, model_denied, scoped_weekly_for,
    weekly_bucket_for,
};
use crate::rules::resolve::standing_bucket_override;
use crate::settings::AdvisorEligibility;
use crate::time::Time;

/// How long a family reading at its account's `max_usage` cap is held when no
/// reset timestamp is known.
pub const CAPPED_FAMILY_HOLD: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A per-account usage cap ratio (`accounts[].max_usage`): any finite number
/// `>= 0.0`.
///
/// Unlike [`Ratio`](crate::Ratio) (a rotation preference in `(0, 1]`), a cap
/// allows `0.0` (hard stop even with no reading) and values `> 1.0` (cap paid
/// overage).
#[derive(Debug, Clone, Copy)]
pub struct Cap(f64);

impl Cap {
    /// Builds a validated cap from any finite non-negative number.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidCap`] when `value` is not finite or is below `0.0`.
    pub fn new(value: f64) -> Result<Cap, Error> {
        if value.is_finite() && value >= 0.0 {
            // Normalize `-0.0` to `0.0` so `Eq` and `Hash` stay canonical.
            Ok(Cap(if value == 0.0 { 0.0 } else { value }))
        } else {
            Err(Error::InvalidCap)
        }
    }

    /// The finite non-negative cap ratio.
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }

    /// Whether this cap is zero (an immediate hard stop, even with no reading).
    #[must_use]
    pub fn is_zero(self) -> bool {
        self.0 <= 0.0
    }
}

impl PartialEq for Cap {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for Cap {}

impl PartialOrd for Cap {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Cap {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Per-bucket `max_usage` table on one account. Unlisted buckets fall back to
/// `default`, and with no `default` remain uncapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapOverrides {
    default: Option<Cap>,
    five_hour: Option<Cap>,
    weekly: Option<Cap>,
    fable: Option<Cap>,
    sonnet: Option<Cap>,
    tokens: Option<Cap>,
    requests: Option<Cap>,
}

impl CapOverrides {
    /// Builds a per-bucket cap table.
    #[must_use]
    pub fn new(
        default: Option<Cap>,
        five_hour: Option<Cap>,
        weekly: Option<Cap>,
        fable: Option<Cap>,
        sonnet: Option<Cap>,
    ) -> CapOverrides {
        CapOverrides {
            default,
            five_hour,
            weekly,
            fable,
            sonnet,
            tokens: None,
            requests: None,
        }
    }

    /// Attaches optional API-key `tokens` and `requests` bucket caps.
    #[must_use]
    pub fn with_api_caps(self, tokens: Option<Cap>, requests: Option<Cap>) -> CapOverrides {
        CapOverrides {
            tokens,
            requests,
            ..self
        }
    }

    /// Fallback cap for buckets not named explicitly.
    #[must_use]
    pub fn default_cap(&self) -> Option<Cap> {
        self.default
    }

    /// Explicit cap for `bucket`, ignoring `default`.
    #[must_use]
    pub fn own(&self, bucket: Bucket) -> Option<Cap> {
        match bucket {
            Bucket::FiveHour => self.five_hour,
            Bucket::Weekly => self.weekly,
            Bucket::Fable => self.fable,
            Bucket::Sonnet => self.sonnet,
            Bucket::Tokens => self.tokens,
            Bucket::Requests => self.requests,
        }
    }

    /// Explicit cap for API-key `tokens` bucket, if set.
    #[must_use]
    pub fn tokens(&self) -> Option<Cap> {
        self.tokens
    }

    /// Explicit cap for API-key `requests` bucket, if set.
    #[must_use]
    pub fn requests(&self) -> Option<Cap> {
        self.requests
    }

    /// True when every field is `None`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.default.is_none()
            && self.five_hour.is_none()
            && self.weekly.is_none()
            && self.fable.is_none()
            && self.sonnet.is_none()
            && self.tokens.is_none()
            && self.requests.is_none()
    }
}

/// An account's `max_usage` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AccountCaps {
    /// No usage cap configured.
    #[default]
    None,
    /// One cap applying to every bucket.
    All(Cap),
    /// Per-bucket cap table. Unlisted buckets not covered by `default` remain
    /// uncapped.
    Some(CapOverrides),
}

impl AccountCaps {
    /// Resolves the cap for `bucket`, or `None` when uncapped.
    #[must_use]
    pub fn resolve(&self, bucket: Bucket) -> Option<Cap> {
        match self {
            AccountCaps::None => None,
            AccountCaps::All(cap) => Some(*cap),
            AccountCaps::Some(table) => table.own(bucket).or(table.default),
        }
    }

    /// Whether no cap is configured at all.
    #[must_use]
    pub fn is_none(&self) -> bool {
        matches!(self, AccountCaps::None)
    }
}

/// A per-account monthly extra-usage money cap (`accounts[].max_spend`), in
/// major currency units.
#[derive(Debug, Clone, Copy)]
pub struct MaxSpend(f64);

impl MaxSpend {
    /// Builds a validated monthly spend cap (`value >= 0.0` and finite).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidMaxSpend`] when `value` is not finite or negative.
    pub fn new(value: f64) -> Result<MaxSpend, Error> {
        if value.is_finite() && value >= 0.0 {
            Ok(MaxSpend(if value == 0.0 { 0.0 } else { value }))
        } else {
            Err(Error::InvalidMaxSpend)
        }
    }

    /// The cap in major currency units (e.g. `20.0` for `$20.00`).
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }

    /// Converts this cap to minor currency units using `spend`'s decimal
    /// exponent (`0..=6`, defaulting to `2` when absent).
    ///
    /// Returns `None` if upstream reported an exponent outside `0..=6` or if
    /// the scaled amount overflows `i64`.
    #[must_use]
    pub fn minor_units(self, spend: Option<&Spend>) -> Option<i64> {
        let exponent = match spend.and_then(|s| s.exponent) {
            Some(e) if (0..=6).contains(&e) => e as u32,
            Some(_) => return None,
            None => 2,
        };
        let scale = 10_f64.powi(exponent as i32);
        let scaled = (self.0 * scale).round();
        if !scaled.is_finite() || scaled < 0.0 || scaled > i64::MAX as f64 {
            return None;
        }
        Some(scaled as i64)
    }
}

impl PartialEq for MaxSpend {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for MaxSpend {}

/// Which kind of cap barred an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CapExceeded {
    /// Monthly `max_spend` cap reached and request is not provably free.
    Spend,
    /// Per-bucket `max_usage` cap reached on a dedicated bucket.
    Bucket(Bucket),
    /// Per-bucket `max_usage` weekly cap reached on a dynamic `scoped_weekly`
    /// bucket.
    ScopedWeekly,
}

/// Whether `used` has reached `cap`. A cap of `0` is a hard stop even with no
/// reading.
pub(crate) fn at_cap(cap: Option<Cap>, used: Option<Used>) -> bool {
    match cap {
        None => false,
        Some(c) if c.is_zero() => true,
        Some(c) => used.is_some_and(|u| u.value() >= c.value()),
    }
}

/// Whether `account` has spent its monthly `max_spend` cap.
#[must_use]
pub fn spend_cap_reached(account: &Account) -> bool {
    let (Some(max_spend), Some(spend)) = (account.max_spend, account.quota.spend.as_deref()) else {
        return false;
    };
    if !spend.enabled {
        return false;
    }
    let Some(cap_minor) = max_spend.minor_units(Some(spend)) else {
        return false;
    };
    let used = spend.used_minor.unwrap_or(0);
    used > 0 && used >= cap_minor
}

/// Whether `account`'s monthly `max_spend` cap bars a request for `model`.
///
/// Once the money cap is reached, the account serves only requests that are
/// provably free (every applicable window known and strictly `< 1.0`, with
/// plans that explicitly state no 5h/weekly window exempted).
pub(crate) fn spend_cap_binds(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> bool {
    if !spend_cap_reached(account) {
        return false;
    }
    let q = &account.quota;
    if q.verdict.is_some_and(|v| v.value == Verdict::Rejected) {
        return true;
    }
    let five_hour_free = match q.five_hour.used() {
        Some(u) => u.value() < 1.0,
        None => q.five_hour_stated == Some(false),
    };
    if !five_hour_free {
        return true;
    }
    let weekly_free = match q.weekly.used() {
        Some(u) => u.value() < 1.0,
        None => q.weekly_stated == Some(false),
    };
    if !weekly_free {
        return true;
    }
    family_spend_cap_binds(account, model, bucket_override)
}

/// Family half of [`spend_cap_binds`]: missing family readings do NOT bind
/// because most plans lack a dedicated family bucket, leaving the shared
/// windows above to govern.
pub(crate) fn family_spend_cap_binds(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> bool {
    let q = &account.quota;
    match weekly_bucket_for(model, bucket_override) {
        Bucket::Fable if q.fable.used().is_some_and(|u| u.value() >= 1.0) => return true,
        Bucket::Sonnet if q.sonnet.used().is_some_and(|u| u.value() >= 1.0) => return true,
        Bucket::Fable
        | Bucket::Sonnet
        | Bucket::Weekly
        | Bucket::FiveHour
        | Bucket::Tokens
        | Bucket::Requests => {}
    }
    scoped_weekly_for(q, model)
        .and_then(ScopedWeekly::used)
        .is_some_and(|u| u.value() >= 1.0)
}

/// Family-only cap check for `model`.
fn family_cap_bucket(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<CapExceeded> {
    let caps = &account.max_usage;
    let q = &account.quota;
    match weekly_bucket_for(model, bucket_override) {
        Bucket::Fable => at_cap(caps.resolve(Bucket::Fable), q.fable.used())
            .then_some(CapExceeded::Bucket(Bucket::Fable)),
        Bucket::Sonnet => at_cap(caps.resolve(Bucket::Sonnet), q.sonnet.used())
            .then_some(CapExceeded::Bucket(Bucket::Sonnet)),
        Bucket::Weekly | Bucket::FiveHour | Bucket::Tokens | Bucket::Requests => {
            let scoped = scoped_weekly_for(q, model).and_then(ScopedWeekly::used)?;
            at_cap(caps.resolve(Bucket::Weekly), Some(scoped)).then_some(CapExceeded::ScopedWeekly)
        }
    }
}

/// Whether `account` exceeds its `max_spend` or `max_usage` cap for `model`.
pub(crate) fn cap_exceeded(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<CapExceeded> {
    if spend_cap_binds(account, model, bucket_override) {
        return Some(CapExceeded::Spend);
    }
    if account.max_usage.is_none() {
        return None;
    }
    let q = &account.quota;
    if at_cap(
        account.max_usage.resolve(Bucket::FiveHour),
        q.five_hour.used(),
    ) {
        return Some(CapExceeded::Bucket(Bucket::FiveHour));
    }
    // Shared weekly cap blocks every request, including dedicated family
    // models, because family spend meters into both buckets.
    if at_cap(account.max_usage.resolve(Bucket::Weekly), q.weekly.used()) {
        return Some(CapExceeded::Bucket(Bucket::Weekly));
    }
    if let Some(family) = family_cap_bucket(account, model, bucket_override) {
        return Some(family);
    }
    // Standard per-minute API-key rate-limit caps apply only when both limit
    // and remaining readings are present.
    if let Some(api) = q.api.as_deref() {
        if let Some(used) = api.tokens_used()
            && at_cap(account.max_usage.resolve(Bucket::Tokens), Some(used))
        {
            return Some(CapExceeded::Bucket(Bucket::Tokens));
        }
        if let Some(used) = api.requests_used()
            && at_cap(account.max_usage.resolve(Bucket::Requests), Some(used))
        {
            return Some(CapExceeded::Bucket(Bucket::Requests));
        }
    }
    None
}

/// Family-only cap check for an advisor model.
pub(crate) fn family_cap_exceeded(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<CapExceeded> {
    if spend_cap_reached(account) && family_spend_cap_binds(account, model, bucket_override) {
        return Some(CapExceeded::Spend);
    }
    if account.max_usage.is_none() {
        return None;
    }
    family_cap_bucket(account, model, bucket_override)
}

/// Hard bars that apply on paths bypassing `why_not`, including recheck probes,
/// extra-usage fallback, last-resort revival, hard pins, and post-admission
/// re-checks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cap_bars(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    advisor: Option<&Model>,
    bucket_override: Option<Bucket>,
    pinned: bool,
    recheck_family: bool,
    now: Time,
) -> bool {
    if cap_exceeded(account, model, bucket_override).is_some() {
        return true;
    }
    if advisor.is_some() && pool.settings.advisor() != AdvisorEligibility::Prefer {
        let adv_bucket =
            advisor.and_then(|a| standing_bucket_override(pool, account.provider, Some(a), now));
        if family_cap_exceeded(account, advisor, adv_bucket).is_some() {
            return true;
        }
    }
    if model_denied(account, model, now) {
        return true;
    }
    !pinned
        && !recheck_family
        && (credits_held(account, model, now) || credits_held(account, advisor, now))
}
