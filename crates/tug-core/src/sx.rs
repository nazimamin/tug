//! `sx.org` residential proxy integration for IP-scoped 429 workarounds.
//!
//! When no `[sx]` API key is configured or `sx.mode = "off"`, the manager is
//! dormant and imposes zero overhead on the dial path. When provisioned:
//! - `mode = "always"` routes unrouted pooled requests through the `sx.org`
//!   residential proxy from the first attempt.
//! - `mode = "429"` sends the first attempt normally, arms a sticky window
//!   (`clamp(retry_after, 1..=300)` seconds) on non-quota 429s from unrouted
//!   accounts, and retries via `sx.org` after the single sibling hop.
//! - Accounts with their own `accounts.<name>.routing` never arm or use
//!   `sx.org`.
//!
//! REST calls to `api.sx.org` (or loopback `SX_API_BASE` in tests) go direct,
//! bounded to 15 seconds and 1 MiB, and never log or return the API key.

use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use http::header::{ACCEPT, CONTENT_TYPE};
use http::{HeaderValue, Method, Request, Uri};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tug_config::{ConfigSecret, RoutingUrl, SxConfig, SxMode, is_loopback_host};

use crate::net::{Chunks, Connector, Origin};

/// Default `sx.org` REST API base.
const DEFAULT_SX_BASE: &str = "https://api.sx.org";

/// Timeout for `sx.org` provisioning and balance HTTP calls.
const SX_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum `sx.org` JSON reply body size.
const SX_MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Sticky rate-limit window bounds in seconds.
const STICKY_MIN_SECS: u64 = 1;
const STICKY_MAX_SECS: u64 = 300;

/// Public status snapshot of `sx.org` for API / CLI / TUI views. Never carries
/// credentials or proxy passwords.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SxStatus {
    /// Whether an `sx.org` API key is configured.
    pub configured: bool,
    /// Effective routing mode (`off`, `429`, `always`).
    pub mode: SxMode,
    /// Whether a residential proxy port is currently provisioned and ready.
    pub provisioned: bool,
    /// Masked `host:port` of the provisioned proxy, when ready.
    pub proxy: Option<String>,
    /// Last provisioning error (without API key or proxy password), if any.
    pub last_error: Option<String>,
}

/// Account balance returned by `GET /v2/user/balance`.
#[derive(Debug, Clone, PartialEq)]
pub struct SxBalance {
    /// Available account balance in USD, when reported.
    pub balance: Option<f64>,
    /// Available traffic in GB, when reported.
    pub traffic_gb: Option<f64>,
}

#[derive(Debug, Clone)]
struct ProvisionedPort {
    proxy: RoutingUrl,
    host_port: String,
    #[allow(dead_code)]
    port_id: Option<String>,
}

#[derive(Default)]
struct SxInner {
    api_key: Option<ConfigSecret>,
    mode: SxMode,
    port: Option<ProvisionedPort>,
    last_error: Option<String>,
    rl_until: Option<Instant>,
    api_base_override: Option<String>,
}

/// Shared in-process `sx.org` manager read by [`Connector`] and
/// [`Core`](crate::Core).
pub struct SxManager {
    inner: Mutex<SxInner>,
}

impl Default for SxManager {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SxManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.status();
        f.debug_struct("SxManager")
            .field("configured", &s.configured)
            .field("mode", &s.mode)
            .field("provisioned", &s.provisioned)
            .field("proxy", &s.proxy)
            .finish()
    }
}

impl SxManager {
    /// Creates a dormant manager (`mode = Off`, no API key, no provisioned port).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SxInner {
                api_key: None,
                mode: SxMode::Off,
                port: None,
                last_error: None,
                rl_until: None,
                api_base_override: None,
            }),
        }
    }

    /// Sets an in-process test override for the `sx.org` REST API base URL
    /// (`test.sx_api_base`), taking precedence over `SX_API_BASE`.
    pub(crate) fn set_api_base_override(&self, base: Option<String>) {
        self.lock().api_base_override = base;
    }

    fn effective_base(&self) -> Option<String> {
        self.lock()
            .api_base_override
            .clone()
            .or_else(|| std::env::var("SX_API_BASE").ok())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SxInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Snapshot safe for API responses and TUI rendering.
    #[must_use]
    pub fn status(&self) -> SxStatus {
        let g = self.lock();
        SxStatus {
            configured: g.api_key.is_some(),
            mode: g.mode,
            provisioned: g.api_key.is_some() && g.port.is_some(),
            proxy: g.port.as_ref().map(|p| p.host_port.clone()),
            last_error: g.last_error.clone(),
        }
    }

    /// Provisioned HTTP `CONNECT` proxy URL, if ready and not in `Off` mode.
    #[must_use]
    pub fn proxy(&self) -> Option<RoutingUrl> {
        let g = self.lock();
        if g.api_key.is_none() || g.mode == SxMode::Off {
            return None;
        }
        g.port.as_ref().map(|p| p.proxy.clone())
    }

    /// Whether unrouted pooled requests route through `sx.org` on the first
    /// attempt.
    #[must_use]
    pub fn use_by_default(&self) -> bool {
        let g = self.lock();
        g.api_key.is_some() && g.port.is_some() && g.mode == SxMode::Always
    }

    /// Whether an unrouted account's non-quota 429 may retry through `sx.org`.
    #[must_use]
    pub fn use_on_429(&self) -> bool {
        let g = self.lock();
        g.api_key.is_some() && g.port.is_some() && g.mode != SxMode::Off
    }

    /// Whether a new MITM tunnel should route through `sx.org`.
    #[must_use]
    pub fn use_for_connect(&self) -> bool {
        let g = self.lock();
        if g.api_key.is_none() || g.port.is_none() || g.mode == SxMode::Off {
            return false;
        }
        g.mode == SxMode::Always || g.rl_until.is_some_and(|until| Instant::now() < until)
    }

    /// Arms the sticky `429` routing window for `clamp(seconds, 1..=300)`.
    pub fn note_rate_limited(&self, seconds: u64) {
        let clamped = seconds.clamp(STICKY_MIN_SECS, STICKY_MAX_SECS);
        let until = Instant::now() + Duration::from_secs(clamped);
        let mut g = self.lock();
        g.rl_until = Some(g.rl_until.map_or(until, |prev| prev.max(until)));
    }

    /// Whether the sticky `429` window is currently active.
    #[must_use]
    pub fn is_recently_rate_limited(&self) -> bool {
        self.lock()
            .rl_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Applies `[sx]` config synchronously (clearing port if key or mode turns
    /// off) and returns `Some(api_key)` when provisioning should run.
    pub(crate) fn stage_config(&self, cfg: &SxConfig) -> Option<ConfigSecret> {
        let mut g = self.lock();
        let new_mode = cfg.effective_mode();
        let Some(key) = cfg.api_key().cloned() else {
            g.api_key = None;
            g.mode = SxMode::Off;
            g.port = None;
            g.last_error = None;
            return None;
        };
        let key_changed = g.api_key.as_ref() != Some(&key);
        g.api_key = Some(key.clone());
        g.mode = new_mode;
        if new_mode == SxMode::Off {
            g.port = None;
            g.last_error = None;
            return None;
        }
        if key_changed || g.port.is_none() {
            if key_changed {
                g.port = None;
            }
            Some(key)
        } else {
            None
        }
    }

    /// Applies `[sx]` config and provisions a residential port over `connector`
    /// when enabled and not yet provisioned. Never fails startup: records any
    /// provisioning error in `status().last_error` and logs it.
    pub async fn apply_config(
        &self,
        connector: &Connector,
        cfg: &SxConfig,
        cancel: &CancellationToken,
    ) {
        let Some(key) = self.stage_config(cfg) else {
            return;
        };
        let base = self.effective_base();
        match provision_port(connector, key.as_str(), base.as_deref(), cancel).await {
            Ok(port) => {
                let shown = port.host_port.clone();
                let mut g = self.lock();
                if g.api_key.as_ref() == Some(&key) && g.mode != SxMode::Off {
                    g.port = Some(port);
                    g.last_error = None;
                    tracing::info!(proxy = %shown, mode = ?g.mode, "sx.org residential proxy ready");
                }
            }
            Err(err) => {
                let mut g = self.lock();
                if g.api_key.as_ref() == Some(&key) {
                    g.port = None;
                    g.last_error = Some(err.clone());
                }
                tracing::warn!(error = %err, "sx.org provisioning failed");
            }
        }
    }

    /// Queries `GET /v2/user/balance` for the currently configured `sx.org`
    /// key. Returns `None` when unconfigured or on any error.
    pub async fn balance(
        &self,
        connector: &Connector,
        cancel: &CancellationToken,
    ) -> Option<SxBalance> {
        let (key, base) = {
            let g = self.lock();
            (g.api_key.clone()?, g.api_base_override.clone())
        };
        let effective = base.or_else(|| std::env::var("SX_API_BASE").ok());
        fetch_balance(connector, key.as_str(), effective.as_deref(), cancel)
            .await
            .ok()
    }

    /// Installs a pre-built proxy directly in tests without hitting REST APIs.
    #[cfg(test)]
    pub(crate) fn install_for_test(&self, proxy: RoutingUrl, mode: SxMode) {
        let host_port = format!("{}:{}", proxy.host(), proxy.port());
        let mut g = self.lock();
        g.api_key = Some(ConfigSecret::new("test-key"));
        g.mode = mode;
        g.port = Some(ProvisionedPort {
            proxy,
            host_port,
            port_id: Some("test-port".to_owned()),
        });
        g.last_error = None;
    }
}

/// Validates and returns the `sx.org` API base URL.
///
/// Accepts `https://` anywhere or `http://` on loopback only. Refuses any
/// invalid non-empty `SX_API_BASE` override rather than falling back to the
/// default.
pub(crate) fn sx_api_base(env_value: Option<&str>) -> Result<(Origin, String), String> {
    let raw = match env_value {
        Some(v) if !v.is_empty() => v,
        _ => DEFAULT_SX_BASE,
    };
    let trimmed = raw.trim_end_matches('/');
    let uri: Uri = trimmed.parse().map_err(|_| bad_sx_base_msg(raw))?;
    let scheme = uri.scheme_str().unwrap_or("");
    let host = uri.host().unwrap_or("");
    let allowed = scheme == "https" || (scheme == "http" && is_loopback_host(host));
    if !allowed {
        return Err(bad_sx_base_msg(raw));
    }
    let origin = Origin::try_from(&uri).map_err(|_| bad_sx_base_msg(raw))?;
    let base_path = uri.path().trim_end_matches('/').to_owned();
    Ok((origin, base_path))
}

fn bad_sx_base_msg(raw: &str) -> String {
    format!(
        "refusing to call sx.org: SX_API_BASE={raw:?} must be https:// (plain http:// is allowed for loopback only), since the API key rides in the URL; fix or unset it"
    )
}

async fn provision_port(
    connector: &Connector,
    api_key: &str,
    base_override: Option<&str>,
    cancel: &CancellationToken,
) -> Result<ProvisionedPort, String> {
    let (origin, base_path) = sx_api_base(base_override)?;

    let list = sx_get(
        connector,
        &origin,
        &base_path,
        "/v2/proxy/ports",
        api_key,
        &[("per_page", "50")],
        cancel,
    )
    .await?;
    if let Some(proxies) = list
        .get("message")
        .and_then(|m| m.get("proxies"))
        .and_then(Value::as_array)
    {
        for p in proxies {
            if p.get("status").and_then(Value::as_i64) == Some(1)
                && let Some(port) = parse_port(p)
            {
                return Ok(port);
            }
        }
    }

    let body = serde_json::json!({
        "country_code": "US",
        "proxy_type_id": 1,
        "type_id": 1,
    });
    let created = sx_post(
        connector,
        &origin,
        &base_path,
        "/v2/proxy/create-port",
        api_key,
        &body,
        cancel,
    )
    .await?;
    if created.get("success").and_then(Value::as_bool) == Some(true)
        && let Some(data) = created.get("data")
        && let Some(port) = parse_port(data)
    {
        return Ok(port);
    }
    let detail = created
        .get("errors")
        .map(Value::to_string)
        .or_else(|| {
            created
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unexpected reply".to_owned());
    Err(format!("sx.org create-port failed: {detail}"))
}

async fn fetch_balance(
    connector: &Connector,
    api_key: &str,
    base_override: Option<&str>,
    cancel: &CancellationToken,
) -> Result<SxBalance, String> {
    let (origin, base_path) = sx_api_base(base_override)?;
    let val = sx_get(
        connector,
        &origin,
        &base_path,
        "/v2/user/balance",
        api_key,
        &[],
        cancel,
    )
    .await?;
    if val.get("success").and_then(Value::as_bool) != Some(true) {
        return Err("sx.org balance call returned success=false".to_owned());
    }
    let balance = extract_f64(&val, "balance");
    let traffic_gb = extract_f64(&val, "traffic").or_else(|| extract_f64(&val, "gb"));
    Ok(SxBalance {
        balance,
        traffic_gb,
    })
}

fn extract_f64(val: &Value, key: &str) -> Option<f64> {
    let field = val
        .get(key)
        .or_else(|| val.get("data").and_then(|d| d.get(key)))?;
    field
        .as_f64()
        .or_else(|| field.as_str().and_then(|s| s.parse::<f64>().ok()))
}

async fn sx_get(
    connector: &Connector,
    origin: &Origin,
    base_path: &str,
    path: &str,
    api_key: &str,
    extra: &[(&str, &str)],
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let target = build_sx_target(base_path, path, api_key, extra)?;
    let mut req = Request::builder()
        .method(Method::GET)
        .uri(target)
        .header(ACCEPT, HeaderValue::from_static("application/json"))
        .body(Chunks::default())
        .map_err(|_| format!("could not build sx.org GET {path}"))?;
    *req.method_mut() = Method::GET;
    send_sx_json(connector, origin, path, req, cancel).await
}

async fn sx_post(
    connector: &Connector,
    origin: &Origin,
    base_path: &str,
    path: &str,
    api_key: &str,
    body: &Value,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let target = build_sx_target(base_path, path, api_key, &[])?;
    let bytes =
        serde_json::to_vec(body).map_err(|_| format!("could not encode sx.org POST {path}"))?;
    let req = Request::builder()
        .method(Method::POST)
        .uri(target)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(ACCEPT, HeaderValue::from_static("application/json"))
        .body(Chunks::from(bytes::Bytes::from(bytes)))
        .map_err(|_| format!("could not build sx.org POST {path}"))?;
    send_sx_json(connector, origin, path, req, cancel).await
}

async fn send_sx_json(
    connector: &Connector,
    origin: &Origin,
    path: &str,
    req: Request<Chunks>,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let resp = connector
        .call_direct_raw(origin, req, SX_TIMEOUT, SX_MAX_REPLY_BYTES, cancel)
        .await
        .map_err(|err| format!("sx.org {path} request failed ({})", err.cause()))?;
    serde_json::from_slice::<Value>(resp.body()).map_err(|_| {
        format!(
            "sx.org {path} returned invalid JSON (HTTP {})",
            resp.status().as_u16()
        )
    })
}

fn build_sx_target(
    base_path: &str,
    path: &str,
    api_key: &str,
    extra: &[(&str, &str)],
) -> Result<Uri, String> {
    let mut query = format!("apiKey={}", percent_encode_query(api_key));
    for (k, v) in extra {
        query.push('&');
        query.push_str(k);
        query.push('=');
        query.push_str(&percent_encode_query(v));
    }
    let full = format!("{base_path}{path}?{query}");
    full.parse::<Uri>()
        .map_err(|_| format!("invalid sx.org path {path}"))
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Parses either `ports`-list (`{ proxy: "host:port", login, password, id }`)
/// or `create-port` (`{ server, port, login, password, id }`) shape.
fn parse_port(val: &Value) -> Option<ProvisionedPort> {
    let login = val
        .get("login")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let password = val
        .get("password")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let (host, port): (String, u16) = if let Some(addr) = val.get("proxy").and_then(Value::as_str) {
        let (h, p) = addr.rsplit_once(':')?;
        let parsed = p.parse::<u16>().ok().filter(|&n| n >= 1)?;
        (h.to_owned(), parsed)
    } else {
        let h = val.get("server").and_then(Value::as_str)?;
        let p = val
            .get("port")
            .and_then(|v| {
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u16>().ok()))
            })
            .filter(|&n| n >= 1)?;
        (h.to_owned(), p)
    };
    let port_id = val.get("id").map(|v| match v {
        Value::String(s) => s.clone(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            v.to_string()
        }
    });
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let raw = format!(
        "http://{}:{}@{host_part}:{port}",
        percent_encode_query(login),
        percent_encode_query(password),
    );
    let proxy = RoutingUrl::parse_http_proxy(&raw).ok()?;
    Some(ProvisionedPort {
        proxy,
        host_port: format!("{host_part}:{port}"),
        port_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sx_api_base_accepts_https_and_loopback_http_only() {
        assert!(sx_api_base(None).is_ok());
        assert!(sx_api_base(Some("https://api.sx.org")).is_ok());
        assert!(sx_api_base(Some("http://127.0.0.1:9999")).is_ok());
        assert!(sx_api_base(Some("http://localhost:9999")).is_ok());
        assert!(sx_api_base(Some("http://[::1]:9999")).is_ok());
        assert!(sx_api_base(Some("http://evil.example:80")).is_err());
        assert!(sx_api_base(Some("not-a-url")).is_err());
    }

    #[test]
    fn parses_both_ports_list_and_create_port_shapes() {
        let list_entry = serde_json::json!({
            "id": 42,
            "status": 1,
            "proxy": "198.51.100.10:12345",
            "login": "user-1",
            "password": "p@ss/word"
        });
        let p1 = parse_port(&list_entry).unwrap();
        assert_eq!(p1.host_port, "198.51.100.10:12345");
        assert_eq!(p1.proxy.username(), Some("user-1"));
        assert_eq!(p1.proxy.password(), Some("p@ss/word"));

        let created = serde_json::json!({
            "id": "p-99",
            "server": "198.51.100.20",
            "port": "54321",
            "login": "u2",
            "password": "pw2"
        });
        let p2 = parse_port(&created).unwrap();
        assert_eq!(p2.host_port, "198.51.100.20:54321");
        assert_eq!(p2.proxy.port(), 54321);
    }

    #[test]
    fn sticky_window_and_mode_helpers_behave_as_expected() {
        let sx = SxManager::new();
        assert_eq!(
            (sx.use_by_default(), sx.use_on_429(), sx.use_for_connect()),
            (false, false, false)
        );
        let proxy = RoutingUrl::parse_http_proxy("http://u:p@127.0.0.1:8080").unwrap();
        sx.install_for_test(proxy.clone(), SxMode::On429);
        assert_eq!(
            (sx.use_by_default(), sx.use_on_429(), sx.use_for_connect()),
            (false, true, false)
        );
        sx.note_rate_limited(5);
        assert_eq!(
            (sx.is_recently_rate_limited(), sx.use_for_connect()),
            (true, true)
        );
        sx.install_for_test(proxy, SxMode::Always);
        assert_eq!(
            (sx.use_by_default(), sx.use_on_429(), sx.use_for_connect()),
            (true, true, true)
        );
    }
}
