//! The watcher of the settings file. Every 2 seconds it asks, off the async
//! threads, for the file's size, modification time and permissions. It reloads
//! the settings through the queue, as `tug reload` does, once a look finds the
//! same stamp as the look before it and that stamp differs from the one it last
//! had read. A file caught in the middle of a save, partly written, gone or
//! empty, is left alone until it has stopped changing, and an edit takes effect
//! two to four seconds after it is saved. `Core::reload` reads at once: whoever
//! asks for it has finished writing.
//!
//! The first look settles like the others, and the second, two seconds after
//! startup, triggers a reload if the file changed since startup. That initial
//! change is debounced like any other so partial writes are skipped. A watched
//! reload is a no-op when the file matches the settings in force. A file that
//! stays missing, empty, or unreadable is refused by the reload while active
//! settings remain in force. File permissions are part of the stamp so fixing
//! permissions clears a read fault without resaving.

use std::fs::{self, Permissions};
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::core::Core;
use crate::error::Error;

/// How often the file is looked at.
const EVERY: Duration = Duration::from_secs(2);

/// What a look at the file saw: its size, modification time and
/// permissions, or `None` when it is missing or cannot be looked at, which a
/// reload then reports.
type Stamp = Option<(u64, Option<SystemTime>, Permissions)>;

/// The job: a look at start, then one every 2 seconds until the core stops.
pub(super) async fn run(core: Core) {
    let path = core.with(|state, _, _| state.file.path().to_owned());
    // What the look before this one saw, and what the file was when the
    // watcher last had it read.
    let mut before: Option<Stamp> = None;
    let mut read: Option<Stamp> = None;
    loop {
        let Some(looked) = look(&core, &path).await else {
            return;
        };
        let settled = before.as_ref() == Some(&looked);
        if settled && read.as_ref() != Some(&looked) {
            if !reload(&core).await {
                return;
            }
            read = Some(looked.clone());
        }
        before = Some(looked);
        if !super::pause(&core, EVERY).await {
            return;
        }
    }
}

/// A look at the file at `path`, off the async threads, or `None` when the
/// core stopped first.
async fn look(core: &Core, path: &Path) -> Option<Stamp> {
    let path = path.to_owned();
    tokio::select! {
        biased;
        () = core.inner().cancel.cancelled() => None,
        looked = core.blocking(move || stamp(&path)) => looked,
    }
}

/// The reload, through the queue. Says `false` when the core is stopping.
/// A reload the pool refused would be refused again, so it is not tried
/// until the file changes once more.
async fn reload(core: &Core) -> bool {
    let Err(error) = core.reload_watched().await else {
        return true;
    };
    if matches!(error, Error::Stopping) {
        return false;
    }
    tracing::error!(%error, "the settings file could not be reloaded");
    true
}

/// The size, modification time and permissions of the file at `path`,
/// following a symbolic link, as an edit writes at the link's target.
fn stamp(path: &Path) -> Stamp {
    let found = fs::metadata(path).ok()?;
    Some((found.len(), found.modified().ok(), found.permissions()))
}

#[cfg(test)]
mod tests;
