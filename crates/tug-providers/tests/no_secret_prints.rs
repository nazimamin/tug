//! Nothing this crate returns prints a secret, a body, a header value or an
//! email address through `Debug` or `Display`.
//!
//! Each public type that can hold such data is built here from inputs that
//! carry marked values, a token, a code, a body, a cookie and an address,
//! each a distinctive string, and formatted with `{:?}`, `{:#?}` and, where
//! it has one, `Display`. A marked value in any of them, or its bytes
//! printed as numbers, fails the test.
//!
//! How a new type cannot be forgotten: a public type is reachable from
//! another crate only through a `pub use` in `src/lib.rs`, and the second
//! test reads those lines. It fails until each type they name is either
//! formatted in the first test, where the harness records it, or listed in
//! [`HOLDS_NOTHING_SECRET`] with the reason it needs no check. A new type
//! that derives `Debug` over a token, a body, a cookie or an address must be
//! formatted here, and then fails the marks.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::collections::BTreeSet;
use std::fmt::{Debug, Display};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use serde_json::Value;
use tug_domain::Time;
use tug_providers::{
    AccountUuid, CLAUDE_RESET_STATUS_URL, CODEX_RESET_CREDITS_CONSUME_URL, CODEX_RESET_CREDITS_URL,
    CODEX_TOKEN_ENDPOINT, CODEX_USAGE_URL, Callback, ClaudeResetClaimReply, CodexCallback,
    CodexPaste, CodexResetConsumeReply, CodexResetDetailsReply, CodexSignIn, CodexTokenReply,
    Error, Grant, OrgUuid, OutgoingBody, PROFILE_URL, Paste, ProfileReply, ProxyRefusal, RoutedKey,
    SignIn, StreamScanner, TOKEN_ENDPOINT, TokenReply, USAGE_URL, WirePolicy,
    claude_reset_claim_request, claude_reset_claim_url, claude_reset_status_request,
    client_headers, codex_refresh_request, codex_reset_consume_request,
    codex_reset_credits_request, codex_usage_request, codex_ws_template_headers,
    inspect_codex_ws_server_frame, path_shape, prepare, prepare_api_key, prepare_codex,
    prepare_codex_ws_reply_headers, prepare_codex_ws_upgrade, profile_request,
    read_claude_reset_claim_reply, read_claude_reset_status_reply, read_codex_request,
    read_codex_reset_consume_reply, read_codex_reset_details_reply, read_codex_stored_login,
    read_codex_token_reply, read_codex_usage_reply, read_codex_ws_client_frame,
    read_codex_ws_handshake_facts, read_profile, read_request, read_stored_login, read_token_reply,
    read_usage_reply, refresh_request, reply_head, upgrade_reply_headers, upgrade_request_headers,
    usage_request,
};

const ACCESS_TOKEN: &str = "MARK-ACCESS-TOKEN";
const REFRESH_TOKEN: &str = "MARK-REFRESH-TOKEN";
const CODE: &str = "MARK-SIGN-IN-CODE";
const PROMPT: &str = "MARK-PROMPT-TEXT";
const COOKIE: &str = "MARK-COOKIE";
const SET_COOKIE: &str = "MARK-SET-COOKIE";
const CLIENT_BEARER: &str = "MARK-CLIENT-BEARER";
const EMAIL: &str = "mark-address@example.com";
const REPLY: &str = "MARK-REPLY-TEXT";

/// The public types that need no check, each with the reason.
const HOLDS_NOTHING_SECRET: [(&str, &str); 42] = [
    ("AccountUuid", "an account's ID, which the status shows"),
    (
        "CliProxyUrlTarget",
        "closed enum of read-only usage endpoint classifications; holds no URL or secret",
    ),
    (
        "InferenceGeo",
        "closed enum of Anthropic inference geography names; holds no input text",
    ),
    (
        "LimitCost",
        "integer microdollars and optional static ceiling reason; holds no secret",
    ),
    (
        "ServiceTier",
        "closed enum of Anthropic service tier names; holds no input text",
    ),
    (
        "Speed",
        "closed enum of Anthropic speed modes; holds no input text",
    ),
    (
        "Anthropic",
        "unit struct implementing Provider, holds no data",
    ),
    (
        "ApiTarget",
        "validated provider host and path with userinfo rejected; holds no credential or body",
    ),
    (
        "ApiTargetError",
        "static validation failure reason; holds no input text or credential",
    ),
    (
        "CallbackPage",
        "a status, headers and a body, all constants of this crate",
    ),
    (
        "CallerId",
        "the client's own request ID, 128 plain characters at most, echoed on every reply",
    ),
    ("Cause", "a kind of transport failure, no data from outside"),
    ("Codex", "unit struct implementing Provider, holds no data"),
    (
        "CodexPasteRefusal",
        "a Codex sign-in refusal in the provider's words, cleaned, shown to the person signing in",
    ),
    (
        "CodexWindow",
        "five-hour or weekly window label, no data from outside",
    ),
    (
        "CodexWsErrorCode",
        "closed enum of retryable Codex WebSocket error codes; holds no input text",
    ),
    ("Head", "a stream head's verdict, no data from outside"),
    (
        "Identity",
        "account, org, workspace, and ChatGPT IDs and an organization's name, which the status shows",
    ),
    ("OrgUuid", "an organization's ID, which the status shows"),
    (
        "PasteRefusal",
        "a sign-in refusal in the provider's words, cleaned, shown to the person signing in",
    ),
    ("PathClass", "a kind of path, no data from outside"),
    (
        "ProcessSession",
        "a local process ID, session ID, working folder, and start time shown in session lists",
    ),
    ("Provider", "provider wire trait, holds no data"),
    (
        "ProxyRefusal",
        "a kind of refusal, a key's name, a wait, or the destination a client asked to be \
         forwarded to and why it was refused, made safe",
    ),
    ("Redirect", "a port on this machine"),
    ("ReplyTo", "two flags, no data from outside"),
    ("Role", "main or subagent, no data from outside"),
    ("RoutedKey", "the name of a key, no data from outside"),
    (
        "StreamFailure",
        "a kind of stream failure, no data from outside",
    ),
    ("Thread", "a message ID, which the session list shows"),
    (
        "TitleFiles",
        "the paths of a session's title files, built from its UUID",
    ),
    (
        "TokenRefusal",
        "the token endpoint's code and words, cleaned, shown to the operator",
    ),
    ("Usage", "token counts"),
    (
        "BackendBalance",
        "a formatted third-party balance figure shown in status output",
    ),
    (
        "BackendQuota",
        "normalized third-party quota label, text, and utilization shown in status output",
    ),
    (
        "BackendQuotaWindow",
        "numeric utilization and reset timestamp for a third-party backend window",
    ),
    (
        "BackendQuotaWindows",
        "optional five-hour, weekly, and monthly backend quota windows",
    ),
    (
        "CostReportErrorKind",
        "category tag for an Admin API cost-report failure, no data from outside",
    ),
    (
        "CostReportPage",
        "summed cents, bucket count, and pagination token from a cost report reply",
    ),
    (
        "CostReportWorkspace",
        "workspace scope selector for an Admin API cost report, no credentials",
    ),
    (
        "RewriteConfig",
        "borrowed model_map and strip_request_fields configuration, no credentials",
    ),
    ("WirePolicy", "three flags, no data from outside"),
];

/// Formats values and fails on any mark in what they print.
struct Harness {
    marks: Vec<String>,
    formatted: BTreeSet<String>,
}

impl Harness {
    fn new() -> Harness {
        let marks = [
            ACCESS_TOKEN,
            REFRESH_TOKEN,
            CODE,
            PROMPT,
            COOKIE,
            SET_COOKIE,
            CLIENT_BEARER,
            EMAIL,
            REPLY,
        ]
        .map(str::to_owned)
        .to_vec();
        Harness {
            marks,
            formatted: BTreeSet::new(),
        }
    }

    fn mark(&mut self, secret: &str) {
        self.marks.push(secret.to_owned());
    }

    fn check(&self, what: &str, printed: &str) {
        let squeezed: String = printed.chars().filter(|c| !c.is_whitespace()).collect();
        for mark in &self.marks {
            let as_numbers: Vec<String> = mark.bytes().map(|b| b.to_string()).collect();
            assert!(
                !printed.contains(mark.as_str()),
                "{what} prints {mark}: {printed}"
            );
            assert!(
                !squeezed.contains(&as_numbers.join(",")),
                "{what} prints the bytes of {mark}: {printed}"
            );
        }
    }

    fn debug<T: Debug>(&mut self, value: &T) {
        let name = std::any::type_name::<T>();
        self.check(name, &format!("{value:?}"));
        self.check(name, &format!("{value:#?}"));
        if let Some(path) = name.strip_prefix("tug_providers::") {
            let short = path.rsplit("::").next().unwrap_or(path);
            self.formatted
                .insert(short.split('<').next().unwrap_or(short).to_owned());
        }
    }

    fn display<T: Debug + Display>(&mut self, value: &T) {
        self.debug(value);
        self.check(std::any::type_name::<T>(), &value.to_string());
    }
}

/// The type names `src/lib.rs` re-exports: each name in a `pub use` that
/// starts with a capital and is not all capitals.
fn public_types() -> BTreeSet<String> {
    let lib = include_str!("../src/lib.rs");
    let mut names = BTreeSet::new();
    for statement in lib.split("\npub use ").skip(1) {
        let items = statement.split(';').next().unwrap();
        let list = match items.split_once('{') {
            Some((_, inner)) => inner.trim_end().trim_end_matches('}'),
            None => items.rsplit("::").next().unwrap(),
        };
        for item in list.split(',') {
            let name = item.trim();
            if name.starts_with(char::is_uppercase) && name.chars().any(char::is_lowercase) {
                names.insert(name.to_owned());
            }
        }
    }
    names
}

fn client_request() -> (HeaderMap, Bytes) {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static("0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b"),
    );
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {CLIENT_BEARER}")).unwrap(),
    );
    headers.insert(
        "cookie",
        HeaderValue::from_str(&format!("sessionKey={COOKIE}")).unwrap(),
    );
    let body = format!(
        r#"{{"model":"claude-opus-5-5","stream":true,"metadata":{{"user_id":"{{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\",\"email\":\"{EMAIL}\"}}"}},"messages":[{{"role":"user","content":"{PROMPT}"}}]}}"#
    );
    (headers, Bytes::from(body))
}

/// The types that hold a token, a code, a verifier or a sign-in's state.
fn tokens_and_sign_in(harness: &mut Harness) {
    let now = Time::from_millis(1_700_000_000_000);
    let granted = format!(
        r#"{{"access_token":"{ACCESS_TOKEN}","refresh_token":"{REFRESH_TOKEN}","expires_in":3600}}"#
    );
    let reply = read_token_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        granted.as_bytes(),
        Grant::SignIn,
        now,
    );
    harness.debug(&reply);
    let TokenReply::Granted(tokens) = reply else {
        panic!("the grant was refused");
    };
    harness.debug(&tokens);
    harness.debug(tokens.access());
    let refresh = tokens.refresh().unwrap();
    harness.debug(refresh);
    harness.debug(&Grant::Refresh(refresh));
    let endpoint = Uri::from_static(TOKEN_ENDPOINT);
    harness.debug(&refresh_request(refresh, &endpoint));
    harness.debug(&profile_request(
        tokens.access(),
        &Uri::from_static(PROFILE_URL),
    ));
    harness.debug(&usage_request(
        tokens.access(),
        &Uri::from_static(USAGE_URL),
    ));
    let usage_body = format!(
        r#"{{"five_hour":{{"utilization":20}},"cedar_ember":{{"eligible":true,"next_grant_id":"{CODE}","grants":[{{"id":"{CODE}","resets_left":1,"usable_now":true}}]}}}}"#
    );
    harness.debug(&read_usage_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        usage_body.as_bytes(),
        now,
    ));
    if let Some(codex_req) = codex_usage_request(
        tokens.access(),
        "acct-1",
        &Uri::from_static(CODEX_USAGE_URL),
    ) {
        harness.debug(&codex_req);
    }
    harness.debug(&read_codex_usage_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        br#"{"plan_type":"pro","rate_limit":{"primary_window":{"used_percent":10,"limit_window_seconds":18000}}}"#,
        now,
    ));
    harness.debug(&claude_reset_status_request(
        tokens.access(),
        &Uri::from_static(CLAUDE_RESET_STATUS_URL),
    ));
    harness.debug(&read_claude_reset_status_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        usage_body.as_bytes(),
        now,
    ));
    let org = OrgUuid::try_from("11111111-2222-3333-4444-555555555555").unwrap();
    let claim_url =
        claude_reset_claim_url(&Uri::from_static("https://api.anthropic.com"), &org).unwrap();
    if let Some(claim_req) = claude_reset_claim_request(tokens.access(), "g-1", "req-1", &claim_url)
    {
        harness.debug(&claim_req);
    }
    let claim_reply = read_claude_reset_claim_reply(
        StatusCode::OK,
        br#"{"result":"reset","resets_left":0,"cleared":["seven_day"]}"#,
    );
    harness.debug(&claim_reply);
    if let ClaudeResetClaimReply::Ok(claim) = &claim_reply {
        harness.debug(claim);
    }
    if let Some(codex_credits_req) = codex_reset_credits_request(
        tokens.access(),
        "acct-1",
        &Uri::from_static(CODEX_RESET_CREDITS_URL),
    ) {
        harness.debug(&codex_credits_req);
    }
    let details_reply = read_codex_reset_details_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        br#"{"available_count":1,"credits":[{"id":"cred-1","status":"available"}]}"#,
        now,
    );
    harness.debug(&details_reply);
    if let CodexResetDetailsReply::Ok(details) = &details_reply {
        harness.debug(details);
    }
    if let Some(consume_req) = codex_reset_consume_request(
        tokens.access(),
        "acct-1",
        Some("cred-1"),
        "req-1",
        &Uri::from_static(CODEX_RESET_CREDITS_CONSUME_URL),
    ) {
        harness.debug(&consume_req);
    }
    let consume_reply =
        read_codex_reset_consume_reply(StatusCode::OK, br#"{"code":"reset","windows_reset":2}"#);
    harness.debug(&consume_reply);
    if let CodexResetConsumeReply::Ok(consume) = &consume_reply {
        harness.debug(consume);
    }

    let sign_in = SignIn::new([1; 32], [2; 32]);
    let state = sign_in.state().to_owned();
    harness.mark(&state);
    let paste = sign_in.read_paste(&format!("{CODE}#{state}"), None);
    harness.debug(&paste);
    let Paste::Code(answer) = paste else {
        panic!("the paste was not a code");
    };
    harness.debug(&answer);
    let exchange = sign_in.exchange_request(&answer, &endpoint);
    let body: Value = serde_json::from_slice(exchange.into_http().body()).unwrap();
    harness.mark(body["code_verifier"].as_str().unwrap());
    harness.debug(&sign_in);
    harness.debug(&sign_in.exchange_request(&answer, &endpoint));
    let callback = sign_in.read_callback(&format!("/callback?code={CODE}&state={state}"), 9);
    assert!(matches!(callback, Callback::Code(_)));
    harness.debug(&callback);

    let profile = format!(
        r#"{{"account":{{"uuid":"account-1","email":"{EMAIL}","display_name":"Mark Person"}},"organization":{{"uuid":"org-1","name":"Acme"}}}}"#
    );
    let reply = read_profile(StatusCode::OK, profile.as_bytes());
    harness.debug(&reply);
    let ProfileReply::Profile(profile) = reply else {
        panic!("no profile");
    };
    harness.debug(&profile);

    codex_tokens_and_sign_in(harness, now);
}

fn codex_tokens_and_sign_in(harness: &mut Harness, now: Time) {
    let jwt_payload = format!(
        r#"{{"email":"{EMAIL}","https://api.openai.com/auth":{{"chatgpt_account_id":"acct-1","chatgpt_user_id":"user-1","chatgpt_plan_type":"pro"}}}}"#
    );
    let b64 = |bytes: &[u8]| -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut s = String::new();
        for c in bytes.chunks(3) {
            let g = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..=c.len() {
                s.push(char::from(A[((g >> (18 - 6 * i)) & 63) as usize]));
            }
        }
        s
    };
    let id_token = format!("{}.{}.sig", b64(b"{}"), b64(jwt_payload.as_bytes()));
    let granted = format!(
        r#"{{"access_token":"{ACCESS_TOKEN}","refresh_token":"{REFRESH_TOKEN}","expires_in":3600,"id_token":"{id_token}"}}"#
    );
    let reply = read_codex_token_reply(
        StatusCode::OK,
        &HeaderMap::new(),
        granted.as_bytes(),
        Grant::SignIn,
        now,
    );
    harness.debug(&reply);
    let CodexTokenReply::Granted { tokens, profile } = reply else {
        panic!("codex grant was refused");
    };
    harness.debug(&tokens);
    harness.debug(profile.as_ref());
    let codex_endpoint = Uri::from_static(CODEX_TOKEN_ENDPOINT);
    harness.debug(&codex_refresh_request(
        tokens.refresh().unwrap(),
        &codex_endpoint,
    ));

    let codex_sign_in = CodexSignIn::new([3; 32], [4; 32]);
    let state = codex_sign_in.state().to_owned();
    harness.mark(&state);
    let paste = codex_sign_in.read_paste(&format!(
        "http://localhost:1455/auth/callback?code={CODE}&state={state}"
    ));
    harness.debug(&paste);
    let CodexPaste::Code(answer) = paste else {
        panic!("codex paste was not a code");
    };
    harness.debug(&answer);
    let exchange = codex_sign_in.exchange_request(&answer, &codex_endpoint);
    let body: Value = serde_json::from_slice(exchange.into_http().body()).unwrap();
    harness.mark(body["code_verifier"].as_str().unwrap());
    harness.debug(&codex_sign_in);
    harness.debug(&codex_sign_in.exchange_request(&answer, &codex_endpoint));
    let cb = codex_sign_in.read_callback(&format!("/auth/callback?code={CODE}&state={state}"));
    assert!(matches!(cb, CodexCallback::Code(_)));
    harness.debug(&cb);

    let stored_doc = format!(
        r#"{{"tokens":{{"access_token":"{ACCESS_TOKEN}","refresh_token":"{REFRESH_TOKEN}","id_token":"{id_token}","account_id":"acct-1"}}}}"#
    );
    let stored = read_codex_stored_login(stored_doc.as_bytes())
        .unwrap()
        .unwrap();
    harness.debug(&stored);
    harness.debug(stored.profile());
}

/// Claude Code's stored login, read from a document that holds marked
/// tokens, and the error of a document cut short.
fn stored_login(harness: &mut Harness) {
    let now = Time::from_millis(1_700_000_000_000);
    let document = format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{ACCESS_TOKEN}","refreshToken":"{REFRESH_TOKEN}","expiresAt":1700003600000,"refreshTokenExpiresAt":1702592000000,"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}}}"#
    );
    let read = read_stored_login(document.as_bytes(), now);
    harness.debug(&read);
    let login = read.unwrap().unwrap();
    harness.debug(&login);
    harness.debug(login.access());
    harness.debug(&login.refresh());
    let cut = document.get(..document.len() / 2).unwrap();
    harness.display(&read_stored_login(cut.as_bytes(), now).unwrap_err());
}

/// The types that hold a request's body or headers, or a reply's.
fn requests_and_replies(harness: &mut Harness) {
    let (headers, body) = client_request();
    harness.debug(&read_request(&headers, &body).unwrap());
    let outgoing = OutgoingBody::new("/v1/messages", &headers, body);
    harness.debug(&outgoing);
    let token = tug_providers::AccessToken::new(ACCESS_TOKEN).unwrap();
    let account = AccountUuid::try_from("11111111-2222-3333-4444-555555555555").unwrap();
    let upstream = prepare(
        &Method::POST,
        &headers,
        &outgoing,
        &token,
        Some(&account),
        WirePolicy::pooled(true, true, true),
    );
    harness.debug(&upstream);
    // A header map is `http`'s own type; the bearer and the cookie in it are
    // marked sensitive, so its `Debug` prints neither.
    harness.debug(upstream.headers());
    harness.debug(&upstream.into_parts().1);
    let api_upstream = prepare_api_key(
        &Method::POST,
        &headers,
        &outgoing,
        &token,
        WirePolicy::pooled(true, true, true),
    );
    harness.debug(&api_upstream);
    harness.debug(api_upstream.headers());
    harness.debug(&client_headers(&headers));
    harness.debug(&upgrade_request_headers(&headers));

    let mut reply = HeaderMap::new();
    reply.insert(
        "set-cookie",
        HeaderValue::from_str(&format!("__cf_bm={SET_COOKIE}")).unwrap(),
    );
    reply.insert(
        "content-type",
        HeaderValue::from_static("text/event-stream"),
    );
    let head = reply_head(
        StatusCode::OK,
        &reply,
        true,
        WirePolicy::client_credential(),
    );
    harness.debug(&head);
    harness.debug(head.headers());
    harness.debug(&upgrade_reply_headers(&reply));

    let mut events = StreamScanner::events();
    events.feed(
        format!(r#"data: {{"type":"content_block_delta","delta":{{"text":"{REPLY}"#).as_bytes(),
    );
    harness.debug(&events);
    let mut json = StreamScanner::json();
    json.feed(
        format!(r#"{{"id":"msg_1","type":"message","content":[{{"text":"{REPLY}"#).as_bytes(),
    );
    harness.debug(&json);

    let codex_body = Bytes::from(format!(
        r#"{{"model":"gpt-5.4","stream":true,"input":"{PROMPT}"}}"#
    ));
    harness.debug(&read_codex_request(&headers, &codex_body).unwrap());
    let raw = OutgoingBody::raw(codex_body);
    let codex_up = prepare_codex(
        &Method::POST,
        &headers,
        &raw,
        &token,
        Some(&account),
        WirePolicy::pooled(true, true, true),
    );
    harness.debug(&codex_up);
    harness.debug(codex_up.headers());
    let mut codex_sse = StreamScanner::codex_events();
    codex_sse.feed(
        format!(r#"data: {{"type":"response.output_text.delta","delta":"{REPLY}"#).as_bytes(),
    );
    harness.debug(&codex_sse);

    let ws_template = codex_ws_template_headers(&headers, &[]);
    harness.debug(&ws_template);
    let ws_up = prepare_codex_ws_upgrade(
        &ws_template,
        &token,
        Some(account.as_str()),
        "dGhlIHNhbXBsZSBub25jZQ==",
        WirePolicy::pooled(true, true, true),
    );
    harness.debug(&ws_up);
    harness.debug(&prepare_codex_ws_reply_headers(
        &reply,
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
        true,
    ));
    harness.debug(&read_codex_ws_handshake_facts(&headers));
    let ws_client_frame = read_codex_ws_client_frame(
        &format!(
            r#"{{"type":"response.create","model":"gpt-5.4","previous_response_id":"resp_1","input":[{{"role":"user","content":"{PROMPT}"}}]}}"#
        ),
        &headers,
    );
    harness.debug(&ws_client_frame);
    let ws_server_event = inspect_codex_ws_server_frame(
        &format!(
            r#"{{"type":"codex.response.metadata","headers":{{"set-cookie":"__cf_bm={SET_COOKIE}","x-codex-primary-used-percent":"25"}},"delta":"{REPLY}"}}"#
        ),
        None,
        tug_providers::ReplyTo::new(&Method::POST, &HeaderMap::new(), true),
    );
    harness.debug(&ws_server_event);

    let own = ProxyRefusal::BodyTooLarge.reply();
    let printed = format!("{own:?} {own:#?}");
    assert!(!printed.contains("Request body too large"), "{printed}");
    harness.debug(&own);
    harness.display(&Error::RepeatedKey(RoutedKey::Model));
    harness.display(&path_shape(&format!(
        "/api/eval/sdk-{ACCESS_TOKEN}?q={PROMPT}"
    )));
    let quota_plan =
        tug_providers::backend_quota_plan("https://api.deepseek.com/anthropic", ACCESS_TOKEN)
            .unwrap();
    harness.debug(&quota_plan);
    let credit_err = tug_providers::CostReportError::new(
        tug_providers::CostReportErrorKind::Credential,
        Some(401),
        &format!("rejected {ACCESS_TOKEN}"),
        Some(ACCESS_TOKEN),
    );
    harness.debug(&credit_err);
}

#[test]
fn no_public_type_prints_a_token_a_body_a_cookie_or_an_address() {
    let mut harness = Harness::new();
    tokens_and_sign_in(&mut harness);
    stored_login(&mut harness);
    requests_and_replies(&mut harness);
    let public = public_types();
    let unchecked: Vec<&String> = public
        .iter()
        .filter(|name| !harness.formatted.contains(*name))
        .filter(|name| {
            !HOLDS_NOTHING_SECRET
                .iter()
                .any(|(exempt, _)| exempt == name)
        })
        .collect();
    assert!(
        unchecked.is_empty(),
        "public types neither formatted here nor in HOLDS_NOTHING_SECRET: {unchecked:?}"
    );
}

#[test]
fn a_stored_login_never_prints_a_token() {
    let mut harness = Harness::new();
    stored_login(&mut harness);
    assert!(harness.formatted.contains("StoredLogin"));
}

#[test]
fn every_name_in_the_lists_is_a_public_type() {
    let public = public_types();
    assert!(public.len() > 30, "{public:?}");
    for (name, _) in HOLDS_NOTHING_SECRET {
        assert!(public.contains(name), "{name} is not re-exported by lib.rs");
    }
}
