//! Background reader for Claude Code session titles.
//!
//! Runs every 30 seconds and whenever a session sends its first request while
//! `proxy.session_titles.enabled` is true, keeping titles cached in memory so
//! session list API queries perform no disk I/O.
//!
//! `tug-providers` resolves transcript and sidecar paths and parses file
//! contents. This job selects due sessions, reads files on a blocking thread,
//! and stores sanitized [`Text`] titles (no control characters or escape
//! sequences, capped at 200 characters).
//!
//! One pass:
//!
//! 1. With the lock, at most 64 sessions are listed that are active, with a
//!    request in flight or seen in the last two minutes, and whose files were
//!    never read or were read 30 seconds ago or more. Only a session ID that is
//!    a UUID is listed, so that nothing else reaches the file system.
//! 2. In one blocking task, for each session: with a known project folder, that
//!    folder alone is read. Otherwise every folder of the projects folder is
//!    tried, in the order of their names. In each, the rename sidecar wins,
//!    then the last 64 KiB of the transcript. The first title found wins.
//! 3. With the lock, each title is kept with the folder that gave it and
//!    the time. A title that changed sends `SessionTitled`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tug_domain::{SessionId, Text};
use tug_providers::{
    TRANSCRIPT_TAIL, TitleFiles, projects_dir, read_sidecar, read_transcript_tail,
};

use crate::core::Core;
use crate::event::Event;
use crate::session::TitleDue;

/// How often a pass runs and how long a cached title stays fresh before being
/// re-read so session renames reach the TUI without a restart.
const EVERY: Duration = Duration::from_secs(30);
/// Maximum sessions scanned in a single pass.
const PER_PASS: usize = 64;
/// Maximum bytes read from a rename sidecar JSON file.
const SIDECAR_MAX: u64 = 64 * 1024;

/// A session whose files one pass reads, with the projects directory it looks
/// in when no project folder is cached yet.
#[derive(Debug)]
struct Wanted {
    session: SessionId,
    project: Option<PathBuf>,
    projects_dir: PathBuf,
}

/// What a read of one session's files found: a title and the project
/// folder it was in, or nothing.
#[derive(Debug)]
struct Found {
    session: SessionId,
    title: Option<(Text, PathBuf)>,
}

/// The job: a pass at start, then one every 30 seconds, and one as soon as
/// a session sends its first request, until the core stops.
pub(super) async fn run(core: Core) {
    let inner = core.inner();
    loop {
        if !core.read_titles().await {
            return;
        }
        tokio::select! {
            biased;
            () = inner.cancel.cancelled() => return,
            () = inner.titles.notified() => {}
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

impl Core {
    /// One pass of the title job. It does nothing while
    /// `proxy.session_titles.enabled` is off in the settings in force, and
    /// takes no lock while it reads. Says `false` when the core stopped
    /// during the read.
    async fn read_titles(&self) -> bool {
        let default = &self.inner().claude_config_dir;
        let wanted = self.with(|state, _, now| {
            let proxy = state.file.config().proxy();
            if !proxy.session_titles_enabled() {
                return Vec::new();
            }
            let override_dir = proxy.session_titles_projects_dir().map(Path::to_path_buf);
            let due = state.sessions.titles_due(now, EVERY, PER_PASS, readable);
            due.into_iter()
                .map(
                    |TitleDue {
                         session,
                         launch,
                         project,
                     }| {
                        let projects = override_dir.clone().unwrap_or_else(|| {
                            let config_dir = launch
                                .and_then(|launch| state.launches.config_dir(launch))
                                .unwrap_or_else(|| default.clone());
                            projects_dir(&config_dir)
                        });
                        Wanted {
                            session,
                            project,
                            projects_dir: projects,
                        }
                    },
                )
                .collect()
        });
        if wanted.is_empty() {
            return true;
        }
        let cancel = &self.inner().cancel;
        let found = tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            found = self.blocking(move || read_all(wanted)) => found,
        };
        let Some(found) = found else {
            return true;
        };
        self.with(|state, changed, now| {
            for Found { session, title } in found {
                let (title, project) = title.unzip();
                if state.sessions.titled(&session, title, project, now) {
                    if let Some(save) = state.sessions.to_save(&session) {
                        changed.save_session(save);
                    }
                    changed.event(Event::SessionTitled { session });
                }
            }
        });
        true
    }
}

/// Whether `session`'s files may be looked for: only when its ID is a UUID,
/// which [`TitleFiles::new`] checks before it builds a path. The folder
/// given here is never read.
fn readable(session: &SessionId) -> bool {
    TitleFiles::new(Path::new(""), session).is_some()
}

/// Step 2 of a pass, as plain blocking code: the title of each session in
/// `wanted`. Each projects folder is listed once for the pass.
fn read_all(wanted: Vec<Wanted>) -> Vec<Found> {
    let mut listed: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    wanted
        .into_iter()
        .map(
            |Wanted {
                 session,
                 project,
                 projects_dir,
             }| {
                let title = match project {
                    Some(project) => title_in(&project, &session).map(|title| (title, project)),
                    None => listed
                        .entry(projects_dir)
                        .or_insert_with_key(|dir| projects(dir))
                        .iter()
                        .find_map(|project| {
                            title_in(project, &session).map(|title| (title, project.clone()))
                        }),
                };
                Found { session, title }
            },
        )
        .collect()
}

/// Lists real subdirectories under `projects`, sorted deterministically by
/// name and excluding symlinks. Returns an empty list if unreadable.
fn projects(projects: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(projects) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    found.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    found
}

/// `session`'s title in `project`: its rename sidecar's, which wins, else the
/// last title record in its transcript's last 64 KiB. `None` unless the session
/// ID is a UUID, before any path is touched.
fn title_in(project: &Path, session: &SessionId) -> Option<Text> {
    let files = TitleFiles::new(project, session)?;
    let renamed = read_head(files.sidecar(), SIDECAR_MAX)
        .as_deref()
        .and_then(read_sidecar);
    renamed.or_else(|| {
        let (tail, from_start) = read_tail(files.transcript(), TRANSCRIPT_TAIL)?;
        read_transcript_tail(&tail, from_start)
    })
}

/// Opens `path` for reading when it is a plain file. A FIFO or a device
/// there is not opened, as opening one can wait for good.
fn open_file(path: &Path) -> Option<File> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    File::open(path).ok()
}

/// At most the first `max` bytes of the file at `path`.
fn read_head(path: &Path, max: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    open_file(path)?.take(max).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// At most the last `max` bytes of the file at `path`, and whether they start
/// at its first byte.
fn read_tail(path: &Path, max: u64) -> Option<(Vec<u8>, bool)> {
    let mut file = open_file(path)?;
    let size = file.metadata().ok()?.len();
    let start = size.saturating_sub(max);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes).ok()?;
    Some((bytes, start == 0))
}

#[cfg(test)]
mod tests;
