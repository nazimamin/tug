//! Bounded-shutdown Tokio runtime builder for `tug`.
//!
//! Dropping a default Tokio runtime (including `#[tokio::main]`) waits
//! indefinitely for every task on the blocking thread pool. Because system DNS
//! lookups run on the blocking pool and cannot be cancelled, a stalled
//! resolver lookup would hang process exit. Building the runtime manually and
//! calling `shutdown_timeout(END_WAIT)` guarantees prompt exit while still
//! letting normal cleanup finish.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Builder;

use crate::error::Error;

/// Idle lifetime for blocking-pool threads before exiting so burst worker
/// stacks and thread-local caches are released after traffic settles.
const BLOCKING_KEEP_ALIVE: Duration = Duration::from_secs(2);

/// Upper bound on Tokio worker threads so high-core-count machines do not
/// allocate excessive stacks and allocator caches for local proxy workloads.
const MAX_WORKERS: usize = 8;

/// Optional lifecycle hooks installed on Tokio runtime worker and blocking
/// threads.
#[derive(Default)]
pub struct Hooks {
    /// Invoked once when each worker or blocking thread starts.
    pub on_thread_start: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("on_thread_start", &self.on_thread_start.is_some())
            .finish()
    }
}

/// Maximum time runtime teardown waits for lingering blocking-pool tasks after
/// the main future returns.
///
/// By the time a command future completes, all critical work (such as flushing
/// the store or waiting on a child process) has already finished. Any task
/// still running on the blocking pool is typically an orphaned DNS lookup from
/// a closed connection. Waiting one second lets responsive lookups finish
/// cleanly without stalling process exit on hung resolvers.
pub const END_WAIT: Duration = Duration::from_secs(1);

/// Runs `work` on a multi-threaded Tokio runtime with bounded teardown.
///
/// Enables I/O, timer, and Unix signal drivers, runs `work` to completion, and
/// then shuts down the runtime with [`END_WAIT`].
///
/// # Errors
///
/// Returns [`Error::Runtime`] if the Tokio runtime cannot be built.
pub fn run<F: Future>(work: F) -> Result<F::Output, Error> {
    run_with_hooks(Hooks::default(), work)
}

/// Runs `work` on a multi-threaded Tokio runtime with custom thread [`Hooks`].
///
/// Behaves identically to [`run`], additionally installing any thread startup
/// callback configured in `hooks` before spawning runtime threads.
///
/// # Errors
///
/// Returns [`Error::Runtime`] if the Tokio runtime cannot be built.
pub fn run_with_hooks<F: Future>(hooks: Hooks, work: F) -> Result<F::Output, Error> {
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(MAX_WORKERS);
    let mut builder = Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .enable_all()
        .thread_keep_alive(BLOCKING_KEEP_ALIVE);
    if let Some(on_start) = hooks.on_thread_start {
        builder.on_thread_start(move || on_start());
    }
    let runtime = builder.build().map_err(Error::Runtime)?;
    let output = runtime.block_on(work);
    runtime.shutdown_timeout(END_WAIT);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;

    /// A blocking task that never ends, as a lookup the resolver never
    /// answers, keeps the end of the program no longer than the bound.
    #[test]
    fn a_blocking_task_that_never_ends_holds_the_end_no_longer_than_the_bound() {
        let (release, held) = mpsc::channel::<()>();
        let (done, ended) = mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let output = run(async move {
                // A task on the blocking pool that nothing will ever end:
                // its sender is held by the test.
                drop(tokio::task::spawn_blocking(move || held.recv()));
                7
            });
            drop(done.send(output.map_err(|error| error.to_string())));
        });

        let output = ended
            .recv_timeout(END_WAIT + Duration::from_secs(3))
            .expect("the end waited for a blocking task that never ends");

        assert_eq!(output, Ok(7));
        let took = started.elapsed();
        assert!(took < END_WAIT + Duration::from_secs(1), "{took:?}");
        // The task can end now, so no thread outlives the test binary's
        // other tests.
        drop(release);
    }

    #[test]
    fn runtime_caps_worker_threads_to_max_workers() {
        let workers = run(async { tokio::runtime::Handle::current().metrics().num_workers() })
            .expect("runtime builds");
        assert!((1..=MAX_WORKERS).contains(&workers), "workers={workers}");
    }
}
