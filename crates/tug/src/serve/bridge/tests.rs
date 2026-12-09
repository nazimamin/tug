//! The bridge between a channel of saves, held here as the core holds it,
//! and a real store in a temporary folder.

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tug_core::{Core, Credential, NotSaved, Save};
use tug_domain::{Quota, Record};
use tug_store::{Snapshot, Store};

use super::*;
use crate::serve::testing::{
    Captured, Folder, START, add, credential, id, new_account, register, start_from, window,
};

/// A bridge on the store of `dir`, fed through `saves` as the core feeds it.
struct Bridged {
    saves: mpsc::Sender<Save>,
    tasks: TaskTracker,
    stop: CancellationToken,
}

impl Bridged {
    fn on(dir: &Path) -> Bridged {
        let (_, store) = Store::open(dir).unwrap();
        Bridged::with(store, 64)
    }

    fn with(store: Store, capacity: usize) -> Bridged {
        let (saves, received) = mpsc::channel(capacity);
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        spawn(store, received, &tasks, stop.clone(), |_, _| {});
        Bridged { saves, tasks, stop }
    }

    /// A bridge on the store of `dir` that reads the store's losses every
    /// `pace`.
    fn paced(dir: &Path, pace: Duration) -> Bridged {
        let (_, store) = Store::open(dir).unwrap();
        let (saves, received) = mpsc::channel(64);
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        tasks.spawn(drain(store, received, stop.clone(), pace, |_, _| {}));
        Bridged { saves, tasks, stop }
    }

    /// A bridge on `store` that reads the store's losses every `pace` and
    /// hands each reading to `losses`.
    fn reporting(
        store: Store,
        pace: Duration,
        losses: impl Fn(u64, u64) + Send + 'static,
    ) -> Bridged {
        let (saves, received) = mpsc::channel(64);
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        tasks.spawn(drain(store, received, stop.clone(), pace, losses));
        Bridged { saves, tasks, stop }
    }

    /// Sends the save `make` builds around an acknowledgment, and waits for
    /// the answer.
    async fn ack(&self, make: impl FnOnce(Ack) -> Save) -> Result<(), NotSaved> {
        let (done, answer) = oneshot::channel();
        self.saves.send(make(done)).await.unwrap();
        answer.await.unwrap()
    }

    async fn batch(&self, record: Record) {
        self.saves.send(Save::Batched(record)).await.unwrap();
    }

    /// Drops the core's end of the channel, and waits until the bridge has
    /// dropped the store.
    async fn close(self) {
        drop(self.saves);
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn added(number: u64, name: &str) -> impl FnOnce(Ack) -> Save {
    let records = vec![Record::Added(new_account(number, name))];
    move |done| Save::Records {
        records,
        gate: None,
        done,
    }
}

fn reading(number: u64, used: f64) -> Record {
    Record::Quota {
        account: id(number),
        quota: Quota::default().with_weekly(window(used)),
    }
}

/// The weekly reading the snapshot holds for account `number`.
fn weekly_of(snapshot: &Snapshot, number: u64) -> Option<f64> {
    let stored = snapshot
        .accounts
        .iter()
        .find(|account| account.id() == id(number))?;
    let account = stored.clone().restore(Default::default());
    account
        .quota()
        .weekly()
        .reading()
        .map(|seen| seen.value().value())
}

/// The one number `sql` reads from the state database of `dir`, read the way
/// `sqlite3` would read it while the store has it open.
fn number(dir: &Path, sql: &str) -> Option<i64> {
    let database = rusqlite::Connection::open(dir.join("state.db")).unwrap();
    database.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn names(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .accounts
        .iter()
        .map(|account| account.name().as_str())
        .collect()
}

#[tokio::test]
async fn a_batched_record_reaches_the_store_and_an_acknowledged_one_answers_its_caller() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());
    assert_eq!(bridged.ack(added(1, "work")).await, Ok(()));
    // Answered once it is on disk, and not before.
    let accounts = number(&folder.state(), "SELECT count(*) FROM accounts");
    assert_eq!(accounts, Some(1));
    bridged.batch(reading(1, 0.4)).await;
    bridged.close().await;

    let (snapshot, _store) = folder.open();
    assert_eq!(names(&snapshot), ["work"]);
    assert_eq!(weekly_of(&snapshot, 1), Some(0.4));
}

/// Each store call that fails tells its caller why, in the store's words:
/// a database write, a credentials file write, a launch the store does not
/// know.
#[tokio::test]
async fn a_store_error_reaches_the_caller_as_not_saved() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());
    bridged.ack(added(1, "work")).await.unwrap();

    let taken = bridged.ack(added(2, "work")).await.unwrap_err();
    assert!(
        taken
            .reason
            .starts_with("could not read or write the state database"),
        "{taken:?}"
    );
    let unknown = bridged
        .ack(|done| Save::LaunchEnded {
            launch: tug_core::LaunchId::from(9),
            at: START,
            records: Vec::new(),
            gate: None,
            done,
        })
        .await
        .unwrap_err();
    assert_eq!(unknown.reason, "no launch has the ID 9");

    // A folder where the credentials file's temporary copy goes makes its
    // write fail; the file is as it was.
    fs::create_dir(folder.state().join("credentials.json.tmp")).unwrap();
    let refused = bridged
        .ack(|done| Save::Credential {
            account: id(1),
            credential: credential(1),
            done,
        })
        .await
        .unwrap_err();
    assert!(refused.reason.starts_with("could not use "), "{refused:?}");
    for secret in ["access-token-1", "refresh-token-1", "example.com"] {
        assert!(!refused.reason.contains(secret), "{refused:?}");
    }
    bridged.close().await;
}

/// A failed save leaves the bridge and the store as they were: every later
/// save of each kind is written and answered.
#[tokio::test]
async fn a_save_after_the_store_has_failed_is_written() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        register(&store, 1);
    }
    let bridged = Bridged::on(&folder.state());
    bridged.ack(added(1, "work")).await.unwrap();
    bridged.ack(added(2, "work")).await.unwrap_err();
    let tmp = folder.state().join("credentials.json.tmp");
    fs::create_dir(&tmp).unwrap();
    let keep = |done| Save::Credential {
        account: id(1),
        credential: credential(1),
        done,
    };
    bridged.ack(keep).await.unwrap_err();
    fs::remove_dir(&tmp).unwrap();

    bridged.ack(added(2, "spare")).await.unwrap();
    bridged.batch(reading(2, 0.3)).await;
    bridged.ack(keep).await.unwrap();
    let ended = |done| Save::LaunchEnded {
        launch: tug_core::LaunchId::from(1),
        at: START,
        records: Vec::new(),
        gate: None,
        done,
    };
    bridged.ack(ended).await.unwrap();
    bridged.close().await;

    let (snapshot, _store) = folder.open();
    assert_eq!(names(&snapshot), ["work", "spare"]);
    assert_eq!(weekly_of(&snapshot, 2), Some(0.3));
    assert!(snapshot.credentials.contains_key(&id(1)));
    assert!(snapshot.launches.is_empty());
}

/// Each kind of save reaches the store call of its name: a credential is
/// kept whole and read back as the core wrote it, its removal takes it off
/// the file, and a launch's end takes it out of those restored.
#[tokio::test]
async fn each_kind_of_save_reaches_its_store_call() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
        add(&store, 2, "spare");
        register(&store, 1);
        register(&store, 2);
    }
    let bridged = Bridged::on(&folder.state());
    for account in [1, 2] {
        let keep = |done| Save::Credential {
            account: id(account),
            credential: credential(account),
            done,
        };
        bridged.ack(keep).await.unwrap();
        let file = fs::read_to_string(folder.state().join("credentials.json")).unwrap();
        assert!(file.contains(&format!("access-token-{account}")));
    }
    let remove = |done| Save::RemoveCredential {
        account: id(2),
        done,
    };
    bridged.ack(remove).await.unwrap();
    let ended = |done| Save::LaunchEnded {
        launch: tug_core::LaunchId::from(2),
        at: START,
        records: Vec::new(),
        gate: None,
        done,
    };
    bridged.ack(ended).await.unwrap();
    let disabled = Record::Disabled {
        account: id(2),
        disabled: true,
    };
    let records = vec![disabled, Record::Removed(id(1))];
    bridged
        .ack(|done| Save::Records {
            records,
            gate: None,
            done,
        })
        .await
        .unwrap();
    bridged.batch(reading(2, 0.9)).await;
    bridged.close().await;

    let (snapshot, _store) = folder.open();
    let kept = &snapshot.credentials[&id(1)];
    let body = kept.body();
    let back = Credential::from_stored(
        kept.access().expose(),
        kept.refresh().map(tug_store::Secret::expose),
        kept.expires_at(),
        body.version(),
        body.value(),
    )
    .unwrap();
    assert_eq!(back, credential(1));
    assert_eq!(snapshot.credentials.len(), 1);
    let launches: Vec<u64> = snapshot.launches.iter().map(|l| l.id().into()).collect();
    assert_eq!(launches, [1]);
    let ended = number(
        &folder.state(),
        "SELECT ended_at FROM launches WHERE id = 2",
    );
    assert_eq!(ended, Some(START.as_millis()));
    assert_eq!(names(&snapshot), ["spare"]);
    assert!(snapshot.accounts[0].disabled());
    assert_eq!(weekly_of(&snapshot, 2), Some(0.9));
}

/// The saves of one account reach the disk in the order the core sent them:
/// the last of several readings is the one kept, and of two changes the
/// later one stands.
#[tokio::test]
async fn the_saves_of_one_account_keep_their_order() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());
    bridged.ack(added(1, "work")).await.unwrap();
    for used in [0.2, 0.5, 0.7, 0.4] {
        bridged.batch(reading(1, used)).await;
    }
    let (first, first_done) = oneshot::channel();
    let (second, second_done) = oneshot::channel();
    for (disabled, done) in [(true, first), (false, second)] {
        let records = vec![Record::Disabled {
            account: id(1),
            disabled,
        }];
        bridged
            .saves
            .send(Save::Records {
                records,
                gate: None,
                done,
            })
            .await
            .unwrap();
    }
    assert_eq!(first_done.await.unwrap(), Ok(()));
    assert_eq!(second_done.await.unwrap(), Ok(()));
    bridged.close().await;

    let (snapshot, _store) = folder.open();
    assert_eq!(weekly_of(&snapshot, 1), Some(0.4));
    assert!(!snapshot.accounts[0].disabled());
}

/// A stop while the core still holds its end of the channel writes every
/// save already in it, answers each caller, refuses new saves, and then lets
/// go of the folder.
#[tokio::test]
async fn a_stop_writes_what_is_still_in_the_channel() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
    }
    let (_, store) = folder.open();
    let bridged = Bridged::with(store, 16);
    let mut answers = Vec::new();
    for used in [0.1, 0.6] {
        bridged
            .saves
            .try_send(Save::Batched(reading(1, used)))
            .unwrap();
        let (done, answer) = oneshot::channel();
        let records = vec![Record::Disabled {
            account: id(1),
            disabled: used > 0.5,
        }];
        bridged
            .saves
            .try_send(Save::Records {
                records,
                gate: None,
                done,
            })
            .unwrap();
        answers.push(answer);
    }
    // Nothing above has yielded, so all four are still in the channel.
    assert_eq!(bridged.saves.capacity(), 12);
    bridged.stop.cancel();
    bridged.tasks.close();
    bridged.tasks.wait().await;

    for answer in answers {
        assert_eq!(answer.await.unwrap(), Ok(()));
    }
    assert!(
        bridged
            .saves
            .try_send(Save::Batched(reading(1, 0.9)))
            .is_err()
    );
    let (snapshot, _store) = folder.open();
    assert_eq!(weekly_of(&snapshot, 1), Some(0.6));
    assert!(snapshot.accounts[0].disabled());
}

/// With every core gone the channel closes, and the bridge drops the store,
/// which writes its last batch and lets go of the folder's lock.
#[tokio::test]
async fn the_bridge_ends_when_the_core_is_gone_and_lets_go_of_the_folder() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());
    bridged.ack(added(1, "work")).await.unwrap();
    // A batch is written about once a second; this one is still queued in
    // the store when the channel closes.
    bridged.batch(reading(1, 0.8)).await;
    assert!(matches!(
        Store::open(&folder.state()),
        Err(tug_store::Error::Locked { .. })
    ));
    bridged.close().await;
    let (snapshot, _store) = folder.open();
    assert_eq!(weekly_of(&snapshot, 1), Some(0.8));
}

/// The line the bridge writes when the store has lost batched records.
const LOST: &str = "batched records were not saved";

/// Makes the store lose a batch: a second account with a taken name cannot
/// be written, so the batch it is in fails twice and is dropped with the
/// reading beside it, two records in all.
async fn lose_a_batch(bridged: &Bridged) {
    bridged.ack(added(1, "work")).await.unwrap();
    bridged.batch(Record::Added(new_account(2, "work"))).await;
    bridged.batch(reading(1, 0.5)).await;
}

/// A batch the store loses is logged once, with how many records it lost
/// and the store's own words for why, and a look that finds no new loss
/// logs nothing.
#[tokio::test]
async fn a_batch_the_store_loses_is_logged_once_with_its_reason() {
    let captured = Captured::new();
    let folder = Folder::new();
    let bridged = Bridged::paced(&folder.state(), Duration::from_millis(100));

    lose_a_batch(&bridged).await;
    let waited = tokio::time::Instant::now();
    while captured.lines(LOST).is_empty() {
        assert!(waited.elapsed() < Duration::from_secs(10), "no line came");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    bridged.close().await;

    let lines = captured.lines(LOST);
    assert_eq!(lines.len(), 1, "{}", captured.text());
    assert!(lines[0].contains(" WARN "), "{}", lines[0]);
    assert!(
        lines[0]
            .contains(r#"dropped=0 failed=2 reason="could not read or write the state database"#),
        "{}",
        lines[0]
    );
}

/// A loss that no look has found yet is logged when the bridge stops.
#[tokio::test]
async fn a_loss_since_the_last_look_is_logged_when_the_bridge_stops() {
    let captured = Captured::new();
    let folder = Folder::new();
    let bridged = Bridged::paced(&folder.state(), Duration::from_secs(3_600));

    lose_a_batch(&bridged).await;
    // The store writes a batch about once a second.
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    assert!(captured.lines(LOST).is_empty(), "{}", captured.text());
    bridged.close().await;

    let lines = captured.lines(LOST);
    assert_eq!(lines.len(), 1, "{}", captured.text());
    assert!(lines[0].contains("failed=2"), "{}", lines[0]);
}

/// A core started on an empty folder, held as the wiring holds it, and the
/// store the wiring would hand the bridge. The core's own channel of saves
/// is kept open and unused.
fn core_and_store(folder: &Folder) -> (Arc<Core>, Receiver<Save>, Store) {
    let (start, store) = start_from(folder, "");
    let tug_core::Running { core, saves } = Core::start(start).unwrap();
    (Arc::new(core), saves, store)
}

/// What the core's view of the server, which `GET /v1/server` gives, says
/// the store has dropped and failed.
fn store_losses(core: &Core) -> (u64, u64) {
    let (server, _) = core.server();
    (server.store_dropped(), server.store_failed())
}

/// The store's two counts reach the core's view of the server at the first
/// read of the store's status after a loss, through the callback the
/// wiring gives the bridge.
#[tokio::test]
async fn the_store_s_losses_reach_the_server_view_at_the_next_read() {
    let folder = Folder::new();
    let (core, _saves, store) = core_and_store(&folder);
    let bridged = Bridged::reporting(store, Duration::from_millis(100), report_losses_to(&core));
    assert_eq!(store_losses(&core), (0, 0));

    lose_a_batch(&bridged).await;

    let waited = tokio::time::Instant::now();
    while store_losses(&core) != (0, 2) {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "{:?}",
            store_losses(&core)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bridged.close().await;
    assert_eq!(store_losses(&core), (0, 2));
}

/// A loss that no steady read has found yet reaches the core's view at the
/// read the bridge makes when it stops.
#[tokio::test]
async fn the_store_s_losses_reach_the_server_view_at_the_stop() {
    let folder = Folder::new();
    let (core, _saves, store) = core_and_store(&folder);
    let bridged = Bridged::reporting(store, Duration::from_secs(3_600), report_losses_to(&core));

    lose_a_batch(&bridged).await;
    // The store writes a batch about once a second.
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    assert_eq!(store_losses(&core), (0, 0));
    bridged.stop.cancel();
    bridged.close().await;

    assert_eq!(store_losses(&core), (0, 2));
}

/// The callback holds the core weakly: a bridge on the core's own channel,
/// with the callback to that core, still ends and lets go of the folder
/// once the last `Core` is gone, which is its first way to end.
#[tokio::test]
async fn the_callback_to_the_core_keeps_no_core_alive() {
    let folder = Folder::new();
    let (core, saves, store) = core_and_store(&folder);
    let tasks = TaskTracker::new();
    spawn(
        store,
        saves,
        &tasks,
        CancellationToken::new(),
        report_losses_to(&core),
    );
    // The core's own tasks hold a `Core` until its shutdown ends them.
    core.shutdown(Duration::from_secs(10)).await;

    drop(core);

    tasks.close();
    tokio::time::timeout(Duration::from_secs(10), tasks.wait())
        .await
        .expect("the bridge kept running after the last Core was dropped");
    drop(Store::open(&folder.state()).unwrap());
}

/// A caller that stopped waiting does not stop the save.
#[tokio::test]
async fn a_save_whose_caller_left_is_still_written() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());
    let (done, answer) = oneshot::channel();
    drop(answer);
    let records = vec![Record::Added(new_account(1, "work"))];
    bridged
        .saves
        .send(Save::Records {
            records,
            gate: None,
            done,
        })
        .await
        .unwrap();
    bridged.close().await;
    let (snapshot, _store) = folder.open();
    assert_eq!(names(&snapshot), ["work"]);
}

/// The store is handed the core's credential whole: the tokens, when the
/// access token expires, and the core's body with its version.
#[test]
fn a_credential_goes_to_the_store_as_the_core_wrote_it() {
    let core = credential(4);
    let stored = stored(&core);
    assert_eq!(stored.access().expose(), "access-token-4");
    assert_eq!(
        stored.refresh().map(tug_store::Secret::expose),
        Some("refresh-token-4")
    );
    assert_eq!(stored.expires_at(), core.expires_at());
    let (version, value) = core.body();
    assert_eq!(stored.body(), &Body::new(version, value));
    assert_eq!(
        stored.body().value()["email"],
        json!("account-4@example.com")
    );
}

/// The store's answer to a save that failed, as its writer thread gives it.
fn failed() -> Result<(), tug_store::Error> {
    Err(tug_store::Error::UnknownLaunch(tug_store::LaunchId::from(
        9,
    )))
}

/// A failed save is logged once, at `warn`, with its kind and the store's
/// error text, and its caller hears the same text. A save that succeeds
/// logs nothing. The closure runs here, on the test's thread, where the
/// log is captured, as the store's writer thread would run it.
#[test]
fn a_failed_save_is_logged_once_and_its_caller_hears_why() {
    let captured = Captured::new();
    let (done, mut heard) = oneshot::channel();
    ack_callback(done, "launch ended", None)(failed());
    let not_saved = heard.try_recv().unwrap().unwrap_err();
    assert_eq!(not_saved.reason, "no launch has the ID 9");
    let lines = captured.lines("a save failed");
    assert_eq!(lines.len(), 1, "{}", captured.text());
    assert!(lines[0].contains(" WARN "), "{}", lines[0]);
    assert!(
        lines[0].contains(r#"save="launch ended" reason="no launch has the ID 9""#),
        "{}",
        lines[0]
    );

    let (done, mut heard) = oneshot::channel();
    ack_callback(done, "records", None)(Ok(()));
    assert_eq!(heard.try_recv().unwrap(), Ok(()));
    assert_eq!(captured.lines("a save failed").len(), 1);
}

/// A caller that stopped waiting does not keep a failure from the log.
#[test]
fn a_failed_save_is_logged_when_its_caller_has_left() {
    let captured = Captured::new();
    let (done, heard) = oneshot::channel();
    drop(heard);
    ack_callback(done, "credential", None)(failed());
    let lines = captured.lines("a save failed");
    assert_eq!(lines.len(), 1, "{}", captured.text());
    assert!(lines[0].contains(r#"save="credential""#), "{}", lines[0]);
}

/// A duplicate launch ID error reaches the core as `id_taken` so the core can
/// retry with a fresh ID, while other failures stay generic.
#[test]
fn a_launch_id_the_store_has_reaches_the_core_as_taken() {
    let (done, mut heard) = oneshot::channel();
    let taken = tug_store::Error::LaunchExists(tug_store::LaunchId::from(7));
    ack_callback(done, "launch", None)(Err(taken));
    let not_saved = heard.try_recv().unwrap().unwrap_err();
    assert!(not_saved.is_id_taken(), "{not_saved:?}");
    let (done, mut heard) = oneshot::channel();
    ack_callback(done, "launch", None)(failed());
    assert!(!heard.try_recv().unwrap().unwrap_err().is_id_taken());
}

/// A gated save cancelled before starting is skipped by the store and never
/// logged as a disk failure. One left open commits normally.
#[tokio::test]
async fn a_cancelled_gated_save_is_skipped_and_an_open_one_commits() {
    let folder = Folder::new();
    let bridged = Bridged::on(&folder.state());

    let cancelled = SaveGate::new();
    assert!(cancelled.try_cancel());
    let records = vec![Record::Added(new_account(1, "cancelled"))];
    let err = bridged
        .ack(|done| Save::Records {
            records,
            gate: Some(cancelled),
            done,
        })
        .await
        .unwrap_err();
    assert!(err.reason.contains("cancelled"), "{err:?}");

    let open = SaveGate::new();
    let check = open.clone();
    let records = vec![Record::Added(new_account(2, "saved"))];
    bridged
        .ack(|done| Save::Records {
            records,
            gate: Some(open),
            done,
        })
        .await
        .unwrap();
    assert!(!check.try_cancel());
    bridged.close().await;

    let (snapshot, _store) = folder.open();
    assert_eq!(names(&snapshot), ["saved"]);
}
