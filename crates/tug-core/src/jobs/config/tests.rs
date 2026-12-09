//! Tests of the watcher of the settings file, on Tokio's paused clock, with the
//! file in the test's own folder.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::broadcast;

use crate::event::{Event, Stamped};
use crate::testing::{Bench, SECOND, Setup, bench, fresh, id};
use crate::{EventLogging, Reloaded};

/// Settings unlike the defaults: a threshold and an account's priority.
const IN_FORCE: &str = "[pool]\nswitch_threshold = 0.9\n\n[accounts.account-1]\npriority = 3\n";

/// The bench's config file.
fn path(bench: &Bench) -> PathBuf {
    bench.folder().join("config.toml")
}

/// Whether the settings of [`IN_FORCE`] are in force, and not the
/// defaults.
fn in_force(bench: &Bench) -> bool {
    bench.core.with(|state, _, _| {
        let threshold = state
            .pool
            .settings()
            .thresholds()
            .for_bucket(tug_domain::Bucket::Weekly)
            .value();
        let priority = state.pool.account(id(1)).map(tug_domain::Account::priority);
        (threshold - 0.9).abs() < f64::EPSILON && priority == Some(3)
    })
}

/// A core started from [`IN_FORCE`], with the watcher's first look taken.
/// The test starts its accounts from the defaults, as no store kept them,
/// so one reload puts the account's priority in force.
async fn started() -> Bench {
    let bench = bench(IN_FORCE, vec![fresh(1)]);
    first_look().await;
    let _ = bench.core.reload().await.unwrap();
    assert!(in_force(&bench));
    bench
}

/// The server's fault, as its state shows it.
fn fault(bench: &Bench) -> Option<String> {
    bench.core.server().0.config_fault().map(str::to_owned)
}

/// How many `Reloaded` and `ReloadRefused` events a subscriber got so far.
fn reloads(events: &mut broadcast::Receiver<Arc<Stamped>>) -> (usize, usize) {
    let got: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let count = |want: &Event| got.iter().filter(|stamped| stamped.event == *want).count();
    (count(&Event::Reloaded), count(&Event::ReloadRefused))
}

/// Lets the watcher take its first look, which comes at once.
async fn first_look() {
    tokio::time::sleep(SECOND).await;
}

/// Waits, from a second after a look, past the next two looks: the first
/// sees what changed, and the second finds it held still and reloads. Each
/// test changes the file a second after a look, so it never races one.
async fn settled() {
    tokio::time::sleep(4 * SECOND).await;
}

/// A file saved on disk is read at the watcher's second look after the
/// save, with no command: the first look sees it changed, the second finds
/// it held still. Here a telemetry setting that applies live. A save that
/// fails its check is refused, and the next good save is taken, even one
/// that holds the settings in force again.
#[tokio::test(start_paused = true)]
async fn a_file_saved_once_is_read_at_the_second_look_after_the_save() {
    let bench = bench("", vec![fresh(1)]);
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    bench.write_config("[proxy]\nevent_logging = \"block\"\n");
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(bench.core.event_logging(), EventLogging::Hide, "one look");
    assert_eq!(reloads(&mut events), (0, 0));
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(bench.core.event_logging(), EventLogging::Block, "two looks");
    assert_eq!(reloads(&mut events), (1, 0));

    bench.write_config("[proxy]\nevent_logging = \"louder\"\n");
    settled().await;
    assert_eq!(reloads(&mut events), (0, 1));
    assert!(bench.core.server().0.config_fault().is_some());
    assert_eq!(bench.core.event_logging(), EventLogging::Block);

    // Saved back as it was before the fault: the settings in force do not
    // change, and the fault is cleared all the same.
    bench.write_config("[proxy]\nevent_logging = \"block\"\n");
    settled().await;
    assert_eq!(reloads(&mut events), (1, 0));
    assert_eq!(bench.core.server().0.config_fault(), None);

    bench.write_config("[proxy]\nevent_logging = \"show\"\n");
    settled().await;
    assert_eq!(reloads(&mut events), (1, 0));
    assert_eq!(bench.core.event_logging(), EventLogging::Show);
}

/// A file that changes between every two looks, as one being written by
/// parts does, is never read while it changes, though each state of it
/// passes its check: none of them is applied. Once it holds still for a
/// look it is read, and only its last state applies.
#[tokio::test(start_paused = true)]
async fn a_file_that_changes_on_every_look_is_not_read_until_it_stops() {
    let bench = started().await;
    let (_, mut events) = bench.core.subscribe();
    for part in 1..=6 {
        let half = format!(
            "{IN_FORCE}[proxy]\nevent_logging = \"show\"\n# {}\n",
            "x".repeat(part)
        );
        bench.write_config(&half);
        tokio::time::sleep(2 * SECOND).await;
        assert_eq!(reloads(&mut events), (0, 0), "part {part}");
        assert_eq!(bench.core.event_logging(), EventLogging::Hide);
    }
    bench.write_config(&format!("{IN_FORCE}[proxy]\nevent_logging = \"block\"\n"));
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(reloads(&mut events), (0, 0));
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(reloads(&mut events), (1, 0));
    assert_eq!(bench.core.event_logging(), EventLogging::Block);
    assert!(in_force(&bench));
}

/// The watcher's first look, and a save that leaves the settings as they
/// are in force, change nothing and send nothing.
#[tokio::test(start_paused = true)]
async fn a_save_that_changes_nothing_reloads_nothing() {
    let text = "[proxy]\nevent_logging = \"block\"\n";
    let bench = bench(text, vec![fresh(1)]);
    let (_, mut events) = bench.core.subscribe();
    first_look().await;
    assert_eq!(reloads(&mut events), (0, 0));
    // The same text saved again: a new modification time, no new setting.
    tokio::time::sleep(SECOND).await;
    bench.write_config(text);
    tokio::time::sleep(10 * SECOND).await;
    assert_eq!(reloads(&mut events), (0, 0));
    assert_eq!(bench.core.event_logging(), EventLogging::Block);
}

/// A save between the wiring's read of the file and the core's start is
/// taken without waiting for the next save. The first look settles like
/// any other: it sees the file, and the look after it, finding it still,
/// reads it.
#[tokio::test(start_paused = true)]
async fn a_file_changed_before_the_first_look_is_read_once_it_holds_still() {
    let bench = Setup::new("", vec![fresh(1)]).start();
    let (_, mut events) = bench.core.subscribe();
    bench.write_config("[proxy]\nevent_logging = \"block\"\n");
    first_look().await;
    assert_eq!(bench.core.event_logging(), EventLogging::Hide);
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(bench.core.event_logging(), EventLogging::Block);
    assert_eq!(reloads(&mut events), (1, 0));
}

/// A file deleted on disk, as an editor deletes it before it writes it
/// again, is refused once it has stayed gone for a look, rather than read as the
/// defaults: the settings in force stay, the fault says the file is
/// missing, and `ReloadRefused` is sent once however many looks find it
/// gone. A reload asked for finds the same. The file written back is taken
/// as any change is, and clears the fault.
#[tokio::test(start_paused = true)]
async fn a_file_that_goes_missing_leaves_the_settings_in_force() {
    let bench = started().await;
    let (_, mut events) = bench.core.subscribe();
    fs::remove_file(path(&bench)).unwrap();
    tokio::time::sleep(10 * SECOND).await;
    assert_eq!(reloads(&mut events), (0, 1));
    let missing = format!("the config file {} is missing", path(&bench).display());
    assert_eq!(fault(&bench), Some(missing.clone()));
    assert!(in_force(&bench));

    let asked = bench.core.reload().await.unwrap();
    assert_eq!(asked, Reloaded::Refused { fault: missing });
    assert_eq!(reloads(&mut events), (0, 1));
    assert!(in_force(&bench));

    bench.write_config(IN_FORCE);
    settled().await;
    assert_eq!(reloads(&mut events), (1, 0));
    assert_eq!(fault(&bench), None);
    assert!(in_force(&bench));
}

/// A server that started with no config file has the defaults, and a file
/// still missing is no fault: nothing is sent at the watcher's looks, and a
/// reload asked for takes the defaults. A file that appears later is taken
/// as any change is, and one that goes missing after that is refused.
#[tokio::test(start_paused = true)]
async fn a_server_started_with_no_file_keeps_the_defaults_and_takes_one_that_appears() {
    let bench = Setup::new("", vec![fresh(1)]).no_config_file().start();
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    settled().await;
    assert_eq!(reloads(&mut events), (0, 0));
    let asked = bench.core.reload().await.unwrap();
    assert_eq!(
        asked,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    assert_eq!((reloads(&mut events), fault(&bench)), ((1, 0), None));

    bench.write_config(IN_FORCE);
    settled().await;
    assert_eq!(reloads(&mut events), (1, 0));
    assert!(in_force(&bench));

    fs::remove_file(path(&bench)).unwrap();
    settled().await;
    assert_eq!(reloads(&mut events), (0, 1));
    assert!(in_force(&bench));
}

/// A file emptied, as an editor empties it before it writes it again, or
/// left with white space alone, is refused rather than read as the
/// defaults, and so is a file that cannot be read: a folder where it was,
/// or a file whose permissions shut this process out. Each fault clears
/// when the file can be read again, a change of permissions alone included.
#[tokio::test(start_paused = true)]
async fn a_file_that_is_emptied_or_cannot_be_read_leaves_the_settings_in_force() {
    let bench = started().await;
    let file = path(&bench);
    let (_, mut events) = bench.core.subscribe();
    let empty = format!("the config file {} is empty", file.display());
    for blank in ["", "\n  \n"] {
        fs::write(&file, blank).unwrap();
        settled().await;
        assert_eq!(reloads(&mut events), (0, 1), "{blank:?}");
        assert_eq!(fault(&bench), Some(empty.clone()));
        assert!(in_force(&bench));
    }
    bench.write_config(IN_FORCE);
    settled().await;
    assert_eq!((reloads(&mut events), fault(&bench)), ((1, 0), None));

    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    settled().await;
    assert_eq!(reloads(&mut events), (0, 1));
    let unreadable = format!("cannot read the config file {}", file.display());
    assert!(fault(&bench).unwrap().starts_with(&unreadable));
    assert!(in_force(&bench));
    fs::remove_dir(&file).unwrap();
    bench.write_config(IN_FORCE);
    settled().await;
    assert_eq!((reloads(&mut events), fault(&bench)), ((1, 0), None));

    // A superuser reads the file whatever its permissions, and then there
    // is nothing to refuse.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&file).is_err() {
            settled().await;
            assert_eq!(reloads(&mut events), (0, 1));
            assert!(fault(&bench).unwrap().starts_with(&unreadable));
            assert!(in_force(&bench));
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        settled().await;
        assert_eq!(fault(&bench), None);
        assert!(in_force(&bench));
    }
}

/// A server that started with an empty file read it as the defaults, and
/// an empty file after it is the same file: it is taken, with no fault.
#[tokio::test(start_paused = true)]
async fn a_server_started_with_an_empty_file_takes_an_empty_file() {
    let bench = bench("", vec![fresh(1)]);
    first_look().await;
    let (_, mut events) = bench.core.subscribe();
    bench.write_config("\n");
    settled().await;
    assert_eq!((reloads(&mut events), fault(&bench)), ((1, 0), None));
}
