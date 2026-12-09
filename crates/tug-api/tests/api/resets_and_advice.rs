//! Control API tests: `/v1/warmup`, `/v1/resets`, `/v1/resets/read`,
//! `/v1/resets/redeem`, `/v1/sessions/{id}/advice*`, and `PATCH /v1/settings`
//! edits.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::bytes::Bytes;
use tug_core::{After, End, Head, Step, WarmupRunner, WarmupSpec};
use tug_domain::{AccountSettings, Health, Plan, Quota, Readings, Saved, Seen, Used, Window};
use tug_protocol::{
    AdviceReason, ErrorCode, ResetGrantKind, SettingsEdit, SettingsPatch, StopHookAction,
    WarmupMode, WarmupScheduleMode, WarmupScheduleSpec, WarmupState,
};
use tug_providers::{PathClass, StreamScanner, read_request};

use crate::bench::{DAY, NOW, Setup, kept, refused};

async fn start_reset_upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let body = if *req.method() == hyper::Method::POST {
                        json!({
                            "result": "reset",
                            "resets_left": 1,
                            "cleared": ["seven_day"],
                        })
                        .to_string()
                    } else {
                        json!({
                            "cedar_ember": {
                                "eligible": true,
                                "at_limit": true,
                                "exhausted": ["seven_day"],
                                "next_grant_id": "grant-wk-1",
                                "grants": [{
                                    "id": "grant-wk-1",
                                    "label": "Weekly reset",
                                    "type": "weekly",
                                    "resets_left": 2,
                                    "resets_total": 3,
                                    "usable_now": true,
                                    "gives_back_weekly": true,
                                    "clears": ["seven_day"],
                                    "ends_at": "2026-12-15T00:00:00Z"
                                }]
                            }
                        })
                        .to_string()
                    };
                    let resp = Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(body)))
                        .unwrap();
                    Ok::<_, Infallible>(resp)
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn warmup_routes_and_schedule_settings_round_trip() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let runner: WarmupRunner = Arc::new(move |_spec: WarmupSpec, _cancel| {
        let calls = calls_ref.clone();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        })
    });

    let bench = Setup::new()
        .account(1, "work")
        .current(1)
        .warmup_runner(runner)
        .start()
        .await;
    bench.core.set_proxy_addr("127.0.0.1:3457".parse().unwrap());

    let initial = bench.client.warmup_status().await.unwrap();
    assert!(!initial.enabled);
    assert_eq!(initial.mode, WarmupMode::Off);
    assert_eq!(initial.accounts.len(), 1);
    assert_eq!(initial.accounts[0].status, WarmupState::Never);

    // On-demand sweep runs through our injected runner and records `Ok`.
    let after = bench.client.warmup_now().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(after.accounts[0].status, WarmupState::Ok);
    assert!(after.last_run_finished_at.is_some());

    // Configure rolling schedule via PATCH /v1/settings (server computes anchor).
    let changed = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::WarmupSchedule {
                schedule: Some(WarmupScheduleSpec {
                    mode: WarmupScheduleMode::Rolling,
                    reset_time: "14:00".to_owned(),
                    timezone: "UTC".to_owned(),
                    anchor_reset_at: None,
                }),
            }],
        })
        .await
        .unwrap();
    let sched = changed
        .settings
        .pool
        .warmup_schedule
        .expect("rolling schedule saved");
    assert_eq!(sched.mode, WarmupScheduleMode::Rolling);
    assert_eq!(sched.reset_time.as_str(), "14:00");
    assert!(sched.anchor_reset_at.is_some());

    let server = bench.client.server().await.unwrap();
    let w = server.warmup.expect("server reports warmup status");
    assert!(w.enabled);
    assert_eq!(w.mode, WarmupMode::Rolling);
    assert!(w.resolved.is_some());

    // Switching back to interval clears the schedule.
    let interval = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::WarmupSeconds { seconds: 1_800 }],
        })
        .await
        .unwrap();
    assert_eq!(interval.settings.pool.warmup_seconds, 1_800);
    assert!(interval.settings.pool.warmup_schedule.is_none());

    // Invalid interval (below 60s) is refused.
    let err = refused(
        bench
            .client
            .edit_settings(&SettingsPatch {
                edits: vec![SettingsEdit::WarmupSeconds { seconds: 30 }],
            })
            .await,
    );
    assert_eq!(err.code, ErrorCode::InvalidSetting);

    bench.stop().await;
}

#[tokio::test]
async fn resets_routes_read_redeem_and_enforce_fleet_hold() {
    let base = start_reset_upstream().await;
    let spent_quota = Quota::default().with_weekly(Window::new(
        Some(Seen::new(Used::new(1.0).unwrap(), NOW)),
        Some(NOW + 5 * DAY),
    ));
    let account = kept(
        1,
        "work",
        AccountSettings::default(),
        Plan::default(),
        false,
        Saved::new(spent_quota, Health::Ok, None, None, Vec::new()),
    );
    let bench = Setup::new()
        .upstream(&base)
        .restore(
            account,
            json!({ "org_uuid": "11111111-2222-3333-4444-555555555555" }),
        )
        .current(1)
        .start()
        .await;

    // GET /v1/resets makes no upstream calls.
    let snap = bench.client.resets().await.unwrap();
    assert_eq!(snap.accounts.len(), 1);
    assert!(snap.accounts[0].details.is_none());

    // POST /v1/resets/read fetches grants from the fake endpoint.
    let read = bench.client.resets_read(1).await.unwrap();
    assert!(read.read);
    let details = read.details.expect("fresh reset details");
    assert_eq!(details.grants.len(), 1);
    assert_eq!(details.grants[0].id.as_str(), "grant-wk-1");
    assert_eq!(details.grants[0].kind, ResetGrantKind::Weekly);

    // Second read inside 2m floor serves cache without hitting upstream.
    let cached = bench.client.resets_read(1).await.unwrap();
    assert!(!cached.read);
    assert!(cached.readable_at.is_some());

    // POST /v1/resets/redeem claims the grant and arms the fleet hold.
    let redeemed = bench
        .client
        .resets_redeem(1, "grant-wk-1", false)
        .await
        .unwrap();
    assert!(redeemed.redeemed);
    assert_eq!(redeemed.resets_left, Some(1));
    assert_eq!(
        redeemed
            .cleared
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>(),
        ["seven_day"]
    );

    // A second claim without `force` returns 409 `reset_held`.
    let held = refused(bench.client.resets_redeem(1, "grant-wk-1", false).await);
    assert_eq!(held.status, 409);
    assert_eq!(held.code, ErrorCode::ResetHeld);

    // `PATCH /v1/settings` toggles `auto_redeem_resets` and per-account flag.
    let updated = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![
                SettingsEdit::AutoRedeemResets { enabled: true },
                SettingsEdit::AccountAutoRedeemReset {
                    account: 1,
                    enabled: false,
                },
            ],
        })
        .await
        .unwrap();
    assert!(updated.settings.pool.auto_redeem_resets);
    let accts = bench.client.accounts().await.unwrap();
    assert!(!accts.accounts[0].auto_redeem_reset);

    bench.stop().await;
}

#[tokio::test]
async fn session_advice_decline_and_stop_hook_routes() {
    let low_pressure = kept(
        1,
        "calm",
        AccountSettings::default(),
        Plan::default(),
        false,
        Saved::new(
            Quota::default().with_weekly(Window::new(
                Some(Seen::new(Used::new(0.10).unwrap(), NOW)),
                Some(NOW + 6 * DAY),
            )),
            Health::Ok,
            None,
            None,
            Vec::new(),
        ),
    );
    let high_pressure = kept(
        2,
        "urgent",
        AccountSettings::default(),
        Plan::default(),
        false,
        Saved::new(
            Quota::default().with_weekly(Window::new(
                Some(Seen::new(Used::new(0.10).unwrap(), NOW)),
                Some(NOW + std::time::Duration::from_secs(7_200)),
            )),
            Health::Ok,
            None,
            None,
            Vec::new(),
        ),
    );
    let cfg = "
[pool]
distribute_sessions = \"even\"
[pool.expiry_routing]
enabled = true
[pool.session_advice]
enabled = true
ask = true
";
    let bench = Setup::new()
        .config(cfg)
        .restore(low_pressure, json!({}))
        .restore(high_pressure, json!({}))
        .current(1)
        .start()
        .await;

    // Route one conversation for session "sess-advice-1" onto account 1 (`calm`).
    bench.client.disable_account(2).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        tug_testkit::SESSION_HEADER,
        HeaderValue::from_static("sess-advice-1"),
    );
    let body = br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#;
    let facts = read_request(&headers, body).unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(lease) = flight.next().await else {
        panic!("expected send lease");
    };
    assert_eq!(u64::from(lease.account()), 1);
    let head = Head::Answered {
        status: 200,
        readings: Readings::default(),
    };
    assert_eq!(flight.head(lease, head), After::Relay);
    let mut scanner = StreamScanner::events();
    let _ = scanner.feed(
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10000,\"cache_read_input_tokens\":5000,\"cache_creation_input_tokens\":0,\"output_tokens\":500}}}\n\n",
    );
    scanner.finish();
    let usage = scanner.usage();
    flight.end(End::Completed {
        status: StatusCode::OK,
        usage,
    });
    drop(flight);
    bench.client.enable_account(2).await.unwrap();

    // GET /v1/sessions/{id}/advice recommends moving from calm -> urgent.
    let advice = bench.client.session_advice("sess-advice-1").await.unwrap();
    assert_eq!(advice.reason, AdviceReason::OutOfBand);
    assert!(advice.enabled);
    assert!(advice.ask);
    let rec = advice.recommendation.expect("move recommendation");
    assert_eq!(rec.to.id, 2);
    assert_eq!(rec.reread, Some(15_000));

    // POST /v1/sessions/{id}/advice/stop-hook blocks ONCE, then goes quiet.
    let first = bench.client.stop_hook("sess-advice-1").await.unwrap();
    assert_eq!(
        first,
        StopHookAction::OutOfBand {
            account: "calm".into(),
            to: "urgent".into(),
            reread: Some(15_000),
            block: true,
        }
    );
    let second = bench.client.stop_hook("sess-advice-1").await.unwrap();
    assert_eq!(second, StopHookAction::None);

    // POST /v1/sessions/{id}/advice/decline arms cooldown.
    let declined = bench
        .client
        .decline_session_advice("sess-advice-1")
        .await
        .unwrap();
    assert!(declined.recorded);
    assert!(declined.cooldown_until.is_some());
    let after_decline = bench.client.session_advice("sess-advice-1").await.unwrap();
    assert_eq!(after_decline.reason, AdviceReason::Cooldown);

    bench.stop().await;
}
