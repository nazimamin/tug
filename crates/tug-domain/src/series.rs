//! Stored 15-minute quota history backing fleet forecasts and the week-ahead
//! timeline.
//!
//! Retains 7 days and at most 800 samples per account, drops future-dated
//! samples on clock skew, and performs no I/O.

use std::collections::{BTreeMap, BTreeSet};

use crate::id::AccountId;
use crate::time::Time;

/// Sampling interval per account.
pub const SAMPLE_INTERVAL_MS: i64 = 15 * 60 * 1000;
/// Maximum retained sample age.
pub const SERIES_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Hard cap on retained samples per account.
pub const SERIES_MAX_SAMPLES: usize = 800;

/// One quota history sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaSample {
    /// Sample timestamp (epoch milliseconds).
    pub at: Time,
    /// Shared weekly utilization (`0.0..=1.0+`), or `None` when absent.
    pub weekly: Option<f64>,
    /// Shared weekly reset timestamp, or `None`.
    pub weekly_resets_at: Option<Time>,
    /// Shared 5-hour utilization (`0.0..=1.0+`), or `None` when absent.
    pub five_hour: Option<f64>,
    /// Shared 5-hour reset timestamp, or `None`.
    pub five_hour_resets_at: Option<Time>,
}

/// Reading values passed into [`QuotaSeries::record`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SampleReading {
    /// Shared weekly utilization.
    pub weekly: Option<f64>,
    /// Shared weekly reset timestamp.
    pub weekly_resets_at: Option<Time>,
    /// Shared 5-hour utilization.
    pub five_hour: Option<f64>,
    /// Shared 5-hour reset timestamp.
    pub five_hour_resets_at: Option<Time>,
}

/// Per-account time series of 15-minute quota samples.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QuotaSeries {
    by_account: BTreeMap<AccountId, Vec<QuotaSample>>,
    revision: u64,
}

impl QuotaSeries {
    /// Creates an empty quota series.
    #[must_use]
    pub fn new() -> QuotaSeries {
        QuotaSeries::default()
    }

    /// Rebuilds a series from persisted rows, sorting oldest-first and capping
    /// each account to [`SERIES_MAX_SAMPLES`].
    #[must_use]
    pub fn from_rows(rows: impl IntoIterator<Item = (AccountId, QuotaSample)>) -> QuotaSeries {
        let mut by_account: BTreeMap<AccountId, Vec<QuotaSample>> = BTreeMap::new();
        for (account, sample) in rows {
            by_account
                .entry(account)
                .or_default()
                .push(clean_sample(sample));
        }
        for samples in by_account.values_mut() {
            samples.sort_by_key(|s| s.at);
            if samples.len() > SERIES_MAX_SAMPLES {
                let drop = samples.len() - SERIES_MAX_SAMPLES;
                samples.drain(..drop);
            }
        }
        QuotaSeries {
            by_account,
            revision: 0,
        }
    }

    /// Monotonic revision bumped on every mutation, for caching derived
    /// forecasts.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Every account's samples, oldest first.
    #[must_use]
    pub fn all(&self) -> &BTreeMap<AccountId, Vec<QuotaSample>> {
        &self.by_account
    }

    /// Samples for `account`, oldest first.
    #[must_use]
    pub fn samples(&self, account: AccountId) -> &[QuotaSample] {
        self.by_account.get(&account).map_or(&[], Vec::as_slice)
    }

    /// Records a sample for `account` at `now` unless the account's latest
    /// non-future sample is less than [`SAMPLE_INTERVAL_MS`] old. Returns the
    /// recorded sample when added.
    pub fn record(
        &mut self,
        account: AccountId,
        reading: SampleReading,
        now: Time,
    ) -> Option<QuotaSample> {
        let samples = self.by_account.entry(account).or_default();
        if let Some(last) = samples.last()
            && last.at <= now
            && now.as_millis() - last.at.as_millis() < SAMPLE_INTERVAL_MS
        {
            return None;
        }
        let sample = clean_sample(QuotaSample {
            at: now,
            weekly: reading.weekly,
            weekly_resets_at: reading.weekly_resets_at,
            five_hour: reading.five_hour,
            five_hour_resets_at: reading.five_hour_resets_at,
        });
        samples.push(sample);
        if samples.len() > SERIES_MAX_SAMPLES {
            let drop = samples.len() - SERIES_MAX_SAMPLES;
            samples.drain(..drop);
        }
        self.revision = self.revision.saturating_add(1);
        Some(sample)
    }

    /// Drops samples for accounts not in `live`, samples older than
    /// [`SERIES_MAX_AGE_MS`] or later than `now`, and anything past
    /// [`SERIES_MAX_SAMPLES`]. Returns whether anything was removed.
    pub fn prune(&mut self, live: impl IntoIterator<Item = AccountId>, now: Time) -> bool {
        let live_set: BTreeSet<AccountId> = live.into_iter().collect();
        let mut changed = false;
        let ids: Vec<AccountId> = self.by_account.keys().copied().collect();
        for id in ids {
            if !live_set.contains(&id) {
                self.by_account.remove(&id);
                changed = true;
                continue;
            }
            if prune_account(&mut self.by_account, id, now) {
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
        changed
    }
}

fn prune_account(
    by_account: &mut BTreeMap<AccountId, Vec<QuotaSample>>,
    id: AccountId,
    now: Time,
) -> bool {
    let Some(samples) = by_account.get_mut(&id) else {
        return false;
    };
    let before = samples.len();
    samples.retain(|s| {
        s.at <= now && now.as_millis().saturating_sub(s.at.as_millis()) <= SERIES_MAX_AGE_MS
    });
    if samples.len() > SERIES_MAX_SAMPLES {
        let drop = samples.len() - SERIES_MAX_SAMPLES;
        samples.drain(..drop);
    }
    let changed = samples.len() != before;
    if samples.is_empty() {
        by_account.remove(&id);
    }
    changed
}

fn clean_sample(sample: QuotaSample) -> QuotaSample {
    QuotaSample {
        at: sample.at,
        weekly: sample.weekly.filter(|v| v.is_finite()),
        weekly_resets_at: sample.weekly_resets_at,
        five_hour: sample.five_hour.filter(|v| v.is_finite()),
        five_hour_resets_at: sample.five_hour_resets_at,
    }
}
