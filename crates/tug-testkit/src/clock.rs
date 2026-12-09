//! Wall-clock sources for automatic quota window resets in [`FakeAnthropic`](crate::FakeAnthropic).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Clock source used by [`FakeAnthropic`](crate::FakeAnthropic) to reset expired quota windows.
///
/// A fake started with [`FakeAnthropic::start`](crate::FakeAnthropic::start)
/// has no clock, so quota windows remain fixed until updated by the test. One
/// started with
/// [`FakeAnthropic::start_with_clock`](crate::FakeAnthropic::start_with_clock)
/// checks each window's reset timestamp against this clock before answering a
/// request. Any window whose reset has passed is cleared to utilization `0.0`
/// and advanced by whole periods (5 hours or 7 days) until its next reset is in
/// the future.
///
/// This is an enum rather than a trait because tests only need system time or
/// manual control, keeping clock choice out of the server's type parameters.
///
/// ```
/// use tug_testkit::{Clock, TestClock};
///
/// let clock = TestClock::new(1_800_000_000);
/// let given = Clock::Test(clock.clone());
/// clock.set(1_800_000_060);
/// assert_eq!(clock.now(), 1_800_000_060);
/// # drop(given);
/// ```
#[derive(Debug, Clone)]
pub enum Clock {
    /// System wall clock, matching real-time waits in the program under test.
    System,
    /// Manually controlled clock so tests can advance past resets without sleeping.
    Test(TestClock),
}

impl Clock {
    /// The time now, in whole seconds since the Unix epoch, as reset headers
    /// state it.
    pub(crate) fn now(&self) -> u64 {
        match self {
            // A system clock set before 1970 reads as the epoch, which makes
            // no window reset.
            Clock::System => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
            Clock::Test(clock) => clock.now(),
        }
    }
}

/// Manually controlled wall clock shared across clones.
///
/// Keep one clone in the test and pass another to the fake via [`Clock::Test`].
///
/// ```
/// use tug_testkit::TestClock;
///
/// let clock = TestClock::new(1_800_000_000);
/// clock.set(clock.now() + 5 * 3600);
/// assert_eq!(clock.now(), 1_800_018_000);
/// ```
#[derive(Debug, Clone)]
pub struct TestClock {
    seconds: Arc<AtomicU64>,
}

impl TestClock {
    /// Creates a clock initialized to `unix_seconds` since the Unix epoch.
    pub fn new(unix_seconds: u64) -> TestClock {
        TestClock {
            seconds: Arc::new(AtomicU64::new(unix_seconds)),
        }
    }

    /// Sets the shared clock to `unix_seconds`, allowing forward or backward jumps.
    pub fn set(&self, unix_seconds: u64) {
        self.seconds.store(unix_seconds, Ordering::SeqCst);
    }

    /// Returns the current clock value in seconds since the Unix epoch.
    pub fn now(&self) -> u64 {
        self.seconds.load(Ordering::SeqCst)
    }
}
