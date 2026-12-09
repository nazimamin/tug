//! Shared number, time, bar, and enum formatting helpers for CLI output.

use std::fmt::{self, Display};
use std::time::{SystemTime, UNIX_EPOCH};

use tug_protocol::{
    AccountCredit, AccountRef, BoundBy, CannotServe, CreditSource, Family, FleetForecast, Plan,
    Provider, ResetCredits, Spend, Text, Timestamp,
};

use crate::out::{Line, Shown, Style};

/// Milliseconds in a day.
pub(crate) const DAY: i64 = 86_400_000;
/// The cells of a bar.
const BAR_WIDTH: usize = 18;
/// How long before the certificate chain is renewed `tug status` and `tug env`
/// start to say so.
const RENEWAL_NOTICE: i64 = 14 * DAY;

/// `time` in milliseconds since 1970, negative before it, as a reply's
/// [`Timestamp`] holds it.
pub(crate) fn millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        Err(before) => {
            i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |millis| -millis)
        }
    }
}

/// Formats a quota share as a percentage with up to one decimal place (`52%`
/// or `88.5%`), or `-` when unknown.
///
/// Rounds to tenths via `round(value * 1000) / 10` so thresholds configured to
/// a tenth of a percent display exactly as stored.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Percent(pub(crate) Option<f64>);

impl Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(value) = self.0 else {
            return f.write_str("-");
        };
        let tenths = (value * 1000.0).round() as i64;
        let sign = if tenths < 0 { "-" } else { "" };
        let tenths = tenths.unsigned_abs();
        match (tenths / 10, tenths % 10) {
            (whole, 0) => write!(f, "{sign}{whole}%"),
            (whole, tenth) => write!(f, "{sign}{whole}.{tenth}%"),
        }
    }
}

impl Shown for Percent {}

/// A span of time short form: at least `1s`, seconds under a minute, minutes
/// rounded up under an hour, `<h>h<m>m` under a day and `<d>d<h>h` from one,
/// with a zero part left out. A negative span is `-`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span(pub(crate) i64);

impl Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            return f.write_str("-");
        }
        let seconds = ((self.0 + 500) / 1000).max(1);
        if seconds < 60 {
            return write!(f, "{seconds}s");
        }
        let minutes = (seconds + 59) / 60;
        if minutes < 60 {
            return write!(f, "{minutes}m");
        }
        let (hours, minutes) = (minutes / 60, minutes % 60);
        if hours < 24 {
            return match minutes {
                0 => write!(f, "{hours}h"),
                _ => write!(f, "{hours}h{minutes}m"),
            };
        }
        match (hours / 24, hours % 24) {
            (days, 0) => write!(f, "{days}d"),
            (days, hours) => write!(f, "{days}d{hours}h"),
        }
    }
}

impl Shown for Span {}

/// How long ago `delta` milliseconds was, `4m ago`, or `in 4m` for a moment
/// still ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ago(pub(crate) i64);

impl Display for Ago {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            write!(f, "in {}", Span(self.0.saturating_neg()))
        } else {
            write!(f, "{} ago", Span(self.0))
        }
    }
}

impl Shown for Ago {}

/// A count of tokens, with `k` and `m` and one decimal from a thousand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Count(pub(crate) u64);

impl Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            count @ 1_000_000.. => write!(f, "{}m", Tenths(count, 1_000_000)),
            count @ 1_000.. => write!(f, "{}k", Tenths(count, 1_000)),
            count => write!(f, "{count}"),
        }
    }
}

impl Shown for Count {}

/// Estimated API-equivalent USD cost from microdollars (`1e-6` USD), formatted
/// as `$0.00`, `$1.23`, or `$0.0012` for small non-zero amounts under a cent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usd(pub(crate) u64);

impl Usd {
    /// Converts a non-negative USD dollar amount to microdollars for formatting.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn from_usd(dollars: f64) -> Usd {
        if !dollars.is_finite() || dollars <= 0.0 {
            return Usd(0);
        }
        Usd((dollars * 1_000_000.0).round() as u64)
    }
}

impl Display for Usd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return f.write_str("$0.00");
        }
        if self.0 < 9_950 {
            // Sub-cent: show 4 decimal places (`$0.0001` .. `$0.0099`),
            // avoiding `$0.0000` for tiny non-zero totals (`1..=49` microdollars).
            let ten_thousandths = (u128::from(self.0) + 50) / 100;
            if ten_thousandths == 0 {
                return f.write_str("<$0.0001");
            }
            return write!(f, "$0.{ten_thousandths:04}");
        }
        let cents = (u128::from(self.0) + 5_000) / 10_000;
        write!(f, "${}.{:02}", cents / 100, cents % 100)
    }
}

impl Shown for Usd {}

/// `count / unit` formatted to one decimal with half-up rounding (`1250` renders
/// as `1.3k` instead of banker's rounding `1.2k`). The quotient is an exact half
/// only when it is an odd number of quarters, since `unit` divides a power of
/// ten.
struct Tenths(u64, u64);

impl Display for Tenths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Tenths(count, unit) = *self;
        let quarter = unit / 4;
        if count % quarter == 0 && (count / quarter) % 2 == 1 {
            // In 128 bits: ten times a count can be past what 64 hold.
            let tenths = (u128::from(count) * 10).div_ceil(u128::from(unit));
            write!(f, "{}.{}", tenths / 10, tenths % 10)
        } else {
            // Elsewhere the nearer tenth of the double is the same in both.
            let quotient = count as f64 / unit as f64;
            write!(f, "{quotient:.1}")
        }
    }
}

/// The day of `0`, `2027-02-01`, in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Day(pub(crate) Timestamp);

impl Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let written = self.0.to_string();
        f.write_str(written.get(..10).unwrap_or(&written))
    }
}

impl Shown for Day {}

/// Appends an 18-cell utilization bar to `line`.
///
/// Filled cells (`█`) count `round(ratio.clamp(0, 1) * 18)` along a green,
/// amber, and red RGB gradient, with `░` for the remaining cells. Unknown
/// ratios render as 18 `?` cells.
pub(crate) fn bar(line: Line, ratio: Option<f64>) -> Line {
    let line = line.word("[");
    let Some(ratio) = ratio else {
        return line
            .styled(Style::Gray, Line::of("??????????????????"))
            .word("]");
    };
    let full = (ratio.clamp(0.0, 1.0) * 18.0).round() as usize;
    let mut line = line;
    for index in 0..BAR_WIDTH {
        line = if index < full {
            let (red, green, blue) = gradient(index);
            line.styled(Style::Rgb(red, green, blue), Line::of("█"))
        } else {
            line.styled(Style::Gray, Line::of("░"))
        };
    }
    line.word("]")
}

/// The color of cell `index`.
fn gradient(index: usize) -> (u8, u8, u8) {
    const GREEN: [f64; 3] = [35.0, 209.0, 96.0];
    const AMBER: [f64; 3] = [245.0, 185.0, 40.0];
    const RED: [f64; 3] = [239.0, 68.0, 68.0];
    let at = index as f64 / (BAR_WIDTH - 1) as f64;
    let (from, to, part) = if at < 0.5 {
        (GREEN, AMBER, at * 2.0)
    } else {
        (AMBER, RED, (at - 0.5) * 2.0)
    };
    // A blend of two values from 0 to 255 stays in that range.
    let mix = |channel: usize| (from[channel] + (to[channel] - from[channel]) * part).round() as u8;
    (mix(0), mix(1), mix(2))
}

/// Whether `renews_from` is two weeks off or less at `now`, from when the
/// server's next start makes a new certificate chain.
pub(crate) fn renews_soon(renews_from: Timestamp, now: i64) -> bool {
    renews_from.unix_millis().saturating_sub(RENEWAL_NOTICE) <= now
}

/// A plan in the words of `tug accounts`, or `None` when the profile stated
/// nothing of it. The names of Max and Pro are the provider's, from the
/// providers crate.
pub(crate) fn plan_word(plan: &Plan) -> Option<&'static str> {
    subscription(plan).or_else(|| {
        let has_claude = plan.organization_type.is_some()
            || plan.rate_limit_tier.is_some()
            || plan.seat_tier.is_some()
            || plan.max.is_some()
            || plan.pro.is_some();
        has_claude.then_some("Claude subscription")
    })
}

/// Provider-aware plan label: exact Claude subscription words for Anthropic,
/// or `Codex <plan_type>` for Codex accounts.
pub(crate) fn plan_line(provider: Provider, plan: &Plan) -> Option<Line> {
    if provider == Provider::Codex {
        return plan
            .codex_plan_type
            .as_ref()
            .map(|tier| Line::of("Codex ").text(tier));
    }
    plan_word(plan).map(Line::of)
}

/// `Claude Max` or `Claude Pro`, when the plan is one of the two.
pub(crate) fn subscription(plan: &Plan) -> Option<&'static str> {
    let organization = plan.organization_type.as_ref().map(Text::as_str);
    tug_providers::subscription_name(organization, plan.max, plan.pro)
}

/// A family as a person names it.
pub(crate) fn family_word(family: Family) -> &'static str {
    match family {
        Family::Fable => "Fable",
        Family::Sonnet => "Sonnet",
        Family::Opus => "Opus",
        Family::Haiku => "Haiku",
        Family::Other => "Other",
        Family::Unknown | _ => "another family",
    }
}

/// Short plain-English reason an account cannot currently serve.
///
/// Used after an account name and colon on the `Active` line of `tug status`
/// and in passed-over lists in `tug sessions`. The `Blocked` row in
/// `tug status` uses longer diagnostic descriptions.
pub(crate) fn cannot_words(reason: CannotServe) -> &'static str {
    match reason {
        CannotServe::Disabled => "disabled",
        CannotServe::SpendCapped => "at its monthly spend cap",
        CannotServe::Capped => "at its hard usage cap",
        CannotServe::Entitlement => "refused for its organization for now",
        CannotServe::CreditsRequired => "held for usage credits",
        CannotServe::Routing => "cannot reach its routing proxy (cooldown)",
        CannotServe::Credential => "API key rejected (401 cooldown)",
        CannotServe::Billing => "in a billing cooldown",
        CannotServe::Resting => "rate-limited",
        CannotServe::Error => "in error",
        CannotServe::Quota => "at its switch threshold",
        CannotServe::UpstreamRejected => "reported as rejected by the provider",
        CannotServe::AdvisorCapped => "its advisor model's weekly bucket is at its hard usage cap",
        CannotServe::AdvisorQuota => "its advisor model's weekly bucket is spent",
        CannotServe::Route => "excluded by a standing route for this model",
        CannotServe::AdvisorRoute => "excluded by a standing route for the advisor model",
        CannotServe::Reserved => "reserved for another holder",
        CannotServe::Cordoned => "cordoned",
        CannotServe::ModelUnsupported => "model not supported by its plan",
        CannotServe::Unknown | _ => "a reason this tug does not know",
    }
}

/// An account a reply names, by its name, or as one the pool no longer has
/// when the reply gives none.
pub(crate) fn account_name(account: &AccountRef) -> Line {
    match &account.name {
        Some(name) => Line::new().text(name),
        None => Line::of("an account since removed"),
    }
}

/// A provider as the API writes it.
pub(crate) fn provider_word(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "another provider",
    }
}

/// `count` and the noun for it, `1 request` or `14 requests`.
pub(crate) fn counted(count: u64, one: &'static str, many: &'static str) -> Line {
    Line::new()
        .shown(count)
        .word(" ")
        .word(if count == 1 { one } else { many })
}

/// Formats a probed [`Spend`] readout as `"$2.50 / $50.00"` or `"enabled"`.
pub(crate) fn spend_summary(spend: &Spend) -> String {
    let exp = spend
        .exponent
        .filter(|&e| (0..=6).contains(&e))
        .and_then(|e| u32::try_from(e).ok());
    let currency = spend.currency.as_ref().map(Text::as_str);
    let fmt = |minor: i64| -> Option<String> {
        let exp = exp?;
        let negative = minor < 0;
        let abs = minor.unsigned_abs();
        let scale = 10_u64.pow(exp);
        let whole = abs / scale;
        let frac = abs % scale;
        let digits = if exp == 0 {
            format!("{whole}")
        } else {
            let width = exp as usize;
            format!("{whole}.{frac:0width$}")
        };
        let sign = if negative { "-" } else { "" };
        Some(match currency {
            Some("USD") => format!("{sign}${digits}"),
            Some(code) => format!("{sign}{digits} {code}"),
            None => format!("{sign}{digits}"),
        })
    };
    let used = spend.used_minor.and_then(fmt);
    let limit = spend.limit_minor.and_then(fmt);
    let amount = match (used, limit) {
        (Some(u), Some(l)) => format!("{u} / {l}"),
        (Some(u), None) => u,
        (None, Some(l)) => format!("limit {l}"),
        (None, None) => {
            if spend.enabled {
                "enabled".to_owned()
            } else {
                "disabled".to_owned()
            }
        }
    };
    if spend.enabled {
        amount
    } else if spend.user_disabled {
        format!("{amount} (disabled)")
    } else {
        format!("{amount} (off)")
    }
}

/// Formats banked [`ResetCredits`] counts as `"2 banked (2 ready)"`.
pub(crate) fn reset_credits_summary(credits: ResetCredits, now_ms: i64) -> String {
    let mut parts = vec![format!("{} banked", credits.available)];
    if let Some(app) = credits.applicable
        && app != credits.available
    {
        parts.push(format!("{app} ready"));
    }
    if credits.fable > 0 {
        parts.push(format!("{} fable-only", credits.fable));
    }
    if let Some(exp) = credits.expires_at
        && exp.unix_millis() > now_ms
    {
        parts.push(format!("expires in {}", Span(exp.unix_millis() - now_ms)));
    }
    parts.join(", ")
}

/// Formats a [`FleetForecast`] into a concise single-line summary.
pub(crate) fn fleet_forecast_summary(ff: &FleetForecast, now_ms: i64) -> String {
    let out_in = Span((ff.all_out_at.unix_millis() - now_ms).max(0));
    let bound = match ff.bound_by {
        BoundBy::Weekly => "7d",
        BoundBy::FiveHour => "5h",
        BoundBy::Unknown | _ => "quota",
    };
    let mut text = format!(
        "all out in {out_in} (bound by {bound}, {:.0}%/day)",
        ff.rate_per_day * 100.0
    );
    if let Some(back) = ff.first_back_at
        && back.unix_millis() > now_ms
    {
        let back_in = Span(back.unix_millis() - now_ms);
        text.push_str(&format!("; first back in {back_in}"));
    }
    text
}

/// Formats `minor` units of `currency` at `exponent` decimal places with comma
/// thousands separators.
pub(crate) fn format_minor_currency(minor: i64, currency: &str, exponent: u8) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let exp = usize::from(exponent.min(6));
    let scale = 10_u64.pow(exp as u32);
    let whole = abs / scale;
    let frac = abs % scale;
    let whole_str = format_with_commas(whole);
    let number = if exp == 0 {
        whole_str
    } else {
        format!("{whole_str}.{frac:0exp$}")
    };
    if currency == "USD" {
        format!("{sign}${number}")
    } else if currency.is_empty() {
        format!("{sign}{number}")
    } else {
        format!("{sign}{number} {currency}")
    }
}

fn format_with_commas(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn credit_ago(ts: Timestamp, now_ms: i64) -> String {
    let elapsed_min = ((now_ms - ts.unix_millis()) as f64 / 60_000.0)
        .round()
        .max(0.0) as i64;
    if elapsed_min < 1 {
        return "just now".to_owned();
    }
    if elapsed_min < 60 {
        return format!("{elapsed_min}m ago");
    }
    let hours = ((elapsed_min as f64) / 60.0).round() as i64;
    if hours < 48 {
        format!("{hours}h ago")
    } else {
        let days = ((hours as f64) / 24.0).round() as i64;
        format!("{days}d ago")
    }
}

/// One-line prepaid-credit or pay-as-you-go spend summary for `tug status` and
/// `tug quota`, porting `creditText`.
pub(crate) fn credit_text(credit: &AccountCredit, now_ms: i64) -> String {
    let currency = credit.currency.as_str();
    let exp = credit.exponent;
    let money = |minor: i64| format_minor_currency(minor, currency, exp);
    let mut parts = Vec::new();
    parts.push(credit_balance_part(credit, &money));
    let end_ms = credit.cycle_end.unix_millis();
    let hours = ((end_ms - now_ms) / 3_600_000).max(0);
    let in_part = if hours >= 48 {
        format!("{}d", hours / 24)
    } else {
        format!("{hours}h")
    };
    parts.push(format!("renews in {in_part} ({})", Day(credit.cycle_end)));
    if let Some(source_part) = credit_source_part(credit, now_ms) {
        parts.push(source_part);
    }
    if let Some(inc) = &credit.incomplete {
        let names = inc
            .models
            .iter()
            .map(|m| m.model.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if names.is_empty() {
            String::new()
        } else {
            format!(" ({names})")
        };
        let noun = if inc.replies == 1 { "reply" } else { "replies" };
        parts.push(format!(
            "incomplete: {} unpriced {noun}{suffix}",
            inc.replies
        ));
    }
    if let Some(err) = &credit.error {
        let ago = credit_ago(err.at, now_ms);
        parts.push(format!("cost report failed: {} ({ago})", err.message));
    }
    parts.join(" · ")
}

/// Compact credit or pay-as-you-go spend badge for `tug statusline`.
pub(crate) fn credit_compact(credit: &AccountCredit) -> String {
    let cur = credit.currency.as_str();
    let exp = credit.exponent;
    let est = if credit.source == CreditSource::Local {
        "~"
    } else {
        ""
    };
    if credit.amount_minor.is_none() {
        return match credit.spent_minor {
            Some(spent) => format!("{est}{} spent", format_minor_currency(spent, cur, exp)),
            None => "cr ?".to_owned(),
        };
    }
    let Some(remaining) = credit.remaining_minor else {
        return "cr ?".to_owned();
    };
    if let Some(exceeded) = credit.exceeded_minor.filter(|&e| e > 0) {
        format!("{est}{} over", format_minor_currency(exceeded, cur, exp))
    } else {
        format!("{est}{} left", format_minor_currency(remaining, cur, exp))
    }
}

fn credit_balance_part(credit: &AccountCredit, money: &impl Fn(i64) -> String) -> String {
    let Some(amount_minor) = credit.amount_minor else {
        return match credit.spent_minor {
            Some(spent) => format!("{} spent this cycle", money(spent)),
            None => "spend not read yet".to_owned(),
        };
    };
    let amount = money(amount_minor);
    let Some(remaining) = credit.remaining_minor else {
        return format!("{amount} credit, spend not read yet");
    };
    let prefix = if credit.upper_bound { "at most " } else { "" };
    let tail = if let Some(exceeded) = credit.exceeded_minor.filter(|&e| e > 0) {
        format!(", exceeded by {}", money(exceeded))
    } else {
        format!(" ({} spent)", money(credit.spent_minor.unwrap_or(0)))
    };
    format!("{prefix}{} of {amount} left{tail}", money(remaining))
}

fn credit_source_part(credit: &AccountCredit, now_ms: i64) -> Option<String> {
    match credit.source {
        CreditSource::Admin => {
            let scope = match credit.workspace_id.as_ref().map(Text::as_str) {
                Some("default") => " (default workspace)".to_owned(),
                Some("auto") => " (awaiting workspace ID)".to_owned(),
                Some(ws) => format!(" (workspace {ws})"),
                None => String::new(),
            };
            let read = credit
                .as_of
                .map(|at| format!(", read {}", credit_ago(at, now_ms)))
                .unwrap_or_default();
            Some(format!("Admin API cost report{scope}{read}"))
        }
        CreditSource::Local => {
            let since = credit
                .tracked_since
                .map(|at| format!(", since {}", Day(at)))
                .unwrap_or_default();
            Some(format!("estimate: replies through this proxy only{since}"))
        }
        CreditSource::Unknown | _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_percent_a_duration_and_a_count_format_as_expected() {
        // Percentages, compact durations, and scaled token counts (for example
        // "95% reset 1m" and "1.5k tok").
        let percents = [
            (Some(0.95), "95%"),
            (Some(0.52), "52%"),
            (Some(0.885), "88.5%"),
            (Some(0.985), "98.5%"),
            (Some(1.0), "100%"),
            (Some(1.2), "120%"),
            (Some(0.0), "0%"),
            (Some(0.0004), "0%"),
            (Some(0.001), "0.1%"),
            (Some(-0.005), "-0.5%"),
            (None, "-"),
        ];
        for (value, written) in percents {
            assert_eq!(Percent(value).to_string(), written, "{value:?}");
        }
        let spans = [
            (0, "1s"),
            (499, "1s"),
            (1_500, "2s"),
            (59_400, "59s"),
            (59_500, "1m"),
            (60_000, "1m"),
            (61_000, "2m"),
            (3_599_000, "1h"),
            (3_600_000, "1h"),
            (7_980_000, "2h13m"),
            (11_520_000, "3h12m"),
            (86_400_000, "1d"),
            (273_600_000, "3d4h"),
            (-1, "-"),
        ];
        for (millis, written) in spans {
            assert_eq!(Span(millis).to_string(), written, "{millis}");
        }
        assert_eq!(Ago(240_000).to_string(), "4m ago");
        assert_eq!(Ago(-240_000).to_string(), "in 4m");
        let counts = [
            (0, "0"),
            (96, "96"),
            (999, "999"),
            (1_000, "1.0k"),
            (1_500, "1.5k"),
            (12_000, "12.0k"),
            (41_200, "41.2k"),
            (310_400, "310.4k"),
            // Exact half-tenths round away from zero.
            (1_250, "1.3k"),
            (1_750, "1.8k"),
            // Not exact as a double: 2.05 is stored a little below.
            (2_050, "2.0k"),
            (1_050, "1.1k"),
            (999_950, "1000.0k"),
            (1_000_000, "1.0m"),
            (2_250_000, "2.3m"),
            // The largest exact half a count can hold, whose tenths are past
            // what a `u64` holds, and the largest count of all.
            (18_446_744_073_709_250_000, "18446744073709.3m"),
            (u64::MAX, "18446744073709.6m"),
        ];
        for (count, written) in counts {
            assert_eq!(Count(count).to_string(), written, "{count}");
        }
        let day = Timestamp::from_unix_millis(1_795_858_200_000).unwrap();
        assert_eq!(Day(day).to_string(), "2026-11-28");
    }

    #[test]
    fn usd_formats_zero_subcent_and_large_microdollars() {
        let usd_cases = [
            (0, "$0.00"),
            (1, "<$0.0001"),
            (49, "<$0.0001"),
            (50, "$0.0001"),
            (1_250, "$0.0013"),
            (9_949, "$0.0099"),
            (9_950, "$0.01"),
            (10_000, "$0.01"),
            (1_250_000, "$1.25"),
            (u64::MAX, "$18446744073709.55"),
        ];
        for (micro, written) in usd_cases {
            assert_eq!(Usd(micro).to_string(), written, "{micro}");
        }
    }

    #[test]
    fn a_bar_has_18_cells_from_green_to_red_and_question_marks_when_unknown() {
        // Ratios clamp to [0, 1] and half-cells round up (0.25 * 18 = 4.5 -> 5).
        let bars = [
            (Some(0.95), "[█████████████████░]"),
            (Some(0.52), "[█████████░░░░░░░░░]"),
            (Some(0.25), "[█████░░░░░░░░░░░░░]"),
            (Some(1.5), "[██████████████████]"),
            (Some(-0.5), "[░░░░░░░░░░░░░░░░░░]"),
            (None, "[??????????????????]"),
        ];
        for (ratio, drawn) in bars {
            assert_eq!(bar(Line::new(), ratio).render(false), drawn, "{ratio:?}");
        }
        // The gradient transitions from green at cell 0 to red at cell 17.
        assert_eq!(gradient(0), (35, 209, 96));
        assert_eq!(gradient(17), (239, 68, 68));
        let (red, green, _) = gradient(0);
        assert!(green > red);
    }

    #[test]
    fn credit_text_formats_expected_cases() {
        let now = 1_795_858_200_000_i64; // 2026-11-28T09:30:00.000Z
        let base = AccountCredit {
            source: CreditSource::Admin,
            estimate: false,
            upper_bound: false,
            currency: Text::new("USD"),
            exponent: 2,
            amount_minor: Some(20_000),
            spent_minor: Some(2_345),
            remaining_minor: Some(17_655),
            exceeded_minor: Some(0),
            used_fraction: Some(0.11725),
            workspace_id: None,
            cycle_start: Timestamp::from_unix_millis(now - 4 * DAY).unwrap(),
            cycle_end: Timestamp::from_unix_millis(now + 26 * DAY + 3_600_000).unwrap(),
            as_of: Some(Timestamp::from_unix_millis(now - 4 * 60_000).unwrap()),
            tracked_since: None,
            last_reply_at: None,
            replies: None,
            next_refresh_at: None,
            incomplete: None,
            error: None,
        };
        let admin = credit_text(&base, now);
        assert!(
            admin.contains("$176.55 of $200.00 left ($23.45 spent)"),
            "{admin}"
        );
        assert!(admin.contains("renews in 26d (2026-12-24)"), "{admin}");
        assert!(
            admin.contains("Admin API cost report, read 4m ago"),
            "{admin}"
        );

        let mut local = base.clone();
        local.source = CreditSource::Local;
        local.estimate = true;
        local.upper_bound = true;
        local.tracked_since = Some(Timestamp::from_unix_millis(now - 2 * DAY).unwrap());
        local.incomplete = Some(tug_protocol::CreditIncomplete {
            replies: 1,
            models: vec![tug_protocol::CreditUnpricedModel {
                model: Text::new("claude-future-1"),
                replies: 1,
                reason: Text::new("no price for this model"),
            }],
        });
        let local_s = credit_text(&local, now);
        assert!(
            local_s.contains("at most $176.55 of $200.00 left"),
            "{local_s}"
        );
        assert!(
            local_s.contains("estimate: replies through this proxy only, since 2026-11-26"),
            "{local_s}"
        );
        assert!(
            local_s.contains("incomplete: 1 unpriced reply (claude-future-1)"),
            "{local_s}"
        );

        let mut unread = base.clone();
        unread.spent_minor = None;
        unread.remaining_minor = None;
        unread.exceeded_minor = None;
        unread.error = Some(tug_protocol::CreditError {
            kind: Text::new("credential"),
            status: Some(401),
            message: Text::new("Admin API key rejected (HTTP 401)"),
            at: Timestamp::from_unix_millis(now - 2 * 60_000).unwrap(),
        });
        let unread_s = credit_text(&unread, now);
        assert!(
            unread_s.contains("$200.00 credit, spend not read yet"),
            "{unread_s}"
        );
        assert!(
            unread_s.contains("cost report failed: Admin API key rejected (HTTP 401) (2m ago)"),
            "{unread_s}"
        );

        let mut over = base;
        over.remaining_minor = Some(0);
        over.exceeded_minor = Some(1_234_567);
        let over_s = credit_text(&over, now);
        assert!(
            over_s.contains("$0.00 of $200.00 left, exceeded by $12,345.67"),
            "{over_s}"
        );
    }

    #[test]
    fn payg_and_workspace_credit_text_formats_cleanly() {
        let now = 1_795_858_200_000_i64;
        let payg = AccountCredit {
            source: CreditSource::Admin,
            estimate: false,
            upper_bound: false,
            currency: Text::new("USD"),
            exponent: 2,
            amount_minor: None,
            spent_minor: Some(2_345),
            remaining_minor: None,
            exceeded_minor: None,
            used_fraction: None,
            workspace_id: Some(Text::new("wrkspc_fable01")),
            cycle_start: Timestamp::from_unix_millis(now - 4 * DAY).unwrap(),
            cycle_end: Timestamp::from_unix_millis(now + 26 * DAY + 3_600_000).unwrap(),
            as_of: Some(Timestamp::from_unix_millis(now - 4 * 60_000).unwrap()),
            tracked_since: None,
            last_reply_at: None,
            replies: None,
            next_refresh_at: None,
            incomplete: None,
            error: None,
        };
        let payg_s = credit_text(&payg, now);
        assert!(payg_s.contains("$23.45 spent this cycle"), "{payg_s}");
        assert!(
            payg_s.contains("Admin API cost report (workspace wrkspc_fable01), read 4m ago"),
            "{payg_s}"
        );
        assert_eq!(credit_compact(&payg), "$23.45 spent");
    }
}
