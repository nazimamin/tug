//! Per-window burn-rate forecasts, fleet outage simulation, and week-ahead
//! fleet timelines.
//!
//! Completely pure: time and plan weights are supplied by the caller.

use std::collections::{BTreeMap, BTreeSet};

use crate::id::AccountId;
use crate::series::{QuotaSample, SAMPLE_INTERVAL_MS};
use crate::time::Time;

const MINUTE_MS: i64 = 60 * 1000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Weekly bucket period.
pub const WEEKLY_PERIOD_MS: i64 = 7 * DAY_MS;
/// 5-hour bucket period.
pub const FIVE_HOUR_PERIOD_MS: i64 = 5 * HOUR_MS;
/// How far ahead per-window and fleet outage projections reach.
pub const FORECAST_HORIZON_MS: i64 = 14 * DAY_MS;
/// Minimum series span before fleet forecasts answer.
pub const MIN_HISTORY_MS: i64 = 48 * HOUR_MS;
/// Trailing window for the flat 5-hour rate.
pub const FIVE_HOUR_RATE_WINDOW_MS: i64 = 6 * HOUR_MS;
/// Maximum gap between samples treated as covered.
pub const MAX_SAMPLE_GAP_MS: i64 = 2 * SAMPLE_INTERVAL_MS;
/// Minimum covered time inside the weekly window.
pub const MIN_WEEKLY_COVERAGE_MS: i64 = 6 * HOUR_MS;
/// Minimum covered time inside the 5-hour window.
pub const MIN_FIVE_HOUR_COVERAGE_MS: i64 = HOUR_MS;
/// Coverage of the last 7 days required to use the full 7-day weekly window
/// instead of 24 hours.
pub const MIN_WEEK_WINDOW_COVERAGE_MS: i64 = 6 * DAY_MS;
/// Week-ahead timeline horizon.
pub const TIMELINE_MS: i64 = WEEKLY_PERIOD_MS;
/// Load multiplier for the busier timeline scenario.
pub const BUSIER_LOAD_FACTOR: f64 = 1.25;

const MAX_SIMULATION_STEPS: usize = 100_000;
const SNAP_EPSILON: f64 = 1e-9;

/// Input to [`forecast_window`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowForecastInput {
    /// Current utilization (`0.0..=1.0+`), or `None` when unknown.
    pub utilization: Option<f64>,
    /// Account's switch threshold for this bucket.
    pub threshold: f64,
    /// Learned burn rate in utilization/ms (never cold-start fallback).
    pub rate_per_ms: Option<f64>,
    /// Window reset timestamp, if known.
    pub resets_at: Option<Time>,
    /// Timestamp when `utilization` was read, if known.
    pub seen_at: Option<Time>,
    /// Current clock time.
    pub now: Time,
}

/// Forecast readout for one weekly window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowForecast {
    /// Learned burn rate per hour (`rate_per_ms * 3_600_000`), or `None`.
    pub rate_per_hour: Option<f64>,
    /// Effective switch threshold for this window.
    pub threshold: f64,
    /// Projected time utilization reaches `threshold` (within 14d), or `None`.
    pub reaches_threshold_at: Option<Time>,
    /// Future window reset timestamp (`> now`), or `None`.
    pub resets_at: Option<Time>,
}

/// Projects when one weekly window will reach its switch threshold from its
/// learned burn rate.
#[must_use]
pub fn forecast_window(input: WindowForecastInput) -> WindowForecast {
    let reset = input.resets_at.filter(|&r| r > input.now);
    let rate = input.rate_per_ms.filter(|&r| r.is_finite() && r >= 0.0);
    let mut out = WindowForecast {
        rate_per_hour: rate.map(|r| r * (HOUR_MS as f64)),
        threshold: input.threshold,
        reaches_threshold_at: None,
        resets_at: reset,
    };
    let Some(rate) = rate.filter(|&r| r > 0.0) else {
        return out;
    };
    let Some(util) = input.utilization.filter(|u| u.is_finite()) else {
        return out;
    };
    if !input.threshold.is_finite() || input.resets_at.is_some_and(|r| r <= input.now) {
        return out;
    }
    let left = input.threshold - util;
    if left <= 0.0 {
        return out;
    }
    let from = input
        .seen_at
        .filter(|&s| s <= input.now)
        .unwrap_or(input.now);
    let at_f = (from.as_millis() as f64) + left / rate;
    if !at_f.is_finite() {
        return out;
    }
    let at_ms = at_f.round();
    if at_ms - (input.now.as_millis() as f64) > (FORECAST_HORIZON_MS as f64) {
        return out;
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        out.reaches_threshold_at = Some(Time::from_millis(at_ms as i64));
    }
    out
}

/// One account fed into [`forecast_fleet`] and [`fleet_timeline`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FleetAccount {
    /// Account ID matching the quota-series map.
    pub id: AccountId,
    /// Current weekly utilization, if known.
    pub weekly: Option<f64>,
    /// Current weekly reset timestamp, if known.
    pub weekly_resets_at: Option<Time>,
    /// Current 5-hour utilization, if known.
    pub five_hour: Option<f64>,
    /// Current 5-hour reset timestamp, if known.
    pub five_hour_resets_at: Option<Time>,
    /// Plan size weight (`1`, `5`, `20`), or `None` if unmapped.
    pub weight: Option<u32>,
}

/// Switch thresholds for one account's weekly and 5-hour buckets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BucketThresholds {
    /// Weekly switch threshold.
    pub weekly: f64,
    /// 5-hour switch threshold.
    pub five_hour: f64,
}

impl Default for BucketThresholds {
    fn default() -> BucketThresholds {
        BucketThresholds {
            weekly: 1.0,
            five_hour: 1.0,
        }
    }
}

/// Which bucket binds the fleet when all accounts run out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundBy {
    /// At least half of the fleet is blocked on the weekly bucket.
    Weekly,
    /// Strictly more than half of the fleet is blocked on the 5-hour bucket.
    FiveHour,
}

/// Fleet-wide outage forecast.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FleetForecast {
    /// First instant every account is blocked (`now` if already out).
    pub all_out_at: Time,
    /// First instant after `all_out_at` that any account becomes usable again.
    pub first_back_at: Option<Time>,
    /// Bucket blocking the majority of the fleet at `all_out_at`.
    pub bound_by: BoundBy,
    /// Measured weekly burn rate in shares of an average account's week per day.
    pub rate_per_day: f64,
}

/// One state transition for an account on [`FleetTimeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccountTimelineState {
    /// Instant of the transition.
    pub at: Time,
    /// Whether the account is usable from `at` onward.
    pub usable: bool,
    /// Blocking bucket when `!usable` (`Weekly` takes precedence when both block).
    pub bucket: Option<BoundBy>,
}

/// A fleet-wide outage interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Outage {
    /// Start of the outage.
    pub from: Time,
    /// End of the outage, or `None` if still running at the timeline's end.
    pub to: Option<Time>,
}

/// Week-ahead fleet simulation timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetTimeline {
    /// Simulation start (`now`).
    pub from: Time,
    /// Simulation end (`now + 7d`).
    pub to: Time,
    /// Per-account state transitions keyed by account ID.
    pub accounts: BTreeMap<AccountId, Vec<AccountTimelineState>>,
    /// Intervals during which no account is usable.
    pub outages: Vec<Outage>,
}

/// Measured weekly and 5-hour fleet burn rates.
#[derive(Debug, Clone, PartialEq)]
pub struct MeasuredRates {
    /// Weighted weekly burn per millisecond.
    pub weekly_per_ms: f64,
    /// 24 smoothed UTC hour-of-day multipliers averaging 1.0.
    pub shape: [f64; 24],
    /// Weighted 5-hour burn per millisecond.
    pub five_hour_per_ms: f64,
}

#[derive(Debug, Clone, Copy)]
enum SeriesBucket {
    Weekly,
    FiveHour,
}

#[derive(Debug, Clone, Copy)]
struct SimAccount {
    id: AccountId,
    thresholds: BucketThresholds,
    weight: f64,
    weekly: f64,
    weekly_reset_at: Option<f64>,
    five_hour: f64,
    five_hour_reset_at: Option<f64>,
}

impl SimAccount {
    fn usable(&self) -> bool {
        self.weekly < self.thresholds.weekly && self.five_hour < self.thresholds.five_hour
    }
}

struct PreparedFleet {
    fleet: Vec<SimAccount>,
    rates: MeasuredRates,
    mean_weight: f64,
}

/// Disjoint covered time spans `[start, end]` where consecutive samples across
/// the fleet are at most [`MAX_SAMPLE_GAP_MS`] apart.
#[must_use]
pub fn covered_spans(series: &BTreeMap<AccountId, Vec<QuotaSample>>) -> Vec<(i64, i64)> {
    let mut times = BTreeSet::new();
    for samples in series.values() {
        for s in samples {
            times.insert(s.at.as_millis());
        }
    }
    let ordered: Vec<i64> = times.into_iter().collect();
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for pair in ordered.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b - a > MAX_SAMPLE_GAP_MS {
            continue;
        }
        if let Some(last) = spans.last_mut()
            && last.1 == a
        {
            last.1 = b;
        } else {
            spans.push((a, b));
        }
    }
    spans
}

fn covered_within(spans: &[(i64, i64)], from: i64, to: i64) -> i64 {
    let mut total = 0_i64;
    for &(a, b) in spans {
        let overlap = b.min(to) - a.max(from);
        if overlap > 0 {
            total = total.saturating_add(overlap);
        }
    }
    total
}

fn increase(
    prev_u: f64,
    prev_reset: Option<Time>,
    prev_t: i64,
    cur_u: f64,
    cur_reset: Option<Time>,
    cur_t: i64,
    period: i64,
) -> f64 {
    let new_window = match cur_reset {
        Some(cr) => cr.as_millis().saturating_sub(period) >= prev_t,
        None => prev_reset.is_some_and(|pr| pr.as_millis() < cur_t) && cur_u < prev_u,
    };
    if new_window {
        cur_u.max(0.0)
    } else {
        (cur_u - prev_u).max(0.0)
    }
}

fn utc_hour(ms: f64) -> usize {
    #[allow(clippy::cast_possible_truncation)]
    let h = ((ms / (HOUR_MS as f64)).floor() as i64).rem_euclid(24);
    usize::try_from(h).unwrap_or(0)
}

fn sample_bucket(sample: &QuotaSample, bucket: SeriesBucket) -> (Option<f64>, Option<Time>) {
    match bucket {
        SeriesBucket::Weekly => (sample.weekly, sample.weekly_resets_at),
        SeriesBucket::FiveHour => (sample.five_hour, sample.five_hour_resets_at),
    }
}

fn summed_increase(
    series: &BTreeMap<AccountId, Vec<QuotaSample>>,
    spans: &[(i64, i64)],
    bucket: SeriesBucket,
    start: i64,
    end: i64,
    weight_of: &dyn Fn(AccountId) -> f64,
    mut on_pair: Option<&mut dyn FnMut(f64, f64)>,
) -> f64 {
    let period = match bucket {
        SeriesBucket::Weekly => WEEKLY_PERIOD_MS,
        SeriesBucket::FiveHour => FIVE_HOUR_PERIOD_MS,
    };
    let mut total = 0.0_f64;
    for (&id, samples) in series {
        let weight = weight_of(id);
        let mut prev: Option<(i64, f64, Option<Time>)> = None;
        for cur in samples {
            let (Some(cur_u), cur_reset) = sample_bucket(cur, bucket) else {
                continue;
            };
            let cur_t = cur.at.as_millis();
            let last = prev;
            prev = Some((cur_t, cur_u, cur_reset));
            let Some((prev_t, prev_u, prev_reset)) = last else {
                continue;
            };
            if cur_t <= prev_t || cur_t <= start || prev_t >= end {
                continue;
            }
            let inc = increase(prev_u, prev_reset, prev_t, cur_u, cur_reset, cur_t, period);
            if inc <= 0.0 {
                continue;
            }
            let from = prev_t.max(start);
            let to = cur_t.min(end);
            let cov = covered_within(spans, from, to) as f64;
            let amount = weight * inc * cov / ((cur_t - prev_t) as f64);
            if amount <= 0.0 {
                continue;
            }
            total += amount;
            if let Some(cb) = on_pair.as_mut() {
                cb(amount, ((from + to) as f64) / 2.0);
            }
        }
    }
    total
}

/// Measures fleet weekly rate, smoothed 24h UTC shape, and flat 5h rate.
#[must_use]
pub fn measure_rates(
    series: &BTreeMap<AccountId, Vec<QuotaSample>>,
    now: Time,
    weight_of: &dyn Fn(AccountId) -> f64,
) -> Option<MeasuredRates> {
    let now_ms = now.as_millis();
    let spans = covered_spans(series);
    let week_cov = covered_within(&spans, now_ms - WEEKLY_PERIOD_MS, now_ms);
    let weekly_window = if week_cov >= MIN_WEEK_WINDOW_COVERAGE_MS {
        WEEKLY_PERIOD_MS
    } else {
        DAY_MS
    };
    let weekly_cov = if weekly_window == WEEKLY_PERIOD_MS {
        week_cov
    } else {
        covered_within(&spans, now_ms - DAY_MS, now_ms)
    };
    let five_hour_cov = covered_within(&spans, now_ms - FIVE_HOUR_RATE_WINDOW_MS, now_ms);
    if weekly_cov < MIN_WEEKLY_COVERAGE_MS || five_hour_cov < MIN_FIVE_HOUR_COVERAGE_MS {
        return None;
    }
    let mut hours = [0.0_f64; 24];
    let mut record_hour = |amount: f64, at: f64| {
        hours[utc_hour(at)] += amount;
    };
    let weekly_total = summed_increase(
        series,
        &spans,
        SeriesBucket::Weekly,
        now_ms - weekly_window,
        now_ms,
        weight_of,
        Some(&mut record_hour),
    );
    let weekly_per_ms = weekly_total / (weekly_cov as f64);
    let shape = smooth_shape(&hours, weekly_total);
    let five_hour_total = summed_increase(
        series,
        &spans,
        SeriesBucket::FiveHour,
        now_ms - FIVE_HOUR_RATE_WINDOW_MS,
        now_ms,
        weight_of,
        None,
    );
    let five_hour_per_ms = five_hour_total / (five_hour_cov as f64);
    Some(MeasuredRates {
        weekly_per_ms,
        shape,
        five_hour_per_ms,
    })
}

fn smooth_shape(hours: &[f64; 24], weekly_total: f64) -> [f64; 24] {
    if weekly_total <= 0.0 {
        return [1.0; 24];
    }
    let mut smooth = [0.0_f64; 24];
    let mut sum = 0.0_f64;
    for h in 0..24 {
        let v = (hours[(h + 23) % 24] + 2.0 * hours[h] + hours[(h + 1) % 24]) / 4.0;
        smooth[h] = v;
        sum += v;
    }
    let mean = sum / 24.0;
    if mean <= 0.0 {
        return [1.0; 24];
    }
    for v in &mut smooth {
        *v /= mean;
    }
    smooth
}

fn start_state(
    u: Option<f64>,
    reset: Option<Time>,
    period: i64,
    now_ms: f64,
) -> (f64, Option<f64>) {
    let mut util = u.filter(|v| v.is_finite()).unwrap_or(0.0);
    let mut at = reset.map(|r| r.as_millis() as f64);
    let period_f = period as f64;
    if let Some(r) = at
        && r <= now_ms
    {
        util = 0.0;
        let steps = ((now_ms - r + 1.0) / period_f).ceil();
        at = Some(r + steps * period_f);
    }
    (util, at)
}

fn latest_reading(
    current_u: Option<f64>,
    current_reset: Option<Time>,
    samples: &[QuotaSample],
    bucket: SeriesBucket,
) -> (Option<f64>, Option<Time>) {
    if current_u.is_some() {
        return (current_u, current_reset);
    }
    for sample in samples.iter().rev() {
        let (u, reset) = sample_bucket(sample, bucket);
        if u.is_some() {
            return (u, reset);
        }
    }
    (None, None)
}

fn prepare(
    series: &BTreeMap<AccountId, Vec<QuotaSample>>,
    accounts: &[FleetAccount],
    thresholds: &BTreeMap<AccountId, BucketThresholds>,
    now: Time,
) -> Option<PreparedFleet> {
    if accounts.is_empty() {
        return None;
    }
    let now_ms = now.as_millis();
    let earliest = series
        .values()
        .flat_map(|samples| samples.iter())
        .filter(|s| s.at <= now)
        .map(|s| s.at.as_millis())
        .min()?;
    if now_ms.saturating_sub(earliest) < MIN_HISTORY_MS {
        return None;
    }
    let weighted = accounts.iter().all(|a| a.weight.is_some_and(|w| w > 0));
    let weights: BTreeMap<AccountId, f64> = accounts
        .iter()
        .map(|a| {
            let w = if weighted {
                f64::from(a.weight.unwrap_or(1))
            } else {
                1.0
            };
            (a.id, w)
        })
        .collect();
    let mean_weight = weights.values().sum::<f64>() / (weights.len() as f64);
    let rates = measure_rates(series, now, &|id| {
        weights.get(&id).copied().unwrap_or(mean_weight)
    })?;
    let now_f = now_ms as f64;
    let fleet = accounts
        .iter()
        .map(|a| {
            let samples = series.get(&a.id).map_or(&[][..], Vec::as_slice);
            let account_thresholds = thresholds.get(&a.id).copied().unwrap_or_default();
            let (wu, wr) =
                latest_reading(a.weekly, a.weekly_resets_at, samples, SeriesBucket::Weekly);
            let (fu, fr) = latest_reading(
                a.five_hour,
                a.five_hour_resets_at,
                samples,
                SeriesBucket::FiveHour,
            );
            let (weekly, weekly_reset_at) = start_state(wu, wr, WEEKLY_PERIOD_MS, now_f);
            let (five_hour, five_hour_reset_at) = start_state(fu, fr, FIVE_HOUR_PERIOD_MS, now_f);
            let weight = weights.get(&a.id).copied().unwrap_or(1.0);
            SimAccount {
                id: a.id,
                thresholds: account_thresholds,
                weight,
                weekly,
                weekly_reset_at,
                five_hour,
                five_hour_reset_at,
            }
        })
        .collect();
    Some(PreparedFleet {
        fleet,
        rates,
        mean_weight,
    })
}

fn roll_resets(fleet: &mut [SimAccount], t: f64) {
    let wp = WEEKLY_PERIOD_MS as f64;
    let fp = FIVE_HOUR_PERIOD_MS as f64;
    for acc in fleet.iter_mut() {
        if let Some(reset_at) = acc.weekly_reset_at
            && reset_at <= t
        {
            acc.weekly = 0.0;
            acc.weekly_reset_at = Some(reset_at + ((t - reset_at + 1.0) / wp).ceil() * wp);
        }
        if let Some(reset_at) = acc.five_hour_reset_at
            && reset_at <= t
        {
            acc.five_hour = 0.0;
            acc.five_hour_reset_at = Some(reset_at + ((t - reset_at + 1.0) / fp).ceil() * fp);
        }
    }
}

fn next_boundary(fleet: &[SimAccount], t: f64, end: f64) -> f64 {
    let hour_f = HOUR_MS as f64;
    let mut next = (end + 1.0).min(((t / hour_f).floor() + 1.0) * hour_f);
    for acc in fleet {
        if let Some(reset_at) = acc.weekly_reset_at {
            next = next.min(reset_at);
        }
        if let Some(reset_at) = acc.five_hour_reset_at {
            next = next.min(reset_at);
        }
    }
    next
}

fn advance_open(
    fleet: &mut [SimAccount],
    rates: &MeasuredRates,
    t: f64,
    next: f64,
    load_factor: f64,
) -> f64 {
    let weekly_rate = rates.weekly_per_ms * rates.shape[utc_hour(t)] * load_factor;
    let five_hour_rate = rates.five_hour_per_ms * load_factor;
    let capacity: f64 = fleet
        .iter()
        .filter(|acc| acc.usable())
        .map(|acc| acc.weight)
        .sum();
    if capacity <= 0.0 {
        return next;
    }
    let weekly_pace = weekly_rate / capacity;
    let five_hour_pace = five_hour_rate / capacity;
    let mut dt = next - t;
    for acc in fleet.iter_mut().filter(|acc| acc.usable()) {
        if acc.weekly_reset_at.is_none() && weekly_pace > 0.0 {
            acc.weekly_reset_at = Some(t + WEEKLY_PERIOD_MS as f64);
        }
        if acc.five_hour_reset_at.is_none() && five_hour_pace > 0.0 {
            acc.five_hour_reset_at = Some(t + FIVE_HOUR_PERIOD_MS as f64);
        }
        if weekly_pace > 0.0 {
            dt = dt.min((acc.thresholds.weekly - acc.weekly) / weekly_pace);
        }
        if five_hour_pace > 0.0 {
            dt = dt.min((acc.thresholds.five_hour - acc.five_hour) / five_hour_pace);
        }
    }
    for acc in fleet.iter_mut().filter(|acc| acc.usable()) {
        acc.weekly += weekly_pace * dt;
        acc.five_hour += five_hour_pace * dt;
        if acc.thresholds.weekly - acc.weekly < SNAP_EPSILON {
            acc.weekly = acc.weekly.max(acc.thresholds.weekly);
        }
        if acc.thresholds.five_hour - acc.five_hour < SNAP_EPSILON {
            acc.five_hour = acc.five_hour.max(acc.thresholds.five_hour);
        }
    }
    t + dt
}

fn simulate(
    prepared: &PreparedFleet,
    now: Time,
    end: Time,
    load_factor: f64,
    mut visit: impl FnMut(f64, &[SimAccount], usize) -> bool,
) {
    let mut fleet = prepared.fleet.clone();
    let mut t = now.as_millis() as f64;
    let end_f = end.as_millis() as f64;
    for _ in 0..MAX_SIMULATION_STEPS {
        if t > end_f {
            break;
        }
        roll_resets(&mut fleet, t);
        let open_count = fleet.iter().filter(|acc| acc.usable()).count();
        if visit(t, &fleet, open_count) {
            return;
        }
        let next = next_boundary(&fleet, t, end_f);
        if open_count == 0 {
            t = next;
        } else {
            t = advance_open(&mut fleet, &prepared.rates, t, next, load_factor);
        }
    }
}

fn round_time(t: f64) -> Time {
    #[allow(clippy::cast_possible_truncation)]
    Time::from_millis(t.round() as i64)
}

/// Projects when the whole fleet will be blocked simultaneously and when the
/// first account returns.
#[must_use]
pub fn forecast_fleet(
    series: &BTreeMap<AccountId, Vec<QuotaSample>>,
    accounts: &[FleetAccount],
    thresholds: &BTreeMap<AccountId, BucketThresholds>,
    now: Time,
) -> Option<FleetForecast> {
    let prepared = prepare(series, accounts, thresholds, now)?;
    let rate_per_day = prepared.rates.weekly_per_ms * (DAY_MS as f64) / prepared.mean_weight;
    let mut all_out_at: Option<Time> = None;
    let mut first_back_at: Option<Time> = None;
    let mut bound_by = BoundBy::Weekly;
    let mut past = false;
    let end = Time::from_millis(
        now.as_millis()
            .saturating_add(FORECAST_HORIZON_MS)
            .saturating_add(WEEKLY_PERIOD_MS),
    );
    let now_f = now.as_millis() as f64;
    simulate(&prepared, now, end, 1.0, |t, fleet, open_count| {
        if all_out_at.is_some() {
            if open_count == 0 {
                return false;
            }
            first_back_at = Some(round_time(t));
            return true;
        }
        if t - now_f > FORECAST_HORIZON_MS as f64 {
            past = true;
            return true;
        }
        if open_count > 0 {
            return false;
        }
        all_out_at = Some(round_time(t));
        let weekly_blocked = fleet
            .iter()
            .filter(|acc| acc.weekly >= acc.thresholds.weekly)
            .count();
        bound_by = if weekly_blocked * 2 >= fleet.len() {
            BoundBy::Weekly
        } else {
            BoundBy::FiveHour
        };
        false
    });
    if past {
        return None;
    }
    Some(FleetForecast {
        all_out_at: all_out_at?,
        first_back_at,
        bound_by,
        rate_per_day,
    })
}

/// Simulates the next 7 days at `load_factor` times the measured burn rates.
#[must_use]
pub fn fleet_timeline(
    series: &BTreeMap<AccountId, Vec<QuotaSample>>,
    accounts: &[FleetAccount],
    thresholds: &BTreeMap<AccountId, BucketThresholds>,
    now: Time,
    load_factor: f64,
) -> Option<FleetTimeline> {
    let prepared = prepare(series, accounts, thresholds, now)?;
    let end = Time::from_millis(now.as_millis().saturating_add(TIMELINE_MS));
    let mut states: BTreeMap<AccountId, Vec<AccountTimelineState>> = BTreeMap::new();
    let mut outages: Vec<Outage> = Vec::new();
    simulate(&prepared, now, end, load_factor, |t, fleet, open_count| {
        let at = round_time(t);
        for acc in fleet {
            let entry = states.entry(acc.id).or_default();
            let ok = acc.usable();
            let bucket = if ok {
                None
            } else if acc.weekly >= acc.thresholds.weekly {
                Some(BoundBy::Weekly)
            } else {
                Some(BoundBy::FiveHour)
            };
            if entry
                .last()
                .is_some_and(|prev| prev.usable == ok && prev.bucket == bucket)
            {
                continue;
            }
            entry.push(AccountTimelineState {
                at,
                usable: ok,
                bucket,
            });
        }
        let open_outage = outages.last_mut().filter(|o| o.to.is_none());
        if open_count == 0 && open_outage.is_none() {
            outages.push(Outage { from: at, to: None });
        } else if open_count > 0
            && let Some(outage) = open_outage
        {
            outage.to = Some(at);
        }
        false
    });
    Some(FleetTimeline {
        from: now,
        to: end,
        accounts: states,
        outages,
    })
}
