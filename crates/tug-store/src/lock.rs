//! Exclusive advisory file lock ensuring one server owns a state directory at a time.
//!
//! Acquiring the lock creates an owner-only `lock` file inside the state
//! directory and records the holding process ID so concurrent startups can
//! report which process owns the directory.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process;

use crate::credentials::OWNER_ONLY;
use crate::error::Error;

/// The lock file's name in the state folder.
const FILE: &str = "lock";

/// Current status of a state directory's exclusive server lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// No process holds the lock, or the lock file does not exist yet.
    Free,
    /// Another process holds the lock, optionally carrying its PID from the
    /// lock file.
    Held(Option<u32>),
}

/// Probes whether the state directory lock is free or currently held by another process.
///
/// Never creates `dir` or modifies its lock file.
///
/// # Errors
///
/// Returns [`Error::File`] if an existing lock file cannot be opened or probed.
pub fn lock_state(dir: &Path) -> Result<LockState, Error> {
    let path = dir.join(FILE);
    let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LockState::Free),
        Err(source) => return Err(Error::File { path, source }),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(LockState::Free)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(LockState::Held(read_holder_pid(&mut file))),
        Err(std::fs::TryLockError::Error(source)) => Err(Error::File { path, source }),
    }
}

/// The lock on a state folder, held for as long as the value lives. It is
/// the system's lock on an open file, so it goes when the process dies,
/// however it dies, and a second open of the same folder, in this process
/// or another, fails at once.
#[derive(Debug)]
pub(crate) struct FolderLock {
    file: File,
}

impl Drop for FolderLock {
    fn drop(&mut self) {
        // Explicit `LOCK_UN` releases the BSD `flock` immediately even if a
        // sibling thread concurrently forked a child process that has not yet
        // reached `exec` (which keeps the open file description alive until
        // `O_CLOEXEC` fires).
        let _ = self.file.unlock();
    }
}

impl FolderLock {
    /// Takes the lock on `dir`, and writes this process's ID into the file
    /// so that a refused open can name the holder.
    pub(crate) fn take(dir: &Path) -> Result<FolderLock, Error> {
        let path = dir.join(FILE);
        let failed = |source| Error::File {
            path: path.clone(),
            source,
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(OWNER_ONLY)
            .open(&path)
            .map_err(failed)?;
        match file.try_lock() {
            Ok(()) => {
                file.set_len(0).map_err(failed)?;
                writeln!(file, "{}", process::id()).map_err(failed)?;
                Ok(FolderLock { file })
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::Locked {
                dir: dir.to_owned(),
                pid: read_holder_pid(&mut file),
            }),
            Err(std::fs::TryLockError::Error(source)) => Err(failed(source)),
        }
    }
}

fn read_holder_pid(file: &mut File) -> Option<u32> {
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    text.trim().parse().ok()
}
