//! Thread-local `tracing` capture for tests that inspect log output.
//!
//! `tracing` caches callsite interest once per process and rebuilds it whenever
//! a new dispatcher is registered. With only one dispatcher registered, a
//! callsite first hit on an unsubscribed thread stays disabled on the capturing
//! thread as well, causing secret-leak checks to miss events. Keeping a second
//! dispatcher registered forces `tracing-core` to evaluate per-thread default
//! subscribers for every callsite (`Dispatchers::rebuilder` and
//! `Rebuilder::for_each` in `tracing-core` 0.1.36, `src/callsite.rs`).

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Subscriber};

/// RAII guard that keeps a `tracing` subscriber installed on the current thread.
///
/// The first capture registers a process-wide secondary no-op dispatcher so
/// callsites reached on other test threads remain enabled here.
#[derive(Debug)]
#[must_use = "the capture ends when it is dropped"]
pub struct LogCapture {
    _default: DefaultGuard,
}

impl LogCapture {
    /// Installs `subscriber` as the thread-local default until the returned guard is dropped.
    pub fn of(subscriber: impl Subscriber + Send + Sync + 'static) -> LogCapture {
        // Registered before the capture's own, so that the capture's
        // registration finds two and works out every line already reached
        // from both.
        static SECOND: OnceLock<Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| Dispatch::new(NoSubscriber::default()));
        LogCapture {
            _default: tracing::subscriber::set_default(subscriber),
        }
    }
}

/// Thread-local log buffer recording each event as `<target> key=value ...`.
///
/// Field values are formatted with their `Debug` representation.
#[derive(Debug, Clone, Default)]
pub struct LogLines(Arc<Mutex<Vec<String>>>);

impl LogLines {
    /// Starts recording events logged on the current thread until [`LogCapture`] is dropped.
    ///
    /// On a Tokio current-thread runtime every task runs on this thread.
    /// Events emitted on other threads are not captured.
    pub fn record() -> (LogCapture, LogLines) {
        let lines = LogLines::default();
        (LogCapture::of(lines.clone()), lines)
    }

    /// Returns a snapshot of captured log lines in emission order.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns all captured log lines joined with newlines.
    #[must_use]
    pub fn text(&self) -> String {
        self.lines().join("\n")
    }
}

/// Writes each field of a line as ` name=value`.
struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

impl Subscriber for LogLines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = event.metadata().target().to_owned();
        event.record(&mut Fields(&mut line));
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(n: u32) {
        tracing::info!(n, "a line");
    }

    /// The race this module exists for: a thread that holds no subscriber
    /// reaches a line first, and the thread that records reaches it next.
    /// The one test of this binary that logs, so that no other test's
    /// dispatcher is registered while it runs.
    #[test]
    fn a_line_another_thread_reached_first_is_still_recorded() {
        let (capture, lines) = LogLines::record();
        std::thread::spawn(|| log(1)).join().unwrap();
        log(2);
        drop(capture);
        log(3);
        assert_eq!(
            lines.lines(),
            ["tug_testkit::log::tests message=a line n=2"]
        );
    }
}
