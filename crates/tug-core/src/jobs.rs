//! Background tasks spawned by [`Core::start`](crate::Core::start).
//!
//! Includes pool upkeep, zero-spend quota probing, keep-warm scheduling,
//! session title scanning, `config.toml` watching, the Tokio runtime stall
//! watchdog, `callback.net` sync, external credential import sync, and
//! API-key credit monitoring. Every task runs on the core's tracker and exits
//! when its cancellation token fires, so [`Core::shutdown`] stops and joins
//! them cleanly.
//!
//! Periodic loops wake at least every 30 seconds and re-read the wall clock
//! on each pass, bounding drift after host sleep-wake cycles.

mod config;
pub(crate) mod prober;
mod titles;
mod upkeep;
pub(crate) mod warmer;
mod watchdog;

use crate::core::Core;

/// Starts the background jobs on the core's tracker.
pub(crate) fn start(core: &Core) {
    let tasks = &core.inner().tasks;
    tasks.spawn(upkeep::run(core.clone()));
    tasks.spawn(prober::run(core.clone()));
    tasks.spawn(warmer::run(core.clone()));
    tasks.spawn(titles::run(core.clone()));
    tasks.spawn(config::run(core.clone()));
    tasks.spawn(watchdog::run(core.clone()));
    tasks.spawn(crate::sync::run_background(core.clone()));
    tasks.spawn(crate::import_sync::run(core.clone()));
    crate::credit::spawn_monitor(core.clone());
}

/// Waits for `pause`, and says `false` when the core stopped first.
async fn pause(core: &Core, pause: std::time::Duration) -> bool {
    let cancel = &core.inner().cancel;
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(pause) => true,
    }
}

#[cfg(test)]
mod tests;
