//! The config file on disk: read whole, and written whole through one
//! function that holds a lock file while it writes and refuses when the
//! file changed after it was read.

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::edit::Edit;
use crate::error::Error;

/// The config file as it was read: its path, its text and the config it
/// holds. The text is also the file's fingerprint: an edit compares it with
/// the bytes on disk before it writes, so a change made after the read, by
/// a person or another command, is never lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile {
    path: PathBuf,
    /// `None` when there was no file.
    text: Option<String>,
    config: Config,
}

impl ConfigFile {
    /// Reads and checks the file at `path`. A missing file is no error: it
    /// holds the defaults.
    ///
    /// # Errors
    ///
    /// [`Error::Read`] when the file exists and cannot be read,
    /// [`Error::NotText`] when it is not UTF-8, and the check's error when
    /// its text does not pass.
    pub fn read(path: &Path) -> Result<ConfigFile, Error> {
        let text = read_text(path)?;
        let config = match &text {
            Some(text) => text.parse()?,
            None => Config::default(),
        };
        Ok(ConfigFile {
            path: path.to_owned(),
            text,
            config,
        })
    }

    /// The file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's text, empty when there was no file.
    #[must_use]
    pub fn text(&self) -> &str {
        self.text.as_deref().unwrap_or("")
    }

    /// Whether there was a file.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.text.is_some()
    }

    /// The config the file holds.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Makes `edit` and writes the file whole: to the temporary file named
    /// as the file with `.tmp` added, beside it, synced, then renamed over
    /// the old one, and the folder synced, so a crash leaves the old file or
    /// the new one and never half of one. A crash before the rename leaves
    /// the temporary file, which no read looks at and the next edit
    /// replaces. A symbolic link is followed and kept, also one to a file
    /// not there yet, the file keeps its permissions, and a new file and its
    /// folder are made. An edit that changes nothing writes nothing and
    /// takes no lock.
    ///
    /// A write holds the lock file named as the file the links lead to with
    /// `.lock` added, beside it, from its check of the disk until its rename is done or
    /// has failed. A second edit waits for it, up to [`LOCK_WAIT`], then
    /// finds the file changed and is refused, so no edit reported as done is
    /// lost to another. The system lets go of the lock when the process that
    /// holds it ends, killed or not. The lock file stays, empty: one that was
    /// removed while a writer waited on it would let a third writer take a
    /// new one, and the two would hold "the" lock at once.
    ///
    /// An editor saving the file by hand takes no lock. The check against
    /// the disk still refuses an edit of what was there before that save,
    /// but a save that lands between the check and the rename is lost. That
    /// gap is as long as one write of a small file.
    ///
    /// # Errors
    ///
    /// The errors of [`Edit::apply`]. [`Error::Changed`] when the file on
    /// disk is no longer the one read: read it again and make the edit
    /// again. [`Error::LockHeld`] when another edit held the lock for the
    /// whole wait. [`Error::Lock`] when the lock file cannot be made or
    /// taken. [`Error::Read`] or [`Error::Write`] when the disk refuses.
    pub fn edit(&self, edit: &Edit) -> Result<ConfigFile, Error> {
        self.edit_within(std::slice::from_ref(edit), LOCK_WAIT)
    }

    /// Applies `edits` in order to the text that was read, then writes the
    /// result atomically once.
    ///
    /// Each edit sees the output of the previous edit, so relative priorities
    /// account for earlier edits in the same batch. If any edit fails, nothing
    /// is written. Like [`ConfigFile::edit`], the write acquires the sibling
    /// lock file, polling every 25 ms until `wait` elapses. If the lock stays
    /// held past `wait`, Tug aborts without writing rather than risking a lost
    /// update.
    ///
    /// # Errors
    ///
    /// Returns any error from [`ConfigFile::edit`], including
    /// [`Error::LockHeld`] once `wait` has elapsed.
    pub fn edit_within(&self, edits: &[Edit], wait: Duration) -> Result<ConfigFile, Error> {
        let mut text = Cow::Borrowed(self.text());
        let mut config = Cow::Borrowed(&self.config);
        for edit in edits {
            let (edited, read) = edit.apply_checked(&text)?;
            text = Cow::Owned(edited);
            config = Cow::Owned(read);
        }
        if text == self.text() {
            self.check_unchanged()?;
            return Ok(self.clone());
        }
        let lock = lock(&resolve(&self.path), wait)?;
        self.check_unchanged()?;
        write_whole(&self.path, &text)?;
        drop(lock);
        Ok(ConfigFile {
            path: self.path.clone(),
            text: Some(text.into_owned()),
            config: config.into_owned(),
        })
    }

    /// Refuses when the bytes on disk are not the ones read.
    fn check_unchanged(&self) -> Result<(), Error> {
        let on_disk = read_bytes(&self.path)?;
        if on_disk.as_deref() == self.text.as_ref().map(String::as_bytes) {
            Ok(())
        } else {
            Err(Error::Changed {
                path: self.path.clone(),
            })
        }
    }
}

/// How long [`ConfigFile::edit`] tries the lock file another edit holds
/// before it gives up.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);

/// How often a held lock file is tried again.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Acquires an OS file lock on `<path>.lock`, polling every [`LOCK_POLL`]
/// until `wait` elapses, and creates the parent folder if missing.
///
/// The lock is released automatically when the returned file handle is dropped
/// or if the holding process exits, so a crashed writer cannot leave a stale
/// lock behind.
fn lock(path: &Path, wait: Duration) -> Result<File, Error> {
    fs::create_dir_all(folder_of(path)).map_err(|source| Error::Write {
        path: path.to_owned(),
        source,
    })?;
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let lock = PathBuf::from(name);
    let failed = |source| Error::Lock {
        path: lock.clone(),
        source,
    };
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    // Owner-only permissions prevent other local users from holding the lock
    // and blocking config edits.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&lock).map_err(failed)?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(source)) => return Err(failed(source)),
        }
        let waited = started.elapsed();
        if waited >= wait {
            return Err(Error::LockHeld { path: lock, waited });
        }
        thread::sleep(LOCK_POLL.min(wait - waited));
    }
}

/// How many symbolic links [`resolve`] follows, the most the system follows
/// on Linux and on macOS (`MAXSYMLINKS`).
const MAX_LINKS: usize = 40;

/// Resolves a chain of symbolic links for `path`, even if the final target
/// does not exist yet.
///
/// Keeping the target resolved ensures symlinks stay intact on atomic rename
/// and all links to the same target share one sibling `.lock` file. Non-link
/// paths return unchanged, and links in parent directories are left to the OS.
fn resolve(path: &Path) -> PathBuf {
    let mut at = path.to_owned();
    for _ in 0..MAX_LINKS {
        match fs::read_link(&at) {
            Ok(target) => at = folder_of(&at).join(target),
            Err(_) => return at,
        }
    }
    at
}

/// The folder that holds `path`, the current one for a bare file name.
fn folder_of(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        Some(_) | None => Path::new("."),
    }
}

fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

fn read_text(path: &Path) -> Result<Option<String>, Error> {
    read_bytes(path)?
        .map(|bytes| {
            String::from_utf8(bytes).map_err(|_| Error::NotText {
                path: path.to_owned(),
            })
        })
        .transpose()
}

/// Atomically replaces `path` with `text` via `<target>.tmp`.
///
/// Syncs the temporary file, renames it over the target, and syncs the parent
/// directory so the rename is durable when the call returns. Because callers
/// hold the sibling `.lock` file, a single fixed `.tmp` name is safe and
/// avoids accumulating leftover files if a writer is killed mid-write.
fn write_whole(path: &Path, text: &str) -> Result<(), Error> {
    let failed = |source| Error::Write {
        path: path.to_owned(),
        source,
    };
    // A link is written at its target, so the link survives, also when the
    // target is not there yet.
    let target = resolve(path);
    let folder = folder_of(&target);
    fs::create_dir_all(folder).map_err(failed)?;
    let mut name = target.as_os_str().to_owned();
    name.push(".tmp");
    let temporary = PathBuf::from(name);
    let written = create_temporary(&temporary).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        if let Ok(old) = fs::metadata(&target) {
            file.set_permissions(old.permissions())?;
        }
        sync(&file)?;
        rename(&temporary, &target)?;
        sync(&File::open(folder)?)
    });
    if written.is_err() {
        // Never leave a copy of the config beside it.
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(failed)
}

fn sync(file: &File) -> std::io::Result<()> {
    trace::step("sync");
    file.sync_all()
}

fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    trace::step("rename");
    fs::rename(from, to)
}

/// The order of the steps of a whole-file write, for the test that makes
/// sure no step is skipped: a missing sync loses nothing when a process is
/// killed, only when the machine loses power, so no kill test can see one.
#[cfg(test)]
mod trace {
    use std::cell::RefCell;

    thread_local! {
        static STEPS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn step(name: &'static str) {
        STEPS.with_borrow_mut(|steps| steps.push(name));
    }

    pub(super) fn take() -> Vec<&'static str> {
        STEPS.with_borrow_mut(std::mem::take)
    }
}

#[cfg(not(test))]
mod trace {
    pub(super) fn step(_: &'static str) {}
}

/// Makes the temporary file at `path` new, readable and writable by the
/// user alone from its first byte. A file or a link left at that name by a
/// writer that died is removed first: its mode could be looser, and a link
/// is never written through.
fn create_temporary(path: &Path) -> std::io::Result<File> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;
    use tug_domain::{AccountName, Bucket, Ratio};

    use super::*;
    use crate::edit::{Place, ThresholdEdit, ThresholdKey};

    fn name(name: &str) -> AccountName {
        AccountName::new(name).unwrap()
    }

    const TEXT: &str = "# Mine.\n[pool]\nhold_seconds = 0 # none\n";

    fn folder() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn files_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_file_holds_the_defaults_and_an_edit_makes_it_and_its_folder() {
        let folder = folder();
        let path = folder.path().join("tug").join("config.toml");
        let file = ConfigFile::read(&path).unwrap();
        assert!(!file.exists());
        assert_eq!(file.text(), "");
        assert_eq!(file.config(), &Config::default());

        let edited = file.edit(&Edit::HoldSeconds(60)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[pool]\nhold_seconds = 60\n"
        );
        assert!(edited.exists());
        assert_eq!(edited.path(), path);
        assert_eq!(edited.config().pool().hold(), Duration::from_secs(60));
        assert_eq!(edited, ConfigFile::read(&path).unwrap());
    }

    #[test]
    fn an_edit_writes_the_whole_file_and_leaves_its_lock_file_and_no_temporary_file() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        file.edit(&Edit::HoldSeconds(3600)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Mine.\n[pool]\nhold_seconds = 3600 # none\n"
        );
        assert_eq!(files_in(folder.path()), ["config.toml", "config.toml.lock"]);
        assert_eq!(
            fs::read(folder.path().join("config.toml.lock")).unwrap(),
            b""
        );
    }

    /// A writer killed between its temporary file and its rename leaves
    /// that file behind. The config is still whole, a read never looks at
    /// the temporary file, and the next edit writes over it and leaves
    /// none.
    #[cfg(unix)]
    #[test]
    fn an_edit_that_finds_a_dead_writers_temporary_file_replaces_it_and_leaves_none() {
        use std::os::unix::fs::PermissionsExt;

        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let stale = folder.path().join("config.toml.tmp");
        fs::write(
            &stale,
            "[pool]\nhold_seconds = 99 # half of a dead writer's\n",
        )
        .unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o666)).unwrap();

        let file = ConfigFile::read(&path).unwrap();
        assert_eq!(file.text(), TEXT);
        file.edit(&Edit::HoldSeconds(60)).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Mine.\n[pool]\nhold_seconds = 60 # none\n"
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(files_in(folder.path()), ["config.toml", "config.toml.lock"]);
    }

    /// The temporary file is the user's alone before its first byte, and
    /// takes the config's own mode only once it is written, so the text is
    /// never open to more users than the config is. One a dead writer left,
    /// with whatever mode it had by then, is not reused.
    #[cfg(unix)]
    #[test]
    fn the_temporary_file_is_made_new_and_the_users_alone() {
        use std::os::unix::fs::PermissionsExt;

        let folder = folder();
        let temporary = folder.path().join("config.toml.tmp");
        fs::write(&temporary, "left by a dead writer\n").unwrap();
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o666)).unwrap();

        let made = create_temporary(&temporary).unwrap();

        let mode = made.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(made.metadata().unwrap().len(), 0);
    }

    /// A link at the temporary file's name, left or planted, is removed
    /// and never written through: the file it points at keeps its text.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_temporary_files_name_is_never_written_through() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let elsewhere = folder.path().join("elsewhere");
        fs::write(&elsewhere, "theirs\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder.path().join("config.toml.tmp")).unwrap();

        ConfigFile::read(&path)
            .unwrap()
            .edit(&Edit::HoldSeconds(60))
            .unwrap();

        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "theirs\n");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Mine.\n[pool]\nhold_seconds = 60 # none\n"
        );
        assert_eq!(
            files_in(folder.path()),
            ["config.toml", "config.toml.lock", "elsewhere"]
        );
    }

    #[test]
    fn an_edit_is_refused_when_its_lock_file_cannot_be_made() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        // A folder where the lock file goes cannot be opened as a file by
        // any user, the superuser included, as a read-only folder can.
        let lock = folder.path().join("config.toml.lock");
        fs::create_dir(&lock).unwrap();
        let reason = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .unwrap_err();
        assert_eq!(
            file.edit(&Edit::HoldSeconds(60)).unwrap_err().to_string(),
            format!(
                "cannot take the lock file {} for the config file: {reason}",
                lock.display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), TEXT);
    }

    #[test]
    fn an_edit_is_refused_when_the_file_changed_after_it_was_read() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        let theirs = format!("{TEXT}# A note the user saved meanwhile.\n");
        fs::write(&path, &theirs).unwrap();

        let error = file.edit(&Edit::HoldSeconds(60)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "the config file {} changed after it was read; read it again and make the \
                 change again",
                path.display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), theirs);

        // Read again, the edit lands on the new text.
        let again = ConfigFile::read(&path).unwrap();
        again.edit(&Edit::HoldSeconds(60)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# Mine.\n[pool]\nhold_seconds = 60 # none\n# A note the user saved meanwhile.\n"
        );
    }

    #[test]
    fn an_edit_is_refused_when_a_file_appeared_or_went_after_it_was_read() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        let missing = ConfigFile::read(&path).unwrap();
        fs::write(&path, TEXT).unwrap();
        let present = ConfigFile::read(&path).unwrap();
        assert!(matches!(
            missing.edit(&Edit::HoldSeconds(60)),
            Err(Error::Changed { .. })
        ));
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            present.edit(&Edit::HoldSeconds(60)),
            Err(Error::Changed { .. })
        ));
        assert!(!path.exists());
    }

    /// A batch of edits applies in order, preserves comments, and writes
    /// atomically. If any edit in the batch fails, nothing is written.
    #[test]
    fn several_edits_are_one_write_with_every_comment_kept() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        let text = "\
# Mine.
[pool] # the pool
switch_threshold = { default = 0.95, unified7d = 0.9 } # by bucket
hold_seconds = 0 # none

# Work.
[accounts.work]
priority = 1 # first
";
        fs::write(&path, text).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        let fable = ThresholdKey::Bucket(Bucket::Fable);
        let edits = [
            Edit::PoolThreshold(ThresholdEdit::Entry(fable, Ratio::new(0.8).unwrap())),
            Edit::PoolThreshold(ThresholdEdit::Drop(Bucket::Weekly)),
            Edit::HoldSeconds(60),
            Edit::Priority {
                account: name("alt"),
                place: Place::Last,
            },
        ];
        let edited = file.edit_within(&edits, LOCK_WAIT).unwrap();
        let expected = "\
# Mine.
[pool] # the pool
switch_threshold = { default = 0.95, unified7d_fable = 0.8 } # by bucket
hold_seconds = 60 # none

# Work.
[accounts.work]
priority = 1 # first

[accounts.alt]
priority = 2
";
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(edited, ConfigFile::read(&path).unwrap());
        assert_eq!(edited.config().account(&name("alt")).priority(), 2);

        let both = format!("{expected}\n[accounts.main]\npriority = 3\n");
        fs::write(&path, &both).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        let rename = Edit::RenameAccount {
            from: name("work"),
            to: name("main"),
        };
        let refused = file.edit_within(&[Edit::HoldSeconds(120), rename], LOCK_WAIT);
        assert!(
            matches!(refused, Err(Error::AccountExists { .. })),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), both);
        // An empty list writes nothing and is still checked against the disk.
        assert_eq!(file.edit_within(&[], LOCK_WAIT).unwrap(), file);
    }

    /// Relative priorities (`Place::First`) are computed against the on-disk
    /// file, and concurrent changes trigger `Error::Changed` until reread.
    #[test]
    fn a_first_priority_is_worked_out_on_the_file_as_it_is_on_disk() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(
            &path,
            "[accounts.a]\npriority = 0\n\n[accounts.b]\npriority = 0\n",
        )
        .unwrap();
        let file = ConfigFile::read(&path).unwrap();
        fs::write(
            &path,
            "[accounts.a]\npriority = 0\n\n[accounts.b]\npriority = -5\n",
        )
        .unwrap();
        let first = Edit::Priority {
            account: name("a"),
            place: Place::First,
        };
        assert!(matches!(file.edit(&first), Err(Error::Changed { .. })));
        let edited = ConfigFile::read(&path).unwrap().edit(&first).unwrap();
        assert_eq!(edited.config().account(&name("a")).priority(), -6);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[accounts.a]\npriority = -6\n\n[accounts.b]\npriority = -5\n"
        );
    }

    #[test]
    fn an_edit_that_changes_nothing_writes_nothing_and_is_still_checked_against_the_disk() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        let nothing = Edit::RemoveAccount(AccountName::new("spare").unwrap());
        assert_eq!(file.edit(&nothing).unwrap(), file);
        // Nothing to write, so no lock was taken.
        assert_eq!(files_in(folder.path()), ["config.toml"]);
        fs::write(&path, "").unwrap();
        assert!(matches!(file.edit(&nothing), Err(Error::Changed { .. })));
    }

    #[test]
    fn a_file_that_does_not_pass_its_check_is_refused_when_it_is_read() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, "[pool]\nhold_seconds = -5\n").unwrap();
        assert_eq!(
            ConfigFile::read(&path).unwrap_err().to_string(),
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not -5"
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_refused() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, b"[pool]\nhold_seconds = 0 # \xff\n").unwrap();
        assert_eq!(
            ConfigFile::read(&path).unwrap_err().to_string(),
            format!("the config file {} is not UTF-8 text", path.display())
        );
    }

    #[test]
    fn a_read_the_system_refuses_names_the_file_and_the_systems_reason() {
        let folder = folder();
        // A folder where the file should be cannot be read as one.
        let path = folder.path().join("config.toml");
        fs::create_dir(&path).unwrap();
        let reason = fs::read(&path).unwrap_err();
        assert_eq!(
            ConfigFile::read(&path).unwrap_err().to_string(),
            format!("cannot read the config file {}: {reason}", path.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_the_system_refuses_names_the_file_and_the_systems_reason() {
        let folder = folder();
        // A link to nowhere where the file's folder should be: the file
        // reads as missing, and the folder cannot be made.
        let blocker = folder.path().join("tug");
        std::os::unix::fs::symlink(folder.path().join("nowhere"), &blocker).unwrap();
        let path = blocker.join("config.toml");
        let file = ConfigFile::read(&path).unwrap();
        let reason = fs::create_dir_all(&blocker).unwrap_err();
        assert_eq!(
            file.edit(&Edit::HoldSeconds(60)).unwrap_err().to_string(),
            format!("cannot write the config file {}: {reason}", path.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_write_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        ConfigFile::read(&path)
            .unwrap()
            .edit(&Edit::HoldSeconds(60))
            .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    /// Atomic rename leaves any already-open file descriptor reading the old
    /// contents, and a crash leaves either the old file or the new file whole.
    #[test]
    fn an_edit_leaves_the_old_file_to_a_reader_that_holds_it_open() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let mut held = File::open(&path).unwrap();
        ConfigFile::read(&path)
            .unwrap()
            .edit(&Edit::HoldSeconds(60))
            .unwrap();
        let mut old = String::new();
        std::io::Read::read_to_string(&mut held, &mut old).unwrap();
        assert_eq!(old, TEXT);
        assert_ne!(fs::read_to_string(&path).unwrap(), TEXT);
    }

    /// The temporary file is synced, renamed over the file, and the folder
    /// synced after the rename, so that the rename itself is on disk once an
    /// edit has answered, as the store writes its credentials file.
    #[test]
    fn a_write_syncs_the_file_renames_it_then_syncs_the_folder() {
        let folder = folder();
        let path = folder.path().join("config.toml");
        fs::write(&path, TEXT).unwrap();
        let file = ConfigFile::read(&path).unwrap();
        trace::take();
        file.edit(&Edit::HoldSeconds(60)).unwrap();
        assert_eq!(trace::take(), ["sync", "rename", "sync"]);
    }

    /// A link to a file that is not there yet, as a dotfiles folder makes
    /// before the first edit, is written at its target, which is made, and the
    /// link stays a link. A chain of two links is followed to its end.
    #[cfg(unix)]
    #[test]
    fn an_edit_through_a_link_to_nothing_yet_makes_its_target_and_keeps_the_link() {
        let folder = folder();
        let real = folder.path().join("dotfiles").join("tug.toml");
        let middle = folder.path().join("middle.toml");
        let link = folder.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &middle).unwrap();
        std::os::unix::fs::symlink("middle.toml", &link).unwrap();
        let file = ConfigFile::read(&link).unwrap();
        assert!(!file.exists());
        file.edit(&Edit::HoldSeconds(60)).unwrap();
        for kept in [&link, &middle] {
            let kind = fs::symlink_metadata(kept).unwrap().file_type();
            assert!(kind.is_symlink(), "{} is no link", kept.display());
        }
        assert_eq!(
            fs::read_to_string(&real).unwrap(),
            "[pool]\nhold_seconds = 60\n"
        );
    }

    /// The lock file sits beside the resolved symlink target so edits through
    /// a symlink and edits through its target contend on the same lock.
    #[cfg(unix)]
    #[test]
    fn an_edit_through_a_link_and_one_through_its_target_take_one_lock() {
        let folder = folder();
        let real = folder.path().join("dotfiles").join("tug.toml");
        let link = folder.path().join("config.toml");
        fs::create_dir(folder.path().join("dotfiles")).unwrap();
        fs::write(&real, TEXT).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let held = lock(&real, Duration::ZERO).unwrap();
        let wait = Duration::from_millis(50);
        let refused = ConfigFile::read(&link)
            .unwrap()
            .edit_within(&[Edit::HoldSeconds(60)], wait)
            .unwrap_err();
        let mut beside = real.as_os_str().to_owned();
        beside.push(".lock");
        assert!(
            matches!(&refused, Error::LockHeld { path, .. } if path.as_os_str() == beside),
            "{refused:?}"
        );
        drop(held);
        assert!(!folder.path().join("config.toml.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_write_follows_a_symbolic_link_and_keeps_it() {
        let folder = folder();
        let real = folder.path().join("dotfiles-config.toml");
        let link = folder.path().join("config.toml");
        fs::write(&real, TEXT).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        ConfigFile::read(&link)
            .unwrap()
            .edit(&Edit::HoldSeconds(60))
            .unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&real).unwrap(),
            "# Mine.\n[pool]\nhold_seconds = 60 # none\n"
        );
    }
}
