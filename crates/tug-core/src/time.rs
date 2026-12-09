//! Clock abstraction injected into [`Core`](crate::Core) at startup.
//!
//! Every routing rule, rest deadline, and background schedule reads time exclusively through
//! [`Now`] so tests can drive time deterministically.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tug_domain::Time;

/// Clock callback invoked whenever the core needs the current timestamp.
pub type Now = Arc<dyn Fn() -> Time + Send + Sync>;

/// Returns a [`Now`] clock backed by the system wall clock in Unix epoch milliseconds.
///
/// Timestamps before the Unix epoch are clamped to zero.
#[must_use]
pub fn system_time() -> Now {
    Arc::new(|| {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        Time::from_millis(i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
    })
}

/// Returns a [`Now`] clock anchored at `start` that advances with Tokio's timer clock.
///
/// Under `tokio::time::pause()`, domain deadlines and async waits advance in lockstep.
#[must_use]
pub fn tokio_time(start: Time) -> Now {
    let origin = tokio::time::Instant::now();
    Arc::new(move || start + origin.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test clock follows Tokio's paused clock to the millisecond.
    #[tokio::test(start_paused = true)]
    async fn the_test_clock_follows_tokios_timers() {
        let start = Time::from_millis(1_800_000_000_000);
        let now = tokio_time(start);
        assert_eq!(now(), start);
        tokio::time::sleep(Duration::from_millis(61_250)).await;
        assert_eq!(now(), start + Duration::from_millis(61_250));
    }

    /// The wall clock reads milliseconds since the epoch.
    #[test]
    fn the_wall_clock_reads_milliseconds() {
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let read = system_time()().as_millis();
        let after = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let millis = |at: Duration| i64::try_from(at.as_millis()).unwrap();
        assert!(millis(before) <= read && read <= millis(after));
    }
}
