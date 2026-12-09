//! Session distribution modes, adaptive distribution configuration, additive-increase
//! multiplicative-decrease (AIMD) concurrency learning, and candidate scoring.

use std::collections::BTreeMap;

use crate::account::Account;
use crate::band::{
    bucket_key, five_hour_factor, five_hour_soft_held, governing_window, placement_pressure,
    top_pressure_band,
};
use crate::burn::{
    BurnRateConfig, DEFAULT_BURN_ALPHA, DEFAULT_BURN_WINDOW_MS, DEFAULT_INITIAL_BURN_RATE,
    DEFAULT_LOOKAHEAD_MS, DEFAULT_MAX_RESERVE, DEFAULT_MAX_SAMPLE_AGE_MS, DEFAULT_MIN_RESERVE,
};
use crate::error::Error;
use crate::id::AccountId;
use crate::model::{Bucket, Model, Provider};
use crate::pool::Pool;
use crate::quota::{scoped_weekly_for, threshold, weekly_bucket_for};
use crate::reason::reason;
use crate::time::Time;

/// Default initial learned concurrency cap.
pub const DEFAULT_INITIAL_CONC_CAP: f64 = 6.0;
/// Default minimum concurrency cap.
pub const DEFAULT_MIN_CONC_CAP: f64 = 1.0;
/// Default maximum concurrency cap.
pub const DEFAULT_MAX_CONC_CAP: f64 = 64.0;
/// Default AIMD backoff EWMA weight.
pub const DEFAULT_CONC_BACKOFF: f64 = 0.5;
/// Default AIMD backoff target fraction.
pub const DEFAULT_CONC_BACKOFF_TO: f64 = 0.75;
/// Default AIMD additive growth weight.
pub const DEFAULT_CONC_GROWTH: f64 = 0.05;
/// Default cap on burn-down boost.
pub const DEFAULT_MAX_BURN_BOOST: f64 = 4.0;

/// How new conversations are spread across equal-priority accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DistributionMode {
    /// Quota-driven rotation only.
    #[default]
    Off,
    /// Spread new conversations by active conversation count (then in-flight).
    Even,
    /// Spread by remaining weekly credit (or expiry pressure) and congestion.
    Adaptive,
    /// Spread by 10-minute routed request count, then active conversations.
    Load,
}

impl DistributionMode {
    /// Whether session spreading is active (`!= Off`).
    #[must_use]
    pub fn is_on(self) -> bool {
        self != DistributionMode::Off
    }

    /// Canonical config / CLI word.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DistributionMode::Off => "off",
            DistributionMode::Even => "even",
            DistributionMode::Adaptive => "adaptive",
            DistributionMode::Load => "load",
        }
    }
}

/// Placement scoring mode inside `pool.adaptive_distribution.scoring`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AdaptiveScoring {
    /// Finish the most-spent account down to its tapered reserve (`"burndown"`).
    #[default]
    Burndown,
    /// Score by `placement_pressure * five_hour_factor / (1 + load)` (`"pressure"`).
    Pressure,
}

impl AdaptiveScoring {
    /// Canonical config word.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            AdaptiveScoring::Burndown => "burndown",
            AdaptiveScoring::Pressure => "pressure",
        }
    }
}

/// All 17 startup-validated keys of `pool.adaptive_distribution`.
#[derive(Debug, Clone, Copy)]
pub struct AdaptiveConfig {
    /// Max gap between burn-rate readings before rebaselining (ms, `> 0`).
    pub max_sample_age_ms: i64,
    /// Projection lookahead for taper reserve (ms, `> 0`).
    pub lookahead_ms: i64,
    /// Measurement window for one burn-rate EWMA sample (ms, `> 0`).
    pub burn_window_ms: i64,
    /// Burn-rate EWMA alpha in `(0, 1]`.
    pub burn_alpha: f64,
    /// Reserve floor in `[0, 1]`, `<= max_reserve`.
    pub min_reserve: f64,
    /// Reserve ceiling in `[0, 1]`.
    pub max_reserve: f64,
    /// Cold-start utilization/ms assumed for adaptive reserve (`>= 0`).
    pub initial_burn_rate: f64,
    /// Starting learned concurrency cap within `[min_conc_cap, max_conc_cap]`.
    pub initial_conc_cap: f64,
    /// Floor on learned concurrency cap (`> 0`, `<= max_conc_cap`).
    pub min_conc_cap: f64,
    /// Ceiling on learned concurrency cap (`> 0`).
    pub max_conc_cap: f64,
    /// AIMD throttle backoff EWMA weight in `(0, 1]`.
    pub conc_backoff: f64,
    /// AIMD throttle backoff target fraction in `(0, 1]`.
    pub conc_backoff_to: f64,
    /// AIMD success growth EWMA weight in `(0, 1]`.
    pub conc_growth: f64,
    /// Upper bound on burn-down multiplier (`>= 1`).
    pub max_burn_boost: f64,
    /// Placement scoring strategy (`burndown` or `pressure`).
    pub scoring: AdaptiveScoring,
    /// Scale pressure placement score by remaining 5-hour headroom.
    pub pressure_five_hour: bool,
    /// Soft margin below 5-hour cap/1.0 in `[0, 1]` keeping new placements off.
    pub five_hour_soft_margin: f64,
}

impl Default for AdaptiveConfig {
    fn default() -> AdaptiveConfig {
        AdaptiveConfig {
            max_sample_age_ms: DEFAULT_MAX_SAMPLE_AGE_MS,
            lookahead_ms: DEFAULT_LOOKAHEAD_MS,
            burn_window_ms: DEFAULT_BURN_WINDOW_MS,
            burn_alpha: DEFAULT_BURN_ALPHA,
            min_reserve: DEFAULT_MIN_RESERVE,
            max_reserve: DEFAULT_MAX_RESERVE,
            initial_burn_rate: DEFAULT_INITIAL_BURN_RATE,
            initial_conc_cap: DEFAULT_INITIAL_CONC_CAP,
            min_conc_cap: DEFAULT_MIN_CONC_CAP,
            max_conc_cap: DEFAULT_MAX_CONC_CAP,
            conc_backoff: DEFAULT_CONC_BACKOFF,
            conc_backoff_to: DEFAULT_CONC_BACKOFF_TO,
            conc_growth: DEFAULT_CONC_GROWTH,
            max_burn_boost: DEFAULT_MAX_BURN_BOOST,
            scoring: AdaptiveScoring::Burndown,
            pressure_five_hour: false,
            five_hour_soft_margin: 0.0,
        }
    }
}

impl PartialEq for AdaptiveConfig {
    fn eq(&self, other: &Self) -> bool {
        self.max_sample_age_ms == other.max_sample_age_ms
            && self.lookahead_ms == other.lookahead_ms
            && self.burn_window_ms == other.burn_window_ms
            && self.burn_alpha.to_bits() == other.burn_alpha.to_bits()
            && self.min_reserve.to_bits() == other.min_reserve.to_bits()
            && self.max_reserve.to_bits() == other.max_reserve.to_bits()
            && self.initial_burn_rate.to_bits() == other.initial_burn_rate.to_bits()
            && self.initial_conc_cap.to_bits() == other.initial_conc_cap.to_bits()
            && self.min_conc_cap.to_bits() == other.min_conc_cap.to_bits()
            && self.max_conc_cap.to_bits() == other.max_conc_cap.to_bits()
            && self.conc_backoff.to_bits() == other.conc_backoff.to_bits()
            && self.conc_backoff_to.to_bits() == other.conc_backoff_to.to_bits()
            && self.conc_growth.to_bits() == other.conc_growth.to_bits()
            && self.max_burn_boost.to_bits() == other.max_burn_boost.to_bits()
            && self.scoring == other.scoring
            && self.pressure_five_hour == other.pressure_five_hour
            && self.five_hour_soft_margin.to_bits() == other.five_hour_soft_margin.to_bits()
    }
}

impl Eq for AdaptiveConfig {}

impl AdaptiveConfig {
    /// Validates all 17 adaptive distribution keys.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidAdaptiveConfig`] describing the first violated constraint.
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_positive()?;
        self.validate_fractions()?;
        self.validate_bounds()
    }

    fn validate_positive(&self) -> Result<(), Error> {
        for (ok, msg) in [
            (self.max_sample_age_ms > 0, "max_sample_age_ms must be > 0"),
            (self.lookahead_ms > 0, "lookahead_ms must be > 0"),
            (self.burn_window_ms > 0, "burn_window_ms must be > 0"),
            (
                self.initial_conc_cap.is_finite() && self.initial_conc_cap > 0.0,
                "initial_conc_cap must be > 0",
            ),
            (
                self.min_conc_cap.is_finite() && self.min_conc_cap > 0.0,
                "min_conc_cap must be > 0",
            ),
            (
                self.max_conc_cap.is_finite() && self.max_conc_cap > 0.0,
                "max_conc_cap must be > 0",
            ),
        ] {
            if !ok {
                return Err(Error::InvalidAdaptiveConfig(msg));
            }
        }
        Ok(())
    }

    fn validate_fractions(&self) -> Result<(), Error> {
        let is_alpha = |v: f64| v.is_finite() && v > 0.0 && v <= 1.0;
        let is_unit = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        for (ok, msg) in [
            (is_alpha(self.burn_alpha), "burn_alpha must be in (0, 1]"),
            (
                is_alpha(self.conc_backoff),
                "conc_backoff must be in (0, 1]",
            ),
            (
                is_alpha(self.conc_backoff_to),
                "conc_backoff_to must be in (0, 1]",
            ),
            (is_alpha(self.conc_growth), "conc_growth must be in (0, 1]"),
            (is_unit(self.min_reserve), "min_reserve must be in [0, 1]"),
            (is_unit(self.max_reserve), "max_reserve must be in [0, 1]"),
            (
                is_unit(self.five_hour_soft_margin),
                "five_hour_soft_margin must be in [0, 1]",
            ),
        ] {
            if !ok {
                return Err(Error::InvalidAdaptiveConfig(msg));
            }
        }
        Ok(())
    }

    fn validate_bounds(&self) -> Result<(), Error> {
        for (ok, msg) in [
            (
                self.min_reserve <= self.max_reserve,
                "min_reserve must not exceed max_reserve",
            ),
            (
                self.initial_burn_rate.is_finite() && self.initial_burn_rate >= 0.0,
                "initial_burn_rate must be >= 0",
            ),
            (
                self.min_conc_cap <= self.max_conc_cap,
                "min_conc_cap must not exceed max_conc_cap",
            ),
            (
                self.initial_conc_cap >= self.min_conc_cap
                    && self.initial_conc_cap <= self.max_conc_cap,
                "initial_conc_cap must lie within [min_conc_cap, max_conc_cap]",
            ),
            (
                self.max_burn_boost.is_finite() && self.max_burn_boost >= 1.0,
                "max_burn_boost must be >= 1",
            ),
        ] {
            if !ok {
                return Err(Error::InvalidAdaptiveConfig(msg));
            }
        }
        Ok(())
    }

    /// Extracts the 7 burn-rate learner parameters.
    #[must_use]
    pub fn burn_rate_config(&self) -> BurnRateConfig {
        BurnRateConfig {
            max_sample_age_ms: self.max_sample_age_ms,
            burn_window_ms: self.burn_window_ms,
            burn_alpha: self.burn_alpha,
            lookahead_ms: self.lookahead_ms,
            min_reserve: self.min_reserve,
            max_reserve: self.max_reserve,
            initial_burn_rate: self.initial_burn_rate,
        }
    }
}

/// Additive-increase, multiplicative-decrease (AIMD) concurrency cap learner.
#[derive(Debug, Clone)]
pub struct ConcurrencyLearner {
    config: AdaptiveConfig,
    caps: BTreeMap<AccountId, f64>,
}

impl Default for ConcurrencyLearner {
    fn default() -> ConcurrencyLearner {
        ConcurrencyLearner::new(AdaptiveConfig::default())
    }
}

impl PartialEq for ConcurrencyLearner {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
            && self.caps.len() == other.caps.len()
            && self
                .caps
                .iter()
                .zip(other.caps.iter())
                .all(|((k1, v1), (k2, v2))| k1 == k2 && v1.to_bits() == v2.to_bits())
    }
}

impl Eq for ConcurrencyLearner {}

impl ConcurrencyLearner {
    /// Creates an empty learner with `config`.
    #[must_use]
    pub fn new(config: AdaptiveConfig) -> ConcurrencyLearner {
        ConcurrencyLearner {
            config,
            caps: BTreeMap::new(),
        }
    }

    /// Current concurrency cap for `account`, falling back to `initial_conc_cap`.
    #[must_use]
    pub fn cap(&self, account: AccountId) -> f64 {
        self.caps
            .get(&account)
            .copied()
            .unwrap_or(self.config.initial_conc_cap)
    }

    /// Learned concurrency cap if one has been recorded, else `None`.
    #[must_use]
    pub fn learned_cap(&self, account: AccountId) -> Option<f64> {
        self.caps.get(&account).copied()
    }

    /// Backs off the concurrency cap after a throttle at `load`, never moving upward.
    ///
    /// Returns the updated cap when `load` is finite and positive.
    pub fn note_throttled(&mut self, account: AccountId, load: f64) -> Option<f64> {
        if !load.is_finite() || load <= 0.0 {
            return None;
        }
        let cap = self.cap(account);
        let target = load * self.config.conc_backoff_to;
        let ewma = cap * (1.0 - self.config.conc_backoff) + target * self.config.conc_backoff;
        let next = cap
            .min(ewma)
            .clamp(self.config.min_conc_cap, self.config.max_conc_cap);
        self.caps.insert(account, next);
        Some(next)
    }

    /// Grows the concurrency cap after a clean completion at `load >= cap`.
    ///
    /// Returns the updated cap when growth occurs.
    pub fn note_success(&mut self, account: AccountId, load: f64) -> Option<f64> {
        if !load.is_finite() || load <= 0.0 {
            return None;
        }
        let cap = self.cap(account);
        if load < cap {
            return None;
        }
        let ewma = cap * (1.0 - self.config.conc_growth) + (load + 1.0) * self.config.conc_growth;
        let next = ewma.clamp(self.config.min_conc_cap, self.config.max_conc_cap);
        self.caps.insert(account, next);
        Some(next)
    }

    /// Drops `account`'s learned cap.
    pub fn forget(&mut self, account: AccountId) {
        self.caps.remove(&account);
    }

    /// Restores a persisted cap for `account`, clamped to `[min, max]`.
    pub fn restore(&mut self, account: AccountId, cap: f64) {
        if !cap.is_finite() {
            return;
        }
        let clamped = cap.clamp(self.config.min_conc_cap, self.config.max_conc_cap);
        self.caps.insert(account, clamped);
    }

    /// Exports all learned caps for persistence.
    #[must_use]
    pub fn export_all(&self) -> Vec<(AccountId, f64)> {
        self.caps.iter().map(|(&id, &cap)| (id, cap)).collect()
    }
}

/// Inputs to [`score_candidate`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreInput {
    /// Governing weekly window utilization, or `None` when unknown.
    pub utilization: Option<f64>,
    /// Account's own switch threshold for the requested bucket.
    pub threshold: f64,
    /// Relative plan capacity weight when all competing accounts have one.
    pub capacity: Option<f64>,
    /// Adaptive taper reserve fraction.
    pub reserve: f64,
    /// `active_sessions + in_flight`.
    pub load: f64,
    /// Learned concurrency cap.
    pub conc_cap: f64,
    /// Largest `remaining` among competing candidates.
    pub max_remaining: f64,
    /// Expiry placement pressure (read only under `AdaptiveScoring::Pressure`).
    pub pressure: Option<f64>,
    /// 5-hour headroom scaling factor (read only under `Pressure` + `pressure_five_hour`).
    pub five_hour_factor: Option<f64>,
}

/// Breakdown of [`score_candidate`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreOutput {
    /// Combined score (higher wins).
    pub score: f64,
    /// Burn-down boost factor.
    pub burn: f64,
    /// Quadratic reserve taper in `[0, 1]`.
    pub taper: f64,
    /// Congestion / load attenuation factor.
    pub speed: f64,
    /// Headroom to threshold (or pressure under `Pressure`).
    pub head: f64,
    /// Plan-weighted remaining headroom.
    pub remaining: f64,
}

/// Scores one candidate account.
#[must_use]
pub fn score_candidate(
    input: &ScoreInput,
    config: &AdaptiveConfig,
    scoring: AdaptiveScoring,
) -> ScoreOutput {
    if scoring == AdaptiveScoring::Pressure {
        let p = input
            .pressure
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let speed = 1.0 / (1.0 + input.load.max(0.0));
        let factor = input
            .five_hour_factor
            .filter(|v| v.is_finite())
            .unwrap_or(1.0);
        return ScoreOutput {
            score: p * factor * speed,
            burn: 1.0,
            taper: 1.0,
            speed,
            head: p,
            remaining: p,
        };
    }

    let u = input.utilization.filter(|v| v.is_finite()).unwrap_or(0.0);
    let head = (input.threshold - u).max(0.0);
    let remaining = input.capacity.map_or(head, |cap| cap * head);
    let max_rem = input.max_remaining.max(0.0);
    let burn = if max_rem > 0.0 && remaining > 0.0 {
        config.max_burn_boost.min(max_rem / remaining)
    } else {
        config.max_burn_boost
    };
    let ratio = if input.reserve > 0.0 {
        (head / input.reserve).clamp(0.0, 1.0)
    } else if head > 0.0 {
        1.0
    } else {
        0.0
    };
    let taper = ratio * ratio;
    let conc_cap = if input.conc_cap > 0.0 {
        input.conc_cap
    } else {
        1.0
    };
    let speed = conc_cap / (conc_cap + input.load.max(0.0));
    ScoreOutput {
        score: burn * taper * speed,
        burn,
        taper,
        speed,
        head,
        remaining,
    }
}

/// Purpose of a least-loaded pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdaptivePurpose {
    /// Placing a new conversation or choosing the destination of a decided move.
    Placement,
    /// Deciding whether a pinned conversation moves at all (always burndown,
    /// ignores `five_hour_soft_margin`).
    Decision,
}

/// Tighter of the requested family weekly window and the shared weekly window.
pub(crate) fn adaptive_window(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> (String, Option<f64>, Option<Time>) {
    let requested = weekly_bucket_for(model, bucket_override);
    let req_key = bucket_key(requested);
    let q = &account.quota;
    let mut windows: Vec<(String, f64, Option<Time>)> = Vec::with_capacity(2);
    let push_win = |list: &mut Vec<(String, f64, Option<Time>)>,
                    key: String,
                    u: Option<f64>,
                    r: Option<Time>| {
        if let Some(val) = u.filter(|v| v.is_finite()) {
            list.push((key, val, r));
        }
    };
    match requested {
        Bucket::Fable => {
            push_win(
                &mut windows,
                req_key.to_owned(),
                q.fable.used().map(crate::quota::Used::value),
                q.fable.resets_at,
            );
            push_win(
                &mut windows,
                "unified7d".to_owned(),
                q.weekly.used().map(crate::quota::Used::value),
                q.weekly.resets_at,
            );
        }
        Bucket::Sonnet => {
            push_win(
                &mut windows,
                req_key.to_owned(),
                q.sonnet.used().map(crate::quota::Used::value),
                q.sonnet.resets_at,
            );
            push_win(
                &mut windows,
                "unified7d".to_owned(),
                q.weekly.used().map(crate::quota::Used::value),
                q.weekly.resets_at,
            );
        }
        Bucket::Weekly | Bucket::FiveHour | Bucket::Tokens | Bucket::Requests => {
            push_win(
                &mut windows,
                "unified7d".to_owned(),
                q.weekly.used().map(crate::quota::Used::value),
                q.weekly.resets_at,
            );
            if let Some(scoped) = scoped_weekly_for(q, model) {
                let key = format!("scoped:{}", scoped.family().as_str());
                push_win(
                    &mut windows,
                    key,
                    scoped.used().map(crate::quota::Used::value),
                    scoped.resets_at(),
                );
            }
        }
    }
    if windows.is_empty() {
        return (req_key.to_owned(), None, None);
    }
    windows.sort_by(|a, b| {
        b.1.total_cmp(&a.1).then_with(|| {
            let ra = a.2.map_or(i64::MAX, Time::as_millis);
            let rb = b.2.map_or(i64::MAX, Time::as_millis);
            ra.cmp(&rb)
        })
    });
    let (bucket, u, reset) = windows.remove(0);
    (bucket, Some(u), reset)
}

/// One account's adaptive scoring snapshot, for `GET /v1/server` and TUI/CLI
/// display.
#[derive(Debug, Clone, PartialEq)]
pub struct AdaptiveStatRow {
    /// Account ID.
    pub account: AccountId,
    /// Provider.
    pub provider: Provider,
    /// Requested weekly bucket key.
    pub bucket: String,
    /// Tighter governing window key used for the score.
    pub window: String,
    /// Whether this account is in the competing top-priority tier.
    pub competing: bool,
    /// Active conversations pinned to this account.
    pub sessions: u32,
    /// In-flight requests on this account.
    pub in_flight: u32,
    /// Window utilization, if known.
    pub utilization: Option<f64>,
    /// Headroom remaining under this account's switch threshold.
    pub headroom: f64,
    /// Switch threshold in force for this account and bucket.
    pub threshold: f64,
    /// Relative subscription plan weight, if mapped.
    pub plan_weight: Option<u32>,
    /// Adaptive taper reserve fraction.
    pub reserve: f64,
    /// Current learned concurrency cap.
    pub conc_cap: f64,
    /// Active scoring strategy.
    pub scoring: AdaptiveScoring,
    /// Placement pressure (set when `scoring == Pressure`).
    pub placement_pressure: Option<f64>,
    /// 5-hour scaling factor (set when `scoring == Pressure && pressure_five_hour`).
    pub five_hour_factor: Option<f64>,
    /// Raw candidate score.
    pub score: f64,
    /// Normalized share (`score / total_score`), or `None` when total is `<= 0`.
    pub weight: Option<f64>,
    /// Whether this account would win the next placement.
    pub next: bool,
}

/// Computes per-account adaptive scoring rows for `provider` (or every provider
/// present in `pool` when `provider` is `None`).
#[must_use]
pub fn adaptive_stats(
    pool: &Pool,
    provider: Option<Provider>,
    model: Option<&Model>,
    now: Time,
) -> Vec<AdaptiveStatRow> {
    if pool.settings.distribute() != DistributionMode::Adaptive {
        return Vec::new();
    }
    let providers: Vec<Provider> = match provider {
        Some(p) => vec![p],
        None => Provider::ALL
            .iter()
            .copied()
            .filter(|p| pool.accounts.iter().any(|a| a.provider == *p))
            .collect(),
    };
    let mut rows = Vec::new();
    for p in providers {
        rows.extend(adaptive_stats_for_provider(pool, p, model, now));
    }
    rows
}

fn adaptive_stats_for_provider(
    pool: &Pool,
    provider: Provider,
    model: Option<&Model>,
    now: Time,
) -> Vec<AdaptiveStatRow> {
    let reported: Vec<&Account> = pool
        .accounts
        .iter()
        .filter(|a| a.provider == provider)
        .collect();
    if reported.is_empty() {
        return Vec::new();
    }
    let bucket = weekly_bucket_for(model, None);
    let cfg = pool.settings.adaptive();
    let available: Vec<&Account> = reported
        .iter()
        .copied()
        .filter(|a| reason(pool, a, model, None, now).is_none())
        .collect();
    let soft_held = five_hour_soft_held(pool, &available, now);
    let after_soft: Vec<&Account> = available
        .into_iter()
        .filter(|a| !soft_held.contains(&a.id))
        .collect();
    let banded = top_pressure_band(pool, after_soft, model, None, now);
    let top_priority = banded.iter().map(|a| a.priority).min().unwrap_or(0);
    let in_tier: Vec<AccountId> = banded
        .iter()
        .filter(|a| a.priority == top_priority)
        .map(|a| a.id)
        .collect();
    let use_plan_weights = !in_tier.is_empty()
        && in_tier.iter().all(|id| {
            pool.account(*id)
                .and_then(Account::plan_weight)
                .is_some_and(|w| w > 0)
        });

    let mut rows: Vec<(AdaptiveStatRow, f64)> = reported
        .iter()
        .map(|a| build_stat_row(pool, a, bucket, model, &in_tier, use_plan_weights, now))
        .collect();
    let max_remaining = rows
        .iter()
        .filter(|(r, _)| r.competing)
        .map(|(_, rem)| *rem)
        .fold(0.0_f64, f64::max);

    let mut total = 0.0_f64;
    let mut best_id: Option<AccountId> = None;
    let mut best_score = f64::NEG_INFINITY;
    let mut best_reset = i64::MAX;
    for (row, _) in &mut rows {
        if !row.competing {
            row.score = 0.0;
            continue;
        }
        let out = score_candidate(
            &ScoreInput {
                utilization: row.utilization,
                threshold: row.threshold,
                capacity: use_plan_weights
                    .then(|| row.plan_weight.map(f64::from))
                    .flatten(),
                reserve: row.reserve,
                load: f64::from(row.sessions.saturating_add(row.in_flight)),
                conc_cap: row.conc_cap,
                max_remaining,
                pressure: row.placement_pressure,
                five_hour_factor: row.five_hour_factor,
            },
            cfg,
            cfg.scoring,
        );
        row.score = out.score;
        total += out.score;
        let reset = pool
            .account(row.account)
            .and_then(|a| {
                crate::quota::apply_deadline(a, governing_window(a, model, None).reset_at, now)
            })
            .map_or(i64::MIN, Time::as_millis);
        if out.score > best_score || (out.score == best_score && reset < best_reset) {
            best_score = out.score;
            best_reset = reset;
            best_id = Some(row.account);
        }
    }
    rows.into_iter()
        .map(|(mut row, _)| {
            row.weight = (total > 0.0).then_some(row.score / total);
            row.next = row.competing && best_score > 0.0 && best_id == Some(row.account);
            row
        })
        .collect()
}

fn build_stat_row(
    pool: &Pool,
    account: &Account,
    bucket: Bucket,
    model: Option<&Model>,
    in_tier: &[AccountId],
    use_plan_weights: bool,
    now: Time,
) -> (AdaptiveStatRow, f64) {
    let cfg = pool.settings.adaptive();
    let (win_key, utilization, _) = adaptive_window(account, model, None);
    let u = utilization.filter(|v| v.is_finite()).unwrap_or(0.0);
    let thresh = threshold(pool.settings.thresholds(), account, bucket).value();
    let head = (thresh - u).max(0.0);
    let plan_weight = account.plan_weight();
    let remaining = if use_plan_weights {
        plan_weight.map_or(head, |w| f64::from(w) * head)
    } else {
        head
    };
    let by_pressure = cfg.scoring == AdaptiveScoring::Pressure;
    let row = AdaptiveStatRow {
        account: account.id,
        provider: account.provider,
        bucket: bucket_key(bucket).to_owned(),
        window: win_key.clone(),
        competing: in_tier.contains(&account.id),
        sessions: pool.conversations.active_count_for(account.id, now),
        in_flight: account.pace.waiting,
        utilization: utilization.filter(|v| v.is_finite()),
        headroom: head,
        threshold: thresh,
        plan_weight,
        reserve: pool.burn_rates.reserve(account.id, &win_key),
        conc_cap: pool.concurrency.cap(account.id),
        scoring: cfg.scoring,
        placement_pressure: by_pressure.then(|| placement_pressure(account, model, None, now)),
        five_hour_factor: (by_pressure && cfg.pressure_five_hour)
            .then(|| five_hour_factor(pool, account, now)),
        score: 0.0,
        weight: None,
        next: false,
    };
    (row, remaining)
}
