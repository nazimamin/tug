//! Tokio runtime stall watchdog: ticks every second and records any tick
//! that lands more than 500 ms late in atomic counters exposed on
//! [`ServerView`](crate::ServerView), with rate-limited warning logs.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

use crate::core::Core;

/// How often the watchdog checks runtime responsiveness.
const TICK: Duration = Duration::from_secs(1);
/// Tick lag above this threshold counts as a runtime stall.
const STALL_THRESHOLD: Duration = Duration::from_millis(500);
/// Minimum interval between warning logs so a sustained stall cannot flood
/// logs.
const WARN_EVERY: Duration = Duration::from_secs(30);

/// Runs until the core's cancellation token fires.
pub(super) async fn run(core: Core) {
    let mut last_warn: Option<Instant> = None;
    loop {
        let expected = Instant::now() + TICK;
        if !super::pause(&core, TICK).await {
            return;
        }
        let now = Instant::now();
        let lag = now.saturating_duration_since(expected);
        record(&core, lag, now, &mut last_warn);
    }
}

/// Records `lag` when it exceeds [`STALL_THRESHOLD`] and emits a rate-limited
/// warning log at most once per [`WARN_EVERY`]. Returns whether a warning was
/// emitted.
fn record(core: &Core, lag: Duration, now: Instant, last_warn: &mut Option<Instant>) -> bool {
    if lag <= STALL_THRESHOLD {
        return false;
    }
    let lag_ms = u64::try_from(lag.as_millis()).unwrap_or(u64::MAX);
    let inner = core.inner();
    let stalls = inner.stall_count.fetch_add(1, Ordering::Relaxed) + 1;
    let max_lag_ms = inner
        .max_lag_ms
        .fetch_max(lag_ms, Ordering::Relaxed)
        .max(lag_ms);
    let due = last_warn.is_none_or(|last| now.saturating_duration_since(last) >= WARN_EVERY);
    if due {
        *last_warn = Some(now);
        tracing::warn!(lag_ms, stalls, max_lag_ms, "tokio runtime stall detected");
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{LockWatch, SECOND, bench, fresh};

    #[tokio::test(start_paused = true)]
    async fn watchdog_records_stalls_tracks_max_lag_rate_limits_warnings_and_cancels_cleanly() {
        let bench = bench("", vec![fresh(1)]);
        let (_capture, watched) = LockWatch::set(&bench.core);
        let mut last_warn = None;
        let t0 = Instant::now();

        // At or below 500 ms: ignored.
        assert!(!record(
            &bench.core,
            Duration::from_millis(500),
            t0,
            &mut last_warn
        ));
        assert_eq!(bench.core.server().0.stall_count(), 0);
        assert_eq!(bench.core.server().0.max_lag_ms(), 0);

        // First stall (650 ms): recorded and warned.
        let lines_before = watched.lines();
        assert!(record(
            &bench.core,
            Duration::from_millis(650),
            t0,
            &mut last_warn
        ));
        assert_eq!(watched.lines(), lines_before + 1);
        assert_eq!(bench.core.server().0.stall_count(), 1);
        assert_eq!(bench.core.server().0.max_lag_ms(), 650);

        // Second stall 10 s later (900 ms): counters update, warning suppressed by 30 s limit.
        assert!(!record(
            &bench.core,
            Duration::from_millis(900),
            t0 + Duration::from_secs(10),
            &mut last_warn
        ));
        assert_eq!(watched.lines(), lines_before + 1);
        assert_eq!(bench.core.server().0.stall_count(), 2);
        assert_eq!(bench.core.server().0.max_lag_ms(), 900);

        // Third stall 30 s after the first (700 ms): warns again, max_lag_ms stays 900.
        assert!(record(
            &bench.core,
            Duration::from_millis(700),
            t0 + Duration::from_secs(30),
            &mut last_warn
        ));
        assert_eq!(watched.lines(), lines_before + 2);
        assert_eq!(bench.core.server().0.stall_count(), 3);
        assert_eq!(bench.core.server().0.max_lag_ms(), 900);

        // Clean cancel on shutdown leaves zero tasks behind.
        let began = Instant::now();
        bench.core.shutdown(5 * SECOND).await;
        assert_eq!(began.elapsed(), Duration::ZERO);
        assert!(bench.core.inner().tasks.is_empty());
    }
}
