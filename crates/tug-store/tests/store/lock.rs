//! Exclusive folder lock tests: a second open fails immediately naming the
//! holding process. Lock release after `SIGKILL` is verified in `crash.rs`.

use std::process;
use std::time::{Duration, Instant};

use tug_store::{Error, LockState, Store, lock_state};

use crate::support::{folder, open};

#[test]
fn a_second_open_fails_at_once_and_names_the_holder() {
    let folder = folder();
    let (_, first) = open(folder.path());

    let started = Instant::now();
    let error = Store::open(folder.path()).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    let me = process::id();
    let named = matches!(error, Error::Locked { pid: Some(pid), .. } if pid == me);
    assert!(named, "{error:?}");
    let message = error.to_string();
    assert!(message.contains("another Tug server"), "{message}");
    assert!(message.contains(&format!("process {me}")), "{message}");

    drop(first);
    let _again = open(folder.path());
}

#[test]
fn lock_state_reports_free_without_creating_files_and_names_active_holder() {
    let parent = folder();
    let missing = parent.path().join("not-yet");
    assert_eq!(lock_state(&missing).unwrap(), LockState::Free);
    assert!(!missing.exists());

    let (_, store) = open(&missing);
    assert_eq!(
        lock_state(&missing).unwrap(),
        LockState::Held(Some(process::id()))
    );

    drop(store);
    assert_eq!(lock_state(&missing).unwrap(), LockState::Free);
}
