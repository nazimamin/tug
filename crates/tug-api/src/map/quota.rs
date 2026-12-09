//! Plan-weighted per-account and pool quota summary mappings for
//! `GET /v1/quota`.

use tug_core::{
    AccountQuota as CoreAccount, BucketSource as CoreSource, EventId, PoolBucket as CorePool,
    QuotaBucket, QuotaView,
};
use tug_domain::Bucket as DomainBucket;
use tug_protocol::{
    AccountQuota, Bucket, BucketSource, Buckets, PoolBucket, PoolQuota, QuotaSummary, Text, Tier,
    UnknownTier,
};

use super::account::{codex_bucket, named};
use super::{optional_timestamp, provider, timestamp};

/// `GET /v1/quota`.
pub(crate) fn summary(view: &QuotaView, last: EventId) -> QuotaSummary {
    let pool = view.pool();
    QuotaSummary {
        accounts: view.accounts().iter().map(account).collect(),
        pool: PoolQuota {
            five_hour: pool_bucket(pool.bucket(DomainBucket::FiveHour)),
            weekly: pool_bucket(pool.bucket(DomainBucket::Weekly)),
            sonnet: pool_bucket(pool.bucket(DomainBucket::Sonnet)),
            fable: pool_bucket(pool.bucket(DomainBucket::Fable)),
        },
        unknown_tiers: view
            .unknown_tiers()
            .map(|quota| {
                let account = quota.account();
                let (rate_limit_tier, seat_tier) = tiers(account.plan());
                UnknownTier {
                    account: named(account.id(), Some(account.name())),
                    rate_limit_tier,
                    seat_tier,
                }
            })
            .collect(),
        fleet_forecast: super::probe::fleet_forecast(view.fleet_forecast()),
        fleet_timeline: super::probe::fleet_timeline(view.fleet_timeline()),
        last_event: Text::new(&last.to_string()),
    }
}

fn account(quota: &CoreAccount) -> AccountQuota {
    let account = quota.account();
    let (rate_limit_tier, seat_tier) = tiers(account.plan());
    AccountQuota {
        account: named(account.id(), Some(account.name())),
        disabled: account.disabled(),
        state: super::account::state(
            account.provider(),
            account.auth_kind(),
            false,
            account.health(),
        ),
        tier: Tier {
            rate_limit_tier,
            seat_tier,
            weight: quota.weight(),
        },
        five_hour_window: account.quota().five_hour_stated(),
        weekly_window: account.quota().weekly_stated(),
        buckets: Buckets {
            five_hour: bucket(quota.bucket(DomainBucket::FiveHour)),
            weekly: bucket(quota.bucket(DomainBucket::Weekly)),
            sonnet: bucket(quota.bucket(DomainBucket::Sonnet)),
            fable: bucket(quota.bucket(DomainBucket::Fable)),
        },
        provider: provider(account.provider()),
        auth_kind: super::account::auth_kind(account.auth_kind()),
        codex_plan_type: account
            .plan()
            .codex_plan_type()
            .map(|text| Text::new(text.as_str())),
        codex_buckets: account
            .quota()
            .codex_buckets()
            .iter()
            .map(codex_bucket)
            .collect(),
        spend: account.quota().spend().map(super::probe::spend),
        reset_credits: account
            .quota()
            .reset_credits()
            .map(super::probe::reset_credits),
        subscription_lost: account
            .subscription_lost()
            .map(super::probe::subscription_lost),
        outside_spend: super::probe::outside_spend_map(quota.outside_spend()),
        forecast: super::probe::window_forecast_map(quota.forecast()),
        api: account.quota().api().map(super::account::api_quota),
        upstream: account.upstream().map(|u| Text::new(u.url().as_str())),
        is_local_upstream: account.is_local_upstream(),
        credit: quota.credit().map(super::account::credit_out),
        backend_quota: quota.backend_quota().map(super::account::backend_quota_out),
    }
}

/// A plan's rate-limit and seat tiers, as the provider wrote them.
fn tiers(plan: &tug_domain::Plan) -> (Option<Text>, Option<Text>) {
    let text = |text: Option<&tug_domain::Text>| text.map(|text| Text::new(text.as_str()));
    (text(plan.rate_limit_tier()), text(plan.seat_tier()))
}

fn bucket(bucket: Option<&QuotaBucket>) -> Option<Bucket> {
    bucket.map(|bucket| Bucket {
        used: bucket.used(),
        remaining: bucket.remaining(),
        resets_at: optional_timestamp(bucket.resets_at()),
        seen_at: Some(timestamp(bucket.seen_at())),
        source: match bucket.source() {
            CoreSource::Own => BucketSource::Own,
            CoreSource::Weekly => BucketSource::Weekly,
        },
    })
}

fn pool_bucket(bucket: Option<&CorePool>) -> Option<PoolBucket> {
    bucket.map(|bucket| PoolBucket {
        capacity_weight: bucket.capacity_weight(),
        used_weight: bucket.used_weight(),
        remaining_weight: bucket.remaining_weight(),
        used: bucket.used(),
        remaining: bucket.remaining(),
        known_accounts: bucket.known_accounts(),
        next_reset_at: optional_timestamp(bucket.next_reset_at()),
        exempt_accounts: bucket.exempt_accounts(),
        exempt_weight: bucket.exempt_weight(),
    })
}
