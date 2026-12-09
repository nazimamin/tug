//! End-to-end probe tests against a real `tug serve` process, `FakeAnthropic`,
//! and `FakeCodex` in isolated temporary folders.

#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::time::{SystemTime, UNIX_EPOCH};

use nix::sys::signal::Signal;
use serde_json::json;
use tug_client::Client;
use tug_protocol::{
    AddAccount, NewCredential, NewIdentity, ProbeState, ProbeStatus, Provider, Secret, Text,
    Timestamp,
};
use tug_testkit::{Account, AccountId, CodexAccount, FakeAnthropic, FakeCodex, Plan, Profile};

use program::{Folder, Served};

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[tokio::test]
async fn probe_now_reads_anthropic_and_codex_with_zero_spend_and_survives_restart() {
    let claude = Account::new("claude-main");
    let fake_claude = FakeAnthropic::start(vec![claude.clone()]).await.unwrap();
    let profile = Profile::new(
        "00000000-0000-0000-0000-000000000001",
        "owner@example.com",
        "00000000-0000-0000-0000-0000000000a1",
        "Test Org",
    )
    .unwrap()
    .with_plan(Plan::Max)
    .with_rate_limit_tier("default_claude_max_20x");
    fake_claude
        .set_profile(&AccountId::new("claude-main"), profile)
        .unwrap();

    let reset_5h = (now_ms() / 1_000) + 7_200;
    let reset_7d = (now_ms() / 1_000) + 5 * 86_400;
    fake_claude
        .set_usage(
            &AccountId::new("claude-main"),
            json!({
                "five_hour": { "utilization": 28.0, "resets_at": reset_5h },
                "seven_day": { "utilization": 41.5, "resets_at": reset_7d },
                "seven_day_sonnet": { "utilization": 19.0, "resets_at": reset_7d },
                "extra_usage": { "is_enabled": true },
                "spend": {
                    "used": { "amount_minor": 350, "currency": "USD", "exponent": 2 },
                    "limit": { "amount_minor": 5000, "currency": "USD", "exponent": 2 }
                },
                "cedar_ember": {
                    "eligible": true,
                    "grants": [
                        { "resets_left": 3, "usable_now": true, "ends_at": "2030-01-01T00:00:00Z" }
                    ]
                }
            }),
        )
        .unwrap();

    let codex = CodexAccount::new("codex-main").with_plan("pro");
    let fake_codex = FakeCodex::start(vec![codex.clone()]).await.unwrap();
    fake_codex.set_usage(
        "codex-main",
        json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": { "used_percent": 22.0, "limit_window_seconds": 18_000, "reset_at": reset_5h },
                "secondary_window": { "used_percent": 35.0, "limit_window_seconds": 604_800, "reset_at": reset_7d }
            },
            "additional_rate_limits": [
                {
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "metered_feature": "gpt_5_3_codex_spark",
                    "rate_limit": {
                        "secondary_window": { "used_percent": 14.0, "limit_window_seconds": 604_800, "reset_at": reset_7d }
                    }
                }
            ],
            "rate_limit_reset_credits": {
                "available_count": 2,
                "applicable_available_count": 1
            }
        }),
    );

    let folder = Folder::new();
    let claude_url = fake_claude.base_url();
    let codex_url = fake_codex.base_url();
    let codex_token = fake_codex.token_endpoint();
    folder.configure(&format!(
        "testing = true\n\
         [proxy]\n\
         port = 0\n\
         [test]\n\
         upstream = \"{claude_url}/\"\n\
         token_endpoint = \"{claude_url}/v1/oauth/token\"\n\
         codex_upstream = \"{codex_url}/\"\n\
         codex_token_endpoint = \"{codex_token}\"\n",
    ));

    let (served, listening) = Served::start(&folder).await;
    let client = Client::new(&listening.socket);

    // Add both accounts via control API.
    let exp = Timestamp::from_unix_millis(now_ms() + 86_400_000).unwrap();
    client
        .add_account(&AddAccount {
            name: "claude-main".to_owned(),
            provider: Provider::Anthropic,
            auth_kind: tug_protocol::AuthKind::OAuth,
            priority: None,
            credential: NewCredential {
                access_token: Secret::new(&claude.access_token),
                refresh_token: Some(Secret::new(&claude.refresh_token)),
                expires_at: exp,
                refresh_expires_at: None,
            },
            identity: None,
            plan: None,
            routing: None,
            upstream: None,
        })
        .await
        .unwrap();
    client
        .add_account(&AddAccount {
            name: "codex-main".to_owned(),
            provider: Provider::Codex,
            auth_kind: tug_protocol::AuthKind::OAuth,
            priority: None,
            credential: NewCredential {
                access_token: Secret::new(&codex.access_token),
                refresh_token: Some(Secret::new(&codex.refresh_token)),
                expires_at: exp,
                refresh_expires_at: None,
            },
            identity: Some(NewIdentity {
                email: Some(codex.email.clone()),
                codex_account_id: Some(codex.chatgpt_account_id.clone()),
                codex_user_id: Some(codex.chatgpt_user_id.clone()),
                codex_plan_type: Some("pro".to_owned()),
                ..NewIdentity::default()
            }),
            plan: None,
            routing: None,
            upstream: None,
        })
        .await
        .unwrap();

    // Run `tug probe now --json` via CLI against the live server.
    let out = folder.tug(&["probe", "now", "--json"]).await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let probe: ProbeStatus = serde_json::from_slice(&out.stdout).unwrap();
    assert!(probe.enabled);
    assert_eq!(probe.interval_seconds, 300);
    assert_eq!(probe.accounts.len(), 2);
    assert!(probe.accounts.iter().all(|a| a.status == ProbeState::Ok));

    // Zero model turns sent to either fake upstream (only read-only GET probes).
    assert!(
        fake_claude
            .requests()
            .iter()
            .all(|r| r.method.eq_ignore_ascii_case("GET"))
    );
    assert!(
        fake_codex
            .requests()
            .iter()
            .all(|r| r.method.eq_ignore_ascii_case("GET"))
    );

    // Stop server cleanly and restart on the exact same state folder.
    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");

    let (served2, listening2) = Served::start(&folder).await;
    let client2 = Client::new(&listening2.socket);
    let accounts = client2.accounts().await.unwrap();
    assert_eq!(accounts.accounts.len(), 2);

    let c = accounts
        .accounts
        .iter()
        .find(|a| a.name.as_str() == "claude-main")
        .unwrap();
    assert_eq!(c.quota.five_hour.used, Some(0.28));
    assert_eq!(c.quota.weekly.used, Some(0.415));
    assert_eq!(c.quota.sonnet.used, Some(0.19));
    assert_eq!(c.quota.spend.as_ref().unwrap().used_minor, Some(350));
    assert_eq!(c.quota.reset_credits.unwrap().available, 3);
    assert_eq!(
        c.plan.rate_limit_tier.as_ref().map(Text::as_str),
        Some("default_claude_max_20x")
    );

    let x = accounts
        .accounts
        .iter()
        .find(|a| a.name.as_str() == "codex-main")
        .unwrap();
    assert_eq!(x.quota.five_hour.used, Some(0.22));
    assert_eq!(x.quota.weekly.used, Some(0.35));
    assert_eq!(x.quota.codex_buckets.len(), 1);
    assert_eq!(x.quota.reset_credits.unwrap().available, 2);
    assert_eq!(x.quota.reset_credits.unwrap().applicable, Some(1));

    served2.signal(Signal::SIGTERM);
    let (status2, log2) = served2.exit().await;
    assert_eq!(status2.code(), Some(0), "{log2}");
}

#[tokio::test]
async fn tug_serve_probes_on_start_and_on_reload_even_when_periodic_probing_is_off() {
    let claude = Account::new("claude-main");
    let fake_claude = FakeAnthropic::start(vec![claude.clone()]).await.unwrap();
    let reset_5h = (now_ms() / 1_000) + 7_200;
    let reset_7d = (now_ms() / 1_000) + 5 * 86_400;
    let reset_fable = (now_ms() / 1_000) + 4 * 86_400;
    let usage_body = |fable_pct: f64| {
        json!({
            "five_hour": { "utilization": 12.0, "resets_at": reset_5h },
            "seven_day": { "utilization": 34.0, "resets_at": reset_7d },
            "limits": [
                {
                    "group": "weekly",
                    "scope": { "model": { "display_name": "Fable" } },
                    "percent": fable_pct,
                    "resets_at": reset_fable
                }
            ]
        })
    };
    fake_claude
        .set_usage(&AccountId::new("claude-main"), usage_body(55.0))
        .unwrap();

    let folder = Folder::new();
    let claude_url = fake_claude.base_url();
    let base_config = format!(
        "testing = true\n\
         [proxy]\n\
         port = 0\n\
         [test]\n\
         upstream = \"{claude_url}/\"\n\
         token_endpoint = \"{claude_url}/v1/oauth/token\"\n",
    );
    folder.configure(&format!("{base_config}[pool]\nquota_probe_seconds = 0\n"));

    // First start: add the account (with no quota readings yet) and stop cleanly.
    let (served, listening) = Served::start(&folder).await;
    let client = Client::new(&listening.socket);
    let exp = Timestamp::from_unix_millis(now_ms() + 86_400_000).unwrap();
    client
        .add_account(&AddAccount {
            name: "claude-main".to_owned(),
            provider: Provider::Anthropic,
            auth_kind: tug_protocol::AuthKind::OAuth,
            priority: None,
            credential: NewCredential {
                access_token: Secret::new(&claude.access_token),
                refresh_token: Some(Secret::new(&claude.refresh_token)),
                expires_at: exp,
                refresh_expires_at: None,
            },
            identity: None,
            plan: None,
            routing: None,
            upstream: None,
        })
        .await
        .unwrap();
    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");

    // Second start: `tug serve` starts with `pool.quota_probe_seconds = 0` and
    // immediately probes the restored account without running `tug probe now`.
    let (served2, listening2) = Served::start(&folder).await;
    let client2 = Client::new(&listening2.socket);
    let mut fable_used = None;
    let mut fable_reset = None;
    for _ in 0..100 {
        let accounts = client2.accounts().await.unwrap();
        let c = &accounts.accounts[0];
        if c.quota.fable.used == Some(0.55) && c.quota.fable.resets_at.is_some() {
            fable_used = c.quota.fable.used;
            fable_reset = c.quota.fable.resets_at;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(fable_used, Some(0.55), "startup probe populated Fable used");
    assert_eq!(
        fable_reset.map(|t| t.unix_millis()),
        Some(reset_fable * 1_000),
        "startup probe populated Fable reset time"
    );

    // Explicit `tug reload` immediately probes again and picks up the new reading.
    fake_claude
        .set_usage(&AccountId::new("claude-main"), usage_body(72.0))
        .unwrap();
    client2.reload().await.unwrap();
    let mut reloaded_used = None;
    for _ in 0..100 {
        let accounts = client2.accounts().await.unwrap();
        if accounts.accounts[0].quota.fable.used == Some(0.72) {
            reloaded_used = accounts.accounts[0].quota.fable.used;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(reloaded_used, Some(0.72), "reload probe updated Fable used");

    // External `config.toml` edit watched on disk also triggers a probe.
    fake_claude
        .set_usage(&AccountId::new("claude-main"), usage_body(88.0))
        .unwrap();
    folder.configure(&format!(
        "{base_config}[pool]\nquota_probe_seconds = 0\nswitch_threshold = 0.95\n"
    ));
    let mut watched_used = None;
    for _ in 0..160 {
        let accounts = client2.accounts().await.unwrap();
        if accounts.accounts[0].quota.fable.used == Some(0.88) {
            watched_used = accounts.accounts[0].quota.fable.used;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        watched_used,
        Some(0.88),
        "watched config edit probe updated Fable used"
    );

    served2.signal(Signal::SIGTERM);
    let (status2, log2) = served2.exit().await;
    assert_eq!(status2.code(), Some(0), "{log2}");
}
