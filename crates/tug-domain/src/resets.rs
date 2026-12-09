//! Pure domain rules for banked Claude usage-limit resets, Codex rate-limit
//! reset credits, dry-pool resettable candidate selection, and keep-warm
//! eligibility.

use std::collections::HashSet;

use crate::account::{Account, Health};
use crate::cap::{family_cap_exceeded, spend_cap_reached};
use crate::changes::{Changes, Record};
use crate::error::Error;
use crate::id::{AccountId, Text};
use crate::model::{Bucket, Model, Provider};
use crate::pool::Pool;
use crate::quota::{Verdict, scoped_weekly_for, threshold, weekly_bucket_for};
use crate::reason::{Reason, reason};
use crate::request::Request;
use crate::rules::resolve::standing_bucket_override;
use crate::rules::{Constraints, resolve};
use crate::time::Time;

/// Milliseconds in one day.
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// Milliseconds in one week.
const WEEK_MS: i64 = 7 * DAY_MS;

/// How close to expiry a Codex reset credit must be for "use it or lose it" to
/// override a pool that still has headroom.
pub const CREDIT_EXPIRY_WINDOW_MS: i64 = 3 * DAY_MS;
/// How long an in-memory reset reading stays fresh when opening the panel.
pub const RESET_OPEN_TTL_MS: i64 = 5 * 60_000;
/// Maximum age of a cached Claude reset reading for manual-claim fallback when
/// the fresh read fails.
pub const RESET_CLAIM_TTL_MS: i64 = 15 * 60_000;
/// Minimum interval between manual upstream reset reads per account.
pub const RESET_READ_FLOOR_MS: i64 = 2 * 60_000;
/// Claude fleet hold after a reset that landed.
pub const CLAUDE_SUCCESS_HOLD_MS: i64 = 60 * 60_000;
/// Claude fleet hold after a claim with no verdict.
pub const CLAUDE_UNKNOWN_HOLD_MS: i64 = 30 * 60_000;
/// Per-account cooldown after Claude upstream declined or errored.
pub const CLAUDE_DECLINED_COOLDOWN_MS: i64 = 30 * 60_000;
/// Per-account cooldown after Claude account held nothing usable.
pub const CLAUDE_NOTHING_COOLDOWN_MS: i64 = 6 * 60 * 60_000;
/// Total inline budget for one automatic Claude reset attempt.
pub const CLAUDE_REDEEM_BUDGET_MS: i64 = 15_000;
/// Codex fleet hold after a credit landed.
pub const CODEX_SUCCESS_COOLDOWN_MS: i64 = 6 * 60 * 60_000;
/// Codex cooldown after decline, transport failure, or unknown verdict.
pub const CODEX_RETRY_COOLDOWN_MS: i64 = 30 * 60_000;
/// How long cached Codex credit rows are trusted by automatic redemption.
pub const CODEX_DETAIL_TTL_MS: i64 = 6 * 60 * 60_000;
/// Total inline budget for one automatic Codex reset attempt.
pub const CODEX_REDEEM_BUDGET_MS: i64 = 10_000;

/// Upstream grant kind cost ranking for automatic Claude reset selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaudeGrantKind {
    /// Clears Fable-only weekly limits (cheapest).
    Fable = 0,
    /// Clears session (5-hour) limits.
    Session = 1,
    /// Clears shared weekly / full limits (broadest).
    Weekly = 2,
}

/// Upstream grant type reported on a banked Claude reset grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaudeGrantType {
    /// Session-scoped grant (`"session"`).
    Session,
    /// Weekly-scoped grant (`"weekly"`).
    Weekly,
    /// Full grant (`"full"`).
    Full,
}

/// One banked Claude reset grant from the Anthropic usage-reset status
/// response.
///
/// Kept in memory only and never persisted to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeResetGrant {
    /// Upstream grant ID (`^[a-z0-9_-]{1,40}$`).
    pub id: String,
    /// Cleaned display label, if stated.
    pub label: Option<Text>,
    /// Remaining redemptions on this grant.
    pub resets_left: u32,
    /// Total redemptions originally granted, if stated.
    pub resets_total: Option<u32>,
    /// Upstream limit names cleared by this grant.
    pub clears: Vec<String>,
    /// Whether upstream marks the grant usable right now.
    pub usable_now: bool,
    /// Whether upstream marks the grant paused.
    pub paused: bool,
    /// When the grant becomes active, if stated.
    pub starts_at: Option<Time>,
    /// When the grant expires, if stated.
    pub ends_at: Option<Time>,
    /// Upstream grant type (`session`, `weekly`, `full`).
    pub grant_type: Option<ClaudeGrantType>,
    /// Whether the grant restores weekly capacity.
    pub gives_back_weekly: bool,
    /// Whether upstream says the grant requires an active usage limit.
    pub use_requires_limit: Option<bool>,
    /// Cleaned upstream reason when not usable now.
    pub unavailable_reason: Option<Text>,
}

impl ClaudeResetGrant {
    /// Whether this grant clears only Fable's overage-included weekly bucket.
    #[must_use]
    pub fn is_fable_only(&self) -> bool {
        !self.clears.is_empty()
            && self
                .clears
                .iter()
                .all(|limit| limit == "seven_day_overage_included")
    }

    /// Cost tier of this grant.
    #[must_use]
    pub fn kind(&self) -> ClaudeGrantKind {
        if self.is_fable_only() {
            ClaudeGrantKind::Fable
        } else if self.grant_type == Some(ClaudeGrantType::Session) {
            ClaudeGrantKind::Session
        } else {
            ClaudeGrantKind::Weekly
        }
    }

    /// Whether this grant is usable at `now`.
    #[must_use]
    pub fn is_usable(&self, now: Time) -> bool {
        self.resets_left >= 1
            && self.usable_now
            && !self.paused
            && self.ends_at.is_none_or(|ends| ends > now)
    }
}

/// Decoded banked-reset status block from the provider's usage endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeResetStatus {
    /// Whether the account is eligible for banked resets.
    pub eligible: bool,
    /// Upstream reason when ineligible.
    pub ineligible_reason: Option<Text>,
    /// Whether upstream reports the account currently at a usage limit.
    pub at_limit: bool,
    /// Upstream limit names currently exhausted.
    pub exhausted: Vec<String>,
    /// Upstream-preferred next grant ID, if present in `grants`.
    pub next_grant_id: Option<String>,
    /// Upstream reset cooldown timestamp, if any.
    pub cooldown_until: Option<Time>,
    /// Weekly reset timestamp reported in the reset block, if any.
    pub weekly_resets_at: Option<Time>,
    /// Available and historical grant rows.
    pub grants: Vec<ClaudeResetGrant>,
}

/// Picks the cheapest usable Claude grant that clears every exhausted limit in
/// `status`.
///
/// Order: kind (`Fable < Session < Weekly`), then soonest `ends_at` (none
/// last), then upstream's `next_grant_id`.
#[must_use]
pub fn choose_auto_claude_grant(
    status: &ClaudeResetStatus,
    now: Time,
) -> Option<&ClaudeResetGrant> {
    if !status.eligible {
        return None;
    }
    let mut usable: Vec<&ClaudeResetGrant> = status
        .grants
        .iter()
        .filter(|g| {
            g.is_usable(now)
                && status
                    .exhausted
                    .iter()
                    .all(|limit| g.clears.iter().any(|c| c == limit))
        })
        .collect();
    usable.sort_by(|a, b| {
        a.kind()
            .cmp(&b.kind())
            .then_with(|| {
                let left = a.ends_at.map_or(i64::MAX, Time::as_millis);
                let right = b.ends_at.map_or(i64::MAX, Time::as_millis);
                left.cmp(&right)
            })
            .then_with(|| {
                let a_next = status.next_grant_id.as_deref() == Some(a.id.as_str());
                let b_next = status.next_grant_id.as_deref() == Some(b.id.as_str());
                b_next.cmp(&a_next)
            })
    });
    usable.into_iter().next()
}

/// Upstream limit names behind proxy-parked weekly thresholds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedLimits {
    /// Known upstream limit names (`seven_day`, `seven_day_overage_included`).
    pub limits: Vec<String>,
    /// First parked bucket with no established upstream limit name (for
    /// example Sonnet or a learned dynamic scoped bucket).
    pub unknown: Option<String>,
}

/// Maps a bucket key to the upstream limit name a Claude grant's `clears` list
/// uses.
#[must_use]
pub fn claude_limit_for_bucket(bucket_key: &str) -> Option<&'static str> {
    match bucket_key {
        "unified5h" => Some("five_hour"),
        "unified7d" => Some("seven_day"),
        "unified7dFable" => Some("seven_day_overage_included"),
        _ => None,
    }
}

/// Returns which weekly buckets on `account` are currently parked at or above
/// the switch threshold for `model`. Returns `None` when the account is not
/// parked by any weekly bucket (or is blocked for a non-quota reason).
#[must_use]
pub fn weekly_parked_limits(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    now: Time,
) -> Option<ParkedLimits> {
    if !matches!(
        reason(pool, account, model, None, now),
        Some(Reason::Quota | Reason::Resting | Reason::UpstreamRejected)
    ) {
        return None;
    }
    let bucket_override = standing_bucket_override(pool, account.provider, model, now);
    let governing = weekly_bucket_for(model, bucket_override);
    let thresh = threshold(pool.settings.thresholds(), account, governing);

    let parked_keys = collect_weekly_parked_keys(account, model, governing, thresh);
    if parked_keys.is_empty() {
        return None;
    }
    let mut limits = Vec::new();
    let mut unknown = None;
    for key in parked_keys {
        if let Some(name) = claude_limit_for_bucket(&key) {
            limits.push(name.to_owned());
        } else if unknown.is_none() {
            unknown = Some(key);
        }
    }
    Some(ParkedLimits { limits, unknown })
}

fn collect_weekly_parked_keys(
    account: &Account,
    model: Option<&Model>,
    governing: Bucket,
    thresh: crate::settings::Ratio,
) -> Vec<String> {
    let mut parked_keys = Vec::new();
    if account
        .quota
        .weekly()
        .used()
        .is_some_and(|u| u.at_or_over(thresh))
    {
        parked_keys.push("unified7d".to_owned());
    }
    match governing {
        Bucket::Fable => {
            if account
                .quota
                .fable()
                .used()
                .is_some_and(|u| u.at_or_over(thresh))
            {
                parked_keys.push("unified7dFable".to_owned());
            }
        }
        Bucket::Sonnet => {
            if account
                .quota
                .sonnet()
                .used()
                .is_some_and(|u| u.at_or_over(thresh))
            {
                parked_keys.push("unified7dSonnet".to_owned());
            }
        }
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => {
            if let Some(scoped) = scoped_weekly_for(&account.quota, model)
                && scoped.used().is_some_and(|u| u.at_or_over(thresh))
            {
                parked_keys.push(format!("scoped:{}", scoped.family()));
            }
        }
    }
    parked_keys
}

/// Active Claude fleet hold deadline across all Anthropic accounts' persisted
/// `claude_reset_hold_until` stamps and the in-memory fleet hold. Returns
/// `None` when no hold extends past `now`.
#[must_use]
pub fn claude_fleet_hold_until(pool: &Pool, memory_hold: Option<Time>, now: Time) -> Option<Time> {
    let mut best = memory_hold.filter(|&t| t > now);
    for account in &pool.accounts {
        if account.provider == Provider::Anthropic
            && let Some(t) = account.quota.claude_reset_hold_until()
            && t > now
            && best.is_none_or(|b| t > b)
        {
            best = Some(t);
        }
    }
    best
}

/// Latest future reset timestamp among the windows barring `account` for
/// `model`.
#[must_use]
pub fn claude_blocked_until(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    now: Time,
) -> i64 {
    let bucket_override = standing_bucket_override(pool, account.provider, model, now);
    let governing = model.map(|_| weekly_bucket_for(model, bucket_override));
    let mut until = 0_i64;
    let windows = [
        (Bucket::FiveHour, account.quota.five_hour()),
        (Bucket::Weekly, account.quota.weekly()),
        (Bucket::Fable, account.quota.fable()),
        (Bucket::Sonnet, account.quota.sonnet()),
    ];
    for (bucket, win) in windows {
        let limit = match governing {
            None => threshold(pool.settings.thresholds(), account, bucket).value(),
            Some(_) if bucket == Bucket::FiveHour => {
                threshold(pool.settings.thresholds(), account, Bucket::FiveHour).value()
            }
            Some(gov) if bucket == Bucket::Weekly || bucket == gov => {
                threshold(pool.settings.thresholds(), account, gov).value()
            }
            Some(_) => f64::INFINITY,
        };
        if let (Some(used), Some(reset)) = (win.used(), win.resets_at())
            && used.value() >= limit
            && reset > now
        {
            until = until.max(reset.as_millis());
        }
    }
    until
}

/// One Codex reset credit detail row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexResetCredit {
    /// Sanitized credit ID, truncated to 128 UTF-16 code units.
    pub id: String,
    /// Upstream status (`"available"`, `"redeeming"`, `"redeemed"`).
    pub status: Option<String>,
    /// Whether the account's plan supports spending this credit.
    pub supported_by_plan: bool,
    /// When the credit expires, or `None` if it does not expire.
    pub expires_at: Option<Time>,
    /// Cleaned display title, if stated.
    pub title: Option<Text>,
}

/// Codex auto-redeem strategy knobs.
#[derive(Debug, Clone, Copy)]
pub struct CodexRedeemPolicy {
    /// Minimum days remaining until natural weekly reset (`0.0` = off).
    pub min_days_to_reset: f64,
    /// Maximum fraction of one UTC-day reset cohort that may be redeemed.
    ///
    /// Values in `(0.0, 1.0)` cap the cohort, while `1.0` disables the cap.
    pub max_share: f64,
    /// Maximum automatic Codex redemptions in any rolling 24-hour window
    /// (`0` = off).
    pub max_per_day: u32,
}

impl Default for CodexRedeemPolicy {
    fn default() -> CodexRedeemPolicy {
        CodexRedeemPolicy {
            min_days_to_reset: 0.0,
            max_share: 1.0,
            max_per_day: 0,
        }
    }
}

impl PartialEq for CodexRedeemPolicy {
    fn eq(&self, other: &Self) -> bool {
        self.min_days_to_reset.to_bits() == other.min_days_to_reset.to_bits()
            && self.max_share.to_bits() == other.max_share.to_bits()
            && self.max_per_day == other.max_per_day
    }
}

impl Eq for CodexRedeemPolicy {}

impl CodexRedeemPolicy {
    /// Builds validated Codex auto-redeem strategy settings.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidRedeemPolicy`] when `min_days_to_reset` is
    /// negative or non-finite, or when `max_share` is not finite in `(0.0, 1.0]`.
    pub fn new(
        min_days_to_reset: f64,
        max_share: f64,
        max_per_day: u32,
    ) -> Result<CodexRedeemPolicy, Error> {
        if !min_days_to_reset.is_finite() || min_days_to_reset < 0.0 {
            return Err(Error::InvalidRedeemPolicy(
                "auto_redeem_min_days_to_reset must be a finite number >= 0",
            ));
        }
        if !max_share.is_finite() || max_share <= 0.0 || max_share > 1.0 {
            return Err(Error::InvalidRedeemPolicy(
                "auto_redeem_max_share must be a finite number above 0 and at most 1",
            ));
        }
        Ok(CodexRedeemPolicy {
            min_days_to_reset: if min_days_to_reset == 0.0 {
                0.0
            } else {
                min_days_to_reset
            },
            max_share,
            max_per_day,
        })
    }
}

/// One past Codex redemption kept in the transient 7-day ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexRedeemRecord {
    /// Account that redeemed.
    pub account: AccountId,
    /// UTC calendar day (`floor(reset_at_ms / DAY_MS)`) the account belonged to
    /// BEFORE the redemption moved its reset.
    pub cohort: Option<i64>,
    /// When the redemption completed.
    pub at: Time,
    /// True for manual redemptions (counted toward cohort share, NOT daily cap).
    pub manual: bool,
}

/// Standing of one Codex account under the automatic redemption policy.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoRedeemStanding {
    /// Whether the automatic policy may spend on this account right now.
    pub armed: bool,
    /// Why it may not, when `armed == false`.
    pub exempt_reason: Option<String>,
    /// Worth of a credit spent now as a fraction of a week (floored to 0.01).
    pub credit_value_weeks: Option<f64>,
    /// Days to natural weekly reset (floored to 0.1).
    pub days_to_reset: Option<f64>,
}

/// Verdict of the rolling 24-hour automatic redemption cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyCapVerdict {
    /// Whether another automatic redemption is allowed.
    pub ok: bool,
    /// Human reason when blocked.
    pub reason: Option<String>,
    /// Automatic redemptions in the last 24 hours.
    pub redeemed_last_24h: u32,
}

/// Verdict of the per-cohort share cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareCapVerdict {
    /// Whether this account may redeem inside its reset cohort.
    pub ok: bool,
    /// Human reason when blocked.
    pub reason: Option<String>,
    /// Cohort day (`floor(reset_at_ms / DAY_MS)`).
    pub cohort: Option<i64>,
    /// Cohort population before redemptions.
    pub size: usize,
    /// Maximum redemptions allowed for this cohort.
    pub allowed: usize,
    /// Redemptions already charged to this cohort in the last 7 days.
    pub used: usize,
}

/// Pure decision returned by [`codex_should_redeem_reset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRedeemVerdict {
    /// Whether to spend a credit now.
    pub redeem: bool,
    /// Reason for the decision.
    pub reason: String,
    /// Chosen credit ID when `redeem == true`.
    pub credit_id: Option<String>,
}

/// Returns whether `account`'s Codex weekly window is strictly exhausted
/// (`>= 1.0`) and its reset timestamp has not yet passed.
#[must_use]
pub fn codex_weekly_exhausted(account: &Account, now: Time) -> bool {
    let Some(used) = account.quota.weekly().used() else {
        return false;
    };
    if account
        .quota
        .weekly()
        .resets_at()
        .is_some_and(|reset| reset <= now)
    {
        return false;
    }
    used.value() >= 1.0
}

/// Days until `account`'s natural weekly reset.
#[must_use]
pub fn codex_days_to_reset(account: &Account, now: Time) -> Option<f64> {
    let reset = account.quota.weekly().resets_at()?;
    let ms = (reset.as_millis() - now.as_millis()).max(0);
    Some(ms as f64 / DAY_MS as f64)
}

/// Floored `(days, weeks)` shown in status and floor reasons.
#[must_use]
pub fn codex_shown_to_reset(account: &Account, now: Time) -> Option<(f64, f64)> {
    let reset = account.quota.weekly().resets_at()?;
    let ms = (reset.as_millis() - now.as_millis()).max(0);
    let days = ((i128::from(ms) * 10) / i128::from(DAY_MS)) as f64 / 10.0;
    let weeks_pct = ((i128::from(ms) * 100) / i128::from(WEEK_MS)).min(100) as f64;
    Some((days, weeks_pct / 100.0))
}

/// UTC calendar-day cohort of `account`'s natural weekly reset.
#[must_use]
pub fn codex_reset_cohort(account: &Account) -> Option<i64> {
    let reset = account.quota.weekly().resets_at()?;
    Some(reset.as_millis().div_euclid(DAY_MS))
}

/// Why `min_days_to_reset` stops `account`, or `None` when cleared.
#[must_use]
pub fn codex_min_days_reason(
    account: &Account,
    min_days_to_reset: f64,
    now: Time,
) -> Option<String> {
    if !min_days_to_reset.is_finite() || min_days_to_reset <= 0.0 {
        return None;
    }
    let Some(days) = codex_days_to_reset(account, now) else {
        return Some(format!(
            "weekly reset time is unknown, so the credit cannot be valued against the {min_days_to_reset}d minimum"
        ));
    };
    if days >= min_days_to_reset {
        return None;
    }
    let (shown_days, shown_weeks) = codex_shown_to_reset(account, now)?;
    let fmt_days = if (shown_days - shown_days.trunc()).abs() < f64::EPSILON {
        format!("{}d", shown_days as i64)
    } else {
        format!("{shown_days:.1}d")
    };
    Some(format!(
        "natural weekly reset is {fmt_days} away, under the {min_days_to_reset}d minimum (the credit would buy {shown_weeks:.2} of a week)"
    ))
}

/// Records still within the 7-day cohort window.
#[must_use]
pub fn codex_recent_redemptions(ledger: &[CodexRedeemRecord], now: Time) -> Vec<CodexRedeemRecord> {
    ledger
        .iter()
        .copied()
        .filter(|r| now.as_millis().saturating_sub(r.at.as_millis()) < WEEK_MS)
        .collect()
}

/// Count of AUTOMATIC Codex redemptions in the rolling 24-hour window.
#[must_use]
pub fn codex_redeemed_last_24h(ledger: &[CodexRedeemRecord], now: Time) -> u32 {
    let count = ledger
        .iter()
        .filter(|r| {
            !r.manual
                && now.as_millis().saturating_sub(r.at.as_millis()) < DAY_MS
                && now.as_millis().saturating_sub(r.at.as_millis()) < WEEK_MS
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Evaluates the rolling 24-hour automatic redemption cap.
#[must_use]
pub fn codex_daily_cap_verdict(
    ledger: &[CodexRedeemRecord],
    max_per_day: u32,
    now: Time,
) -> DailyCapVerdict {
    let used = codex_redeemed_last_24h(ledger, now);
    if max_per_day == 0 || used < max_per_day {
        return DailyCapVerdict {
            ok: true,
            reason: None,
            redeemed_last_24h: used,
        };
    }
    let plural = if max_per_day == 1 { "" } else { "s" };
    DailyCapVerdict {
        ok: false,
        reason: Some(format!(
            "the daily cap of {max_per_day} auto-redemption{plural} is reached ({used} in the last 24h)"
        )),
        redeemed_last_24h: used,
    }
}

/// Evaluates the reset-cohort share cap for `account`.
#[must_use]
pub fn codex_share_cap_verdict(
    account: &Account,
    members: &[&Account],
    ledger: &[CodexRedeemRecord],
    max_share: f64,
    now: Time,
) -> ShareCapVerdict {
    let cohort = codex_reset_cohort(account);
    if !(max_share > 0.0 && max_share < 1.0) || cohort.is_none() {
        return ShareCapVerdict {
            ok: true,
            reason: None,
            cohort,
            size: 0,
            allowed: 0,
            used: 0,
        };
    }
    let moved: Vec<CodexRedeemRecord> = codex_recent_redemptions(ledger, now)
        .into_iter()
        .filter(|r| r.cohort == cohort)
        .collect();
    let mut population: HashSet<AccountId> = members
        .iter()
        .filter(|m| codex_reset_cohort(m) == cohort)
        .map(|m| m.id())
        .collect();
    population.insert(account.id());
    for rec in &moved {
        population.insert(rec.account);
    }
    let size = population.len();
    let used = moved.len();
    let allowed = ((max_share * size as f64) - 1e-9).ceil().max(0.0) as usize;
    if used < allowed {
        return ShareCapVerdict {
            ok: true,
            reason: None,
            cohort,
            size,
            allowed,
            used,
        };
    }
    let pct = (max_share * 100.0).round() as u32;
    ShareCapVerdict {
        ok: false,
        reason: Some(format!(
            "its reset cohort of {size} already had {used} redeemed, the {pct}% share cap allows {allowed}"
        )),
        cohort,
        size,
        allowed,
        used,
    }
}

/// Returns all armed Codex cohort members eligible for automatic credit
/// redemption.
#[must_use]
pub fn codex_armed_members(pool: &Pool) -> Vec<&Account> {
    if !pool.settings.auto_redeem_resets() {
        return Vec::new();
    }
    pool.accounts
        .iter()
        .filter(|a| {
            a.provider == Provider::Codex
                && a.auto_redeem_reset
                && !a.disabled
                && a.cordoned_at.is_none()
                && !matches!(a.health, Health::Error(_))
        })
        .collect()
}

/// Evaluates `account`'s auto-redeem standing for status reporting. Returns
/// `None` for non-Codex accounts or when fleet `auto_redeem_resets` is off.
#[must_use]
pub fn codex_auto_redeem_standing(
    pool: &Pool,
    account: &Account,
    ledger: &[CodexRedeemRecord],
    now: Time,
) -> Option<AutoRedeemStanding> {
    if account.provider != Provider::Codex || !pool.settings.auto_redeem_resets() {
        return None;
    }
    let shown = codex_shown_to_reset(account, now);
    let days_to_reset = shown.map(|(d, _)| d);
    let credit_value_weeks = shown.map(|(_, w)| w);
    let exempt = |reason: String| {
        Some(AutoRedeemStanding {
            armed: false,
            exempt_reason: Some(reason),
            credit_value_weeks,
            days_to_reset,
        })
    };
    if !account.auto_redeem_reset {
        return exempt("auto-redeem is switched off for this account".to_owned());
    }
    let policy = pool.settings.codex_redeem_policy();
    if let Some(floor) = codex_min_days_reason(account, policy.min_days_to_reset, now) {
        return exempt(floor);
    }
    let daily = codex_daily_cap_verdict(ledger, policy.max_per_day, now);
    if !daily.ok {
        return exempt(daily.reason.unwrap_or_default());
    }
    let members = codex_armed_members(pool);
    let share = codex_share_cap_verdict(account, &members, ledger, policy.max_share, now);
    if !share.ok {
        return exempt(share.reason.unwrap_or_default());
    }
    Some(AutoRedeemStanding {
        armed: true,
        exempt_reason: None,
        credit_value_weeks,
        days_to_reset,
    })
}

/// Picks the soonest-expiring redeemable Codex credit.
#[must_use]
pub fn codex_redeemable_credit(credits: &[CodexResetCredit]) -> Option<&CodexResetCredit> {
    credits
        .iter()
        .filter(|c| c.status.as_deref() == Some("available") && c.supported_by_plan)
        .min_by_key(|c| c.expires_at.map_or(i64::MAX, Time::as_millis))
}

/// Exhaustion ranking used under a Codex cohort share cap.
#[must_use]
pub fn codex_by_exhaustion(
    a: &Account,
    a_pos: usize,
    b: &Account,
    b_pos: usize,
) -> std::cmp::Ordering {
    let bw = b.quota.weekly().used().map_or(0.0, |u| u.value());
    let aw = a.quota.weekly().used().map_or(0.0, |u| u.value());
    bw.total_cmp(&aw)
        .then_with(|| {
            let bh = b.quota.five_hour().used().map_or(0.0, |u| u.value());
            let ah = a.quota.five_hour().used().map_or(0.0, |u| u.value());
            bh.total_cmp(&ah)
        })
        .then_with(|| {
            let br = b.quota.weekly().resets_at().map_or(0, Time::as_millis);
            let ar = a.quota.weekly().resets_at().map_or(0, Time::as_millis);
            br.cmp(&ar)
        })
        .then_with(|| a_pos.cmp(&b_pos))
}

/// Checks network-free preconditions for automatic Codex credit redemption.
///
/// # Errors
///
/// Returns a plain-English reason string when a precondition fails.
pub fn codex_redeem_preconditions(
    account: &Account,
    auto_redeem_resets: bool,
    min_days_to_reset: f64,
    now: Time,
) -> Result<(), String> {
    if account.provider != Provider::Codex {
        return Err("not a Codex account".to_owned());
    }
    if !auto_redeem_resets {
        return Err("auto-redeem is switched off".to_owned());
    }
    if !account.auto_redeem_reset {
        return Err("auto-redeem is switched off for this account".to_owned());
    }
    if !codex_weekly_exhausted(account, now) {
        return Err("weekly window is not exhausted".to_owned());
    }
    if let Some(floor) = codex_min_days_reason(account, min_days_to_reset, now) {
        return Err(floor);
    }
    Ok(())
}

/// Pure decision on whether to spend a Codex credit on `account`.
#[must_use]
pub fn codex_should_redeem_reset(
    account: &Account,
    auto_redeem_resets: bool,
    min_days_to_reset: f64,
    other_codex_available: bool,
    credits: &[CodexResetCredit],
    now: Time,
) -> CodexRedeemVerdict {
    if let Err(reason) =
        codex_redeem_preconditions(account, auto_redeem_resets, min_days_to_reset, now)
    {
        return CodexRedeemVerdict {
            redeem: false,
            reason,
            credit_id: None,
        };
    }
    let Some(credit) = codex_redeemable_credit(credits) else {
        return CodexRedeemVerdict {
            redeem: false,
            reason: "holds no redeemable credit".to_owned(),
            credit_id: None,
        };
    };
    if !other_codex_available {
        return CodexRedeemVerdict {
            redeem: true,
            reason: "every other Codex account is unavailable".to_owned(),
            credit_id: Some(credit.id.clone()),
        };
    }
    if let Some(expires_at) = credit.expires_at
        && expires_at.as_millis() - now.as_millis() <= CREDIT_EXPIRY_WINDOW_MS
    {
        let days = ((expires_at.as_millis() - now.as_millis()).max(0) as f64 / DAY_MS as f64)
            .round() as i64;
        return CodexRedeemVerdict {
            redeem: true,
            reason: format!("credit expires in ~{days}d and this weekly is spent"),
            credit_id: Some(credit.id.clone()),
        };
    }
    CodexRedeemVerdict {
        redeem: false,
        reason: "another Codex account can still serve".to_owned(),
        credit_id: None,
    }
}

/// Clears any resting quota hold and upstream `Rejected` verdict on `account`
/// after a banked reset or reset credit lands.
pub fn clear_reset_block(pool: &mut Pool, account_id: AccountId) -> Changes {
    let mut changes = Changes::default();
    let Some(account) = pool.account_mut(account_id) else {
        return changes;
    };
    let mut rests_changed = false;
    if matches!(account.health, Health::Resting { .. }) {
        account.health = Health::Ok;
        rests_changed = true;
    }
    let mut quota_changed = false;
    if account
        .quota
        .verdict()
        .is_some_and(|seen| seen.value() == Verdict::Rejected)
    {
        account.quota = account.quota.clone().with_verdict(None);
        quota_changed = true;
    }
    if rests_changed {
        changes.records.push(Record::rests_of(account));
        changes.unblocked.mark_shared();
    }
    if quota_changed {
        changes.records.push(Record::quota_of(account));
        changes.unblocked.mark_shared();
    }
    changes
}

/// Records the persisted Claude fleet hold timestamp on `account`'s quota.
pub fn set_claude_reset_hold(pool: &mut Pool, account_id: AccountId, until: Time) -> Changes {
    let mut changes = Changes::default();
    let Some(account) = pool.account_mut(account_id) else {
        return changes;
    };
    let next = match account.quota.claude_reset_hold_until() {
        Some(prev) if prev >= until => prev,
        _ => until,
    };
    if account.quota.claude_reset_hold_until() != Some(next) {
        account.quota = account
            .quota
            .clone()
            .with_claude_reset_hold_until(Some(next));
        changes.records.push(Record::quota_of(account));
    }
    changes
}

/// Returns the accounts of `request.provider` that a quota reset would return
/// to service for `request`.
///
/// Respects settled routing rules (hard pins, standing routes, exclusive
/// reservations) so an automatic reset is never spent on an account that cannot
/// serve `request`.
#[must_use]
pub fn resettable_accounts(
    pool: &Pool,
    request: &Request,
    tried: &[AccountId],
    now: Time,
) -> Vec<AccountId> {
    let Constraints::Active(active) = resolve(pool, request, now) else {
        return Vec::new();
    };
    pool.accounts
        .iter()
        .filter(|a| {
            a.provider == request.provider
                && a.is_subscription()
                && !a.has_custom_upstream()
                && !tried.contains(&a.id)
                && a.cordoned_at.is_none()
                && !a.disabled
                && active.survives_rule_filters(a.id)
                && account_reset_clears(
                    pool,
                    a,
                    request.provider,
                    request.model.as_ref(),
                    request.advisor.as_ref(),
                    now,
                )
        })
        .map(|a| a.id)
        .collect()
}

fn account_reset_clears(
    pool: &Pool,
    account: &Account,
    provider: Provider,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> bool {
    let bucket_override = standing_bucket_override(pool, provider, model, now);
    if family_cap_exceeded(account, model, bucket_override).is_some() || spend_cap_reached(account)
    {
        return false;
    }
    let why = reason(pool, account, model, advisor, now);
    match provider {
        Provider::Codex => matches!(why, Some(Reason::Quota | Reason::Resting)),
        Provider::Anthropic => matches!(
            why,
            Some(Reason::Quota | Reason::Resting | Reason::UpstreamRejected)
        ),
    }
}

/// Whether `account` is a kind of account keep-warm applies to.
#[must_use]
pub fn warm_applicable(account: &Account) -> bool {
    account.is_subscription()
        && !account.has_custom_upstream()
        && account.quota.five_hour_stated() != Some(false)
}

/// Why `account` is skipped by keep-warm at `now`, or `None` when it is ready
/// to warm.
#[must_use]
pub fn warm_skip_reason(pool: &Pool, account: &Account, now: Time) -> Option<&'static str> {
    if !warm_applicable(account) {
        return Some("no longer eligible");
    }
    if account.disabled || account.cordoned_at.is_some() {
        return Some("no longer eligible");
    }
    if matches!(account.health, Health::Error(_) | Health::Resting { .. }) {
        return Some("no longer eligible");
    }
    if matches!(
        reason(pool, account, None, None, now),
        Some(Reason::Quota | Reason::UpstreamRejected | Reason::Capped | Reason::SpendCapped)
    ) {
        return Some("no longer eligible");
    }
    if account
        .entitlement
        .as_ref()
        .is_some_and(|e| e.until().is_some_and(|u| u > now))
    {
        return Some("entitlement cooldown");
    }
    if account
        .quota
        .five_hour()
        .resets_at()
        .is_some_and(|reset| now < reset)
    {
        return Some("5h window already running");
    }
    None
}
