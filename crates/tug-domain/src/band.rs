//! Expiry-pressure banding and pressure-based candidate scoring inputs.

use crate::account::Account;
use crate::cap::Cap;
use crate::id::AccountId;
use crate::model::{Bucket, Family, Model};
use crate::pool::Pool;
use crate::quota::{apply_deadline, scoped_weekly_for, threshold, weekly_bucket_for};
use crate::settings::WEEKLY_WINDOW;
use crate::time::Time;

/// Seconds in one 7-day weekly window.
pub const WEEKLY_WINDOW_SECONDS: f64 = (7 * 24 * 3600) as f64;

/// Why an account has no comparable expiry pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AbsentReason {
    /// No utilization reading has been recorded for the governing window.
    NoUtilization,
    /// Utilization is known, but no reset timestamp is known.
    NoReset,
    /// Utilization or computed pressure was not finite.
    UtilizationNotFinite,
    /// Expiry routing is turned off.
    ExpiryRoutingOff,
}

/// Expiry pressure of one account.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pressure {
    /// Known headroom per second until deadline (`>= 0.0`).
    Known(f64),
    /// No comparable expiry pressure. Sets `lower_bound` only for [`AbsentReason::NoReset`].
    Absent {
        /// Why pressure is absent.
        reason: AbsentReason,
        /// Lower bound on true pressure (`spendable / WEEKLY_WINDOW_SECONDS`),
        /// present for `NoReset` only.
        lower_bound: Option<f64>,
    },
}

/// Snapshot of one candidate account for [`decide_band`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BandAccount {
    /// Account identifier.
    pub id: AccountId,
    /// Configured priority (lower is preferred).
    pub priority: i32,
    /// Governing weekly window utilization, if known.
    pub utilization: Option<f64>,
    /// Governing deadline (`min(weekly_reset, ends_at)`), if known.
    pub reset_at: Option<Time>,
    /// Spend ceiling under `max_usage` caps, or `None` when uncapped (`1.0`).
    pub limit: Option<f64>,
}

/// Why [`decide_band`] kept every candidate untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PassthroughReason {
    /// `pool.expiry_routing.enabled` is false.
    Disabled,
    /// Zero or one candidate.
    SingleCandidate,
    /// No top-priority candidate has a known pressure yet.
    NoKnownPressure,
}

/// Output of [`decide_band`].
#[derive(Debug, Clone, PartialEq)]
pub enum BandDecision {
    /// Every candidate passes through unchanged.
    Passthrough(PassthroughReason),
    /// Top-priority candidates filtered to `pressure >= floor` (plus absent
    /// discovery accounts), followed by all lower-priority tiers untouched.
    Banded {
        /// Admitted account IDs in priority-first order.
        keep: Vec<AccountId>,
        /// Band floor (`min(max_known, max_known / ratio)`).
        floor: f64,
    },
}

/// Resolved governing weekly window for a model on one account.
#[derive(Debug, Clone, PartialEq)]
pub struct GoverningWindow {
    /// Canonical key: `"unified7d"`, `"unified7dFable"`, `"unified7dSonnet"`,
    /// or `"scoped:<family>"`.
    pub window: String,
    /// Utilization reading (`0.0..=1.0+`), if known.
    pub utilization: Option<f64>,
    /// Window reset timestamp, if known.
    pub reset_at: Option<Time>,
}

/// Spendable fraction of a window up to `limit`, clamped at both ends.
#[must_use]
pub fn spendable_fraction(utilization: f64, limit: f64) -> f64 {
    let cap = limit.clamp(0.0, 1.0);
    (cap - utilization.clamp(0.0, 1.0)).max(0.0)
}

/// Expiring-quota pressure of one account: spendable headroom per second until
/// its deadline.
#[must_use]
pub fn pressure_of(account: &BandAccount, now: Time) -> Pressure {
    let Some(utilization) = account.utilization else {
        return Pressure::Absent {
            reason: AbsentReason::NoUtilization,
            lower_bound: None,
        };
    };
    if !utilization.is_finite() {
        return Pressure::Absent {
            reason: AbsentReason::UtilizationNotFinite,
            lower_bound: None,
        };
    }
    let spendable = spendable_fraction(utilization, account.limit.unwrap_or(1.0));
    let Some(reset_at) = account.reset_at else {
        return Pressure::Absent {
            reason: AbsentReason::NoReset,
            lower_bound: Some(spendable / WEEKLY_WINDOW_SECONDS),
        };
    };
    let seconds = (reset_at.as_millis() - now.as_millis()) as f64 / 1000.0;
    if seconds <= 0.0 {
        return Pressure::Known(0.0);
    }
    let value = spendable / seconds;
    if value.is_finite() {
        Pressure::Known(value)
    } else {
        Pressure::Absent {
            reason: AbsentReason::UtilizationNotFinite,
            lower_bound: None,
        }
    }
}

/// Converts [`Pressure`] to an ascending sort key: higher pressure sorts first,
/// unbounded absences sort at `-INFINITY` (discovery first), and bounded
/// absences sort by `-lower_bound`.
#[must_use]
pub fn pressure_rank(pressure: Pressure) -> f64 {
    match pressure {
        Pressure::Known(value) => -value,
        Pressure::Absent {
            lower_bound: Some(bound),
            ..
        } => -bound,
        Pressure::Absent {
            lower_bound: None, ..
        } => f64::NEG_INFINITY,
    }
}

/// Pure top-priority pressure band decision.
#[must_use]
pub fn decide_band(
    enabled: bool,
    tolerance: f64,
    accounts: &[BandAccount],
    now: Time,
) -> BandDecision {
    if !enabled {
        return BandDecision::Passthrough(PassthroughReason::Disabled);
    }
    if accounts.len() <= 1 {
        return BandDecision::Passthrough(PassthroughReason::SingleCandidate);
    }
    let Some(top) = accounts.iter().map(|a| a.priority).min() else {
        return BandDecision::Passthrough(PassthroughReason::SingleCandidate);
    };
    let tier: Vec<&BandAccount> = accounts.iter().filter(|a| a.priority == top).collect();
    let pressures: Vec<Pressure> = tier.iter().map(|a| pressure_of(a, now)).collect();
    let max_known = pressures
        .iter()
        .filter_map(|p| match p {
            Pressure::Known(v) => Some(*v),
            Pressure::Absent { .. } => None,
        })
        .fold(f64::NEG_INFINITY, f64::max);
    if !max_known.is_finite() {
        return BandDecision::Passthrough(PassthroughReason::NoKnownPressure);
    }
    let ratio = if tolerance.is_finite() && tolerance > 0.0 {
        tolerance
    } else {
        1.0
    };
    let floor = max_known.min(max_known / ratio);

    let mut keep = Vec::with_capacity(accounts.len());
    for (account, pressure) in tier.iter().zip(pressures.iter()) {
        match *pressure {
            Pressure::Absent { .. } => keep.push(account.id),
            Pressure::Known(value) if value >= floor => keep.push(account.id),
            Pressure::Known(_) => {}
        }
    }
    for account in accounts {
        if account.priority != top {
            keep.push(account.id);
        }
    }
    BandDecision::Banded { keep, floor }
}

/// Canonical bucket key name for `Bucket`.
#[must_use]
pub fn bucket_key(bucket: Bucket) -> &'static str {
    match bucket {
        Bucket::FiveHour => "unified5h",
        Bucket::Weekly => "unified7d",
        Bucket::Fable => "unified7dFable",
        Bucket::Sonnet => "unified7dSonnet",
        Bucket::Tokens => "tokens",
        Bucket::Requests => "requests",
    }
}

/// Family suffix used by dynamic `scoped:<family>` buckets.
fn scoped_family_name(model: &Model) -> String {
    match model.family() {
        Family::Opus => "opus".to_owned(),
        Family::Sonnet => "sonnet".to_owned(),
        Family::Haiku => "haiku".to_owned(),
        Family::Fable => "fable".to_owned(),
        Family::Other => model.id().as_str().to_ascii_lowercase(),
    }
}

/// Resolves the single weekly window governing `model` on `account`, checking
/// dedicated family windows and dynamic `scoped_weekly` entries.
#[must_use]
pub fn governing_window(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> GoverningWindow {
    let requested = weekly_bucket_for(model, bucket_override);
    let q = &account.quota;
    let (key, win) = match requested {
        Bucket::Fable if q.fable.reading.is_some() => ("unified7dFable", &q.fable),
        Bucket::Sonnet if q.sonnet.reading.is_some() => ("unified7dSonnet", &q.sonnet),
        Bucket::Fable
        | Bucket::Sonnet
        | Bucket::Weekly
        | Bucket::FiveHour
        | Bucket::Tokens
        | Bucket::Requests => ("unified7d", &q.weekly),
    };
    let flat = GoverningWindow {
        window: key.to_owned(),
        utilization: win.used().map(crate::quota::Used::value),
        reset_at: win.resets_at,
    };
    if requested != Bucket::Weekly {
        return flat;
    }
    let Some(scoped) = scoped_weekly_for(q, model) else {
        return flat;
    };
    let Some(scoped_used) = scoped.used().map(crate::quota::Used::value) else {
        return flat;
    };
    let family = model.map_or_else(|| scoped.family().as_str().to_owned(), scoped_family_name);
    let scoped_win = GoverningWindow {
        window: format!("scoped:{family}"),
        utilization: Some(scoped_used),
        reset_at: scoped.resets_at(),
    };
    pick_tighter_window(flat, scoped_win)
}

fn pick_tighter_window(flat: GoverningWindow, scoped: GoverningWindow) -> GoverningWindow {
    let Some(flat_u) = flat.utilization else {
        return scoped;
    };
    let scoped_u = scoped.utilization.unwrap_or(0.0);
    if flat_u > scoped_u {
        return flat;
    }
    if flat_u < scoped_u {
        return scoped;
    }
    match (flat.reset_at, scoped.reset_at) {
        (None, _) => scoped,
        (Some(_), None) => flat,
        (Some(fr), Some(sr)) if sr < fr => scoped,
        (Some(_), Some(_)) => flat,
    }
}

/// Spend ceiling on `window` under `account.max_usage` caps, expressed on that
/// window's scale.
#[must_use]
pub fn spend_limit(account: &Account, window: &str, used: Option<f64>) -> Option<f64> {
    if matches!(account.max_usage(), crate::cap::AccountCaps::None) {
        return None;
    }
    let bucket = match window {
        "unified7dFable" => Bucket::Fable,
        "unified7dSonnet" => Bucket::Sonnet,
        "unified5h" => Bucket::FiveHour,
        _ => Bucket::Weekly,
    };
    let mut limit = account.max_usage().resolve(bucket).map(Cap::value);
    if bucket != Bucket::Weekly
        && let (Some(u), Some(cap_w), Some(weekly_u)) = (
            used,
            account.max_usage().resolve(Bucket::Weekly).map(Cap::value),
            account.quota.weekly.used().map(crate::quota::Used::value),
        )
    {
        let room_on_family = u + (cap_w - weekly_u).max(0.0);
        limit = Some(limit.unwrap_or(1.0).min(room_on_family));
    }
    limit
}

/// Builds the [`BandAccount`] snapshot for one account.
#[must_use]
pub fn band_account(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> BandAccount {
    let gw = governing_window(account, model, bucket_override);
    let reset_at = apply_deadline(account, gw.reset_at, now);
    let limit = spend_limit(account, &gw.window, gw.utilization);
    BandAccount {
        id: account.id,
        priority: account.priority,
        utilization: gw.utilization,
        reset_at,
        limit,
    }
}

/// Pressure variant for one account.
#[must_use]
pub fn pressure_variant(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Pressure {
    let snap = band_account(account, model, bucket_override, now);
    pressure_of(&snap, now)
}

/// Numeric expiry pressure for `account`, or `None` when absent.
#[must_use]
pub fn expiry_pressure(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Option<f64> {
    match pressure_variant(account, model, bucket_override, now) {
        Pressure::Known(v) => Some(v),
        Pressure::Absent { .. } => None,
    }
}

/// Fresh weekly spendable room under `account`'s shared and family caps.
#[must_use]
pub fn fresh_spendable(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> f64 {
    let shared = account
        .max_usage()
        .resolve(Bucket::Weekly)
        .map_or(1.0, Cap::value);
    let family = account
        .max_usage()
        .resolve(weekly_bucket_for(model, bucket_override))
        .map_or(1.0, Cap::value);
    1.0_f64.min(shared).min(family).max(0.0)
}

/// Placement expiry pressure for adaptive `"pressure"` scoring.
#[must_use]
pub fn placement_pressure(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> f64 {
    let snap = band_account(account, model, bucket_override, now);
    let pressure = pressure_of(&snap, now);
    let fresh = || {
        let horizon =
            apply_deadline(account, Some(now + WEEKLY_WINDOW), now).unwrap_or(now + WEEKLY_WINDOW);
        let secs = (horizon.as_millis() - now.as_millis()) as f64 / 1000.0;
        if secs <= 0.0 {
            0.0
        } else {
            fresh_spendable(account, model, bucket_override) / secs
        }
    };
    match pressure {
        Pressure::Known(v) => {
            if v > 0.0 || snap.reset_at.is_some_and(|r| r > now) {
                v
            } else {
                fresh()
            }
        }
        Pressure::Absent {
            reason: AbsentReason::NoUtilization,
            ..
        } => fresh(),
        Pressure::Absent {
            reason: AbsentReason::NoReset,
            lower_bound,
        } => lower_bound.unwrap_or(0.0),
        Pressure::Absent {
            reason: AbsentReason::UtilizationNotFinite | AbsentReason::ExpiryRoutingOff,
            ..
        } => 0.0,
    }
}

/// Live 5-hour utilization while its reset is still ahead.
#[must_use]
pub fn live_five_hour_use(account: &Account, now: Time) -> Option<f64> {
    let used = account.quota.five_hour.used()?.value();
    let reset = account.quota.five_hour.resets_at?;
    (used.is_finite() && reset > now).then_some(used)
}

/// Share of a 5-hour window's usable room still free.
#[must_use]
pub fn five_hour_headroom_fraction(used: f64, limit: f64) -> f64 {
    if limit > 0.0 {
        ((limit - used) / limit).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 5-hour scaling factor under `adaptive_distribution.pressure_five_hour`.
#[must_use]
pub fn five_hour_factor(pool: &Pool, account: &Account, now: Time) -> f64 {
    let Some(used) = live_five_hour_use(account, now) else {
        return 1.0;
    };
    let cap = account
        .max_usage()
        .resolve(Bucket::FiveHour)
        .map_or(f64::INFINITY, Cap::value);
    let thresh = threshold(pool.settings.thresholds(), account, Bucket::FiveHour).value();
    five_hour_headroom_fraction(used, cap.min(thresh))
}

/// Top-tier accounts held back from new placement by
/// `adaptive_distribution.five_hour_soft_margin`. Returns empty when off or
/// when every top-tier account is over the soft margin.
#[must_use]
pub fn five_hour_soft_held(pool: &Pool, candidates: &[&Account], now: Time) -> Vec<AccountId> {
    let margin = pool.settings.adaptive().five_hour_soft_margin;
    if margin <= 0.0
        || !margin.is_finite()
        || pool.settings.distribute() != crate::adaptive::DistributionMode::Adaptive
        || pool.settings.adaptive().scoring != crate::adaptive::AdaptiveScoring::Pressure
    {
        return Vec::new();
    }
    let Some(top) = candidates.iter().map(|a| a.priority).min() else {
        return Vec::new();
    };
    let tier: Vec<&Account> = candidates
        .iter()
        .copied()
        .filter(|a| a.priority == top)
        .collect();
    let over: Vec<AccountId> = tier
        .iter()
        .filter(|a| {
            let cap = a
                .max_usage()
                .resolve(Bucket::FiveHour)
                .map_or(1.0, Cap::value)
                .min(1.0);
            live_five_hour_use(a, now).is_some_and(|u| u >= cap - margin)
        })
        .map(|a| a.id)
        .collect();
    if over.is_empty() || over.len() == tier.len() {
        Vec::new()
    } else {
        over
    }
}

/// Filters `candidates` to the top pressure band when expiry routing is enabled.
///
/// Falls back to the full `candidates` slice if banding would otherwise empty a
/// non-empty list.
#[must_use]
pub fn top_pressure_band<'a>(
    pool: &Pool,
    candidates: Vec<&'a Account>,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Vec<&'a Account> {
    let expiry = pool.settings.expiry();
    if !expiry.enabled || candidates.len() <= 1 {
        return candidates;
    }
    let snaps: Vec<BandAccount> = candidates
        .iter()
        .map(|a| band_account(a, model, bucket_override, now))
        .collect();
    match decide_band(expiry.enabled, expiry.tolerance, &snaps, now) {
        BandDecision::Passthrough(_) => candidates,
        BandDecision::Banded { keep, .. } => {
            let banded: Vec<&'a Account> = keep
                .into_iter()
                .filter_map(|id| candidates.iter().copied().find(|a| a.id == id))
                .collect();
            if banded.is_empty() {
                candidates
            } else {
                banded
            }
        }
    }
}

/// Positionally aligned ascending pressure rank keys for `candidates`.
#[must_use]
pub fn ranked_pressures(
    pool: &Pool,
    candidates: &[&Account],
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Vec<f64> {
    if !pool.settings.expiry().enabled {
        return vec![f64::NEG_INFINITY; candidates.len()];
    }
    candidates
        .iter()
        .map(|a| pressure_rank(pressure_variant(a, model, bucket_override, now)))
        .collect()
}

/// Marks clockless accounts whose [`AbsentReason::NoReset`] lower bound falls
/// below the band floor.
#[must_use]
pub fn below_band_floor(
    pool: &Pool,
    candidates: &[&Account],
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Vec<bool> {
    let expiry = pool.settings.expiry();
    if !expiry.enabled || candidates.is_empty() {
        return vec![false; candidates.len()];
    }
    let snaps: Vec<BandAccount> = candidates
        .iter()
        .map(|a| band_account(a, model, bucket_override, now))
        .collect();
    let decision = decide_band(expiry.enabled, expiry.tolerance, &snaps, now);
    let bounds: Vec<Option<f64>> = snaps
        .iter()
        .map(|s| match pressure_of(s, now) {
            Pressure::Absent { lower_bound, .. } => lower_bound,
            Pressure::Known(_) => None,
        })
        .collect();
    let floor = match decision {
        BandDecision::Banded { floor, .. } => floor,
        BandDecision::Passthrough(_) => bounds
            .iter()
            .flatten()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max),
    };
    if !floor.is_finite() {
        return vec![false; candidates.len()];
    }
    bounds
        .into_iter()
        .map(|b| b.is_some_and(|v| v < floor))
        .collect()
}

/// Ranking deadline for `account`: with `expiry_routing.enabled`, uses the
/// resolved governing window's reset (including `scoped_weekly`), otherwise
/// uses `ranking_deadline_for`, and clamps to `account.ends_at` when sooner.
#[must_use]
pub(crate) fn ranking_reset_for(
    pool: &Pool,
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Option<Time> {
    if pool.settings.expiry().enabled {
        let gw = governing_window(account, model, bucket_override);
        apply_deadline(account, gw.reset_at, now)
    } else {
        crate::quota::ranking_deadline_for(account, model, bucket_override, now)
    }
}
