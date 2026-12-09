//! When each class of write reaches the disk, what a full queue does, and
//! what a failed write does.

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use tug_domain::{AccountSettings, Current, Provider, Quota, Record, Restored, Seen, Used, Window};
use tug_store::{Error, Store};

use crate::support::{
    BATCH_WRITTEN, HOUR, NOW, credential, database, folder, id, launch, new_account, open, wait,
};

/// A quota whose 5-hour reading is `used`, which tells the records apart.
fn quota(used: f64) -> Quota {
    let reading = Seen::new(Used::new(used).unwrap(), NOW);
    let five_hour = Window::new(Some(reading), Some(NOW + HOUR));
    Quota::default().with_five_hour(five_hour)
}

fn reading(account: u64, used: f64) -> Record {
    Record::Quota {
        account: id(account),
        quota: quota(used),
    }
}

/// The 5-hour reading kept for account 1 in the folder.
fn kept_reading(dir: &std::path::Path) -> Option<f64> {
    let (snapshot, _store) = open(dir);
    let account = snapshot
        .accounts
        .into_iter()
        .find(|kept| kept.id() == id(1))?;
    let account = account.restore(AccountSettings::default());
    account
        .quota()
        .five_hour()
        .reading()
        .map(|seen| seen.value().value())
}

fn count(dir: &std::path::Path, sql: &str) -> i64 {
    database(dir).query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The batch is written a second after the store opens, so a write that
/// went through the queue would not be on disk yet when this looks.
#[test]
fn an_acknowledged_write_is_on_disk_when_its_caller_hears_so() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);

    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    assert_eq!(count(dir, "SELECT count(*) FROM accounts WHERE id = 1"), 1);
    wait(|done| store.register_launch(launch(1), done)).unwrap();
    assert_eq!(count(dir, "SELECT count(*) FROM launches WHERE id = 1"), 1);
    wait(|done| store.replace_credential(id(1), credential(1), done)).unwrap();
    let file = fs::read_to_string(dir.join("credentials.json")).unwrap();
    assert!(file.contains("access-token-1"));
    wait(|done| store.end_launch(launch(1).id(), NOW, done)).unwrap();
    let ended = "SELECT count(*) FROM launches WHERE id = 1 AND ended_at IS NOT NULL";
    assert_eq!(count(dir, ended), 1);
}

/// And of the review: a command's record of a column that batched records also
/// write, such as the `Rests` that ends an error, is acknowledged after the
/// batched records queued before it are written. Written ahead of them, it
/// would be overwritten by an older one a moment after its caller heard it was
/// saved, and a kill then would bring the old value back.
#[test]
fn an_acknowledged_record_is_written_after_the_batched_ones_queued_before_it() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    store.send(reading(1, 0.25));
    wait(|done| store.save(vec![reading(1, 0.75)], done)).unwrap();
    let used = "SELECT five_hour_used FROM quotas WHERE account = 1";
    let read = || -> f64 { database(dir).query_row(used, [], |row| row.get(0)).unwrap() };
    assert_eq!(read(), 0.75);
    thread::sleep(BATCH_WRITTEN);
    assert_eq!(read(), 0.75, "an older batched record was written over it");
}

#[test]
fn dropping_the_store_writes_what_is_queued() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    store.send(reading(1, 0.25));
    let current = Current::Auto(id(1));
    store.send(Record::Current {
        provider: Provider::Anthropic,
        current,
    });
    drop(store);

    assert_eq!(kept_reading(dir), Some(0.25));
    let (snapshot, _store) = open(dir);
    assert_eq!(
        snapshot.standings,
        [Restored::new(current), Restored::default()]
    );
}

/// Another connection holds the database's write lock, as `sqlite3` could,
/// so the writer stalls inside its batch while the queue fills behind it.
#[test]
fn a_full_queue_drops_and_counts_without_waiting_and_acknowledged_writes_still_pass() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    let blocker = database(dir);
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    store.send(reading(1, -1.0));
    // The writer takes that record at its first batch and waits on the lock.
    thread::sleep(Duration::from_millis(1_400));

    let over = 1_000;
    let started = Instant::now();
    for used in 0..Store::QUEUE_CAPACITY + over {
        store.send(reading(1, f64::from(u32::try_from(used).unwrap())));
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(store.status().dropped(), u64::try_from(over).unwrap());

    let (tell, hear) = std::sync::mpsc::channel();
    let added = vec![Record::Added(new_account(2, "spare"))];
    store.save(added, move |result| drop(tell.send(result)));
    blocker.execute_batch("COMMIT").unwrap();
    hear.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    drop(store);

    // The records dropped were the newest: the last one kept is the last
    // the queue had room for.
    let last_queued = f64::from(u32::try_from(Store::QUEUE_CAPACITY - 1).unwrap());
    assert_eq!(kept_reading(dir), Some(last_queued));
    assert_eq!(count(dir, "SELECT count(*) FROM accounts WHERE id = 2"), 1);
}

/// A batch whose write fails is tried once more; when that fails too, its
/// records are dropped and counted, and the error is kept for `tug status`
/// until a later batch succeeds.
#[test]
fn a_batch_that_fails_twice_is_dropped_and_counted_and_its_error_kept() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    // A record that cannot be written: another account with a taken name.
    store.send(Record::Added(new_account(2, "work")));
    store.send(reading(1, 0.5));
    thread::sleep(BATCH_WRITTEN);
    let status = store.status();
    assert_eq!((status.dropped(), status.failed()), (0, 2));
    assert!(
        matches!(status.error(), Some(Error::Database { .. })),
        "{status:?}"
    );

    store.send(reading(1, 0.75));
    thread::sleep(BATCH_WRITTEN);
    let status = store.status();
    assert_eq!(status.failed(), 2);
    assert!(status.error().is_none(), "{status:?}");
    drop(store);
    assert_eq!(kept_reading(dir), Some(0.75));
}

/// The writer waits two seconds for the database's lock before a write
/// fails. Held for four, the lock fails the first write of the batch and
/// is let go during the second.
#[test]
fn a_batch_whose_first_write_fails_is_written_by_the_second() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    let blocker = database(dir);
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    store.send(reading(1, 0.5));
    thread::sleep(Duration::from_secs(4));
    blocker.execute_batch("COMMIT").unwrap();
    thread::sleep(Duration::from_millis(500));

    let status = store.status();
    assert_eq!(status.failed(), 0, "{status:?}");
    assert!(status.error().is_none(), "{status:?}");
    drop(store);
    assert_eq!(kept_reading(dir), Some(0.5));
}

#[test]
fn an_acknowledged_write_that_fails_tells_its_caller_why() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    let taken = vec![
        Record::Added(new_account(2, "spare")),
        Record::Added(new_account(3, "work")),
    ];
    let error = wait(|done| store.save(taken, done)).unwrap_err();
    assert!(matches!(error, Error::Database { .. }), "{error:?}");
    drop(store);
    // The records of one call are written together or not at all.
    assert_eq!(count(dir, "SELECT count(*) FROM accounts"), 1);
}

/// The writer runs each caller's acknowledgment on its own thread, so one
/// that panics ends the writer. Every caller still hears: one the writer had
/// already taken is told the writer stopped, later ones are told at once,
/// and the handle still drops. The writer is held on a first write while
/// the next two are queued, so that it takes them together.
#[test]
fn a_writer_that_dies_tells_every_caller_and_counts_every_record() {
    let folder = folder();
    let dir = folder.path();
    let (_, store) = open(dir);
    let blocker = database(dir);
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let (tell, hear) = std::sync::mpsc::channel();
    let first = tell.clone();
    let held = vec![Record::Added(new_account(1, "work"))];
    store.save(held, move |result| drop(first.send(result)));
    thread::sleep(Duration::from_millis(300));
    store.save(Vec::new(), |_| {
        panic!("an acknowledgment that panics, on purpose")
    });
    let taken = vec![Record::Added(new_account(2, "spare"))];
    store.save(taken, move |result| drop(tell.send(result)));
    blocker.execute_batch("COMMIT").unwrap();

    let held = hear.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(held.is_ok(), "{held:?}");
    let taken = hear.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(taken, Err(Error::Stopped)), "{taken:?}");
    let later = wait(|done| store.save(Vec::new(), done));
    assert!(matches!(later, Err(Error::Stopped)), "{later:?}");
    store.send(reading(1, 0.5));
    let status = store.status();
    assert_eq!(status.failed(), 1, "{status:?}");
    assert!(matches!(status.error(), Some(Error::Stopped)), "{status:?}");
    drop(store);
}

#[test]
fn gated_save_skips_the_write_when_cancelled_and_commits_when_permitted() {
    let dir = tempfile::tempdir().unwrap();
    let (_, store) = Store::open(dir.path()).unwrap();

    // Cancelled before starting: nothing written to disk.
    let (tx, rx) = std::sync::mpsc::channel();
    store.save_if(
        vec![Record::Added(new_account(1, "cancelled"))],
        || false,
        move |res| drop(tx.send(res)),
    );
    assert!(matches!(rx.recv().unwrap(), Err(Error::Cancelled)));

    // Permitted: commits normally.
    let (tx, rx) = std::sync::mpsc::channel();
    store.save_if(
        vec![Record::Added(new_account(2, "committed"))],
        || true,
        move |res| drop(tx.send(res)),
    );
    rx.recv().unwrap().unwrap();

    drop(store);
    let (snapshot, _store) = Store::open(dir.path()).unwrap();
    let ids: Vec<u64> = snapshot
        .accounts
        .iter()
        .map(|a| u64::from(a.id()))
        .collect();
    assert_eq!(ids, [2]);
}

#[test]
fn open_with_hooks_runs_start_and_idle_on_the_writer_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (start_tx, start_rx) = std::sync::mpsc::channel();
    let (idle_tx, idle_rx) = std::sync::mpsc::channel();
    let (_, store) = Store::open_with_hooks(
        dir.path(),
        tug_store::WriterHooks {
            on_start: Some(Box::new(move || {
                let name = thread::current().name().unwrap_or("").to_owned();
                let _ = start_tx.send(name);
            })),
            on_idle: Some(Box::new(move || {
                let name = thread::current().name().unwrap_or("").to_owned();
                let _ = idle_tx.send(name);
            })),
        },
    )
    .unwrap();

    wait(|done| store.save(vec![Record::Added(new_account(1, "work"))], done)).unwrap();
    assert_eq!(
        start_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "tug-store"
    );
    store.send(reading(1, 0.42));
    assert_eq!(
        idle_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "tug-store"
    );
    drop(store);
    assert_eq!(kept_reading(dir.path()), Some(0.42));
}
