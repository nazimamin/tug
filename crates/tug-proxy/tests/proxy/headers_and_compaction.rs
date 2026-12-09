//! End-to-end proxy tests:
//! - `proxy.pool_quota_headers`: rewrites unified 5h/7d headers to pool-wide
//!   headroom on unpinned `< 400` replies when another account remains, and
//!   leaves the last eligible account untouched.
//! - `pool.compact_before_switch`: answers locally with a synthetic `400
//!   invalid_request_error` ("prompt is too long") with zero upstream traffic,
//!   records cooldown so the immediate compaction retry goes upstream, and
//!   increments `ServerView::compact_before_switch().asked`.
//! - `proxy.strip_overage_headers` on plain HTTP forwarding.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{Method, Response, StatusCode};
use http_body_util::Full;
use serde_json::Value;
use tug_testkit::{AccountId as FakeId, Quota as FakeQuota, Usage as FakeUsage};

use crate::bench::{Setup, WHOLE};
use crate::upstream::Server;

fn future_epoch_secs(offset_secs: u64) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    now + offset_secs
}

struct FixtureHeaderNames {
    five_hour_util: String,
    five_hour_status: String,
    weekly_util: String,
    weekly_status: String,
    overage_status: String,
}

fn fixture_header_names() -> FixtureHeaderNames {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../fixtures/anthropic/live-subscription-turn.json"
    ))
    .unwrap();
    let headers = fixture["messages_reply"]["headers"].as_object().unwrap();
    let find_key = |suffix: &str| {
        headers
            .keys()
            .find(|name| name.ends_with(suffix))
            .unwrap()
            .clone()
    };
    FixtureHeaderNames {
        five_hour_util: find_key("-5h-utilization"),
        five_hour_status: find_key("-5h-status"),
        weekly_util: find_key("-7d-utilization"),
        weekly_status: find_key("-7d-status"),
        overage_status: find_key("-overage-status"),
    }
}

#[tokio::test]
async fn pool_quota_headers_rewrites_when_another_account_remains_and_leaves_last_alone() {
    let names = fixture_header_names();
    let bench = Setup::new(&["a", "b"])
        .proxy("pool_quota_headers = true")
        .start()
        .await;

    // Account `a` is hot (0.90 5h / 0.90 7d), while `b` has low utilization
    // (0.10 5h / 0.15 7d). With `pool_quota_headers = true`, `a`'s reply
    // reports the pool's lowest headroom (`b`'s 0.10 / 0.15) instead of `a`'s.
    let reset_5h = future_epoch_secs(3600);
    let reset_7d = future_epoch_secs(3 * 86_400);
    bench
        .fake
        .set_quota(
            &FakeId::from("a"),
            FakeQuota {
                five_hour: Some(FakeUsage {
                    utilization: 0.90,
                    resets_at: reset_5h,
                }),
                weekly: Some(FakeUsage {
                    utilization: 0.90,
                    resets_at: reset_7d,
                }),
                ..FakeQuota::default()
            },
        )
        .unwrap();
    bench
        .fake
        .set_quota(
            &FakeId::from("b"),
            FakeQuota {
                five_hour: Some(FakeUsage {
                    utilization: 0.10,
                    resets_at: reset_5h,
                }),
                weekly: Some(FakeUsage {
                    utilization: 0.15,
                    resets_at: reset_7d,
                }),
                ..FakeQuota::default()
            },
        )
        .unwrap();

    // Warm `b`'s readings into the pool via an explicit switch + request, then
    // switch back to `a` so `a` serves while `b` is still eligible with low usage.
    let (accounts, _) = bench.core.accounts();
    let a_id = accounts[0].account().id();
    let b_id = accounts[1].account().id();

    bench
        .core
        .command(tug_core::Command::Switch { account: b_id })
        .await
        .unwrap();
    let warm_b = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(warm_b.status, StatusCode::OK);

    bench
        .core
        .command(tug_core::Command::Switch { account: a_id })
        .await
        .unwrap();
    let reply_on_a = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(
        (
            reply_on_a.status,
            reply_on_a.header(&names.five_hour_util),
            reply_on_a.header(&names.five_hour_status),
            reply_on_a.header(&names.weekly_util),
            reply_on_a.header(&names.weekly_status),
        ),
        (
            StatusCode::OK,
            Some("0.1"),
            Some("allowed"),
            Some("0.15"),
            Some("allowed"),
        )
    );

    // Disable `b` so `a` is the last eligible account: its own headers stay intact.
    bench
        .core
        .command(tug_core::Command::Disable { account: b_id })
        .await
        .unwrap();
    let reply_last = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(
        (
            reply_last.status,
            reply_last.header(&names.five_hour_util),
            reply_last.header(&names.weekly_util),
        ),
        (StatusCode::OK, Some("0.9"), Some("0.9"))
    );
}

#[tokio::test]
async fn compact_before_switch_answers_locally_with_400_and_cools_down() {
    let bench = Setup::new(&["a", "b"])
        .pool("compact_before_switch = { margin = 0.05, min_body_bytes = 50, cooldown_seconds = 1800 }")
        .start()
        .await;

    // Seed account `a` at 0.95 (within 0.05 of default 0.98 threshold, below 0.98).
    bench
        .fake
        .set_quota(
            &FakeId::from("a"),
            FakeQuota {
                five_hour: Some(FakeUsage {
                    utilization: 0.95,
                    resets_at: future_epoch_secs(3600),
                }),
                weekly: Some(FakeUsage {
                    utilization: 0.20,
                    resets_at: future_epoch_secs(3 * 86_400),
                }),
                ..FakeQuota::default()
            },
        )
        .unwrap();
    let session = [(tug_testkit::SESSION_HEADER, "sess-compact-1")];

    // Turn 1: establishes the conversation on `a` and teaches `a`'s 0.95 reading.
    // Small body (< 50 bytes isn't valid JSON; use a first turn before `a` is placed).
    let first = bench.client.post("/v1/messages", &session, WHOLE).await;
    assert_eq!(first.status, StatusCode::OK);
    let upstream_after_first = bench.fake.requests().len();
    assert_eq!(upstream_after_first, 1);

    // Turn 2: same conversation, body >= 50 bytes -> answered locally with 400
    // "prompt is too long", zero upstream traffic, `asked` increments to 1.
    let second = bench.client.post("/v1/messages", &session, WHOLE).await;
    let body_json = second.json();
    let (server, _) = bench.core.server();
    assert_eq!(
        (
            second.status,
            second.header("x-should-retry"),
            body_json["error"]["type"].as_str(),
            body_json["error"]["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("prompt is too long:")),
            bench.fake.requests().len(),
            server.compact_before_switch().enabled,
            server.compact_before_switch().asked,
        ),
        (
            StatusCode::BAD_REQUEST,
            Some("false"),
            Some("invalid_request_error"),
            true,
            upstream_after_first,
            true,
            1,
        )
    );

    // Turn 3: immediate retry on the same conversation is suppressed by the
    // conversation cooldown and goes straight to upstream.
    let third = bench.client.post("/v1/messages", &session, WHOLE).await;
    assert_eq!(third.status, StatusCode::OK);
    assert_eq!(bench.fake.requests().len(), upstream_after_first + 1);
}

#[tokio::test]
async fn plain_http_forward_strips_overage_headers_by_default() {
    let names = Arc::new(fixture_header_names());
    let reply_names = Arc::clone(&names);
    let target = Server::start(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header(reply_names.overage_status.as_str(), "rejected")
            .header("x-other", "kept")
            .body(Full::new(Bytes::from_static(b"ok")))
            .unwrap()
    })
    .await;
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    let answer = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, &format!("{}/ping", target.origin()), &[]),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            answer.status,
            answer.header(&names.overage_status),
            answer.header("x-other"),
        ),
        (StatusCode::OK, None, Some("kept"))
    );
}
