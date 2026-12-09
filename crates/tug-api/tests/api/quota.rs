//! `GET /v1/quota`: each account's quota and the pool's, weighted by plan.

use std::time::Duration;

use serde_json::json;
use tug_domain::{
    AccountSettings, Health, Plan, Quota, Saved, Seen, Text as DomainText, Used, Window,
};
use tug_protocol::{AccountRef, AccountState, Bucket, BucketSource, PoolBucket, UnknownTier};
use tug_testkit::FakeAnthropic;

use crate::bench::{NOW, Setup, kept, wire};

/// A window `used` of the way through, read a minute ago, resetting at
/// `reset`.
fn window(used: f64, reset: tug_core::Time) -> Window {
    let seen = Seen::new(Used::new(used).unwrap(), NOW - Duration::from_secs(60));
    Window::new(Some(seen), Some(reset))
}

#[tokio::test]
async fn the_quota_summary_is_built_without_reaching_the_provider() {
    // The summary is the pool's own figures, with no request to the provider.
    let fake = FakeAnthropic::start(Vec::new()).await.unwrap();
    let hour = Duration::from_secs(3600);
    let quota = Quota::default()
        .with_five_hour(window(0.25, NOW + hour))
        .with_weekly(window(0.05, NOW + 72 * hour));
    let team = Saved::new(quota, Health::Ok, None, None, Vec::new());
    let unknown = Saved::new(
        Quota::default().with_weekly(window(0.5, NOW + hour)),
        Health::Ok,
        None,
        None,
        Vec::new(),
    );
    let settings = AccountSettings::default();
    let bench = Setup::new()
        .upstream(&fake.base_url())
        .restore(
            kept(1, "team", settings.clone(), team_plan(), false, team),
            json!({}),
        )
        .restore(
            kept(2, "other", settings, Plan::default(), false, unknown),
            json!({}),
        )
        .start()
        .await;

    let summary = bench.client.quota().await.unwrap();
    assert_eq!(
        summary.last_event.as_str(),
        bench.core.subscribe().0.to_string()
    );
    let first = &summary.accounts[0];
    assert_eq!(
        first.account,
        AccountRef {
            id: 1,
            name: Some("team".into())
        }
    );
    assert!(!first.disabled);
    assert_eq!(first.state, AccountState::Ok);
    assert_eq!(first.tier.weight, Some(1));
    assert_eq!(
        first
            .tier
            .rate_limit_tier
            .as_ref()
            .map(|text| text.as_str()),
        Some("default_raven")
    );
    assert_eq!(
        first.tier.seat_tier.as_ref().map(|text| text.as_str()),
        Some("team_standard")
    );
    assert_eq!(
        first.buckets.five_hour,
        Some(Bucket {
            used: 0.25,
            remaining: 0.75,
            resets_at: Some(wire(NOW + hour)),
            seen_at: Some(wire(NOW - Duration::from_secs(60))),
            source: BucketSource::Own,
        })
    );
    // Sonnet's bucket reads the shared weekly one in this stretch.
    let sonnet = first.buckets.sonnet.as_ref().unwrap();
    assert_eq!((sonnet.used, sonnet.source), (0.05, BucketSource::Weekly));
    assert_eq!(
        first.buckets.fable.as_ref().map(|bucket| bucket.source),
        Some(BucketSource::Weekly)
    );

    // The pool's figures count the account whose weight is known.
    assert_eq!(
        summary.pool.five_hour,
        Some(PoolBucket {
            capacity_weight: 1.0,
            used_weight: 0.25,
            remaining_weight: 0.75,
            used: 0.25,
            remaining: 0.75,
            known_accounts: 1,
            next_reset_at: Some(wire(NOW + hour)),
            exempt_accounts: Some(0),
            exempt_weight: Some(0.0),
        })
    );
    let sonnet = summary.pool.sonnet.as_ref().unwrap();
    assert!((sonnet.remaining - 0.95).abs() < 1e-9, "{sonnet:?}");
    assert_eq!(sonnet.exempt_accounts, None);
    assert_eq!(
        summary.unknown_tiers,
        [UnknownTier {
            account: AccountRef {
                id: 2,
                name: Some("other".into())
            },
            rate_limit_tier: None,
            seat_tier: None,
        }]
    );

    assert!(fake.requests().is_empty(), "the provider was asked");
}

/// A team plan whose seat tier weighs 1.
fn team_plan() -> Plan {
    let tier = |text: &str| DomainText::new(text);
    Plan::new(
        None,
        tier("default_raven"),
        tier("team_standard"),
        None,
        None,
    )
}
