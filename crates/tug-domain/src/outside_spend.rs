//! Outside-proxy spend tracking: the floor on how much of an account's weekly
//! window was spent outside this proxy.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::id::AccountId;
use crate::time::Time;

/// How long after a request ends an account still counts as busy so trailing
/// upstream spend cannot falsely open an idle interval.
pub const OUTSIDE_SPEND_SETTLE: Duration = Duration::from_secs(2 * 60);

/// Forward reset movement beyond this starts a new weekly window.
const WINDOW_RESET_TOLERANCE_MS: i64 = 60 * 60 * 1000;

/// Utilization drop larger than this starts a new weekly window even without a
/// moved reset timestamp.
const RESET_DROP: f64 = 0.05;

/// Explicit measurement state so callers never mistake "unknown" for zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutsideSpendState {
    /// At least one idle interval was observed in this weekly window.
    ///
    /// `share` holds the lower bound on rises across idle intervals, so `0.0`
    /// represents a genuine observed zero.
    Measured,
    /// Fresh readings arrived, but the proxy was busy across every interval.
    NotMeasurable,
    /// Fewer than two fresh readings arrived in this window, or the window ended.
    NotObserved,
}

/// Public readout of outside-proxy spend for one weekly bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutsideSpendView {
    /// Sum of utilization rises across idle intervals (`Some` only when `state`
    /// is [`OutsideSpendState::Measured`]).
    pub share: Option<f64>,
    /// Measurement state.
    pub state: OutsideSpendState,
    /// When tracking for this window began, or `None` when unobserved or expired.
    pub since: Option<Time>,
}

/// Process-local activity stamp distinguishing idle intervals from busy or
/// cross-restart intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityStamp {
    /// Idle with sequence number `seq`. Two readings with the same `Seq(n)`
    /// bracket an idle interval.
    Seq(u64),
    /// Busy (request open or within settle tail). Uses a unique monotonic
    /// counter so two busy readings never compare equal.
    Busy(u64),
    /// Restored across a restart. Never compares equal to any live stamp.
    Restored,
}

/// Per-account request activity state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct AccountActivity {
    seq: u64,
    open: u32,
    ended_at: Option<Time>,
}

/// Serializable state of one `(account, bucket)` outside-spend slot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutsideSpendSlot {
    /// Most recent observed utilization.
    pub last_u: f64,
    /// Highest utilization observed in this window (high-water mark).
    pub peak_u: f64,
    /// Timestamp of `last_u`.
    pub last_at: Time,
    /// Window reset timestamp, if known.
    pub resets_at: Option<Time>,
    /// Accumulated share of the weekly window attributed to outside spend.
    pub share: f64,
    /// Number of idle intervals observed in this window.
    pub idle_intervals: u32,
    /// Total number of intervals observed in this window.
    pub intervals: u32,
    /// When this window's tracking started.
    pub since: Time,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LiveSlot {
    slot: OutsideSpendSlot,
    last_activity: ActivityStamp,
}

/// Maps dynamic scoped bucket keys onto their dedicated weekly key so Fable and
/// Sonnet are never tracked twice.
#[must_use]
pub fn outside_spend_key(bucket: &str) -> &str {
    match bucket {
        "scoped:fable" => "unified7dFable",
        "scoped:sonnet" => "unified7dSonnet",
        other => other,
    }
}

/// Tracks outside-proxy spend floors per `(account, weekly_bucket)`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OutsideSpendTracker {
    slots: BTreeMap<(AccountId, String), LiveSlot>,
    activity: BTreeMap<AccountId, AccountActivity>,
    busy_counter: u64,
}

impl OutsideSpendTracker {
    /// Creates an empty tracker.
    #[must_use]
    pub fn new() -> OutsideSpendTracker {
        OutsideSpendTracker::default()
    }

    /// Marks that the proxy has dispatched a request to `account`.
    pub fn begin_activity(&mut self, account: AccountId) {
        let entry = self.activity.entry(account).or_default();
        entry.seq = entry.seq.saturating_add(1);
        entry.open = entry.open.saturating_add(1);
    }

    /// Marks that a previously started request on `account` has ended at `now`.
    pub fn end_activity(&mut self, account: AccountId, now: Time) {
        let entry = self.activity.entry(account).or_default();
        entry.open = entry.open.saturating_sub(1);
        entry.ended_at = Some(now);
    }

    /// Records a batch of weekly observations taken at the same instant `now`
    /// for `account`, deduplicating canonical bucket keys and returning updated
    /// persisted slots.
    pub fn observe_batch(
        &mut self,
        account: AccountId,
        readings: &[(&str, f64, Option<Time>)],
        now: Time,
    ) -> Vec<(String, OutsideSpendSlot)> {
        let stamp = self.activity_stamp(account, now);
        let mut done = BTreeSet::new();
        let mut updated = Vec::new();
        for &(raw_bucket, utilization, resets_at) in readings {
            if !utilization.is_finite() {
                continue;
            }
            let key = outside_spend_key(raw_bucket);
            if !done.insert(key.to_owned()) {
                continue;
            }
            let slot = self.observe_with_stamp(account, key, utilization, resets_at, stamp, now);
            updated.push((key.to_owned(), slot));
        }
        updated
    }

    /// Records one fresh weekly reading for `(account, bucket)` at `now`,
    /// returning the updated slot when `utilization` is finite.
    pub fn observe(
        &mut self,
        account: AccountId,
        bucket: &str,
        utilization: f64,
        resets_at: Option<Time>,
        now: Time,
    ) -> Option<OutsideSpendSlot> {
        if !utilization.is_finite() {
            return None;
        }
        let stamp = self.activity_stamp(account, now);
        let key = outside_spend_key(bucket);
        Some(self.observe_with_stamp(account, key, utilization, resets_at, stamp, now))
    }

    /// Current public view for one `(account, bucket)` at `now`.
    #[must_use]
    pub fn view(&self, account: AccountId, bucket: &str, now: Time) -> OutsideSpendView {
        let key = outside_spend_key(bucket);
        let Some(live) = self.slots.get(&(account, key.to_owned())) else {
            return OutsideSpendView {
                share: None,
                state: OutsideSpendState::NotObserved,
                since: None,
            };
        };
        view_slot(&live.slot, now)
    }

    /// Every tracked weekly bucket for `account` at `now`.
    #[must_use]
    pub fn view_all(&self, account: AccountId, now: Time) -> BTreeMap<String, OutsideSpendView> {
        let mut out = BTreeMap::new();
        for ((id, bucket), live) in &self.slots {
            if *id == account {
                out.insert(bucket.clone(), view_slot(&live.slot, now));
            }
        }
        out
    }

    /// Drops every tracked window and activity counter for `account`.
    pub fn forget(&mut self, account: AccountId) {
        self.slots.retain(|(id, _), _| *id != account);
        self.activity.remove(&account);
    }

    /// Exports all slots for `account` for persistence.
    #[must_use]
    pub fn export_account(&self, account: AccountId) -> Vec<(String, OutsideSpendSlot)> {
        self.slots
            .iter()
            .filter(|((id, _), _)| *id == account)
            .map(|((_, bucket), live)| (bucket.clone(), live.slot))
            .collect()
    }

    /// Restores one persisted slot, marking its activity stamp as `Restored` so
    /// the interval spanning the restart is never attributed to outside spend.
    pub fn restore_slot(
        &mut self,
        account: AccountId,
        bucket: String,
        mut slot: OutsideSpendSlot,
        now: Time,
    ) {
        if bucket.is_empty() || !slot.last_u.is_finite() {
            return;
        }
        if slot.resets_at.is_some_and(|reset| now >= reset) {
            return;
        }
        if !slot.peak_u.is_finite() || slot.peak_u < slot.last_u {
            slot.peak_u = slot.last_u;
        }
        if !slot.share.is_finite() || slot.share < 0.0 {
            slot.share = 0.0;
        }
        self.slots.insert(
            (account, bucket),
            LiveSlot {
                slot,
                last_activity: ActivityStamp::Restored,
            },
        );
    }

    fn activity_stamp(&mut self, account: AccountId, now: Time) -> ActivityStamp {
        let act = self.activity.get(&account).copied().unwrap_or_default();
        let settling = act.ended_at.is_some_and(|ended| {
            let elapsed = now.as_millis().saturating_sub(ended.as_millis());
            elapsed < i64::try_from(OUTSIDE_SPEND_SETTLE.as_millis()).unwrap_or(i64::MAX)
        });
        if act.open > 0 || settling {
            self.busy_counter = self.busy_counter.saturating_add(1);
            ActivityStamp::Busy(self.busy_counter)
        } else {
            ActivityStamp::Seq(act.seq)
        }
    }

    fn observe_with_stamp(
        &mut self,
        account: AccountId,
        bucket: &str,
        utilization: f64,
        resets_at: Option<Time>,
        stamp: ActivityStamp,
        now: Time,
    ) -> OutsideSpendSlot {
        let key = (account, bucket.to_owned());
        let Some(existing) = self.slots.get_mut(&key) else {
            let fresh = fresh_slot(utilization, resets_at, stamp, now);
            let out = fresh.slot;
            self.slots.insert(key, fresh);
            return out;
        };
        if is_new_window(&existing.slot, utilization, resets_at, now) {
            let fresh = fresh_slot(utilization, resets_at, stamp, now);
            let out = fresh.slot;
            *existing = fresh;
            return out;
        }
        update_existing_slot(existing, utilization, resets_at, stamp, now);
        existing.slot
    }
}

fn fresh_slot(
    utilization: f64,
    resets_at: Option<Time>,
    stamp: ActivityStamp,
    now: Time,
) -> LiveSlot {
    LiveSlot {
        slot: OutsideSpendSlot {
            last_u: utilization,
            peak_u: utilization,
            last_at: now,
            resets_at,
            share: 0.0,
            idle_intervals: 0,
            intervals: 0,
            since: now,
        },
        last_activity: stamp,
    }
}

fn is_new_window(
    slot: &OutsideSpendSlot,
    utilization: f64,
    resets_at: Option<Time>,
    now: Time,
) -> bool {
    let reset_moved = match (resets_at, slot.resets_at) {
        (Some(next), Some(prev)) => {
            next.as_millis().saturating_sub(prev.as_millis()) > WINDOW_RESET_TOLERANCE_MS
        }
        _ => false,
    };
    let reset_passed = slot.resets_at.is_some_and(|prev| now >= prev);
    let dropped = utilization < slot.last_u - RESET_DROP;
    reset_moved || reset_passed || dropped
}

fn update_existing_slot(
    live: &mut LiveSlot,
    utilization: f64,
    resets_at: Option<Time>,
    stamp: ActivityStamp,
    now: Time,
) {
    let slot = &mut live.slot;
    slot.intervals = slot.intervals.saturating_add(1);
    if stamp == live.last_activity {
        slot.idle_intervals = slot.idle_intervals.saturating_add(1);
        let rise = utilization - slot.peak_u;
        if rise > 0.0 {
            slot.share += rise;
        }
    }
    if utilization > slot.peak_u {
        slot.peak_u = utilization;
    }
    slot.last_u = utilization;
    slot.last_at = now;
    live.last_activity = stamp;
    if let Some(next) = resets_at
        && slot.resets_at.is_none_or(|prev| next > prev)
    {
        slot.resets_at = Some(next);
    }
}

fn view_slot(slot: &OutsideSpendSlot, now: Time) -> OutsideSpendView {
    if slot.resets_at.is_some_and(|reset| now >= reset) {
        return OutsideSpendView {
            share: None,
            state: OutsideSpendState::NotObserved,
            since: None,
        };
    }
    if slot.idle_intervals > 0 {
        return OutsideSpendView {
            share: Some(slot.share),
            state: OutsideSpendState::Measured,
            since: Some(slot.since),
        };
    }
    if slot.intervals > 0 {
        return OutsideSpendView {
            share: None,
            state: OutsideSpendState::NotMeasurable,
            since: Some(slot.since),
        };
    }
    OutsideSpendView {
        share: None,
        state: OutsideSpendState::NotObserved,
        since: Some(slot.since),
    }
}
