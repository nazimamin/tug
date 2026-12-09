//! Timestamps passed explicitly into pure domain functions.

use std::ops::{Add, Sub};
use std::time::Duration;

/// A timestamp in milliseconds since the Unix epoch.
///
/// The domain crate never reads a system clock. Callers pass the current
/// [`Time`] to every operation, and all cooldowns, resets, and idle deadlines
/// compare against that argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time(i64);

impl Time {
    /// Creates a timestamp `millis` milliseconds after the Unix epoch.
    #[must_use]
    pub const fn from_millis(millis: i64) -> Time {
        Time(millis)
    }

    /// Returns the number of milliseconds since the Unix epoch.
    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0
    }
}

/// Adds a duration in whole milliseconds, saturating at `i64::MAX`.
impl Add<Duration> for Time {
    type Output = Time;

    fn add(self, length: Duration) -> Time {
        let millis = i64::try_from(length.as_millis()).unwrap_or(i64::MAX);
        Time(self.0.saturating_add(millis))
    }
}

/// Subtracts a duration in whole milliseconds, saturating at `i64::MIN`.
impl Sub<Duration> for Time {
    type Output = Time;

    fn sub(self, length: Duration) -> Time {
        let millis = i64::try_from(length.as_millis()).unwrap_or(i64::MAX);
        Time(self.0.saturating_sub(millis))
    }
}

/// Returns the elapsed duration from `earlier` to `self`, saturating at
/// [`Duration::ZERO`] when `earlier` is later than `self`.
impl Sub for Time {
    type Output = Duration;

    fn sub(self, earlier: Time) -> Duration {
        let millis = self.0.saturating_sub(earlier.0);
        if millis <= 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(millis.unsigned_abs())
        }
    }
}
