//! Sleep-safe request wait primitive and hold-queue permit acquisition.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tug_domain::Time;

use crate::time::Now;

/// Maximum interval between wall-clock checks during a wait.
///
/// Tokio's monotonic timer pauses while the host sleeps. Re-checking [`Now`] at least every
/// 30 seconds ensures a wait for a distant reset finishes promptly after the machine wakes.
const MAX_SLEEP_STEP: Duration = Duration::from_secs(30);

/// Waits until `now` reaches `until`, or exits early if `changes` notifies of a state change.
///
/// Re-checking the clock costs no lock, and dropping the future at any point is safe.
pub(crate) async fn wait(now: &Now, until: Time, mut changes: Option<&mut watch::Receiver<u64>>) {
    loop {
        let left = until - now();
        if left.is_zero() {
            return;
        }
        let step = left.min(MAX_SLEEP_STEP);
        let Some(seen) = changes.as_deref_mut() else {
            tokio::time::sleep(step).await;
            continue;
        };
        // Either the counter changed or the sender was dropped (for example,
        // an account removed while waiting on its slot): return at once so the
        // caller re-evaluates instead of sleeping out `until`.
        if tokio::time::timeout(step, seen.changed()).await.is_ok() {
            return;
        }
    }
}

/// Takes a hold permit for a request that has none, and says whether it has
/// one now. With all of them taken the request is refused rather than held:
/// each held request keeps its body in memory.
pub(crate) fn take_permit(
    held: &Arc<Semaphore>,
    permit: &mut Option<OwnedSemaphorePermit>,
) -> bool {
    if permit.is_some() {
        return true;
    }
    match Arc::clone(held).try_acquire_owned() {
        Ok(taken) => {
            *permit = Some(taken);
            true
        }
        Err(_) => false,
    }
}

/// The `retry-after` of the refusal when every hold permit is taken: the
/// whole seconds to `until`, rounded up, and at least 1.
pub(crate) fn retry_after(until: Time, now: Time) -> u32 {
    let seconds = (until - now).as_millis().div_ceil(1000);
    u32::try_from(seconds).unwrap_or(u32::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;
    use crate::time::tokio_time;

    const START: Time = Time::from_millis(1_800_000_000_000);
    const HOUR: Duration = Duration::from_secs(3600);

    /// A clock that follows Tokio's paused timers and that the test can move
    /// on by itself, as the wall clock moves while a laptop sleeps.
    fn jumping() -> (Now, Arc<AtomicI64>) {
        let ahead = Arc::new(AtomicI64::new(0));
        let tokio = tokio_time(START);
        let shared = Arc::clone(&ahead);
        let now: Now = Arc::new(move || {
            Time::from_millis(tokio().as_millis() + shared.load(Ordering::SeqCst))
        });
        (now, ahead)
    }

    /// The machine sleeps a second into a wait for a reset an hour away,
    /// and wakes past it: the wall clock has jumped and Tokio's has not. The
    /// wait reads the wall clock again at its next 30-second step and ends
    /// there, not an hour of awake time later.
    #[tokio::test(start_paused = true)]
    async fn a_wait_ends_within_30_seconds_of_a_wall_clock_jump() {
        let (now, ahead) = jumping();
        let began = tokio::time::Instant::now();
        let until = now() + HOUR;
        let waiting = tokio::spawn({
            let now = Arc::clone(&now);
            async move { wait(&now, until, None).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let jump = i64::try_from((2 * HOUR).as_millis()).unwrap();
        ahead.store(jump, Ordering::SeqCst);
        waiting.await.unwrap();
        assert_eq!(began.elapsed(), Duration::from_secs(30));

        // With no jump the same wait takes its whole hour, a step at a time.
        let (now, _) = jumping();
        let began = tokio::time::Instant::now();
        wait(&now, now() + HOUR, None).await;
        assert_eq!(began.elapsed(), HOUR);
    }

    /// A counter update ends a wait immediately, while an already-seen change does not.
    #[tokio::test(start_paused = true)]
    async fn a_change_ends_a_wait_and_a_seen_one_does_not() {
        let (now, _) = jumping();
        let (counter, mut seen) = watch::channel(0_u64);
        counter.send_modify(|count| *count += 1);
        seen.mark_unchanged();
        let began = tokio::time::Instant::now();
        let changer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(7)).await;
            counter.send_modify(|count| *count += 1);
            counter
        });
        wait(&now, now() + HOUR, Some(&mut seen)).await;
        assert_eq!(began.elapsed(), Duration::from_secs(7));
        drop(changer.await.unwrap());
        // The sender is closed: the wait ends at once so the caller can
        // re-evaluate (for example, after an account is removed).
        let began = tokio::time::Instant::now();
        wait(&now, now() + Duration::from_secs(45), Some(&mut seen)).await;
        assert_eq!(began.elapsed(), Duration::ZERO);
    }

    /// The refusal of a full hold tells the client to come back when the
    /// hold would have looked again, in whole seconds and never 0.
    #[test]
    fn a_full_hold_names_whole_seconds_and_at_least_one() {
        let cases = [(0, 1), (1, 1), (1000, 1), (1001, 2), (59_500, 60)];
        for (millis, seconds) in cases {
            let until = START + Duration::from_millis(millis);
            assert_eq!(retry_after(until, START), seconds, "{millis} ms");
        }
    }
}
