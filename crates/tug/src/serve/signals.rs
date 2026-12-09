//! Unix shutdown signal handling for `tug serve`.
//!
//! Captures `SIGINT` (terminal interrupt), `SIGTERM` (service manager stop),
//! and `SIGHUP` (controlling terminal closed):
//!
//! - First signal: initiates graceful shutdown.
//! - Second signal: cuts open proxy and control connections immediately while
//!   waiting for any in-flight token refresh to persist.
//! - Third signal: terminates the process immediately.

use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::error::Error;

/// The three signals, taken from their default action, which ends the
/// process where it stands.
#[derive(Debug)]
pub(super) struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    /// Takes the three. From here on each is delivered to [`Signals::next`]
    /// and no longer ends the process by itself.
    ///
    /// # Errors
    ///
    /// [`Error::Signals`] when a handler cannot be set.
    pub(super) fn take() -> Result<Signals, Error> {
        let take = |kind| signal(kind).map_err(Error::Signals);
        Ok(Signals {
            interrupt: take(SignalKind::interrupt())?,
            terminate: take(SignalKind::terminate())?,
            hangup: take(SignalKind::hangup())?,
        })
    }

    /// Waits for the next of the three, and gives its name. Dropping the
    /// wait loses nothing: a signal that comes meanwhile is kept for the
    /// next call.
    pub(super) async fn next(&mut self) -> &'static str {
        // `recv` gives `None` only once its stream can never deliver again,
        // which a process-wide handler never does; such a branch is left out
        // of the race, and with none left the wait never ends.
        tokio::select! {
            Some(()) = self.interrupt.recv() => "SIGINT",
            Some(()) = self.terminate.recv() => "SIGTERM",
            Some(()) = self.hangup.recv() => "SIGHUP",
            else => std::future::pending().await,
        }
    }
}
