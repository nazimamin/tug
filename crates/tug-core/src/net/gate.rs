//! Bounded FIFO admission gate in front of upstream connections.
//!
//! At most `max_sockets` requests hold a connection concurrently, at most
//! `max_queue` wait for a permit, and each waiter waits at most
//! `queue_timeout`. Waiters use Tokio's FIFO [`Semaphore`] queue, and dropping
//! a waiting future immediately releases its queue slot so disconnected clients
//! never retain buffered request bodies while queued.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) struct Gate {
    permits: Arc<Semaphore>,
    size: u32,
    waiting: AtomicU32,
    max_queue: u32,
    wait: Duration,
}

impl Gate {
    pub(crate) fn new(size: NonZeroU32, max_queue: u32, wait: Duration) -> Gate {
        let permits = usize::try_from(size.get()).map_or(Semaphore::MAX_PERMITS, |permits| {
            permits.min(Semaphore::MAX_PERMITS)
        });
        Gate {
            permits: Arc::new(Semaphore::new(permits)),
            size: size.get(),
            waiting: AtomicU32::new(0),
            max_queue,
            wait,
        }
    }

    /// A permit to hold a connection, or `None` when the queue was full or the
    /// wait ran out. The permit goes back when it is dropped.
    pub(crate) async fn enter(&self) -> Option<OwnedSemaphorePermit> {
        if let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() {
            return Some(permit);
        }
        let _place = self.take_place()?;
        let acquire = Arc::clone(&self.permits).acquire_owned();
        tokio::time::timeout(self.wait, acquire).await.ok()?.ok()
    }

    /// A place in the queue, or `None` when `max_queue` waiters hold every
    /// place already.
    fn take_place(&self) -> Option<Place<'_>> {
        self.waiting
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |waiting| {
                (waiting < self.max_queue).then_some(waiting + 1)
            })
            .ok()?;
        Some(Place(&self.waiting))
    }

    /// The permits held now.
    pub(crate) fn active(&self) -> u32 {
        let free = u32::try_from(self.permits.available_permits()).unwrap_or(u32::MAX);
        self.size.saturating_sub(free)
    }

    /// The requests waiting for a permit now.
    pub(crate) fn queued(&self) -> u32 {
        self.waiting.load(Ordering::Relaxed)
    }
}

/// A waiter's place in the queue, given back when the wait ends however it
/// ends: with a permit, at the deadline, or dropped.
struct Place<'g>(&'g AtomicU32);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use tokio::task::{JoinHandle, yield_now};

    use super::*;

    fn gate(size: u32, max_queue: u32) -> Arc<Gate> {
        let size = NonZeroU32::new(size).unwrap();
        Arc::new(Gate::new(size, max_queue, Duration::from_secs(5)))
    }

    /// A waiter on a task of its own, run until it waits.
    async fn waiter(gate: &Arc<Gate>) -> JoinHandle<Option<OwnedSemaphorePermit>> {
        let gate = Arc::clone(gate);
        let handle = tokio::spawn(async move { gate.enter().await });
        settle().await;
        handle
    }

    /// Lets every task that can run do so.
    async fn settle() {
        for _ in 0..10 {
            yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_gate_bounds_active_work_queues_in_order_and_refuses_overflow() {
        let gate = gate(2, 2);
        let first = gate.enter().await.unwrap();
        let second = gate.enter().await.unwrap();
        let third = waiter(&gate).await;
        let fourth = waiter(&gate).await;
        assert!(gate.enter().await.is_none());
        assert_eq!((gate.active(), gate.queued()), (2, 2));

        drop(first);
        settle().await;
        assert!(third.is_finished());
        assert!(!fourth.is_finished());
        let third = third.await.unwrap().unwrap();
        assert_eq!((gate.active(), gate.queued()), (2, 1));
        drop(second);
        let fourth = fourth.await.unwrap().unwrap();
        drop((third, fourth));
        assert_eq!((gate.active(), gate.queued()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_that_leaves_frees_its_place_and_steals_no_permit() {
        let gate = gate(1, 1);
        let held = gate.enter().await.unwrap();
        let leaving = waiter(&gate).await;
        assert!(gate.enter().await.is_none(), "the one place is taken");
        leaving.abort();
        settle().await;
        assert_eq!((gate.active(), gate.queued()), (1, 0));
        let next = waiter(&gate).await;
        assert_eq!(gate.queued(), 1);
        drop(held);
        let next = next.await.unwrap().unwrap();
        assert_eq!(gate.active(), 1);
        drop(next);
        assert_eq!(gate.active(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_runs_out_removes_only_its_own_waiter() {
        // Start the two waiters staggered in time so the first hits the gate's
        // timeout while the second stays queued and receives the permit.
        let gate = gate(1, 2);
        let held = gate.enter().await.unwrap();
        let expired = waiter(&gate).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        let next = waiter(&gate).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        // Bounded, so a wait that never ends fails here and does not hang.
        let expired = tokio::time::timeout(Duration::from_secs(10), expired).await;
        assert!(expired.unwrap().unwrap().is_none());
        assert_eq!(gate.queued(), 1);
        drop(held);
        let next = next.await.unwrap().unwrap();
        drop(next);
        assert_eq!((gate.active(), gate.queued()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_of_zero_refuses_at_once() {
        // A zero-capacity queue refuses immediately while all permits are held.
        let gate = gate(1, 0);
        let held = gate.enter().await.unwrap();
        let started = tokio::time::Instant::now();
        assert!(gate.enter().await.is_none());
        assert_eq!(started.elapsed(), Duration::ZERO);
        drop(held);
        assert!(gate.enter().await.is_some());
    }
}
