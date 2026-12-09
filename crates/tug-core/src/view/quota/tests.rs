//! Tests of the plan-weighted quota summary.

use tug_domain::{
    AccountId, AccountName, AccountSettings, Health, NewAccount, Plan, Provider, Quota, Saved, Text,
};

use super::*;
use crate::testing::{HOUR, START, Setup, id, window};

/// Account `number`, named `name`, whose profile gave `rate_limit_tier`,
/// `seat_tier` and `organization_type`, with `quota` kept for it.
fn account(number: u64, name: &str, tiers: [Option<&str>; 3], quota: Quota) -> Account {
    let [rate_limit_tier, seat_tier, organization_type] =
        tiers.map(|tier| tier.and_then(Text::new));
    let plan = Plan::new(organization_type, rate_limit_tier, seat_tier, None, None);
    let new = NewAccount::new(
        id(number),
        Provider::Anthropic,
        AccountName::new(name).unwrap(),
        AccountSettings::default(),
        plan,
    );
    Account::restore(
        new,
        false,
        Saved::new(quota, Health::Ok, None, None, Vec::new()),
    )
}

fn rate(tier: &str) -> [Option<&str>; 3] {
    [Some(tier), None, None]
}

/// The summary of a core started with `accounts`.
fn summary(accounts: Vec<Account>) -> QuotaView {
    Setup::new("", accounts).start().core.quota().0
}

/// Each account's name and weight.
fn weights(view: &QuotaView) -> Vec<(&str, Option<u32>)> {
    view.accounts()
        .iter()
        .map(|found| (found.account().name().as_str(), found.weight()))
        .collect()
}

/// A bucket as its five values: used, remaining, reset, when read, and
/// whose reading it is.
fn values(bucket: Option<&QuotaBucket>) -> Option<(f64, f64, Option<Time>, Time, BucketSource)> {
    bucket.map(|found| {
        (
            found.used(),
            found.remaining(),
            found.resets_at(),
            found.seen_at(),
            found.source(),
        )
    })
}

/// The pool's figure for a bucket, as its seven values and its exempt pair.
type Figure = (
    f64,
    f64,
    f64,
    f64,
    f64,
    u32,
    Option<Time>,
    Option<u32>,
    Option<f64>,
);

fn figure(bucket: Option<&PoolBucket>) -> Option<Figure> {
    bucket.map(|found| {
        (
            found.capacity_weight(),
            found.used_weight(),
            found.remaining_weight(),
            found.used(),
            found.remaining(),
            found.known_accounts(),
            found.next_reset_at(),
            found.exempt_accounts(),
            found.exempt_weight(),
        )
    })
}

/// Computes per-account buckets (with Sonnet and Fable falling back to the
/// shared weekly reading when they have no dedicated reading) and aggregates
/// fleet totals weighted by each account's plan tier.
#[tokio::test(start_paused = true)]
async fn the_pools_quota_weighs_each_account_by_its_plan() {
    let pro_reset = START + HOUR;
    let max_reset = START + 2 * HOUR;
    let pro = Quota::default()
        .with_five_hour(window(0.2, pro_reset))
        .with_weekly(window(0.4, pro_reset));
    let max = Quota::default()
        .with_five_hour(window(0.8, max_reset))
        .with_weekly(window(0.2, max_reset))
        .with_fable(window(0.5, pro_reset));
    let unknown = Quota::default()
        .with_five_hour(window(0.0, pro_reset))
        .with_weekly(window(0.0, pro_reset));
    let view = summary(vec![
        account(1, "pro", rate("default_claude_ai"), pro),
        account(2, "max-5", rate("default_claude_max_x5"), max),
        account(3, "unknown", rate("default_heron"), unknown),
    ]);
    assert_eq!(
        weights(&view),
        [("pro", Some(1)), ("max-5", Some(5)), ("unknown", None)]
    );

    let pro = &view.accounts()[0];
    let own = BucketSource::Own;
    let weekly = BucketSource::Weekly;
    assert_eq!(
        BUCKETS.map(|bucket| values(pro.bucket(bucket))),
        [
            Some((0.2, 0.8, Some(pro_reset), START, own)),
            Some((0.4, 0.6, Some(pro_reset), START, own)),
            Some((0.4, 0.6, Some(pro_reset), START, weekly)),
            Some((0.4, 0.6, Some(pro_reset), START, weekly)),
        ]
    );
    let max = &view.accounts()[1];
    assert_eq!(
        values(max.bucket(Bucket::Sonnet)),
        Some((0.2, 0.8, Some(max_reset), START, weekly))
    );
    assert_eq!(
        values(max.bucket(Bucket::Fable)),
        Some((0.5, 0.5, Some(pro_reset), START, own))
    );

    let pool = view.pool();
    let next = Some(pro_reset);
    assert_eq!(
        figure(pool.bucket(Bucket::FiveHour)),
        Some((6.0, 4.2, 1.8, 0.7, 0.3, 2, next, Some(0), Some(0.0)))
    );
    let shared = Some((
        6.0,
        1.4,
        4.6,
        0.233_333_333_333,
        0.766_666_666_667,
        2,
        next,
        None,
        None,
    ));
    assert_eq!(figure(pool.bucket(Bucket::Weekly)), shared);
    assert_eq!(figure(pool.bucket(Bucket::Sonnet)), shared);
    assert_eq!(
        figure(pool.bucket(Bucket::Fable)),
        Some((
            6.0,
            2.9,
            3.1,
            0.483_333_333_333,
            0.516_666_666_667,
            2,
            next,
            None,
            None
        ))
    );
}

/// Accounts whose plan meters no five-hour window and that hold no five-hour
/// reading are omitted from the five-hour aggregate and counted as exempt,
/// while still joining the weekly totals. An account retaining an older
/// five-hour reading remains counted because that reading still gates it.
#[tokio::test(start_paused = true)]
async fn an_account_with_no_five_hour_window_is_counted_as_exempt() {
    let reset = START + 24 * HOUR;
    let metered_none = |weekly: f64| {
        Quota::default()
            .with_weekly(window(weekly, reset))
            .with_five_hour_stated(Some(false))
    };
    let view = summary(vec![
        account(1, "ultra", rate("default_claude_ultra"), metered_none(0.5)),
        account(
            2,
            "max-5",
            rate("default_claude_max_5x"),
            Quota::default()
                .with_five_hour(window(0.4, reset))
                .with_weekly(window(0.2, reset)),
        ),
    ]);
    assert_eq!(view.accounts()[0].bucket(Bucket::FiveHour), None);
    let five = view.pool().bucket(Bucket::FiveHour).unwrap();
    assert_eq!((five.known_accounts(), five.capacity_weight()), (1, 5.0));
    let weekly = view.pool().bucket(Bucket::Weekly).unwrap();
    assert_eq!(
        (
            weekly.known_accounts(),
            weekly.capacity_weight(),
            weekly.used_weight()
        ),
        (2, 25.0, 11.0)
    );

    let view = summary(vec![
        account(
            1,
            "ultra-1",
            rate("default_claude_max_20x"),
            metered_none(0.3),
        ),
        account(
            2,
            "ultra-2",
            rate("default_claude_ultra"),
            metered_none(0.3),
        ),
        account(
            3,
            "pro",
            rate("default_claude_ai"),
            Quota::default()
                .with_five_hour(window(0.95, reset))
                .with_weekly(window(0.5, reset))
                .with_five_hour_stated(Some(true)),
        ),
        account(4, "fresh", rate("default_claude_max_5x"), Quota::default()),
        account(
            5,
            "stale",
            rate("default_claude_max_5x"),
            Quota::default()
                .with_five_hour(window(0.5, reset))
                .with_weekly(window(0.1, reset))
                .with_five_hour_stated(Some(false)),
        ),
    ]);
    let stated: Vec<Option<bool>> = view
        .accounts()
        .iter()
        .map(|found| found.account().quota().five_hour_stated())
        .collect();
    assert_eq!(
        stated,
        [Some(false), Some(false), Some(true), None, Some(false)]
    );
    let five = view.pool().bucket(Bucket::FiveHour).unwrap();
    assert_eq!(
        (
            five.known_accounts(),
            five.capacity_weight(),
            five.exempt_accounts(),
            five.exempt_weight()
        ),
        (2, 6.0, Some(2), Some(40.0))
    );
    let weekly = view.pool().bucket(Bucket::Weekly).unwrap();
    assert_eq!(
        (weekly.exempt_accounts(), weekly.exempt_weight()),
        (None, None)
    );

    let only = summary(vec![account(
        1,
        "u",
        rate("default_claude_ultra"),
        metered_none(0.3),
    )]);
    assert_eq!(only.pool().bucket(Bucket::FiveHour), None);
    let stated = only.accounts()[0].account().quota().five_hour_stated();
    assert_eq!(stated, Some(false));
}

/// Supported subscription and Team seat tiers weigh 1, 5, and 20, while an
/// unrecognized tier is surfaced via `unknown_tiers()` and omitted from all
/// weighted totals.
#[tokio::test(start_paused = true)]
async fn an_unknown_tier_is_listed_and_left_out_of_every_total() {
    let reset = START + HOUR;
    let read = |used: f64| {
        Quota::default()
            .with_five_hour(window(used, reset))
            .with_weekly(window(used, reset))
    };
    let view = summary(vec![
        account(
            1,
            "pro",
            [Some("default_claude_ai"), None, Some("claude_pro")],
            read(0.2),
        ),
        account(2, "max-5", rate("default_claude_max_x5"), Quota::default()),
        account(
            3,
            "max-20",
            rate("default_claude_max_20x"),
            Quota::default(),
        ),
        account(
            4,
            "team-standard",
            [Some("default_raven"), Some("team_standard"), None],
            Quota::default(),
        ),
        account(
            5,
            "team-tier-1",
            [Some("default_raven"), Some("team_tier_1"), None],
            Quota::default(),
        ),
        account(
            6,
            "team-tier-2",
            [Some("default_raven"), Some("team_tier_2"), None],
            Quota::default(),
        ),
        account(
            7,
            "future-tier",
            [Some("default_heron"), Some("team_tier_9"), None],
            read(0.9),
        ),
    ]);
    assert_eq!(
        weights(&view),
        [
            ("pro", Some(1)),
            ("max-5", Some(5)),
            ("max-20", Some(20)),
            ("team-standard", Some(1)),
            ("team-tier-1", Some(5)),
            ("team-tier-2", Some(20)),
            ("future-tier", None),
        ]
    );
    let unknown: Vec<(AccountId, Option<&str>, Option<&str>)> = view
        .unknown_tiers()
        .map(|found| {
            let plan = found.account().plan();
            (
                found.account().id(),
                plan.rate_limit_tier().map(Text::as_str),
                plan.seat_tier().map(Text::as_str),
            )
        })
        .collect();
    assert_eq!(
        unknown,
        [(id(7), Some("default_heron"), Some("team_tier_9"))]
    );
    // Only Pro's reading is counted: future-tier's is left out.
    for bucket in [Bucket::FiveHour, Bucket::Weekly] {
        let found = view.pool().bucket(bucket).unwrap();
        assert_eq!(
            (
                found.known_accounts(),
                found.capacity_weight(),
                found.used()
            ),
            (1, 1.0, 0.2)
        );
    }
}
