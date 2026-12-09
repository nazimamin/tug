//! Panic hook that records crash metadata to `<state_dir>/crash.log` without
//! ever reading or writing a panic payload.
//!
//! Installed strictly inside `serve::start` after the state folder's
//! permissions have been verified (`0700`) and its lock is held, never in
//! `main.rs`, so CLI commands never touch `crash.log`. Each entry holds only a
//! UTC Unix epoch timestamp, Tug's version, the panicking thread's name, and
//! the source location. Panic payloads are ignored so messages from
//! dependencies can never leak tokens, keys, or email addresses.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use nix::fcntl::OFlag;
use tug_protocol::Text;

/// The file inside the state folder that receives panic metadata.
const CRASH_LOG_NAME: &str = "crash.log";
/// Stop appending once the crash log reaches 64 KiB so repeated panics cannot
/// fill the disk.
const CRASH_LOG_MAX: u64 = 64 * 1024;

#[derive(Debug)]
struct Target {
    id: u64,
    path: PathBuf,
}

fn targets() -> &'static Mutex<Vec<Target>> {
    static TARGETS: OnceLock<Mutex<Vec<Target>>> = OnceLock::new();
    TARGETS.get_or_init(|| Mutex::new(Vec::new()))
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Active registration of `<state_dir>/crash.log` with the process panic hook.
/// Dropping the guard removes this server's crash log path so parallel tests
/// and stopped servers never write to stale state folders.
#[derive(Debug)]
pub(super) struct CrashGuard {
    id: u64,
}

impl Drop for CrashGuard {
    fn drop(&mut self) {
        let mut stack = targets().lock().unwrap_or_else(PoisonError::into_inner);
        stack.retain(|target| target.id != self.id);
    }
}

/// Registers `state_dir/crash.log` with the chained panic hook and returns a
/// guard that unregisters it on drop.
pub(super) fn install(state_dir: &Path) -> CrashGuard {
    ensure_hook_installed();
    let id = next_id();
    let path = state_dir.join(CRASH_LOG_NAME);
    targets()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Target { id, path });
    CrashGuard { id }
}

/// Installs the chained panic hook once per process, keeping the previous hook
/// so standard panic reporting stays intact.
fn ensure_hook_installed() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic(info);
            previous(info);
        }));
    });
}

/// Records safe metadata from `info` to every active crash log target. Never
/// blocks on a held lock, never reads `info.payload()`, and ignores I/O errors
/// so a panic hook can never double-panic.
fn record_panic(info: &PanicHookInfo<'_>) {
    let paths: Vec<PathBuf> = match targets().try_lock() {
        Ok(stack) => stack.iter().map(|target| target.path.clone()).collect(),
        Err(_) => return,
    };
    if paths.is_empty() {
        return;
    }
    let current = std::thread::current();
    let thread = current.name().unwrap_or("unnamed");
    let location = info
        .location()
        .map(|location| (location.file(), location.line(), location.column()));
    for path in paths {
        let _ = write_entry(&path, env!("CARGO_PKG_VERSION"), thread, location);
    }
}

/// Appends one sanitized panic line to `path` with `O_NOFOLLOW` and mode
/// `0600`, checking the opened file's metadata so there is no TOCTOU race and
/// stopping once the file reaches [`CRASH_LOG_MAX`].
fn write_entry(
    path: &Path,
    version: &str,
    thread: &str,
    location: Option<(&str, u32, u32)>,
) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() >= CRASH_LOG_MAX {
        return Ok(());
    }
    let line = format_entry(SystemTime::now(), version, thread, location);
    file.write_all(line.as_bytes())
}

/// Formats one single-line entry containing only UTC epoch seconds, version,
/// sanitized thread name and source location.
fn format_entry(
    now: SystemTime,
    version: &str,
    thread: &str,
    location: Option<(&str, u32, u32)>,
) -> String {
    let epoch = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let version = Text::new(version);
    let thread_text = Text::new(thread);
    let thread = if thread_text.is_empty() {
        "unnamed"
    } else {
        thread_text.as_str()
    };
    match location {
        Some((file, line, column)) => {
            let file = Text::new(file);
            format!(
                "epoch={epoch} version={version} thread={thread} location={file}:{line}:{column}\n"
            )
        }
        None => format!("epoch={epoch} version={version} thread={thread} location=unknown\n"),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn trigger_panic(thread_name: &str, message: &'static str) {
        let panicked = std::thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || std::panic::catch_unwind(|| panic!("{message}")))
            .unwrap()
            .join()
            .unwrap();
        assert!(panicked.is_err());
    }

    /// The installed panic hook creates `crash.log` with mode `0600`, writes
    /// only timestamp, version, thread name and location, never writes the
    /// panic payload, and stops writing once the guard drops.
    #[test]
    fn panic_hook_writes_0600_entry_without_payload_and_clears_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CRASH_LOG_NAME);
        let guard = install(dir.path());

        let secret = "sk-ant-secret-payload-must-never-be-logged";
        trigger_panic("crash-test-worker", secret);

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let written = std::fs::read_to_string(&path).unwrap();
        let [line] = written.lines().collect::<Vec<_>>()[..] else {
            panic!("expected one line:\n{written}");
        };
        let version = format!("version={}", env!("CARGO_PKG_VERSION"));
        for needle in [
            "epoch=",
            version.as_str(),
            "thread=crash-test-worker",
            "location=",
            "crash.rs:",
        ] {
            assert!(line.contains(needle), "missing `{needle}` in `{line}`");
        }
        assert!(!written.contains(secret), "panic payload leaked: {written}");

        drop(guard);
        trigger_panic("after-drop-worker", "second panic after drop");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    }

    /// `O_NOFOLLOW` refuses both a symlink to an existing file and a dangling
    /// symlink without creating or modifying either target.
    #[test]
    fn write_entry_refuses_symlinks_without_modifying_target() {
        let dir = tempfile::tempdir().unwrap();

        let existing = dir.path().join("target.txt");
        std::fs::write(&existing, "untouched").unwrap();
        let link = dir.path().join(CRASH_LOG_NAME);
        symlink(&existing, &link).unwrap();

        let err = write_entry(&link, "0.1.0", "worker", Some(("src/serve.rs", 10, 5))).unwrap_err();
        assert!(err.raw_os_error().is_some(), "{err}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "untouched");

        std::fs::remove_file(&link).unwrap();
        let missing = dir.path().join("does-not-exist.txt");
        symlink(&missing, &link).unwrap();

        assert!(write_entry(&link, "0.1.0", "worker", None).is_err());
        assert!(!missing.exists());
    }

    /// Once `crash.log` reaches 64 KiB, further panic entries are ignored so
    /// the file cannot grow without bound.
    #[test]
    fn write_entry_stops_appending_at_64_kib() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CRASH_LOG_NAME);
        let at_cap = vec![b'x'; usize::try_from(CRASH_LOG_MAX).unwrap()];
        std::fs::write(&path, &at_cap).unwrap();

        write_entry(&path, "0.1.0", "worker", Some(("src/serve.rs", 1, 1))).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), CRASH_LOG_MAX);

        let growing = dir.path().join("growing.log");
        let mut last_len = 0_u64;
        for _ in 0..2_000 {
            write_entry(&growing, "0.1.0", "worker", Some(("src/serve.rs", 42, 7))).unwrap();
            let len = std::fs::metadata(&growing).unwrap().len();
            if len == last_len && len >= CRASH_LOG_MAX {
                break;
            }
            last_len = len;
        }
        let capped_len = std::fs::metadata(&growing).unwrap().len();
        assert!(capped_len >= CRASH_LOG_MAX, "{capped_len}");
        write_entry(&growing, "0.1.0", "worker", Some(("src/serve.rs", 42, 7))).unwrap();
        assert_eq!(std::fs::metadata(&growing).unwrap().len(), capped_len);
    }

    /// Control characters in a thread name are stripped and a missing location
    /// renders as `unknown`.
    #[test]
    fn write_entry_sanitizes_thread_and_handles_missing_location() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CRASH_LOG_NAME);

        write_entry(&path, "0.1.0", "bad\n\x1b[31mname", None).unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 1, "{written}");
        assert!(lines[0].contains("thread=bad name"), "{written}");
        assert!(lines[0].ends_with(" location=unknown"), "{written}");
        assert!(!lines[0].chars().any(char::is_control), "{written}");
    }
}
