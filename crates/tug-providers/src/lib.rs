//! Provider wire rules for Anthropic, Codex, and compatible backends.
//!
//! This crate owns provider hostnames, endpoint paths, headers, request
//! inspection, credential preparation, quota and reply classification, stream
//! scanning, OAuth sign-in and token refresh, pricing, and proxy-generated
//! error replies.
//!
//! The workspace dependency rule makes this crate the single boundary for
//! provider wire details. No other crate inspects provider hosts, paths, or
//! headers directly. Because the proxy and core call these functions on every
//! request, each reader scans only as far as needed. Request bodies stay in
//! reference-counted buffers that are scanned rather than parsed into a JSON
//! tree or copied unnecessarily. Two operations scan an entire body:
//! tool-block repair (when tool blocks are present) and JSON validation before
//! a thread `continue` rewrite. Both validate without building a tree, and
//! repair allocates only when it removes a block.
//!
//! For valid JSON bodies, the scanner matches standard JSON semantics: escape
//! sequences in keys and values are decoded, and a body that repeats a routed
//! key is rejected because the upstream parser's precedence cannot be relied
//! on. Account UUID splicing likewise replaces only valid UUIDs.
//!
//! Public types never print tokens, authorization codes, request or response
//! bodies, cookies, or email addresses through `Debug` or `Display`.
//! `tests/no_secret_prints.rs` enforces this invariant across the public API.
//! The sole exception is the `http::Request` returned by
//! [`AuthRequest::into_http`] when transmitting an outgoing auth request.
//!
//! This crate stays pure: it never opens network connections, holds state
//! across calls, runs async tasks, or reads the system clock. Callers supply
//! timestamps explicitly, and wire text crosses out through `tug-domain`'s
//! validated types. Provider-agnostic callers dispatch through [`Provider`]
//! and [`provider()`].
//!
//! On the request path, the proxy classifies the target, reads request facts,
//! prepares headers and body for the selected account, classifies the reply
//! head into a domain `Head` for `learn`, and scans the response stream as it
//! relays it. Refused requests map [`Error`] to [`ProxyRefusal::from`],
//! transport failures map through [`Cause`], and pool-level replies are
//! rendered with [`render`]:
//!
//! ```
//! use bytes::Bytes;
//! use http::{HeaderMap, HeaderValue, Method, StatusCode};
//! use tug_domain::Head;
//! use tug_providers::{
//!     AccessToken, OutgoingBody, PathClass, ReplyTo, StreamScanner, WirePolicy, classify_path,
//!     classify_reply, prepare, read_request, reply_head, wants_body,
//! };
//!
//! let target = "/v1/messages?beta=true";
//! let mut headers = HeaderMap::new();
//! headers.insert("x-claude-code-session-id", HeaderValue::from_static("sess-1"));
//! headers.insert("authorization", HeaderValue::from_static("Bearer the-clients-own"));
//! let body = Bytes::from_static(br#"{"model":"claude-opus-5-5","stream":true,"messages":[{"role":"user","content":"hi"}]}"#);
//!
//! assert_eq!(classify_path(&Method::POST, target)?, PathClass::Completion);
//! let facts = read_request(&headers, &body)?;
//! assert!(facts.streams() && facts.conversation().is_some());
//!
//! let outgoing = OutgoingBody::new(target, &headers, body);
//! let token = AccessToken::new("the-accounts-token")?;
//! let policy = WirePolicy::default();
//! let upstream = prepare(&Method::POST, &headers, &outgoing, &token, None, policy);
//! assert_eq!(upstream.headers()["authorization"], "Bearer the-accounts-token");
//!
//! let mut answer = HeaderMap::new();
//! answer.insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("0.25"));
//! let to = ReplyTo::new(&Method::POST, &headers, true);
//! assert!(!wants_body(StatusCode::OK, &answer));
//! let Head::Answered { status: 200, readings } = classify_reply(StatusCode::OK, &answer, None, to)
//! else {
//!     unreachable!("a 200 is served");
//! };
//! assert_eq!(readings.five_hour.used.map(|used| used.value()), Some(0.25));
//!
//! let head = reply_head(StatusCode::OK, &HeaderMap::new(), facts.streams(), policy);
//! let mut scanner = if head.is_stream() { StreamScanner::events() } else { StreamScanner::json() };
//! scanner.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3}}\n");
//! scanner.finish();
//! assert_eq!(scanner.usage().map(|usage| usage.output()), Some(3));
//! # Ok::<(), tug_providers::Error>(())
//! ```

mod api_call;
mod backend_quota;
mod bits;
mod claude_code;
mod claude_sessions;
mod cliproxy;
mod codex;
mod credit;
mod encode;
mod error;
mod host;
mod identity;
mod json;
mod link;
mod model;
mod own_reply;
mod path;
mod plan;
mod pricing;
mod profile;
mod provider;
mod repair;
mod reply;
mod request;
mod resets;
mod rewrite;
mod sign_in;
mod stream;
mod text;
mod title;
mod token;
mod transport;
mod upstream;
mod usage;

pub use api_call::{
    API_CALL_MAX_REPLY_BYTES, API_CALL_TIMEOUT, ApiTarget, ApiTargetError,
    build_api_request_headers, parse_api_method, resolve_api_target, sanitize_api_response_headers,
};
pub use backend_quota::{
    BACKEND_BALANCE_MAX_TIMEOUT, BACKEND_QUOTA_RESPONSE_LIMIT, BACKEND_QUOTA_TIMEOUT,
    BackendBalance, BackendQuota, BackendQuotaPlan, BackendQuotaWindow, BackendQuotaWindows,
    backend_quota_headers, backend_quota_plan, format_until_ms, has_backend_quota,
    merge_backend_balance, money_text,
};
pub use claude_code::{
    CONFIG_IN_HOME, KEYCHAIN_SERVICE, STORED_LOGIN_FILE, StoredLogin, keychain_lookups,
    read_stored_login,
};
pub use claude_sessions::{ProcessSession, read_process_session, sessions_dir};
pub use cliproxy::{
    CliProxyUrlTarget, classify_cliproxy_url, claude_usage_payload, codex_usage_payload,
    format_iso_utc,
};
pub use codex::{
    CODEX_AUTHORIZE_URL, CODEX_CALLBACK_PATH, CODEX_CALLBACK_PORT, CODEX_CALLBACK_SIGNED_IN,
    CODEX_CLIENT_ID, CODEX_CONFIG_DIR, CODEX_REDIRECT_URI, CODEX_RESET_CLAIM_TIMEOUT,
    CODEX_RESET_CREDITS_CONSUME_URL, CODEX_RESET_CREDITS_URL, CODEX_SCOPES,
    CODEX_STORED_LOGIN_FILE, CODEX_TOKEN_ENDPOINT, CODEX_USAGE_URL, CodexAnswer, CodexCallback,
    CodexPaste, CodexPasteRefusal, CodexResetConsume, CodexResetConsumeReply, CodexResetDetails,
    CodexResetDetailsReply, CodexSignIn, CodexStoredLogin, CodexTokenReply, CodexUsageReply,
    CodexWindow, CodexWsClientFrame, CodexWsErrorCode, CodexWsServerEvent,
    SEC_WEBSOCKET_ACCEPT_HEADER, SEC_WEBSOCKET_KEY_HEADER, X_CODEX_TURN_STATE_HEADER,
    classify_codex_failed_body, classify_codex_reply, codex_refresh_request,
    codex_reset_consume_request, codex_reset_consume_url, codex_reset_credits_request,
    codex_reset_credits_url, codex_unsupported_model, codex_usage_request, codex_usage_url,
    codex_warmup_auth_json, codex_ws_error_frame, codex_ws_previous_response_not_found_frame,
    codex_ws_refusal_frame, inspect_codex_ws_server_frame, normalize_codex_usage_payload,
    read_codex_quota, read_codex_reset_consume_reply, read_codex_reset_details_reply,
    read_codex_stored_login, read_codex_token_reply, read_codex_usage_reply,
    read_codex_ws_client_frame, read_codex_ws_handshake_facts, strip_codex_ws_turn_state,
    wants_codex_body, window_bucket,
};
pub use credit::{
    ADMIN_API_VERSION, COST_REPORT_MAX_PAGES, COST_REPORT_PAGE_LIMIT, COST_REPORT_PATH,
    COST_REPORT_RESPONSE_LIMIT, CostReportError, CostReportErrorKind, CostReportPage,
    CostReportWorkspace, DEFAULT_CREDIT_REFRESH_MINUTES, MAX_CREDIT_BACKOFF_MS,
    MAX_CREDIT_REFRESH_MINUTES, MAX_UNPRICED_MODELS, MIN_CREDIT_REFRESH_MINUTES,
    OTHER_UNPRICED_MODELS, cost_report_headers, cost_report_uri, cycle_bounds, days_in_month,
    format_iso_utc as format_credit_iso_utc, parse_cost_report_page, parse_cycle_start_date,
    parse_iso_ms, scrub_admin_secret, utc_date_ms, utc_ymd,
};
pub use error::Error;
pub use host::{
    API_ORIGIN, CERTIFICATE_HOSTS, CODEX_ORIGIN, INTERCEPTED_HOSTS, NEVER_INTERCEPTED_HOSTS,
    client_passthrough_origin, intercept_hosts, is_never_intercepted, provider_for_host,
};
pub use identity::{AccountUuid, Identity, OrgUuid, parse_workspace_id};
pub use model::{family_sample_models, known_model_ids, known_models, model, sample_models};
pub use own_reply::{
    DRAIN_RETRY_AFTER_SECONDS, OwnReply, ProxyRefusal, prompt_too_long_reply, render,
};
pub use path::{
    CODEX_PREFIX, PathClass, PathShape, classification_form, classify_codex_path, classify_path,
    is_messages_path, is_pooled_websocket, is_valid_upgrade_target, path_shape, provider_for_path,
    rejects_upgrade,
};
pub use plan::{plan_weight, subscription_name};
pub use pricing::{
    LimitCost, has_price, limit_cost_micro, price_key, price_tokens_micro, price_usage_cents,
    price_usage_micro,
};
pub use profile::{PROFILE_URL, Profile, ProfileReply, profile_request, profile_url, read_profile};
pub use provider::{Anthropic, CODEX_HEADERS_TIMEOUT, Codex, Provider, provider};
pub use reply::{
    ERROR_BODY_LIMIT, ReplyTo, classify_failed_body, classify_reply, error_type, read_quota,
    read_response_identity, wants_body,
};
pub use request::{
    CallerId, RequestFacts, Role, RoutedKey, Thread, read_caller, read_codex_request, read_request,
    read_role,
};
pub use resets::{
    CLAUDE_RESET_CLAIM_TIMEOUT, CLAUDE_RESET_PROGRAM, CLAUDE_RESET_STATUS_URL, ClaudeResetClaim,
    ClaudeResetClaimReply, ClaudeResetStatusReply, claude_reset_claim_request,
    claude_reset_claim_url, claude_reset_status_request, claude_reset_status_url,
    is_valid_claude_grant_id, is_valid_claude_request_id, parse_claude_reset_status,
    read_claude_reset_claim_reply, read_claude_reset_status_reply,
};
pub use rewrite::{
    RewriteConfig, is_anthropic_default_host, is_local_upstream, mapped_model,
    refuses_thread_continue, rewrite_body, thread_unsupported_reply, upstream_host,
};
pub use sign_in::{
    AUTHORIZE_URL, Answer, CALLBACK_BAD_REQUEST, CALLBACK_FAILED, CALLBACK_NOT_FOUND,
    CALLBACK_SIGNED_IN, CALLBACK_SUCCESS, CALLBACK_WRONG_STATE, Callback, CallbackPage,
    LONG_LIVED_EXPIRES_IN, LONG_LIVED_SCOPES, LONG_LIVED_SLACK_SECS, LONG_LIVED_WARN_DAYS,
    MANUAL_REDIRECT, Paste, PasteRefusal, Redirect, SCOPES, SignIn, check_long_lived_lifetime,
};
pub use stream::{
    HEAD_WAIT, Head, InferenceGeo, ServiceTier, Speed, StreamFailure, StreamScanner, Usage,
};
pub use title::{TRANSCRIPT_TAIL, TitleFiles, projects_dir, read_sidecar, read_transcript_tail};
pub use token::{
    AccessToken, AuthRequest, CLIENT_ID, Grant, REFRESH_PAUSES, REFRESH_TIMEOUT, RENEW_AHEAD,
    RefreshToken, TOKEN_ENDPOINT, TokenRefusal, TokenReply, Tokens, read_token_reply,
    refresh_request,
};
pub use transport::Cause;
pub use upstream::{
    API_KEY_HEADER, CORRELATION_HEADER, OutgoingBody, ReplyHead, Upstream, UpstreamBody,
    WirePolicy, apply_pool_quota_headers, client_headers, client_refresh_headers,
    codex_ws_template_headers, is_reserved_dimension_header, prepare, prepare_api_key,
    prepare_codex, prepare_codex_ws_reply_headers, prepare_codex_ws_upgrade, reply_head,
    strip_extra_headers, strip_nominated_hop_headers, strip_overage_headers, upgrade_reply_headers,
    upgrade_reply_headers_with, upgrade_request_headers,
};
pub use usage::{
    OAUTH_USAGE_BETA, PROBE_TIMEOUT, USAGE_URL, USAGE_USER_AGENT, UsageReply, format_money,
    normalize_usage_payload, read_usage_reply, usage_request, usage_url,
};
