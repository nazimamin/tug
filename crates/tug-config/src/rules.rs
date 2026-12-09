//! Configuration types for `[profiles.<name>]` and `[[rules]]`.
//!
//! Config rules name accounts by [`AccountName`] because account IDs live in
//! `state.db`. When the core loads config rules into `Pool`, it resolves names
//! to IDs and warns on unknown names.

use std::time::Duration;

use tug_domain::{
    AccountName, Bucket, ModelChoice, ModelPattern, OnUnavailable, ProfileName, Provider,
    ReserveOthers, RuleName,
};

/// Default retention for `decisions` rows in `state.db`.
pub const DEFAULT_DECISION_RETENTION_DAYS: u32 = 14;
/// Default retention for `usage_ledger` rows in `state.db`.
pub const DEFAULT_USAGE_RETENTION_DAYS: u32 = 90;
/// Maximum allowed retention/idle days in config (10 years).
pub(crate) const MAX_DAYS: u32 = 3650;
/// Maximum allowed `reservation_idle_seconds` in config (`i32::MAX`).
pub(crate) const MAX_IDLE_SECONDS: u32 = i32::MAX as u32;

/// Words for `when.provider`.
pub(crate) const PROVIDER_WORDS: [(&str, Provider); 2] = [
    ("anthropic", Provider::Anthropic),
    ("codex", Provider::Codex),
];

/// Words for `reserve.others`.
pub(crate) const RESERVE_OTHERS_WORDS: [(&str, ReserveOthers); 2] = [
    ("never", ReserveOthers::Never),
    ("overflow", ReserveOthers::Overflow),
];

/// Words for `on_unavailable`.
pub(crate) const ON_UNAVAILABLE_WORDS: [(&str, OnUnavailable); 3] = [
    ("fail", OnUnavailable::Fail),
    ("pool", OnUnavailable::Pool),
    ("wait", OnUnavailable::Wait),
];

/// Words for `profiles.*.until`.
pub(crate) const UNTIL_WORDS: [(&str, ProfileUntil); 2] = [
    ("exit", ProfileUntil::Exit),
    ("cleared", ProfileUntil::Cleared),
];

/// Words for `rules[].bucket`.
pub(crate) const BUCKET_WORDS: [(&str, Bucket); 3] = [
    ("unified7d_fable", Bucket::Fable),
    ("unified7d_sonnet", Bucket::Sonnet),
    ("unified7d", Bucket::Weekly),
];

/// Words for optional `rules[].color`.
pub(crate) const COLOR_WORDS: [(&str, RouteColor); 6] = [
    ("red", RouteColor::Red),
    ("green", RouteColor::Green),
    ("yellow", RouteColor::Yellow),
    ("blue", RouteColor::Blue),
    ("magenta", RouteColor::Magenta),
    ("cyan", RouteColor::Cyan),
];

/// Optional display color on a standing rule in the terminal dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteColor {
    /// Red.
    Red,
    /// Green.
    Green,
    /// Yellow.
    Yellow,
    /// Blue.
    Blue,
    /// Magenta.
    Magenta,
    /// Cyan.
    Cyan,
}

impl RouteColor {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RouteColor::Red => "red",
            RouteColor::Green => "green",
            RouteColor::Yellow => "yellow",
            RouteColor::Blue => "blue",
            RouteColor::Magenta => "magenta",
            RouteColor::Cyan => "cyan",
        }
    }

    /// Converts into `tug-domain`'s [`tug_domain::RuleColor`].
    #[must_use]
    pub fn to_domain(self) -> tug_domain::RuleColor {
        match self {
            RouteColor::Red => tug_domain::RuleColor::Red,
            RouteColor::Green => tug_domain::RuleColor::Green,
            RouteColor::Yellow => tug_domain::RuleColor::Yellow,
            RouteColor::Blue => tug_domain::RuleColor::Blue,
            RouteColor::Magenta => tug_domain::RuleColor::Magenta,
            RouteColor::Cyan => tug_domain::RuleColor::Cyan,
        }
    }
}

impl From<RouteColor> for tug_domain::RuleColor {
    fn from(color: RouteColor) -> tug_domain::RuleColor {
        color.to_domain()
    }
}

impl From<tug_domain::RuleColor> for RouteColor {
    fn from(color: tug_domain::RuleColor) -> RouteColor {
        match color {
            tug_domain::RuleColor::Red => RouteColor::Red,
            tug_domain::RuleColor::Green => RouteColor::Green,
            tug_domain::RuleColor::Yellow => RouteColor::Yellow,
            tug_domain::RuleColor::Blue => RouteColor::Blue,
            tug_domain::RuleColor::Magenta => RouteColor::Magenta,
            tug_domain::RuleColor::Cyan => RouteColor::Cyan,
        }
    }
}

/// When a launch created from a profile ends (`profiles.<name>.until`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProfileUntil {
    /// Ends when the launched client exits (default for profiles and launches).
    #[default]
    Exit,
    /// Stays until explicitly cleared.
    Cleared,
}

impl ProfileUntil {
    /// The word written in `config.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ProfileUntil::Exit => "exit",
            ProfileUntil::Cleared => "cleared",
        }
    }
}

/// Request filter (`when = { provider = "...", models = [...] }`) in a profile
/// or standing rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WhenConfig {
    /// Optional provider filter.
    pub provider: Option<Provider>,
    /// Model glob patterns. Empty matches every model.
    pub models: Vec<ModelPattern>,
}

/// `accounts = { prefer = [...] }` or `accounts = { only = [...] }` naming
/// accounts by config name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChoiceConfig {
    /// Soft pin: prefer these accounts in order, then continue to lower scopes.
    Prefer(Vec<AccountName>),
    /// Hard pin or standing route: allow only these accounts.
    Only(Vec<AccountName>),
}

impl AccountChoiceConfig {
    /// Account names listed by this choice.
    #[must_use]
    pub fn accounts(&self) -> &[AccountName] {
        match self {
            AccountChoiceConfig::Prefer(list) | AccountChoiceConfig::Only(list) => list,
        }
    }

    /// Whether this choice is `Only`.
    #[must_use]
    pub fn is_only(&self) -> bool {
        matches!(self, AccountChoiceConfig::Only(_))
    }
}

/// Shared account reservation (`reserve = { ... }`) inside `[profiles.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationConfig {
    /// Account name reserved by this profile.
    pub account: AccountName,
    /// Optional model patterns narrowing `when.models` (empty inherits `when.models`).
    pub models: Vec<ModelPattern>,
    /// Exclusive (`Never`) or `Overflow`.
    pub others: ReserveOthers,
    /// Whether the reservation stays in force with zero active launches until cleared.
    pub permanent: bool,
}

/// One `[profiles.<name>]` table in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileConfig {
    /// Profile name (table key).
    pub name: ProfileName,
    /// Optional request filter.
    pub when: WhenConfig,
    /// Optional account choice.
    pub accounts: Option<AccountChoiceConfig>,
    /// Optional model hold (`only`) or blocklist (`never`).
    pub model: Option<ModelChoice>,
    /// Optional shared profile reservation.
    pub reserve: Option<ReservationConfig>,
    /// Optional unavailable policy.
    pub on_unavailable: Option<OnUnavailable>,
    /// Optional time limit (`for = "2h"`).
    pub duration: Option<Duration>,
    /// Optional explicit ending (`exit` or `cleared`).
    pub until: Option<ProfileUntil>,
}

impl ProfileConfig {
    /// Effective model patterns covered by this profile's reservation
    /// (`reserve.models` when non-empty, else `when.models`).
    #[must_use]
    pub fn reservation_models(&self) -> &[ModelPattern] {
        match &self.reserve {
            Some(r) if !r.models.is_empty() => &r.models,
            Some(_) | None => &self.when.models,
        }
    }
}

/// One `[[rules]]` standing rule entry in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingRuleConfig {
    /// Rule name (defaults to `route-<n>` when omitted in TOML).
    pub name: RuleName,
    /// Optional request filter.
    pub when: WhenConfig,
    /// Optional account choice.
    pub accounts: Option<AccountChoiceConfig>,
    /// Optional model hold (`only`, requiring `when.provider`) or blocklist (`never`).
    pub model: Option<ModelChoice>,
    /// Optional weekly quota bucket override (`unified7d_fable`, `unified7d_sonnet`, `unified7d`).
    pub bucket: Option<Bucket>,
    /// Optional unavailable policy.
    pub on_unavailable: Option<OnUnavailable>,
    /// Optional color name (preserved for TUI).
    pub color: Option<RouteColor>,
}

/// Parses a human duration such as `"30s"`, `"15m"`, `"2h"`, `"1h30m"`, `"7d"`
/// into a positive [`Duration`], capped at 365 days. Rejects zero, negative,
/// empty, duplicate-unit, or malformed strings.
#[must_use]
pub fn parse_duration(raw: &str) -> Option<Duration> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_secs: u64 = 0;
    let mut seen_units: u8 = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i >= bytes.len() {
            return None;
        }
        let amount: u64 = s[start..i].parse().ok()?;
        let (mult, bit) = match bytes[i] {
            b'd' | b'D' => (86_400_u64, 1_u8),
            b'h' | b'H' => (3_600_u64, 2_u8),
            b'm' | b'M' => (60_u64, 4_u8),
            b's' | b'S' => (1_u64, 8_u8),
            _ => return None,
        };
        if seen_units & bit != 0 {
            return None;
        }
        seen_units |= bit;
        let part = amount.checked_mul(mult)?;
        total_secs = total_secs.checked_add(part)?;
        i += 1;
    }
    let max_secs = 365_u64 * 86_400;
    if total_secs == 0 || total_secs > max_secs {
        return None;
    }
    Some(Duration::from_secs(total_secs))
}

/// Formats a [`Duration`] in the compact form [`parse_duration`] accepts
/// (for example `"2h"`, `"1h30m"`, `"45s"`).
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    let mut secs = duration.as_secs();
    if secs == 0 {
        return "0s".to_owned();
    }
    let mut out = String::new();
    for (unit_secs, suffix) in [(86_400, 'd'), (3_600, 'h'), (60, 'm'), (1, 's')] {
        let count = secs / unit_secs;
        if count > 0 {
            out.push_str(&count.to_string());
            out.push(suffix);
            secs %= unit_secs;
        }
    }
    out
}

/// Static overlap check between two profile reservations in `config.toml`
/// (before runtime `known_models` are loaded): returns true if either covers
/// the whole account or any pattern overlaps statically (equal ignoring case,
/// or either pattern matches all).
pub(crate) fn static_reservation_overlap(a: &[ModelPattern], b: &[ModelPattern]) -> bool {
    let whole =
        |list: &[ModelPattern]| list.is_empty() || list.iter().any(ModelPattern::matches_all);
    if whole(a) || whole(b) {
        return true;
    }
    a.iter().any(|pa| {
        let witness_a: String = pa.as_str().chars().filter(|&c| c != '*').collect();
        b.iter().any(|pb| {
            let witness_b: String = pb.as_str().chars().filter(|&c| c != '*').collect();
            pa.as_str().eq_ignore_ascii_case(pb.as_str())
                || pb.matches(&witness_a)
                || pa.matches(&witness_b)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parses_and_round_trips() {
        assert_eq!(parse_duration("45s"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("30m"), Some(Duration::from_secs(1800)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("7d"), Some(Duration::from_secs(7 * 86_400)));
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(7200)), "2h");

        for bad in ["", "0s", "2h1h", "5x", "abc", "400d", "-1h", "10"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }
}
