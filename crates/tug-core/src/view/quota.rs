//! Pool-wide and per-account quota summaries for `GET /v1/quota`.
//!
//! Aggregates subscription account windows weighted by plan tier alongside
//! per-account forecasts, outside-proxy spend floors, prepaid API credits, and
//! third-party backend quotas. Reading the summary advances expired windows
//! without shifting the current account, so a read never moves traffic.

use std::collections::BTreeMap;

use tug_domain::{Account, Bucket, FleetForecast, OutsideSpendView, Time, Window, WindowForecast};
use tug_providers::{BackendQuota, plan_weight};

use crate::core::{Core, State};
use crate::credit::{CreditView, credit_eligible};
use crate::event::EventId;
use crate::view::forecast::{FleetTimelineView, account_forecasts, fleet_forecasts};

/// The buckets in the order the views keep them.
const BUCKETS: [Bucket; 4] = [
    Bucket::FiveHour,
    Bucket::Weekly,
    Bucket::Sonnet,
    Bucket::Fable,
];

/// The quota summary of `GET /v1/quota`.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaView {
    accounts: Vec<AccountQuota>,
    pool: PoolQuota,
    fleet_forecast: Option<FleetForecast>,
    fleet_timeline: Option<FleetTimelineView>,
}

impl QuotaView {
    /// Every account, in the pool's order.
    #[must_use]
    pub fn accounts(&self) -> &[AccountQuota] {
        &self.accounts
    }

    /// The pool's figure for each bucket.
    #[must_use]
    pub fn pool(&self) -> &PoolQuota {
        &self.pool
    }

    /// Fleet-wide outage forecast from stored 15-minute quota history.
    #[must_use]
    pub fn fleet_forecast(&self) -> Option<FleetForecast> {
        self.fleet_forecast
    }

    /// Week-ahead fleet simulation timeline (1.0x and 1.25x load).
    #[must_use]
    pub fn fleet_timeline(&self) -> Option<&FleetTimelineView> {
        self.fleet_timeline.as_ref()
    }

    /// Anthropic OAuth subscription accounts whose plan tier has no known
    /// capacity weight, which are omitted from weighted pool totals. Codex
    /// accounts use separate plans and do not join Anthropic's weighted totals.
    pub fn unknown_tiers(&self) -> impl Iterator<Item = &AccountQuota> {
        self.accounts.iter().filter(|account| {
            account.account.provider() == tug_domain::Provider::Anthropic
                && account.account.is_subscription()
                && !account.account.has_custom_upstream()
                && account.weight.is_none()
        })
    }
}

/// One account's quota.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountQuota {
    account: Account,
    weight: Option<u32>,
    buckets: [Option<QuotaBucket>; 4],
    outside_spend: BTreeMap<String, OutsideSpendView>,
    forecast: BTreeMap<String, WindowForecast>,
    credit: Option<CreditView>,
    backend_quota: Option<BackendQuota>,
}

impl AccountQuota {
    /// The account: its ID, name, whether it is disabled, its health, its
    /// plan with the tiers its weight comes from, and whether its plan meters
    /// each shared window.
    #[must_use]
    pub fn account(&self) -> &Account {
        &self.account
    }

    /// Plan capacity weight relative to Claude Pro (`1`, `5`, or `20`), or
    /// `None` when the plan tier is unrecognized.
    #[must_use]
    pub fn weight(&self) -> Option<u32> {
        self.weight
    }

    /// Reading for `bucket`, or `None` when unavailable. Sonnet and Fable fall
    /// back to the shared weekly reading when they have no dedicated reading.
    /// Per-minute API buckets live on `account().quota().api()` instead.
    #[must_use]
    pub fn bucket(&self, bucket: Bucket) -> Option<&QuotaBucket> {
        self.buckets[index(bucket)?].as_ref()
    }

    /// Outside-proxy weekly spend floors keyed by canonical bucket.
    #[must_use]
    pub fn outside_spend(&self) -> &BTreeMap<String, OutsideSpendView> {
        &self.outside_spend
    }

    /// Per-window EWMA burn-rate forecasts keyed by canonical weekly bucket.
    #[must_use]
    pub fn forecast(&self) -> &BTreeMap<String, WindowForecast> {
        &self.forecast
    }

    /// Prepaid API credit snapshot (`accounts.<name>.credit`), if configured on
    /// a direct Anthropic API-key account.
    #[must_use]
    pub fn credit(&self) -> Option<&CreditView> {
        self.credit.as_ref()
    }

    /// Latest probed third-party backend quota or balance snapshot, if any.
    #[must_use]
    pub fn backend_quota(&self) -> Option<&BackendQuota> {
        self.backend_quota.as_ref()
    }
}

/// One bucket of one account.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaBucket {
    used: f64,
    remaining: f64,
    resets_at: Option<Time>,
    seen_at: Time,
    source: BucketSource,
}

impl QuotaBucket {
    /// The share used, as the provider stated it. It may pass 1.
    #[must_use]
    pub fn used(&self) -> f64 {
        self.used
    }

    /// The share left, `max(0, 1 - used)`.
    #[must_use]
    pub fn remaining(&self) -> f64 {
        self.remaining
    }

    /// When it resets, when known.
    #[must_use]
    pub fn resets_at(&self) -> Option<Time> {
        self.resets_at
    }

    /// When the reading was taken.
    #[must_use]
    pub fn seen_at(&self) -> Time {
        self.seen_at
    }

    /// Whose reading it is.
    #[must_use]
    pub fn source(&self) -> BucketSource {
        self.source
    }
}

/// Whose reading a bucket holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BucketSource {
    /// The bucket's own.
    Own,
    /// The shared weekly window's, for a family bucket with none of its own.
    Weekly,
}

/// The pool's figure for each bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolQuota {
    buckets: [Option<PoolBucket>; 4],
}

impl PoolQuota {
    /// The figure for `bucket`, or `None` when no account with a known
    /// weight has a reading of it.
    #[must_use]
    pub fn bucket(&self, bucket: Bucket) -> Option<&PoolBucket> {
        self.buckets[index(bucket)?].as_ref()
    }
}

/// Plan-weighted pool totals for one quota bucket across all accounts whose
/// weight and bucket reading are both known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolBucket {
    capacity_weight: f64,
    used_weight: f64,
    remaining_weight: f64,
    used: f64,
    remaining: f64,
    known_accounts: u32,
    next_reset_at: Option<Time>,
    exempt: Option<(u32, f64)>,
}

impl PoolBucket {
    /// The weights of the accounts counted, added up.
    #[must_use]
    pub fn capacity_weight(&self) -> f64 {
        self.capacity_weight
    }

    /// Each account's weight times its use, the use bounded to 0 and 1.
    #[must_use]
    pub fn used_weight(&self) -> f64 {
        self.used_weight
    }

    /// Each account's weight times what it has left.
    #[must_use]
    pub fn remaining_weight(&self) -> f64 {
        self.remaining_weight
    }

    /// The share of the capacity used.
    #[must_use]
    pub fn used(&self) -> f64 {
        self.used
    }

    /// The share of the capacity left.
    #[must_use]
    pub fn remaining(&self) -> f64 {
        self.remaining
    }

    /// How many accounts are counted.
    #[must_use]
    pub fn known_accounts(&self) -> u32 {
        self.known_accounts
    }

    /// The soonest reset among them.
    #[must_use]
    pub fn next_reset_at(&self) -> Option<Time> {
        self.next_reset_at
    }

    /// For the five-hour bucket alone: accounts whose plan meters no five-hour
    /// window and that hold no reading of one, excluded from the five-hour
    /// aggregate.
    #[must_use]
    pub fn exempt_accounts(&self) -> Option<u32> {
        self.exempt.map(|(accounts, _)| accounts)
    }

    /// Their weights, added up.
    #[must_use]
    pub fn exempt_weight(&self) -> Option<f64> {
        self.exempt.map(|(_, weight)| weight)
    }
}

impl Core {
    /// The quota summary, and the ID of the last event it reflects. The read
    /// brings the pool up to now, so a window whose reset has passed holds
    /// no reading, and it moves no traffic.
    #[must_use]
    pub fn quota(&self) -> (QuotaView, EventId) {
        self.read_mut(|state, now| {
            let (fleet_forecast, fleet_timeline) = fleet_forecasts(state, now);
            let accounts: Vec<AccountQuota> = state
                .pool
                .accounts()
                .iter()
                .map(|account| account_quota(state, account, now))
                .collect();
            let mut buckets = BUCKETS.map(|bucket| aggregate(&accounts, bucket));
            if let Some(five_hour) = index(Bucket::FiveHour).and_then(|i| buckets[i].as_mut()) {
                five_hour.exempt = Some(exempt(&accounts));
            }
            QuotaView {
                accounts,
                pool: PoolQuota { buckets },
                fleet_forecast,
                fleet_timeline,
            }
        })
    }
}

/// Builds one account's quota view. API-key and custom-upstream accounts are
/// excluded from plan-weighted subscription totals.
fn account_quota(state: &State, account: &Account, now: Time) -> AccountQuota {
    let credit = credit_eligible(account)
        .then(|| {
            let identity = state
                .logins
                .get(&account.id())
                .map(|l| l.credential().identity());
            state
                .file
                .config()
                .account(account.name())
                .credit()
                .map(|cfg| {
                    state
                        .credits
                        .view(account.id(), cfg, identity, now.as_millis())
                })
        })
        .flatten();
    let backend_quota = state.backend_quotas.get(&account.id()).cloned();
    if !account.is_subscription() || account.has_custom_upstream() {
        return AccountQuota {
            account: account.clone(),
            weight: None,
            buckets: [None, None, None, None],
            outside_spend: BTreeMap::new(),
            forecast: BTreeMap::new(),
            credit,
            backend_quota,
        };
    }
    let quota = account.quota();
    let weekly = reading(quota.weekly(), BucketSource::Own);
    let (sonnet, fable) = match account.provider() {
        tug_domain::Provider::Anthropic => (
            reading(quota.sonnet(), BucketSource::Own)
                .or_else(|| reading(quota.weekly(), BucketSource::Weekly)),
            reading(quota.fable(), BucketSource::Own)
                .or_else(|| reading(quota.weekly(), BucketSource::Weekly)),
        ),
        tug_domain::Provider::Codex => (None, None),
    };
    AccountQuota {
        account: account.clone(),
        weight: plan_weight(account.plan()),
        buckets: [
            reading(quota.five_hour(), BucketSource::Own),
            weekly,
            sonnet,
            fable,
        ],
        outside_spend: state.outside_spend.view_all(account.id(), now),
        forecast: account_forecasts(state, account, now),
        credit,
        backend_quota,
    }
}

/// Converts `window` into a [`QuotaBucket`], or `None` when unread.
fn reading(window: &Window, source: BucketSource) -> Option<QuotaBucket> {
    let seen = window.reading()?;
    let used = seen.value().value();
    Some(QuotaBucket {
        used,
        remaining: clean((1.0 - used).max(0.0)),
        resets_at: window.resets_at(),
        seen_at: seen.at(),
        source,
    })
}

/// Computes the plan-weighted pool aggregate for `bucket`, or `None` when no
/// weighted account has a reading.
fn aggregate(accounts: &[AccountQuota], bucket: Bucket) -> Option<PoolBucket> {
    let mut capacity = 0.0;
    let mut used = 0.0;
    let mut remaining = 0.0;
    let mut known: u32 = 0;
    let mut next: Option<Time> = None;
    for account in accounts {
        let (Some(weight), Some(found)) = (account.weight, account.bucket(bucket)) else {
            continue;
        };
        let weight = f64::from(weight);
        let bounded = found.used.clamp(0.0, 1.0);
        capacity += weight;
        used += weight * bounded;
        remaining += weight * (1.0 - bounded);
        known += 1;
        if let Some(reset) = found.resets_at {
            next = Some(next.map_or(reset, |soonest| soonest.min(reset)));
        }
    }
    (known > 0).then(|| PoolBucket {
        capacity_weight: clean(capacity),
        used_weight: clean(used),
        remaining_weight: clean(remaining),
        used: clean(used / capacity),
        remaining: clean(remaining / capacity),
        known_accounts: known,
        next_reset_at: next,
        exempt: None,
    })
}

/// Counts weighted accounts whose plan meters no five-hour window and that
/// hold no reading for one, along with their summed capacity weight. Accounts
/// still carrying an older reading remain counted in the aggregate because
/// that reading still gates routing.
fn exempt(accounts: &[AccountQuota]) -> (u32, f64) {
    let mut count: u32 = 0;
    let mut weight = 0.0;
    for account in accounts {
        let Some(known) = account.weight else {
            continue;
        };
        let stated = account.account.quota().five_hour_stated();
        if account.bucket(Bucket::FiveHour).is_some() || stated != Some(false) {
            continue;
        }
        count += 1;
        weight += f64::from(known);
    }
    (count, clean(weight))
}

/// Rounds `value` to 12 decimal places to suppress IEEE-754 summation noise.
fn clean(value: f64) -> f64 {
    (value * 1e12).round() / 1e12
}

/// `bucket`'s place in [`BUCKETS`], or `None` for per-minute API buckets.
fn index(bucket: Bucket) -> Option<usize> {
    match bucket {
        Bucket::FiveHour => Some(0),
        Bucket::Weekly => Some(1),
        Bucket::Sonnet => Some(2),
        Bucket::Fable => Some(3),
        Bucket::Tokens | Bucket::Requests => None,
    }
}

#[cfg(test)]
mod tests;
