//! Direct authenticated provider API calls (`tug api` / `POST /v1/api`).
//!
//! Restricts targets to relative paths (`/...`, rejecting dot-segments and
//! `//`) and known provider hosts (`api.anthropic.com`, `chatgpt.com`, plus
//! configured `[test]` override origins when `testing = true`) so credentials
//! cannot be exfiltrated to arbitrary hosts.

use std::fmt;
use std::time::Duration;

use http::header::{
    AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderName, HeaderValue, PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION, SET_COOKIE,
};
use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Uri};
use tug_domain::{AuthKind, Provider};

use crate::host::provider_for_host;
use crate::token::AccessToken;

/// Maximum time a `POST /v1/api` upstream request may run.
pub const API_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum upstream response body read by `POST /v1/api` (16 MiB).
pub const API_CALL_MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");
const CHATGPT_ACCOUNT_ID: HeaderName = HeaderName::from_static("chatgpt-account-id");

/// Sensitive response headers stripped from `POST /v1/api` replies so cookies
/// and echoed credentials never travel over the control API.
const STRIPPED_RESPONSE_HEADERS: [HeaderName; 6] = [
    SET_COOKIE,
    COOKIE,
    AUTHORIZATION,
    PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION,
    X_API_KEY,
];

/// A validated target for `POST /v1/api`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiTarget {
    /// A relative path (and optional query) on the chosen account's own
    /// provider origin.
    Relative {
        /// Validated origin-form path and query starting with a single `/`.
        path_and_query: PathAndQuery,
    },
    /// An absolute URL targeting an explicitly named provider host (or a
    /// configured test override origin in `testing = true`).
    Absolute {
        /// Provider owning the host.
        provider: Provider,
        /// Display host (without credentials) for clear error messages.
        host: String,
        /// Validated origin-form path and query starting with a single `/`.
        path_and_query: PathAndQuery,
    },
}

impl ApiTarget {
    /// The origin-form path and query to send upstream.
    #[must_use]
    pub fn path_and_query(&self) -> &PathAndQuery {
        match self {
            ApiTarget::Relative { path_and_query } | ApiTarget::Absolute { path_and_query, .. } => {
                path_and_query
            }
        }
    }
}

/// Why a `POST /v1/api` target or method was refused before dialing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiTargetError {
    /// The HTTP method is not one of `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`.
    UnsupportedMethod,
    /// The path is empty, malformed, contains control characters, backslashes,
    /// fragments, userinfo, `//`, or `.`/`..` dot-segments.
    InvalidPath(&'static str),
    /// The absolute URL uses an unsupported scheme, non-default port on a
    /// provider host, or a host outside the allowed provider hosts and test
    /// overrides.
    HostNotAllowed(&'static str),
}

impl fmt::Display for ApiTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiTargetError::UnsupportedMethod => {
                f.write_str("method must be one of GET, POST, PUT, PATCH, DELETE, HEAD")
            }
            ApiTargetError::InvalidPath(reason) | ApiTargetError::HostNotAllowed(reason) => {
                f.write_str(reason)
            }
        }
    }
}

impl std::error::Error for ApiTargetError {}

/// Parses and validates an HTTP method for `POST /v1/api` (case-insensitive).
///
/// # Errors
///
/// [`ApiTargetError::UnsupportedMethod`] for any method outside
/// `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, and `HEAD`.
pub fn parse_api_method(raw: &str) -> Result<Method, ApiTargetError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(Method::GET),
        "POST" => Ok(Method::POST),
        "PUT" => Ok(Method::PUT),
        "PATCH" => Ok(Method::PATCH),
        "DELETE" => Ok(Method::DELETE),
        "HEAD" => Ok(Method::HEAD),
        _ => Err(ApiTargetError::UnsupportedMethod),
    }
}

/// Validates and resolves `raw` as a `POST /v1/api` target.
///
/// Accepts:
/// 1. Relative paths starting with a single `/` (rejecting `//`, backslashes,
///    fragments, control characters, whitespace, and `.`/`..` dot-segments
///    including percent-encoded `%2e`).
/// 2. Absolute `https://` URLs on known provider hosts (`api.anthropic.com`
///    and `chatgpt.com`, default port 443 only, no userinfo).
/// 3. When `testing` is `true`, absolute URLs matching `anthropic_test_origin`
///    or `codex_test_origin` exactly in `(scheme, host, effective_port)`.
///
/// # Errors
///
/// [`ApiTargetError::InvalidPath`] or [`ApiTargetError::HostNotAllowed`] when
/// `raw` violates any of those rules.
pub fn resolve_api_target(
    raw: &str,
    anthropic_test_origin: Option<&str>,
    codex_test_origin: Option<&str>,
    testing: bool,
) -> Result<ApiTarget, ApiTargetError> {
    if raw.is_empty() {
        return Err(ApiTargetError::InvalidPath("path must not be empty"));
    }
    if raw
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'\\' || b == b'#')
    {
        return Err(ApiTargetError::InvalidPath(
            "path must not contain whitespace, control characters, backslashes, or fragments",
        ));
    }
    if raw.starts_with('/') {
        let path_and_query = validate_relative_path(raw)?;
        return Ok(ApiTarget::Relative { path_and_query });
    }
    resolve_absolute_target(raw, anthropic_test_origin, codex_test_origin, testing)
}

fn resolve_absolute_target(
    raw: &str,
    anthropic_test_origin: Option<&str>,
    codex_test_origin: Option<&str>,
    testing: bool,
) -> Result<ApiTarget, ApiTargetError> {
    let uri: Uri = raw
        .parse()
        .map_err(|_| ApiTargetError::InvalidPath("target must be a /path or https:// URL"))?;
    let scheme =
        uri.scheme_str()
            .map(str::to_ascii_lowercase)
            .ok_or(ApiTargetError::InvalidPath(
                "target must start with / or https://",
            ))?;
    if scheme != "https" && scheme != "http" {
        return Err(ApiTargetError::HostNotAllowed(
            "only https:// provider URLs (or configured test origins) are allowed",
        ));
    }
    let authority = uri
        .authority()
        .ok_or(ApiTargetError::InvalidPath("URL is missing a host"))?;
    if authority.as_str().contains('@') {
        return Err(ApiTargetError::InvalidPath("URL must not contain userinfo"));
    }
    let path_and_query =
        validate_relative_path(uri.path_and_query().map_or("/", PathAndQuery::as_str))?;
    let port = effective_port(&scheme, authority.port_u16())?;
    let host_raw = authority.host();

    if testing
        && let Some(provider) = match_test_origin(
            &scheme,
            host_raw,
            port,
            anthropic_test_origin,
            codex_test_origin,
        )
    {
        return Ok(ApiTarget::Absolute {
            provider,
            host: authority.as_str().to_owned(),
            path_and_query,
        });
    }

    if scheme != "https" {
        return Err(ApiTargetError::HostNotAllowed(
            "provider URLs must use https://",
        ));
    }
    if port != 443 {
        return Err(ApiTargetError::HostNotAllowed(
            "provider URLs must use the default HTTPS port",
        ));
    }
    let provider = provider_for_host(host_raw).ok_or(ApiTargetError::HostNotAllowed(
        "host is not an allowed provider host",
    ))?;
    let display_host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    Ok(ApiTarget::Absolute {
        provider,
        host: display_host,
        path_and_query,
    })
}

fn validate_relative_path(raw: &str) -> Result<PathAndQuery, ApiTargetError> {
    if !raw.starts_with('/') || raw.starts_with("//") {
        return Err(ApiTargetError::InvalidPath(
            "path must start with a single /",
        ));
    }
    let path_only = raw.split_once('?').map_or(raw, |(path, _)| path);
    if has_dot_segment(path_only) {
        return Err(ApiTargetError::InvalidPath(
            "path must not contain . or .. segments",
        ));
    }
    raw.parse::<PathAndQuery>()
        .map_err(|_| ApiTargetError::InvalidPath("path is not a valid HTTP target"))
}

/// Checks each `/`-delimited segment after percent-decoding `.` (`%2e` / `%2E`)
/// so `/v1/..`, `/v1/%2e%2e/foo`, and `/./foo` are all rejected.
fn has_dot_segment(path: &str) -> bool {
    path.split('/').any(|seg| {
        let decoded = decode_dots(seg);
        decoded == "." || decoded == ".."
    })
}

fn decode_dots(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = String::with_capacity(segment.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'2'
            && matches!(bytes[i + 2], b'e' | b'E')
        {
            out.push('.');
            i += 3;
        } else {
            out.push(char::from(bytes[i]));
            i += 1;
        }
    }
    out
}

fn effective_port(scheme: &str, explicit: Option<u16>) -> Result<u16, ApiTargetError> {
    match (scheme, explicit) {
        (_, Some(port)) => Ok(port),
        ("https", None) => Ok(443),
        ("http", None) => Ok(80),
        _ => Err(ApiTargetError::HostNotAllowed("unsupported URL scheme")),
    }
}

fn match_test_origin(
    scheme: &str,
    host: &str,
    port: u16,
    anthropic_test_origin: Option<&str>,
    codex_test_origin: Option<&str>,
) -> Option<Provider> {
    if origin_matches(anthropic_test_origin, scheme, host, port) {
        return Some(Provider::Anthropic);
    }
    if origin_matches(codex_test_origin, scheme, host, port) {
        return Some(Provider::Codex);
    }
    None
}

fn origin_matches(configured: Option<&str>, scheme: &str, host: &str, port: u16) -> bool {
    let Some(raw) = configured else {
        return false;
    };
    let Ok(uri) = raw.parse::<Uri>() else {
        return false;
    };
    let Some(cfg_scheme) = uri.scheme_str() else {
        return false;
    };
    let Some(cfg_auth) = uri.authority() else {
        return false;
    };
    let Ok(cfg_port) = effective_port(&cfg_scheme.to_ascii_lowercase(), cfg_auth.port_u16()) else {
        return false;
    };
    cfg_scheme.eq_ignore_ascii_case(scheme)
        && cfg_auth.host().eq_ignore_ascii_case(host)
        && cfg_port == port
}

/// Builds outgoing headers for one `POST /v1/api` call.
#[must_use]
pub fn build_api_request_headers(
    provider: Provider,
    auth_kind: AuthKind,
    token: &AccessToken,
    codex_account_id: Option<&str>,
    has_body: bool,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    match (provider, auth_kind) {
        (Provider::Codex, _) => {
            headers.insert(AUTHORIZATION, token.bearer().clone());
            if let Some(account_id) = codex_account_id
                && let Ok(val) = HeaderValue::from_str(account_id)
            {
                headers.insert(CHATGPT_ACCOUNT_ID, val);
            }
        }
        (Provider::Anthropic, AuthKind::OAuth) => {
            headers.insert(AUTHORIZATION, token.bearer().clone());
        }
        (Provider::Anthropic, AuthKind::ApiKey) => {
            if let Some(val) = token.raw_header_value() {
                headers.insert(X_API_KEY, val);
            }
        }
    }
    if has_body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    headers
}

/// Returns response headers safe to return over `POST /v1/api`, stripping
/// cookies and echoed credential headers.
#[must_use]
pub fn sanitize_api_response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in headers {
        if STRIPPED_RESPONSE_HEADERS.contains(name) {
            continue;
        }
        let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
        out.push((name.as_str().to_owned(), text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_accept_normal_and_reject_traversal_and_scheme_relative() {
        let ok = resolve_api_target("/v1/models?limit=10", None, None, false).unwrap();
        assert_eq!(ok.path_and_query().as_str(), "/v1/models?limit=10");
        assert!(matches!(ok, ApiTarget::Relative { .. }));

        for bad in [
            "",
            "v1/models",
            "//api.anthropic.com/v1/models",
            "/v1/../admin",
            "/v1/./models",
            "/v1/%2e%2e/admin",
            "/v1/%2E/models",
            "/v1\\models",
            "/v1/models#frag",
            "/v1/models\r\nX-Injected: 1",
            "/v1/models with space",
        ] {
            assert!(
                resolve_api_target(bad, None, None, false).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn absolute_urls_allow_only_known_provider_hosts_over_https_default_port() {
        let claude =
            resolve_api_target("https://api.anthropic.com/v1/models", None, None, false).unwrap();
        assert!(matches!(
            claude,
            ApiTarget::Absolute {
                provider: Provider::Anthropic,
                ref host,
                ..
            } if host == "api.anthropic.com"
        ));

        let codex = resolve_api_target(
            "https://CHATGPT.COM./backend-api/wham/usage",
            None,
            None,
            false,
        )
        .unwrap();
        assert!(matches!(
            codex,
            ApiTarget::Absolute {
                provider: Provider::Codex,
                ref host,
                ..
            } if host == "chatgpt.com"
        ));

        for bad in [
            "http://api.anthropic.com/v1/models",
            "https://api.anthropic.com:8443/v1/models",
            "https://user:pass@api.anthropic.com/v1/models",
            "https://ab.chatgpt.com/backend-api/wham/usage",
            "https://sub.api.anthropic.com/v1/models",
            "https://evil.example/v1/models",
            "http://169.254.169.254/latest/meta-data",
            "http://127.0.0.1:41001/v1/models",
            "ftp://api.anthropic.com/v1/models",
            "https://api.anthropic.com/v1/../secret",
        ] {
            assert!(
                resolve_api_target(bad, Some("http://127.0.0.1:41001"), None, false).is_err(),
                "expected {bad:?} to be rejected when testing=false"
            );
        }
    }

    #[test]
    fn test_override_origins_match_only_when_testing_enabled() {
        let anthropic = Some("http://127.0.0.1:41001");
        let codex = Some("http://127.0.0.1:41002");

        let a =
            resolve_api_target("http://127.0.0.1:41001/v1/models", anthropic, codex, true).unwrap();
        assert!(matches!(
            a,
            ApiTarget::Absolute {
                provider: Provider::Anthropic,
                ..
            }
        ));

        let c = resolve_api_target(
            "http://127.0.0.1:41002/backend-api/wham/usage",
            anthropic,
            codex,
            true,
        )
        .unwrap();
        assert!(matches!(
            c,
            ApiTarget::Absolute {
                provider: Provider::Codex,
                ..
            }
        ));

        assert!(
            resolve_api_target("http://127.0.0.1:49999/v1/models", anthropic, codex, true).is_err()
        );
        assert!(
            resolve_api_target("https://evil.example/v1/models", anthropic, codex, true).is_err()
        );
    }

    #[test]
    fn parse_api_method_accepts_standard_verbs() {
        assert_eq!(parse_api_method("get").unwrap(), Method::GET);
        assert_eq!(parse_api_method("POST").unwrap(), Method::POST);
        assert_eq!(parse_api_method("head").unwrap(), Method::HEAD);
        assert!(parse_api_method("CONNECT").is_err());
        assert!(parse_api_method("TRACE").is_err());
    }

    #[test]
    fn build_api_request_headers_matches_provider_and_auth_kind() {
        let tok = AccessToken::new("tok-1").unwrap();
        let oauth_h =
            build_api_request_headers(Provider::Anthropic, AuthKind::OAuth, &tok, None, false);
        assert_eq!(oauth_h[AUTHORIZATION], "Bearer tok-1");
        assert!(!oauth_h.contains_key(X_API_KEY));
        assert!(!oauth_h.contains_key(CONTENT_TYPE));

        let key_h =
            build_api_request_headers(Provider::Anthropic, AuthKind::ApiKey, &tok, None, true);
        assert_eq!(key_h[X_API_KEY], "tok-1");
        assert!(!key_h.contains_key(AUTHORIZATION));
        assert_eq!(key_h[CONTENT_TYPE], "application/json");

        let codex_h = build_api_request_headers(
            Provider::Codex,
            AuthKind::OAuth,
            &tok,
            Some("acct-42"),
            false,
        );
        assert_eq!(codex_h[AUTHORIZATION], "Bearer tok-1");
        assert_eq!(codex_h[CHATGPT_ACCOUNT_ID], "acct-42");
    }

    #[test]
    fn response_headers_strip_sensitive_fields() {
        let mut raw = HeaderMap::new();
        raw.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        raw.insert(SET_COOKIE, HeaderValue::from_static("sid=secret"));
        raw.insert(AUTHORIZATION, HeaderValue::from_static("Bearer leaked"));
        raw.insert(X_API_KEY, HeaderValue::from_static("sk-leaked"));
        raw.insert("request-id", HeaderValue::from_static("req_123"));
        let clean = sanitize_api_response_headers(&raw);
        assert_eq!(
            clean,
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("request-id".to_owned(), "req_123".to_owned()),
            ]
        );
    }
}
