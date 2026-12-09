//! End-to-end provider boundary and Codex wire tests: `Provider` trait
//! dispatch, Responses API SSE/JSON usage normalization and failure peek,
//! Codex path/upgrade classification, request/header preparation, and error
//! rendering.

#![cfg(test)]

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use tug_domain::{AccountId, AccountName, ModelId, Provider as Kind, Reply, RuleId, Text, Time};
use tug_providers::{
    AccessToken, AccountUuid, CODEX_HEADERS_TIMEOUT, CODEX_ORIGIN, CODEX_TOKEN_ENDPOINT, Head,
    Identity, PathClass, RefreshToken, StreamFailure, StreamScanner, TokenReply, WirePolicy,
    error_type, provider, provider_for_path, rejects_upgrade, render,
};

const NOW: Time = Time::from_millis(1_700_000_000_000);

#[test]
fn provider_trait_dispatches_anthropic_and_codex_constants() {
    let anth = provider(Kind::Anthropic);
    let codex = provider(Kind::Codex);

    assert_eq!(
        (
            anth.kind(),
            codex.kind(),
            anth.rewrites_body(),
            codex.rewrites_body(),
            anth.headers_timeout(),
            codex.headers_timeout(),
            codex.default_origin(),
            codex.token_endpoint(),
            anth.refresh_attempts(),
            codex.refresh_attempts(),
        ),
        (
            Kind::Anthropic,
            Kind::Codex,
            true,
            false,
            None,
            Some(CODEX_HEADERS_TIMEOUT),
            CODEX_ORIGIN,
            CODEX_TOKEN_ENDPOINT,
            3,
            1,
        )
    );
    assert_eq!(CODEX_HEADERS_TIMEOUT, Duration::from_secs(300));
}

#[test]
fn provider_trait_dispatches_codex_paths_and_upgrades() {
    let anth = provider(Kind::Anthropic);
    let codex = provider(Kind::Codex);
    for (path, want) in [
        ("/backend-api/codex/responses", Kind::Codex),
        ("/backend-api%5Ccodex/responses", Kind::Codex),
        ("/backend-api/codex", Kind::Codex),
        ("/backend-api/wham/accounts/check", Kind::Anthropic),
        ("/v1/messages", Kind::Anthropic),
    ] {
        assert_eq!(provider_for_path(path), want, "{path}");
    }
    assert_eq!(
        (
            codex.classify_path(&Method::POST, "/backend-api/codex/responses"),
            codex.classify_path(&Method::GET, "/backend-api/codex/models"),
            codex.classify_path(&Method::GET, "/backend-api/wham/accounts/check"),
        ),
        (
            Ok(PathClass::Completion),
            Ok(PathClass::Pooled),
            Ok(PathClass::ClientCredential),
        )
    );
    assert!(
        codex
            .classify_path(&Method::GET, "/backend-api/codex/../conversations")
            .is_err()
    );
    assert_eq!(
        (
            codex.rejects_upgrade("/backend-api/codex/responses"),
            rejects_upgrade("/backend-api/codex/responses"),
            codex.rejects_upgrade("/backend-api/codex/models"),
            codex.rejects_upgrade("/backend-api/wham/ws"),
            anth.rejects_upgrade("/v1/code/sessions/1/ws"),
        ),
        (false, false, true, false, false)
    );
}

#[test]
fn codex_request_scans_model_stream_session_id_and_reasoning_effort() {
    let codex = provider(Kind::Codex);
    let mut headers = HeaderMap::new();
    headers.insert("session-id", HeaderValue::from_static("codex-sess-1"));
    headers.insert("x-request-id", HeaderValue::from_static("req-42"));
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer client-tok"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_static("client-acct-id"),
    );

    let raw_body = Bytes::from_static(
        br#"{"model":"gpt-5.4","stream":true,"reasoning":{"effort":"xhigh"},"input":[{"role":"user","content":"hi"}]}"#,
    );
    let facts = codex.read_request(&headers, &raw_body).unwrap();
    assert_eq!(
        (
            facts.session().map(|s| s.as_str()),
            facts.caller().map(|c| c.as_str()),
            facts.model().map(|m| m.id().as_str()),
            facts.effort().map(Text::as_str),
            facts.streams(),
            facts.advisor().is_none(),
            facts.digest().is_none(),
        ),
        (
            Some("codex-sess-1"),
            Some("req-42"),
            Some("gpt-5.4"),
            Some("xhigh"),
            true,
            true,
            true,
        )
    );

    let outgoing = codex.outgoing_body("/backend-api/codex/responses", &headers, raw_body.clone());
    let token = AccessToken::new("pool-codex-tok").unwrap();
    let acct_id = AccountUuid::try_from("acct-pool-1").unwrap();
    let up = codex.prepare(
        &Method::POST,
        &headers,
        &outgoing,
        &token,
        tug_domain::AuthKind::OAuth,
        Some(&acct_id),
        WirePolicy::default(),
    );
    let (up_headers, body) = up.into_parts();
    let sent: Vec<u8> = body.into_chunks().flat_map(|c| c.to_vec()).collect();
    let head = codex.reply_head(
        StatusCode::OK,
        &HeaderMap::new(),
        facts.streams(),
        WirePolicy::default(),
    );
    assert_eq!(
        (
            up_headers["authorization"].to_str().unwrap(),
            up_headers["chatgpt-account-id"].to_str().unwrap(),
            sent.as_slice(),
            head.is_stream(),
            head.headers()["content-type"].to_str().unwrap(),
        ),
        (
            "Bearer pool-codex-tok",
            "acct-pool-1",
            raw_body.as_ref(),
            true,
            "text/event-stream",
        )
    );
}

#[test]
fn responses_stream_skips_uncommitted_lifecycle_events_and_hops_on_failure() {
    let codex = provider(Kind::Codex);
    let mut scanner = codex.scanner(true);
    // Lifecycle events leave the head undecided.
    assert_eq!(
        scanner.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"usage\":null}}\n\n"),
        None
    );
    assert_eq!(
        scanner.feed(b"data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"r1\"}}\n\n"),
        None
    );
    // First decisive event is a hopping failure -> Failed(ServerIsOverloaded).
    assert_eq!(
        scanner.feed(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_is_overloaded\"}}}\n\n"),
        Some(Head::Failed(StreamFailure::ServerIsOverloaded))
    );
    assert_eq!(scanner.failure(), Some(StreamFailure::ServerIsOverloaded));

    // Also test top-level `error` event with `code: rate_limit_exceeded`.
    let mut s2 = StreamScanner::codex_events();
    assert_eq!(
        s2.feed(b"data: {\"type\":\"error\",\"code\":\"rate_limit_exceeded\"}\n"),
        Some(Head::Failed(StreamFailure::RateLimitExceeded))
    );
    assert_eq!(s2.failure(), Some(StreamFailure::RateLimitExceeded));

    // Request-fault failure does not hop.
    let mut s3 = StreamScanner::codex_events();
    assert_eq!(
        s3.feed(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_prompt\"}}}\n"),
        Some(Head::Relay)
    );
    assert_eq!(s3.failure(), Some(StreamFailure::Other));
}

#[test]
fn responses_usage_subtracts_cached_tokens_and_books_only_first_terminal_event() {
    let mut scanner = StreamScanner::codex_events();
    scanner.feed(b"data: {\"type\":\"response.created\",\"response\":{\"usage\":null}}\n");
    scanner.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n");
    assert_eq!(scanner.head(), Some(Head::Relay));
    // Realistic turn shape: 54904 input (50000 cached), 132 output (18
    // reasoning).
    scanner.feed(
        br#"data: {"type":"response.completed","response":{"usage":{"input_tokens":54904,"output_tokens":132,"input_tokens_details":{"cached_tokens":50000},"output_tokens_details":{"reasoning_tokens":18}}}}
"#,
    );
    // Duplicate terminal event must NOT overwrite or double-count.
    scanner.feed(
        br#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":1}}}
"#,
    );
    scanner.finish();
    let usage = scanner.usage().unwrap();
    assert_eq!(usage.input(), 4_904);
    assert_eq!(usage.cache_read(), 50_000);
    assert_eq!(usage.cache_creation(), 0);
    assert_eq!(usage.output(), 132);

    // Non-streaming JSON body with `object: "response"` normalizes cached tokens
    // and never falls back to raw fields when all counts are zero.
    let mut json = StreamScanner::codex_json();
    json.feed(br#"{"id":"resp_1","object":"response","usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":150}}}"#);
    json.finish();
    let u = json.usage().unwrap();
    // Cached clamped to prompt (100), leaving 0 uncached input.
    assert_eq!((u.input(), u.cache_read(), u.output()), (0, 100, 20));

    let mut zero = StreamScanner::codex_json();
    zero.feed(
        br#"{"id":"resp_2","object":"response","usage":{"input_tokens":0,"output_tokens":0}}"#,
    );
    zero.finish();
    assert_eq!(zero.usage(), None);
}

#[test]
fn codex_identity_refresh_and_error_helpers_work() {
    let a = Identity::codex(
        Some(AccountUuid::try_from("acct-1").unwrap()),
        Some(AccountUuid::try_from("user-1").unwrap()),
    );
    let b = Identity::codex(
        Some(AccountUuid::try_from("acct-1").unwrap()),
        Some(AccountUuid::try_from("user-2").unwrap()),
    );
    let c = Identity::codex(Some(AccountUuid::try_from("acct-1").unwrap()), None);
    assert_eq!(
        (a.same_account(&b), a.same_account(&c)),
        (Some(false), Some(true))
    );

    let codex = provider(Kind::Codex);
    let rt = RefreshToken::new("rt-old").unwrap();
    let req = codex.refresh_request(&rt, &Uri::from_static(CODEX_TOKEN_ENDPOINT));
    let ok = codex.read_refresh_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        br#"{"access_token":"at-new","expires_in":3600}"#,
        &rt,
        NOW,
    );
    let TokenReply::Granted(tokens) = ok else {
        panic!("expected Granted");
    };
    assert_eq!(
        (
            req.method().clone(),
            tokens.access().expose(),
            tokens.refresh().map(RefreshToken::expose),
        ),
        (Method::POST, "at-new", Some("rt-old"))
    );

    assert_eq!(
        (
            error_type(br#"{"error":{"type":"invalid_request_error","details":{"error_code":"thread_not_found"}}}"#)
                .as_ref()
                .map(Text::as_str),
            error_type(br#"{"error":{"type":"overloaded_error"}}"#)
                .as_ref()
                .map(Text::as_str),
            error_type(br#"{"error":{"type":"has spaces / bad"}}"#),
        ),
        (Some("thread_not_found"), Some("overloaded_error"), None)
    );

    let unsup = render(&Reply::ModelUnsupported {
        model: Some(ModelId::new("gpt-5.4").unwrap()),
    })
    .unwrap();
    let wrong = render(&Reply::PinnedWrongProvider {
        account: AccountId::from(1),
        account_name: AccountName::new("claude-1").unwrap(),
        account_provider: Kind::Anthropic,
        request_provider: Kind::Codex,
        rule: RuleId::try_from("r1").unwrap(),
    })
    .unwrap();
    assert_eq!(
        (unsup.status(), wrong.status()),
        (StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST)
    );
}
