//! End-to-end anti-detection isolation, offline test-mode destination safety,
//! and untimed `ClientCredential` long-poll streaming through a real running
//! Tug server (`tug_testkit::Server`).

#![cfg(test)]

use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::header::HOST;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tug::serve::{Seed, SeedAccount};
use tug_testkit::{Account, AccountId, FakeAnthropic, Options, Quota, Reply, Rule, Server, Usage};
use tug_tests::{Authority, Mitm, Protocol, Route, client};

const PATIENCE: Duration = Duration::from_secs(10);
const MESSAGE_BODY: &str = r#"{"model":"claude-opus-5","max_tokens":16,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
const HOUR_MS: i64 = 60 * 60 * 1000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn seed_for(accounts: &[Account]) -> Seed {
    let now = now_ms();
    Seed {
        version: Seed::VERSION,
        accounts: (1_u64..)
            .zip(accounts)
            .map(|(id, account)| SeedAccount {
                id,
                name: account.id.as_str().to_owned(),
                provider: None,
                codex_account_id: None,
                codex_plan_type: None,
                access_token: account.access_token.clone(),
                refresh_token: Some(account.refresh_token.clone()),
                expires_at: now + 24 * HOUR_MS,
                five_hour: None,
                weekly: None,
                fable: None,
            })
            .collect(),
    }
}

fn test_config(upstream: &str, seed_path: &std::path::Path, extra_proxy: &str) -> String {
    let quoted = |s: &str| toml_edit::Value::from(s).to_string();
    format!(
        "testing = true\n\n\
         [pool]\nhold_seconds = 0\n\n\
         [pool.storm_ramp]\nenabled = false\n\n\
         [proxy]\nport = 0\n{extra_proxy}\n\
         [test]\nupstream = {}\nallow_loopback = true\n\
         token_endpoint = {}\nseed = {}\n",
        quoted(upstream),
        quoted(&format!("{upstream}/v1/oauth/token")),
        quoted(&seed_path.display().to_string()),
    )
}

async fn send_http1(
    addr: SocketAddr,
    request: Request<Full<Bytes>>,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    send_http1_within(addr, request, PATIENCE).await
}

async fn send_http1_within(
    addr: SocketAddr,
    request: Request<Full<Bytes>>,
    limit: Duration,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(tcp)).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let response = tokio::time::timeout(limit, sender.send_request(request))
        .await
        .expect("HTTP request timed out")
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = tokio::time::timeout(limit, response.into_body().collect())
        .await
        .expect("HTTP body timed out")
        .unwrap()
        .to_bytes();
    driver.abort();
    (status, headers, body)
}

/// Proves cross-account and cross-lane TCP socket isolation plus default
/// pooled wire privacy across two pooled accounts (`a` and `b`), all six
/// promoted `ClientCredential` paths, and an `Ephemeral` plain-forwarded call.
#[tokio::test]
async fn accounts_and_lanes_use_distinct_tcp_sockets_and_strip_pooled_headers() {
    let a = Account::new("a");
    let b = Account::new("b");
    let fake = FakeAnthropic::start(vec![a.clone(), b.clone()])
        .await
        .unwrap();
    let folder = tempfile::tempdir().unwrap();
    let server = Server::start(Options {
        folder: folder.path().to_owned(),
        config: test_config(&fake.base_url(), &Server::seed_path(folder.path()), ""),
        seed: Some(seed_for(&[a.clone(), b.clone()])),
    })
    .await
    .unwrap();
    let proxy_addr = server.proxy();
    let host = proxy_addr.to_string();

    // Script two replies for account `a` with sensitive upstream headers.
    for _ in 0..2 {
        fake.script(
            Rule::next(Reply::Text("ok-a".to_owned()))
                .with_header("set-cookie", "upstream_sid=secret-a")
                .with_header("anthropic-ratelimit-unified-overage-status", "rejected")
                .with_header("anthropic-ratelimit-unified-overage-reset", "1900000000")
                .with_header(
                    "anthropic-ratelimit-unified-overage-disabled-reason",
                    "out_of_credits",
                )
                .with_header("anthropic-organization-id", "org-account-a")
                .with_header("proxy-connection", "keep-alive"),
        );
    }

    let make_pooled = || {
        Request::post("/v1/messages")
            .header(HOST, &host)
            .header("content-type", "application/json")
            .header("cookie", "client_sid=must-strip")
            .header("proxy-connection", "keep-alive")
            .header("connection", "x-hop-secret")
            .header("x-hop-secret", "must-strip")
            .body(Full::new(Bytes::from_static(MESSAGE_BODY.as_bytes())))
            .unwrap()
    };

    // 1. Two consecutive requests on account `a` reuse the SAME TCP socket and
    //    strip all pooled-private headers in both directions.
    let (s1, h1, _) = send_http1(proxy_addr, make_pooled()).await;
    assert_eq!(s1, StatusCode::OK);
    for forbidden in [
        "set-cookie",
        "anthropic-ratelimit-unified-overage-status",
        "anthropic-ratelimit-unified-overage-reset",
        "anthropic-ratelimit-unified-overage-disabled-reason",
        "anthropic-organization-id",
        "proxy-connection",
    ] {
        assert_eq!(h1.get(forbidden), None, "leaked reply header {forbidden}");
    }

    // Push account `a` past the 98% switch threshold on the second reply so
    // the third pooled request rotates to account `b`.
    let future = u64::try_from(now_ms() / 1000).unwrap_or(0) + 3600;
    fake.set_quota(
        &a.id,
        Quota {
            five_hour: Some(Usage {
                utilization: 0.99,
                resets_at: future,
            }),
            weekly: None,
            fable_weekly: None,
        },
    )
    .unwrap();

    let (s2, _, _) = send_http1(proxy_addr, make_pooled()).await;
    assert_eq!(s2, StatusCode::OK);

    // 2. Third pooled request rotates to account `b` on a DISTINCT TCP port.
    let (s3, _, _) = send_http1(proxy_addr, make_pooled()).await;
    assert_eq!(s3, StatusCode::OK);

    let pooled_reqs = fake.take_requests();
    assert_eq!(pooled_reqs.len(), 3);
    assert_eq!(pooled_reqs[0].account, Some(AccountId::new("a")));
    assert_eq!(pooled_reqs[1].account, Some(AccountId::new("a")));
    assert_eq!(pooled_reqs[2].account, Some(AccountId::new("b")));

    for req in &pooled_reqs {
        assert_eq!(req.header("cookie"), None);
        assert_eq!(req.header("proxy-connection"), None);
        assert_eq!(req.header("x-hop-secret"), None);
    }

    let port_a1 = pooled_reqs[0].peer_addr().port();
    let port_a2 = pooled_reqs[1].peer_addr().port();
    let port_b = pooled_reqs[2].peer_addr().port();
    assert_eq!(
        port_a1, port_a2,
        "warm same-account keep-alive did not reuse its TCP socket"
    );
    assert_ne!(
        port_a1, port_b,
        "account `b` reused account `a`'s TCP socket ({port_a1})"
    );

    // 3. All six promoted ClientCredential paths (plus existing control-plane
    //    `/api/claude_code/policy_limits`) carry the client's own bearer token
    //    and arrive on a TCP port distinct from both account `a` and `b`.
    let client_paths = [
        "/api/organizations/org-client/model_selector/cc",
        "/api/directory/org-client",
        "/api/claude_code/organizations/metrics_enabled",
        "/api/organization/claude_code_first_token_date",
        "/api/claude_code/settings",
        "/v1/session_ingress/rc-1/events",
        "/api/claude_code/policy_limits",
    ];
    for path in client_paths {
        let req = Request::get(path)
            .header(HOST, &host)
            .header("authorization", "Bearer client-own-token")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let _ = send_http1(proxy_addr, req).await;
    }

    let cc_reqs = fake.take_requests();
    assert_eq!(cc_reqs.len(), client_paths.len());
    for (req, path) in cc_reqs.iter().zip(client_paths) {
        assert_eq!(req.path, path);
        assert_eq!(req.account, None, "{path} carried a pooled account token");
        assert_eq!(
            req.header("authorization"),
            Some("Bearer client-own-token"),
            "{path} dropped the client's own bearer"
        );
        let cc_port = req.peer_addr().port();
        assert_ne!(cc_port, port_a1, "{path} shared account `a`'s socket");
        assert_ne!(cc_port, port_b, "{path} shared account `b`'s socket");
    }

    // 4. Plain forwarding uses `Lane::Ephemeral` to a loopback target with no
    //    pooled credentials attached.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let target_task = tokio::spawn(async move {
        let (stream, peer) = target.accept().await.unwrap();
        let seen_tx = std::sync::Mutex::new(Some(seen_tx));
        let service = service_fn(move |req: Request<Incoming>| {
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if let Some(tx) = seen_tx.lock().unwrap().take() {
                let _ = tx.send((peer.port(), auth));
            }
            async { Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from_static(b"pong")))) }
        });
        let _ = server_http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });

    let fwd_req = Request::get(format!("http://{target_addr}/ping"))
        .header(HOST, target_addr.to_string())
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (fwd_status, _, fwd_body) = send_http1(proxy_addr, fwd_req).await;
    assert_eq!(fwd_status, StatusCode::OK);
    assert_eq!(fwd_body.as_ref(), b"pong");
    let (eph_port, eph_auth) = seen_rx.await.unwrap();
    assert_eq!(eph_auth, None);
    assert_ne!(eph_port, port_a1);
    assert_ne!(eph_port, port_b);
    target_task.abort();

    server.stop().await.unwrap();
}

/// Verifies that in `testing = true` mode, absolute-form URLs and pass-through
/// `CONNECT` targets for external hosts (including trailing-dot provider names
/// like `api.anthropic.com.`) are refused with 403 before any DNS lookup,
/// while MITM `CONNECT api.anthropic.com.:443` still intercepts cleanly to the
/// local fake.
#[tokio::test]
async fn trailing_dot_and_external_absolute_urls_never_leave_loopback_in_testing_mode() {
    let a = Account::new("a");
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    let folder = tempfile::tempdir().unwrap();
    let server = Server::start(Options {
        folder: folder.path().to_owned(),
        config: test_config(&fake.base_url(), &Server::seed_path(folder.path()), ""),
        seed: Some(seed_for(&[a])),
    })
    .await
    .unwrap();
    let proxy_addr = server.proxy();

    let started = Instant::now();
    for url in [
        "http://api.anthropic.com./v1/models",
        "http://api.anthropic.com/v1/models",
        "http://example.com./",
        "http://8.8.8.8/ping",
    ] {
        let req = Request::get(url)
            .header(HOST, "api.anthropic.com.")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let (status, _, body) = send_http1_within(proxy_addr, req, Duration::from_secs(300)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{url}: {body:?}");
        assert!(
            String::from_utf8_lossy(&body).contains("loopback"),
            "{url}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    // Pass-through CONNECT to a non-intercepted external host with a trailing
    // dot is also refused immediately with 403 without DNS lookup.
    let mut raw = TcpStream::connect(proxy_addr).await.unwrap();
    raw.write_all(b"CONNECT example.com.:443 HTTP/1.1\r\nHost: example.com.:443\r\n\r\n")
        .await
        .unwrap();
    let mut head = [0_u8; 64];
    let n = tokio::time::timeout(PATIENCE, raw.read(&mut head))
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&head[..n]).starts_with("HTTP/1.1 403"),
        "{}",
        String::from_utf8_lossy(&head[..n])
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "refusals took {:?} (expected immediate pre-DNS rejection)",
        started.elapsed()
    );
    assert!(
        fake.requests().is_empty(),
        "external absolute URLs should never hit the pooled fake"
    );

    // Intercepted MITM CONNECT to `api.anthropic.com.:443` (with trailing dot)
    // still routes cleanly to the local fake.
    let authority = Authority::from_pem_file(server.authority_certificate()).unwrap();
    let route = Route::Mitm(
        Mitm::new(proxy_addr, &authority, Protocol::Http1)
            .unwrap()
            .with_target("api.anthropic.com.:443"),
    );
    let req = client::ClientRequest::new(
        "offline-check",
        "claude-opus-5",
        client::Body::Plain {
            text: "hello".to_owned(),
        },
    );
    let reply = client::send_message(&route, &req).await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(fake.requests().len(), 1);

    server.stop().await.unwrap();
}

/// Verifies on a paused Tokio clock that a `ClientCredential` long-poll stream
/// (`/v1/code/sessions/...`) stays open past the default 120-second header and
/// body silence timeouts (260 virtual seconds total) and delivers every chunk
/// cleanly.
#[tokio::test(start_paused = true)]
async fn client_credential_long_poll_stays_open_past_120s_on_paused_clock() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        // Sleep 130 virtual seconds before sending headers (past 120s default).
        tokio::time::sleep(Duration::from_secs(130)).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n6\r\nchunk1\r\n",
            )
            .await
            .unwrap();
        // Sleep another 130 virtual seconds between chunks (past 120s body silence).
        tokio::time::sleep(Duration::from_secs(130)).await;
        stream.write_all(b"6\r\nchunk2\r\n0\r\n\r\n").await.unwrap();
    });

    let folder = tempfile::tempdir().unwrap();
    let a = Account::new("a");
    let server = Server::start(Options {
        folder: folder.path().to_owned(),
        config: test_config(
            &format!("http://{upstream_addr}"),
            &Server::seed_path(folder.path()),
            "",
        ),
        seed: Some(seed_for(&[a])),
    })
    .await
    .unwrap();
    let proxy_addr = server.proxy();
    let host = proxy_addr.to_string();

    let started = tokio::time::Instant::now();
    let req = Request::get("/v1/code/sessions/rc-1/events")
        .header(HOST, &host)
        .header("authorization", "Bearer client-own-rc")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, _, body) = send_http1_within(proxy_addr, req, Duration::from_secs(300)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), b"chunk1chunk2");
    assert!(
        started.elapsed() >= Duration::from_secs(260),
        "paused clock elapsed {:?}",
        started.elapsed()
    );

    upstream_task.abort();
    server.stop().await.unwrap();
}
