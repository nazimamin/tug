//! Domain tests: `ends_at` ranking deadline, `max_usage` & `max_spend` hard
//! caps (including advisor caps in both modes, hard pins, probes,
//! post-admission recheck, 7d capped family hold), two-tier extra-usage
//! fallback (`free` before `paid`, episodes, sweep, cursor unstranding),
//! `pool_quota_readings`, and `compact_before_switch`.

use std::time::Duration;

use tug_domain::{
    AccountCaps, AccountChoice, AccountSettings, AccountThresholds, Admit, AdvisorEligibility,
    Answer, Attempt, Bucket, CAPPED_FAMILY_HOLD, Cap, CapOverrides, Command, CompactAsks,
    CompactBlock, CompactDecisionReason, CompactSettings, ConversationKey, Current, Event,
    FallbackTier, Family, How, MaxSpend, Provider, Quota, Reason, Request, Rule, RuleEnd, RuleId,
    RuleScope, SessionId, Settings, Spend, SwitchWindow, Text, Thresholds, admit, advance, apply,
    decide, decide_compact_before_switch, fallback_tier, on_extra_usage, pool_quota_readings,
    prompt_too_long_counts, why_not,
};

use super::support::{DAY, HOUR, MINUTE, NOW, acct_with, id, model, pool_of, ratio, window};

fn req(model_family: Option<Family>, advisor: Option<Family>) -> Request {
    let mut r = Request::new(Provider::Anthropic);
    r.model = model_family.map(model);
    r.advisor = advisor.map(model);
    r.completion = true;
    r
}

fn spend(
    enabled: bool,
    used_minor: Option<i64>,
    limit_minor: Option<i64>,
    exp: Option<i32>,
) -> Spend {
    Spend {
        enabled,
        used_minor,
        limit_minor,
        currency: Some(Text::new("USD").unwrap()),
        exponent: exp,
        user_disabled: false,
        disabled_reason: None,
    }
}

#[test]
fn ends_at_ranks_soonest_deadline_without_affecting_availability() {
    // Account 1 resets in 5d, ends in 2d -> effective deadline 2d.
    // Account 2 resets in 3d, no ends_at -> effective deadline 3d.
    // Account 1 should rank first.
    let q1 = Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 5 * DAY)));
    let q2 = Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 3 * DAY)));
    let a1 = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default().with_ends_at(Some(NOW + 2 * DAY)),
        q1,
    );
    let a2 = acct_with(2, Provider::Anthropic, AccountSettings::default(), q2);
    let pool = pool_of(Settings::default(), vec![a2, a1]);
    assert_eq!(pool.current(Provider::Anthropic), Current::Auto(id(1)));

    // Unknown weekly reset + ends_at > 7d ahead does NOT outrank or beat
    // another account with unknown reset, whereas ends_at < 7d DOES give a
    // known deadline (which sorts after unknown reset, before a later reset).
    let q_unknown = Quota::default();
    let q_five = Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 5 * DAY)));
    let ending_in_3d = acct_with(
        3,
        Provider::Anthropic,
        AccountSettings::default().with_ends_at(Some(NOW + 3 * DAY)),
        q_unknown.clone(),
    );
    let resets_in_5d = acct_with(4, Provider::Anthropic, AccountSettings::default(), q_five);
    let pool2 = pool_of(Settings::default(), vec![resets_in_5d, ending_in_3d]);
    assert_eq!(pool2.current(Provider::Anthropic), Current::Auto(id(3)));

    // Passed ends_at has zero effect on availability OR ranking.
    let past = acct_with(
        5,
        Provider::Anthropic,
        AccountSettings::default().with_ends_at(Some(NOW - HOUR)),
        Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 6 * DAY))),
    );
    let sooner = acct_with(
        6,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default().with_weekly(window(0.1, NOW, Some(NOW + 2 * DAY))),
    );
    let pool3 = pool_of(Settings::default(), vec![past, sooner]);
    assert_eq!(
        why_not(&pool3, pool3.account(id(5)).unwrap(), None, None, NOW),
        None
    );
    assert_eq!(pool3.current(Provider::Anthropic), Current::Auto(id(6)));
}

#[test]
fn max_usage_caps_zero_shared_family_over_one_pins_probes_and_admit() {
    // Cap of 0 stops immediately even with no reading.
    let zero_cap = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default().with_max_usage(AccountCaps::All(Cap::new(0.0).unwrap())),
        Quota::default(),
    );
    let pool = pool_of(Settings::default(), vec![zero_cap]);
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        Some(Reason::Capped)
    );

    // Shared weekly cap blocks family models too; Fable cap blocks Fable only.
    let caps = AccountCaps::Some(CapOverrides::new(
        None,
        None,
        Some(Cap::new(0.6).unwrap()),
        Some(Cap::new(0.4).unwrap()),
        None,
    ));
    let q_fable_only = Quota::default()
        .with_weekly(window(0.3, NOW, Some(NOW + 4 * DAY)))
        .with_fable(window(0.45, NOW, Some(NOW + 4 * DAY)));
    let a_fable = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::default().with_max_usage(caps),
        q_fable_only,
    );
    let p_fable = pool_of(Settings::default(), vec![a_fable]);
    assert_eq!(
        why_not(
            &p_fable,
            p_fable.account(id(2)).unwrap(),
            Some(&model(Family::Fable)),
            None,
            NOW
        ),
        Some(Reason::Capped)
    );
    assert_eq!(
        why_not(
            &p_fable,
            p_fable.account(id(2)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        None
    );

    // Over-1.0 cap allows overage up to cap and blocks at cap.
    let over_cap = AccountCaps::All(Cap::new(1.5).unwrap());
    let a_over = acct_with(
        3,
        Provider::Anthropic,
        AccountSettings::default()
            .with_max_usage(over_cap)
            .with_allow_extra_usage(true),
        Quota::default()
            .with_five_hour(window(1.2, NOW, Some(NOW + HOUR)))
            .with_weekly(window(1.5, NOW, Some(NOW + DAY))),
    );
    let p_over = pool_of(Settings::default(), vec![a_over]);
    assert_eq!(
        why_not(
            &p_over,
            p_over.account(id(3)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        Some(Reason::Capped)
    );

    // Recheck probe MUST NOT override max_usage cap.
    let mut p_probe = pool_of(
        Settings::default(),
        vec![acct_with(
            4,
            Provider::Anthropic,
            AccountSettings::default().with_max_usage(AccountCaps::All(Cap::new(0.5).unwrap())),
            Quota::default().with_weekly(window(0.55, NOW, Some(NOW + 2 * DAY))),
        )],
    );
    let mut attempt = Attempt::new(p_probe.settings());
    let (dec, _) = decide(
        &mut p_probe,
        &req(Some(Family::Opus), None),
        &mut attempt,
        NOW + 5 * MINUTE,
    );
    assert!(
        matches!(dec.answer, Answer::Refuse(_)),
        "probe must not bypass cap: {:?}",
        dec.answer
    );

    // Hard pin MUST NOT bypass max_usage cap (`pinBars`).
    let mut p_pin = pool_of(
        Settings::default(),
        vec![acct_with(
            5,
            Provider::Anthropic,
            AccountSettings::default().with_max_usage(AccountCaps::All(Cap::new(0.5).unwrap())),
            Quota::default().with_weekly(window(0.55, NOW, Some(NOW + 2 * DAY))),
        )],
    );
    let sess = SessionId::try_from("sess-pin").unwrap();
    let rule = Rule {
        id: RuleId::try_from("pin-1").unwrap(),
        scope: RuleScope::Session(sess.clone()),
        when: tug_domain::When::default(),
        accounts: Some(AccountChoice::Only(vec![id(5)])),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: None,
        ends: RuleEnd::SessionEnd,
        color: None,
        order: 0,
        created_at: NOW,
        last_seen_at: NOW,
    };
    let _ = apply(&mut p_pin, &Command::AddRule(rule), NOW).unwrap();
    let mut pinned_req = req(Some(Family::Opus), None);
    pinned_req.conversation = Some(ConversationKey::new(sess, None));
    let mut pin_attempt = Attempt::new(p_pin.settings());
    let (pin_dec, _) = decide(&mut p_pin, &pinned_req, &mut pin_attempt, NOW);
    assert!(
        matches!(pin_dec.answer, Answer::Refuse(_)),
        "hard pin must refuse when capped"
    );

    // Post-admission recheck (`admit`) rejects an account that became capped.
    let (admit_ans, _) = admit(
        &mut p_probe,
        &req(Some(Family::Opus), None),
        &mut attempt,
        id(4),
        NOW,
    );
    assert_eq!(admit_ans, Admit::Choose);
}

#[test]
fn capped_family_reading_holds_for_seven_days_instead_of_thirty_minutes() {
    let caps = AccountCaps::Some(CapOverrides::new(
        None,
        None,
        None,
        Some(Cap::new(0.5).unwrap()),
        None,
    ));
    let mut p = pool_of(
        Settings::default(),
        vec![acct_with(
            1,
            Provider::Anthropic,
            AccountSettings::default().with_max_usage(caps),
            Quota::default().with_fable(window(0.99, NOW, None)),
        )],
    );
    // Past normal 30-minute staleness -> still held because capped.
    let c1 = advance(&mut p, NOW + 2 * HOUR);
    assert!(c1.events.is_empty());
    assert!(
        p.account(id(1))
            .unwrap()
            .quota()
            .fable()
            .reading()
            .is_some()
    );

    // After 7d CAPPED_FAMILY_HOLD with no reset -> finally clears.
    let c2 = advance(&mut p, NOW + CAPPED_FAMILY_HOLD);
    assert!(c2.events.contains(&Event::ReadingStale {
        account: id(1),
        bucket: Bucket::Fable,
    }));
}

#[test]
fn advisor_cap_binds_in_both_strict_and_prefer_modes() {
    let fable_cap = AccountCaps::Some(CapOverrides::new(
        None,
        None,
        None,
        Some(Cap::new(0.5).unwrap()),
        None,
    ));
    let make_accounts = || {
        vec![
            // Account 1: priority 0, Fable capped at 0.5
            acct_with(
                1,
                Provider::Anthropic,
                AccountSettings::new(0, AccountThresholds::Inherit).with_max_usage(fable_cap),
                Quota::default().with_fable(window(0.6, NOW, Some(NOW + 3 * DAY))),
            ),
            // Account 2: priority 1, uncapped
            acct_with(
                2,
                Provider::Anthropic,
                AccountSettings::new(1, AccountThresholds::Inherit),
                Quota::default(),
            ),
        ]
    };
    for mode in [AdvisorEligibility::Strict, AdvisorEligibility::Prefer] {
        let mut p = pool_of(Settings::default().with_advisor(mode), make_accounts());
        let mut attempt = Attempt::new(p.settings());
        let (dec, _) = decide(
            &mut p,
            &req(Some(Family::Opus), Some(Family::Fable)),
            &mut attempt,
            NOW,
        );
        let Answer::Serve(serve) = dec.answer else {
            panic!("expected Serve(2) in {mode:?}, got {:?}", dec.answer);
        };
        assert_eq!(
            serve.account,
            id(2),
            "mode {mode:?} must skip advisor-capped acct 1"
        );
    }
    // Check reason directly: AdvisorCapped when executor passes and advisor family capped.
    let p = pool_of(Settings::default(), make_accounts());
    assert_eq!(
        why_not(
            &p,
            p.account(id(1)).unwrap(),
            Some(&model(Family::Opus)),
            Some(&model(Family::Fable)),
            NOW
        ),
        Some(Reason::AdvisorCapped)
    );
}

#[test]
fn max_spend_allows_provably_free_quota_and_blocks_overage_or_unknown() {
    // Reached $10 cap ($12 spent), 5h=0.4 and 7d=0.5 -> provably free -> ALLOWED!
    let free_q = Quota::default()
        .with_five_hour(window(0.4, NOW, Some(NOW + HOUR)))
        .with_weekly(window(0.5, NOW, Some(NOW + DAY)))
        .with_spend(Some(spend(true, Some(1200), Some(5000), Some(2))));
    let a_free = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default().with_max_spend(Some(MaxSpend::new(10.0).unwrap())),
        free_q,
    );
    let p = pool_of(Settings::default(), vec![a_free]);
    assert_eq!(
        why_not(
            &p,
            p.account(id(1)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        None
    );

    // Same spend cap reached, but 5h unknown (and not stated absent) -> SpendCapped!
    let unknown_q = Quota::default()
        .with_weekly(window(0.5, NOW, Some(NOW + DAY)))
        .with_spend(Some(spend(true, Some(1200), Some(5000), Some(2))));
    let a_unk = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::default().with_max_spend(Some(MaxSpend::new(10.0).unwrap())),
        unknown_q,
    );
    let p_unk = pool_of(Settings::default(), vec![a_unk]);
    assert_eq!(
        why_not(
            &p_unk,
            p_unk.account(id(2)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        Some(Reason::SpendCapped)
    );

    // Plan explicitly states no 5h window (`five_hour_stated = Some(false)`) and 7d < 1.0 -> ALLOWED!
    let team_q = Quota::default()
        .with_five_hour_stated(Some(false))
        .with_weekly(window(0.5, NOW, Some(NOW + DAY)))
        .with_spend(Some(spend(true, Some(1200), Some(5000), Some(2))));
    let a_team = acct_with(
        3,
        Provider::Anthropic,
        AccountSettings::default().with_max_spend(Some(MaxSpend::new(10.0).unwrap())),
        team_q,
    );
    let p_team = pool_of(Settings::default(), vec![a_team]);
    assert_eq!(
        why_not(
            &p_team,
            p_team.account(id(3)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        None
    );

    // Cap of 0 with used_minor == 0 -> NOT reached yet (not one cent spent).
    let zero_spent = Quota::default()
        .with_five_hour(window(1.0, NOW, Some(NOW + HOUR)))
        .with_weekly(window(1.0, NOW, Some(NOW + DAY)))
        .with_spend(Some(spend(true, Some(0), Some(5000), Some(2))));
    let a_zero = acct_with(
        4,
        Provider::Anthropic,
        AccountSettings::default().with_max_spend(Some(MaxSpend::new(0.0).unwrap())),
        zero_spent,
    );
    let p_zero = pool_of(Settings::default(), vec![a_zero]);
    assert_eq!(
        why_not(
            &p_zero,
            p_zero.account(id(4)).unwrap(),
            Some(&model(Family::Opus)),
            None,
            NOW
        ),
        Some(Reason::Quota)
    );
}

#[test]
fn extra_usage_fallback_picks_free_before_paid() {
    let settings =
        Settings::default().with_thresholds(Thresholds::new(ratio(0.85), None, None, None, None));
    let a_free = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::new(1, AccountThresholds::Inherit),
        Quota::default()
            .with_five_hour(window(0.90, NOW, Some(NOW + HOUR)))
            .with_weekly(window(0.50, NOW, Some(NOW + DAY))),
    );
    let a_paid = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::new(0, AccountThresholds::Inherit).with_allow_extra_usage(true),
        Quota::default()
            .with_five_hour(window(1.0, NOW, Some(NOW + HOUR)))
            .with_weekly(window(0.60, NOW, Some(NOW + DAY)))
            .with_spend(Some(spend(true, Some(100), Some(5000), Some(2)))),
    );
    let mut pool = pool_of(settings, vec![a_free, a_paid]);
    assert_eq!(
        fallback_tier(&pool, pool.account(id(1)).unwrap(), None, None, NOW),
        Some(FallbackTier::Free)
    );
    assert_eq!(
        fallback_tier(&pool, pool.account(id(2)).unwrap(), None, None, NOW),
        Some(FallbackTier::Paid)
    );

    let mut a = Attempt::new(pool.settings());
    let _ = decide(&mut pool, &req(Some(Family::Opus), None), &mut a, NOW);

    let mut a2 = Attempt::new(pool.settings());
    let (dec_free, ev_free) = decide(
        &mut pool,
        &req(Some(Family::Opus), None),
        &mut a2,
        NOW + Duration::from_secs(5),
    );
    let Answer::Serve(serve) = dec_free.answer else {
        panic!("expected free fallback, got {:?}", dec_free.answer);
    };
    assert_eq!(serve.account, id(1), "free headroom must beat paid overage");
    assert_eq!(serve.how, How::ExtraUsage);
    assert!(ev_free.events.iter().any(|e| matches!(e, Event::ExtraUsageEntered { account, tier: FallbackTier::Free, .. } if *account == id(1))));
    assert!(!on_extra_usage(&pool, id(1)));
    assert!(!on_extra_usage(&pool, id(2)));
}

#[test]
fn extra_usage_paid_tracks_episode_and_sweeps_on_recovery() {
    let settings =
        Settings::default().with_thresholds(Thresholds::new(ratio(0.85), None, None, None, None));
    let mut pool_paid = pool_of(
        settings,
        vec![
            acct_with(
                1,
                Provider::Anthropic,
                AccountSettings::new(1, AccountThresholds::Inherit),
                Quota::default()
                    .with_five_hour(window(1.0, NOW, Some(NOW + HOUR)))
                    .with_weekly(window(1.0, NOW, Some(NOW + DAY))),
            ),
            acct_with(
                2,
                Provider::Anthropic,
                AccountSettings::new(0, AccountThresholds::Inherit).with_allow_extra_usage(true),
                Quota::default()
                    .with_five_hour(window(1.0, NOW, Some(NOW + HOUR)))
                    .with_weekly(window(0.60, NOW, Some(NOW + DAY)))
                    .with_spend(Some(spend(true, Some(100), Some(5000), Some(2)))),
            ),
        ],
    );
    let mut a0 = Attempt::new(pool_paid.settings());
    let _ = decide(&mut pool_paid, &req(Some(Family::Opus), None), &mut a0, NOW);
    let mut a_paid_req = Attempt::new(pool_paid.settings());
    let (dec_paid, ev_paid) = decide(
        &mut pool_paid,
        &req(Some(Family::Opus), None),
        &mut a_paid_req,
        NOW + Duration::from_secs(5),
    );
    let Answer::Serve(serve) = dec_paid.answer else {
        panic!(
            "expected paid fallback on account 2, got {:?}",
            dec_paid.answer
        );
    };
    assert_eq!(serve.account, id(2));
    assert_eq!(serve.how, How::ExtraUsage);
    assert!(ev_paid.events.iter().any(|e| matches!(e, Event::ExtraUsageEntered { account, tier: FallbackTier::Paid, .. } if *account == id(2))));
    assert!(on_extra_usage(&pool_paid, id(2)));

    let _ = advance(&mut pool_paid, NOW + HOUR + Duration::from_secs(1));
    let swept = pool_paid.sweep_fallback(NOW + HOUR + Duration::from_secs(1));
    assert!(swept.events.iter().any(|e| matches!(e, Event::ExtraUsageLeft { account, tier: FallbackTier::Paid, .. } if *account == id(2))));
    assert!(!on_extra_usage(&pool_paid, id(2)));
}

#[test]
fn pool_quota_readings_returns_lowest_across_candidates_and_none_when_last() {
    let a1 = acct_with(
        1,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default()
            .with_five_hour(window(0.90, NOW, Some(NOW + HOUR)))
            .with_weekly(window(0.70, NOW, Some(NOW + 2 * DAY))),
    );
    let a2 = acct_with(
        2,
        Provider::Anthropic,
        AccountSettings::default(),
        Quota::default()
            .with_five_hour(window(0.20, NOW, Some(NOW + 3 * HOUR)))
            .with_weekly(window(0.80, NOW, Some(NOW + 5 * DAY))),
    );
    let p = pool_of(Settings::default(), vec![a1, a2]);
    let readings = pool_quota_readings(&p, id(1), Provider::Anthropic, None, None, NOW).unwrap();
    assert_eq!(readings.five_hour.unwrap().utilization, 0.20);
    assert_eq!(readings.five_hour.unwrap().resets_at, NOW + 3 * HOUR);
    assert_eq!(readings.weekly.unwrap().utilization, 0.70);
    assert_eq!(readings.weekly.unwrap().resets_at, NOW + 2 * DAY);
    assert!(readings.fable.is_none());

    // Single eligible account -> returns None so client receives real warnings.
    let single = pool_of(Settings::default(), vec![p.account(id(1)).unwrap().clone()]);
    assert!(pool_quota_readings(&single, id(1), Provider::Anthropic, None, None, NOW).is_none());
}

#[test]
fn compact_before_switch_token_counts_and_at_threshold() {
    assert_eq!(prompt_too_long_counts(400_000), (100_000, 99_000));
    assert_eq!(prompt_too_long_counts(400_001), (100_001, 100_000));
    assert_eq!(prompt_too_long_counts(1), (2, 1));

    let settings = CompactSettings::enabled_defaults();
    let asks = CompactAsks::default();
    let at_thresh = [
        SwitchWindow {
            bucket: Bucket::FiveHour,
            utilization: Some(0.95),
            threshold: 0.98,
        },
        SwitchWindow {
            bucket: Bucket::Weekly,
            utilization: Some(0.98),
            threshold: 0.98,
        },
    ];
    let d = decide_compact_before_switch(
        &settings,
        600_000,
        Some("s2:conv1"),
        Some("s2"),
        &at_thresh,
        &asks,
        NOW,
    );
    assert!(!d.ask);
    assert_eq!(d.reason, CompactDecisionReason::AtThreshold);
}

#[test]
fn compact_before_switch_cooldowns_and_session_growth() {
    let settings = CompactSettings::enabled_defaults();
    let mut asks = CompactAsks::default();
    let near = [
        SwitchWindow {
            bucket: Bucket::FiveHour,
            utilization: Some(0.95),
            threshold: 0.98,
        },
        SwitchWindow {
            bucket: Bucket::Weekly,
            utilization: Some(0.40),
            threshold: 0.98,
        },
    ];
    let d1 = decide_compact_before_switch(
        &settings,
        500_000,
        Some("s1:conv1"),
        Some("s1"),
        &near,
        &asks,
        NOW,
    );
    assert!(d1.ask);
    assert_eq!(d1.reason, CompactDecisionReason::NearThreshold);

    asks.record(
        "s1:conv1".to_owned(),
        "s1".to_owned(),
        500_000,
        settings.cooldown(),
        NOW,
    );
    assert_eq!(asks.asked(), 1);
    let d2 = decide_compact_before_switch(
        &settings,
        600_000,
        Some("s1:conv1"),
        Some("s1"),
        &near,
        &asks,
        NOW + MINUTE,
    );
    assert_eq!(
        d2.reason,
        CompactDecisionReason::Blocked(CompactBlock::ConversationCooldown)
    );

    let d3 = decide_compact_before_switch(
        &settings,
        600_000,
        Some("s1:conv2"),
        Some("s1"),
        &near,
        &asks,
        NOW + MINUTE,
    );
    assert_eq!(
        d3.reason,
        CompactDecisionReason::Blocked(CompactBlock::SessionGap)
    );

    let d4 = decide_compact_before_switch(
        &settings,
        450_000,
        Some("s1:conv2"),
        Some("s1"),
        &near,
        &asks,
        NOW + 3 * MINUTE,
    );
    assert_eq!(
        d4.reason,
        CompactDecisionReason::Blocked(CompactBlock::SessionSmaller)
    );

    let d5 = decide_compact_before_switch(
        &settings,
        500_000,
        Some("s1:conv2"),
        Some("s1"),
        &near,
        &asks,
        NOW + 3 * MINUTE,
    );
    assert!(d5.ask);
}
