//! Tests and snapshots for `tug probe` and `tug quota --forecast` / `--refresh`.

use std::collections::BTreeMap;

use tug_cli::Exit;
use tug_protocol::{
    AccountProbe, AccountQuota, AccountTimeline, AccountTimelineState, BoundBy, Bucket,
    BucketSource, Buckets, BusierTimeline, FleetForecast, FleetTimeline, Outage, OutsideSpend,
    OutsideSpendState, PoolBucket, PoolQuota, ProbeState, ProbeStatus, QuotaSummary, ResetCredits,
    SettingsChanged, Spend, SubscriptionLost, Tier, WindowForecast,
};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{DAY, HOUR, MINUTE, SPARE, WORK, at, plain_quota, reference, server, text};
use crate::snapshot::snapshot;
use crate::support::World;

fn sample_probe_status() -> ProbeStatus {
    ProbeStatus {
        enabled: true,
        interval_seconds: 300,
        running: false,
        last_run_started_at: Some(at(-2 * MINUTE - 2_000)),
        last_run_finished_at: Some(at(-2 * MINUTE)),
        next_run_at: Some(at(3 * MINUTE)),
        accounts: vec![
            AccountProbe {
                account: reference(WORK, "work"),
                status: ProbeState::Ok,
                last_probed_at: Some(at(-2 * MINUTE)),
                started_at: Some(at(-2 * MINUTE - 1_200)),
                duration_ms: Some(145),
                error: None,
            },
            AccountProbe {
                account: reference(SPARE, "spare"),
                status: ProbeState::Timeout,
                last_probed_at: None,
                started_at: Some(at(-2 * MINUTE - 10_000)),
                duration_ms: Some(10_000),
                error: Some(text("timed out")),
            },
        ],
    }
}

fn sample_forecast_quota() -> QuotaSummary {
    let mut forecast = BTreeMap::new();
    forecast.insert(
        "unified7d".to_owned(),
        WindowForecast {
            rate_per_hour: Some(0.024),
            threshold: 0.98,
            reaches_threshold_at: Some(at(4 * HOUR)),
            resets_at: Some(at(3 * DAY + 4 * HOUR)),
        },
    );
    let mut outside = BTreeMap::new();
    outside.insert(
        "unified7d".to_owned(),
        OutsideSpend {
            share: Some(0.12),
            state: OutsideSpendState::Measured,
            since: Some(at(-12 * HOUR)),
        },
    );
    let timeline_accounts = vec![AccountTimeline {
        account: reference(WORK, "work"),
        states: vec![
            AccountTimelineState {
                at: at(0),
                usable: true,
                bucket: None,
            },
            AccountTimelineState {
                at: at(4 * HOUR),
                usable: false,
                bucket: Some(BoundBy::Weekly),
            },
        ],
    }];
    QuotaSummary {
        accounts: vec![AccountQuota {
            tier: Tier {
                rate_limit_tier: Some(text("default_claude_max_20x")),
                seat_tier: None,
                weight: Some(20),
            },
            buckets: Buckets {
                five_hour: Some(Bucket {
                    used: 0.52,
                    remaining: 0.48,
                    resets_at: Some(at(2 * HOUR + 13 * MINUTE)),
                    seen_at: Some(at(-MINUTE)),
                    source: BucketSource::Own,
                }),
                weekly: Some(Bucket {
                    used: 0.885,
                    remaining: 0.115,
                    resets_at: Some(at(3 * DAY + 4 * HOUR)),
                    seen_at: Some(at(-MINUTE)),
                    source: BucketSource::Own,
                }),
                sonnet: Some(Bucket {
                    used: 0.22,
                    remaining: 0.78,
                    resets_at: Some(at(3 * DAY + 4 * HOUR)),
                    seen_at: Some(at(-MINUTE)),
                    source: BucketSource::Own,
                }),
                fable: None,
            },
            spend: Some(Spend {
                enabled: true,
                used_minor: Some(250),
                limit_minor: Some(5_000),
                currency: Some(text("USD")),
                exponent: Some(2),
                user_disabled: false,
                disabled_reason: None,
            }),
            reset_credits: Some(ResetCredits {
                available: 2,
                applicable: Some(2),
                expires_at: Some(at(10 * DAY)),
                fable: 1,
                fable_expires_at: Some(at(5 * DAY)),
                seen_at: at(-MINUTE),
            }),
            subscription_lost: Some(SubscriptionLost {
                plan: text("Max"),
                since: at(-HOUR),
            }),
            outside_spend: outside,
            forecast,
            ..plain_quota(WORK, "work")
        }],
        pool: PoolQuota {
            five_hour: Some(PoolBucket {
                capacity_weight: 20.0,
                used_weight: 10.4,
                remaining_weight: 9.6,
                used: 0.52,
                remaining: 0.48,
                known_accounts: 1,
                next_reset_at: Some(at(2 * HOUR + 13 * MINUTE)),
                exempt_accounts: Some(0),
                exempt_weight: Some(0.0),
            }),
            weekly: Some(PoolBucket {
                capacity_weight: 20.0,
                used_weight: 17.7,
                remaining_weight: 2.3,
                used: 0.885,
                remaining: 0.115,
                known_accounts: 1,
                next_reset_at: Some(at(3 * DAY + 4 * HOUR)),
                exempt_accounts: None,
                exempt_weight: None,
            }),
            sonnet: None,
            fable: None,
        },
        unknown_tiers: Vec::new(),
        fleet_forecast: Some(FleetForecast {
            all_out_at: at(4 * HOUR),
            first_back_at: Some(at(3 * DAY + 4 * HOUR)),
            bound_by: BoundBy::Weekly,
            rate_per_day: 0.42,
        }),
        fleet_timeline: Some(FleetTimeline {
            from: at(0),
            to: at(7 * DAY),
            accounts: timeline_accounts,
            outages: vec![Outage {
                from: at(4 * HOUR),
                to: Some(at(3 * DAY + 4 * HOUR)),
            }],
            busier: BusierTimeline {
                load_factor: 1.25,
                outages: vec![Outage {
                    from: at(3 * HOUR),
                    to: Some(at(3 * DAY + 4 * HOUR)),
                }],
            },
        }),
        last_event: text("7f3a09c2:4830"),
    }
}

#[tokio::test]
async fn probe_show_now_set_and_usage_errors() {
    let world = World::new();
    let status = sample_probe_status();
    let mut srv = server();
    srv.probe = Some(status.clone());
    let mut edited_settings = settings();
    edited_settings.pool.quota_probe_seconds = 300;
    let changed = SettingsChanged {
        settings: edited_settings,
        dropped: Vec::new(),
        accounts: Vec::new(),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("POST /v1/probe", &status)
            .json("PATCH /v1/settings", &changed),
    );

    let show = world.run(&["probe"]).await;
    assert_eq!(show.exit, Exit::SUCCESS);
    snapshot("probe.txt", &show.out);

    let show_json = world.run(&["probe", "--json"]).await;
    assert_eq!(show_json.exit, Exit::SUCCESS);
    snapshot("probe.json", &show_json.out);

    let now = world.run(&["probe", "now"]).await;
    assert_eq!(now.exit, Exit::SUCCESS);
    assert_eq!(now.out, show.out);

    let set = world.run(&["probe", "300"]).await;
    assert_eq!(set.exit, Exit::SUCCESS);
    assert!(set.out.contains("5m (300s)"), "{}", set.out);

    let off = world.run(&["probe", "off"]).await;
    assert_eq!(off.exit, Exit::SUCCESS);
    assert!(off.out.contains("disabled"), "{}", off.out);

    let bad_range = world.run(&["probe", "15"]).await;
    assert_eq!(bad_range.exit, Exit::USAGE);
    assert!(
        bad_range.err.iter().any(|l| l.contains("out of range")),
        "{:?}",
        bad_range.err
    );

    let bad_word = world.run(&["probe", "fast"]).await;
    assert_eq!(bad_word.exit, Exit::USAGE);

    assert!(fake.sent().routes.iter().any(|r| r == "POST /v1/probe"));
}

#[tokio::test]
async fn probe_set_works_offline_by_editing_config_file() {
    let world = World::new();
    let set = world.run(&["probe", "180"]).await;
    assert_eq!(set.exit, Exit::SUCCESS);
    assert!(set.out.contains("3m (180s)"), "{}", set.out);

    let show = world.run(&["probe"]).await;
    assert_eq!(show.exit, Exit::SUCCESS);
    assert!(show.out.contains("every 3m (180s)"), "{}", show.out);
    assert!(show.out.contains("server not running"), "{}", show.out);
}

#[tokio::test]
async fn quota_forecast_and_refresh_snapshot() {
    let world = World::new();
    let status = sample_probe_status();
    let summary = sample_forecast_quota();
    let fake = world.serve(
        Replies::new()
            .json("POST /v1/probe", &status)
            .json("GET /v1/quota", &summary),
    );

    let ran = world.run(&["quota", "--refresh", "--forecast"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    snapshot("quota-forecast.txt", &ran.out);

    assert_eq!(fake.sent().routes, ["POST /v1/probe", "GET /v1/quota"]);
}
