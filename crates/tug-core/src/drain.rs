//! Graceful proxy draining state machine.
//!
//! Tracks whether the proxy is draining new requests (`POST /v1/server/drain`,
//! `SIGTERM`/`SIGINT`/`SIGHUP` when `proxy.drain_timeout_seconds` is set),
//! when draining began, and how many guarded proxy requests are still in
//! flight. Dropping each [`DrainGuard`] decrements `in_flight` and wakes
//! [`DrainState::wait_for_idle`] when the count reaches zero.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tug_domain::Time;

/// Snapshot of the proxy drain state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DrainStatus {
    /// True once draining has started and until lifted by undrain.
    pub draining: bool,
    /// When draining began (preserved across idempotent `start` calls).
    pub since: Option<Time>,
    /// Number of guarded proxy requests currently in flight.
    pub in_flight: u32,
}

#[derive(Debug, Default)]
struct DrainInner {
    draining: bool,
    since: Option<Time>,
    in_flight: u32,
}

/// Shared drain state held by [`Core`](crate::Core) and accessed by the proxy
/// without acquiring the main pool lock.
#[derive(Debug, Default)]
pub struct DrainState {
    inner: Mutex<DrainInner>,
    idle: Notify,
}

impl DrainState {
    /// Creates an idle, non-draining state.
    #[must_use]
    pub fn new() -> DrainState {
        DrainState::default()
    }

    fn lock(&self) -> MutexGuard<'_, DrainInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts draining and returns the updated [`DrainStatus`] plus whether this call transitioned
    /// into drain mode.
    ///
    /// Idempotent: preserves the original `since` timestamp when already draining.
    pub fn start(&self, now: Time) -> (DrainStatus, bool) {
        let mut inner = self.lock();
        let changed = !inner.draining;
        if changed {
            inner.draining = true;
            inner.since = Some(now);
        }
        (
            DrainStatus {
                draining: inner.draining,
                since: inner.since,
                in_flight: inner.in_flight,
            },
            changed,
        )
    }

    /// Lifts draining and returns the updated [`DrainStatus`] plus whether an active drain was
    /// cleared.
    ///
    /// Idempotent when not currently draining.
    pub fn stop(&self) -> (DrainStatus, bool) {
        let mut inner = self.lock();
        let changed = inner.draining;
        inner.draining = false;
        inner.since = None;
        (
            DrainStatus {
                draining: inner.draining,
                since: inner.since,
                in_flight: inner.in_flight,
            },
            changed,
        )
    }

    /// Current drain status snapshot.
    #[must_use]
    pub fn status(&self) -> DrainStatus {
        let inner = self.lock();
        DrainStatus {
            draining: inner.draining,
            since: inner.since,
            in_flight: inner.in_flight,
        }
    }

    /// Returns `true` if the server is currently draining.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.lock().draining
    }

    /// Atomically checks whether the proxy is accepting new requests and, if
    /// not draining, increments `in_flight` and returns an RAII [`DrainGuard`].
    /// Returns `None` when draining.
    #[must_use]
    pub fn try_enter(self: &Arc<Self>) -> Option<DrainGuard> {
        let mut inner = self.lock();
        if inner.draining {
            return None;
        }
        inner.in_flight = inner.in_flight.saturating_add(1);
        drop(inner);
        Some(DrainGuard {
            state: Arc::clone(self),
            active: true,
        })
    }

    /// Waits up to `timeout` for `in_flight` to reach zero. Returns `true` if
    /// idle before the deadline, or `false` if requests are still in flight
    /// when `timeout` elapses.
    pub async fn wait_for_idle(&self, timeout: Duration) -> bool {
        if self.lock().in_flight == 0 {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.idle.notified();
            // Register the waiter before re-checking `in_flight` so a drop
            // racing between the check and `.await` cannot be missed.
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().in_flight == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.lock().in_flight == 0;
            }
        }
    }
}

/// RAII token representing one guarded in-flight proxy request. Dropping it
/// decrements `in_flight` once and notifies any [`DrainState::wait_for_idle`]
/// waiter when `in_flight` reaches zero.
#[derive(Debug)]
pub struct DrainGuard {
    state: Arc<DrainState>,
    active: bool,
}

impl DrainGuard {
    /// Releases the in-flight slot early (idempotent with `Drop`).
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let now_idle = {
            let mut inner = self.state.lock();
            inner.in_flight = inner.in_flight.saturating_sub(1);
            inner.in_flight == 0
        };
        if now_idle {
            self.state.idle.notify_waiters();
        }
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_and_stop_are_idempotent_and_keep_original_since() {
        let state = Arc::new(DrainState::new());
        let t1 = Time::from_millis(1_000);
        let t2 = Time::from_millis(2_000);
        assert_eq!(state.status(), DrainStatus::default());

        assert_eq!(
            state.start(t1),
            (
                DrainStatus {
                    draining: true,
                    since: Some(t1),
                    in_flight: 0,
                },
                true,
            )
        );
        assert_eq!(
            state.start(t2),
            (
                DrainStatus {
                    draining: true,
                    since: Some(t1),
                    in_flight: 0,
                },
                false,
            )
        );
        assert!(state.try_enter().is_none());
        assert_eq!(state.stop(), (DrainStatus::default(), true));
        assert_eq!(state.stop(), (DrainStatus::default(), false));
    }

    #[tokio::test]
    async fn wait_for_idle_resolves_when_last_guard_drops_or_times_out() {
        let state = Arc::new(DrainState::new());
        assert!(state.wait_for_idle(Duration::from_millis(50)).await);

        let g1 = state.try_enter().expect("not draining");
        let g2 = state.try_enter().expect("not draining");
        assert_eq!(state.status().in_flight, 2);

        let (st, _) = state.start(Time::from_millis(10));
        assert_eq!(st.in_flight, 2);
        assert!(state.try_enter().is_none());

        // Still in flight -> times out.
        assert!(!state.wait_for_idle(Duration::from_millis(20)).await);

        let cloned = Arc::clone(&state);
        let waiter =
            tokio::spawn(async move { cloned.wait_for_idle(Duration::from_secs(2)).await });
        tokio::task::yield_now().await;
        drop(g1);
        assert_eq!(state.status().in_flight, 1);
        g2.release();
        assert!(waiter.await.unwrap());
        assert_eq!(state.status().in_flight, 0);
    }
}
