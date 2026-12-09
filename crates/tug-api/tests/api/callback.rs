//! `/v1/callback` end-to-end API tests against `FakeCallback`.

use std::time::Duration;

use serde_json::json;
use tug_core::{CALLBACK_CLIENT_ID, CallbackToken, SyncTimings};
use tug_protocol::{CallbackLoginState, ErrorCode};
use tug_testkit::FakeCallback;

use crate::bench::{NOW, Setup};

const FAST: SyncTimings = SyncTimings {
    poll_pause: Duration::from_millis(15),
    locked_recheck: Duration::from_millis(20),
    locked_wait: Duration::from_millis(80),
    removal_lock_wait: Duration::from_millis(100),
    removal_retries: [
        Duration::from_millis(30),
        Duration::from_millis(30),
        Duration::from_millis(30),
        Duration::from_millis(30),
    ],
    sync_interval: Duration::from_secs(3600),
};

#[tokio::test]
async fn callback_login_poll_sync_and_logout_over_socket() {
    let fake = FakeCallback::start().await.unwrap();
    fake.set_auto_approve(false, 0);
    fake.seed_row(
        "teamrouter.anthropic.u-cb.o-1",
        &json!({
            "v": 1,
            "provider": "anthropic",
            "name": "synced-remote",
            "accountUuid": "u-cb",
            "orgUuid": "o-1",
            "accessToken": "acc-cb-remote",
            "refreshToken": "ref-cb-remote",
            "expiresAt": (NOW + Duration::from_secs(3600)).as_millis(),
            "updatedAt": NOW.as_millis(),
            "by": "remote-box",
        })
        .to_string(),
    );

    let cfg = format!(
        "testing = true\n[test]\ncallback_upstream = \"{}\"\n",
        fake.base_url()
    );
    let bench = Setup::new().config(&cfg).sync_timings(FAST).start().await;

    let initial = bench.client.callback_status().await.unwrap();
    assert!(!initial.signed_in && !initial.expired);

    let started = bench.client.callback_login(false).await.unwrap();
    assert_eq!(started.state, CallbackLoginState::Waiting);
    assert_eq!(
        started.url.as_ref().map(tug_protocol::Secret::expose),
        Some("https://oid.jp/TEST01")
    );

    fake.approve_all_polls();
    let mut current = started.clone();
    for _ in 0..50 {
        current = bench
            .client
            .callback_login_status(started.id)
            .await
            .unwrap();
        if current.state != CallbackLoginState::Waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(current.state, CallbackLoginState::Succeeded);

    let synced = bench.client.callback_sync().await.unwrap();
    assert!(synced.signed_in);
    assert_eq!(synced.rows, 1);

    let server = bench.client.server().await.unwrap();
    assert!(
        server
            .callback_sync
            .as_ref()
            .is_some_and(|s| s.signed_in && s.rows == 1)
    );
    assert!(server.capabilities.iter().any(|c| c.as_str() == "callback"));

    let out = bench.client.callback_logout().await.unwrap();
    assert!(out.was_signed_in && out.revoked);
    assert!(!bench.client.callback_status().await.unwrap().signed_in);
    bench.stop().await;
}

#[tokio::test]
async fn callback_login_cancel_and_unknown_id_problems() {
    let fake = FakeCallback::start().await.unwrap();
    fake.set_auto_approve(false, 0);
    let cfg = format!(
        "testing = true\n[test]\ncallback_upstream = \"{}\"\n",
        fake.base_url()
    );
    let bench = Setup::new().config(&cfg).sync_timings(FAST).start().await;

    let started = bench.client.callback_login(false).await.unwrap();
    bench
        .client
        .callback_login_cancel(started.id)
        .await
        .unwrap();
    let after = bench
        .client
        .callback_login_status(started.id)
        .await
        .unwrap();
    assert_eq!(after.state, CallbackLoginState::Cancelled);

    let err = bench
        .client
        .callback_login_status(999_999)
        .await
        .unwrap_err();
    let tug_client::Error::Refused(problem) = err else {
        panic!("expected UnknownCallbackLogin, got {err:?}");
    };
    assert_eq!(problem.code, ErrorCode::UnknownCallbackLogin);
    bench.stop().await;
}

#[tokio::test]
async fn callback_routes_never_leak_callback_session_tokens() {
    let fake = FakeCallback::start().await.unwrap();
    fake.register_token("MARKED-CB-ACCESS-1", Some("MARKED-CB-REFRESH-1"));
    let cfg = format!(
        "testing = true\n[test]\ncallback_upstream = \"{}\"\n",
        fake.base_url()
    );
    let tok = CallbackToken {
        access_token: "MARKED-CB-ACCESS-1".to_owned(),
        refresh_token: Some("MARKED-CB-REFRESH-1".to_owned()),
        token_type: Some("Bearer".to_owned()),
        expires_in: Some(3600),
        client_id: CALLBACK_CLIENT_ID.to_owned(),
        obtained_at: NOW,
        signed_in_at: Some(NOW),
    };
    let bench = Setup::new()
        .config(&cfg)
        .callback_token(tok)
        .sync_timings(FAST)
        .start()
        .await;

    for (method, path) in [
        ("GET", "/v1/callback"),
        ("POST", "/v1/callback/sync"),
        ("GET", "/v1/server"),
        ("POST", "/v1/callback/logout"),
    ] {
        let raw = bench.raw(&crate::bench::request(method, path, None)).await;
        let text = String::from_utf8_lossy(&raw.bytes);
        assert!(
            !text.contains("MARKED-CB-ACCESS") && !text.contains("MARKED-CB-REFRESH"),
            "{method} {path} leaked callback token: {text}"
        );
    }
    bench.stop().await;
}
