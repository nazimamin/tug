//! CLIProxyAPI-compatible usage URL classification and read-only provider quota
//! payload synthesis.
//!
//! All provider usage URLs (`https://api.anthropic.com/api/oauth/usage`,
//! `https://chatgpt.com/backend-api/wham/usage`, and Codex reset-credit paths)
//! and provider JSON payload shapes stay inside `tug-providers` so no other
//! crate inspects or constructs provider wire details.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use tug_domain::{Quota, Time, Window};

use crate::own_reply::iso_date;

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_CREDIT_URLS: [&str; 2] = [
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
];

const FIVE_HOUR_SECONDS: u64 = 5 * 3600;
const WEEK_SECONDS: u64 = 7 * 24 * 3600;

/// Classification of the `url` field submitted to `POST
/// /v0/management/api-call`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliProxyUrlTarget {
    /// `https://api.anthropic.com/api/oauth/usage`
    ClaudeUsage,
    /// `https://chatgpt.com/backend-api/wham/usage`
    CodexUsage,
    /// Known Codex reset-credit endpoints, refused with HTTP 501.
    CodexResetCredits,
    /// Valid `https://` URL outside the read-only allowlist (refused with 403).
    Disallowed,
    /// Not a valid absolute `https://` URL, or contains URL userinfo (400).
    Invalid,
}

/// Classifies `raw` for `POST /v0/management/api-call`: requires an absolute
/// `https://` URL without userinfo, drops query/fragment and trailing slashes,
/// and matches against the read-only provider usage allowlist.
#[must_use]
pub fn classify_cliproxy_url(raw: &str) -> CliProxyUrlTarget {
    let Some(comparable) = comparable_https_url(raw) else {
        return CliProxyUrlTarget::Invalid;
    };
    if CODEX_CREDIT_URLS.contains(&comparable.as_str()) {
        return CliProxyUrlTarget::CodexResetCredits;
    }
    if comparable == CLAUDE_USAGE_URL {
        return CliProxyUrlTarget::ClaudeUsage;
    }
    if comparable == CODEX_USAGE_URL {
        return CliProxyUrlTarget::CodexUsage;
    }
    CliProxyUrlTarget::Disallowed
}

/// Normalizes an absolute `https://` URL (rejecting userinfo, folding default
/// port 443, dropping query and fragment, and stripping trailing slashes).
fn comparable_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("https://").or_else(|| {
        if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
            Some(&trimmed[8..])
        } else {
            None
        }
    })?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty()
        || authority.contains('@')
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let (host, port) = split_host_port(authority)?;
    let host_lower = host.to_ascii_lowercase();
    let origin = match port {
        None | Some(443) => format!("https://{host_lower}"),
        Some(p) => format!("https://{host_lower}:{p}"),
    };
    let after_auth = &rest[authority_end..];
    let path_end = after_auth.find(['?', '#']).unwrap_or(after_auth.len());
    let path = &after_auth[..path_end];
    if path.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let stripped = path.trim_end_matches('/');
    Some(format!("{origin}{stripped}"))
}

fn split_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &authority[..=close + 1];
        let tail = &rest[close + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    Some((authority, None))
}

/// Converts a `[0, 1]` ratio to a 0 to 100 percentage rounded to 2 decimal
/// places.
fn percent(ratio: f64) -> f64 {
    (ratio * 10_000.0).round() / 100.0
}

fn claude_window(window: &Window) -> Value {
    match window.reading() {
        Some(seen) => json!({
            "utilization": percent(seen.value().value()),
            "resets_at": window.resets_at().map(iso_date),
        }),
        None => json!({
            "utilization": 0,
            "resets_at": Value::Null,
        }),
    }
}

/// Synthesizes an Anthropic `GET /api/oauth/usage` payload from observed
/// [`Quota`] state.
#[must_use]
pub fn claude_usage_payload(quota: &Quota) -> Value {
    let mut families: BTreeMap<String, (String, f64, Option<Time>)> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    if let Some(seen) = quota.fable().reading() {
        order.push("fable".to_owned());
        families.insert(
            "fable".to_owned(),
            (
                "Fable".to_owned(),
                seen.value().value(),
                quota.fable().resets_at(),
            ),
        );
    }
    if let Some(seen) = quota.sonnet().reading() {
        order.push("sonnet".to_owned());
        families.insert(
            "sonnet".to_owned(),
            (
                "Sonnet".to_owned(),
                seen.value().value(),
                quota.sonnet().resets_at(),
            ),
        );
    }
    for scoped in quota.scoped_weekly() {
        let Some(used) = scoped.used() else {
            continue;
        };
        let lower = scoped.family().as_str().to_ascii_lowercase();
        if families.contains_key(&lower) {
            continue;
        }
        let mut chars = lower.chars();
        let display = match chars.next() {
            Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
            None => continue,
        };
        order.push(lower.clone());
        families.insert(lower, (display, used.value(), scoped.resets_at()));
    }
    let limits: Vec<Value> = order
        .into_iter()
        .filter_map(|k| families.get(&k))
        .map(|(display, used, reset)| {
            json!({
                "kind": "weekly_scoped",
                "group": "weekly",
                "percent": percent(*used),
                "resets_at": reset.map(iso_date),
                "scope": { "model": { "display_name": display } },
            })
        })
        .collect();
    let five_hour = if quota.five_hour_stated() == Some(false) {
        Value::Null
    } else {
        claude_window(quota.five_hour())
    };
    let seven_day = if quota.weekly_stated() == Some(false) {
        Value::Null
    } else {
        claude_window(quota.weekly())
    };
    json!({
        "five_hour": five_hour,
        "seven_day": seven_day,
        "limits": limits,
    })
}

fn codex_window(window: &Window, seconds: u64) -> Value {
    match window.reading() {
        Some(seen) => json!({
            "used_percent": percent(seen.value().value()),
            "reset_at": window.resets_at().map(|t| t.as_millis().div_euclid(1_000)),
            "limit_window_seconds": seconds,
        }),
        None => json!({
            "used_percent": 0,
            "reset_at": Value::Null,
            "limit_window_seconds": seconds,
        }),
    }
}

/// Synthesizes a Codex `GET /backend-api/wham/usage` payload from observed
/// [`Quota`] state and optional plan type.
#[must_use]
pub fn codex_usage_payload(quota: &Quota, plan_type: Option<&str>) -> Value {
    let has_session = quota.five_hour_stated() == Some(true)
        || (quota.five_hour_stated().is_none() && quota.five_hour().reading().is_some());
    let mut windows = Vec::with_capacity(2);
    if has_session {
        windows.push(codex_window(quota.five_hour(), FIVE_HOUR_SECONDS));
    }
    windows.push(codex_window(quota.weekly(), WEEK_SECONDS));
    let primary = windows.first().cloned().unwrap_or(Value::Null);
    let secondary = windows.get(1).cloned().unwrap_or(Value::Null);
    let mut obj = serde_json::Map::new();
    if let Some(plan) = plan_type.filter(|s| !s.is_empty()) {
        obj.insert("plan_type".to_owned(), Value::String(plan.to_owned()));
    }
    obj.insert(
        "rate_limit".to_owned(),
        json!({
            "primary_window": primary,
            "secondary_window": secondary,
        }),
    );
    Value::Object(obj)
}

/// Formats `at` as an RFC 3339 UTC timestamp string (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
#[must_use]
pub fn format_iso_utc(at: Time) -> String {
    iso_date(at)
}

#[cfg(test)]
mod tests {
    use tug_domain::{Seen, Used};

    use super::*;

    fn win(ratio: f64, reset_ms: Option<i64>) -> Window {
        Window::new(
            Some(Seen::new(
                Used::new(ratio).unwrap(),
                Time::from_millis(1_799_999_000_000),
            )),
            reset_ms.map(Time::from_millis),
        )
    }

    #[test]
    fn url_classification_enforces_allowlist_and_refusals() {
        let cases = [
            (
                "https://api.anthropic.com/api/oauth/usage",
                CliProxyUrlTarget::ClaudeUsage,
            ),
            (
                "https://api.anthropic.com:443/api/oauth/usage/?beta=true",
                CliProxyUrlTarget::ClaudeUsage,
            ),
            (
                "https://chatgpt.com/backend-api/wham/usage",
                CliProxyUrlTarget::CodexUsage,
            ),
            (
                "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
                CliProxyUrlTarget::CodexResetCredits,
            ),
            (
                "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
                CliProxyUrlTarget::CodexResetCredits,
            ),
            (
                "https://api.anthropic.com/v1/messages",
                CliProxyUrlTarget::Disallowed,
            ),
            (
                "http://api.anthropic.com/api/oauth/usage",
                CliProxyUrlTarget::Invalid,
            ),
            (
                "https://user:pass@api.anthropic.com/api/oauth/usage",
                CliProxyUrlTarget::Invalid,
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(classify_cliproxy_url(url), expected, "{url}");
        }
    }

    #[test]
    fn claude_and_codex_payloads_have_expected_shapes() {
        let quota = Quota::default()
            .with_five_hour(win(0.255, Some(1_800_000_000_000)))
            .with_weekly(win(0.6, Some(1_800_500_000_000)))
            .with_fable(win(0.4, None))
            .with_five_hour_stated(Some(true))
            .with_weekly_stated(Some(true));

        let claude = claude_usage_payload(&quota);
        assert_eq!(
            (
                &claude["five_hour"]["utilization"],
                &claude["seven_day"]["utilization"],
                &claude["limits"][0]["scope"]["model"]["display_name"],
                &claude["limits"][0]["percent"],
            ),
            (&json!(25.5), &json!(60.0), &json!("Fable"), &json!(40.0))
        );

        let codex = codex_usage_payload(&quota, Some("plus"));
        assert_eq!(
            (
                &codex["plan_type"],
                &codex["rate_limit"]["primary_window"]["used_percent"],
                &codex["rate_limit"]["primary_window"]["reset_at"],
                &codex["rate_limit"]["secondary_window"]["limit_window_seconds"],
            ),
            (
                &json!("plus"),
                &json!(25.5),
                &json!(1_800_000_000),
                &json!(604_800),
            )
        );

        let team = Quota::default()
            .with_weekly(win(0.1, None))
            .with_five_hour_stated(Some(false));
        let team_codex = codex_usage_payload(&team, None);
        assert_eq!(
            (
                team_codex.get("plan_type"),
                &team_codex["rate_limit"]["primary_window"]["limit_window_seconds"],
                &team_codex["rate_limit"]["secondary_window"],
            ),
            (None, &json!(604_800), &Value::Null)
        );
    }
}
