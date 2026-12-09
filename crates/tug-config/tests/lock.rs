//! Edits made at the same time, by threads of this process and by another
//! process, all through the lock file beside the config. The other process
//! is this test binary run again with `holder` alone.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tug_config::{ConfigFile, Edit, Error, Place};
use tug_domain::AccountName;

/// The variable that names the lock file the child holds.
const HOLD: &str = "TUG_CONFIG_TEST_HOLD_LOCK";
/// What the child prints once it holds the lock, wherever the test
/// harness's own output leaves it on the line.
const HELD: &str = "@held";

fn priority(account: &str) -> Edit {
    Edit::Priority {
        account: AccountName::new(account).unwrap(),
        place: Place::At(1),
    }
}

#[test]
fn every_edit_reported_done_is_in_the_file_and_every_other_was_told_the_file_changed() {
    // Concurrent writers read, apply an edit, and retry on `Error::Changed`
    // just like CLI commands. Locking guarantees every acknowledged edit lands
    // on disk without overwriting another writer's change.
    const WRITERS: usize = 4;
    const EDITS: usize = 25;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("config.toml");
    fs::write(&path, "# shared\n").unwrap();
    let start = Arc::new(Barrier::new(WRITERS));
    let writers: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let (path, start) = (path.clone(), Arc::clone(&start));
            thread::spawn(move || {
                start.wait();
                let mut done = Vec::new();
                let mut refused = 0;
                for edit in 0..EDITS {
                    let account = format!("w{writer}e{edit}");
                    loop {
                        match ConfigFile::read(&path).unwrap().edit(&priority(&account)) {
                            Ok(_) => break,
                            Err(Error::Changed { .. }) => refused += 1,
                            Err(other) => panic!("{other}"),
                        }
                    }
                    done.push(account);
                }
                (done, refused)
            })
        })
        .collect();
    let mut done = Vec::new();
    let mut refused = 0;
    for writer in writers {
        let (theirs, refusals) = writer.join().unwrap();
        done.extend(theirs);
        refused += refusals;
    }
    let last = ConfigFile::read(&path).unwrap();
    let mut in_file: Vec<&str> = last
        .config()
        .accounts()
        .iter()
        .map(|account| account.name().as_str())
        .collect();
    in_file.sort_unstable();
    done.sort_unstable();
    assert_eq!(in_file, done);
    assert!(refused > 0, "the writers never met, so nothing was tested");
    // The writers took turns at the one temporary file, and none is left.
    assert!(!folder.path().join("config.toml.tmp").exists());
}

#[test]
fn an_edit_waits_for_a_writer_that_holds_the_lock_and_goes_ahead_when_that_writer_dies() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("config.toml");
    let text = "[pool]\nhold_seconds = 0\n";
    fs::write(&path, text).unwrap();
    let file = ConfigFile::read(&path).unwrap();

    let mut holder = Holder::start(&folder.path().join("config.toml.lock"));
    let (finished, edited) = mpsc::channel();
    let editor = thread::spawn(move || {
        let result = file.edit(&Edit::HoldSeconds(60)).map(|_| ());
        finished.send(result).unwrap();
    });
    // While the other writer lives, the edit waits for it.
    assert!(edited.recv_timeout(Duration::from_millis(500)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), text);

    // A writer that is killed cannot let go of the lock itself. The system
    // lets go of it when the process ends.
    holder.kill();
    let result = edited.recv_timeout(Duration::from_secs(10));
    assert!(matches!(result, Ok(Ok(()))), "{result:?}");
    editor.join().unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[pool]\nhold_seconds = 60\n"
    );
}

/// If another writer holds the lock past the wait budget, the edit aborts
/// with `Error::LockHeld` without touching the file or the lock. Once the
/// holder releases the lock, retrying succeeds.
#[test]
fn an_edit_gives_up_when_the_lock_is_held_past_its_wait_and_names_the_lock_file() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("config.toml");
    let text = "[pool]\nhold_seconds = 0\n";
    fs::write(&path, text).unwrap();
    let file = ConfigFile::read(&path).unwrap();
    let lock = folder.path().join("config.toml.lock");
    let other = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .unwrap();
    other.lock().unwrap();

    let wait = Duration::from_millis(100);
    let started = Instant::now();
    let error = file
        .edit_within(&[Edit::HoldSeconds(60)], wait)
        .unwrap_err();
    let took = started.elapsed();
    let Error::LockHeld {
        path: named,
        waited,
    } = &error
    else {
        panic!("not a held lock: {error}");
    };
    assert_eq!(named, &lock);
    assert!(*waited >= wait, "gave up after {waited:?}");
    // The scheduler decides how much later it gave up. An edit that waited
    // for `LOCK_WAIT` in place of its own wait would take 5 seconds.
    assert!(
        took >= wait && took < Duration::from_secs(4),
        "took {took:?}"
    );
    assert_eq!(
        error.to_string(),
        format!(
            "the lock file {} for the config file was still held after {} ms, so nothing \
             was written",
            lock.display(),
            waited.as_millis()
        )
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    assert!(lock.exists());

    other.unlock().unwrap();
    file.edit_within(&[Edit::HoldSeconds(60)], wait).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[pool]\nhold_seconds = 60\n"
    );
}

/// The child's side: it takes the lock, says so, and holds it until it is
/// killed or this test's standard input closes. It is run by the test
/// above, never on its own.
#[test]
#[ignore = "the child process of the lock test, which runs it itself"]
fn holder() {
    let lock = env::var_os(HOLD).unwrap();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)
        .unwrap();
    file.lock().unwrap();
    println!("{HELD}");
    // The parent keeps this open until it kills the child. Should the
    // parent die first, the read ends and so does the child.
    let _ = std::io::stdin().read(&mut [0]);
}

/// The child process that holds the lock, killed when the test ends however
/// it ends.
struct Holder(Child);

impl Holder {
    /// Starts the child holding `lock`, and returns once it holds it.
    fn start(lock: &std::path::Path) -> Holder {
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["--exact", "holder", "--ignored", "--nocapture"])
            .args(["--test-threads", "1", "-q"])
            .env(HOLD, lock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let holder = Holder(child);
        let held = output
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains(HELD));
        assert!(held, "the child ended without taking the lock");
        holder
    }

    fn kill(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
