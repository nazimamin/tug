//! Custom `upstream` base URLs (`proxy.upstream`, `accounts.<name>.upstream`)
//! and prepaid API credit configuration (`accounts.<name>.credit`).

use std::fmt;

use http::Uri;
use tug_domain::{Text, UpstreamTag};

use crate::config::ConfigSecret;

/// Default refresh interval for Admin API credit reads (minutes).
pub const DEFAULT_CREDIT_REFRESH_MINUTES: u32 = 15;
/// Minimum allowed refresh interval for Admin API credit reads (minutes).
pub const MIN_CREDIT_REFRESH_MINUTES: u32 = 1;
/// Maximum allowed refresh interval for Admin API credit reads (minutes).
pub const MAX_CREDIT_REFRESH_MINUTES: u32 = 24 * 60;

/// Validated `http://` or `https://` upstream base URL with optional base path
/// prefix (such as `https://gateway.example/anthropic`), with no userinfo,
/// query string, or fragment, and with trailing slashes trimmed from the path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UpstreamUrl {
    canonical: String,
    origin: String,
    base_path: String,
    host: String,
    local: bool,
}

impl UpstreamUrl {
    /// Parses and validates an `http://` or `https://` upstream URL.
    ///
    /// # Errors
    ///
    /// Returns a human-readable validation message when `raw` is not an
    /// `http://` or `https://` URL with a host, contains userinfo (`@`),
    /// query (`?`), or fragment (`#`), or carries control characters.
    pub fn parse(raw: &str) -> Result<UpstreamUrl, &'static str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err("upstream URL must be an http:// or https:// URL");
        }
        if trimmed.contains('#') || trimmed.contains('?') {
            return Err("upstream URL must not include a query or fragment");
        }
        let uri: Uri = trimmed
            .parse()
            .map_err(|_| "upstream URL must be an http:// or https:// URL")?;
        let scheme = match uri.scheme_str() {
            Some("http") => "http",
            Some("https") => "https",
            _ => return Err("upstream URL must start with http:// or https://"),
        };
        let authority = uri.authority().ok_or("upstream URL must include a host")?;
        if authority.as_str().contains('@') {
            return Err("upstream URL must not include a user name or password");
        }
        let host_raw = authority.host();
        let host = host_raw
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err("upstream URL must include a host");
        }
        if authority.port_u16() == Some(0) {
            return Err("upstream URL port must be 1..=65535");
        }
        let origin = format!("{scheme}://{authority}");
        let raw_path = uri.path();
        let base_path = raw_path.trim_end_matches('/').to_owned();
        let canonical = if base_path.is_empty() {
            origin.clone()
        } else {
            format!("{origin}{base_path}")
        };
        let local = host == "localhost" || host == "::1" || host.starts_with("127.");
        Ok(UpstreamUrl {
            canonical,
            origin,
            base_path,
            host,
            local,
        })
    }

    /// Canonical base URL without trailing slash (e.g. `https://gateway.example/anthropic`).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Origin portion (`scheme://authority`) without any base path.
    #[must_use]
    pub fn origin_str(&self) -> &str {
        &self.origin
    }

    /// Parsed origin [`Uri`].
    #[must_use]
    pub fn origin_uri(&self) -> Uri {
        self.origin
            .parse::<Uri>()
            .unwrap_or_else(|_| Uri::from_static("http://127.0.0.1"))
    }

    /// Optional base path prefix without trailing slash (empty or starting with `/`).
    #[must_use]
    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    /// Lowercase hostname with IPv6 brackets stripped.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// True when the host resolves to loopback (`localhost`, `::1`, or `127.*`).
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.local
    }

    /// Projects this URL into `tug-domain`'s pure [`UpstreamTag`].
    #[must_use]
    pub fn tag(&self) -> Option<UpstreamTag> {
        Some(UpstreamTag::new(
            Text::new(&self.canonical)?,
            Text::new(&self.host)?,
            self.local,
        ))
    }
}

impl fmt::Display for UpstreamUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

/// Scope of Admin API cost-report spend tracking (`accounts.<name>.credit.workspace_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditWorkspace {
    /// Use the workspace ID observed on this account's direct API responses.
    Auto,
    /// Filter Admin cost reports to the organization's Default Workspace
    /// (`workspace_id: null`).
    Default,
    /// Filter Admin cost reports to one explicit workspace ID (e.g. `wrkspc_...`).
    Id(String),
}

impl CreditWorkspace {
    /// Parses `"auto"`, `"default"`, or a validated workspace ID (1..=128 ASCII
    /// `[A-Za-z0-9._-]`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<CreditWorkspace> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("auto") {
            return Some(CreditWorkspace::Auto);
        }
        if trimmed.eq_ignore_ascii_case("default") {
            return Some(CreditWorkspace::Default);
        }
        let valid = trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        valid.then(|| CreditWorkspace::Id(trimmed.to_owned()))
    }

    /// Canonical text representation for configuration display and diagnostics.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            CreditWorkspace::Auto => "auto",
            CreditWorkspace::Default => "default",
            CreditWorkspace::Id(id) => id,
        }
    }
}

/// Validated API credit and pay-as-you-go spend settings
/// (`[accounts.<name>.credit]`).
///
/// Applies only to direct Anthropic API-key accounts with no custom `upstream`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditConfig {
    /// Optional monthly credit allowance in US cents (`> 0`). When `None`,
    /// tracks cycle spend in pay-as-you-go mode without a fixed cap.
    pub(crate) amount_minor: Option<i64>,
    /// Currency code (`"USD"`).
    pub(crate) currency: String,
    /// Optional anchor date string (`YYYY-MM-DD`). When `None`, renews on day 1
    /// of each UTC calendar month.
    pub(crate) cycle_start: Option<String>,
    /// Anchor day of month (`1..=31`, default `1`).
    pub(crate) anchor_day: u8,
    /// Optional Anthropic Admin API key (redacted in `Debug`, never exposed).
    pub(crate) admin_key: Option<ConfigSecret>,
    /// Admin Cost Report refresh interval in minutes (`1..=1440`, default `15`).
    pub(crate) refresh_minutes: u32,
    /// Optional workspace scope for Admin Cost Report filtering (`auto`,
    /// `default`, or an explicit workspace ID). `None` sums the whole org.
    pub(crate) workspace_id: Option<CreditWorkspace>,
}

impl CreditConfig {
    /// Optional monthly credit allowance in US cents (`> 0`). `None` selects
    /// pay-as-you-go spend mode.
    #[must_use]
    pub fn amount_minor(&self) -> Option<i64> {
        self.amount_minor
    }

    /// ISO currency code (`"USD"`).
    #[must_use]
    pub fn currency(&self) -> &str {
        &self.currency
    }

    /// Optional anchor date text (`YYYY-MM-DD`), or `None` when defaulting to
    /// the 1st of each UTC month.
    #[must_use]
    pub fn cycle_start(&self) -> Option<&str> {
        self.cycle_start.as_deref()
    }

    /// Anchor day of month (`1..=31`, default `1`).
    #[must_use]
    pub fn anchor_day(&self) -> u8 {
        self.anchor_day
    }

    /// Optional Admin API key (redacted in `Debug`).
    #[must_use]
    pub fn admin_key(&self) -> Option<&ConfigSecret> {
        self.admin_key.as_ref()
    }

    /// Cost-report refresh interval in minutes (`1..=1440`, default `15`).
    #[must_use]
    pub fn refresh_minutes(&self) -> u32 {
        self.refresh_minutes
    }

    /// Cost-report refresh interval in milliseconds.
    #[must_use]
    pub fn refresh_ms(&self) -> i64 {
        i64::from(self.refresh_minutes) * 60_000
    }

    /// Optional workspace scope for Admin Cost Report filtering.
    #[must_use]
    pub fn workspace_id(&self) -> Option<&CreditWorkspace> {
        self.workspace_id.as_ref()
    }
}

/// Parses a `YYYY-MM-DD` date string and returns its valid calendar day of
/// month (`1..=31`), enforcing leap-year and month-length bounds.
pub(crate) fn parse_credit_cycle_day(raw: &str) -> Option<(String, u8)> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: i32 = trimmed[0..4].parse().ok()?;
    let month: u32 = trimmed[5..7].parse().ok()?;
    let day: u8 = trimmed[8..10].parse().ok()?;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    Some((trimmed.to_owned(), day))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_url_parses_origin_base_path_and_local_flag() {
        let u = UpstreamUrl::parse("https://gateway.example:8443/anthropic/").unwrap();
        assert_eq!(u.as_str(), "https://gateway.example:8443/anthropic");
        assert_eq!(u.origin_str(), "https://gateway.example:8443");
        assert_eq!(u.base_path(), "/anthropic");
        assert_eq!(u.host(), "gateway.example");
        assert!(!u.is_local());

        let loc = UpstreamUrl::parse("http://127.0.0.1:4000/").unwrap();
        assert_eq!(loc.as_str(), "http://127.0.0.1:4000");
        assert_eq!(loc.base_path(), "");
        assert!(loc.is_local());
    }

    #[test]
    fn upstream_url_rejects_userinfo_query_and_bad_schemes() {
        for bad in [
            "https://u:p@gateway.example",
            "https://gateway.example?x=1",
            "ftp://gateway.example",
        ] {
            assert!(UpstreamUrl::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn credit_cycle_date_validates_calendar_bounds() {
        assert_eq!(
            parse_credit_cycle_day("2026-11-02"),
            Some(("2026-11-02".to_owned(), 2))
        );
        assert_eq!(
            parse_credit_cycle_day("2028-02-29"),
            Some(("2028-02-29".to_owned(), 29))
        );
        assert_eq!(parse_credit_cycle_day("2026-02-29"), None);
        assert_eq!(parse_credit_cycle_day("2026-13-01"), None);
    }

    #[test]
    fn credit_workspace_parses_auto_default_and_explicit_ids() {
        assert_eq!(CreditWorkspace::parse("auto"), Some(CreditWorkspace::Auto));
        assert_eq!(CreditWorkspace::parse("AUTO"), Some(CreditWorkspace::Auto));
        assert_eq!(
            CreditWorkspace::parse("default"),
            Some(CreditWorkspace::Default)
        );
        assert_eq!(
            CreditWorkspace::parse("wrkspc_01AbCd"),
            Some(CreditWorkspace::Id("wrkspc_01AbCd".to_owned()))
        );
        assert_eq!(CreditWorkspace::parse(""), None);
        assert_eq!(CreditWorkspace::parse("bad/ws id"), None);
    }
}
