//! `POST /v1/api`: authenticated direct provider API calls, host/SSRF guards,
//! cross-provider refusal, proactive OAuth token refresh, redirect handling,
//! and sensitive response-header stripping.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::bytes::Bytes;
use tug_client::Error as ClientError;
use tug_protocol::{
    AddAccount, ApiCallRequest, AuthKind, ErrorCode, NewCredential, NewIdentity, Provider, Secret,
};

use crate::bench::{DAY, NOW, Setup, wire};

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    auth: Option<String>,
    api_key: Option<String>,
    chatgpt_acct: Option<String>,
    body: Vec<u8>,
}

struct MockReply {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

impl MockReply {
    fn json(status: u16, value: serde_json::Value) -> MockReply {
        MockReply {
            status,
            headers: vec![("content-type", "application/json")],
            body: value.to_string(),
        }
    }

    fn header(mut self, name: &'static str, value: &'static str) -> MockReply {
        self.headers.push((name, value));
        self
    }
}

struct MockUpstream {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl MockUpstream {
    async fn start(replies: Vec<MockReply>) -> MockUpstream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        let seen_bg = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let seen_conn = Arc::clone(&seen_bg);
                let queue_conn = Arc::clone(&queue);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let seen_req = Arc::clone(&seen_conn);
                        let queue_req = Arc::clone(&queue_conn);
                        async move {
                            let method = req.method().as_str().to_owned();
                            let path = req
                                .uri()
                                .path_and_query()
                                .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
                            let hdr = |name: &str| {
                                req.headers()
                                    .get(name)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned)
                            };
                            let auth = hdr("authorization");
                            let api_key = hdr(&["x-api", "-key"].concat());
                            let chatgpt_acct = hdr(&["chatgpt", "-account-id"].concat());
                            let body = req.into_body().collect().await.unwrap().to_bytes().to_vec();
                            seen_req.lock().unwrap().push(Seen {
                                method,
                                path,
                                auth,
                                api_key,
                                chatgpt_acct,
                                body,
                            });
                            let reply =
                                queue_req.lock().unwrap().pop_front().unwrap_or_else(|| {
                                    MockReply::json(500, json!({"error": "unexpected"}))
                                });
                            let mut builder = Response::builder().status(reply.status);
                            for (k, v) in reply.headers {
                                builder = builder.header(k, v);
                            }
                            Ok::<_, Infallible>(
                                builder.body(Full::new(Bytes::from(reply.body))).unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        MockUpstream {
            url: format!("http://{addr}"),
            seen,
        }
    }

    fn recorded(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn oauth_add(
    name: &str,
    provider: Provider,
    token: &str,
    expires_at: tug_core::Time,
) -> AddAccount {
    let identity = match provider {
        Provider::Codex => Some(NewIdentity {
            codex_account_id: Some("acct-codex-99".to_owned()),
            codex_user_id: Some("user-codex-99".to_owned()),
            codex_plan_type: Some("pro".to_owned()),
            ..NewIdentity::default()
        }),
        Provider::Anthropic | Provider::Unknown | _ => None,
    };
    AddAccount {
        name: name.to_owned(),
        provider,
        auth_kind: AuthKind::OAuth,
        priority: None,
        credential: NewCredential {
            access_token: Secret::new(token),
            refresh_token: Some(Secret::new(format!("ref-{name}"))),
            expires_at: wire(expires_at),
            refresh_expires_at: None,
        },
        identity,
        plan: None,
        routing: None,
        upstream: None,
    }
}

fn api_key_add(name: &str, key: &str) -> AddAccount {
    AddAccount {
        name: name.to_owned(),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::ApiKey,
        priority: Some(100),
        credential: NewCredential {
            access_token: Secret::new(key),
            refresh_token: None,
            expires_at: wire(tug_core::Time::from_millis(0)),
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        routing: None,
        upstream: None,
    }
}

#[tokio::test]
async fn api_call_routes_by_provider_strips_sensitive_headers_and_returns_errors_verbatim() {
    let anthropic = MockUpstream::start(vec![
        MockReply::json(200, json!({"models": ["claude-opus-5"]}))
            .header("set-cookie", "session=top-secret")
            .header("authorization", "Bearer echoed-secret")
            .header("request-id", "req-anthropic-1"),
        MockReply::json(200, json!({"key_ok": true})),
        MockReply::json(302, json!({"moved": true}))
            .header("location", "https://evil.example/steal"),
    ])
    .await;
    let codex =
        MockUpstream::start(vec![MockReply::json(403, json!({"error": "forbidden"}))]).await;

    let bench = Setup::new()
        .upstream(&anthropic.url)
        .codex_upstream(&codex.url)
        .start()
        .await;

    let claude = bench
        .client
        .add_account(&oauth_add(
            "claude-1",
            Provider::Anthropic,
            "tok-claude-1",
            NOW + DAY,
        ))
        .await
        .unwrap();
    let key = bench
        .client
        .add_account(&api_key_add("key-1", "sk-ant-test-key-01"))
        .await
        .unwrap();
    let codex_acct = bench
        .client
        .add_account(&oauth_add(
            "codex-1",
            Provider::Codex,
            "tok-codex-1",
            NOW + DAY,
        ))
        .await
        .unwrap();

    // Default relative call picks Anthropic OAuth and strips set-cookie/authorization.
    let r1 = bench
        .client
        .call_api(&ApiCallRequest {
            path: "/v1/models".to_owned(),
            method: None,
            account: None,
            data: None,
        })
        .await
        .unwrap();
    assert_eq!(
        (r1.account, r1.provider, r1.status),
        (claude.id, Provider::Anthropic, 200)
    );
    assert!(r1.headers.iter().any(|h| h.name.as_str() == "request-id"));
    assert!(
        r1.headers
            .iter()
            .all(|h| { !matches!(h.name.as_str(), "set-cookie" | "authorization") })
    );

    // Explicit API-key account uses key auth and sends POST body verbatim.
    let r2 = bench
        .client
        .call_api(&ApiCallRequest {
            path: "/v1/messages/count_tokens".to_owned(),
            method: Some("post".to_owned()),
            account: Some(key.id),
            data: Some(r#"{"model":"claude-opus-5"}"#.to_owned()),
        })
        .await
        .unwrap();
    assert_eq!((r2.account, r2.status), (key.id, 200));

    // 302 redirect is NOT followed (redirect: manual).
    let r3 = bench
        .client
        .call_api(&ApiCallRequest {
            path: format!("{}/v1/models", tug_providers::API_ORIGIN),
            method: None,
            account: None,
            data: None,
        })
        .await
        .unwrap();
    assert_eq!(r3.status, 302);

    // Absolute Codex URL picks Codex OAuth and returns 403 body as 200 OK control reply.
    let r4 = bench
        .client
        .call_api(&ApiCallRequest {
            path: format!("{}/v1/codex/check", tug_providers::CODEX_ORIGIN),
            method: None,
            account: None,
            data: None,
        })
        .await
        .unwrap();
    assert_eq!(
        (r4.account, r4.provider, r4.status),
        (codex_acct.id, Provider::Codex, 403)
    );

    assert_recorded_api_calls(&anthropic.recorded(), &codex.recorded());
    bench.stop().await;
}

fn assert_recorded_api_calls(anthropic: &[Seen], codex: &[Seen]) {
    assert_eq!(anthropic.len(), 3);
    assert_eq!(
        (
            anthropic[0].auth.as_deref(),
            anthropic[0].api_key.as_deref()
        ),
        (Some("Bearer tok-claude-1"), None)
    );
    assert_eq!(
        (
            anthropic[1].auth.as_deref(),
            anthropic[1].api_key.as_deref(),
            anthropic[1].method.as_str(),
            anthropic[1].body.as_slice(),
        ),
        (
            None,
            Some("sk-ant-test-key-01"),
            "POST",
            br#"{"model":"claude-opus-5"}"#.as_slice(),
        )
    );
    assert_eq!(codex.len(), 1);
    assert_eq!(
        (codex[0].auth.as_deref(), codex[0].chatgpt_acct.as_deref()),
        (Some("Bearer tok-codex-1"), Some("acct-codex-99"))
    );
}

#[tokio::test]
async fn api_call_refuses_disallowed_hosts_traversals_and_cross_provider_leaks() {
    let anthropic = MockUpstream::start(Vec::new()).await;
    let codex = MockUpstream::start(Vec::new()).await;

    let bench = Setup::new()
        .upstream(&anthropic.url)
        .codex_upstream(&codex.url)
        .start()
        .await;

    let claude = bench
        .client
        .add_account(&oauth_add(
            "claude-only",
            Provider::Anthropic,
            "tok-claude-only",
            NOW + DAY,
        ))
        .await
        .unwrap();

    for bad in [
        "https://evil.example/v1/models",
        "http://169.254.169.254/latest/meta-data",
        "/v1/../secret",
        "//evil.example/v1/models",
    ] {
        let err = bench
            .client
            .call_api(&ApiCallRequest {
                path: bad.to_owned(),
                method: None,
                account: None,
                data: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Refused(ref p) if p.code == ErrorCode::InvalidApiTarget),
            "expected InvalidApiTarget for {bad}, got {err:?}"
        );
    }

    let codex_url = format!("{}/v1/codex/check", tug_providers::CODEX_ORIGIN);
    for acct in [None, Some(claude.id)] {
        let err = bench
            .client
            .call_api(&ApiCallRequest {
                path: codex_url.clone(),
                method: None,
                account: acct,
                data: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Refused(ref p) if p.code == ErrorCode::ProviderMismatch),
            "expected ProviderMismatch for account={acct:?}, got {err:?}"
        );
    }

    assert!(anthropic.recorded().is_empty());
    assert!(codex.recorded().is_empty());
    bench.stop().await;
}

#[tokio::test]
async fn api_call_proactively_refreshes_expiring_oauth_token() {
    let anthropic = MockUpstream::start(vec![
        MockReply::json(
            200,
            json!({
                "access_token": "tok-refreshed-fresh",
                "refresh_token": "ref-refreshed-fresh",
                "token_type": "Bearer",
                "expires_in": 3600
            }),
        ),
        MockReply::json(200, json!({"ok": true})),
    ])
    .await;

    let bench = Setup::new().upstream(&anthropic.url).start().await;

    bench
        .client
        .add_account(&oauth_add(
            "expiring",
            Provider::Anthropic,
            "tok-stale",
            NOW + Duration::from_secs(60),
        ))
        .await
        .unwrap();

    let reply = bench
        .client
        .call_api(&ApiCallRequest {
            path: "/v1/models".to_owned(),
            method: None,
            account: None,
            data: None,
        })
        .await
        .unwrap();
    assert_eq!(reply.status, 200);

    let reqs = anthropic.recorded();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/v1/oauth/token");
    assert_eq!(reqs[1].path, "/v1/models");
    assert_eq!(reqs[1].auth.as_deref(), Some("Bearer tok-refreshed-fresh"));

    bench.stop().await;
}
