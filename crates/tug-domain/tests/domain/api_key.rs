//! Domain tests: API-key accounts (`AuthKind:ApiKey`), standard
//! `tokens`/`requests` rate-limit headers, 401 escalating cooldowns, pinned
//! API-key list progression, and `prefer_extra_usage` interaction.

use tug_domain::{
    Account, AccountCaps, AccountChoice, AccountId, AccountName, AccountSettings,
    AccountThresholds, Admit, Answer, ApiDimensionReading, ApiRateLimit, ApiReadings, Attempt,
    AuthKind, Cap, CapOverrides, Command, Denial, Event, FallbackTier, Family, Head, How, LaunchId,
    Model, ModelId, NewAccount, Next, Overrides, Plan, Pool, Provider, Quota, Readings, Reason,
    Reply, Request, Rule, RuleEnd, RuleId, RuleScope, Saved, Settings, Thresholds, Time, When,
    admit, advance, apply, decide, on_extra_usage, resettable_accounts, sweep_fallback,
    warm_applicable, why_not,
};

use crate::support::{MINUTE as MIN, NOW, SECOND as SEC, hear, id, pool_of, ratio, request, used};

fn name(s: &str) -> AccountName {
    AccountName::new(s).unwrap()
}

fn api_account(n: u64, label: &str, priority: i32, disabled: bool) -> Account {
    let settings = AccountSettings::new(priority, AccountThresholds::Inherit);
    let new = NewAccount::new(
        id(n),
        Provider::Anthropic,
        name(label),
        settings,
        Plan::default(),
    )
    .with_auth_kind(AuthKind::ApiKey);
    Account::restore(new, disabled, Saved::default())
}

fn oauth_account(n: u64, label: &str, settings: AccountSettings, quota: Quota) -> Account {
    let new = NewAccount::new(
        id(n),
        Provider::Anthropic,
        name(label),
        settings,
        Plan::default(),
    );
    Account::restore(
        new,
        false,
        Saved::new(quota, tug_domain::Health::Ok, None, None, Vec::new()),
    )
}

#[test]
fn quota_stays_within_304_byte_size_budget() {
    assert!(
        std::mem::size_of::<Quota>() <= 304,
        "Quota grew to {} bytes (> 304)",
        std::mem::size_of::<Quota>()
    );
}

/// 401 on an API-key account steps along `[60s, 300s, 900s, 3600s]`,
/// deduplicates concurrent in-flight 401s while cooling, preserves the rung
/// count across lazy expiry, never marks `Error`, and resets on `< 400`,
/// `Enable`, or `CredentialReplaced` (not 429/5xx).
#[test]
fn api_key_401_escalating_cooldown_burst_dedup_and_reset() {
    let a = api_account(1, "key-a", 100, false);
    let b = api_account(2, "key-b", 100, false);
    let mut pool = pool_of(Settings::default(), vec![a, b]);
    let req = request(Family::Opus, None);

    // Rung 1: 60s cooldown, fails over to key-b; never enters Health::Error.
    let t = NOW;
    let mut attempt = Attempt::new(pool.settings());
    let (next, changes) = hear(
        &mut pool,
        &req,
        &mut attempt,
        id(1),
        Head::Unauthorized {
            renewable: false,
            readings: Readings::default(),
        },
        t,
    );
    assert_eq!(next, Next::Choose { after: None });
    assert!(changes.events.contains(&Event::CredentialRejected {
        account: id(1),
        until: t + 60 * SEC,
        count: 1,
    }));
    let acc1 = pool.account(id(1)).unwrap();
    assert_eq!(acc1.health(), &tug_domain::Health::Ok);
    assert_eq!(acc1.credential_until(), Some(t + 60 * SEC));
    assert_eq!(acc1.credential_rejections(), 1);
    assert_eq!(
        why_not(&pool, acc1, req.model.as_ref(), None, t),
        Some(Reason::Credential)
    );
    assert_burst_dedup_and_ladder(&mut pool, &req, t);
}

fn assert_burst_dedup_and_ladder(
    pool: &mut tug_domain::Pool,
    req: &tug_domain::Request,
    mut t: Time,
) {
    // Concurrent in-flight 401 arriving while cooling is deduplicated: count
    // stays 1 and `until` is not extended.
    let mut burst = Attempt::new(pool.settings());
    let (_, burst_changes) = hear(
        pool,
        req,
        &mut burst,
        id(1),
        Head::Unauthorized {
            renewable: false,
            readings: Readings::default(),
        },
        t + 10 * SEC,
    );
    assert!(
        !burst_changes
            .events
            .iter()
            .any(|e| matches!(e, Event::CredentialRejected { .. }))
    );
    assert_eq!(pool.account(id(1)).unwrap().credential_rejections(), 1);
    assert_eq!(
        pool.account(id(1)).unwrap().credential_until(),
        Some(t + 60 * SEC)
    );

    // Lazy expiry clears `credential_until` while keeping `credential_rejections == 1`.
    t = t + 60 * SEC;
    let lapsed = advance(pool, t);
    assert!(lapsed.unblocked.shared());
    assert_eq!(pool.account(id(1)).unwrap().credential_until(), None);
    assert_eq!(pool.account(id(1)).unwrap().credential_rejections(), 1);

    // Rungs 2 (300s), 3 (900s), 4 (3600s), and 5 (3600s ceiling).
    for (expected_secs, expected_count) in [(300, 2), (900, 3), (3600, 4), (3600, 5)] {
        let mut att = Attempt::new(pool.settings());
        let _ = hear(
            pool,
            req,
            &mut att,
            id(1),
            Head::Unauthorized {
                renewable: false,
                readings: Readings::default(),
            },
            t,
        );
        let acc = pool.account(id(1)).unwrap();
        assert_eq!(acc.credential_rejections(), expected_count);
        assert_eq!(acc.credential_until(), Some(t + expected_secs * SEC));
        t = t + expected_secs * SEC;
        let _ = advance(pool, t);
    }

    assert_credential_reset_and_replacement(pool, req, t);
}

fn assert_credential_reset_and_replacement(
    pool: &mut tug_domain::Pool,
    req: &tug_domain::Request,
    t: Time,
) {
    // 500 does NOT clear `credential_rejections`.
    let mut att_500 = Attempt::new(pool.settings());
    let _ = hear(
        pool,
        req,
        &mut att_500,
        id(1),
        Head::Answered {
            status: 500,
            readings: Readings::default(),
        },
        t,
    );
    assert_eq!(pool.account(id(1)).unwrap().credential_rejections(), 5);

    // 200 (< 400) resets `credential_rejections` back to 0.
    let mut att_200 = Attempt::new(pool.settings());
    let _ = hear(
        pool,
        req,
        &mut att_200,
        id(1),
        Head::Answered {
            status: 200,
            readings: Readings::default(),
        },
        t,
    );
    assert_eq!(pool.account(id(1)).unwrap().credential_rejections(), 0);

    // Arm 401 cooldown + billing cooldown, then rotate key via `CredentialReplaced`:
    // both clear immediately.
    let mut att_fail = Attempt::new(pool.settings());
    let _ = hear(
        pool,
        req,
        &mut att_fail,
        id(1),
        Head::Unauthorized {
            renewable: false,
            readings: Readings::default(),
        },
        t,
    );
    let mut att_bill = Attempt::new(pool.settings());
    let _ = hear(pool, req, &mut att_bill, id(1), Head::BillingRefused, t);
    assert!(pool.account(id(1)).unwrap().credential_until().is_some());
    assert!(pool.account(id(1)).unwrap().billing_until().is_some());

    let rot = apply(pool, &Command::CredentialReplaced { account: id(1) }, t).unwrap();
    assert!(rot.unblocked.shared());
    assert_eq!(pool.account(id(1)).unwrap().credential_until(), None);
    assert_eq!(pool.account(id(1)).unwrap().credential_rejections(), 0);
    assert_eq!(pool.account(id(1)).unwrap().billing_until(), None);
}

/// &: per-minute `tokens`/`requests` rate-limit readings gate via thresholds
/// and `max_usage`, sanitize zero limits on restore, contribute to `blocking`,
/// and clear together at `resets_at`.
#[test]
fn api_key_tokens_and_requests_thresholds_caps_and_expiry() {
    let thresholds =
        Thresholds::default().with_api_thresholds(Some(ratio(0.80)), Some(ratio(0.90)));
    let settings = Settings::default().with_thresholds(thresholds);
    // Attach a `max_usage.requests = 0.50` cap to verify cap gating too.
    let a_settings =
        AccountSettings::new(100, AccountThresholds::Inherit).with_max_usage(AccountCaps::Some(
            CapOverrides::default().with_api_caps(None, Some(Cap::new(0.50).unwrap())),
        ));
    let a = Account::restore(
        NewAccount::new(
            id(1),
            Provider::Anthropic,
            name("key-a"),
            a_settings,
            Plan::default(),
        )
        .with_auth_kind(AuthKind::ApiKey),
        false,
        Saved::default(),
    );
    let mut pool = pool_of(settings, vec![a]);
    let req = request(Family::Opus, None);

    // Restore hardening: zero limit drops `(limit, remaining)` while keeping `resets_at`.
    let sanitized = ApiRateLimit::new(Some(0), Some(0), Some(100), Some(60), Some(NOW + MIN));
    assert_eq!(sanitized.tokens_limit(), None);
    assert_eq!(sanitized.tokens_remaining(), None);
    assert_eq!(sanitized.requests_limit(), Some(100));
    assert_eq!(sanitized.requests_remaining(), Some(60));
    assert_eq!(sanitized.resets_at(), Some(NOW + MIN));

    // Report tokens 85% used (>= 0.80 threshold), requests 20% used (< 0.50 cap).
    let reset = NOW + 45 * SEC;
    let readings = Readings {
        api: Some(Box::new(ApiReadings {
            tokens: ApiDimensionReading {
                limit: Some(100_000),
                remaining: Some(15_000),
                resets_at: Some(reset),
            },
            requests: ApiDimensionReading {
                limit: Some(100),
                remaining: Some(80),
                resets_at: Some(NOW + 90 * SEC),
            },
            ..ApiReadings::default()
        })),
        ..Readings::default()
    };
    let mut att = Attempt::new(pool.settings());
    let _ = hear(
        &mut pool,
        &req,
        &mut att,
        id(1),
        Head::Answered {
            status: 200,
            readings,
        },
        NOW,
    );
    let acc = pool.account(id(1)).unwrap();
    // `tokens-reset` is preferred over `requests-reset`.
    assert_eq!(acc.quota().api().unwrap().resets_at(), Some(reset));
    assert_eq!(
        why_not(&pool, acc, req.model.as_ref(), None, NOW),
        Some(Reason::Quota)
    );
    assert_api_expiry_and_requests_cap(&mut pool, &req, reset);
}

fn assert_api_expiry_and_requests_cap(
    pool: &mut tug_domain::Pool,
    req: &tug_domain::Request,
    reset: Time,
) {
    // Spend the 1-per-minute recheck slot, then verify Exhausted carries
    // `resets_at = reset` from `blocking()`.
    let mut recheck_att = Attempt::new(pool.settings());
    let (recheck_dec, _) = decide(pool, req, &mut recheck_att, NOW + 2 * SEC);
    assert_eq!(
        recheck_dec.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(1),
            how: How::Recheck,
        })
    );
    let mut probe_att = Attempt::new(pool.settings());
    let (dec, _) = decide(pool, req, &mut probe_att, NOW + 5 * SEC);
    let Answer::Refuse(Reply::Exhausted(ex)) = dec.answer else {
        panic!("expected exhausted, got {:?}", dec.answer);
    };
    assert_eq!(ex.resets_at, Some(reset));
    assert_eq!(ex.retry_after, 40);

    // At `reset`, `advance()` replenishes the expired tokens bucket back to
    // its ceiling while retaining `tokens_limit` and leaving the un-expired
    // requests bucket untouched.
    let lapsed = advance(pool, reset);
    assert!(lapsed.unblocked.shared());
    let api_after = pool.account(id(1)).unwrap().quota().api().unwrap();
    assert_eq!(
        (
            api_after.tokens_limit(),
            api_after.tokens_remaining(),
            api_after.tokens_resets_at(),
            api_after.requests_limit(),
            api_after.requests_remaining(),
            api_after.requests_resets_at(),
        ),
        (
            Some(100_000),
            Some(100_000),
            None,
            Some(100),
            Some(80),
            Some(NOW + 90 * SEC),
        )
    );
    assert_eq!(
        why_not(
            pool,
            pool.account(id(1)).unwrap(),
            req.model.as_ref(),
            None,
            reset
        ),
        None
    );

    // Requests cap (`max_usage.requests = 0.50`) triggers `Reason::Capped`.
    let cap_readings = Readings {
        api: Some(Box::new(ApiReadings {
            tokens: ApiDimensionReading::default(),
            requests: ApiDimensionReading {
                limit: Some(100),
                remaining: Some(50),
                resets_at: Some(reset + MIN),
            },
            ..ApiReadings::default()
        })),
        ..Readings::default()
    };
    let mut att2 = Attempt::new(pool.settings());
    let _ = hear(
        pool,
        req,
        &mut att2,
        id(1),
        Head::Answered {
            status: 200,
            readings: cap_readings,
        },
        reset,
    );
    assert_eq!(
        why_not(
            pool,
            pool.account(id(1)).unwrap(),
            req.model.as_ref(),
            None,
            reset
        ),
        Some(Reason::Capped)
    );
    assert_split_itpm_otpm_gating(pool, req, reset + MIN);
}

fn assert_split_itpm_otpm_gating(
    pool: &mut tug_domain::Pool,
    req: &tug_domain::Request,
    base: Time,
) {
    // Split ITPM / OTPM dimensions gate via `tokens_used()` and replenish
    // independently without erasing observed ceilings.
    let itpm_reset = base + 20 * SEC;
    let otpm_reset = base + 40 * SEC;
    let split_readings = Readings {
        api: Some(Box::new(ApiReadings {
            input_tokens: ApiDimensionReading {
                limit: Some(80_000),
                remaining: Some(8_000), // 90% used >= 0.80 threshold
                resets_at: Some(itpm_reset),
            },
            output_tokens: ApiDimensionReading {
                limit: Some(16_000),
                remaining: Some(12_000), // 25% used
                resets_at: Some(otpm_reset),
            },
            ..ApiReadings::default()
        })),
        ..Readings::default()
    };
    // Clear requests cap first so we observe ITPM gating cleanly.
    let _ = advance(pool, base);
    let mut att3 = Attempt::new(pool.settings());
    let _ = hear(
        pool,
        req,
        &mut att3,
        id(1),
        Head::Answered {
            status: 200,
            readings: split_readings,
        },
        base,
    );
    let acc = pool.account(id(1)).unwrap();
    let api_split = acc.quota().api().unwrap();
    assert_eq!(
        (
            api_split.input_tokens_limit(),
            api_split.output_tokens_limit(),
            why_not(pool, acc, req.model.as_ref(), None, base),
        ),
        (Some(80_000), Some(16_000), Some(Reason::Quota))
    );
    let _ = advance(pool, otpm_reset);
    let after = pool.account(id(1)).unwrap().quota().api().unwrap();
    assert_eq!(
        (
            after.input_tokens_limit(),
            after.input_tokens_remaining(),
            after.output_tokens_limit(),
            after.output_tokens_remaining(),
            after.tokens_limit(),
            after.requests_limit(),
            why_not(
                pool,
                pool.account(id(1)).unwrap(),
                req.model.as_ref(),
                None,
                otpm_reset
            ),
        ),
        (
            Some(80_000),
            Some(80_000),
            Some(16_000),
            Some(16_000),
            Some(100_000),
            Some(100),
            None,
        )
    );
}

/// Multi-account API-key pin list respects list order, advances on billing
/// refusal across disabled API keys, skips OAuth subscriptions, never leaves an
/// OAuth head, and ends on the target's refusal.
#[test]
fn pinned_api_key_list_advances_past_billing_and_respects_subscription_boundary() {
    let plan = oauth_account(1, "plan", AccountSettings::default(), Quota::default());
    let key_a = api_account(2, "a", 100, true);
    let key_b = api_account(3, "b", 10, true); // lower priority number than `a`, disabled
    let mut pool = pool_of(Settings::default(), vec![plan, key_a, key_b]);

    let make_launch_rule = |launch: u64, accounts: Vec<AccountId>| {
        let rule = Rule {
            id: RuleId::try_from(format!("launch-{launch}").as_str()).unwrap(),
            scope: RuleScope::Launch(LaunchId::from(launch)),
            when: When::default(),
            accounts: Some(AccountChoice::Only(accounts)),
            model: None,
            reserve: None,
            bucket: None,
            color: None,
            on_unavailable: None,
            ends: RuleEnd::SessionEnd,
            created_at: NOW,
            last_seen_at: NOW,
            order: 0,
        };
        Command::LaunchStarted {
            launch: LaunchId::from(launch),
            profile: None,
            rule: Some(rule),
            at: NOW,
        }
    };

    // Case 1: `a,plan,b` -> tries `a` first (list order, ignoring `b`'s priority),
    // billing refuses `a` -> skips OAuth `plan` -> lands on disabled `b`!
    let _ = apply(
        &mut pool,
        &make_launch_rule(1, vec![id(2), id(1), id(3)]),
        NOW,
    )
    .unwrap();
    let mut req1 = request(Family::Opus, None);
    req1.launch = Some(LaunchId::from(1));
    let mut att1 = Attempt::new(pool.settings());
    let (dec1, _) = decide(&mut pool, &req1, &mut att1, NOW);
    assert_eq!(
        dec1.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(2),
            how: How::Pinned,
        })
    );
    let (next, _) = hear(
        &mut pool,
        &req1,
        &mut att1,
        id(2),
        Head::BillingRefused,
        NOW,
    );
    assert_eq!(next, Next::Choose { after: None });
    let (dec2, _) = decide(&mut pool, &req1, &mut att1, NOW);
    assert_eq!(
        dec2.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(3),
            how: How::Pinned,
        })
    );

    // After `b` returns 403, the request ends on `b`'s refusal (502), NOT `a`'s billing!
    let (next2, _) = hear(
        &mut pool,
        &req1,
        &mut att1,
        id(3),
        Head::Forbidden {
            denial: Denial::Plain,
            readings: Readings::default(),
        },
        NOW,
    );
    assert_eq!(next2, Next::Choose { after: None });
    let (dec3, _) = decide(&mut pool, &req1, &mut att1, NOW);
    assert!(matches!(dec3.answer, Answer::Refuse(Reply::Refused { .. })));

    // Case 2: `plan,b` -> subscription head `plan` refuses billing -> stays on
    // `plan`, NEVER moves to `b`, answers `402` (`Reply::Billing`).
    let _ = apply(&mut pool, &make_launch_rule(2, vec![id(1), id(3)]), NOW).unwrap();
    let mut req2 = request(Family::Opus, None);
    req2.launch = Some(LaunchId::from(2));
    let mut att2 = Attempt::new(pool.settings());
    let (d1, _) = decide(&mut pool, &req2, &mut att2, NOW);
    assert_eq!(
        d1.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(1),
            how: How::Pinned,
        })
    );
    let _ = hear(
        &mut pool,
        &req2,
        &mut att2,
        id(1),
        Head::BillingRefused,
        NOW,
    );
    let (d2, _) = decide(&mut pool, &req2, &mut att2, NOW);
    assert_eq!(d2.answer, Answer::Refuse(Reply::Billing));
}

fn prefer_extra_usage_pool() -> (Pool, AccountSettings) {
    let sub_quota = Quota::default().with_weekly(tug_domain::Window::new(
        Some(tug_domain::Seen::new(used(1.0), NOW)),
        Some(NOW + 24 * 60 * MIN),
    ));
    let sub_settings = AccountSettings::new(0, AccountThresholds::Inherit)
        .with_allow_extra_usage(true)
        .with_prefer_extra_usage(true);
    let sub = oauth_account(1, "sub", sub_settings.clone(), sub_quota);
    // API key at default priority 100 (even with `allow_extra_usage = true` in config,
    // domain must ignore extra usage on API keys).
    let key_settings = AccountSettings::new(100, AccountThresholds::Inherit)
        .with_allow_extra_usage(true)
        .with_prefer_extra_usage(true);
    let key = Account::restore(
        NewAccount::new(
            id(2),
            Provider::Anthropic,
            name("api-1"),
            key_settings,
            Plan::default(),
        )
        .with_auth_kind(AuthKind::ApiKey),
        false,
        Saved::default(),
    );
    assert!(!key.allow_extra_usage());
    assert!(!key.prefer_extra_usage());
    assert!(!warm_applicable(&key));
    (pool_of(Settings::default(), vec![sub, key]), sub_settings)
}

/// A `prefer_extra_usage` subscription serves ahead of an API-key account
/// unless the API key has a strictly lower priority number, and API-key
/// accounts skip keep-warm and auto-reset.
#[test]
fn prefer_extra_usage_subscription_ranks_ahead_of_api_key_until_outranked() {
    let (mut pool, sub_settings) = prefer_extra_usage_pool();
    let req = request(Family::Opus, None);
    assert_eq!(resettable_accounts(&pool, &req, &[], NOW), vec![id(1)]);

    // `sub` (priority 0, prefer_extra_usage) beats `api-1` (priority 100).
    let mut att = Attempt::new(pool.settings());
    let (dec, changes) = decide(&mut pool, &req, &mut att, NOW);
    assert_eq!(
        dec.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(1),
            how: How::ExtraUsage,
        })
    );
    assert!(changes.events.iter().any(|e| matches!(
        e,
        Event::ExtraUsageEntered {
            account,
            tier: FallbackTier::Paid,
            ..
        } if *account == id(1)
    )));
    assert!(on_extra_usage(&pool, id(1)));

    // `sweep_fallback` keeps the preferred episode alive while `api-1` is normal.
    let mut swept = tug_domain::Changes::default();
    sweep_fallback(&mut pool, NOW + SEC, &mut swept);
    assert!(on_extra_usage(&pool, id(1)));

    // Lowering `api-1`'s priority to -1 makes it strictly outrank `sub` (0).
    let reload = tug_domain::Reload::new(&pool, *pool.settings(), |n| {
        if n.as_str() == "api-1" {
            AccountSettings::new(-1, AccountThresholds::Inherit)
        } else {
            sub_settings.clone()
        }
    });
    let _ = apply(&mut pool, &Command::Reload(reload), NOW + 2 * SEC).unwrap();
    let mut att2 = Attempt::new(pool.settings());
    let (dec2, _) = decide(&mut pool, &req, &mut att2, NOW + 2 * SEC);
    assert_eq!(
        dec2.answer,
        Answer::Serve(tug_domain::Serve {
            account: id(2),
            how: How::Current,
        })
    );
    assert!(!on_extra_usage(&pool, id(1)));
}

#[test]
fn api_threshold_overrides_resolve_tokens_and_requests() {
    let pool_thresh = Thresholds::default().with_api_thresholds(Some(ratio(0.85)), None);
    let own = AccountThresholds::Some(
        Overrides::new(None, None, None, None, None).with_api_thresholds(None, Some(ratio(0.75))),
    );
    assert_eq!(
        own.resolve(tug_domain::Bucket::Tokens, &pool_thresh)
            .value(),
        0.85
    );
    assert_eq!(
        own.resolve(tug_domain::Bucket::Requests, &pool_thresh)
            .value(),
        0.75
    );
}

fn fable_only_pool() -> (Pool, Model, Model, AccountSettings) {
    let opus_model = Model::new(ModelId::new("claude-opus-5-5").unwrap(), Family::Opus);
    let fable_model = Model::new(ModelId::new("claude-fable-5").unwrap(), Family::Fable);
    let exhausted = Quota::default().with_weekly(tug_domain::Window::new(
        Some(tug_domain::Seen::new(used(1.0), NOW)),
        Some(NOW + 24 * 60 * MIN),
    ));
    let sub = oauth_account(1, "work", AccountSettings::default(), exhausted);
    let fable_only = AccountSettings::new(100, AccountThresholds::Inherit)
        .with_allowed_models(vec![tug_domain::ModelPattern::new("*fable*").unwrap()]);
    let api_key = Account::restore(
        NewAccount::new(
            id(2),
            Provider::Anthropic,
            name("fable-api"),
            fable_only.clone(),
            Plan::default(),
        )
        .with_auth_kind(AuthKind::ApiKey),
        false,
        Saved::default(),
    );
    (
        pool_of(Settings::default(), vec![sub, api_key]),
        opus_model,
        fable_model,
        fable_only,
    )
}

fn assert_fable_only_reasons(pool: &Pool, opus: &Model, fable: &Model) {
    let sonnet = Model::new(ModelId::new("claude-sonnet-5").unwrap(), Family::Sonnet);
    let key = pool.account(id(2)).unwrap();
    assert_eq!(
        why_not(pool, key, Some(opus), None, NOW),
        Some(Reason::Route)
    );
    assert_eq!(
        why_not(pool, key, Some(&sonnet), None, NOW),
        Some(Reason::Route)
    );
    assert_eq!(why_not(pool, key, Some(fable), None, NOW), None);
    assert_eq!(why_not(pool, key, None, None, NOW), None);
}

#[test]
fn allowed_models_restricts_api_key_to_fable_on_routing_and_exhaustion() {
    let (mut pool, opus_model, fable_model, _) = fable_only_pool();
    assert_fable_only_reasons(&pool, &opus_model, &fable_model);

    // Fable fails over from exhausted OAuth onto `fable-api`.
    let settings = *pool.settings();
    let fable_req = Request {
        model: Some(fable_model),
        ..request(Family::Opus, None)
    };
    let (dec_fable, _) = decide(&mut pool, &fable_req, &mut Attempt::new(&settings), NOW);
    assert!(matches!(
        dec_fable.answer,
        Answer::Serve(tug_domain::Serve { account, .. }) if account == id(2)
    ));

    // Opus must never fall back onto `fable-api`, even past the recheck window.
    let opus_req = Request {
        model: Some(opus_model),
        ..request(Family::Opus, None)
    };
    let (dec_opus, _) = decide(
        &mut pool,
        &opus_req,
        &mut Attempt::new(&settings),
        NOW + 2 * MIN,
    );
    assert!(
        !matches!(dec_opus.answer, Answer::Serve(tug_domain::Serve { account, .. }) if account == id(2)),
        "Opus must never route onto a Fable-only account: {:?}",
        dec_opus.answer
    );
}

#[test]
fn allowed_models_enforces_hard_pins_reload_and_admit() {
    let (mut pool, opus_model, fable_model, fable_only) = fable_only_pool();

    let launch = LaunchId::from(1);
    let pin = Rule {
        id: RuleId::try_from("r-pin").unwrap(),
        scope: RuleScope::Launch(launch),
        when: When::default(),
        accounts: Some(AccountChoice::Only(vec![id(2)])),
        model: None,
        reserve: None,
        bucket: None,
        on_unavailable: None,
        color: None,
        ends: RuleEnd::Cleared,
        created_at: NOW,
        last_seen_at: NOW,
        order: 1,
    };
    let _ = apply(&mut pool, &Command::AddRule(pin), NOW).unwrap();
    let settings = *pool.settings();
    let pinned_opus = Request {
        model: Some(opus_model.clone()),
        launch: Some(launch),
        ..request(Family::Opus, None)
    };
    let (dec_pin_opus, _) = decide(&mut pool, &pinned_opus, &mut Attempt::new(&settings), NOW);
    assert!(matches!(dec_pin_opus.answer, Answer::Refuse(_)));

    let pinned_fable = Request {
        model: Some(fable_model),
        launch: Some(launch),
        ..request(Family::Opus, None)
    };
    let (dec_pin_fable, _) = decide(&mut pool, &pinned_fable, &mut Attempt::new(&settings), NOW);
    assert!(matches!(
        dec_pin_fable.answer,
        Answer::Serve(tug_domain::Serve { account, .. }) if account == id(2)
    ));

    let clear = tug_domain::Reload::new(&pool, settings, |n| {
        let prio = if n.as_str() == "fable-api" { 100 } else { 0 };
        AccountSettings::new(prio, AccountThresholds::Inherit)
    });
    let _ = apply(&mut pool, &Command::Reload(clear), NOW + 3 * MIN).unwrap();
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(2)).unwrap(),
            Some(&opus_model),
            None,
            NOW + 3 * MIN
        ),
        None
    );

    let restrict = tug_domain::Reload::new(&pool, settings, |n| {
        if n.as_str() == "fable-api" {
            fable_only.clone()
        } else {
            AccountSettings::default()
        }
    });
    let _ = apply(&mut pool, &Command::Reload(restrict), NOW + 4 * MIN).unwrap();
    let opus_req = Request {
        model: Some(opus_model),
        ..request(Family::Opus, None)
    };
    let (admit_res, _) = admit(
        &mut pool,
        &opus_req,
        &mut Attempt::new(&settings),
        id(2),
        NOW + 4 * MIN,
    );
    assert!(!matches!(admit_res, Admit::Go(_)));
}
