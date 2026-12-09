//! Pure domain behavior tests
//! - Session move advice (all 11 reasons in strict precedence, pool wiring,
//!   cooldowns, context recording, Stop-hook once-only transitions)
//! - Claude banked resets (auto grant selection, weekly parked limits, fleet
//!   holds, block clearing)
//! - Codex reset credits & policy (weekly exhaustion, min_days_to_reset,
//!   max_share cohort before-redemption sizing, max_per_day 24h auto-only,
//!   expiry override, resettable candidates, keep-warm eligibility).

use std::time::Duration;

use tug_domain::{
    AccountChoice, AccountName, AccountSettings, AccountThresholds, AdviceDecision, AdviceReason,
    AdviceSnapshot, AdviceVia, Attempt, Bucket, CLAUDE_SUCCESS_HOLD_MS, CREDIT_EXPIRY_WINDOW_MS,
    ClaudeGrantType, ClaudeResetGrant, ClaudeResetStatus, CodexRedeemPolicy, CodexRedeemRecord,
    CodexResetCredit, Command, DistributionMode, ExpiryRoutingSettings, Family, Health, NewAccount,
    NoticeState, OnUnavailable, Plan, Provider, Quota, Request, Role, Rule, RuleEnd, RuleId,
    RuleScope, Saved, Seen, SessionAdviceConfig, SessionId, Settings, StopHookAction, Text, Thread,
    Time, Used, Verdict, When, Window, apply, choose_auto_claude_grant, claude_blocked_until,
    claude_fleet_hold_until, clear_reset_block, close, codex_armed_members, codex_by_exhaustion,
    codex_daily_cap_verdict, codex_min_days_reason, codex_redeem_preconditions, codex_reset_cohort,
    codex_share_cap_verdict, codex_should_redeem_reset, codex_weekly_exhausted, decide,
    decide_advice, note_context, open, resettable_accounts, session_advice, set_claude_reset_hold,
    stop_hook_transition, warm_applicable, warm_skip_reason, weekly_parked_limits,
};

use super::support::{DAY, HOUR, MINUTE, NOW, SECOND, account, id, model, pool_on};

fn name(raw: &str) -> AccountName {
    AccountName::new(raw).unwrap()
}

fn sid(raw: &str) -> SessionId {
    SessionId::try_from(raw).unwrap()
}

fn codex_account(
    n: u64,
    used_weekly: Option<f64>,
    weekly_reset: Option<Time>,
    auto_redeem: bool,
) -> tug_domain::Account {
    let reading = used_weekly.map(|v| Seen::new(Used::new(v).unwrap(), NOW));
    let quota = Quota::default().with_weekly(Window::new(reading, weekly_reset));
    let saved = Saved::new(quota, Health::Ok, None, None, Vec::new());
    let settings = AccountSettings::default().with_auto_redeem_reset(auto_redeem);
    let new = NewAccount::new(
        id(n),
        Provider::Codex,
        name(&format!("codex-{n}")),
        settings,
        Plan::codex(Some(Text::new("pro").unwrap())),
    );
    tug_domain::Account::restore(new, false, saved)
}

fn grant(
    gid: &str,
    grant_type: ClaudeGrantType,
    clears: &[&str],
    resets_left: u32,
    ends_at: Option<Time>,
) -> ClaudeResetGrant {
    ClaudeResetGrant {
        id: gid.to_owned(),
        label: None,
        resets_left,
        resets_total: Some(resets_left),
        clears: clears.iter().map(|s| (*s).to_owned()).collect(),
        usable_now: true,
        paused: false,
        starts_at: None,
        ends_at,
        grant_type: Some(grant_type),
        gives_back_weekly: grant_type != ClaudeGrantType::Session,
        use_requires_limit: Some(true),
        unavailable_reason: None,
    }
}

fn base_advice_snapshot() -> AdviceSnapshot {
    AdviceSnapshot {
        now: NOW,
        enabled: true,
        max_context_tokens: 150_000,
        expiry_on: true,
        account: Some(name("acct-a")),
        via: Some(AdviceVia::Affinity),
        context: Some(40_000),
        current_available: true,
        router_moves: false,
        in_band: false,
        destination: Some((id(2), name("acct-b"))),
        cooldown_until: None,
    }
}

#[test]
fn advice_precedence_covers_all_eleven_reasons() {
    let base = base_advice_snapshot();
    let cases = [
        (
            AdviceSnapshot {
                enabled: false,
                account: None,
                ..base.clone()
            },
            AdviceReason::Disabled,
            None,
        ),
        (
            AdviceSnapshot {
                account: None,
                ..base.clone()
            },
            AdviceReason::UnknownSession,
            None,
        ),
        (
            AdviceSnapshot {
                via: Some(AdviceVia::Manual),
                current_available: false,
                expiry_on: false,
                cooldown_until: Some(NOW + HOUR),
                context: Some(500_000),
                ..base.clone()
            },
            AdviceReason::PinnedUnavailable,
            Some(id(2)),
        ),
        (
            AdviceSnapshot {
                expiry_on: false,
                ..base.clone()
            },
            AdviceReason::ExpiryRoutingOff,
            None,
        ),
        (
            AdviceSnapshot {
                cooldown_until: Some(NOW + HOUR),
                ..base.clone()
            },
            AdviceReason::Cooldown,
            None,
        ),
        (
            AdviceSnapshot {
                context: Some(150_001),
                ..base.clone()
            },
            AdviceReason::ContextOverCeiling,
            None,
        ),
        (
            AdviceSnapshot {
                context: Some(150_000),
                ..base.clone()
            },
            AdviceReason::OutOfBand,
            Some(id(2)),
        ),
        (
            AdviceSnapshot {
                current_available: false,
                ..base.clone()
            },
            AdviceReason::CurrentUnavailable,
            None,
        ),
        (
            AdviceSnapshot {
                router_moves: true,
                ..base.clone()
            },
            AdviceReason::RouterMoves,
            None,
        ),
        (
            AdviceSnapshot {
                in_band: true,
                ..base.clone()
            },
            AdviceReason::InBand,
            None,
        ),
        (
            AdviceSnapshot {
                destination: None,
                ..base.clone()
            },
            AdviceReason::NoDestination,
            None,
        ),
        (base, AdviceReason::OutOfBand, Some(id(2))),
    ];
    let got: Vec<_> = cases
        .iter()
        .map(|(snap, _, _)| {
            let AdviceDecision {
                reason,
                recommendation,
            } = decide_advice(snap);
            (reason, recommendation.map(|r| r.to_id))
        })
        .collect();
    let expected: Vec<_> = cases.iter().map(|(_, r, to)| (*r, *to)).collect();
    assert_eq!(got, expected);
}

fn advice_pool_and_pinned_session() -> (tug_domain::Pool, SessionId, tug_domain::ConversationKey) {
    let expiry = ExpiryRoutingSettings::new(true, 1.5, true, 0.0, false).unwrap();
    let advice_cfg = SessionAdviceConfig::new(true, 150_000, 60, true).unwrap();
    let settings = Settings::default()
        .with_distribute(DistributionMode::Even)
        .with_expiry(expiry)
        .with_session_advice(advice_cfg);
    let a1 = account(1)
        .reading(Bucket::Weekly, 0.10, NOW)
        .resets(Bucket::Weekly, NOW + 6 * DAY)
        .build();
    let a2 = account(2)
        .reading(Bucket::Weekly, 0.10, NOW)
        .resets(Bucket::Weekly, NOW + 6 * HOUR)
        .build();
    let mut pool = pool_on(settings, tug_domain::Current::Auto(id(1)), vec![a1, a2]);
    let s = sid("sess-advice-1");
    let key = open(&mut pool, &s, &Thread::None, None, NOW);
    let mut req = tug_domain::Request::new(Provider::Anthropic);
    req.model = Some(model(Family::Opus));
    req.conversation = Some(key.clone());
    req.role = Role::Main;
    let pin = Rule {
        id: RuleId::try_from("pin-1").unwrap(),
        scope: RuleScope::Session(s.clone()),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![id(1)])),
        model: None,
        reserve: None,
        bucket: None,
        color: None,
        on_unavailable: Some(OnUnavailable::Fail),
        ends: RuleEnd::Cleared,
        created_at: NOW,
        last_seen_at: NOW,
        order: 0,
    };
    let _ = apply(&mut pool, &Command::AddRule(pin), NOW).unwrap();
    let mut attempt = Attempt::new(pool.settings());
    let _ = decide(&mut pool, &req, &mut attempt, NOW);
    note_context(&mut pool, &key, Bucket::Weekly, 50_000, NOW);
    note_context(&mut pool, &key, Bucket::Weekly, 0, NOW);
    close(&mut pool, &key, NOW);
    (pool, s, key)
}

#[test]
fn session_advice_cooldown_context_and_stop_hook_transitions() {
    let (mut pool, s, key) = advice_pool_and_pinned_session();
    assert_eq!(
        pool.conversations()
            .get(&key)
            .unwrap()
            .context(Bucket::Weekly),
        Some(50_000)
    );

    let during_cd = session_advice(&pool, &s, NOW + 10 * MINUTE);
    assert_eq!(
        (during_cd.reason, during_cd.via),
        (AdviceReason::Cooldown, Some(AdviceVia::Manual))
    );

    let after_cd = session_advice(&pool, &s, NOW + 61 * MINUTE);
    assert_eq!(
        (
            after_cd.reason,
            after_cd.recommendation.as_ref().map(|r| r.to_id)
        ),
        (AdviceReason::OutOfBand, Some(id(2)))
    );

    let (act1, st1) = stop_hook_transition(&after_cd, &NoticeState::default());
    let (act2, st2) = stop_hook_transition(&after_cd, &st1);
    assert!(matches!(
        act1,
        StopHookAction::OutOfBand { block: true, .. }
    ));
    assert_eq!(
        (act2, st1.out_of_band, st2.out_of_band),
        (StopHookAction::None, true, true)
    );

    assert!(pool.note_advice_cooldown(&s, NOW + 62 * MINUTE));
    let declined = session_advice(&pool, &s, NOW + 63 * MINUTE);
    let (act3, st3) = stop_hook_transition(&declined, &st2);
    assert_eq!(
        (declined.reason, act3, st3.out_of_band),
        (AdviceReason::Cooldown, StopHookAction::None, false)
    );
}

#[test]
fn claude_auto_grant_prefers_fable_then_session_then_weekly_and_soonest_expiry() {
    let base_grants = vec![
        grant(
            "weekly-late",
            ClaudeGrantType::Weekly,
            &["seven_day"],
            2,
            Some(NOW + 10 * DAY),
        ),
        grant(
            "weekly-soon",
            ClaudeGrantType::Weekly,
            &["seven_day"],
            1,
            Some(NOW + 2 * DAY),
        ),
        grant(
            "session-1",
            ClaudeGrantType::Session,
            &["five_hour"],
            1,
            Some(NOW + 5 * DAY),
        ),
        grant(
            "fable-1",
            ClaudeGrantType::Weekly,
            &["seven_day_overage_included"],
            1,
            Some(NOW + 9 * DAY),
        ),
    ];
    let pick = |exhausted: &[&str]| {
        let status = ClaudeResetStatus {
            eligible: true,
            ineligible_reason: None,
            at_limit: !exhausted.is_empty(),
            exhausted: exhausted.iter().map(|s| (*s).to_owned()).collect(),
            next_grant_id: Some("weekly-soon".to_owned()),
            cooldown_until: None,
            weekly_resets_at: None,
            grants: base_grants.clone(),
        };
        choose_auto_claude_grant(&status, NOW).map(|g| g.id.clone())
    };

    assert_eq!(
        [
            pick(&[]),
            pick(&["seven_day"]),
            pick(&["seven_day_overage_included"]),
            pick(&["seven_day", "seven_day_overage_included"]),
        ],
        [
            Some("fable-1".to_owned()),
            Some("weekly-soon".to_owned()),
            Some("fable-1".to_owned()),
            None,
        ]
    );
}

#[test]
fn claude_weekly_parked_limits_hold_and_block_clearing() {
    let fable = model(Family::Fable);
    let opus = model(Family::Opus);
    let a1 = account(1)
        .reading(Bucket::FiveHour, 0.99, NOW)
        .resets(Bucket::FiveHour, NOW + HOUR)
        .reading(Bucket::Weekly, 0.99, NOW)
        .resets(Bucket::Weekly, NOW + 2 * DAY)
        .reading(Bucket::Fable, 0.99, NOW)
        .verdict(Verdict::Rejected, NOW)
        .health(Health::Resting {
            until: NOW + HOUR,
            since: NOW,
        })
        .build();
    let mut pool = pool_on(
        Settings::default(),
        tug_domain::Current::Auto(id(1)),
        vec![a1],
    );

    let parked = weekly_parked_limits(&pool, pool.account(id(1)).unwrap(), Some(&fable), NOW)
        .expect("weekly parked");
    assert_eq!(
        (parked.unknown, parked.limits),
        (
            None,
            vec![
                "seven_day".to_owned(),
                "seven_day_overage_included".to_owned()
            ]
        )
    );

    let req = Request {
        provider: Provider::Anthropic,
        model: Some(opus.clone()),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: Role::Main,
        completion: true,
    };
    let hold_until = NOW + Duration::from_millis(CLAUDE_SUCCESS_HOLD_MS as u64);
    let ch = set_claude_reset_hold(&mut pool, id(1), hold_until);
    assert_eq!(
        (
            ch.records.len(),
            claude_fleet_hold_until(&pool, Some(NOW + 10 * MINUTE), NOW),
            claude_blocked_until(&pool, pool.account(id(1)).unwrap(), Some(&opus), NOW),
            resettable_accounts(&pool, &req, &[], NOW),
        ),
        (
            1,
            Some(hold_until),
            (NOW + 2 * DAY).as_millis(),
            vec![id(1)]
        )
    );

    let cleared = clear_reset_block(&mut pool, id(1));
    let acct = pool.account(id(1)).unwrap();
    assert_eq!(
        (
            !cleared.records.is_empty(),
            acct.health().clone(),
            acct.quota().verdict(),
            acct.quota().five_hour().reading().is_some(),
            acct.quota().weekly().reading().is_some(),
        ),
        (true, Health::Ok, None, true, true)
    );
}

fn codex_policy_pool() -> (tug_domain::Pool, CodexRedeemPolicy) {
    let policy = CodexRedeemPolicy::new(2.0, 0.5, 1).unwrap();
    let settings = Settings::default()
        .with_auto_redeem_resets(true)
        .with_codex_redeem_policy(policy);
    let reset_a = NOW + 4 * DAY;
    let reset_b = NOW + 4 * DAY + 2 * HOUR;
    let pool = pool_on(
        settings,
        tug_domain::Current::Auto(id(1)),
        vec![
            codex_account(1, Some(1.0), Some(reset_a), true),
            codex_account(2, Some(1.0), Some(reset_b), true),
            codex_account(3, Some(1.0), Some(reset_a), false),
        ],
    );
    (pool, policy)
}

#[test]
fn codex_reset_policy_cohort_share_and_daily_cap() {
    let (pool, policy) = codex_policy_pool();
    let acct1 = pool.account(id(1)).unwrap();
    let acct2 = pool.account(id(2)).unwrap();
    let members = codex_armed_members(&pool);
    assert_eq!(
        (
            members.len(),
            codex_weekly_exhausted(acct1, NOW),
            codex_min_days_reason(acct1, 2.0, NOW).is_none(),
            codex_min_days_reason(acct1, 5.0, NOW).is_some(),
            codex_by_exhaustion(acct2, 1, acct1, 0),
        ),
        (2, true, true, true, std::cmp::Ordering::Less)
    );

    let empty: Vec<CodexRedeemRecord> = Vec::new();
    let cohort = codex_reset_cohort(acct2).expect("cohort");
    let manual_ledger = vec![CodexRedeemRecord {
        account: id(2),
        at: NOW - HOUR,
        cohort: Some(cohort),
        manual: true,
    }];
    let auto_ledger = vec![CodexRedeemRecord {
        account: id(2),
        at: NOW - HOUR,
        cohort: Some(cohort),
        manual: false,
    }];
    let share_ok = codex_share_cap_verdict(acct1, &members, &empty, policy.max_share, NOW);
    let share_blocked =
        codex_share_cap_verdict(acct1, &members, &manual_ledger, policy.max_share, NOW);
    let daily_manual = codex_daily_cap_verdict(&manual_ledger, policy.max_per_day, NOW);
    let daily_auto = codex_daily_cap_verdict(&auto_ledger, policy.max_per_day, NOW);
    assert_eq!(
        (
            share_ok.ok,
            share_ok.size,
            share_blocked.ok,
            daily_manual.ok,
            daily_auto.ok
        ),
        (true, 2, false, true, false)
    );
}

#[test]
fn codex_should_redeem_respects_dry_pool_and_expiry_override() {
    let (pool, policy) = codex_policy_pool();
    let acct1 = pool.account(id(1)).unwrap();
    let fresh_credit = CodexResetCredit {
        id: "cred-fresh".to_owned(),
        status: Some("available".to_owned()),
        supported_by_plan: true,
        expires_at: Some(NOW + 10 * DAY),
        title: None,
    };
    let expiring_credit = CodexResetCredit {
        id: "cred-exp".to_owned(),
        expires_at: Some(NOW + Duration::from_millis(CREDIT_EXPIRY_WINDOW_MS as u64) - SECOND),
        ..fresh_credit.clone()
    };
    assert_eq!(
        codex_redeem_preconditions(acct1, true, policy.min_days_to_reset, NOW),
        Ok(())
    );
    let declined = codex_should_redeem_reset(
        acct1,
        true,
        policy.min_days_to_reset,
        true,
        std::slice::from_ref(&fresh_credit),
        NOW,
    );
    let expiring = codex_should_redeem_reset(
        acct1,
        true,
        policy.min_days_to_reset,
        true,
        &[expiring_credit],
        NOW,
    );
    let dry = codex_should_redeem_reset(
        acct1,
        true,
        policy.min_days_to_reset,
        false,
        &[fresh_credit],
        NOW,
    );
    assert_eq!(
        (
            (declined.redeem, declined.credit_id),
            (expiring.redeem, expiring.credit_id),
            (dry.redeem, dry.credit_id),
        ),
        (
            (false, None),
            (true, Some("cred-exp".to_owned())),
            (true, Some("cred-fresh".to_owned())),
        )
    );
}

#[test]
fn warm_eligibility_includes_codex_five_hour_and_skips_weekly_only_running_and_entitlement() {
    let codex_weekly_only = {
        let quota = Quota::default().with_five_hour_stated(Some(false));
        let saved = Saved::new(quota, Health::Ok, None, None, Vec::new());
        let new = NewAccount::new(
            id(6),
            Provider::Codex,
            name("codex-6"),
            AccountSettings::default(),
            Plan::codex(Some(Text::new("pro").unwrap())),
        );
        tug_domain::Account::restore(new, false, saved)
    };
    let pool = pool_on(
        Settings::default(),
        tug_domain::Current::Auto(id(1)),
        vec![
            account(1).build(),
            account(2).resets(Bucket::FiveHour, NOW + HOUR).build(),
            account(3).five_hour_stated(Some(false)).build(),
            account(4).entitlement(NOW + 10 * MINUTE).build(),
            codex_account(5, None, None, true),
            codex_weekly_only,
        ],
    );
    let applicable = [1, 3, 5, 6].map(|n| warm_applicable(pool.account(id(n)).unwrap()));
    let skips =
        [1, 2, 3, 4, 5, 6].map(|n| warm_skip_reason(&pool, pool.account(id(n)).unwrap(), NOW));
    assert_eq!(applicable, [true, false, true, false]);
    assert_eq!(
        skips,
        [
            None,
            Some("5h window already running"),
            Some("no longer eligible"),
            Some("entitlement cooldown"),
            None,
            Some("no longer eligible"),
        ]
    );
}

#[test]
fn account_settings_default_has_auto_redeem_reset_true() {
    assert_eq!(
        [
            AccountSettings::default().auto_redeem_reset(),
            AccountSettings::new(1, AccountThresholds::Inherit).auto_redeem_reset(),
            AccountSettings::default()
                .with_auto_redeem_reset(false)
                .auto_redeem_reset(),
        ],
        [true, true, false]
    );
}
