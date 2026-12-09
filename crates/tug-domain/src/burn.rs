//! Per-account, per-bucket exponentially weighted moving average (EWMA) burn-rate learner.
//!
//! Runs in every distribution mode so per-window forecasts
//! ([`crate::forecast_window`]) read observed rates without changing routing
//! decisions until adaptive distribution is enabled.

use std::collections::BTreeMap;

use crate::id::AccountId;
use crate::time::Time;

/// Default burn-rate measurement window.
pub const DEFAULT_BURN_WINDOW_MS: i64 = 5 * 60_000;
/// Default maximum age between consecutive samples before rebaselining.
pub const DEFAULT_MAX_SAMPLE_AGE_MS: i64 = 15 * 60_000;
/// Default EWMA smoothing factor.
pub const DEFAULT_BURN_ALPHA: f64 = 0.3;
/// Default projection lookahead for adaptive reserves.
pub const DEFAULT_LOOKAHEAD_MS: i64 = 30 * 60_000;
/// Default minimum adaptive reserve.
pub const DEFAULT_MIN_RESERVE: f64 = 0.01;
/// Default maximum adaptive reserve.
pub const DEFAULT_MAX_RESERVE: f64 = 0.20;
/// Default cold-start burn rate (`0.05 / 3_600_000` utilization/ms, ~5%/hr).
pub const DEFAULT_INITIAL_BURN_RATE: f64 = 0.05 / 3_600_000.0;

/// Tunable parameters of [`BurnRateLearner`].
#[derive(Debug, Clone, Copy)]
pub struct BurnRateConfig {
    /// Maximum gap between readings before continuity breaks (ms).
    pub max_sample_age_ms: i64,
    /// Wall-clock interval one EWMA sample spans (ms).
    pub burn_window_ms: i64,
    /// EWMA weight of each new sample (`0 < alpha <= 1`).
    pub burn_alpha: f64,
    /// Lookahead horizon for [`BurnRateLearner::reserve`] (ms).
    pub lookahead_ms: i64,
    /// Floor on [`BurnRateLearner::reserve`].
    pub min_reserve: f64,
    /// Ceiling on [`BurnRateLearner::reserve`].
    pub max_reserve: f64,
    /// Cold-start utilization/ms used only by adaptive reserves (never by
    /// forecast readouts).
    pub initial_burn_rate: f64,
}

impl PartialEq for BurnRateConfig {
    fn eq(&self, other: &Self) -> bool {
        self.max_sample_age_ms == other.max_sample_age_ms
            && self.burn_window_ms == other.burn_window_ms
            && self.burn_alpha.to_bits() == other.burn_alpha.to_bits()
            && self.lookahead_ms == other.lookahead_ms
            && self.min_reserve.to_bits() == other.min_reserve.to_bits()
            && self.max_reserve.to_bits() == other.max_reserve.to_bits()
            && self.initial_burn_rate.to_bits() == other.initial_burn_rate.to_bits()
    }
}

impl Eq for BurnRateConfig {}

impl Default for BurnRateConfig {
    fn default() -> BurnRateConfig {
        BurnRateConfig {
            max_sample_age_ms: DEFAULT_MAX_SAMPLE_AGE_MS,
            burn_window_ms: DEFAULT_BURN_WINDOW_MS,
            burn_alpha: DEFAULT_BURN_ALPHA,
            lookahead_ms: DEFAULT_LOOKAHEAD_MS,
            min_reserve: DEFAULT_MIN_RESERVE,
            max_reserve: DEFAULT_MAX_RESERVE,
            initial_burn_rate: DEFAULT_INITIAL_BURN_RATE,
        }
    }
}

/// Persisted EWMA state for one `(account, bucket)` slot.
#[derive(Debug, Clone, Copy, Default)]
pub struct BurnRateSlot {
    /// Learned EWMA utilization per millisecond, or `None` before the first
    /// full burn window completes.
    pub burn_rate: Option<f64>,
    /// Most recent observed utilization.
    pub last_u: Option<f64>,
    /// Timestamp of `last_u`.
    pub last_at: Option<Time>,
    /// Utilization at the start of the open measurement window.
    pub burn_anchor_u: Option<f64>,
    /// Timestamp when the open measurement window started.
    pub burn_anchor_at: Option<Time>,
}

fn opt_f64_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.to_bits() == y.to_bits(),
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

impl PartialEq for BurnRateSlot {
    fn eq(&self, other: &Self) -> bool {
        opt_f64_eq(self.burn_rate, other.burn_rate)
            && opt_f64_eq(self.last_u, other.last_u)
            && self.last_at == other.last_at
            && opt_f64_eq(self.burn_anchor_u, other.burn_anchor_u)
            && self.burn_anchor_at == other.burn_anchor_at
    }
}

impl Eq for BurnRateSlot {}

/// Learns each account and weekly bucket's utilization burn rate (per ms)
/// across fresh readings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurnRateLearner {
    config: BurnRateConfig,
    slots: BTreeMap<(AccountId, String), BurnRateSlot>,
}

impl Default for BurnRateLearner {
    fn default() -> BurnRateLearner {
        BurnRateLearner::new(BurnRateConfig::default())
    }
}

impl BurnRateLearner {
    /// Creates an empty learner with `config`.
    #[must_use]
    pub fn new(config: BurnRateConfig) -> BurnRateLearner {
        BurnRateLearner {
            config,
            slots: BTreeMap::new(),
        }
    }

    /// Updates `config` while keeping learned slots intact.
    pub fn set_config(&mut self, config: BurnRateConfig) {
        self.config = config;
    }

    /// Records a fresh utilization reading for `(account, bucket)` at `now`,
    /// returning the updated slot when accepted.
    pub fn observe(
        &mut self,
        account: AccountId,
        bucket: &str,
        utilization: f64,
        now: Time,
    ) -> Option<BurnRateSlot> {
        if !utilization.is_finite() {
            return None;
        }
        let slot = self.slots.entry((account, bucket.to_owned())).or_default();
        observe_slot(slot, self.config, utilization, now);
        Some(*slot)
    }

    /// Learned utilization per ms, falling back to `config.initial_burn_rate`.
    #[must_use]
    pub fn burn_rate(&self, account: AccountId, bucket: &str) -> f64 {
        self.learned_rate(account, bucket)
            .unwrap_or(self.config.initial_burn_rate)
    }

    /// Learned utilization per ms, or `None` before any window has completed.
    #[must_use]
    pub fn learned_rate(&self, account: AccountId, bucket: &str) -> Option<f64> {
        self.slots
            .get(&(account, bucket.to_owned()))
            .and_then(|s| s.burn_rate)
            .filter(|r| r.is_finite())
    }

    /// When the learner last saw a fresh reading for `(account, bucket)`.
    #[must_use]
    pub fn last_reading_at(&self, account: AccountId, bucket: &str) -> Option<Time> {
        self.slots
            .get(&(account, bucket.to_owned()))
            .and_then(|s| s.last_at)
    }

    /// Adaptive taper headroom for `(account, bucket)` clamped to
    /// `[min_reserve, max_reserve]`.
    #[must_use]
    pub fn reserve(&self, account: AccountId, bucket: &str) -> f64 {
        let projected = self.burn_rate(account, bucket) * (self.config.lookahead_ms as f64);
        projected.clamp(self.config.min_reserve, self.config.max_reserve)
    }

    /// Drops every slot belonging to `account`.
    pub fn forget(&mut self, account: AccountId) {
        self.slots.retain(|(id, _), _| *id != account);
    }

    /// Exports all slots for `account` for persistence.
    #[must_use]
    pub fn export_account(&self, account: AccountId) -> Vec<(String, BurnRateSlot)> {
        self.slots
            .iter()
            .filter(|((id, _), _)| *id == account)
            .map(|((_, bucket), slot)| (bucket.clone(), *slot))
            .collect()
    }

    /// Restores one persisted slot, clamping future timestamps to `now`.
    pub fn restore_slot(
        &mut self,
        account: AccountId,
        bucket: String,
        slot: BurnRateSlot,
        now: Time,
    ) {
        if bucket.is_empty() {
            return;
        }
        let clamp_time = |t: Option<Time>| t.map(|v| if v > now { now } else { v });
        let clean_num = |v: Option<f64>| v.filter(|x| x.is_finite());
        let restored = BurnRateSlot {
            burn_rate: clean_num(slot.burn_rate),
            last_u: clean_num(slot.last_u),
            last_at: clamp_time(slot.last_at),
            burn_anchor_u: clean_num(slot.burn_anchor_u),
            burn_anchor_at: clamp_time(slot.burn_anchor_at),
        };
        self.slots.insert((account, bucket), restored);
    }
}

fn observe_slot(slot: &mut BurnRateSlot, config: BurnRateConfig, utilization: f64, now: Time) {
    let Some(last_u) = slot.last_u else {
        rebaseline(slot, utilization, now, true);
        return;
    };
    let Some(last_at) = slot.last_at else {
        rebaseline(slot, utilization, now, true);
        return;
    };
    let delta_u = utilization - last_u;
    let elapsed = now.as_millis() - last_at.as_millis();
    if delta_u < 0.0 || elapsed > config.max_sample_age_ms {
        rebaseline(slot, utilization, now, true);
        return;
    }
    if let (Some(anchor_u), Some(anchor_at)) = (slot.burn_anchor_u, slot.burn_anchor_at) {
        let burn_elapsed = now.as_millis() - anchor_at.as_millis();
        if burn_elapsed >= config.burn_window_ms {
            let moved = utilization - anchor_u;
            if moved >= 0.0 {
                let sample = moved / (burn_elapsed as f64);
                slot.burn_rate = Some(match slot.burn_rate {
                    Some(prev) => prev * (1.0 - config.burn_alpha) + sample * config.burn_alpha,
                    None => sample,
                });
            }
            slot.burn_anchor_u = Some(utilization);
            slot.burn_anchor_at = Some(now);
        }
    }
    rebaseline(slot, utilization, now, false);
}

fn rebaseline(slot: &mut BurnRateSlot, utilization: f64, now: Time, restart: bool) {
    slot.last_u = Some(utilization);
    slot.last_at = Some(now);
    if restart || slot.burn_anchor_at.is_none() {
        slot.burn_anchor_u = Some(utilization);
        slot.burn_anchor_at = Some(now);
    }
}
