//! Control API tests: `POST /v1/probe`, probe settings via `PATCH
//! /v1/settings`, and `POST /v1/accounts` preserving `NewPlan`.

use std::convert::Infallible;

use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio_util::bytes::Bytes;
use tug_client::Error as ClientError;
use tug_protocol::{ErrorCode, NewPlan, ProbeState, SettingsEdit, SettingsPatch, Text};

use crate::bench::{Setup, new_account};

async fn start_usage_upstream() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let path = req.uri().path();
                    let body = if path.ends_with("/usage") {
                        serde_json::json!({
                            "five_hour": { "utilization": 32.0, "resets_at": "2026-11-28T13:30:00Z" },
                            "seven_day": { "utilization": 48.0, "resets_at": "2026-12-04T09:30:00Z" },
                            "seven_day_sonnet": { "utilization": 15.0, "resets_at": "2026-12-04T09:30:00Z" },
                            "extra_usage": { "is_enabled": true },
                            "spend": {
                                "used": { "amount_minor": 250, "currency": "USD", "exponent": 2 },
                                "limit": { "amount_minor": 5000, "currency": "USD", "exponent": 2 }
                            },
                            "cedar_ember": {
                                "eligible": true,
                                "grants": [
                                    { "resets_left": 2, "usable_now": true, "ends_at": "2026-12-10T00:00:00Z" }
                                ]
                            }
                        })
                        .to_string()
                    } else if path.ends_with("/profile") {
                        serde_json::json!({
                            "account": {
                                "uuid": "00000000-0000-0000-0000-000000000001",
                                "email": "owner@example.com",
                                "has_claude_max": true,
                                "has_claude_pro": false
                            },
                            "organization": {
                                "uuid": "00000000-0000-0000-0000-0000000000a1",
                                "name": "Test Org",
                                "organization_type": "claude_max",
                                "rate_limit_tier": "default_claude_max_20x"
                            }
                        })
                        .to_string()
                    } else {
                        "{}".to_owned()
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
async fn post_probe_populates_sonnet_spend_reset_credits_and_plan_weight() {
    let base = start_usage_upstream().await;
    let bench = Setup::new()
        .upstream(&base)
        .account(1, "work")
        .current(1)
        .start()
        .await;

    let status = bench.client.probe().await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.interval_seconds, 300);
    assert_eq!(status.accounts.len(), 1);
    assert_eq!(status.accounts[0].status, ProbeState::Ok);
    assert!(status.last_run_finished_at.is_some());

    let accounts = bench.client.accounts().await.unwrap();
    let acct = &accounts.accounts[0];
    assert_eq!(acct.quota.five_hour.used, Some(0.32));
    assert_eq!(acct.quota.weekly.used, Some(0.48));
    assert_eq!(acct.quota.sonnet.used, Some(0.15));
    let spend = acct.quota.spend.as_ref().expect("probed spend");
    assert!(spend.enabled);
    assert_eq!(spend.used_minor, Some(250));
    assert_eq!(spend.limit_minor, Some(5000));
    let credits = acct.quota.reset_credits.expect("probed reset credits");
    assert_eq!(credits.available, 2);
    assert_eq!(credits.applicable, Some(2));
    assert_eq!(
        acct.plan.rate_limit_tier.as_ref().map(Text::as_str),
        Some("default_claude_max_20x")
    );

    let quota = bench.client.quota().await.unwrap();
    assert_eq!(quota.accounts[0].tier.weight, Some(20));
    assert_eq!(
        quota.accounts[0].spend.as_ref().unwrap().used_minor,
        Some(250)
    );
    assert_eq!(quota.accounts[0].reset_credits.unwrap().available, 2);

    let server = bench.client.server().await.unwrap();
    assert!(server.capabilities.iter().any(|c| c.as_str() == "probe"));
    let server_probe = server.probe.expect("server probe status");
    assert_eq!(server_probe.accounts[0].status, ProbeState::Ok);

    bench.stop().await;
}

#[tokio::test]
async fn patch_settings_edits_probe_interval_and_rejects_out_of_range() {
    let bench = Setup::new().start().await;

    let err = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::QuotaProbeSeconds { seconds: 15 }],
        })
        .await
        .unwrap_err();
    let ClientError::Refused(problem) = err else {
        panic!("expected invalid_setting, got {err:?}");
    };
    assert_eq!(problem.code, ErrorCode::InvalidSetting);

    let changed = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![
                SettingsEdit::QuotaProbeSeconds { seconds: 180 },
                SettingsEdit::ProbeDisabledAccounts { enabled: true },
            ],
        })
        .await
        .unwrap();
    assert_eq!(changed.settings.pool.quota_probe_seconds, 180);
    assert!(changed.settings.pool.probe_disabled_accounts);

    let disabled = bench
        .client
        .edit_settings(&SettingsPatch {
            edits: vec![SettingsEdit::QuotaProbeSeconds { seconds: 0 }],
        })
        .await
        .unwrap();
    assert_eq!(disabled.settings.pool.quota_probe_seconds, 0);

    bench.stop().await;
}

#[tokio::test]
async fn add_account_preserves_anthropic_plan_for_quota_weight() {
    let bench = Setup::new().start().await;
    let mut req = new_account("imported", "marked-access-1", "marked-refresh-1");
    req.plan = Some(NewPlan {
        organization_type: Some("claude_max".to_owned()),
        rate_limit_tier: Some("default_claude_max_5x".to_owned()),
        seat_tier: None,
        max: Some(true),
        pro: Some(false),
        codex_plan_type: None,
    });

    let added = bench.client.add_account(&req).await.unwrap();
    assert_eq!(
        added.plan.organization_type.as_ref().map(Text::as_str),
        Some("claude_max")
    );
    assert_eq!(
        added.plan.rate_limit_tier.as_ref().map(Text::as_str),
        Some("default_claude_max_5x")
    );
    assert_eq!(added.plan.max, Some(true));

    let quota = bench.client.quota().await.unwrap();
    assert_eq!(quota.accounts[0].tier.weight, Some(5));
    assert!(quota.unknown_tiers.is_empty());

    bench.stop().await;
}
