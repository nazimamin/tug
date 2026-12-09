//! Domain behavior tests: zero-spend quota probes, profile recheck plan-lapse
//! tracking, EWMA burn-rate learning, outside-proxy spend, 15-minute quota
//! series, per-window forecasts, fleet outage forecasts, and week-ahead
//! timelines.

use std::collections::BTreeMap;

use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AnthropicProbe, BoundBy, Bucket,
    BucketThresholds, BurnRateConfig, BurnRateLearner, BurnRateSlot, CodexBucketReading,
    CodexProbe, Command, Event, FIVE_HOUR_PERIOD_MS, FORECAST_HORIZON_MS, FleetAccount,
    MIN_HISTORY_MS, NewAccount, OUTSIDE_SPEND_SETTLE, OutsideSpendState, OutsideSpendTracker, Plan,
    Pool, ProbedBucket, ProbedQuota, ProbedResetCredits, ProbedScopedWeekly, Provider, QuotaSample,
    QuotaSeries, Record, Restored, SAMPLE_INTERVAL_MS, SERIES_MAX_AGE_MS, SERIES_MAX_SAMPLES,
    SampleReading, Saved, Settings, Spend, Text, Time, WEEKLY_PERIOD_MS, WindowForecastInput,
    apply, fleet_timeline, forecast_fleet, forecast_window, note_probed_quota, note_profile,
    note_readings, outside_spend_key,
};

use crate::support::{DAY, HOUR, MINUTE, NOW, account, get, id, model, pool, used, why};

fn time(ms: i64) -> Time {
    Time::from_millis(ms)
}

fn pool_with_account(provider: Provider, plan: Plan) -> Pool {
    let new = NewAccount::new(
        id(1),
        provider,
        AccountName::new("a1").unwrap(),
        AccountSettings::default(),
        plan,
    );
    let acct = Account::restore(new, false, Saved::default());
    Pool::new(
        Settings::default(),
        vec![acct],
        [Restored::default(); Provider::COUNT],
        NOW,
    )
    .unwrap()
    .0
}

fn sample_anthropic_probe() -> ProbedQuota {
    ProbedQuota::Anthropic(AnthropicProbe {
        five_hour: Some(ProbedBucket {
            used: Some(used(0.20)),
            resets_at: Some(NOW + 4 * HOUR),
        }),
        seven_day: Some(ProbedBucket {
            used: Some(used(0.45)),
            resets_at: Some(NOW + 5 * DAY),
        }),
        seven_day_sonnet: Some(ProbedBucket {
            used: Some(used(0.30)),
            resets_at: Some(NOW + 5 * DAY),
        }),
        seven_day_fable: None,
        scoped_weekly: vec![
            ProbedScopedWeekly {
                family: Text::new("sonnet").unwrap(),
                bucket: ProbedBucket {
                    used: Some(used(0.30)),
                    resets_at: Some(NOW + 5 * DAY),
                },
            },
            ProbedScopedWeekly {
                family: Text::new("opus").unwrap(),
                bucket: ProbedBucket {
                    used: Some(used(0.99)),
                    resets_at: Some(NOW + 3 * DAY),
                },
            },
        ],
        scoped_weekly_listed: true,
        session_listed: true,
        spend: Some(Spend {
            enabled: true,
            used_minor: Some(4237),
            limit_minor: Some(10_000),
            currency: Text::new("USD"),
            exponent: Some(2),
            user_disabled: false,
            disabled_reason: None,
        }),
        reset_credits: Some(ProbedResetCredits {
            available: 2,
            applicable: Some(1),
            expires_at: Some(NOW + 10 * DAY),
            fable: 1,
            fable_expires_at: Some(NOW + 20 * DAY),
        }),
    })
}

#[test]
fn anthropic_probe_updates_buckets_and_clears_omitted_families() {
    let a1 = account(1)
        .reading(Bucket::Fable, 0.99, NOW)
        .resets(Bucket::Fable, NOW + DAY);
    let mut pool = pool(vec![a1.build()]);
    let probe = sample_anthropic_probe();

    let outcome = note_probed_quota(&mut pool, id(1), &probe, NOW + MINUTE);
    let acct = get(&pool, 1);
    assert_eq!(
        acct.quota().five_hour().reading().unwrap().value(),
        used(0.20)
    );
    assert_eq!(acct.quota().weekly().reading().unwrap().value(), used(0.45));
    assert_eq!(acct.quota().sonnet().reading().unwrap().value(), used(0.30));
    assert!(acct.quota().fable().reading().is_none());
    assert!(
        outcome
            .changes
            .events
            .contains(&Event::FamilyQuotaConfirmed {
                account: id(1),
                bucket: Bucket::Fable,
            })
    );
    assert_eq!(acct.quota().reset_credits().unwrap().available, 2);
    assert_eq!(acct.quota().reset_credits().unwrap().fable, 1);
}

#[test]
fn anthropic_probe_enforces_scoped_weekly_and_announces_spend_once() {
    let mut pool = pool(vec![account(1).build()]);
    let probe = sample_anthropic_probe();
    let first = note_probed_quota(&mut pool, id(1), &probe, NOW + MINUTE);
    assert!(
        first
            .changes
            .events
            .contains(&Event::SpendEnabled { account: id(1) })
    );
    assert!(
        first
            .changes
            .events
            .contains(&Event::SpendStarted { account: id(1) })
    );

    // Dynamic `scoped_weekly["opus"]` gates Opus even though shared weekly is 0.45.
    let opus = model(tug_domain::Family::Opus);
    let haiku = model(tug_domain::Family::Haiku);
    assert!(why(&pool, 1, Some(&opus), None, NOW + MINUTE).is_some());
    assert!(why(&pool, 1, Some(&haiku), None, NOW + MINUTE).is_none());

    // Re-probing with spend still enabled & > 0 does not re-emit transitions.
    let again = note_probed_quota(&mut pool, id(1), &probe, NOW + 2 * MINUTE);
    assert!(
        !again
            .changes
            .events
            .iter()
            .any(|e| matches!(e, Event::SpendEnabled { .. } | Event::SpendStarted { .. }))
    );
}

#[test]
fn anthropic_probe_clears_5h_on_lifted_session_plan_only_when_session_unlisted() {
    let a1 = account(1)
        .reading(Bucket::FiveHour, 0.99, NOW)
        .resets(Bucket::FiveHour, NOW + 3 * HOUR);
    let mut pool = pool(vec![a1.build()]);

    // Partial reading naming session in limits[] must NOT clear 5h.
    let partial = ProbedQuota::Anthropic(AnthropicProbe {
        seven_day: Some(ProbedBucket {
            used: Some(used(0.2)),
            resets_at: Some(NOW + 5 * DAY),
        }),
        session_listed: true,
        ..AnthropicProbe::default()
    });
    let _ = note_probed_quota(&mut pool, id(1), &partial, NOW + MINUTE);
    assert!(get(&pool, 1).quota().five_hour().reading().is_some());

    // Weekly reading with session unlisted clears 5h and sets five_hour_stated = false.
    let lifted = ProbedQuota::Anthropic(AnthropicProbe {
        seven_day: Some(ProbedBucket {
            used: Some(used(0.2)),
            resets_at: Some(NOW + 5 * DAY),
        }),
        session_listed: false,
        ..AnthropicProbe::default()
    });
    let outcome = note_probed_quota(&mut pool, id(1), &lifted, NOW + 2 * MINUTE);
    assert!(get(&pool, 1).quota().five_hour().reading().is_none());
    assert_eq!(get(&pool, 1).quota().five_hour_stated(), Some(false));
    assert!(outcome.changes.unblocked.shared());
}

#[test]
fn codex_probe_updates_buckets_plan_and_reset_credits() {
    let mut pool = pool_with_account(Provider::Codex, Plan::default());
    let probe = ProbedQuota::Codex(CodexProbe {
        five_hour: Some(ProbedBucket {
            used: Some(used(0.25)),
            resets_at: Some(NOW + 4 * HOUR),
        }),
        seven_day: Some(ProbedBucket {
            used: Some(used(0.40)),
            resets_at: Some(NOW + 6 * DAY),
        }),
        model_buckets: vec![CodexBucketReading {
            slug: Text::new("bengalfox").unwrap(),
            name: Text::new("GPT-5.3-Codex-Spark").unwrap(),
            used: used(0.03),
            resets_at: Some(NOW + 6 * DAY),
        }],
        plan_type: Text::new("pro"),
        reset_credits: Some(ProbedResetCredits {
            available: 3,
            applicable: Some(0),
            expires_at: None,
            fable: 0,
            fable_expires_at: None,
        }),
    });

    let outcome = note_probed_quota(&mut pool, id(1), &probe, NOW + MINUTE);
    let acct = get(&pool, 1);
    assert_eq!(acct.plan().codex_plan_type().map(Text::as_str), Some("pro"));
    assert_eq!(acct.quota().codex_buckets().len(), 1);
    assert_eq!(acct.quota().codex_buckets()[0].slug().as_str(), "bengalfox");
    assert_eq!(acct.quota().reset_credits().unwrap().available, 3);
    assert_eq!(outcome.observations.len(), 1);
    assert!(!outcome.observations[0].for_burn_rate);
}

#[test]
fn note_readings_updates_codex_buckets_incrementally_without_clearing_siblings() {
    let mut pool = pool_with_account(Provider::Codex, Plan::default());
    let first = tug_domain::Readings {
        five_hour: tug_domain::Stated {
            used: Some(used(0.20)),
            resets_at: Some(NOW + 4 * HOUR),
            rejected: None,
        },
        weekly: tug_domain::Stated {
            used: Some(used(0.35)),
            resets_at: Some(NOW + 6 * DAY),
            rejected: None,
        },
        codex: Some(Box::new(tug_domain::CodexReadings {
            buckets: vec![CodexBucketReading {
                slug: Text::new("spark").unwrap(),
                name: Text::new("Spark").unwrap(),
                used: used(0.10),
                resets_at: Some(NOW + 6 * DAY),
            }],
            plan_type: Text::new("plus"),
            active_limit: None,
            family_rejected: false,
        })),
        ..tug_domain::Readings::default()
    };
    let _ = note_readings(&mut pool, id(1), &first, None, NOW + MINUTE);

    // A second incremental reading for another bucket preserves `spark` and the
    // existing five-hour window.
    let second = tug_domain::Readings {
        codex: Some(Box::new(tug_domain::CodexReadings {
            buckets: vec![CodexBucketReading {
                slug: Text::new("codex_pro").unwrap(),
                name: Text::new("Codex Pro").unwrap(),
                used: used(0.55),
                resets_at: Some(NOW + 5 * DAY),
            }],
            plan_type: None,
            active_limit: None,
            family_rejected: false,
        })),
        ..tug_domain::Readings::default()
    };
    let _ = note_readings(&mut pool, id(1), &second, None, NOW + 2 * MINUTE);

    let acct = get(&pool, 1);
    assert_eq!(
        acct.quota().five_hour().reading().unwrap().value(),
        used(0.20)
    );
    assert_eq!(acct.quota().weekly().reading().unwrap().value(), used(0.35));
    assert_eq!(acct.quota().codex_buckets().len(), 2);
    assert_eq!(
        acct.plan().codex_plan_type().map(Text::as_str),
        Some("plus")
    );
}

#[test]
fn profile_recheck_tracks_subscription_lost_and_clears_on_recovery() {
    let max_plan = Plan::new(
        Text::new("claude_max"),
        Text::new("default_claude_max_20x"),
        None,
        Some(true),
        Some(false),
    );
    let mut pool = pool_with_account(Provider::Anthropic, max_plan);
    let lapsed = Plan::new(
        Text::new("claude_max"),
        None,
        None,
        Some(false),
        Some(false),
    );

    let ch1 = note_profile(&mut pool, id(1), &lapsed, NOW + HOUR);
    let lost = get(&pool, 1).subscription_lost().unwrap();
    assert_eq!(lost.plan().as_str(), "Max");
    assert_eq!(lost.since(), NOW + HOUR);
    assert!(ch1.events.contains(&Event::SubscriptionLost {
        account: id(1),
        plan: Text::new("Max").unwrap(),
    }));
    assert!(why(&pool, 1, None, None, NOW + HOUR).is_none());

    // Second lapse check preserves original `since`.
    let ch2 = note_profile(&mut pool, id(1), &lapsed, NOW + 2 * HOUR);
    assert_eq!(
        get(&pool, 1).subscription_lost().unwrap().since(),
        NOW + HOUR
    );
    assert!(ch2.events.is_empty());

    // Recovery clears `subscription_lost`.
    let restored = Plan::new(None, None, None, Some(true), Some(false));
    let ch3 = note_profile(&mut pool, id(1), &restored, NOW + 3 * HOUR);
    assert!(get(&pool, 1).subscription_lost().is_none());
    assert!(ch3.events.contains(&Event::SubscriptionRestored {
        account: id(1),
        plan: Text::new("Max").unwrap(),
    }));
}

#[test]
fn relogin_clears_subscription_lost() {
    let max_plan = Plan::new(Text::new("claude_max"), None, None, Some(true), Some(false));
    let mut pool = pool_with_account(Provider::Anthropic, max_plan);
    let lapsed = Plan::new(
        Text::new("claude_max"),
        None,
        None,
        Some(false),
        Some(false),
    );
    let _ = note_profile(&mut pool, id(1), &lapsed, NOW + HOUR);
    assert!(get(&pool, 1).subscription_lost().is_some());

    let ch = apply(
        &mut pool,
        &Command::SignedIn {
            account: id(1),
            plan: Plan::default(),
        },
        NOW + 2 * HOUR,
    )
    .unwrap();
    assert!(get(&pool, 1).subscription_lost().is_none());
    assert!(ch.records.iter().any(|r| matches!(
        r,
        Record::SubscriptionLost { account, lost: None } if *account == id(1)
    )));
}

#[test]
fn burn_rate_learner_ewma_window_and_future_clamp_on_restore() {
    let mut learner = BurnRateLearner::new(BurnRateConfig::default());
    let a = id(1);
    let t0 = time(1_000_000);
    learner.observe(a, "unified7d", 0.10, t0);
    assert_eq!(learner.learned_rate(a, "unified7d"), None);
    // Reading inside 5m window does not close it yet.
    learner.observe(a, "unified7d", 0.12, time(1_000_000 + 2 * 60_000));
    assert_eq!(learner.learned_rate(a, "unified7d"), None);
    // At 5m, window closes: moved 0.05 over 300_000 ms.
    learner.observe(a, "unified7d", 0.15, time(1_000_000 + 5 * 60_000));
    let r1 = learner.learned_rate(a, "unified7d").unwrap();
    assert!((r1 - 0.05 / 300_000.0).abs() < 1e-12);
    // Another 5m flat stretch decays rate by (1 - 0.3).
    learner.observe(a, "unified7d", 0.15, time(1_000_000 + 10 * 60_000));
    let r2 = learner.learned_rate(a, "unified7d").unwrap();
    assert!((r2 - r1 * 0.7).abs() < 1e-12);

    // Future anchor/last timestamps clamp to `now` on restore.
    let mut restored = BurnRateLearner::default();
    restored.restore_slot(
        a,
        "unified7d".to_owned(),
        BurnRateSlot {
            burn_rate: Some(r2),
            last_u: Some(0.15),
            last_at: Some(time(9_999_999)),
            burn_anchor_u: Some(0.15),
            burn_anchor_at: Some(time(9_999_999)),
        },
        time(2_000_000),
    );
    assert_eq!(
        restored.last_reading_at(a, "unified7d"),
        Some(time(2_000_000))
    );
}

#[test]
fn outside_spend_tracker_measures_idle_rises_and_ignores_wobble() {
    assert_eq!(outside_spend_key("scoped:fable"), "unified7dFable");
    assert_eq!(outside_spend_key("scoped:sonnet"), "unified7dSonnet");
    assert_eq!(outside_spend_key("scoped:opus"), "scoped:opus");

    let mut t = OutsideSpendTracker::new();
    let a = id(1);
    let reset = time(100_000_000);
    t.observe(a, "unified7d", 0.30, Some(reset), time(1_000));
    assert_eq!(
        t.view(a, "unified7d", time(1_000)).state,
        OutsideSpendState::NotObserved
    );
    t.observe(a, "unified7d", 0.34, Some(reset), time(2_000));
    let v = t.view(a, "unified7d", time(2_000));
    assert_eq!(v.state, OutsideSpendState::Measured);
    assert!((v.share.unwrap() - 0.04).abs() < 1e-9);
    t.observe(a, "unified7d", 0.33, Some(reset), time(3_000));
    t.observe(a, "unified7d", 0.34, Some(reset), time(4_000));
    assert!((t.view(a, "unified7d", time(4_000)).share.unwrap() - 0.04).abs() < 1e-9);
}

#[test]
fn outside_spend_tracker_respects_settle_tail_and_restart_boundary() {
    let mut t = OutsideSpendTracker::new();
    let a = id(1);
    let reset = time(100_000_000);
    t.observe(a, "unified7d", 0.30, Some(reset), time(1_000));
    t.observe(a, "unified7d", 0.34, Some(reset), time(2_000));
    t.begin_activity(a);
    t.end_activity(a, time(5_000));
    t.observe(a, "unified7d", 0.50, Some(reset), time(6_000));
    assert!((t.view(a, "unified7d", time(6_000)).share.unwrap() - 0.04).abs() < 1e-9);

    let settled = 5_000 + i64::try_from(OUTSIDE_SPEND_SETTLE.as_millis()).unwrap() + 1;
    t.observe(a, "unified7d", 0.50, Some(reset), time(settled));
    t.observe(a, "unified7d", 0.53, Some(reset), time(settled + 1_000));
    assert!((t.view(a, "unified7d", time(settled + 1_000)).share.unwrap() - 0.07).abs() < 1e-9);

    let mut t2 = OutsideSpendTracker::new();
    for (bucket, slot) in t.export_account(a) {
        t2.restore_slot(a, bucket, slot, time(settled + 2_000));
    }
    t2.observe(a, "unified7d", 0.70, Some(reset), time(settled + 3_000));
    assert!(
        (t2.view(a, "unified7d", time(settled + 3_000))
            .share
            .unwrap()
            - 0.07)
            .abs()
            < 1e-9
    );
}

#[test]
fn quota_series_respects_interval_retention_cap_and_prune() {
    let mut series = QuotaSeries::new();
    let a = id(1);
    let b = id(2);
    let t0 = time(10_000_000);
    assert!(
        series
            .record(
                a,
                SampleReading {
                    weekly: Some(0.1),
                    ..Default::default()
                },
                t0
            )
            .is_some()
    );
    // Too soon (< 15m).
    assert!(
        series
            .record(
                a,
                SampleReading {
                    weekly: Some(0.2),
                    ..Default::default()
                },
                time(t0.as_millis() + SAMPLE_INTERVAL_MS - 1)
            )
            .is_none()
    );
    // At 15m -> recorded.
    assert!(
        series
            .record(
                a,
                SampleReading {
                    weekly: Some(0.2),
                    ..Default::default()
                },
                time(t0.as_millis() + SAMPLE_INTERVAL_MS)
            )
            .is_some()
    );
    // Future sample gets pruned; removed account `b` gets pruned.
    let _ = series.record(
        b,
        SampleReading {
            weekly: Some(0.5),
            ..Default::default()
        },
        t0,
    );
    let _ = series.record(
        a,
        SampleReading {
            weekly: Some(0.3),
            ..Default::default()
        },
        time(t0.as_millis() + 99 * SAMPLE_INTERVAL_MS),
    );
    let now = time(t0.as_millis() + SERIES_MAX_AGE_MS + 10);
    assert!(series.prune([a], now));
    assert!(series.samples(b).is_empty());
    // `t0` is past 7d so dropped; `t0 + 15m` stays; future sample dropped if > now (99*15m < 7d so it stayed).
    assert_eq!(series.samples(a).len(), 2);

    // Cap at 800 samples.
    let mut full = QuotaSeries::new();
    for i in 0..850_i64 {
        let _ = full.record(
            a,
            SampleReading {
                weekly: Some(0.1),
                ..Default::default()
            },
            time(i * SAMPLE_INTERVAL_MS),
        );
    }
    assert_eq!(full.samples(a).len(), SERIES_MAX_SAMPLES);
}

#[test]
fn window_forecast_projects_from_seen_at_and_bounds_by_horizon() {
    let now = time(100_000_000);
    let hour_ms = 3_600_000_i64;
    // 10%/hr from 50% at seen_at = now - 1h toward 90% => 4h from seen_at = now + 3h.
    let f = forecast_window(WindowForecastInput {
        utilization: Some(0.50),
        threshold: 0.90,
        rate_per_ms: Some(0.10 / (hour_ms as f64)),
        resets_at: Some(time(now.as_millis() + 24 * hour_ms)),
        seen_at: Some(time(now.as_millis() - hour_ms)),
        now,
    });
    assert!((f.rate_per_hour.unwrap() - 0.10).abs() < 1e-12);
    assert_eq!(
        f.reaches_threshold_at,
        Some(time(now.as_millis() + 3 * hour_ms))
    );

    // Past 14d horizon returns None.
    let slow = forecast_window(WindowForecastInput {
        utilization: Some(0.0),
        threshold: 0.98,
        rate_per_ms: Some(0.001 / (FORECAST_HORIZON_MS as f64)),
        resets_at: None,
        seen_at: Some(now),
        now,
    });
    assert_eq!(slow.reaches_threshold_at, None);
}

fn synthetic_history(
    now_ms: i64,
    hours: i64,
    weekly_per_hour: impl Fn(i64) -> f64,
    five_hour_per_hour: f64,
) -> Vec<QuotaSample> {
    let hour = 3_600_000_i64;
    let day = 24 * hour;
    let step = 15 * 60_000_i64;
    let weekly_start = now_ms - 8 * day;
    let five_start = now_ms - 100 * FIVE_HOUR_PERIOD_MS;
    let mut weekly = 0.0_f64;
    let mut weekly_reset = weekly_start + WEEKLY_PERIOD_MS;
    let mut out = Vec::new();
    let mut t = weekly_start;
    while t <= now_ms {
        if t > weekly_reset {
            weekly = 0.0;
            weekly_reset += WEEKLY_PERIOD_MS;
        }
        if t > weekly_start {
            weekly += weekly_per_hour(t - step) * 0.25;
        }
        if t >= now_ms - hours * hour {
            let periods = ((t - five_start) + FIVE_HOUR_PERIOD_MS - 1) / FIVE_HOUR_PERIOD_MS - 1;
            let window_start = five_start + periods * FIVE_HOUR_PERIOD_MS;
            out.push(QuotaSample {
                at: time(t),
                weekly: Some(weekly),
                weekly_resets_at: Some(time(weekly_reset)),
                five_hour: Some(five_hour_per_hour * ((t - window_start) as f64) / (hour as f64)),
                five_hour_resets_at: Some(time(window_start + FIVE_HOUR_PERIOD_MS)),
            });
        }
        t += step;
    }
    out
}

#[test]
fn fleet_forecast_and_timeline_match_single_account_math() {
    let now_ms: i64 = 1_799_859_600_000;
    let now = time(now_ms);
    let hour = 3_600_000_i64;
    let day = 24 * hour;
    let th = BTreeMap::from([(
        id(1),
        BucketThresholds {
            weekly: 0.98,
            five_hour: 0.98,
        },
    )]);

    assert_eq!(MIN_HISTORY_MS, 48 * hour);
    let short = BTreeMap::from([(id(1), synthetic_history(now_ms, 47, |_| 0.05, 0.0))]);
    let acct = [FleetAccount {
        id: id(1),
        weekly: Some(0.5),
        weekly_resets_at: Some(time(now_ms + 5 * day)),
        five_hour: None,
        five_hour_resets_at: None,
        weight: Some(5),
    }];
    assert!(forecast_fleet(&short, &acct, &th, now).is_none());

    let series = BTreeMap::from([(id(1), synthetic_history(now_ms, 72, |_| 0.01, 0.0))]);
    let acct_4d = [FleetAccount {
        id: id(1),
        weekly: Some(0.5),
        weekly_resets_at: Some(time(now_ms + 4 * day)),
        five_hour: None,
        five_hour_resets_at: None,
        weight: Some(5),
    }];
    let f = forecast_fleet(&series, &acct_4d, &th, now).unwrap();
    assert!((f.all_out_at.as_millis() - (now_ms + 48 * hour)).abs() <= 1_000);
    assert_eq!(f.first_back_at, Some(time(now_ms + 4 * day)));
    assert_eq!(f.bound_by, BoundBy::Weekly);
    assert!((f.rate_per_day - 0.24).abs() < 1e-9);

    let tl = fleet_timeline(&series, &acct_4d, &th, now, 1.0).unwrap();
    assert_eq!(tl.outages.len(), 1);
    assert!((tl.outages[0].from.as_millis() - (now_ms + 48 * hour)).abs() <= 1_000);
    assert_eq!(tl.outages[0].to, Some(time(now_ms + 4 * day)));
}

#[test]
fn fleet_forecast_weights_mixed_plans_proportionally() {
    let now_ms: i64 = 1_799_859_600_000;
    let now = time(now_ms);
    let hour = 3_600_000_i64;
    let day = 24 * hour;
    let a1 = AccountId::from(1);
    let a2 = AccountId::from(2);
    let two_series = BTreeMap::from([
        (a1, synthetic_history(now_ms, 72, |_| 0.01, 0.0)),
        (a2, synthetic_history(now_ms, 72, |_| 0.0, 0.0)),
    ]);
    let two_accts = [
        FleetAccount {
            id: a1,
            weekly: Some(0.5),
            weekly_resets_at: Some(time(now_ms + 6 * day)),
            five_hour: None,
            five_hour_resets_at: None,
            weight: Some(20),
        },
        FleetAccount {
            id: a2,
            weekly: Some(0.5),
            weekly_resets_at: Some(time(now_ms + 6 * day)),
            five_hour: None,
            five_hour_resets_at: None,
            weight: Some(5),
        },
    ];
    let two_th = BTreeMap::from([
        (
            a1,
            BucketThresholds {
                weekly: 0.98,
                five_hour: 0.98,
            },
        ),
        (
            a2,
            BucketThresholds {
                weekly: 0.98,
                five_hour: 0.98,
            },
        ),
    ]);
    let wf = forecast_fleet(&two_series, &two_accts, &two_th, now).unwrap();
    assert!((wf.all_out_at.as_millis() - (now_ms + 60 * hour)).abs() <= 1_000);
}
