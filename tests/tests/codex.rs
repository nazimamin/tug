//! End-to-end tests for Codex routing, conditional MITM, `proxy.terminal_only`,
//! `ab.chatgpt.com` blind tunneling, non-Codex passthrough, `501`/`421` upgrade
//! rules, headerless SSE, model-unsupported failover + verbatim 400 body, zero
//! cross-provider token leakage, Codex state survival across restart, and the
//! three named event-replay tests.

#![cfg(test)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tug::serve::{self, Paths, Seed, SeedAccount};
use tug_core::Replay;
use tug_testkit::{Account, CodexAccount, CodexHeaders, CodexReply, FakeAnthropic, FakeCodex};

const HOUR_MS: i64 = 3_600_000;

fn now_ms() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(0)
}

fn quoted(value: &str) -> String {
    toml_edit::Value::from(value).to_string()
}

fn seed_anthropic(id: u64, account: &Account) -> SeedAccount {
    SeedAccount {
        id,
        name: account.id.as_str().to_owned(),
        provider: Some("anthropic".to_owned()),
        codex_account_id: None,
        codex_plan_type: None,
        access_token: account.access_token.clone(),
        refresh_token: Some(account.refresh_token.clone()),
        expires_at: now_ms() + 24 * HOUR_MS,
        five_hour: None,
        weekly: None,
        fable: None,
    }
}

fn seed_codex(id: u64, account: &CodexAccount, expires_at: i64) -> SeedAccount {
    SeedAccount {
        id,
        name: account.id.clone(),
        provider: Some("codex".to_owned()),
        codex_account_id: Some(account.chatgpt_account_id.clone()),
        codex_plan_type: Some(account.plan_type.clone()),
        access_token: account.access_token.clone(),
        refresh_token: Some(account.refresh_token.clone()),
        expires_at,
        five_hour: None,
        weekly: None,
        fable: None,
    }
}

async fn start_tug(
    dir: &Path,
    anthropic: &FakeAnthropic,
    codex: &FakeCodex,
    accounts: Vec<SeedAccount>,
    extra_proxy: &str,
) -> serve::Running {
    let seed_path = dir.join("seed.json");
    let seed = Seed {
        version: Seed::VERSION,
        accounts,
    };
    std::fs::write(&seed_path, serde_json::to_vec(&seed).unwrap()).unwrap();
    write_config(dir, anthropic, codex, &seed_path, extra_proxy);
    let paths = Paths {
        config: dir.join("config.toml"),
        state_dir: dir.join("state"),
        claude_config_dir: dir.join("claude"),
    };
    serve::start(paths, serve::system_time()).await.unwrap()
}

fn write_config(
    dir: &Path,
    anthropic: &FakeAnthropic,
    codex: &FakeCodex,
    seed_path: &Path,
    extra_proxy: &str,
) {
    let cfg = format!(
        "testing = true\n\
         [pool.storm_ramp]\n\
         enabled = false\n\
         [proxy]\n\
         port = 0\n\
         {extra_proxy}\n\
         [test]\n\
         upstream = {up}\n\
         codex_upstream = {cx}\n\
         allow_loopback = true\n\
         token_endpoint = {tok}\n\
         codex_token_endpoint = {cxtok}\n\
         seed = {seed}\n",
        up = quoted(&anthropic.base_url()),
        cx = quoted(&codex.base_url()),
        tok = quoted(&format!("{}/v1/oauth/token", anthropic.base_url())),
        cxtok = quoted(&codex.token_endpoint()),
        seed = quoted(&seed_path.to_string_lossy()),
    );
    std::fs::write(dir.join("config.toml"), cfg).unwrap();
}

async fn send_http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, hyper::HeaderMap, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = builder
        .body(Full::new(Bytes::from(body.to_owned())))
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn raw_connect(addr: SocketAddr, target: &str) -> (u16, TcpStream) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut byte = [0_u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.unwrap();
        assert!(n > 0, "unexpected EOF on CONNECT");
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf);
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, stream)
}

async fn mitm_raw_http(
    addr: SocketAddr,
    ca_path: &Path,
    sni_host: &str,
    raw_request: &str,
) -> (u16, String) {
    let (connect_status, tcp) = raw_connect(addr, &format!("{sni_host}:443")).await;
    assert_eq!(connect_status, 200, "CONNECT {sni_host} failed");
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca_path).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut tls_cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let name = ServerName::try_from(sni_host.to_owned()).unwrap();
    let mut tls = connector.connect(name, tcp).await.unwrap();
    tls.write_all(raw_request.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let n = tls.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..n]);
        if response_complete(&response) {
            break;
        }
    }
    let text = String::from_utf8_lossy(&response).into_owned();
    let status: u16 = text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, text)
}

fn response_complete(buf: &[u8]) -> bool {
    let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..pos]);
    let body = &buf[pos + 4..];
    if let Some(len) = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())?
    }) {
        return body.len() >= len;
    }
    if head.to_ascii_lowercase().contains("connection: close") && body.is_empty() {
        return true;
    }
    body.ends_with(b"0\r\n\r\n")
}

/// End-to-end mixed Anthropic + Codex pool:
/// - `x-codex-*` 5h quota rotation,
/// - headerless SSE stream (`stream: true`, no `Content-Type` header),
/// - model-unsupported `400` failover (`codex-plus` -> `codex-pro`) and verbatim
///   upstream `400` body when all accounts deny,
/// - strict zero cross-provider token leakage.
#[tokio::test]
async fn codex_end_to_end_quota_rotation_headerless_sse_model_unsupported_and_token_isolation() {
    let anthropic_a = Account::new("claude-a");
    let fake_anthropic = FakeAnthropic::start(vec![anthropic_a.clone()])
        .await
        .unwrap();
    let codex_plus = CodexAccount::new("codex-plus").with_plan("plus");
    let codex_pro = CodexAccount::new("codex-pro").with_plan("pro");
    let fake_codex = FakeCodex::start(vec![codex_plus.clone(), codex_pro.clone()])
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let exp = now_ms() + 24 * HOUR_MS;
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_anthropic(1, &anthropic_a),
            seed_codex(2, &codex_plus, exp),
            seed_codex(3, &codex_pro, exp),
        ],
        "",
    )
    .await;

    // 1. Anthropic traffic stays on FakeAnthropic.
    let (status, _, _) = send_http(
        running.proxy(),
        Method::POST,
        "/v1/messages",
        &[
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("authorization", "Bearer client-claude"),
        ],
        r#"{"model":"claude-opus-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .await;
    assert_eq!(status, 200);

    // 2. Codex headerless SSE (`stream: true`, upstream omits Content-Type).
    fake_codex.script(
        "codex-plus",
        CodexReply::OkSse {
            headerless: true,
            input_tokens: 40,
            output_tokens: 12,
            cached_tokens: 8,
            headers: CodexHeaders {
                primary_used_pct: Some(25.0),
                primary_reset_after_secs: Some(3600),
                secondary_used_pct: Some(10.0),
                secondary_reset_after_secs: Some(86_400),
                ..CodexHeaders::default()
            },
        },
    );
    let (status, _, body) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[
            ("content-type", "application/json"),
            ("authorization", "Bearer client-codex"),
            ("session-id", "codex-sess-1"),
        ],
        r#"{"model":"gpt-5.3","stream":true,"reasoning":{"effort":"high"}}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.contains("response.completed"), "{body}");

    // 3. Model-unsupported 400 on codex-plus fails over to codex-pro (200).
    // When both accounts deny a model, Tug relays the verbatim upstream 400
    // body.
    fake_codex.script(
        "codex-plus",
        CodexReply::ModelUnsupported {
            model: "gpt-5.4".to_owned(),
        },
    );
    let (status, _, _) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[
            ("content-type", "application/json"),
            ("authorization", "Bearer client-codex"),
        ],
        r#"{"model":"gpt-5.4","stream":false}"#,
    )
    .await;
    assert_eq!(status, 200);
    let calls = fake_codex.take_requests();
    assert_eq!(calls.last().unwrap().account.as_deref(), Some("codex-pro"));
    assert_eq!(
        calls.last().unwrap().chatgpt_account_id.as_deref(),
        Some(codex_pro.chatgpt_account_id.as_str())
    );

    fake_codex.script(
        "codex-pro",
        CodexReply::ModelUnsupported {
            model: "gpt-5.4".to_owned(),
        },
    );
    let (status, _, body) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[
            ("content-type", "application/json"),
            ("authorization", "Bearer client-codex"),
        ],
        r#"{"model":"gpt-5.4","stream":false}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert!(
        body.contains("The 'gpt-5.4' model is not supported"),
        "expected verbatim upstream 400 body: {body}"
    );

    // 4. Quota rotation on x-codex-primary 429: codex-plus hits 100% -> rotates to codex-pro.
    fake_codex.script(
        "codex-plus",
        CodexReply::RateLimited {
            headers: CodexHeaders {
                primary_used_pct: Some(100.0),
                primary_reset_after_secs: Some(3600),
                ..CodexHeaders::default()
            },
            retry_after: Some(60),
        },
    );
    let (status, _, _) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[
            ("content-type", "application/json"),
            ("authorization", "Bearer client-codex"),
        ],
        r#"{"model":"gpt-5.3","stream":false}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        fake_codex.requests().last().unwrap().account.as_deref(),
        Some("codex-pro")
    );

    // 5. Zero cross-provider token leakage.
    for req in fake_anthropic.requests() {
        assert_ne!(req.account.as_ref().map(|a| a.as_str()), Some("codex-plus"));
        assert_ne!(req.account.as_ref().map(|a| a.as_str()), Some("codex-pro"));
    }
    for req in fake_codex.requests() {
        assert!(
            !req.authorization
                .as_deref()
                .unwrap_or("")
                .contains(&anthropic_a.access_token),
            "Anthropic token leaked to FakeCodex"
        );
    }

    running.stop().await.unwrap();
}

/// Conditional MITM for `chatgpt.com`:
/// - without Codex accounts, `chatgpt.com` passes through (refused by loopback-only),
/// - with Codex accounts, `chatgpt.com` is intercepted:
///   - `/backend-api/codex/responses` is pooled,
///   - `/backend-api/wham/accounts/check` passes through to FakeCodex with client bearer,
///   - WebSocket upgrade on `/backend-api/codex/responses` returns `501`,
///   - WebSocket upgrade with misdirected `Host` returns `421`,
/// - `ab.chatgpt.com` is NEVER intercepted even with Codex accounts,
/// - reloading `proxy.terminal_only = true` immediately flips `chatgpt.com` back to
///   pass-through while base-URL `/backend-api/codex/responses` stays active.
#[tokio::test]
async fn codex_mitm_conditional_interception_terminal_only_passthrough_501_and_421() {
    let anthropic_a = Account::new("claude-a");
    let fake_anthropic = FakeAnthropic::start(vec![anthropic_a.clone()])
        .await
        .unwrap();
    let codex_a = CodexAccount::new("codex-a").with_plan("pro");
    let fake_codex = FakeCodex::start(vec![codex_a.clone()]).await.unwrap();

    // Part 1: zero Codex accounts -> CONNECT chatgpt.com is NOT intercepted (403 under testing=true).
    let dir_no_codex = tempfile::tempdir().unwrap();
    let no_codex = start_tug(
        dir_no_codex.path(),
        &fake_anthropic,
        &fake_codex,
        vec![seed_anthropic(1, &anthropic_a)],
        "",
    )
    .await;
    let (status, _) = raw_connect(no_codex.proxy(), "chatgpt.com:443").await;
    assert_eq!(
        status, 403,
        "chatgpt.com must not intercept with 0 Codex accounts"
    );
    no_codex.stop().await.unwrap();

    // Part 2: with Codex accounts -> chatgpt.com intercepted, ab.chatgpt.com never intercepted.
    let dir = tempfile::tempdir().unwrap();
    let exp = now_ms() + 24 * HOUR_MS;
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_anthropic(1, &anthropic_a),
            seed_codex(2, &codex_a, exp),
        ],
        "",
    )
    .await;

    let (ab_status, _) = raw_connect(running.proxy(), "ab.chatgpt.com:443").await;
    assert_eq!(ab_status, 403, "ab.chatgpt.com must never be intercepted");

    // Non-Codex chatgpt.com path relays to FakeCodex with client's own credential.
    let (pt_status, pt_text) = mitm_raw_http(
        running.proxy(),
        running.authority_certificate(),
        "chatgpt.com",
        "GET /backend-api/wham/accounts/check HTTP/1.1\r\n\
         Host: chatgpt.com\r\n\
         Authorization: Bearer client-own-chatgpt-jwt\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert_eq!(pt_status, 200, "{pt_text}");
    assert!(pt_text.contains("\"passthrough\":true"), "{pt_text}");
    let pt_req = fake_codex.take_requests().pop().unwrap();
    assert_eq!(pt_req.path, "/backend-api/wham/accounts/check");
    assert_eq!(
        pt_req.authorization.as_deref(),
        Some("Bearer client-own-chatgpt-jwt")
    );
    assert!(fake_anthropic.requests().is_empty());

    // Non-completion Codex WebSocket upgrade on /backend-api/codex/models -> 501 Not Implemented.
    let (ws_status, ws_text) = mitm_raw_http(
        running.proxy(),
        running.authority_certificate(),
        "chatgpt.com",
        "GET /backend-api/codex/models HTTP/1.1\r\n\
         Host: chatgpt.com\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
    )
    .await;
    assert_eq!(ws_status, 501, "{ws_text}");

    // Misdirected Host on HTTP/1.1 upgrade inside intercepted tunnel -> 421.
    let (wrong_host_status, wrong_host_text) = mitm_raw_http(
        running.proxy(),
        running.authority_certificate(),
        "chatgpt.com",
        "GET /backend-api/realtime HTTP/1.1\r\n\
         Host: evil.example\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
    )
    .await;
    assert_eq!(wrong_host_status, 421, "{wrong_host_text}");

    // Reload with proxy.terminal_only = true -> chatgpt.com flips back to blind tunnel!
    write_config(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        &dir.path().join("seed.json"),
        "terminal_only = true\n",
    );
    running.core().reload().await.unwrap();
    let (to_status, _) = raw_connect(running.proxy(), "chatgpt.com:443").await;
    assert_eq!(
        to_status, 403,
        "proxy.terminal_only=true must pass chatgpt.com through as a blind tunnel"
    );

    // Base-URL Codex path still works while proxy.terminal_only = true.
    let (base_status, _, _) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[
            ("content-type", "application/json"),
            ("authorization", "Bearer client-codex"),
        ],
        r#"{"model":"gpt-5.3","stream":false}"#,
    )
    .await;
    assert_eq!(base_status, 200);

    running.stop().await.unwrap();
}

/// Persisted Codex quota readings and model denials survive restart cleanly.
#[tokio::test]
async fn codex_state_survives_restart_with_buckets_and_model_denials() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let codex_plus = CodexAccount::new("codex-plus").with_plan("plus");
    let codex_pro = CodexAccount::new("codex-pro").with_plan("pro");
    let fake_codex = FakeCodex::start(vec![codex_plus.clone(), codex_pro.clone()])
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let exp = now_ms() + 24 * HOUR_MS;
    let running = start_tug(
        dir.path(),
        &fake_anthropic,
        &fake_codex,
        vec![
            seed_codex(1, &codex_plus, exp),
            seed_codex(2, &codex_pro, exp),
        ],
        "",
    )
    .await;

    fake_codex.script(
        "codex-plus",
        CodexReply::ModelUnsupported {
            model: "gpt-5.4".to_owned(),
        },
    );
    fake_codex.set_headers(
        "codex-pro",
        CodexHeaders {
            primary_used_pct: Some(42.0),
            primary_reset_after_secs: Some(3600),
            secondary_used_pct: Some(15.0),
            secondary_reset_after_secs: Some(86_400),
            extra: vec![("spark".to_owned(), 33.0, 10_080, 86_400)],
            ..CodexHeaders::default()
        },
    );
    let (status, _, _) = send_http(
        running.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[("content-type", "application/json")],
        r#"{"model":"gpt-5.4","stream":false}"#,
    )
    .await;
    assert_eq!(status, 200);
    running.stop().await.unwrap();

    // Restart on the same folder (seed is ignored and SQLite restores state).
    let _ = fake_codex.take_requests();
    let paths = Paths {
        config: dir.path().join("config.toml"),
        state_dir: dir.path().join("state"),
        claude_config_dir: dir.path().join("claude"),
    };
    let restarted = serve::start(paths, serve::system_time()).await.unwrap();
    let (accounts, _) = restarted.core().accounts();
    let plus = accounts
        .iter()
        .find(|a| a.account().name().as_str() == "codex-plus")
        .unwrap();
    let pro = accounts
        .iter()
        .find(|a| a.account().name().as_str() == "codex-pro")
        .unwrap();
    assert_eq!(plus.account().model_denials().len(), 1);
    assert!(pro.account().quota().five_hour().reading().is_some());
    assert!(
        !pro.account().quota().codex_buckets().is_empty()
            || !pro.account().quota().codex_model_limits().is_empty()
    );

    // After restart, gpt-5.4 skips codex-plus immediately without retrying it.
    let (status, _, _) = send_http(
        restarted.proxy(),
        Method::POST,
        "/backend-api/codex/responses",
        &[("content-type", "application/json")],
        r#"{"model":"gpt-5.4","stream":false}"#,
    )
    .await;
    assert_eq!(status, 200);
    let after = fake_codex.take_requests();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].account.as_deref(), Some("codex-pro"));

    restarted.stop().await.unwrap();
}

/// Named event-replay test 1: reconnecting inside one server run with
/// `Last-Event-ID` replays every missed event in order with zero gaps.
#[tokio::test]
async fn event_replay_reconnect_inside_one_run_replays_missed_events() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let fake_codex = FakeCodex::start(Vec::new()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(dir.path(), &fake_anthropic, &fake_codex, Vec::new(), "").await;

    let first = running.core().subscribe_after(None);
    let cursor = first.last;
    drop(first);

    // Trigger 3 reload events while disconnected.
    for i in 1..=3 {
        write_config(
            dir.path(),
            &fake_anthropic,
            &fake_codex,
            &dir.path().join("seed.json"),
            &format!("terminal_only = {}\n", i % 2 == 1),
        );
        running.core().reload().await.unwrap();
    }

    let reconnected = running.core().subscribe_after(Some(cursor));
    let Replay::Events(missed) = reconnected.replay else {
        panic!("expected missed events replay");
    };
    assert_eq!(missed.len(), 3);
    assert!(missed.windows(2).all(|w| w[0].id.seq + 1 == w[1].id.seq));
    assert_eq!(missed[0].id.seq, cursor.seq + 1);
    assert_eq!(missed.last().unwrap().id, reconnected.last);

    running.stop().await.unwrap();
}

/// Verifies that reconnecting across a server restart (different `run` prefix)
/// emits `Replay::Reset`.
#[tokio::test]
async fn event_replay_reconnect_across_restart_emits_reset() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let fake_codex = FakeCodex::start(Vec::new()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(dir.path(), &fake_anthropic, &fake_codex, Vec::new(), "").await;
    let old_cursor = running.core().subscribe_after(None).last;
    running.stop().await.unwrap();

    let paths = Paths {
        config: dir.path().join("config.toml"),
        state_dir: dir.path().join("state"),
        claude_config_dir: dir.path().join("claude"),
    };
    let restarted = serve::start(paths, serve::system_time()).await.unwrap();
    let sub = restarted.core().subscribe_after(Some(old_cursor));
    assert_eq!(sub.replay, Replay::Reset);
    assert_ne!(sub.last.run, old_cursor.run);

    restarted.stop().await.unwrap();
}

/// Verifies that a slow reader falling behind the 256-slot live broadcast
/// buffer receives `RecvError::Lagged` cleanly without blocking publishers or
/// starving other readers.
#[tokio::test]
async fn event_replay_slow_reader_past_lag_limit_disconnects_cleanly() {
    let fake_anthropic = FakeAnthropic::start(Vec::new()).await.unwrap();
    let fake_codex = FakeCodex::start(Vec::new()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let running = start_tug(dir.path(), &fake_anthropic, &fake_codex, Vec::new(), "").await;

    let mut slow = running.core().subscribe_after(None);
    let mut fast = running.core().subscribe_after(None);
    let drain = tokio::spawn(async move {
        let mut count = 0_usize;
        while count < 280 {
            if fast.live.recv().await.is_ok() {
                count += 1;
            } else {
                break;
            }
        }
        count
    });

    for i in 0..280 {
        write_config(
            dir.path(),
            &fake_anthropic,
            &fake_codex,
            &dir.path().join("seed.json"),
            &format!("terminal_only = {}\n", i % 2 == 0),
        );
        running.core().reload().await.unwrap();
    }

    assert_eq!(drain.await.unwrap(), 280);
    let lag = slow.live.recv().await;
    assert!(
        matches!(lag, Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) if n > 0),
        "expected Lagged, got {lag:?}"
    );
    // Reconnecting with the last seen event ID catches up cleanly from the 4,096-event ring!
    let caught_up = running.core().subscribe_after(Some(slow.last));
    let Replay::Events(missed) = caught_up.replay else {
        panic!("expected ring replay after lag");
    };
    assert_eq!(missed.len(), 280);

    running.stop().await.unwrap();
}
