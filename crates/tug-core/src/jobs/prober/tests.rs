use serde_json::json;
use tug_domain::{
    Account, AccountName, AccountSettings, Bucket, NewAccount, OutsideSpendState, Plan, Provider,
    Saved, Text,
};

use crate::jobs::prober::ProbeState;
use crate::login::Credential;
use crate::testing::{
    DAY, Endpoint, HOUR, MINUTE, START, Setup, advance_until, credential, fresh, id, real_pause,
    within,
};

fn codex_account(number: u64) -> Account {
    let name = AccountName::new(&format!("codex-{number}")).unwrap();
    let new = NewAccount::new(
        id(number),
        Provider::Codex,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    Account::restore(new, false, Saved::default())
}

fn codex_credential(number: u64, codex_account_id: Option<&str>) -> Credential {
    let access = format!("codex-access-{number}");
    let refresh = format!("codex-refresh-{number}");
    let body = match codex_account_id {
        Some(aid) => json!({ "codex_account_id": aid }),
        None => json!({}),
    };
    Credential::from_stored(&access, Some(&refresh), START + DAY, 1, &body).unwrap()
}

fn anthropic_usage_json(five_pct: u32, seven_pct: u32, spend_used: u64) -> String {
    json!({
        "five_hour": {
            "utilization": five_pct,
            "resets_at": "2027-01-16T05:00:00Z"
        },
        "seven_day": {
            "utilization": seven_pct,
            "resets_at": "2027-01-22T00:00:00Z"
        },
        "seven_day_sonnet": {
            "utilization": 12,
            "resets_at": "2027-01-22T00:00:00Z"
        },
        "extra_usage": {
            "is_enabled": true,
            "currency": "USD"
        },
        "spend": {
            "used": { "amount_minor": spend_used, "currency": "USD", "exponent": 2 },
            "limit": { "amount_minor": 5000, "currency": "USD", "exponent": 2 }
        },
        "cedar_ember": {
            "eligible": true,
            "grants": [
                { "id": "secret-grant-id-1", "resets_left": 1, "usable_now": true, "ends_at": "2027-02-01T00:00:00Z" }
            ]
        }
    })
    .to_string()
}

fn anthropic_profile_json(max: bool) -> String {
    json!({
        "account": {
            "uuid": "00000000-0000-0000-0000-000000000001",
            "email": "user@example.com",
            "has_claude_max": max,
            "has_claude_pro": false
        },
        "organization": {
            "uuid": "11111111-1111-1111-1111-111111111111",
            "name": "Example Org",
            "organization_type": if max { "claude_max" } else { "claude_free" },
            "rate_limit_tier": if max { "default_claude_max_5x" } else { "" }
        }
    })
    .to_string()
}

#[tokio::test(start_paused = true)]
async fn anthropic_probe_updates_buckets_spend_resets_and_profile() {
    let usage = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([crate::testing::Scripted::json(
        200,
        &anthropic_usage_json(25, 40, 150),
    )]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);

    let bench = Setup::new("", vec![fresh(1)])
        .usage_url(usage.uri())
        .profile_url(profile.uri())
        .start();
    let status = within(bench.core.probe_now()).await;
    assert!(status.enabled);
    assert_eq!(status.interval_seconds, 300);
    assert_eq!(status.accounts.len(), 1);
    assert_eq!(status.accounts[0].status, ProbeState::Ok);

    let (view, _) = bench.core.account(id(1)).unwrap();
    let q = view.account().quota();
    assert!((q.five_hour().reading().unwrap().value().value() - 0.25).abs() < 1e-6);
    assert!((q.weekly().reading().unwrap().value().value() - 0.40).abs() < 1e-6);
    assert!((q.sonnet().reading().unwrap().value().value() - 0.12).abs() < 1e-6);
    assert_eq!(q.spend().unwrap().used_minor, Some(150));
    assert_eq!(q.reset_credits().unwrap().available, 1);
    assert_eq!(
        view.account().plan().rate_limit_tier().map(Text::as_str),
        Some("default_claude_max_5x")
    );
    let (quota_view, _) = bench.core.quota();
    assert_eq!(quota_view.accounts()[0].weight(), Some(5));
    assert_eq!(
        quota_view.accounts()[0]
            .bucket(Bucket::Sonnet)
            .unwrap()
            .source(),
        crate::BucketSource::Own
    );
}

#[tokio::test(start_paused = true)]
async fn probe_retries_once_after_401_with_forced_token_refresh() {
    let usage = Endpoint::start().await;
    let token = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([
        crate::testing::Scripted::json(401, r#"{"error":{"message":"expired"}}"#),
        crate::testing::Scripted::json(200, &anthropic_usage_json(15, 30, 0)),
    ]);
    token.script([crate::testing::Scripted::Grant { lapse_in: None }]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);

    let mut bench = Setup::new("", vec![fresh(1)])
        .usage_url(usage.uri())
        .token_endpoint(token.uri())
        .profile_url(profile.uri())
        .start();
    let _disk = bench.disk();
    let status = within(bench.core.probe_now()).await;
    assert_eq!(status.accounts[0].status, ProbeState::Ok);
    assert_eq!(token.count(), 1);
    assert_eq!(usage.count(), 2);
}

#[tokio::test(start_paused = true)]
async fn codex_probe_populates_windows_and_marks_missing_account_id_not_applicable() {
    let codex_usage = Endpoint::start().await;
    codex_usage.script([crate::testing::Scripted::json(
        200,
        &json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 35,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_800_010_000_i64
                },
                "secondary_window": {
                    "used_percent": 60,
                    "limit_window_seconds": 604800,
                    "reset_at": 1_800_500_000_i64
                }
            },
            "rate_limit_reset_credits": {
                "available_count": 2,
                "applicable_available_count": 1
            }
        })
        .to_string(),
    )]);

    let bench = Setup::new("", vec![codex_account(1), codex_account(2)])
        .logins(vec![
            (id(1), codex_credential(1, Some("ws-111"))),
            (id(2), codex_credential(2, None)),
        ])
        .codex_usage_url(codex_usage.uri())
        .start();

    let status = within(bench.core.probe_now()).await;
    assert_eq!(status.accounts[0].status, ProbeState::Ok);
    assert_eq!(status.accounts[1].status, ProbeState::NotApplicable);
    let (view, _) = bench.core.account(id(1)).unwrap();
    assert!(
        (view
            .account()
            .quota()
            .five_hour()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.35)
            .abs()
            < 1e-6
    );
    assert!(
        (view
            .account()
            .quota()
            .weekly()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.60)
            .abs()
            < 1e-6
    );
    assert_eq!(view.account().quota().reset_credits().unwrap().available, 2);
    assert_eq!(
        view.account().plan().codex_plan_type().map(Text::as_str),
        Some("pro")
    );
}

#[tokio::test(start_paused = true)]
async fn probe_skips_disabled_unless_configured_and_tracks_outside_spend() {
    let usage = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([
        crate::testing::Scripted::json(200, &anthropic_usage_json(10, 20, 0)),
        crate::testing::Scripted::json(200, &anthropic_usage_json(15, 35, 0)),
    ]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);

    let mut disabled = fresh(2);
    let name2 = disabled.name().clone();
    disabled = Account::restore(
        NewAccount::new(
            id(2),
            Provider::Anthropic,
            name2,
            AccountSettings::default(),
            Plan::default(),
        ),
        true,
        Saved::default(),
    );

    let bench = Setup::new(
        "[pool]\nquota_probe_seconds = 0\n",
        vec![fresh(1), disabled],
    )
    .logins(vec![(id(1), credential(id(1))), (id(2), credential(id(2)))])
    .usage_url(usage.uri())
    .profile_url(profile.uri())
    .start();

    let first = within(bench.core.probe_now()).await;
    assert_eq!(first.accounts[0].status, ProbeState::Ok);
    assert_eq!(first.accounts[1].status, ProbeState::Never);

    tokio::time::advance(10 * MINUTE).await;
    real_pause().await;
    let second = within(bench.core.probe_now()).await;
    assert_eq!(second.accounts[0].status, ProbeState::Ok);

    let (view, _) = bench.core.account(id(1)).unwrap();
    let outside = view.outside_spend().get("unified7d").unwrap();
    assert_eq!(outside.state, OutsideSpendState::Measured);
    assert!((outside.share.unwrap() - 0.15).abs() < 1e-6);
    assert!(
        view.forecast()
            .get("unified7d")
            .unwrap()
            .rate_per_hour
            .is_some()
    );

    // Upkeep records a 15-minute quota series sample with zero network calls.
    tokio::time::advance(HOUR).await;
    within(bench.core.upkeep()).await;
    let samples = bench
        .core
        .with(|state, _, _| state.quota_series.samples(id(1)).len());
    assert!(samples >= 1);
}

fn anthropic_usage_with_fable_json(five_pct: u32, seven_pct: u32, fable_pct: u32) -> String {
    json!({
        "five_hour": {
            "utilization": five_pct,
            "resets_at": "2027-01-16T05:00:00Z"
        },
        "seven_day": {
            "utilization": seven_pct,
            "resets_at": "2027-01-22T00:00:00Z"
        },
        "limits": [
            {
                "group": "weekly",
                "scope": { "model": { "display_name": "Fable" } },
                "percent": fable_pct,
                "resets_at": "2027-01-23T12:00:00Z"
            }
        ]
    })
    .to_string()
}

async fn wait_usage_count(usage: &Endpoint, want: usize) {
    within(async {
        while usage.count() < want {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn reload_and_external_config_edit_trigger_probe_while_internal_edit_does_not() {
    let usage = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(10, 20, 45)),
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(15, 25, 65)),
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(20, 30, 80)),
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(25, 35, 95)),
    ]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);

    let bench = Setup::new("[pool]\nquota_probe_seconds = 0\n", vec![fresh(1)])
        .usage_url(usage.uri())
        .profile_url(profile.uri())
        .start();
    // Let the config watcher take its initial look and settle its no-op pass
    // without triggering a probe when nothing changed on disk.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    real_pause().await;
    assert_eq!(usage.count(), 0, "no-op watcher settle must not probe");

    // 1. Explicit reload with `quota_probe_seconds = 0` triggers an immediate probe.
    let reloaded = within(bench.core.reload()).await.unwrap();
    assert!(matches!(reloaded, crate::Reloaded::InForce { .. }));
    wait_usage_count(&usage, 1).await;
    let (view, _) = bench.core.account(id(1)).unwrap();
    assert!(
        (view
            .account()
            .quota()
            .fable()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.45)
            .abs()
            < 1e-6
    );
    assert!(view.account().quota().fable().resets_at().is_some());

    // 2. External `config.toml` edit watched on disk triggers an immediate probe.
    bench.write_config("[pool]\nquota_probe_seconds = 0\n[proxy]\nevent_logging = \"block\"\n");
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    wait_usage_count(&usage, 2).await;
    let (view, _) = bench.core.account(id(1)).unwrap();
    assert!(
        (view
            .account()
            .quota()
            .fable()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.65)
            .abs()
            < 1e-6
    );

    // 3. Internal settings edit (`from_edit = true`) does NOT trigger a probe.
    within(
        bench
            .core
            .edit(vec![crate::SettingsEdit::PreferSoonestWeeklyReset(true)]),
    )
    .await
    .unwrap();
    real_pause().await;
    assert_eq!(usage.count(), 2, "internal settings edit must not probe");

    // 4. Refused reload (bad config) does NOT trigger a probe.
    bench.write_config("[pool]\nhold_seconds = -1\n");
    let bad = within(bench.core.reload()).await.unwrap();
    assert!(matches!(bad, crate::Reloaded::Refused { .. }));
    real_pause().await;
    assert_eq!(usage.count(), 2, "refused reload must not probe");

    // 5. Turning periodic probing on (`0 -> 300`) runs one immediate probe, and
    //    a subsequent explicit reload while already enabled also probes right away.
    bench.write_config("[pool]\nquota_probe_seconds = 300\n");
    let on = within(bench.core.reload()).await.unwrap();
    assert!(matches!(on, crate::Reloaded::InForce { .. }));
    wait_usage_count(&usage, 3).await;
    real_pause().await;
    assert_eq!(usage.count(), 3, "0 -> 300 reload must not double-probe");

    let again = within(bench.core.reload()).await.unwrap();
    assert!(matches!(again, crate::Reloaded::InForce { .. }));
    wait_usage_count(&usage, 4).await;
    let (view, _) = bench.core.account(id(1)).unwrap();
    assert!(
        (view
            .account()
            .quota()
            .fable()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.95)
            .abs()
            < 1e-6
    );
}

#[tokio::test(start_paused = true)]
async fn probe_on_start_runs_once_even_when_periodic_is_off_and_does_not_double_probe_when_on() {
    // Part 1: `quota_probe_seconds = 0` with `probe_on_start = true` runs one
    // immediate cycle and does not repeat on a timer.
    let usage = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([crate::testing::Scripted::json(
        200,
        &anthropic_usage_with_fable_json(10, 20, 55),
    )]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);
    let bench = Setup::new("[pool]\nquota_probe_seconds = 0\n", vec![fresh(1)])
        .usage_url(usage.uri())
        .profile_url(profile.uri())
        .probe_on_start(true)
        .start();
    wait_usage_count(&usage, 1).await;
    let (view, _) = bench.core.account(id(1)).unwrap();
    assert!(
        (view
            .account()
            .quota()
            .fable()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.55)
            .abs()
            < 1e-6
    );
    assert!(view.account().quota().fable().resets_at().is_some());
    tokio::time::sleep(HOUR).await;
    real_pause().await;
    assert_eq!(usage.count(), 1, "periodic probing is still off");

    // Part 2: default config (`quota_probe_seconds = 300`) with
    // `probe_on_start = true` runs exactly one immediate cycle (not two),
    // schedules `next_run_at`, and probes again after 5 minutes.
    let usage2 = Endpoint::start().await;
    let profile2 = Endpoint::start().await;
    usage2.script([
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(15, 25, 60)),
        crate::testing::Scripted::json(200, &anthropic_usage_with_fable_json(20, 30, 70)),
    ]);
    profile2.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);
    let bench2 = Setup::new("", vec![fresh(1)])
        .usage_url(usage2.uri())
        .profile_url(profile2.uri())
        .probe_on_start(true)
        .start();
    within(async {
        loop {
            let status = bench2.core.probe_status().0;
            if !status.running && status.next_run_at.is_some() {
                break;
            }
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    assert_eq!(
        usage2.count(),
        1,
        "startup with periodic probing enabled must not double-probe"
    );
    let status2 = bench2.core.probe_status().0;
    assert!(status2.enabled);
    assert_eq!(status2.interval_seconds, 300);
    assert!(status2.next_run_at.is_some());
    advance_until(std::time::Duration::from_secs(30), || usage2.count() >= 2).await;
    within(async {
        while bench2.core.probe_status().0.running {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    let (view2, _) = bench2.core.account(id(1)).unwrap();
    assert!(
        (view2
            .account()
            .quota()
            .fable()
            .reading()
            .unwrap()
            .value()
            .value()
            - 0.70)
            .abs()
            < 1e-6
    );
}

#[tokio::test(start_paused = true)]
async fn probe_429_respects_retry_after_skips_profile_recheck_and_allows_manual_probe() {
    let usage = Endpoint::start().await;
    let profile = Endpoint::start().await;
    usage.script([
        crate::testing::Scripted::rate_limited(Some(600)),
        crate::testing::Scripted::json(200, &anthropic_usage_json(20, 35, 0)),
    ]);
    profile.script([crate::testing::Scripted::json(
        200,
        &anthropic_profile_json(true),
    )]);

    let bench = Setup::new("", vec![fresh(1)])
        .usage_url(usage.uri())
        .profile_url(profile.uri())
        .probe_on_start(true)
        .start();

    // Startup cycle hits 429 with Retry-After: 600; must not trigger profile recheck.
    wait_usage_count(&usage, 1).await;
    within(async {
        while bench.core.probe_status().0.running {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    assert_eq!(
        profile.count(),
        0,
        "429 refusal must not pile on a /api/oauth/profile request"
    );
    assert_eq!(
        bench.core.probe_status().0.accounts[0].status,
        ProbeState::Error
    );

    // At +5 minutes (one periodic tick), the 10-minute backoff still holds.
    tokio::time::sleep(5 * MINUTE + std::time::Duration::from_secs(5)).await;
    real_pause().await;
    assert_eq!(
        usage.count(),
        1,
        "automatic periodic probe must honor 429 Retry-After backoff"
    );

    // At +10 minutes (second periodic tick), backoff has expired and automatic probing resumes.
    advance_until(std::time::Duration::from_secs(30), || usage.count() >= 2).await;
    within(async {
        while bench.core.probe_status().0.running {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    assert_eq!(
        bench.core.probe_status().0.accounts[0].status,
        ProbeState::Ok
    );
    assert_eq!(
        profile.count(),
        1,
        "profile check runs once usage probing succeeds"
    );

    // Manual `probe_now()` overrides an active automatic 429 backoff.
    usage.script([
        crate::testing::Scripted::rate_limited(Some(900)),
        crate::testing::Scripted::json(200, &anthropic_usage_json(22, 36, 0)),
    ]);
    let limited = within(bench.core.probe_now()).await;
    assert_eq!(limited.accounts[0].status, ProbeState::Error);
    let recovered = within(bench.core.probe_now()).await;
    assert_eq!(recovered.accounts[0].status, ProbeState::Ok);
    assert_eq!(usage.count(), 4);
}

#[tokio::test(start_paused = true)]
async fn codex_probe_429_respects_retry_after_on_automatic_cycles() {
    let codex_usage = Endpoint::start().await;
    codex_usage.script([
        crate::testing::Scripted::rate_limited(Some(600)),
        crate::testing::Scripted::json(
            200,
            &json!({
                "plan_type": "pro",
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 25,
                        "limit_window_seconds": 18000,
                        "reset_at": 1_800_010_000_i64
                    }
                }
            })
            .to_string(),
        ),
    ]);

    let bench = Setup::new("", vec![codex_account(1)])
        .logins(vec![(id(1), codex_credential(1, Some("ws-111")))])
        .codex_usage_url(codex_usage.uri())
        .probe_on_start(true)
        .start();

    wait_usage_count(&codex_usage, 1).await;
    within(async {
        while bench.core.probe_status().0.running {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    assert_eq!(
        bench.core.probe_status().0.accounts[0].status,
        ProbeState::Error
    );

    tokio::time::sleep(5 * MINUTE + std::time::Duration::from_secs(5)).await;
    real_pause().await;
    assert_eq!(
        codex_usage.count(),
        1,
        "automatic Codex probe must honor 429 Retry-After backoff"
    );

    advance_until(std::time::Duration::from_secs(30), || {
        codex_usage.count() >= 2
    })
    .await;
    within(async {
        while bench.core.probe_status().0.running {
            tokio::task::yield_now().await;
            real_pause().await;
        }
    })
    .await;
    assert_eq!(
        bench.core.probe_status().0.accounts[0].status,
        ProbeState::Ok
    );
}
