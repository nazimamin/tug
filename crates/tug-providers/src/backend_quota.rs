//! Quota and balance probing for known third-party Anthropic-compatible
//! backends, plus optional synthesis of `anthropic-ratelimit-unified-*`
//! response headers.
//!
//! This module is the only place in the workspace that knows vendor-specific
//! third-party hosts, paths, auth header shapes, and reply JSON schemas.

use std::time::Duration;

use http::header::{ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, HeaderValue};
use http::{HeaderMap, Uri};
use serde_json::Value;

use crate::credit::parse_iso_ms;
use crate::rewrite::upstream_host;
use crate::text::safe_line;
use crate::token::json_f64;

fn safe_str(raw: &str, max: usize) -> String {
    safe_line(raw, max)
        .map(|t| t.as_str().to_owned())
        .unwrap_or_default()
}

/// Maximum response bytes buffered from a third-party quota or balance reply.
pub const BACKEND_QUOTA_RESPONSE_LIMIT: usize = 64 * 1024;
/// Default request timeout for a backend quota read (10 seconds).
pub const BACKEND_QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum request timeout for a best-effort secondary balance read (5 seconds).
pub const BACKEND_BALANCE_MAX_TIMEOUT: Duration = Duration::from_secs(5);

const BIGMODEL_BALANCE_ORIGIN: &str = "https://www.bigmodel.cn";
const ZAI_LIMIT_PATH: &str = "/api/monitor/usage/quota/limit";
const ZAI_BALANCE_PATH: &str = "/api/biz/account/query-customer-account-report";
const DEEPSEEK_PATH: &str = "/user/balance";
const NANOGPT_PATH: &str = "/api/subscription/v1/usage";
const KIMI_PATH: &str = "/coding/v1/usages";
const MOONSHOT_PATH: &str = "/v1/users/me/balance";

/// One machine-readable window reported by a third-party backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackendQuotaWindow {
    /// Used fraction in `0.0..=1.0`.
    pub utilization: f64,
    /// Optional window reset timestamp in epoch milliseconds.
    pub reset_at_ms: Option<i64>,
}

/// Structured windows reported by a third-party backend when available.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BackendQuotaWindows {
    /// Five-hour / session window.
    pub five_hour: Option<BackendQuotaWindow>,
    /// Weekly window.
    pub weekly: Option<BackendQuotaWindow>,
    /// Monthly window.
    pub monthly: Option<BackendQuotaWindow>,
}

impl BackendQuotaWindows {
    /// True when no window is populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.five_hour.is_none() && self.weekly.is_none() && self.monthly.is_none()
    }
}

/// Normalized quota or balance reading for a third-party backend account.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendQuota {
    /// Short row label (`"Balance"` or `"Plan"`).
    pub label: String,
    /// Human-readable summary (e.g. `"$26.11"` or `"5h 40% (resets 2h) · week 12%"`).
    pub text: String,
    /// Governing used fraction in `0.0..=1.0` when the backend reports
    /// percentage windows, or `None` for balance-only providers.
    pub utilization: Option<f64>,
    /// Reading timestamp in epoch milliseconds.
    pub at_ms: i64,
    /// Structured windows when the backend publishes them.
    pub windows: Option<BackendQuotaWindows>,
}

/// Secondary pay-as-you-go balance reading (used by Z.ai / BigModel).
#[derive(Debug, Clone, PartialEq)]
pub struct BackendBalance {
    /// Numeric balance amount.
    pub amount: f64,
    /// Formatted money text (e.g. `"$12.50"` or `"¥50.00"`).
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vendor {
    DeepSeek,
    NanoGpt,
    ZaiGlobal,
    ZaiMainland,
    Kimi,
    MoonshotUsd,
    MoonshotCny,
}

struct VendorSpec {
    host: &'static str,
    vendor: Vendor,
}

const VENDORS: &[VendorSpec] = &[
    VendorSpec {
        host: "api.deepseek.com",
        vendor: Vendor::DeepSeek,
    },
    VendorSpec {
        host: "api.nano-gpt.com",
        vendor: Vendor::NanoGpt,
    },
    VendorSpec {
        host: "api.z.ai",
        vendor: Vendor::ZaiGlobal,
    },
    VendorSpec {
        host: "open.bigmodel.cn",
        vendor: Vendor::ZaiMainland,
    },
    VendorSpec {
        host: "api.kimi.com",
        vendor: Vendor::Kimi,
    },
    VendorSpec {
        host: "api.kimi.ai",
        vendor: Vendor::Kimi,
    },
    VendorSpec {
        host: "api.moonshot.ai",
        vendor: Vendor::MoonshotUsd,
    },
    VendorSpec {
        host: "api.moonshot.cn",
        vendor: Vendor::MoonshotCny,
    },
];

fn vendor_for(upstream: &str) -> Option<Vendor> {
    let host = upstream_host(upstream)?;
    VENDORS
        .iter()
        .find(|spec| host == spec.host || host.ends_with(&format!(".{}", spec.host)))
        .map(|spec| spec.vendor)
}

/// True when `upstream` matches one of the known third-party quota backends.
#[must_use]
pub fn has_backend_quota(upstream: &str) -> bool {
    vendor_for(upstream).is_some()
}

/// Ready-to-send request plan for probing one third-party backend's quota
/// (plus optional best-effort balance request) and parsing the replies.
#[derive(Clone)]
pub struct BackendQuotaPlan {
    vendor: Vendor,
    primary_uri: Uri,
    balance_uri: Option<Uri>,
    headers: HeaderMap,
}

impl std::fmt::Debug for BackendQuotaPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.keys().map(http::HeaderName::as_str).collect();
        f.debug_struct("BackendQuotaPlan")
            .field("vendor", &self.vendor)
            .field("primary_uri", &self.primary_uri)
            .field("balance_uri", &self.balance_uri)
            .field("header_names", &names)
            .finish()
    }
}

impl BackendQuotaPlan {
    /// Primary quota/balance URI to fetch with `GET`.
    #[must_use]
    pub fn primary_uri(&self) -> &Uri {
        &self.primary_uri
    }

    /// Optional secondary best-effort balance URI to fetch after the primary.
    #[must_use]
    pub fn balance_uri(&self) -> Option<&Uri> {
        self.balance_uri.as_ref()
    }

    /// HTTP headers to send on both primary and balance requests.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Parses the primary reply body into a normalized [`BackendQuota`].
    #[must_use]
    pub fn parse_primary(&self, body: &[u8], now_ms: i64) -> Option<BackendQuota> {
        let json: Value = serde_json::from_slice(body).ok()?;
        let mut reading = match self.vendor {
            Vendor::DeepSeek => parse_deepseek(&json),
            Vendor::NanoGpt => parse_nanogpt(&json, now_ms),
            Vendor::ZaiGlobal | Vendor::ZaiMainland => parse_zai(&json, now_ms),
            Vendor::Kimi => parse_kimi(&json, now_ms),
            Vendor::MoonshotUsd => parse_moonshot(&json, "$"),
            Vendor::MoonshotCny => parse_moonshot(&json, "¥"),
        }?;
        reading.at_ms = now_ms;
        Some(reading)
    }

    /// Parses the optional secondary balance reply body.
    #[must_use]
    pub fn parse_balance(&self, body: &[u8]) -> Option<BackendBalance> {
        let symbol = match self.vendor {
            Vendor::ZaiGlobal => "$",
            Vendor::ZaiMainland => "¥",
            Vendor::DeepSeek
            | Vendor::NanoGpt
            | Vendor::Kimi
            | Vendor::MoonshotUsd
            | Vendor::MoonshotCny => return None,
        };
        let json: Value = serde_json::from_slice(body).ok()?;
        parse_zai_balance(&json, symbol)
    }
}

/// Builds a [`BackendQuotaPlan`] for `upstream` and `credential`, or `None`
/// when `upstream` is not a recognized quota backend or cannot form a valid
/// request.
#[must_use]
pub fn backend_quota_plan(upstream: &str, credential: &str) -> Option<BackendQuotaPlan> {
    let vendor = vendor_for(upstream)?;
    let origin = origin_of(upstream)?;
    let path = match vendor {
        Vendor::DeepSeek => DEEPSEEK_PATH,
        Vendor::NanoGpt => NANOGPT_PATH,
        Vendor::ZaiGlobal | Vendor::ZaiMainland => ZAI_LIMIT_PATH,
        Vendor::Kimi => KIMI_PATH,
        Vendor::MoonshotUsd | Vendor::MoonshotCny => MOONSHOT_PATH,
    };
    let primary_uri = format!("{origin}{path}").parse::<Uri>().ok()?;
    let balance_uri = match vendor {
        Vendor::ZaiGlobal => Some(format!("{origin}{ZAI_BALANCE_PATH}").parse::<Uri>().ok()?),
        Vendor::ZaiMainland => Some(
            format!("{BIGMODEL_BALANCE_ORIGIN}{ZAI_BALANCE_PATH}")
                .parse::<Uri>()
                .ok()?,
        ),
        Vendor::DeepSeek
        | Vendor::NanoGpt
        | Vendor::Kimi
        | Vendor::MoonshotUsd
        | Vendor::MoonshotCny => None,
    };
    let headers = build_headers(vendor, credential)?;
    Some(BackendQuotaPlan {
        vendor,
        primary_uri,
        balance_uri,
        headers,
    })
}

fn origin_of(upstream: &str) -> Option<String> {
    let uri: Uri = upstream.trim().parse().ok()?;
    let scheme = uri.scheme_str()?;
    let auth = uri.authority()?;
    Some(format!("{scheme}://{auth}"))
}

fn build_headers(vendor: Vendor, credential: &str) -> Option<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    match vendor {
        Vendor::ZaiGlobal | Vendor::ZaiMainland => {
            headers.insert(AUTHORIZATION, HeaderValue::from_str(credential).ok()?);
            headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en"));
        }
        Vendor::DeepSeek
        | Vendor::NanoGpt
        | Vendor::Kimi
        | Vendor::MoonshotUsd
        | Vendor::MoonshotCny => {
            let bearer = format!("Bearer {credential}");
            headers.insert(AUTHORIZATION, HeaderValue::from_str(&bearer).ok()?);
        }
    }
    Some(headers)
}

/// Merges a best-effort secondary balance into a primary reading. A zero
/// balance is ignored so it never masks an unrecognized quota reply.
#[must_use]
pub fn merge_backend_balance(
    reading: Option<BackendQuota>,
    balance: Option<BackendBalance>,
    now_ms: i64,
) -> Option<BackendQuota> {
    let Some(bal) = balance.filter(|b| b.amount != 0.0) else {
        return reading;
    };
    match reading {
        Some(mut existing) => {
            existing.text = format!("{} · balance {}", existing.text, bal.text);
            Some(existing)
        }
        None => Some(BackendQuota {
            label: "Balance".to_owned(),
            text: bal.text,
            utilization: None,
            at_ms: now_ms,
            windows: None,
        }),
    }
}

/// Formats a signed amount with a leading minus before the currency symbol
/// (for example `-$3.00`, not `$-3.00`).
#[must_use]
pub fn money_text(symbol: &str, amount: f64) -> String {
    if amount < 0.0 {
        format!("-{symbol}{:.2}", amount.abs())
    } else {
        format!("{symbol}{amount:.2}")
    }
}

/// Formats a countdown in milliseconds.
#[must_use]
pub fn format_until_ms(ms: i64) -> String {
    if ms <= 0 {
        return "now".to_owned();
    }
    let m = ms / 60_000;
    if m < 60 {
        return format!("{m}m");
    }
    let h = m / 60;
    if h < 24 {
        let rem = m % 60;
        return if rem != 0 {
            format!("{h}h{rem}m")
        } else {
            format!("{h}h")
        };
    }
    let d = h / 24;
    let rem = h % 24;
    if rem != 0 {
        format!("{d}d{rem}h")
    } else {
        format!("{d}d")
    }
}

fn parse_deepseek(body: &Value) -> Option<BackendQuota> {
    let info = body.get("balance_infos")?.as_array()?.first()?;
    let amount = json_f64(info.get("total_balance"))?;
    let currency = safe_str(
        info.get("currency").and_then(Value::as_str).unwrap_or(""),
        8,
    )
    .to_ascii_uppercase();
    let base = match currency.as_str() {
        "USD" => money_text("$", amount),
        "CNY" => money_text("¥", amount),
        "" => money_text("", amount),
        other => format!("{} {other}", money_text("", amount)),
    };
    let unavailable = body.get("is_available").and_then(Value::as_bool) == Some(false);
    let text = if unavailable {
        format!("{base} (unavailable)")
    } else {
        base
    };
    Some(BackendQuota {
        label: "Balance".to_owned(),
        text,
        utilization: None,
        at_ms: 0,
        windows: None,
    })
}

fn parse_nanogpt(body: &Value, now_ms: i64) -> Option<BackendQuota> {
    let active = body.get("active")?.as_bool()?;
    if !active {
        let state = safe_str(
            body.get("state")
                .and_then(Value::as_str)
                .unwrap_or("inactive"),
            16,
        );
        return Some(BackendQuota {
            label: "Plan".to_owned(),
            text: format!("subscription {state}"),
            utilization: None,
            at_ms: 0,
            windows: None,
        });
    }
    let mut parts = Vec::new();
    let mut max_used = 0.0_f64;
    for (label, key) in [
        ("day", "dailyInputTokens"),
        ("week", "weeklyInputTokens"),
        ("trial", "tokens"),
    ] {
        let Some(w) = body.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used) = json_f64(w.get("percentUsed")).filter(|&u| u >= 0.0) else {
            continue;
        };
        let reset_at = json_f64(w.get("resetAt"))
            .filter(|&r| r > 0.0)
            .map(|r| r as i64);
        let degraded = w.get("degraded").and_then(Value::as_bool) == Some(true);
        let tilde = if degraded { "~" } else { "" };
        let pct = (used * 100.0).round() as i64;
        let until = reset_at.map_or_else(String::new, |r| {
            format!(" (resets {})", format_until_ms(r - now_ms))
        });
        parts.push(format!("{tilde}{label} {pct}%{until}"));
        if used > max_used {
            max_used = used;
        }
    }
    if parts.is_empty() {
        return None;
    }
    append_nanogpt_advice(body, &mut parts);
    Some(BackendQuota {
        label: "Plan".to_owned(),
        text: parts.join(" · "),
        utilization: Some(max_used.min(1.0)),
        at_ms: 0,
        windows: None,
    })
}

fn append_nanogpt_advice(body: &Value, parts: &mut Vec<String>) {
    let routing = body.get("routing");
    match routing
        .and_then(|r| r.get("recommendedMode"))
        .and_then(Value::as_str)
    {
        Some("paygo") => {
            let allows = routing
                .and_then(|r| r.get("paidSpendPolicyAllowsBalance"))
                .and_then(Value::as_bool);
            parts.push(
                if allows == Some(false) {
                    "balance not allowed"
                } else {
                    "billing balance"
                }
                .to_owned(),
            );
        }
        Some("unavailable") => parts.push("unavailable".to_owned()),
        _ => {}
    }
    if body.get("state").and_then(Value::as_str) == Some("grace") {
        parts.push("grace period".to_owned());
    }
}

fn parse_zai(body: &Value, now_ms: i64) -> Option<BackendQuota> {
    let limits = body.get("data")?.get("limits")?.as_array()?;
    let mut order: Vec<(&'static str, BackendQuotaWindow)> = Vec::new();
    for row in limits {
        let Some((name, win)) = parse_zai_row(row) else {
            continue;
        };
        if let Some((_, existing)) = order.iter_mut().find(|(n, _)| *n == name) {
            if win.utilization > existing.utilization {
                *existing = win;
            }
        } else {
            order.push((name, win));
        }
    }
    if order.is_empty() {
        return None;
    }
    let mut structured = BackendQuotaWindows::default();
    let mut parts = Vec::with_capacity(order.len());
    let mut max_used = 0.0_f64;
    for (name, win) in order {
        max_used = max_used.max(win.utilization);
        if name == "5h" {
            structured.five_hour = Some(win);
        } else if name == "week" {
            structured.weekly = Some(win);
        }
        parts.push(format_window_part(name, win, now_ms));
    }
    Some(BackendQuota {
        label: "Plan".to_owned(),
        text: parts.join(" · "),
        utilization: Some(max_used),
        at_ms: 0,
        windows: Some(structured),
    })
}

fn parse_zai_row(row: &Value) -> Option<(&'static str, BackendQuotaWindow)> {
    let kind = row.get("type")?.as_str()?;
    if kind != "TOKENS_LIMIT" && kind != "CREDIT_LIMIT" {
        return None;
    }
    let fraction = if kind == "CREDIT_LIMIT"
        && let (Some(spent), Some(allowance)) = (
            json_f64(row.get("currentValue")),
            json_f64(row.get("usage")),
        )
        && allowance > 0.0
    {
        spent / allowance
    } else {
        json_f64(row.get("percentage"))? / 100.0
    };
    let unit = row.get("unit").and_then(Value::as_i64);
    let number = row.get("number").and_then(Value::as_i64);
    let name = match (unit, number) {
        (Some(3), Some(5)) => "5h",
        (Some(6), Some(1)) => "week",
        _ => return None,
    };
    let reset_at_ms = json_f64(row.get("nextResetTime"))
        .filter(|&r| r > 0.0)
        .map(|r| r as i64);
    Some((
        name,
        BackendQuotaWindow {
            utilization: fraction.clamp(0.0, 1.0),
            reset_at_ms,
        },
    ))
}

fn parse_zai_balance(body: &Value, symbol: &str) -> Option<BackendBalance> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let data = body.get("data").and_then(Value::as_object)?;
    let amount =
        json_f64(data.get("availableBalance")).or_else(|| json_f64(data.get("balance")))?;
    Some(BackendBalance {
        amount,
        text: money_text(symbol, amount),
    })
}

#[derive(Debug, Clone, Copy)]
struct KimiCounter {
    utilization: f64,
    used: f64,
    reliable: bool,
    reset_at_ms: Option<i64>,
}

fn kimi_ratio(pool: Option<&Value>) -> Option<BackendQuotaWindow> {
    let obj = pool?.as_object()?;
    let ratio = json_f64(obj.get("used_ratio")).filter(|&r| r >= 0.0)?;
    let reset_at_ms = obj
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(parse_iso_ms);
    Some(BackendQuotaWindow {
        utilization: ratio.min(1.0),
        reset_at_ms,
    })
}

fn kimi_count(detail: Option<&Value>) -> Option<KimiCounter> {
    let obj = detail?.as_object()?;
    let limit = json_f64(obj.get("limit")).filter(|&l| l > 0.0)?;
    let (used, reliable) = if let Some(u) = json_f64(obj.get("used")).filter(|&v| v >= 0.0) {
        (u, true)
    } else if let Some(rem) = json_f64(obj.get("remaining")).filter(|&v| v >= 0.0 && v <= limit) {
        (limit - rem, true)
    } else {
        (0.0, false)
    };
    let reset_at_ms = obj
        .get("resetTime")
        .and_then(Value::as_str)
        .and_then(parse_iso_ms);
    Some(KimiCounter {
        utilization: (used / limit).clamp(0.0, 1.0),
        used,
        reliable,
        reset_at_ms,
    })
}

fn kimi_resolve(
    ratio: Option<BackendQuotaWindow>,
    count: Option<KimiCounter>,
    weekly_count: Option<KimiCounter>,
    has_monthly: bool,
) -> Option<BackendQuotaWindow> {
    if let (Some(r), Some(c)) = (ratio, count)
        && r.utilization == 0.0
        && !has_monthly
        && weekly_count.is_some_and(|w| w.reliable)
        && c.used > 0.0
        && let (Some(cr), Some(rr)) = (c.reset_at_ms, r.reset_at_ms)
        && (cr - rr).abs() <= 2000
    {
        return Some(BackendQuotaWindow {
            utilization: c.utilization,
            reset_at_ms: c.reset_at_ms,
        });
    }
    ratio.or_else(|| {
        count.filter(|c| c.reliable).map(|c| BackendQuotaWindow {
            utilization: c.utilization,
            reset_at_ms: c.reset_at_ms,
        })
    })
}

fn kimi_session_entry(body: &Value) -> Option<&Value> {
    let limits = body.get("limits")?.as_array()?;
    limits.iter().find(|entry| {
        let Some(window) = entry.get("window") else {
            return false;
        };
        let Some(dur) = json_f64(window.get("duration")) else {
            return false;
        };
        let mult = match window.get("timeUnit").and_then(Value::as_str) {
            Some("TIME_UNIT_MINUTE") => 1.0,
            Some("TIME_UNIT_HOUR") => 60.0,
            Some("TIME_UNIT_DAY") => 1440.0,
            _ => 0.0,
        };
        (dur * mult - 300.0).abs() < 1e-9
    })
}

fn parse_kimi(body: &Value, now_ms: i64) -> Option<BackendQuota> {
    let pools = body.get("usages").and_then(Value::as_object);
    let monthly = pools.and_then(|p| kimi_ratio(p.get("limit_month_total")));
    let weekly_count = kimi_count(body.get("usage"));
    let session_detail = kimi_session_entry(body).and_then(|e| e.get("detail"));
    let named = |key: &str| pools.is_none_or(|p| p.contains_key(key));

    let five_hour = if named("limit_5h") {
        kimi_resolve(
            pools.and_then(|p| kimi_ratio(p.get("limit_5h"))),
            kimi_count(session_detail),
            weekly_count,
            monthly.is_some(),
        )
    } else {
        None
    };
    let weekly = if named("limit_7d") {
        kimi_resolve(
            pools.and_then(|p| kimi_ratio(p.get("limit_7d"))),
            weekly_count,
            weekly_count,
            monthly.is_some(),
        )
    } else {
        None
    };

    let windows = BackendQuotaWindows {
        five_hour,
        weekly,
        monthly,
    };
    if windows.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut max_used = 0.0_f64;
    for (name, opt) in [("5h", five_hour), ("week", weekly), ("month", monthly)] {
        if let Some(w) = opt {
            max_used = max_used.max(w.utilization);
            parts.push(format_window_part(name, w, now_ms));
        }
    }
    Some(BackendQuota {
        label: "Plan".to_owned(),
        text: parts.join(" · "),
        utilization: Some(max_used),
        at_ms: 0,
        windows: Some(windows),
    })
}

fn parse_moonshot(body: &Value, symbol: &str) -> Option<BackendQuota> {
    if body.get("status").and_then(Value::as_bool) != Some(true)
        || body.get("code").and_then(Value::as_i64) != Some(0)
    {
        return None;
    }
    let data = body.get("data")?.as_object()?;
    let balance = json_f64(data.get("available_balance"))?;
    let cash = json_f64(data.get("cash_balance"));
    let deficit = match cash {
        Some(c) if c < 0.0 => format!(" · {} in deficit", money_text(symbol, c.abs())),
        _ => String::new(),
    };
    Some(BackendQuota {
        label: "Balance".to_owned(),
        text: format!("{}{deficit}", money_text(symbol, balance)),
        utilization: None,
        at_ms: 0,
        windows: None,
    })
}

fn format_window_part(name: &str, w: BackendQuotaWindow, now_ms: i64) -> String {
    let pct = (w.utilization * 100.0).round() as i64;
    let until = w.reset_at_ms.map_or_else(String::new, |r| {
        format!(" (resets {})", format_until_ms(r - now_ms))
    });
    format!("{name} {pct}%{until}")
}

/// Synthesizes `anthropic-ratelimit-unified-{5h,7d}-{utilization,reset}` and
/// `anthropic-ratelimit-unified-status: allowed` headers from probed
/// third-party windows.
///
/// Only emits windows whose `reset_at_ms` is strictly in the future (`> now_ms`).
#[must_use]
pub fn backend_quota_headers(
    windows: &BackendQuotaWindows,
    now_ms: i64,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::with_capacity(5);
    if let Some(w) = windows.five_hour
        && w.utilization.is_finite()
        && let Some(reset) = w.reset_at_ms.filter(|&r| r > now_ms)
    {
        out.push((
            "anthropic-ratelimit-unified-5h-utilization",
            format_utilization_number(w.utilization),
        ));
        out.push((
            "anthropic-ratelimit-unified-5h-reset",
            (reset / 1000).to_string(),
        ));
    }
    if let Some(w) = windows.weekly
        && w.utilization.is_finite()
        && let Some(reset) = w.reset_at_ms.filter(|&r| r > now_ms)
    {
        out.push((
            "anthropic-ratelimit-unified-7d-utilization",
            format_utilization_number(w.utilization),
        ));
        out.push((
            "anthropic-ratelimit-unified-7d-reset",
            (reset / 1000).to_string(),
        ));
    }
    if !out.is_empty() {
        out.push(("anthropic-ratelimit-unified-status", "allowed".to_owned()));
    }
    out
}

fn format_utilization_number(value: f64) -> String {
    if value == 0.0 {
        "0".to_owned()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_lookup_matches_exact_and_subdomains() {
        for url in [
            "https://api.deepseek.com/anthropic",
            "https://gw.api.deepseek.com/anthropic",
            "https://api.nano-gpt.com/api",
            "https://api.z.ai/api/anthropic",
            "https://open.bigmodel.cn/api/anthropic",
            "https://api.kimi.com/coding",
            "https://api.kimi.ai/coding",
            "https://api.moonshot.ai/anthropic",
            "https://api.moonshot.cn/anthropic",
        ] {
            assert!(has_backend_quota(url), "{url}");
        }
        assert!(!has_backend_quota("https://api.meta.ai"));
        assert!(!has_backend_quota("not a url"));
    }

    #[test]
    fn deepseek_and_moonshot_balance_parsing() {
        let ds = backend_quota_plan("https://api.deepseek.com/anthropic", "k").unwrap();
        assert_eq!(
            ds.primary_uri().to_string(),
            "https://api.deepseek.com/user/balance"
        );
        assert_eq!(ds.headers().get(AUTHORIZATION).unwrap(), "Bearer k");
        let r = ds
            .parse_primary(
                json!({"is_available": false, "balance_infos": [{"currency": "USD", "total_balance": "-3"}]})
                    .to_string()
                    .as_bytes(),
                1000,
            )
            .unwrap();
        assert_eq!(r.label, "Balance");
        assert_eq!(r.text, "-$3.00 (unavailable)");
        assert_eq!(r.utilization, None);

        let ms = backend_quota_plan("https://api.moonshot.cn/anthropic", "k").unwrap();
        let mr = ms
            .parse_primary(
                json!({"status": true, "code": 0, "data": {"available_balance": 12.5, "cash_balance": -2.0}})
                    .to_string()
                    .as_bytes(),
                1000,
            )
            .unwrap();
        assert_eq!(mr.text, "¥12.50 · ¥2.00 in deficit");
    }

    #[test]
    fn zai_raw_auth_credit_limit_and_balance_merge() {
        let z = backend_quota_plan("https://open.bigmodel.cn/api/anthropic", "raw-key").unwrap();
        assert_eq!(z.headers().get(AUTHORIZATION).unwrap(), "raw-key");
        assert_eq!(
            z.balance_uri().unwrap().to_string(),
            "https://www.bigmodel.cn/api/biz/account/query-customer-account-report"
        );
        let now = 1_700_000_000_000_i64;
        let q = z
            .parse_primary(
                json!({
                    "data": {
                        "limits": [
                            { "type": "CREDIT_LIMIT", "unit": 3, "number": 5, "currentValue": 300, "usage": 1000, "percentage": 1, "nextResetTime": now + 3_600_000 },
                            { "type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 45, "nextResetTime": now + 86_400_000 }
                        ]
                    }
                })
                .to_string()
                .as_bytes(),
                now,
            )
            .unwrap();
        assert_eq!(q.label, "Plan");
        assert!((q.utilization.unwrap() - 0.45).abs() < 1e-9);
        assert!((q.windows.unwrap().five_hour.unwrap().utilization - 0.3).abs() < 1e-9);

        let bal = z
            .parse_balance(
                json!({"success": true, "data": {"availableBalance": 25.5}})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let merged = merge_backend_balance(Some(q), Some(bal), now).unwrap();
        assert!(merged.text.ends_with(" · balance ¥25.50"));
    }

    #[test]
    fn kimi_legacy_counter_fallback_and_header_synthesis() {
        let k = backend_quota_plan("https://api.kimi.com/coding", "k").unwrap();
        let now = 1_700_000_000_000_i64;
        let reset = "2026-12-03T12:00:00.000Z";
        let reset_legacy = "2026-12-03T12:00:01.000Z";
        let q = k
            .parse_primary(
                json!({
                    "usages": {
                        "limit_5h": { "used_ratio": 0, "reset_time": reset },
                        "limit_7d": { "used_ratio": 0.25, "reset_time": reset }
                    },
                    "usage": { "limit": "100", "used": "25", "resetTime": reset },
                    "limits": [{
                        "window": { "duration": 5, "timeUnit": "TIME_UNIT_HOUR" },
                        "detail": { "limit": "100", "used": "40", "resetTime": reset_legacy }
                    }]
                })
                .to_string()
                .as_bytes(),
                now,
            )
            .unwrap();
        let w = q.windows.unwrap();
        assert!((w.five_hour.unwrap().utilization - 0.4).abs() < 1e-9);
        assert!((w.weekly.unwrap().utilization - 0.25).abs() < 1e-9);

        let headers = backend_quota_headers(&w, now);
        assert_eq!(headers.len(), 5);
        assert_eq!(
            headers[4],
            ("anthropic-ratelimit-unified-status", "allowed".to_owned())
        );
    }

    #[test]
    fn nanogpt_active_and_inactive_parsing() {
        let ng = backend_quota_plan("https://api.nano-gpt.com/api", "k").unwrap();
        let now = 1_700_000_000_000_i64;
        let inactive = ng
            .parse_primary(
                json!({"active": false, "state": "expired"})
                    .to_string()
                    .as_bytes(),
                now,
            )
            .unwrap();
        assert_eq!(inactive.text, "subscription expired");

        let active = ng
            .parse_primary(
                json!({
                    "active": true,
                    "state": "grace",
                    "dailyInputTokens": { "percentUsed": 0.6, "resetAt": now + 7_200_000, "degraded": true },
                    "routing": { "recommendedMode": "paygo", "paidSpendPolicyAllowsBalance": true }
                })
                .to_string()
                .as_bytes(),
                now,
            )
            .unwrap();
        assert!(active.text.contains("~day 60%"));
        assert!(active.text.contains("billing balance"));
        assert!(active.text.contains("grace period"));
        assert!((active.utilization.unwrap() - 0.6).abs() < 1e-9);
    }
}
