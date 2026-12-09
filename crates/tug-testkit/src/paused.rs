//! Preventing Tokio's paused clock from auto-advancing during loopback socket I/O.

use std::future::Future;
use std::time::Duration;

/// The longest [`clock_held`] holds the clock, in real time.
const HOLD_AT_MOST: Duration = Duration::from_secs(30);

/// Runs socket I/O future `io` while preventing Tokio's paused clock from auto-advancing.
///
/// Tokio auto-advances a paused clock to the next timer whenever all tasks are
/// idle, including while tasks wait for bytes in flight over loopback sockets.
/// On a busy machine, background timers (such as the 2-second config watcher)
/// can jump the clock mid-exchange and skew deadlines.
///
/// Spawning a short-lived blocking task suppresses auto-advance until `io`
/// finishes or 30 seconds of real time elapse, while still allowing tests to
/// advance virtual time explicitly with `tokio::time::advance`.
pub async fn clock_held<F: Future>(io: F) -> F::Output {
    let (done, held) = std::sync::mpsc::channel::<()>();
    let hold = tokio::task::spawn_blocking(move || {
        let _ = held.recv_timeout(HOLD_AT_MOST);
    });
    let output = io.await;
    drop(done);
    // Dropping `done` immediately wakes the blocking task.
    let _ = hold.await;
    output
}
