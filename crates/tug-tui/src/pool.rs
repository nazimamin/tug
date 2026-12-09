//! Pool account presentation helpers derived solely from control API fields.
//!
//! Computes account status glyphs and labels, plan tags, quota window columns
//! and readings, routing markers, spend summaries, and send-sheet options.

use tug_protocol::{
    Account, AccountCredit, AccountState, ApiQuota, AuthKind, BackendQuotaWindow, CannotServe,
    CreditSource, Provider, RoutePreview, RuleColor, ThresholdKey, UsageTotals,
};

use crate::layout::{
    FIVE_HOUR_MS, SEVEN_DAY_MS, WindowReading, has_session_window, has_weekly_window,
};
use crate::state::{State, provider_label};
use crate::text::{format_clock_utc, format_month_day, format_reset, sanitize_line};

/// 30-day rolling window duration in milliseconds (for monthly backend quotas
/// and prepaid credit pacing).
const MONTH_MS: i64 = 30 * 24 * 3_600 * 1_000;

/// A quota window a group can label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowKey {
    /// The shared 5-hour window.
    FiveHour,
    /// The shared weekly window.
    Week,
    /// Sonnet's own weekly window, when the server reports one.
    Sonnet,
    /// Fable's own weekly window.
    Fable,
}

impl WindowKey {
    /// The label on the group's title row.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::Week => "week",
            Self::Sonnet => "sonnet",
            Self::Fable => "fable",
        }
    }

    /// The threshold key that governs the window.
    #[must_use]
    pub fn threshold_key(self) -> ThresholdKey {
        match self {
            Self::FiveHour => ThresholdKey::Unified5h,
            Self::Week => ThresholdKey::Unified7d,
            Self::Sonnet => ThresholdKey::Unified7dSonnet,
            Self::Fable => ThresholdKey::Unified7dFable,
        }
    }

    fn length_ms(self) -> i64 {
        match self {
            Self::FiveHour => FIVE_HOUR_MS,
            Self::Week | Self::Sonnet | Self::Fable => SEVEN_DAY_MS,
        }
    }
}

/// Whether `account` carries a Fable weekly window: any Anthropic subscription
/// with a weekly window keeps the Fable column visible even when every Fable
/// reading has been cleared (for example after `stale_fable` or a reset).
fn has_fable_window(account: &Account) -> bool {
    account.provider == Provider::Anthropic
        && account.upstream.is_none()
        && (account.quota.fable.used.is_some()
            || (account.auth_kind != AuthKind::ApiKey && has_weekly_window(&account.quota)))
}

fn meters_five_hour(account: &Account) -> bool {
    account.quota.five_hour.used.is_some()
        || (account.auth_kind != AuthKind::ApiKey
            && account.upstream.is_none()
            && has_session_window(&account.quota))
}

fn meters_weekly(account: &Account) -> bool {
    account.quota.weekly.used.is_some()
        || (account.auth_kind != AuthKind::ApiKey
            && account.upstream.is_none()
            && has_weekly_window(&account.quota))
}

/// Returns the quota window columns shown for a provider group.
///
/// Includes 5-hour and weekly columns when any account meters them, Sonnet when
/// an account reports its own bucket, and Fable for Claude subscriptions.
#[must_use]
pub fn group_windows(state: &State, provider: Provider, accounts: &[&Account]) -> Vec<WindowKey> {
    let mut keys = Vec::new();
    let has_five_hour = accounts.iter().any(|a| {
        meters_five_hour(a)
            || a.backend_quota
                .as_ref()
                .and_then(|b| b.windows.as_ref())
                .is_some_and(|w| w.five_hour.is_some())
    });
    if has_five_hour {
        keys.push(WindowKey::FiveHour);
    }
    let has_weekly = accounts.iter().any(|a| {
        meters_weekly(a)
            || a.backend_quota
                .as_ref()
                .and_then(|b| b.windows.as_ref())
                .is_some_and(|w| w.weekly.is_some() || w.monthly.is_some())
    });
    if has_weekly {
        keys.push(WindowKey::Week);
    }
    if provider == Provider::Anthropic {
        if accounts.iter().any(|a| state.sonnet_window(a.id).is_some()) {
            keys.push(WindowKey::Sonnet);
        }
        if accounts.iter().any(|a| has_fable_window(a)) {
            keys.push(WindowKey::Fable);
        }
    }
    keys
}

/// Returns `account`'s reading for `key`, or `None` when it has no such window.
#[must_use]
pub fn reading(
    state: &State,
    account: &Account,
    key: WindowKey,
    now_ms: i64,
) -> Option<WindowReading> {
    let (used, resets_at_ms) = match key {
        WindowKey::FiveHour => {
            if !meters_five_hour(account) {
                return backend_window_reading(account, key, now_ms);
            }
            window_parts(&account.quota.five_hour)
        }
        WindowKey::Week => {
            if !meters_weekly(account) {
                return backend_window_reading(account, key, now_ms);
            }
            window_parts(&account.quota.weekly)
        }
        WindowKey::Sonnet => {
            let (used, resets) = state.sonnet_window(account.id)?;
            (Some(used), resets)
        }
        WindowKey::Fable => {
            if !has_fable_window(account) {
                return None;
            }
            window_parts(&account.quota.fable)
        }
    };
    let threshold = state.threshold_for(account, key.threshold_key());
    let live = resets_at_ms.is_none_or(|r| r > now_ms);
    Some(WindowReading {
        used,
        resets_at_ms,
        length_ms: key.length_ms(),
        full: live && used.is_some_and(|u| u >= threshold),
    })
}

fn live_backend_window(
    window: Option<&BackendQuotaWindow>,
    now_ms: i64,
) -> Option<&BackendQuotaWindow> {
    let win = window?;
    if win.reset_at.is_some_and(|ts| ts.unix_millis() <= now_ms) {
        return None;
    }
    Some(win)
}

fn backend_window_reading(account: &Account, key: WindowKey, now_ms: i64) -> Option<WindowReading> {
    let windows = account.backend_quota.as_ref()?.windows.as_ref()?;
    let (win, length_ms) = match key {
        WindowKey::FiveHour => (
            live_backend_window(windows.five_hour.as_ref(), now_ms)?,
            FIVE_HOUR_MS,
        ),
        WindowKey::Week => {
            if let Some(w) = live_backend_window(windows.weekly.as_ref(), now_ms) {
                (w, SEVEN_DAY_MS)
            } else {
                (
                    live_backend_window(windows.monthly.as_ref(), now_ms)?,
                    MONTH_MS,
                )
            }
        }
        WindowKey::Sonnet | WindowKey::Fable => return None,
    };
    Some(WindowReading {
        used: Some(win.utilization),
        resets_at_ms: win.reset_at.map(|t| t.unix_millis()),
        length_ms,
        full: false,
    })
}

fn window_parts(window: &tug_protocol::QuotaWindow) -> (Option<f64>, Option<i64>) {
    (window.used, window.resets_at.map(|t| t.unix_millis()))
}

/// The pool's total for a window from `GET /v1/quota`, shown on the Claude
/// group, whose plans carry the weights the total counts. For Fable, omitted
/// when no account holds an own Fable reading so `/v1/quota`'s weekly fallback
/// is not shown as Fable.
#[must_use]
pub fn pool_total(state: &State, provider: Provider, key: WindowKey) -> Option<f64> {
    if provider != Provider::Anthropic {
        return None;
    }
    let pool = &state.quota.as_ref()?.pool;
    let bucket = match key {
        WindowKey::FiveHour => pool.five_hour.as_ref(),
        WindowKey::Week => pool.weekly.as_ref(),
        WindowKey::Sonnet => pool.sonnet.as_ref(),
        WindowKey::Fable => {
            let has_own = state
                .accounts
                .iter()
                .any(|a| a.provider == Provider::Anthropic && a.quota.fable.used.is_some());
            if !has_own {
                return None;
            }
            pool.fable.as_ref()
        }
    }?;
    Some(bucket.used)
}

/// An account's state, as its gutter glyph shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Disabled by the operator.
    Off,
    /// In error until repaired.
    Error,
    /// Cordoned, with the conversations still on it.
    Draining(u32),
    /// Resting after a rate limit, until the given time (Unix ms).
    Resting(i64),
    /// At its switch threshold.
    Full,
    /// Takes its provider's traffic now.
    Serving,
    /// Ready, and not the current account.
    Ready,
}

impl Status {
    /// Gutter glyph for this state.
    ///
    /// A ready account renders as a blank space.
    #[must_use]
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Off => "–",
            Self::Error => "✗",
            Self::Draining(_) => "▽",
            Self::Resting(_) => "◷",
            Self::Full => "⊘",
            Self::Serving => "●",
            Self::Ready => " ",
        }
    }

    /// The word in the plan column, when the account is not ready.
    #[must_use]
    pub fn word(self, now_ms: i64) -> Option<String> {
        match self {
            Self::Off => Some("off".to_owned()),
            Self::Error => Some("error".to_owned()),
            Self::Draining(left) => Some(format!("drain {left}")),
            Self::Resting(until) => Some(
                format_reset(until, now_ms)
                    .map_or_else(|| "rest".to_owned(), |r| format!("rest {r}")),
            ),
            Self::Full => Some("full".to_owned()),
            Self::Serving | Self::Ready => None,
        }
    }
}

/// The state of `account`, from its fields.
#[must_use]
pub fn status(state: &State, account: &Account) -> Status {
    if account.disabled {
        return Status::Off;
    }
    match &account.state {
        AccountState::Error { .. } => return Status::Error,
        AccountState::Resting { until } if account.cordoned_at.is_none() => {
            return Status::Resting(until.unix_millis());
        }
        AccountState::Ok | AccountState::Resting { .. } | AccountState::Unknown | _ => {}
    }
    if account.cordoned_at.is_some() {
        return Status::Draining(account.cordon_remaining);
    }
    if matches!(
        account.cannot_serve,
        Some(CannotServe::Quota | CannotServe::UpstreamRejected)
    ) {
        return Status::Full;
    }
    if state.is_current(account.id) {
        Status::Serving
    } else {
        Status::Ready
    }
}

/// The plan's name as the API states it: the Codex plan type, or for a
/// Claude account a team seat, Max with its weight from `/v1/quota`, or Pro.
#[must_use]
pub fn plan_tag(state: &State, account: &Account) -> Option<String> {
    let plan = &account.plan;
    if let Some(kind) = plan.codex_plan_type.as_ref() {
        return Some(capitalize(&sanitize_line(kind.as_str(), 16)));
    }
    if plan.seat_tier.is_some() {
        return Some("Team".to_owned());
    }
    if plan.max == Some(true) {
        return Some(match state.plan_weight(account.id) {
            Some(weight) if weight > 1 => format!("Max {weight}x"),
            Some(_) | None => "Max".to_owned(),
        });
    }
    if plan.pro == Some(true) {
        return Some("Pro".to_owned());
    }
    if account.is_local_upstream {
        return Some("Local".to_owned());
    }
    if account.upstream.is_some() {
        return Some("Custom".to_owned());
    }
    if account.auth_kind == AuthKind::ApiKey {
        return Some("API".to_owned());
    }
    None
}

/// Formats a compact prepaid-credit or pay-as-you-go spend tag.
///
/// Examples include `$176.55 left`, `~$176.55 left?`, `$12.30 over`, and
/// `$14.20 spent`. When no spend reading is available yet, returns a short
/// plain-English status (`admin key rejected`, `spend unreadable`, or `spend
/// not read yet`).
#[must_use]
pub fn credit_tag(credit: &AccountCredit) -> String {
    let est = if credit.source == CreditSource::Local {
        "~"
    } else {
        ""
    };
    let mut flags = String::new();
    if credit.incomplete.is_some() {
        flags.push('?');
    }
    if credit.error.is_some() {
        flags.push('!');
    }
    let currency = sanitize_line(credit.currency.as_str(), 8);
    if credit.amount_minor.is_none() {
        return match credit.spent_minor {
            Some(spent) => format!(
                "{est}{} spent{flags}",
                format_credit_minor(spent, &currency, credit.exponent)
            ),
            None => credit_unread_tag(credit),
        };
    }
    let Some(remaining) = credit.remaining_minor else {
        return credit_unread_tag(credit);
    };
    if let Some(exceeded) = credit.exceeded_minor.filter(|&e| e > 0) {
        format!(
            "{est}{} over{flags}",
            format_credit_minor(exceeded, &currency, credit.exponent)
        )
    } else {
        format!(
            "{est}{} left{flags}",
            format_credit_minor(remaining, &currency, credit.exponent)
        )
    }
}

fn credit_unread_tag(credit: &AccountCredit) -> String {
    match credit.error.as_ref() {
        Some(err) if err.kind.as_str() == "credential" => "admin key rejected".to_owned(),
        Some(_) => "spend unreadable".to_owned(),
        None => "spend not read yet".to_owned(),
    }
}

/// What an account served in the last 7 days (`22 req · 11M tok`), or
/// `None` when no request was recorded.
#[must_use]
pub fn usage_volume(totals: &UsageTotals) -> Option<String> {
    (totals.requests > 0).then(|| {
        format!(
            "{} req · {} tok",
            totals.requests,
            compact_count(totals.tokens)
        )
    })
}

/// What that traffic costs at the provider's API prices (`~$4.80`): an
/// estimate from Tug's own price table, so it carries `~`. `None` when no
/// request was priced.
#[must_use]
pub fn usage_cost(totals: &UsageTotals) -> Option<String> {
    (totals.cost_micro > 0).then(|| format!("~{}", format_micro_usd(totals.cost_micro)))
}

/// Returns `true` when the account pays the provider per request (a direct API
/// key without a custom upstream).
///
/// On these accounts, 7-day cost represents actual spend. On subscriptions it
/// represents estimated API-equivalent value, and behind a custom upstream the
/// provider's standard prices do not apply.
#[must_use]
pub fn pays_per_request(account: &Account) -> bool {
    account.auth_kind == AuthKind::ApiKey && account.upstream.is_none()
}

/// The 7-day line of an account: `~$13.50 in 7d · 37 req · 12.7M tok` on a
/// direct API key, where the money comes first because it is what the key
/// spends, and `37 req · 12.7M tok in 7d` elsewhere.
#[must_use]
pub fn usage_words(account: &Account, totals: &UsageTotals) -> Option<String> {
    let volume = usage_volume(totals)?;
    if !pays_per_request(account) {
        return Some(format!("{volume} in 7d"));
    }
    Some(match usage_cost(totals) {
        Some(cost) => format!("{cost} in 7d · {volume}"),
        None if totals.unpriced_requests > 0 => format!("{volume} in 7d · no price known"),
        None => format!("{volume} in 7d"),
    })
}

/// A pay-as-you-go account's spend since its billing cycle began
/// (`$14.20 since Dec 1`), or `None` when the account has a prepaid amount
/// or no spend was read.
#[must_use]
pub fn cycle_spend_words(credit: &AccountCredit) -> Option<String> {
    if credit.amount_minor.is_some() {
        return None;
    }
    let spent = credit.spent_minor?;
    let est = if credit.source == CreditSource::Local {
        "~"
    } else {
        ""
    };
    let mut flags = String::new();
    if credit.incomplete.is_some() {
        flags.push('?');
    }
    if credit.error.is_some() {
        flags.push('!');
    }
    let currency = sanitize_line(credit.currency.as_str(), 8);
    Some(format!(
        "{est}{}{flags} since {}",
        format_credit_minor(spent, &currency, credit.exponent),
        format_month_day(credit.cycle_start.unix_millis())
    ))
}

/// Formats an API key's per-minute limits (`80k in (44% used) · 16k out · 1k req`).
///
/// Returns `None` when the provider has not reported any rate limits yet. The
/// combined token limit is shown only when separate input and output limits are
/// absent.
#[must_use]
pub fn api_rate_summary(api: &ApiQuota) -> Option<String> {
    let mut parts = Vec::new();
    push_api_limit(
        &mut parts,
        "in",
        api.input_tokens_limit,
        api.input_tokens_remaining,
    );
    push_api_limit(
        &mut parts,
        "out",
        api.output_tokens_limit,
        api.output_tokens_remaining,
    );
    if parts.is_empty() {
        push_api_limit(&mut parts, "tok", api.tokens_limit, api.tokens_remaining);
    }
    push_api_limit(
        &mut parts,
        "req",
        api.requests_limit,
        api.requests_remaining,
    );
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The used share of an API key's tightest per-minute limit, from the readings
/// whose minute has not ended. A minute's bucket is empty most of the times one
/// looks, so the row shows the money and names this share only when it is high.
#[must_use]
pub fn api_rate_heat(api: &ApiQuota, now_ms: i64) -> Option<f64> {
    let requests_reset = api.requests_resets_at.or(api.resets_at);
    [
        (
            api.input_tokens_limit,
            api.input_tokens_remaining,
            api.input_tokens_resets_at,
        ),
        (
            api.output_tokens_limit,
            api.output_tokens_remaining,
            api.output_tokens_resets_at,
        ),
        (api.tokens_limit, api.tokens_remaining, api.resets_at),
        (api.requests_limit, api.requests_remaining, requests_reset),
    ]
    .into_iter()
    .filter_map(|(limit, remaining, resets_at)| {
        let limit = limit.filter(|&l| l > 0)? as f64;
        if resets_at.is_some_and(|at| at.unix_millis() <= now_ms) {
            return None;
        }
        Some((1.0 - remaining?.max(0) as f64 / limit).clamp(0.0, 1.0))
    })
    .reduce(f64::max)
}

fn push_api_limit(out: &mut Vec<String>, label: &str, limit: Option<u64>, remaining: Option<i64>) {
    let Some(limit) = limit.filter(|&l| l > 0) else {
        return;
    };
    let rem = remaining.map(|r| r.max(0) as u64);
    match rem {
        Some(r) if r < limit => {
            let pct = ((1.0 - (r as f64 / limit as f64)) * 100.0).clamp(0.0, 100.0);
            out.push(format!("{} {label} ({pct:.0}% used)", compact_count(limit)));
        }
        Some(_) | None => out.push(format!("{} {label}", compact_count(limit))),
    }
}

fn compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format_scaled(n, 1_000_000, 'M')
    } else if n >= 1_000 {
        format_scaled(n, 1_000, 'k')
    } else {
        n.to_string()
    }
}

fn format_scaled(n: u64, unit: u64, suffix: char) -> String {
    let tenths = ((n as f64 / unit as f64) * 10.0).round() as u64;
    if tenths.is_multiple_of(10) {
        format!("{}{suffix}", tenths / 10)
    } else {
        format!("{}.{}{suffix}", tenths / 10, tenths % 10)
    }
}

fn format_micro_usd(micro: u64) -> String {
    if micro == 0 {
        return "$0.00".to_owned();
    }
    let usd = micro as f64 / 1_000_000.0;
    if usd < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

/// Paced cycle reading for an account's prepaid-credit bar (`Cr`), with no
/// switch threshold.
#[must_use]
pub fn credit_reading(credit: &AccountCredit) -> WindowReading {
    let start = credit.cycle_start.unix_millis();
    let end = credit.cycle_end.unix_millis();
    let length_ms = if end > start { end - start } else { MONTH_MS };
    WindowReading {
        used: credit.used_fraction,
        resets_at_ms: Some(end),
        length_ms,
        full: false,
    }
}

fn format_credit_minor(minor: i64, currency: &str, exponent: u8) -> String {
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let exp = usize::from(exponent.min(6));
    let scale = 10_u64.pow(exp as u32);
    let whole = abs / scale;
    let frac = abs % scale;
    let digits = whole.to_string();
    let len = digits.len();
    let mut grouped = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let number = if exp == 0 {
        grouped
    } else {
        format!("{grouped}.{frac:0exp$}")
    };
    if currency == "USD" {
        format!("{sign}${number}")
    } else if currency.is_empty() {
        format!("{sign}{number}")
    } else {
        format!("{sign}{number} {currency}")
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The window a route governs: its bucket when it names one, otherwise the
/// family its name or patterns mention.
#[must_use]
pub fn route_window(route: &RoutePreview) -> Option<WindowKey> {
    match route.bucket {
        Some(ThresholdKey::Unified7dFable) => return Some(WindowKey::Fable),
        Some(ThresholdKey::Unified7dSonnet) => return Some(WindowKey::Sonnet),
        Some(
            ThresholdKey::Default
            | ThresholdKey::Unified5h
            | ThresholdKey::Unified7d
            | ThresholdKey::Unknown
            | _,
        )
        | None => {}
    }
    let mentions = |word: &str| {
        route.name.as_str().to_ascii_lowercase().contains(word)
            || route
                .patterns
                .iter()
                .any(|p| p.as_str().to_ascii_lowercase().contains(word))
    };
    if mentions("fable") {
        Some(WindowKey::Fable)
    } else if mentions("sonnet") {
        Some(WindowKey::Sonnet)
    } else {
        None
    }
}

/// The rules that send one of the account's windows here: each window with
/// the rule's color.
#[must_use]
pub fn route_marks(state: &State, account_id: u64) -> Vec<(WindowKey, Option<RuleColor>)> {
    state
        .routes
        .iter()
        .filter(|r| r.target.as_ref().is_some_and(|t| t.id == account_id))
        .filter_map(|r| route_window(r).map(|w| (w, r.color)))
        .collect()
}

/// The routes whose target is the account now, of any window.
#[must_use]
pub fn routes_to(state: &State, account_id: u64) -> Vec<&RoutePreview> {
    state
        .routes
        .iter()
        .filter(|r| r.target.as_ref().is_some_and(|t| t.id == account_id))
        .collect()
}

/// What a line of the send sheet moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendTarget {
    /// All of the provider's traffic: a switch.
    All,
    /// One route, by its index in `GET /v1/routes/preview`: a pin.
    Route(usize),
}

/// One line of the send sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendChoice {
    /// What it moves.
    pub target: SendTarget,
    /// Why it cannot work now, when it cannot.
    pub blocked: Option<String>,
    /// Why it can be applied and will not move requests yet, when that is
    /// so.
    pub caution: Option<String>,
}

/// The lines the send sheet offers for `account`: all of its provider's
/// traffic, then each route of its provider.
#[must_use]
pub fn send_choices(state: &State, account: &Account, now_ms: i64) -> Vec<SendChoice> {
    let mut out = vec![SendChoice {
        target: SendTarget::All,
        blocked: switch_blocked(state, account),
        caution: switch_caution(account),
    }];
    for (idx, route) in state.routes.iter().enumerate() {
        if route.provider != account.provider {
            continue;
        }
        out.push(SendChoice {
            target: SendTarget::Route(idx),
            blocked: route_blocked(state, account, route, now_ms),
            caution: None,
        });
    }
    out
}

/// The server records a switch whatever the account's state, so the one
/// switch with nothing to do is to the account that is already the
/// operator's choice.
fn switch_blocked(state: &State, account: &Account) -> Option<String> {
    state
        .is_chosen(account.id)
        .then(|| format!("already your pick for {}", provider_label(account.provider)))
}

/// Why a switch to the account is recorded and moves no requests yet.
fn switch_caution(account: &Account) -> Option<String> {
    let why = if account.disabled {
        Some("disabled")
    } else if matches!(account.state, AccountState::Error { .. }) {
        Some("in error")
    } else {
        account.cannot_serve.map(cannot_words)
    }?;
    Some(format!("{why} · gets no requests until that clears"))
}

/// Why nothing can be sent to the account at all: it is disabled or in
/// error.
fn unusable(account: &Account) -> Option<String> {
    if account.disabled {
        return Some("disabled · d turns it on".to_owned());
    }
    if let AccountState::Error { remedy, .. } = &account.state {
        return Some(remedy.as_ref().map_or_else(
            || "in error".to_owned(),
            |fix| format!("in error · fix: {}", sanitize_line(fix.as_str(), 64)),
        ));
    }
    None
}

fn route_blocked(
    state: &State,
    account: &Account,
    route: &RoutePreview,
    now_ms: i64,
) -> Option<String> {
    if route.pinned.as_ref().is_some_and(|p| p.id == account.id) {
        return None;
    }
    if let Some(reason) = unusable(account) {
        return Some(reason);
    }
    if route.shadowed {
        return Some("all its models are blocked".to_owned());
    }
    let Some(member) = route.accounts.iter().find(|m| m.account.id == account.id) else {
        return Some("the rule leaves this account out".to_owned());
    };
    if member.eligible {
        return None;
    }
    let full = route_window(route)
        .and_then(|key| reading(state, account, key, now_ms).map(|r| (key, r)))
        .filter(|(_, r)| r.full);
    Some(match full {
        Some((key, r)) => match r.resets_at_ms {
            Some(at) => format!(
                "{} is full here until {}",
                key.label(),
                format_clock_utc(at, now_ms)
            ),
            None => format!("{} is full here", key.label()),
        },
        None => "can't serve it right now".to_owned(),
    })
}

/// Why an account cannot serve, in the few words a person would use.
#[must_use]
pub fn cannot_words(reason: CannotServe) -> &'static str {
    match reason {
        CannotServe::Disabled => "disabled",
        CannotServe::SpendCapped => "monthly spend cap reached",
        CannotServe::Capped => "usage cap reached",
        CannotServe::Entitlement => "provider is refusing its org for now",
        CannotServe::CreditsRequired => "needs usage credits",
        CannotServe::Routing => "its proxy is unreachable",
        CannotServe::Credential => "API key rejected, cooling down",
        CannotServe::Billing => "billing refused, cooling down",
        CannotServe::Resting => "rate limited",
        CannotServe::Error => "in error",
        CannotServe::Quota => "hit its limit",
        CannotServe::UpstreamRejected => "provider says the limit is reached",
        CannotServe::AdvisorCapped => "advisor model's usage cap reached",
        CannotServe::AdvisorQuota => "advisor model's weekly quota is used up",
        CannotServe::Route => "a standing route leaves it out",
        CannotServe::AdvisorRoute => "the advisor model's route leaves it out",
        CannotServe::Reserved => "reserved by a rule",
        CannotServe::Cordoned => "cordoned",
        CannotServe::ModelUnsupported => "its plan doesn't offer this model",
        CannotServe::Unknown | _ => "reason unknown to this dashboard",
    }
}

/// Whether `c` can cordon or uncordon the account: not while it is disabled
/// or in error, which already keep new conversations off it.
#[must_use]
pub fn can_cordon(account: &Account) -> bool {
    !account.disabled && !matches!(account.state, AccountState::Error { .. })
}
