//! Opt-in TCP control API listener serving `/v1/*`, the static web dashboard
//! (`/`, `/dashboard`, `/app.css`, `/app.js`), and read-only CLIProxyAPI
//! endpoints (`/v0/management/*`).
//!
//! # Security controls
//!
//! - Refuses non-loopback binds when neither `proxy.api_key` nor
//!   `proxy.client_keys` is configured.
//! - Authenticates callers with `Authorization: Bearer`, `API_KEY_HEADER`, or
//!   `X-Management-Key` (on `/v0/management/*`), with a forwarding-guarded
//!   loopback exemption.
//! - Enforces a same-origin CSRF check on all mutating methods and all
//!   key-less loopback requests.
//! - Enforces a DNS-rebinding `Host` check on key-less loopback requests.
//!   Wildcard binds (`0.0.0.0`, `::`) never widen the accepted `Host` values.
//! - Restricts named client keys by scope (`inference`, `read`, `full`) and
//!   grants full access only to operator credentials.
//! - Caps concurrent `/v1/events` SSE streams (64 by default).

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::{HeaderMap, Method};
use axum::response::{IntoResponse, Response};
use hyper::body::Incoming;
use hyper::service::{Service as _, service_fn};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{
    API_KEY_HEADER, AuthVerdict, ClientKeyScope, Core, is_local_host_header, is_loopback_ip,
};
use tug_protocol::{CallerInfo, CallerKind, ClientKeyScope as WireScope, ErrorCode, Text};
use tug_store::StoreReader;

use crate::cliproxy;
use crate::dashboard;
use crate::error::Error;
use crate::reply::Refused;
use crate::routes::{self, Api};
use crate::serve::{Facts, pause_after_accept_error, serve_http1_connection};

/// Default maximum number of concurrent SSE `/v1/events` streams permitted on
/// the TCP control listener.
pub const DEFAULT_MAX_SSE_STREAMS: usize = 64;

const X_MANAGEMENT_KEY: &str = "x-management-key";
const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// Refused actions advertised in `GET /v1/server` `caller.refused` for a `scope
/// = "full"` named client key.
const FULL_SCOPE_REFUSED: [&str; 10] = [
    "threshold",
    "priority",
    "disable",
    "account-cordon",
    "account-release",
    "session-pin",
    "session-advice",
    "drain",
    "undrain",
    "resets",
];

/// Refused actions advertised in `GET /v1/server` `caller.refused` for a
/// `scope = "read"` named client key.
const READ_SCOPE_REFUSED: [&str; 13] = [
    "reload",
    "probe",
    "switch",
    "threshold",
    "priority",
    "disable",
    "account-cordon",
    "account-release",
    "session-pin",
    "session-advice",
    "drain",
    "undrain",
    "resets",
];

/// Configuration for [`start_tcp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpConfig {
    /// Socket address to bind (`127.0.0.1:3458` by default when enabled).
    pub listen: SocketAddr,
    /// Maximum concurrent `/v1/events` SSE streams (defaults to
    /// [`DEFAULT_MAX_SSE_STREAMS`]). Values of `0` are clamped to `1`.
    pub max_sse_streams: usize,
}

impl TcpConfig {
    /// Creates a [`TcpConfig`] listening on `listen` with
    /// [`DEFAULT_MAX_SSE_STREAMS`].
    #[must_use]
    pub fn new(listen: SocketAddr) -> TcpConfig {
        TcpConfig {
            listen,
            max_sse_streams: DEFAULT_MAX_SSE_STREAMS,
        }
    }
}

/// Binds and starts the opt-in TCP control listener, returning its bound
/// [`SocketAddr`].
///
/// Serves `/v1/*`, the embedded web dashboard assets, and opt-in read-only
/// `/v0/management/*` endpoints until `stop` is cancelled. Accepted
/// connections run on `tasks` and follow the same graceful shutdown sequence
/// as [`crate::start_with_reader`].
///
/// # Errors
///
/// - [`Error::InsecureBind`] if `config.listen` is non-loopback and neither
///   `proxy.api_key` nor `proxy.client_keys` is configured.
/// - [`Error::CertificatePath`] if `facts.authority_certificate` is not valid
///   UTF-8.
/// - [`Error::TcpBind`] if binding the TCP socket fails.
pub async fn start_tcp(
    core: Core,
    reader: Option<Arc<StoreReader>>,
    facts: Facts,
    config: TcpConfig,
    tasks: TaskTracker,
    stop: CancellationToken,
) -> Result<SocketAddr, Error> {
    if !is_loopback_ip(config.listen.ip()) && !core.auth_ring().has_keys() {
        return Err(Error::InsecureBind {
            addr: config.listen,
        });
    }
    let mut proxy = facts.into_proxy_facts()?;
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(|source| Error::TcpBind {
            addr: config.listen,
            source,
        })?;
    let bound = listener.local_addr().map_err(|source| Error::TcpBind {
        addr: config.listen,
        source,
    })?;
    proxy
        .control_url
        .get_or_insert_with(|| format!("http://{bound}"));
    let max_streams = config.max_sse_streams.max(1);
    let api = Api {
        core: core.clone(),
        reader,
        proxy: Arc::new(proxy),
        tasks: tasks.clone(),
        stop: stop.clone(),
        sse_limit: Some(Arc::new(Semaphore::new(max_streams))),
    };
    let router = cliproxy::mount(routes::all_routes().into_router())
        .fallback(routes::no_route)
        .method_not_allowed_fallback(routes::no_method)
        .with_state(api);
    tasks.spawn(accept_tcp(
        listener,
        bound.ip(),
        core,
        router,
        tasks.clone(),
        stop,
    ));
    Ok(bound)
}

async fn accept_tcp(
    listener: TcpListener,
    bound_ip: IpAddr,
    core: Core,
    router: Router,
    tasks: TaskTracker,
    stop: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, peer)) => {
                let _ = stream.set_nodelay(true);
                tasks.spawn(serve_connection(
                    stream,
                    peer,
                    bound_ip,
                    core.clone(),
                    router.clone(),
                    stop.clone(),
                ));
            }
            Err(error) if pause_after_accept_error("the TCP control API", &error, &stop).await => {}
            Err(_) => break,
        }
    }
}

async fn serve_connection(
    stream: TcpStream,
    peer: SocketAddr,
    bound_ip: IpAddr,
    core: Core,
    router: Router,
    stop: CancellationToken,
) {
    let service = service_fn(move |request: hyper::Request<Incoming>| {
        let core = core.clone();
        let router = router.clone();
        Box::pin(async move {
            let response = handle_request(request, peer, bound_ip, &core, router).await;
            Ok::<_, Infallible>(response)
        })
    });
    serve_http1_connection(stream, service, stop, "a TCP control connection").await;
}

async fn handle_request(
    request: hyper::Request<Incoming>,
    peer: SocketAddr,
    bound_ip: IpAddr,
    core: &Core,
    router: Router,
) -> Response {
    let path = request.uri().path();
    if dashboard::is_static_asset(path)
        && let Some(response) = dashboard::serve_asset(request.method(), path)
    {
        return response;
    }
    let caller = match authorize(
        core,
        peer,
        bound_ip,
        request.method(),
        path,
        request.headers(),
    ) {
        Ok(info) => info,
        Err(refused) => return refused.into_response(),
    };
    let mut axum_req: Request = request.map(Body::new);
    axum_req.extensions_mut().insert(caller);
    let hyper_service = TowerToHyperService::new(router);
    match hyper_service.call(axum_req).await {
        Ok(response) => response,
        Err(infallible) => match infallible {},
    }
}

fn authorize(
    core: &Core,
    peer: SocketAddr,
    bound_ip: IpAddr,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Result<CallerInfo, Refused> {
    let ring = core.auth_ring();
    let is_management = is_management_path(path);
    let presented = extract_key(headers, is_management);
    let verdict = ring.authenticate(presented.as_deref());
    let exempt = ring.is_loopback_exempt(headers, peer.ip());
    let key_authenticated = matches!(verdict, AuthVerdict::Operator | AuthVerdict::Client { .. });

    if !key_authenticated && !exempt {
        return Err(Refused::new(ErrorCode::Unauthorized, None));
    }
    if (is_mutating(method) || !key_authenticated) && !passes_same_origin(headers) {
        return Err(Refused::new(
            ErrorCode::Forbidden,
            Some(Text::new("cross-origin request refused")),
        ));
    }
    if !key_authenticated && !has_allowed_local_host(headers, bound_ip) {
        return Err(Refused::new(
            ErrorCode::Forbidden,
            Some(Text::new("non-local Host header refused")),
        ));
    }
    enforce_scope(verdict, method, path)
}

fn enforce_scope(verdict: AuthVerdict, method: &Method, path: &str) -> Result<CallerInfo, Refused> {
    let AuthVerdict::Client { name, scope, .. } = verdict else {
        return Ok(CallerInfo {
            kind: CallerKind::Operator,
            client: None,
            scope: None,
            refused: Vec::new(),
        });
    };
    if !scope_allows(scope, method, path) {
        return Err(Refused::new(
            ErrorCode::Forbidden,
            Some(Text::new("client key scope does not permit this route")),
        ));
    }
    let refused = match scope {
        ClientKeyScope::Full => FULL_SCOPE_REFUSED.iter().map(|s| Text::new(s)).collect(),
        ClientKeyScope::Read => READ_SCOPE_REFUSED.iter().map(|s| Text::new(s)).collect(),
        ClientKeyScope::Inference => Vec::new(),
    };
    Ok(CallerInfo {
        kind: CallerKind::Client,
        client: Some(Text::new(&name)),
        scope: Some(map_scope(scope)),
        refused,
    })
}

fn map_scope(scope: ClientKeyScope) -> WireScope {
    match scope {
        ClientKeyScope::Full => WireScope::Full,
        ClientKeyScope::Read => WireScope::Read,
        ClientKeyScope::Inference => WireScope::Inference,
    }
}

fn scope_allows(scope: ClientKeyScope, method: &Method, path: &str) -> bool {
    match scope {
        ClientKeyScope::Inference => false,
        ClientKeyScope::Read => read_scope_allows(method, path),
        ClientKeyScope::Full => {
            read_scope_allows(method, path) || full_scope_mutation_allows(method, path)
        }
    }
}

fn read_scope_allows(method: &Method, path: &str) -> bool {
    if is_management_path(path) {
        return true;
    }
    if method != Method::GET && method != Method::HEAD {
        return false;
    }
    !is_read_excluded_path(path)
}

fn is_read_excluded_path(path: &str) -> bool {
    if path == "/v1/resets"
        || path.starts_with("/v1/resets/")
        || path == "/v1/logins"
        || path.starts_with("/v1/logins/")
        || path == "/v1/callback"
        || path.starts_with("/v1/callback/")
        || path == "/v1/sx"
        || path.starts_with("/v1/sx/")
    {
        return true;
    }
    path.starts_with("/v1/sessions/") && path.ends_with("/advice")
}

fn full_scope_mutation_allows(method: &Method, path: &str) -> bool {
    if method != Method::POST {
        return false;
    }
    path == "/v1/server/reload" || path == "/v1/probe" || is_account_switch_path(path)
}

fn is_account_switch_path(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ),
        (Some(""), Some("v1"), Some("accounts"), Some(id), Some("switch"), None) if !id.is_empty()
    )
}

fn is_management_path(path: &str) -> bool {
    path == "/v0/management" || path.starts_with("/v0/management/")
}

fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn extract_key(headers: &HeaderMap, allow_management_key: bool) -> Option<String> {
    if let Some(bearer) = extract_bearer(headers) {
        return Some(bearer);
    }
    if let Some(val) = header_str(headers, API_KEY_HEADER.as_str()) {
        return Some(val);
    }
    if allow_management_key && let Some(val) = header_str(headers, X_MANAGEMENT_KEY) {
        return Some(val);
    }
    None
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = raw.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    let val = headers.get(name)?.to_str().ok()?.trim();
    (!val.is_empty()).then(|| val.to_owned())
}

/// Enforces the same-origin CSRF policy.
///
/// Requires `Sec-Fetch-Site` to be `same-origin` or `none`. When
/// `Sec-Fetch-Site` is absent, `Origin` must also be absent.
fn passes_same_origin(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get(SEC_FETCH_SITE) {
        let Ok(val) = site.to_str() else {
            return false;
        };
        let trimmed = val.trim();
        return trimmed.eq_ignore_ascii_case("same-origin") || trimmed.eq_ignore_ascii_case("none");
    }
    !headers.contains_key(ORIGIN)
}

/// DNS-rebinding `Host` guard: accepts local loopback hosts or the non-wildcard
/// bound IP.
fn has_allowed_local_host(headers: &HeaderMap, bound_ip: IpAddr) -> bool {
    let Some(raw) = headers.get(HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    is_allowed_local_host(raw, bound_ip)
}

fn is_allowed_local_host(raw: &str, bound_ip: IpAddr) -> bool {
    if is_local_host_header(raw) {
        return true;
    }
    let Some(host) = extract_host_part(raw) else {
        return false;
    };
    let Ok(ip) = host.parse::<IpAddr>() else {
        return false;
    };
    is_loopback_ip(ip) || (!bound_ip.is_unspecified() && ip == bound_ip)
}

fn extract_host_part(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if port.is_empty() || port.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return None;
            }
        }
        return Some(inside);
    }
    // Bare IPv6 address without brackets has more than one colon.
    if s.matches(':').count() > 1 {
        return Some(s);
    }
    if let Some((host, port)) = s.rsplit_once(':') {
        if port.is_empty() || port.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
            return None;
        }
        return Some(host);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn host_guard_allows_loopback_and_non_wildcard_bound_ip_only() {
        let lo4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let any4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let lan4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        let any6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

        assert!(is_allowed_local_host("127.0.0.1:3458", lo4));
        assert!(is_allowed_local_host("localhost:3458", lo4));
        assert!(is_allowed_local_host("[::1]:3458", lo4));
        assert!(is_allowed_local_host("[::ffff:127.0.0.1]:3458", lo4));
        assert!(is_allowed_local_host("10.0.0.5:3458", lan4));

        assert!(!is_allowed_local_host("0.0.0.0:3458", any4));
        assert!(!is_allowed_local_host("[::]:3458", any6));
        assert!(!is_allowed_local_host("evil.example:3458", any4));
        assert!(!is_allowed_local_host("10.0.0.5:3458", any4));
    }

    #[test]
    fn same_origin_guard_enforces_sec_fetch_site_and_origin() {
        let empty = HeaderMap::new();
        assert!(passes_same_origin(&empty));

        let mut same = HeaderMap::new();
        same.insert(SEC_FETCH_SITE, HeaderValue::from_static("same-origin"));
        same.insert(ORIGIN, HeaderValue::from_static("http://127.0.0.1:3458"));
        assert!(passes_same_origin(&same));

        let mut cross = HeaderMap::new();
        cross.insert(SEC_FETCH_SITE, HeaderValue::from_static("cross-site"));
        assert!(!passes_same_origin(&cross));

        let mut origin_only = HeaderMap::new();
        origin_only.insert(ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(!passes_same_origin(&origin_only));
    }

    #[test]
    fn scope_matrix_matches_threat_model() {
        let cases = [
            (ClientKeyScope::Inference, Method::GET, "/v1/server", false),
            (
                ClientKeyScope::Inference,
                Method::GET,
                "/v0/management/auth-files",
                false,
            ),
            (ClientKeyScope::Read, Method::GET, "/v1/server", true),
            (
                ClientKeyScope::Read,
                Method::POST,
                "/v0/management/api-call",
                true,
            ),
            (ClientKeyScope::Read, Method::GET, "/v1/resets", false),
            (
                ClientKeyScope::Read,
                Method::GET,
                "/v1/sessions/abc/advice",
                false,
            ),
            (ClientKeyScope::Read, Method::GET, "/v1/logins/1", false),
            (ClientKeyScope::Read, Method::GET, "/v1/callback", false),
            (ClientKeyScope::Read, Method::POST, "/v1/probe", false),
            (
                ClientKeyScope::Full,
                Method::POST,
                "/v1/accounts/7/switch",
                true,
            ),
            (
                ClientKeyScope::Full,
                Method::POST,
                "/v1/server/reload",
                true,
            ),
            (ClientKeyScope::Full, Method::POST, "/v1/probe", true),
            (
                ClientKeyScope::Full,
                Method::POST,
                "/v1/accounts/7/disable",
                false,
            ),
            (
                ClientKeyScope::Full,
                Method::POST,
                "/v1/server/drain",
                false,
            ),
            (ClientKeyScope::Full, Method::PATCH, "/v1/settings", false),
        ];
        for (scope, method, path, expected) in cases {
            assert_eq!(
                scope_allows(scope, &method, path),
                expected,
                "{scope:?} {method} {path}"
            );
        }
    }
}
