//! `callback.net` OAuth2 poll-token authentication and REST API client.
//! - Public OAuth2 app ID `oaap-l33xry-xwk5-cvjc-b63o-roumhmtu` (overridable
//!   via `TUG_CALLBACK_CLIENT_ID` / `TEAMROUTER_CALLBACK_CLIENT_ID` /
//!   `CALLBACK_CLIENT_ID`).
//! - Default origin `https://www.callback.net` (overridable via `[test]
//!   callback_upstream` in testing mode or `TUG_CALLBACK_API_BASE` /
//!   `TEAMROUTER_CALLBACK_API_BASE` / `CALLBACK_API_BASE`). An invalid
//!   non-empty override is strictly refused and NEVER falls back to the default
//!   origin.
//! - Poll-token OAuth2 sign-in with `xox` short-URL regex validation and
//!   fallback to `<base>/_rest/OAuth2:auth?...`.
//! - Proactive 2-minute renewal coalesced per refresh token, 1-shot reactive
//!   retry on `token_expired` or `401/403` past lifetime, `OAuth2:me` userinfo,
//!   and best-effort `OAuth2:revoke` logout.

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{Method, Request, Uri};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use tug_domain::{Text, Time};

use crate::net::{CallError, Chunks, Connector, Lane, Origin};

/// Public OAuth2 client ID shared with Tug.
pub const CALLBACK_CLIENT_ID: &str = "oaap-l33xry-xwk5-cvjc-b63o-roumhmtu";

/// Default `callback.net` origin.
pub const CALLBACK_DEFAULT_BASE: &str = "https://www.callback.net";

/// REST API path prefix.
pub const REST_PREFIX: &str = "/_special/rest/";

/// OAuth2 scope requested on sign-in.
pub const CALLBACK_SCOPE: &str = "profile user_credentials";

/// Per-request timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum response body size.
pub const MAX_REPLY_BYTES: usize = 1 << 20;

/// Pause between empty poll replies.
pub const POLL_PAUSE: Duration = Duration::from_secs(1);

/// Default poll token lifetime if omitted.
pub const DEFAULT_POLL_LIFETIME_S: u64 = 900;

/// Proactive access-token renewal margin.
pub const RENEW_AHEAD_MS: i64 = 120_000;

const SEC_REST_HTTP: HeaderName = HeaderName::from_static("sec-rest-http");

/// In-memory representation of `<state_dir>/callback.json`. Never prints
/// tokens in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackToken {
    /// Bearer access token.
    pub access_token: String,
    /// Optional refresh token.
    pub refresh_token: Option<String>,
    /// Token type (usually `"Bearer"`).
    pub token_type: Option<String>,
    /// Stated lifetime of `access_token` in seconds.
    pub expires_in: Option<u64>,
    /// OAuth2 client ID the token belongs to.
    pub client_id: String,
    /// Epoch ms when `access_token` was obtained.
    pub obtained_at: Time,
    /// Epoch ms when this sign-in started. Preserved across token renewals and
    /// replaced on each new sign-in.
    pub signed_in_at: Option<Time>,
}

impl fmt::Debug for CallbackToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackToken")
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("client_id", &self.client_id)
            .field("obtained_at", &self.obtained_at)
            .field("signed_in_at", &self.signed_in_at)
            .finish()
    }
}

impl CallbackToken {
    /// Session tag identifying this sign-in.
    #[must_use]
    pub fn session_key(&self) -> String {
        self.signed_in_at
            .map(|t| t.as_millis().to_string())
            .unwrap_or_default()
    }

    /// Whether `access_token` is within `margin_ms` of its stated lifetime.
    #[must_use]
    pub fn is_lapsed(&self, now: Time, margin_ms: i64) -> bool {
        let Some(lifetime_s) = self.expires_in.filter(|&s| s > 0) else {
            return false;
        };
        let Some(lifetime_ms) = i64::try_from(lifetime_s)
            .ok()
            .and_then(|s| s.checked_mul(1000))
        else {
            return false;
        };
        let deadline = self
            .obtained_at
            .as_millis()
            .saturating_add(lifetime_ms)
            .saturating_sub(margin_ms);
        now.as_millis() >= deadline
    }
}

/// Sanitized OpenID userinfo returned by `GET OAuth2:me`. Redacts `email` in
/// `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CallbackUser {
    /// Subject ID (`sub`), sanitized and capped at 120 chars.
    pub id: Option<Text>,
    /// Email address (`email`), sanitized and capped at 120 chars.
    pub email: Option<Text>,
    /// Display name (`name`), sanitized and capped at 120 chars.
    pub name: Option<Text>,
}

impl fmt::Debug for CallbackUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackUser")
            .field("id", &self.id)
            .field("email", &self.email.as_ref().map(|_| "[redacted]"))
            .field("name", &self.name)
            .finish()
    }
}

/// Resolved `callback.net` client endpoint and app configuration.
#[derive(Debug, Clone)]
pub(crate) struct CallbackConfig {
    /// Validated origin (if config is valid), or `Err(reason)` if an invalid
    /// non-empty env override was supplied (never falls back to `CALLBACK_DEFAULT_BASE`).
    pub(crate) base: Result<(String, Origin), String>,
    /// OAuth2 client ID.
    pub(crate) client_id: String,
}

impl CallbackConfig {
    /// Resolves config from `[test] callback_upstream` (when `testing = true`),
    /// else environment variables, else defaults.
    pub(crate) fn resolve(test_override: Option<&Uri>) -> CallbackConfig {
        let env_base = read_env(&[
            "TUG_CALLBACK_API_BASE",
            "TEAMROUTER_CALLBACK_API_BASE",
            "CALLBACK_API_BASE",
        ]);
        let env_client = read_env(&[
            "TUG_CALLBACK_CLIENT_ID",
            "TEAMROUTER_CALLBACK_CLIENT_ID",
            "CALLBACK_CLIENT_ID",
        ]);
        Self::from_parts(test_override, env_base.as_deref(), env_client.as_deref())
    }

    pub(crate) fn from_parts(
        test_override: Option<&Uri>,
        env_base: Option<&str>,
        env_client: Option<&str>,
    ) -> CallbackConfig {
        let base = if let Some(uri) = test_override {
            validate_callback_base(&uri.to_string())
        } else if let Some(raw) = env_base.filter(|s| !s.trim().is_empty()) {
            validate_callback_base(raw)
        } else {
            validate_callback_base(CALLBACK_DEFAULT_BASE)
        };
        let client_id = env_client
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(CALLBACK_CLIENT_ID)
            .to_owned();
        CallbackConfig { base, client_id }
    }
}

fn read_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Validates a `callback.net` base URL: must be `https://`, or plain `http://`
/// strictly on loopback (`localhost`, `127.x.x.x`, `[::1]`). Rejects userinfo
/// and never falls back on invalid overrides.
pub(crate) fn validate_callback_base(raw: &str) -> Result<(String, Origin), String> {
    let trimmed = raw.trim();
    let uri: Uri = trimmed.parse().map_err(|_| invalid_base_msg(trimmed))?;
    let scheme = uri
        .scheme_str()
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| invalid_base_msg(trimmed))?;
    let authority = uri.authority().ok_or_else(|| invalid_base_msg(trimmed))?;
    if authority.as_str().contains('@') {
        return Err(invalid_base_msg(trimmed));
    }
    let host = authority.host();
    let allowed = match scheme.as_str() {
        "https" => true,
        "http" => is_loopback_host(host),
        _ => false,
    };
    if !allowed {
        return Err(invalid_base_msg(trimmed));
    }
    let origin = Origin::try_from(&uri).map_err(|_| invalid_base_msg(trimmed))?;
    let normalized = origin.to_string();
    Ok((normalized, origin))
}

fn invalid_base_msg(raw: &str) -> String {
    format!(
        "refusing to call the credential store: callback base URL {raw:?} must be https:// (plain http:// is allowed for loopback only); fix or unset it instead of falling back to {CALLBACK_DEFAULT_BASE}"
    )
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") || host == "[::1]" || host == "::1" {
        return true;
    }
    let mut parts = host.split('.');
    let first = parts.next();
    let rest: Vec<&str> = parts.collect();
    first == Some("127")
        && rest.len() == 3
        && rest
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Builds the browser approval URL for a poll token.
///
/// Accepts `short` (`xox`) ONLY when, after stripping an optional case-insensitive
/// `https://`, it strictly matches
/// `^[a-z0-9]([a-z0-9.-]*[a-z0-9])?\.[a-z]{2,}/[A-Za-z0-9_-]{1,64}$`.
/// Anything else falls back to `<base>/_rest/OAuth2:auth?...`.
#[must_use]
pub(crate) fn approval_url(
    base: &str,
    client_id: &str,
    polltoken: &str,
    short: Option<&str>,
) -> String {
    if let Some(s) = short {
        let bare = strip_https_prefix(s);
        if is_valid_xox(bare) {
            return format!("https://{bare}");
        }
    }
    let base_trimmed = base.trim_end_matches('/');
    format!(
        "{base_trimmed}/_rest/OAuth2:auth?response_type=code&client_id={}&redirect_uri={}&scope={}",
        url_encode(client_id),
        url_encode(&format!("polltoken:{polltoken}")),
        url_encode(CALLBACK_SCOPE),
    )
}

fn strip_https_prefix(raw: &str) -> &str {
    if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://") {
        &raw[8..]
    } else {
        raw
    }
}

fn is_valid_xox(bare: &str) -> bool {
    let Some((host, path)) = bare.split_once('/') else {
        return false;
    };
    if path.is_empty() || path.len() > 64 {
        return false;
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    let Some((prefix, tld)) = host.rsplit_once('.') else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if prefix.is_empty() {
        return false;
    }
    let bytes = prefix.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'-')
}

/// Structured error returned by `callback.net` REST calls.
#[derive(Debug, Clone)]
pub(crate) struct CallbackApiError {
    pub(crate) message: String,
    pub(crate) token: Option<String>,
    pub(crate) code: Option<u16>,
    pub(crate) token_expired: bool,
    pub(crate) login_required: bool,
}

impl CallbackApiError {
    pub(crate) fn transport(msg: impl Into<String>) -> CallbackApiError {
        CallbackApiError {
            message: msg.into(),
            token: None,
            code: None,
            token_expired: false,
            login_required: false,
        }
    }

    pub(crate) fn not_signed_in() -> CallbackApiError {
        CallbackApiError {
            message: "not signed in to callback.net".to_owned(),
            token: Some("error_login_required".to_owned()),
            code: Some(401),
            token_expired: false,
            login_required: true,
        }
    }

    pub(crate) fn from_reply(body: &Value, status: u16) -> CallbackApiError {
        let raw_msg = body
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| body.get("message").and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("callback.net API error (HTTP {status})"));
        let message = sanitize_line(&raw_msg, 200);
        let token = body.get("token").and_then(Value::as_str).map(str::to_owned);
        let extra = body.get("extra").and_then(Value::as_str);
        let code = body
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|c| u16::try_from(c).ok())
            .or(Some(status));
        let token_expired =
            token.as_deref() == Some("invalid_request_token") && extra == Some("token_expired");
        let result = body.get("result").and_then(Value::as_str);
        let login_required = result == Some("redirect")
            || token.as_deref() == Some("error_login_required")
            || token.as_deref() == Some("error_authentication_required")
            || (token.as_deref() == Some("invalid_request_token") && !token_expired);
        CallbackApiError {
            message,
            token,
            code,
            token_expired,
            login_required,
        }
    }
}

impl fmt::Display for CallbackApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Sends one REST request to `callback.net`. Never follows redirects.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn rest_call(
    net: &Connector,
    origin: &Origin,
    method: Method,
    path: &str,
    params: Option<&Value>,
    access_token: Option<&str>,
    envelope: bool,
    cancel: &CancellationToken,
) -> Result<Value, CallbackApiError> {
    let bodyless = method == Method::GET || method == Method::HEAD;
    let mut uri_str = format!("{REST_PREFIX}{path}");
    let mut request_body = Bytes::new();
    let mut content_type: Option<&'static str> = None;

    if bodyless {
        if let Some(obj) = params.and_then(Value::as_object) {
            let query = build_get_query(obj);
            if !query.is_empty() {
                uri_str.push('?');
                uri_str.push_str(&query);
            }
        }
    } else {
        let json_body = match params {
            Some(v) => v.to_string(),
            None => "{}".to_owned(),
        };
        request_body = Bytes::from(json_body);
        content_type = Some("application/json");
    }

    let uri: Uri = uri_str
        .parse()
        .map_err(|_| CallbackApiError::transport("invalid callback.net request path"))?;
    let mut req = Request::new(Chunks::from(request_body));
    *req.method_mut() = method;
    *req.uri_mut() = uri;
    req.headers_mut()
        .insert(SEC_REST_HTTP, HeaderValue::from_static("false"));
    req.headers_mut()
        .insert(ACCEPT, HeaderValue::from_static("application/json"));
    if let Some(ct) = content_type {
        req.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(ct));
    }
    if let Some(tok) = access_token {
        let header = HeaderValue::from_str(&format!("Bearer {tok}"))
            .map_err(|_| CallbackApiError::transport("invalid callback.net access token"))?;
        req.headers_mut().insert(AUTHORIZATION, header);
    }

    let reply = net
        .call_raw(
            Lane::Ephemeral,
            origin,
            req,
            REQUEST_TIMEOUT,
            MAX_REPLY_BYTES,
            cancel,
        )
        .await
        .map_err(call_error_to_api)?;

    let status = reply.status().as_u16();
    if (300..400).contains(&status) {
        return Err(CallbackApiError::transport(format!(
            "callback.net redirected (HTTP {status}); redirects are refused"
        )));
    }
    let body: Value = serde_json::from_slice(reply.body()).map_err(|_| {
        CallbackApiError::transport(format!(
            "callback.net answered HTTP {status} with something that is not JSON"
        ))
    })?;
    if body.get("result").and_then(Value::as_str) == Some("success") {
        return Ok(if envelope {
            body
        } else {
            body.get("data").cloned().unwrap_or(Value::Null)
        });
    }
    // OpenID userinfo (`OAuth2:me`) returns a bare JSON object with no `result`.
    if (200..300).contains(&status) && body.is_object() && body.get("result").is_none() {
        return Ok(body);
    }
    Err(CallbackApiError::from_reply(&body, status))
}

/// Sends a form-encoded `POST OAuth2:token` request.
pub(crate) async fn token_request(
    net: &Connector,
    origin: &Origin,
    form: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<Value, CallbackApiError> {
    let encoded: String = form
        .iter()
        .enumerate()
        .map(|(idx, (k, v))| {
            let prefix = if idx == 0 { "" } else { "&" };
            format!("{prefix}{}={}", url_encode(k), url_encode(v))
        })
        .collect();
    let uri: Uri = format!("{REST_PREFIX}OAuth2:token")
        .parse()
        .map_err(|_| CallbackApiError::transport("invalid callback.net token path"))?;
    let mut req = Request::new(Chunks::from(Bytes::from(encoded)));
    *req.method_mut() = Method::POST;
    *req.uri_mut() = uri;
    req.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    req.headers_mut()
        .insert(ACCEPT, HeaderValue::from_static("application/json"));

    let reply = net
        .call_raw(
            Lane::Ephemeral,
            origin,
            req,
            REQUEST_TIMEOUT,
            MAX_REPLY_BYTES,
            cancel,
        )
        .await
        .map_err(call_error_to_api)?;

    let status = reply.status().as_u16();
    if (300..400).contains(&status) {
        return Err(CallbackApiError::transport(format!(
            "callback.net token endpoint redirected (HTTP {status})"
        )));
    }
    let body: Value = serde_json::from_slice(reply.body()).map_err(|_| {
        CallbackApiError::transport(format!(
            "callback.net answered HTTP {status} with something that is not JSON"
        ))
    })?;
    let res_tag = body.get("result").and_then(Value::as_str);
    if !(200..300).contains(&status) || matches!(res_tag, Some("error" | "redirect")) {
        return Err(CallbackApiError::from_reply(&body, status));
    }
    let tok = if res_tag == Some("success") && body.get("data").is_some() {
        body.get("data").cloned().unwrap_or(Value::Null)
    } else {
        body
    };
    let has_access = tok
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_access {
        return Err(CallbackApiError::transport(
            "callback.net answered the token request without an access token",
        ));
    }
    Ok(tok)
}

/// Merges a fresh `OAuth2:token` JSON response onto an existing or brand-new
/// [`CallbackToken`], preserving `refresh_token` and `signed_in_at` on renewal.
pub(crate) fn parse_token_response(
    fresh: &Value,
    prior: Option<&CallbackToken>,
    client_id: &str,
    now: Time,
) -> Option<CallbackToken> {
    let access_token = fresh
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let refresh_token = fresh
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| prior.and_then(|p| p.refresh_token.clone()));
    let token_type = fresh
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| prior.and_then(|p| p.token_type.clone()));
    let expires_in = fresh
        .get("expires_in")
        .and_then(Value::as_u64)
        .or_else(|| prior.and_then(|p| p.expires_in));
    let signed_in_at = prior.map_or(Some(now), |p| p.signed_in_at);
    Some(CallbackToken {
        access_token,
        refresh_token,
        token_type,
        expires_in,
        client_id: client_id.to_owned(),
        obtained_at: now,
        signed_in_at,
    })
}

/// Extracts sanitized `CallbackUser` from `GET OAuth2:me`.
pub(crate) fn parse_whoami(val: &Value) -> CallbackUser {
    let field = |k: &str| {
        val.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_line(s, 120))
            .and_then(|s| Text::new(&s))
    };
    CallbackUser {
        id: field("sub"),
        email: field("email"),
        name: field("name"),
    }
}

fn build_get_query(obj: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    let mut rest = Map::new();
    for (k, v) in obj {
        if k == "results_per_page" || k == "page_no" {
            if let Some(s) = scalar_param(v) {
                parts.push(format!("{k}={}", url_encode(&s)));
            }
        } else {
            rest.insert(k.clone(), v.clone());
        }
    }
    if !rest.is_empty() {
        let encoded = Value::Object(rest).to_string();
        parts.push(format!("_={}", url_encode(&encoded)));
    }
    parts.join("&")
}

fn scalar_param(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(_) | Value::Object(_) => Some(v.to_string()),
    }
}

fn call_error_to_api(err: CallError) -> CallbackApiError {
    CallbackApiError::transport(format!("callback.net request failed: {}", err.cause()))
}

pub(crate) fn sanitize_line(raw: &str, max_chars: usize) -> String {
    let clean = Text::new(raw).map_or_else(String::new, |t| t.as_str().to_owned());
    clean.chars().take(max_chars).collect()
}

pub(crate) fn url_encode(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_base_accepts_https_and_loopback_and_refuses_bad_overrides() {
        assert_eq!(
            validate_callback_base("https://www.callback.net")
                .unwrap()
                .0,
            "https://www.callback.net"
        );
        assert_eq!(
            validate_callback_base("http://127.0.0.1:8080").unwrap().0,
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_callback_base("http://localhost:9000").unwrap().0,
            "http://localhost:9000"
        );
        assert_eq!(
            validate_callback_base("http://[::1]:9000").unwrap().0,
            "http://[::1]:9000"
        );

        for bad in [
            "http://www.callback.net",
            "http://evil.example",
            "https://user:pass@www.callback.net",
            "not-a-url",
            "ftp://www.callback.net",
        ] {
            let err = validate_callback_base(bad).unwrap_err();
            assert!(err.contains("refusing"), "{bad}: {err}");
        }

        // Invalid non-empty env override MUST fail rather than falling back.
        let cfg = CallbackConfig::from_parts(None, Some("http://not-loopback.example"), None);
        assert!(cfg.base.is_err());
        assert_eq!(cfg.client_id, CALLBACK_CLIENT_ID);
    }

    #[test]
    fn approval_url_validates_xox_short_link_and_falls_back_on_hostile_input() {
        assert_eq!(
            approval_url(
                "https://www.callback.net",
                "oaap-1",
                "pt-1",
                Some("oid.jp/P2KA3Z")
            ),
            "https://oid.jp/P2KA3Z"
        );
        assert_eq!(
            approval_url(
                "https://www.callback.net",
                "oaap-1",
                "pt-1",
                Some("HTTPS://oid.jp/Ab_12-Z")
            ),
            "https://oid.jp/Ab_12-Z"
        );

        let fallback = "https://www.callback.net/_rest/OAuth2:auth?response_type=code&client_id=oaap-1&redirect_uri=polltoken%3Apt-1&scope=profile%20user_credentials";
        for hostile in [
            "javascript:alert(1)",
            "http://oid.jp/abc",
            "oid.jp/abc?evil=1",
            "oid.jp/abc/def",
            "oid.jp/",
            "evil@oid.jp/abc",
            "oid.jp/../../evil",
        ] {
            assert_eq!(
                approval_url("https://www.callback.net", "oaap-1", "pt-1", Some(hostile)),
                fallback,
                "hostile xox {hostile:?} must fall back"
            );
        }
    }

    #[test]
    fn callback_token_lapsed_and_debug_redaction() {
        let tok = CallbackToken {
            access_token: "cb-secret-access".to_owned(),
            refresh_token: Some("cb-secret-refresh".to_owned()),
            token_type: Some("Bearer".to_owned()),
            expires_in: Some(3600),
            client_id: CALLBACK_CLIENT_ID.to_owned(),
            obtained_at: Time::from_millis(1_000_000),
            signed_in_at: Some(Time::from_millis(900_000)),
        };
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains("cb-secret-access"));
        assert!(!dbg.contains("cb-secret-refresh"));
        assert_eq!(tok.session_key(), "900000");

        // 3600s lifetime = 3_600_000ms -> expires at 4_600_000ms.
        assert!(!tok.is_lapsed(Time::from_millis(4_400_000), RENEW_AHEAD_MS));
        assert!(tok.is_lapsed(Time::from_millis(4_480_000), RENEW_AHEAD_MS));
        assert!(!tok.is_lapsed(Time::from_millis(4_599_999), 0));
        assert!(tok.is_lapsed(Time::from_millis(4_600_000), 0));
    }
}
