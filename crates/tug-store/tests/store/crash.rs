//! Crash-recovery tests verifying that killing a process with `SIGKILL` at a
//! random point never loses acknowledged writes and leaves valid files on disk.
//!
//! Spawns a real child process rather than dropping `Store` in-process (which
//! would execute `Drop` cleanup). The child reports each acknowledgment on
//! stdout so the parent times `SIGKILL` against real progress rather than wall
//! clocks.
//!
//! Process kills verify kernel durability boundaries. Sync ordering for power
//! loss is covered separately in the `credentials` unit tests.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use tug_domain::{AccountName, Quota, Record, Seen, Used, Window};
use tug_store::{Body, Credential, Error, LaunchId, Secret, Snapshot, Store};

use crate::support::{
    HOUR, NOW, credential, database, folder, id, launch, new_account, open, wait,
};

/// The variable that tells the child its work and its folder.
const CHILD: &str = "TUG_STORE_TEST_CHILD";
/// What starts an acknowledgment on the child's output, wherever the test
/// harness's own output leaves it on the line.
const ACK: &str = "@ack ";
/// What each round waits for before its kill, in turn: nothing, so the
/// kill lands while the child starts or opens the store; its `opened` line,
/// so it lands in or before the first write; and one or two
/// acknowledgments, so it lands in a later write or between two. Half the
/// rounds wait for a write, whatever the load.
const WAITS: [Wait; 4] = [Wait::Nothing, Wait::Acks(0), Wait::Acks(1), Wait::Acks(2)];
/// The kill comes at most this long after what its round waited for: about
/// one write on this Mac, from a few milliseconds idle to 25 under a load
/// average of 240, so it lands anywhere in the write that follows.
const LATEST_KILL_US: u64 = 10_000;
/// How long the parent waits for any one report of its child. A child
/// starts and opens its store in about ten milliseconds when the machine is
/// idle, and in seconds when it is loaded.
const PATIENCE: Duration = Duration::from_secs(120);
/// How a child ends once its parent is gone, so that a test ended from
/// outside leaves no process behind.
const ORPHANED: i32 = 3;
/// Kill rounds run on this many threads at once.
const THREADS: usize = 4;
/// The size of the body that makes each credentials write take a while, so
/// that kills land inside one.
const PADDING: usize = 256 * 1024;

/// What a round waits for before its kill: nothing, or the child's
/// `opened` line and then this many acknowledgments.
#[derive(Debug, Clone, Copy)]
enum Wait {
    Nothing,
    Acks(usize),
}

/// The child's side. It is run by the tests below, never on its own.
#[test]
#[ignore = "the child process of the kill tests, which run it themselves"]
fn child() {
    // The parent holds the other end of standard input open while it lives.
    // However it ends, the pipe then closes, and so does the child.
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        std::process::exit(ORPHANED);
    });
    let spec = env::var(CHILD).unwrap();
    let (work, dir) = spec.split_once(' ').unwrap();
    let dir = Path::new(dir);
    match work {
        "records" => write_records(dir),
        "credentials" => replace_credentials(dir),
        "hold" => hold(dir),
        other => panic!("no work called {other}"),
    }
}

/// Starts this test binary as a child doing `work` in `dir`.
fn spawn(work: &str, dir: &Path) -> Child {
    Command::new(env::current_exe().unwrap())
        .args(["--exact", "crash::child", "--ignored", "--nocapture"])
        .args(["--test-threads", "1", "-q"])
        .env(CHILD, format!("{work} {}", dir.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// The child's acknowledgments, as they come, until its output closes.
fn acks(child: &mut Child) -> mpsc::Receiver<String> {
    let output = child.stdout.take().unwrap();
    let (tell, hear) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            let Some((_, ack)) = line.split_once(ACK) else {
                continue;
            };
            if tell.send(ack.to_owned()).is_err() {
                return;
            }
        }
    });
    hear
}

fn report(ack: &str) {
    println!("{ACK}{ack}");
}

/// The child's next report, which is `what`, within [`PATIENCE`].
fn expect(heard: &mpsc::Receiver<String>, what: &str) -> String {
    heard
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|error| panic!("the child did not report {what}: {error}"))
}

/// A number below `bound`, different on each call.
fn random_below(bound: u64) -> u64 {
    RandomState::new().build_hasher().finish() % bound
}

/// Runs `rounds` children doing `work`, each killed with SIGKILL once it
/// has reported what its round of [`WAITS`] waits for and a random delay
/// below [`LATEST_KILL_US`] has passed, and hands each folder and the
/// acknowledgments its child reported to `check`. Returns how many kills
/// came after at least one write was acknowledged.
fn kill_at_random(work: &str, rounds: usize, check: fn(&Path, &[String])) -> usize {
    let run = || {
        let mut landed = 0;
        for round in 0..rounds / THREADS {
            let folder = folder();
            let mut child = spawn(work, folder.path());
            let heard = acks(&mut child);
            let mut acks = Vec::new();
            if let Wait::Acks(wanted) = WAITS[round % WAITS.len()] {
                acks.push(expect(&heard, "its `opened` line"));
                for number in 1..=wanted {
                    let what = format!("acknowledgment {number} of the {wanted} waited for");
                    acks.push(expect(&heard, &what));
                }
            }
            thread::sleep(Duration::from_micros(random_below(LATEST_KILL_US)));
            // `wait` closes the child's input before it waits, and a child
            // that sees its input end before the kill reaches it ends by
            // itself; the input is closed once the child is dead.
            let input = child.stdin.take();
            child.kill().unwrap();
            let status = child.wait().unwrap();
            drop(input);
            let killed = status.signal() == Some(9);
            assert!(killed, "the child ended on its own: {status}");
            acks.extend(heard.iter());
            landed += usize::from(acks.iter().any(|ack| ack != "opened"));
            check(folder.path(), &acks);
        }
        landed
    };
    thread::scope(|scope| {
        let workers: Vec<_> = (0..THREADS).map(|_| scope.spawn(run)).collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum()
    })
}

/// The numbers of the acknowledgments that start with `what`.
fn numbers(acks: &[String], what: &str) -> BTreeSet<u64> {
    acks.iter()
        .filter_map(|ack| ack.strip_prefix(what)?.parse().ok())
        .collect()
}

fn reading(number: u64) -> Record {
    let used = Used::new(0.5).unwrap();
    let window = Window::new(Some(Seen::new(used, NOW)), Some(NOW + HOUR));
    let quota = Quota::default().with_five_hour(window);
    Record::Quota {
        account: id(number),
        quota,
    }
}

/// Adds accounts, registers and ends launches, writes credentials and
/// renames, each acknowledged, with a batched reading between them, until
/// it is killed.
fn write_records(dir: &Path) {
    let (_, store) = Store::open(dir).unwrap();
    report("opened");
    let mut number = 0_u64;
    loop {
        number += 1;
        let added = Record::Added(new_account(number, &format!("account-{number}")));
        wait(|done| store.save(vec![added], done)).unwrap();
        report(&format!("account {number}"));
        store.send(reading(number));
        wait(|done| store.register_launch(launch(number), done)).unwrap();
        report(&format!("launch {number}"));
        wait(|done| store.replace_credential(id(number), credential(number), done)).unwrap();
        report(&format!("credential {number}"));
        if number.is_multiple_of(2) {
            let name = AccountName::new(&format!("renamed-{number}")).unwrap();
            let renamed = Record::Renamed {
                account: id(number),
                name,
            };
            wait(|done| store.save(vec![renamed], done)).unwrap();
            report(&format!("renamed {number}"));
        }
        if number.is_multiple_of(3) {
            let ended = LaunchId::from(number);
            wait(|done| store.end_launch(ended, NOW + HOUR, done)).unwrap();
            report(&format!("ended {number}"));
        }
    }
}

/// Every acknowledged record is in the folder after the kill, and the
/// database is whole.
fn every_acknowledged_record_is_there(dir: &Path, acks: &[String]) {
    let check: String = database(dir)
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    let (snapshot, _store) = open(dir);
    accounts_are_there(&snapshot, acks);
    launches_are_there(&snapshot, acks);
    for number in numbers(acks, "credential ") {
        let kept = snapshot.credentials.get(&id(number));
        assert_eq!(kept, Some(&credential(number)));
    }
}

fn accounts_are_there(snapshot: &Snapshot, acks: &[String]) {
    let renamed = numbers(acks, "renamed ");
    for number in numbers(acks, "account ") {
        let account = snapshot
            .accounts
            .iter()
            .find(|kept| kept.id() == id(number));
        let account = account.unwrap_or_else(|| panic!("account {number} was acknowledged"));
        if renamed.contains(&number) {
            assert_eq!(account.name().as_str(), format!("renamed-{number}"));
        }
    }
}

/// A launch's end is sent only once the step before it was reported, so a
/// launch whose end was never sent must still be open. One whose end was
/// sent and not reported may be either.
fn launches_are_there(snapshot: &Snapshot, acks: &[String]) {
    let ended = numbers(acks, "ended ");
    let renamed = numbers(acks, "renamed ");
    let credentials = numbers(acks, "credential ");
    let end_sent = |number: u64| {
        let before = if number.is_multiple_of(2) {
            &renamed
        } else {
            &credentials
        };
        number.is_multiple_of(3) && before.contains(&number)
    };
    for number in numbers(acks, "launch ") {
        let open = snapshot
            .launches
            .iter()
            .find(|kept| kept.id() == LaunchId::from(number));
        if ended.contains(&number) {
            assert_eq!(open, None, "launch {number} was ended");
        } else if !end_sent(number) {
            assert_eq!(
                open,
                Some(&launch(number)),
                "launch {number} was registered"
            );
        }
    }
}

#[test]
fn every_acknowledged_record_survives_a_kill_at_a_random_moment() {
    let rounds = 48;
    let landed = kill_at_random("records", rounds, every_acknowledged_record_is_there);
    let enough = landed >= rounds / 2;
    assert!(
        enough,
        "only {landed} of {rounds} kills came after a write, where half the rounds waited for one"
    );
}

/// Credential `number`, with a large body that makes its write slow.
fn numbered(number: u64) -> Credential {
    let padding = "p".repeat(PADDING);
    Credential::new(
        Secret::from(format!("access-{number}")),
        Some(Secret::from(format!("refresh-{number}"))),
        NOW,
        Body::new(1, json!({ "number": number, "padding": padding })),
    )
}

/// Replaces one account's credential with the next numbered one, until it
/// is killed.
fn replace_credentials(dir: &Path) {
    let (_, store) = Store::open(dir).unwrap();
    report("opened");
    let mut number = 0_u64;
    loop {
        number += 1;
        wait(|done| store.replace_credential(id(1), numbered(number), done)).unwrap();
        report(&format!("credential {number}"));
    }
}

/// The file holds the last acknowledged credential or the one after it,
/// whole, and the next open removes the half-written copy.
fn the_file_is_the_old_or_the_new_whole(dir: &Path, acks: &[String]) {
    let last = numbers(acks, "credential ").last().copied().unwrap_or(0);
    let path = dir.join("credentials.json");
    let existed = path.exists();
    let (snapshot, _store) = open(dir);
    assert!(!dir.join("credentials.json.tmp").exists());
    if !existed {
        assert_eq!(
            last, 0,
            "credential {last} was acknowledged and the file is gone"
        );
        return;
    }
    let kept = &snapshot.credentials[&id(1)];
    let number = kept.body().value()["number"].as_u64().unwrap();
    let old_or_new = number == last || number == last + 1;
    assert!(old_or_new, "{number} after {last}");
    assert_eq!(kept, &numbered(number));
    assert!(!fs::read(&path).unwrap().is_empty());
}

#[test]
fn the_credentials_file_is_never_half_written_by_a_kill() {
    let rounds = 32;
    let landed = kill_at_random("credentials", rounds, the_file_is_the_old_or_the_new_whole);
    let enough = landed >= rounds / 2;
    assert!(
        enough,
        "only {landed} of {rounds} kills came after a write, where half the rounds waited for one"
    );
}

/// Opens the store, says so, and holds it until it is killed.
fn hold(dir: &Path) {
    let (_, _store) = Store::open(dir).unwrap();
    report("opened");
    loop {
        thread::park();
    }
}

/// The lock is the system's lock on an open file, so it goes with the
/// process that held it, however that ends.
#[test]
fn the_lock_goes_when_its_process_is_killed() {
    let folder = folder();
    let mut holder = spawn("hold", folder.path());
    let heard = acks(&mut holder);
    assert_eq!(expect(&heard, "its `opened` line"), "opened");

    let error = Store::open(folder.path()).unwrap_err();
    let child = holder.id();
    let named = matches!(error, Error::Locked { pid: Some(pid), .. } if pid == child);
    assert!(named, "{error:?}");

    holder.kill().unwrap();
    holder.wait().unwrap();
    let _store = open(folder.path());
}

/// The exit of `child`, polled until [`PATIENCE`] has passed.
fn exit_of(child: &mut Child) -> Option<ExitStatus> {
    let started = Instant::now();
    while started.elapsed() < PATIENCE {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

/// A child whose parent is gone, as when a test is ended from outside,
/// ends by itself: the parent's end of its standard input closes.
#[test]
fn a_child_whose_parent_closed_its_input_ends() {
    let folder = folder();
    let mut holder = spawn("hold", folder.path());
    let heard = acks(&mut holder);
    assert_eq!(expect(&heard, "its `opened` line"), "opened");

    drop(holder.stdin.take());
    let Some(status) = exit_of(&mut holder) else {
        holder.kill().unwrap();
        panic!("the child outlived its parent's end of the pipe");
    };
    assert_eq!(status.code(), Some(ORPHANED), "{status}");
}
