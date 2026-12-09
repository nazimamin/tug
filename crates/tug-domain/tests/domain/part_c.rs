//! Domain tests: session distribution (`even`, `load`, `adaptive`, drain,
//! untagged round-robin), adaptive scoring (burndown & pressure,
//! `pressure_five_hour`, `five_hour_soft_margin`, `ConcurrencyLearner` AIMD,
//! `adaptive_stats`), `expiry_routing` (pressure banding, rollover preemption,
//! `#777` guards, `confirm_stay`, `rolled_off` hop exclusion, reclaim window
//! same-org vs cross-org), and `AffinitySnapshot` export/restore.

use std::collections::BTreeMap;
use std::time::Duration;

use tug_domain::{
    AbsentReason, AccountChoice, AccountId, AccountSettings, AdaptiveConfig, AdaptiveScoring,
    Admit, AffinityConversation, AffinityPin, AffinityReading, AffinityRoutedBucket, Answer,
    Attempt, BandAccount, BandDecision, Bucket, Command, ConcurrencyLearner, ConversationKey,
    DistributionMode, Event, ExpiryRoutingSettings, Family, Head, How, MessageId, Next, Outcome,
    PassthroughReason, Pool, Pressure, Provider, Quota, RateLimit, Readings, Reload, Request,
    RestartSetting, Rule, RuleEnd, RuleId, RuleScope, ScoreInput, SessionId, Settings, Stated,
    Text, Time, Used, WEEKLY_WINDOW_SECONDS, adaptive_stats, admit, apply, decide, decide_band,
    expiry_pressure, learn, pressure_of, pressure_rank, score_candidate,
};

use super::support::{DAY, HOUR, MINUTE, NOW, acct_with, id, model, pool_of, window};

fn conv_req(session: &str, family: Option<Family>) -> Request {
    let mut r = Request::new(Provider::Anthropic);
    r.model = family.map(model);
    r.conversation = Some(ConversationKey::new(
        SessionId::try_from(session).unwrap(),
        None,
    ));
    r.completion = true;
    r
}

fn untagged_req(family: Option<Family>) -> Request {
    let mut r = Request::new(Provider::Anthropic);
    r.model = family.map(model);
    r.completion = true;
    r
}

fn serve_ok(pool: &mut Pool, req: &Request, now: Time) -> (AccountId, How) {
    let mut attempt = Attempt::new(pool.settings());
    let (dec, _) = decide(pool, req, &mut attempt, now);
    let Answer::Serve(serve) = dec.answer else {
        panic!("expected Serve, got {:?}", dec.answer);
    };
    let (Admit::Go(sent), _) = admit(pool, req, &mut attempt, serve.account, now) else {
        panic!("expected Admit::Go");
    };
    let head = Head::Answered {
        status: 200,
        readings: Readings::default(),
    };
    let (next, _) = learn(pool, req, &mut attempt, Outcome::Head { sent, head }, now);
    if let Next::Relay(receipt) = next {
        let _ = learn(pool, req, &mut attempt, Outcome::Completed { receipt }, now);
    }
    (serve.account, serve.how)
}

#[test]
fn decide_band_handles_passthrough_tolerance_and_discovery() {
    let a1 = BandAccount {
        id: id(1),
        priority: 0,
        utilization: Some(0.2),
        reset_at: Some(NOW + DAY),
        limit: None,
    };
    let a2 = BandAccount {
        id: id(2),
        priority: 0,
        utilization: Some(0.2),
        reset_at: Some(NOW + 5 * DAY),
        limit: None,
    };
    let a3 = BandAccount {
        id: id(3),
        priority: 0,
        utilization: None,
        reset_at: None,
        limit: None,
    };
    let lower = BandAccount {
        id: id(4),
        priority: 1,
        utilization: Some(0.9),
        reset_at: Some(NOW + 6 * DAY),
        limit: None,
    };

    assert_eq!(
        decide_band(false, 1.5, &[a1, a2], NOW),
        BandDecision::Passthrough(PassthroughReason::Disabled)
    );
    assert_eq!(
        decide_band(true, 1.5, &[a1], NOW),
        BandDecision::Passthrough(PassthroughReason::SingleCandidate)
    );
    assert_eq!(
        decide_band(true, 1.5, &[a3, a3], NOW),
        BandDecision::Passthrough(PassthroughReason::NoKnownPressure)
    );

    // a1 has 5x the pressure of a2; with tolerance 1.5, a2 is banded out while
    // a3 (unbounded discovery) and lower (priority 1) are kept.
    let BandDecision::Banded { keep, floor } = decide_band(true, 1.5, &[a1, a2, a3, lower], NOW)
    else {
        panic!("expected Banded");
    };
    assert_eq!(keep, vec![id(1), id(3), id(4)]);
    let Pressure::Known(p1) = pressure_of(&a1, NOW) else {
        panic!("expected known pressure");
    };
    assert!((floor - p1 / 1.5).abs() < 1e-12);

    // NoReset produces a bounded lower_bound = spendable / WEEKLY_WINDOW_SECONDS.
    let clockless = BandAccount {
        id: id(5),
        priority: 0,
        utilization: Some(0.5),
        reset_at: None,
        limit: None,
    };
    let p = pressure_of(&clockless, NOW);
    assert_eq!(
        p,
        Pressure::Absent {
            reason: AbsentReason::NoReset,
            lower_bound: Some(0.5 / WEEKLY_WINDOW_SECONDS),
        }
    );
    assert!(pressure_rank(p) > f64::NEG_INFINITY);
}

#[test]
fn concurrency_learner_aimd_shrink_grow_and_restore() {
    let cfg = AdaptiveConfig::default();
    let mut learner = ConcurrencyLearner::new(cfg);
    assert_eq!(learner.cap(id(1)), cfg.initial_conc_cap);
    assert_eq!(learner.learned_cap(id(1)), None);

    // Throttle at load 4 -> EWMA toward 4 * conc_backoff_to, never upward.
    let cap = learner.note_throttled(id(1), 4.0).unwrap();
    let expected_cap = cfg.initial_conc_cap * (1.0 - cfg.conc_backoff)
        + (4.0 * cfg.conc_backoff_to) * cfg.conc_backoff;
    assert!((cap - expected_cap).abs() < 1e-9);
    assert_eq!(learner.learned_cap(id(1)), Some(cap));

    // Success below current cap does not grow cap.
    assert_eq!(learner.note_success(id(1), 1.0), None);

    // Success at or above cap grows toward (load + 1) by conc_growth.
    let grown = learner.note_success(id(1), cap + 1.0).unwrap();
    assert!(grown > cap);

    // Restore clamps values into [min_conc_cap, max_conc_cap].
    learner.restore(id(2), 999.0);
    assert_eq!(learner.cap(id(2)), cfg.max_conc_cap);
    learner.forget(id(1));
    assert_eq!(learner.learned_cap(id(1)), None);
}

#[test]
fn adaptive_scoring_scenario_a5_weights_and_congestion() {
    let cfg = AdaptiveConfig::default();
    // Scenario A5: 5x plan vs 20x plan at equal 40% utilization, zero load.
    // Remaining weighted credit: 5 * 0.58 = 2.9 vs 20 * 0.58 = 11.6 (max = 11.6).
    let small = score_candidate(
        &ScoreInput {
            utilization: Some(0.4),
            threshold: 0.98,
            capacity: Some(5.0),
            max_remaining: 11.6,
            reserve: 0.04,
            load: 0.0,
            conc_cap: 4.0,
            pressure: None,
            five_hour_factor: None,
        },
        &cfg,
        AdaptiveScoring::Burndown,
    );
    let large = score_candidate(
        &ScoreInput {
            utilization: Some(0.4),
            threshold: 0.98,
            capacity: Some(20.0),
            max_remaining: 11.6,
            reserve: 0.04,
            load: 0.0,
            conc_cap: 4.0,
            pressure: None,
            five_hour_factor: None,
        },
        &cfg,
        AdaptiveScoring::Burndown,
    );
    // Burndown concentrates onto the smaller remaining credit first (`1 - rem/max`).
    assert!(small.score > large.score);
    assert!(small.burn > large.burn);

    // Congestion discounts heavily loaded accounts.
    let busy = score_candidate(
        &ScoreInput {
            utilization: Some(0.4),
            threshold: 0.98,
            capacity: Some(5.0),
            max_remaining: 11.6,
            reserve: 0.04,
            load: 8.0,
            conc_cap: 4.0,
            pressure: None,
            five_hour_factor: None,
        },
        &cfg,
        AdaptiveScoring::Burndown,
    );
    assert!(busy.score < small.score);

    // Pressure scoring scales linearly with pressure and `five_hour_factor`.
    let high_p = score_candidate(
        &ScoreInput {
            utilization: Some(0.2),
            threshold: 0.98,
            capacity: None,
            max_remaining: 0.78,
            reserve: 0.04,
            load: 0.0,
            conc_cap: 4.0,
            pressure: Some(1e-5),
            five_hour_factor: Some(0.5),
        },
        &cfg,
        AdaptiveScoring::Pressure,
    );
    let full_5h = score_candidate(
        &ScoreInput {
            utilization: Some(0.2),
            threshold: 0.98,
            capacity: None,
            max_remaining: 0.78,
            reserve: 0.04,
            load: 0.0,
            conc_cap: 4.0,
            pressure: Some(1e-5),
            five_hour_factor: Some(1.0),
        },
        &cfg,
        AdaptiveScoring::Pressure,
    );
    assert!((high_p.score * 2.0 - full_5h.score).abs() < 1e-12);
}

#[test]
fn distribute_even_spreads_sessions_keeps_pins_and_round_robins_untagged() {
    let settings = Settings::default().with_distribute(DistributionMode::Even);
    let a1 = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default(),
    );
    let a2 = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default(),
    );
    let low = acct_with(
        3,
        Provider::Anthropic,
        AccountSettings::new(5, Default::default()),
        Quota::default(),
    );
    let mut pool = pool_of(settings, vec![a1, a2, low]);

    // First conversation lands on acct 1, second spreads to acct 2.
    let s1 = conv_req("sess-1", Some(Family::Opus));
    let s2 = conv_req("sess-2", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(1), How::Distributed));
    assert_eq!(
        serve_ok(&mut pool, &s2, NOW + MINUTE),
        (id(2), How::Distributed)
    );

    // Existing conversations stay pinned, including across model families.
    let s1_fable = conv_req("sess-1", Some(Family::Fable));
    assert_eq!(
        serve_ok(&mut pool, &s1_fable, NOW + 2 * MINUTE),
        (id(1), How::Distributed)
    );
    assert_eq!(
        serve_ok(&mut pool, &s2, NOW + 2 * MINUTE),
        (id(2), How::Distributed)
    );

    // Untagged requests round-robin within top priority tier (1, 2) and skip priority 5.
    let u = untagged_req(Some(Family::Opus));
    assert_eq!(
        serve_ok(&mut pool, &u, NOW + 3 * MINUTE),
        (id(1), How::Untagged)
    );
    assert_eq!(
        serve_ok(&mut pool, &u, NOW + 3 * MINUTE),
        (id(2), How::Untagged)
    );
    assert_eq!(
        serve_ok(&mut pool, &u, NOW + 3 * MINUTE),
        (id(1), How::Untagged)
    );
}

#[test]
fn distribute_load_uses_ten_minute_routed_request_counts() {
    let settings = Settings::default().with_distribute(DistributionMode::Load);
    let a1 = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default(),
    );
    let a2 = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default(),
    );
    let mut pool = pool_of(settings, vec![a1, a2]);

    let s1 = conv_req("sess-heavy", Some(Family::Opus));
    let s2 = conv_req("sess-light", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(1), How::Distributed));
    assert_eq!(
        serve_ok(&mut pool, &s2, NOW + MINUTE),
        (id(2), How::Distributed)
    );
    // Heavy session sends 5 more turns on acct 1; light session stays at 1 turn on acct 2.
    for i in 2..7 {
        assert_eq!(
            serve_ok(&mut pool, &s1, NOW + i * MINUTE),
            (id(1), How::Distributed)
        );
    }
    // Equal active-session counts (1 each), but acct 2 has fewer routed requests -> wins s3.
    let s3 = conv_req("sess-new", Some(Family::Opus));
    assert_eq!(
        serve_ok(&mut pool, &s3, NOW + 8 * MINUTE),
        (id(2), How::Distributed)
    );
}

#[test]
fn distribute_adaptive_pressure_respects_five_hour_soft_margin_and_zero_score_fallback() {
    let adaptive = AdaptiveConfig {
        scoring: AdaptiveScoring::Pressure,
        five_hour_soft_margin: 0.15,
        ..Default::default()
    };
    let settings = Settings::default()
        .with_distribute(DistributionMode::Adaptive)
        .with_adaptive(adaptive);

    // Account 1 has much higher weekly pressure (resets in 1d vs 5d), but its
    // 5h window is at 90% (>= 1.0 - 0.15 = 0.85), so five_hour_soft_margin holds
    // new placements off acct 1 onto acct 2.
    let q1 = Quota::default()
        .with_five_hour(window(0.90, NOW, Some(NOW + 2 * HOUR)))
        .with_weekly(window(0.10, NOW, Some(NOW + DAY)));
    let q2 = Quota::default()
        .with_five_hour(window(0.10, NOW, Some(NOW + 2 * HOUR)))
        .with_weekly(window(0.10, NOW, Some(NOW + 5 * DAY)));
    let mut pool = pool_of(
        settings,
        vec![
            acct_with(1, Provider::Anthropic, AccountSettings::default(), q1),
            acct_with(2, Provider::Anthropic, AccountSettings::default(), q2),
        ],
    );
    let s1 = conv_req("sess-soft", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(2), How::Distributed));

    // Zero-score fallback: when every account sits inside its burn reserve
    // (utilization 0.96, threshold 0.98, reserve >= 0.02 -> score 0), adaptive
    // still falls back to even rather than refusing the request.
    let mut pool2 = pool_of(
        Settings::default().with_distribute(DistributionMode::Adaptive),
        vec![
            acct_with(
                1,
                Provider::Anthropic,
                AccountSettings::default(),
                Quota::default().with_weekly(window(0.96, NOW, Some(NOW + 3 * DAY))),
            ),
            acct_with(
                2,
                Provider::Anthropic,
                AccountSettings::default(),
                Quota::default().with_weekly(window(0.96, NOW, Some(NOW + 4 * DAY))),
            ),
        ],
    );
    let s_fb = conv_req("sess-fallback", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool2, &s_fb, NOW), (id(1), How::Distributed));
    let stats = adaptive_stats(
        &pool2,
        Some(Provider::Anthropic),
        Some(&model(Family::Opus)),
        NOW,
    );
    assert_eq!(stats.len(), 2);
}

#[test]
fn turning_distribution_off_drains_existing_sessions_without_moving_them() {
    let settings = Settings::default().with_distribute(DistributionMode::Even);
    let mut pool = pool_of(
        settings,
        vec![
            acct_with(
                1,
                Provider::Anthropic,
                AccountSettings::default(),
                Quota::default(),
            ),
            acct_with(
                2,
                Provider::Anthropic,
                AccountSettings::default(),
                Quota::default(),
            ),
        ],
    );
    let s1 = conv_req("sess-1", Some(Family::Opus));
    let s2 = conv_req("sess-2", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(1), How::Distributed));
    assert_eq!(serve_ok(&mut pool, &s2, NOW), (id(2), How::Distributed));

    // Flip distribution off via Reload -> s1 & s2 enter draining.
    let off = Settings::default().with_distribute(DistributionMode::Off);
    let reload = Reload::new(&pool, off, |_| AccountSettings::default());
    let _ = apply(&mut pool, &Command::Reload(reload), NOW + MINUTE).unwrap();
    assert_eq!(pool.draining_count(NOW + MINUTE), 2);

    // Existing s2 stays on acct 2 as Draining; brand new s3 follows current (acct 1).
    assert_eq!(
        serve_ok(&mut pool, &s2, NOW + 2 * MINUTE),
        (id(2), How::Draining)
    );
    let s3 = conv_req("sess-3", Some(Family::Opus));
    assert_eq!(
        serve_ok(&mut pool, &s3, NOW + 2 * MINUTE),
        (id(1), How::Current)
    );

    // Releasing acct 2 drops s2 from draining; turning distribution on clears the rest.
    let _ = apply(
        &mut pool,
        &Command::Release { account: id(2) },
        NOW + 3 * MINUTE,
    )
    .unwrap();
    assert_eq!(pool.draining_count(NOW + 3 * MINUTE), 1);
    let on = Settings::default().with_distribute(DistributionMode::Even);
    let reload_on = Reload::new(&pool, on, |_| AccountSettings::default());
    let _ = apply(&mut pool, &Command::Reload(reload_on), NOW + 4 * MINUTE).unwrap();
    assert_eq!(pool.draining_count(NOW + 4 * MINUTE), 0);
}

#[test]
fn expiry_routing_ranks_by_pressure_and_rollover_preempts_with_rolled_off_guard() {
    let expiry = ExpiryRoutingSettings {
        enabled: true,
        tolerance: 1.5,
        preempt: true,
        reclaim_hours: 0.0,
        reclaim_across_organizations: false,
    };
    let settings = Settings::default()
        .with_expiry(expiry)
        .with_prefer_soonest_weekly_reset(false);
    // Account 1 resets in 1d with 80% left (highest pressure).
    // Account 2 resets in 2d with 80% left (pressure = 0.5x of acct 1 -> outside 1.5 band).
    // Account 3 resets in 3d with 80% left.
    let q1 = Quota::default().with_weekly(window(0.2, NOW, Some(NOW + DAY)));
    let q2 = Quota::default().with_weekly(window(0.2, NOW, Some(NOW + 2 * DAY)));
    let q3 = Quota::default().with_weekly(window(0.2, NOW, Some(NOW + 3 * DAY)));
    let mut pool = pool_of(
        settings,
        vec![
            acct_with(1, Provider::Anthropic, AccountSettings::default(), q1),
            acct_with(2, Provider::Anthropic, AccountSettings::default(), q2),
            acct_with(3, Provider::Anthropic, AccountSettings::default(), q3),
        ],
    );

    let p1 = expiry_pressure(pool.account(id(1)).unwrap(), None, None, NOW).unwrap();
    let p2 = expiry_pressure(pool.account(id(2)).unwrap(), None, None, NOW).unwrap();
    assert!(p1 > p2 * 1.9);

    // First request serves on acct 1 and rests its rollover standard at NOW +
    // 1d.
    let req = untagged_req(Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &req, NOW), (id(1), How::Current));

    // Simulate acct 1 rolling over to NOW + 8d via a 200 reply with new reset header.
    let mut attempt = Attempt::new(pool.settings());
    let (dec, _) = decide(&mut pool, &req, &mut attempt, NOW + HOUR);
    let Answer::Serve(s) = dec.answer else {
        panic!("expected serve");
    };
    assert_eq!(s.account, id(1));
    let (Admit::Go(sent), _) = admit(&mut pool, &req, &mut attempt, id(1), NOW + HOUR) else {
        panic!("expected admit");
    };
    let rolled_readings = Readings {
        weekly: Stated {
            used: Some(Used::new(0.05).unwrap()),
            resets_at: Some(NOW + 8 * DAY),
            rejected: None,
        },
        ..Readings::default()
    };
    let _ = learn(
        &mut pool,
        &req,
        &mut attempt,
        Outcome::Head {
            sent,
            head: Head::Answered {
                status: 200,
                readings: rolled_readings,
            },
        },
        NOW + HOUR,
    );

    // Next request sees acct 1 rolled over (> 1h jump) and preempts to acct 2!
    let mut attempt2 = Attempt::new(pool.settings());
    let (dec2, _) = decide(&mut pool, &req, &mut attempt2, NOW + 2 * HOUR);
    let Answer::Serve(s2) = dec2.answer else {
        panic!("expected serve");
    };
    assert_eq!(s2.account, id(2));
    assert_eq!(s2.how, How::Rollover);

    // If acct 2 answers with a per-minute 429, the detour MUST NOT bounce back
    // to rolled-off acct 1; it must pick acct 3 instead!
    let (Admit::Go(sent2), _) = admit(&mut pool, &req, &mut attempt2, id(2), NOW + 2 * HOUR) else {
        panic!("expected admit");
    };
    let rl = Head::RateLimited(RateLimit::Limited {
        readings: Readings::default(),
        retry_after: Some(5),
    });
    let (next, _) = learn(
        &mut pool,
        &req,
        &mut attempt2,
        Outcome::Head {
            sent: sent2,
            head: rl,
        },
        NOW + 2 * HOUR,
    );
    assert_eq!(next, Next::Choose { after: None });
    let (dec3, _) = decide(&mut pool, &req, &mut attempt2, NOW + 2 * HOUR);
    let Answer::Serve(s3) = dec3.answer else {
        panic!("expected detour serve");
    };
    assert_eq!(s3.account, id(3));
    assert_eq!(s3.how, How::Detour);
}

#[test]
fn reclaim_window_moves_same_org_pin_and_blocks_cross_org_unless_allowed() {
    let mut expiry = ExpiryRoutingSettings {
        enabled: true,
        tolerance: 1.5,
        preempt: true,
        reclaim_hours: 12.0,
        reclaim_across_organizations: false,
    };

    // Acct 1 resets in 6d (low pressure), acct 2 resets in 6h (inside 12h reclaim window).
    let q1 = Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 6 * DAY)));
    let q2 = Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 6 * HOUR)));
    let s1 = conv_req("sess-reclaim", Some(Family::Opus));
    let mut pool = pool_of(
        Settings::default().with_distribute(DistributionMode::Even),
        vec![
            acct_with(1, Provider::Anthropic, AccountSettings::default(), q1),
            acct_with(2, Provider::Anthropic, AccountSettings::default(), q2),
        ],
    );
    pool.set_account_org(id(1), Some(Text::new("org-a").unwrap()), None);
    pool.set_account_org(id(2), Some(Text::new("org-b").unwrap()), None);
    // Place an unrelated session on acct 2 first (soonest reset wins), so
    // sess-reclaim spreads onto acct 1.
    let s0 = conv_req("sess-other", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s0, NOW), (id(2), How::Distributed));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(1), How::Distributed));

    // Enable expiry + reclaim (same-org only): org-a != org-b, so pin stays on acct 1.
    let reload1 = Reload::new(
        &pool,
        Settings::default()
            .with_distribute(DistributionMode::Even)
            .with_expiry(expiry),
        |_| AccountSettings::default(),
    );
    let _ = apply(&mut pool, &Command::Reload(reload1), NOW + MINUTE).unwrap();
    assert_eq!(
        serve_ok(&mut pool, &s1, NOW + 2 * MINUTE),
        (id(1), How::Distributed)
    );

    // Put acct 2 into org-a: same-org reclaim moves sess-reclaim onto acct 2!
    pool.set_account_org(id(2), Some(Text::new("org-a").unwrap()), None);
    assert_eq!(
        serve_ok(&mut pool, &s1, NOW + 3 * MINUTE),
        (id(2), How::Reclaimed)
    );

    // Hard pin is never reclaimed even with reclaim_across_organizations = true.
    expiry.reclaim_across_organizations = true;
    let reload2 = Reload::new(
        &pool,
        Settings::default()
            .with_distribute(DistributionMode::Even)
            .with_expiry(expiry),
        |_| AccountSettings::default(),
    );
    let _ = apply(&mut pool, &Command::Reload(reload2), NOW + 4 * MINUTE).unwrap();
    let rule = Rule {
        id: RuleId::try_from("pin-sess-reclaim").unwrap(),
        scope: RuleScope::Session(SessionId::try_from("sess-reclaim").unwrap()),
        when: Default::default(),
        accounts: Some(AccountChoice::Only(vec![id(1)])),
        model: None,
        reserve: None,
        on_unavailable: None,
        bucket: None,
        ends: RuleEnd::Cleared,
        color: None,
        order: 0,
        created_at: NOW + 4 * MINUTE,
        last_seen_at: NOW + 4 * MINUTE,
    };
    let _ = apply(&mut pool, &Command::AddRule(rule), NOW + 4 * MINUTE).unwrap();
    assert_eq!(
        serve_ok(&mut pool, &s1, NOW + 5 * MINUTE),
        (id(1), How::Pinned)
    );
}

#[test]
fn affinity_snapshot_round_trips_and_clamps_future_timestamps() {
    let expiry = ExpiryRoutingSettings {
        enabled: true,
        tolerance: 1.5,
        preempt: true,
        reclaim_hours: 0.0,
        reclaim_across_organizations: false,
    };
    let settings = Settings::default()
        .with_distribute(DistributionMode::Load)
        .with_expiry(expiry);
    let q1 = Quota::default().with_weekly(window(0.2, NOW, Some(NOW + 2 * DAY)));
    let q2 = Quota::default().with_weekly(window(0.2, NOW, Some(NOW + 5 * DAY)));
    let mut pool = pool_of(
        settings,
        vec![
            acct_with(
                1,
                Provider::Anthropic,
                AccountSettings::default(),
                q1.clone(),
            ),
            acct_with(
                2,
                Provider::Anthropic,
                AccountSettings::default(),
                q2.clone(),
            ),
        ],
    );
    let s1 = conv_req("sess-persist", Some(Family::Opus));
    assert_eq!(serve_ok(&mut pool, &s1, NOW), (id(1), How::Distributed));

    let mut snap = pool.export_affinity(NOW + MINUTE);
    assert_eq!(snap.conversations.len(), 1);
    assert_eq!(snap.routed.len(), 1);

    // Inject a future timestamp and an unknown account entry to verify sanitization.
    snap.conversations.push(AffinityConversation {
        session: SessionId::try_from("sess-future").unwrap(),
        digest: None,
        last_seen: NOW + Duration::from_secs(9999),
        pins: vec![AffinityPin {
            bucket: Bucket::Weekly,
            account: id(2),
            provider: Provider::Anthropic,
            at: NOW + Duration::from_secs(9999),
            reading: Some(AffinityReading {
                windows: BTreeMap::from([("unified7d".to_owned(), NOW + 3 * DAY)]),
                handed_back: None,
                provider: Some(Provider::Anthropic),
            }),
        }],
        threads: vec![MessageId::try_from("msg_01").unwrap()],
    });
    snap.routed.push(AffinityRoutedBucket {
        minute: (NOW.as_millis() / 60_000) + 50,
        account: id(999),
        provider: Provider::Anthropic,
        count: 10,
    });

    // Restore into fresh pool with expiry.preempt = true.
    let mut restored = pool_of(
        settings,
        vec![
            acct_with(1, Provider::Anthropic, AccountSettings::default(), q1),
            acct_with(2, Provider::Anthropic, AccountSettings::default(), q2),
        ],
    );
    restored.restore_affinity(&snap, NOW + MINUTE);
    let k1 = ConversationKey::new(SessionId::try_from("sess-persist").unwrap(), None);
    let k2 = ConversationKey::new(SessionId::try_from("sess-future").unwrap(), None);
    assert_eq!(
        restored
            .conversations()
            .get(&k1)
            .and_then(|c| c.placement(Bucket::Weekly))
            .map(|p| p.account()),
        Some(id(1))
    );
    assert_eq!(
        restored
            .conversations()
            .get(&k2)
            .and_then(|c| c.placement(Bucket::Weekly))
            .map(|p| p.account()),
        Some(id(2))
    );
    // Clamped future last_seen <= restore `now` (NOW + MINUTE).
    assert!(restored.conversations().get(&k2).unwrap().last_seen() <= NOW + MINUTE);
}

#[test]
fn adaptive_config_validation_and_reload_restart_needed() {
    let bad = AdaptiveConfig {
        burn_alpha: 0.0,
        ..Default::default()
    };
    assert!(bad.validate().is_err());

    let bad_margin = AdaptiveConfig {
        five_hour_soft_margin: 1.1,
        ..Default::default()
    };
    assert!(bad_margin.validate().is_err());

    assert!(ExpiryRoutingSettings::new(true, f64::NAN, true, 0.0, false).is_err());

    let mut pool = pool_of(
        Settings::default(),
        vec![acct_with(
            1,
            Provider::Anthropic,
            AccountSettings::default(),
            Quota::default(),
        )],
    );
    let changed_adaptive = AdaptiveConfig {
        max_burn_boost: 0.75,
        ..Default::default()
    };
    let reload = Reload::new(
        &pool,
        Settings::default().with_adaptive(changed_adaptive),
        |_| AccountSettings::default(),
    );
    let changes = apply(&mut pool, &Command::Reload(reload), NOW + MINUTE).unwrap();
    assert!(changes.events.contains(&Event::RestartNeeded {
        setting: RestartSetting::Adaptive
    }));
    // Adaptive config stays at startup value until restart.
    assert_eq!(
        pool.settings().adaptive().max_burn_boost,
        AdaptiveConfig::default().max_burn_boost
    );
}
