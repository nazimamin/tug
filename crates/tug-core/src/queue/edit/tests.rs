//! Tests of config file edits, with the file in the test's own folder and
//! the store played by a stand-in. The file lock is held in real time so lock
//! contention tests wait a quarter of a second.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};
use tug_config::ClientMode;
use tug_domain::{Current, Provider, Ratio, Record};

use super::*;
use crate::event::{Event, Stamped};
use crate::launch::{Client, NewLaunch};
use crate::testing::{Bench, Kept, Setup, ask, fresh, id, lease};

/// The config file of most tests: two accounts' tables, and comments a
/// person wrote, which every edit keeps.
const TEXT: &str = "\
# Mine.
[pool] # the pool
switch_threshold = 0.95 # by hand

[pool.storm_ramp]
enabled = false

# Work.
[accounts.account-1]
priority = 3 # third

[accounts.account-2]
priority = 5
";

fn ratio(value: f64) -> Ratio {
    Ratio::new(value).unwrap()
}

/// One number for every bucket.
fn whole(value: f64) -> SettingsEdit {
    SettingsEdit::PoolThreshold(ThresholdEdit::Whole(ratio(value)))
}

fn name(text: &str) -> AccountName {
    AccountName::new(text).unwrap()
}

fn rename(number: u64, to: &str) -> Command {
    Command::Rename {
        account: id(number),
        name: name(to),
    }
}

/// The config file's text as it is on disk.
fn on_disk(bench: &Bench) -> String {
    std::fs::read_to_string(config_path(bench)).unwrap()
}

fn config_path(bench: &Bench) -> PathBuf {
    bench.folder().join("config.toml")
}

/// Takes the config file's lock as another program would, and holds it
/// until the file is dropped.
fn hold_lock(bench: &Bench) -> File {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(bench.folder().join("config.toml.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

/// Lets `pause` of real time pass while the runtime goes on running tasks.
async fn real_sleep(pause: Duration) {
    tokio::task::spawn_blocking(move || std::thread::sleep(pause))
        .await
        .unwrap();
}

/// The pool's default threshold in force.
fn default_threshold(bench: &Bench) -> f64 {
    bench.core.with(|state, _, _| {
        let thresholds = state.pool.settings().thresholds();
        thresholds.default_ratio().value()
    })
}

/// Account `number`'s name and priority in the pool.
fn named(bench: &Bench, number: u64) -> (String, i32) {
    bench.core.with(|state, _, _| {
        let found = state.pool.account(id(number)).unwrap();
        (found.name().to_string(), found.priority())
    })
}

/// Every non-prober event a subscriber got so far (`started()` calls `reload`,
/// which schedules an asynchronous background probe).
fn received(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<Event> {
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|stamped| stamped.event.clone())
        .filter(|event| !matches!(event, Event::ProbeFinished { .. }))
        .collect()
}

/// A core of accounts 1 and 2 under [`TEXT`], each account's priority and
/// thresholds taken from it as a start through the wiring takes them.
async fn started() -> Bench {
    let bench = Setup::new(TEXT, vec![fresh(1), fresh(2)]).on(1).start();
    bench.core.reload().await.unwrap();
    bench
}

/// A threshold and a priority are written in one edit that preserves comments,
/// and the updated file is put in force immediately so the next request is
/// ranked by the new priority. The edit returns the affected account view.
#[tokio::test(start_paused = true)]
async fn an_edit_keeps_the_files_comments_and_puts_the_new_value_in_force() {
    let bench = started().await;
    assert_eq!(lease(bench.open(ask(None)).next().await).account(), id(1));
    let (_, mut events) = bench.core.subscribe();
    let first = SettingsEdit::Priority {
        account: id(2),
        place: Place::First,
    };
    let edited = bench.core.edit(vec![whole(0.91), first]).await.unwrap();
    assert_eq!(
        on_disk(&bench),
        TEXT.replace("0.95 # by hand", "0.91 # by hand")
            .replace("priority = 5", "priority = -1")
    );
    assert_eq!(
        edited.reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    assert_eq!(edited.dropped, []);
    let accounts: Vec<(AccountId, i32)> = edited
        .accounts
        .iter()
        .map(|view| (view.account().id(), view.account().priority()))
        .collect();
    assert_eq!(accounts, [(id(2), -1)]);
    assert!((default_threshold(&bench) - 0.91).abs() < f64::EPSILON);
    let told = received(&mut events);
    assert!(
        told.contains(&Event::Pool(tug_domain::Event::PriorityChanged {
            account: id(2)
        }))
    );
    assert_eq!(told.last(), Some(&Event::Reloaded));

    assert_eq!(lease(bench.open(ask(None)).next().await).account(), id(2));
    let (settings, _) = bench.core.settings();
    assert_eq!(settings.pool().thresholds().default_ratio(), ratio(0.91));
}

/// An edit re-reads from disk so a concurrent modification is not clobbered.
/// When another writer saves between the first read and the lock acquisition,
/// the edit reads again and applies on top of the newer file.
#[tokio::test(start_paused = true)]
async fn an_edit_is_made_again_on_a_file_that_changed_under_it() {
    let bench = started().await;
    let lock = hold_lock(&bench);
    let core = bench.core.clone();
    let edit = tokio::spawn(async move { core.edit(vec![whole(0.88)]).await });
    // By now the edit has read the file and tries the lock.
    real_sleep(Duration::from_millis(100)).await;
    let theirs = format!("{TEXT}\n[accounts.carol]\npriority = 4\n");
    bench.write_config(&theirs);
    drop(lock);
    edit.await.unwrap().unwrap();
    assert_eq!(
        on_disk(&bench),
        theirs.replace("0.95 # by hand", "0.88 # by hand")
    );
    assert!((default_threshold(&bench) - 0.88).abs() < f64::EPSILON);
}

/// An edit retries on a file that changed underneath it up to three times in
/// all. A file that changes on every attempt fails after the third read with
/// `config_changed` and writes nothing, leaving the other writer's last save
/// intact.
#[test]
fn an_edit_gives_up_after_three_changes_and_writes_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("config.toml");
    std::fs::write(&path, TEXT).unwrap();
    let mut reads = 0;
    let racing = |path: &Path| {
        let read = ConfigFile::read(path);
        reads += 1;
        std::fs::write(path, format!("# Saved {reads}.\n{TEXT}")).unwrap();
        read
    };
    let edit = Edit::PoolThreshold(ThresholdEdit::Whole(ratio(0.88)));

    let refused = edit_fresh(&path, &[edit], racing);

    assert!(
        matches!(refused, Err(tug_config::Error::Changed { .. })),
        "not given up as changed: {:?}",
        refused.map(|written| written.file)
    );
    assert_eq!(reads, 3);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("# Saved 3.\n{TEXT}")
    );
}

/// Editing a config file that fails validation is refused with the check's own
/// error, naming the key without echoing raw string values, and leaves both
/// disk and active settings unchanged.
#[tokio::test(start_paused = true)]
async fn an_edit_of_a_file_that_fails_its_check_writes_nothing() {
    let bench = started().await;
    let (_, mut events) = bench.core.subscribe();
    let broken = [
        (
            "[pool]\nswitch_threshold = 0.5\nhold_seconds = -5\n",
            "the config file was not edited: `pool.hold_seconds` must be a whole number of \
             seconds from 0 to 2147423, not -5",
        ),
        (
            "[proxy]\ndefault_client_mode = \"ada@example.com\"\n",
            "the config file was not edited: `proxy.default_client_mode` must be \"mitm\" or \
             \"base-url\"",
        ),
    ];
    for (text, said) in broken {
        bench.write_config(text);
        let refused = bench.core.edit(vec![whole(0.9)]).await;
        let Err(error @ Error::Config(_)) = refused else {
            panic!("not refused by the check: {refused:?}");
        };
        assert_eq!(error.to_string(), said);
        assert_eq!(on_disk(&bench), text);
        assert!((default_threshold(&bench) - 0.95).abs() < f64::EPSILON);
    }
    assert!(!received(&mut events).contains(&Event::Reloaded));
    assert_eq!(
        bench.core.server().0.client_mode(),
        ClientMode::Mitm,
        "the settings in force stay"
    );
}

/// An edit or a rename refused for a file that fails its check keeps that
/// fault, in full, as the settings' fault, as a refused reload does, so the
/// command line, which prints the settings' fault for a `config_invalid`
/// refusal, prints the fault the refusal met whether or not the file's
/// watcher has looked yet. The full form names the account's table as the
/// file writes it. A file mended, and an edit or a rename that then
/// succeeds, clears it.
#[tokio::test(start_paused = true)]
async fn a_refused_edit_or_rename_keeps_the_files_fault_in_full_until_the_file_is_mended() {
    let mut bench = started().await;
    let _disk = bench.disk();
    let (_, mut events) = bench.core.subscribe();
    let broken = format!("{TEXT}\n[accounts.\"ada@example.com\"]\nprioritty = 1\n");
    let fault = |bench: &Bench| bench.core.settings().0.fault().map(str::to_owned);

    bench.write_config(&broken);
    let refused = bench.core.edit(vec![whole(0.9)]).await;
    let Err(Error::Config(error)) = refused else {
        panic!("not refused by the check: {refused:?}");
    };
    let full = error.full().to_string();
    assert!(
        full.contains("accounts.\"ada@example.com\".prioritty"),
        "{full}"
    );
    assert_eq!(fault(&bench), Some(full.clone()));
    assert_eq!(bench.core.server().0.config_fault(), Some(full.as_str()));
    assert_eq!(received(&mut events), [Event::ReloadRefused]);

    bench.write_config(TEXT);
    bench.core.edit(vec![whole(0.9)]).await.unwrap();
    assert_eq!(fault(&bench), None);

    bench.write_config(&broken);
    let refused = bench.core.command(rename(1, "work")).await;
    let Err(Error::Config(error)) = refused else {
        panic!("not refused by the check: {refused:?}");
    };
    assert_eq!(fault(&bench), Some(error.full().to_string()));
    assert_eq!(named(&bench, 1).0, "account-1");

    bench.write_config(TEXT);
    bench.core.command(rename(1, "work")).await.unwrap();
    assert_eq!(fault(&bench), None);
}

/// The server tries the config file lock for 250 ms before failing and naming
/// the lock file, so a queued launch registration behind it waits no longer
/// than that and succeeds while the lock stays held. Nothing is written.
#[tokio::test(start_paused = true)]
async fn an_edit_that_meets_a_held_lock_is_refused_in_a_quarter_second_and_a_launch_is_registered_meanwhile()
 {
    let mut bench = started().await;
    let _disk = bench.disk();
    let lock = hold_lock(&bench);
    let began = std::time::Instant::now();
    let core = bench.core.clone();
    let edit = tokio::spawn(async move { core.edit(vec![whole(0.9)]).await });
    let core = bench.core.clone();
    let launch = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: 1,
        mode: ClientMode::Mitm,
        claude_config_dir: None,
        profile: None,
        rule: None,
    };
    let registered = tokio::spawn(async move { core.register_launch(launch).await });

    let refused = edit.await.unwrap();
    let refused_after = began.elapsed();
    let Err(Error::Config(tug_config::Error::LockHeld { path, waited })) = refused else {
        panic!("not refused for the lock: {refused:?}");
    };
    assert_eq!(path, bench.folder().join("config.toml.lock"));
    assert!(waited >= LOCK_TRY, "{waited:?}");
    assert!(
        (LOCK_TRY..Duration::from_secs(2)).contains(&refused_after),
        "{refused_after:?}"
    );
    registered.await.unwrap().unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(on_disk(&bench), TEXT);
    drop(lock);
}

/// Replacing a per-bucket threshold table with a single ratio removes the
/// bucket overrides and reports which entries were dropped (excluding the
/// default). Replacing an existing single ratio drops nothing.
#[tokio::test(start_paused = true)]
async fn one_number_takes_a_table_out_and_says_which_entries_went() {
    let table = "[pool]\nswitch_threshold = { default = 0.98, unified7d = 0.8 } # by bucket\n";
    let bench = Setup::new(table, vec![fresh(1)]).start();
    let edited = bench.core.edit(vec![whole(0.9)]).await.unwrap();
    assert_eq!(edited.dropped, [ThresholdKey::Bucket(Bucket::Weekly)]);
    assert_eq!(
        on_disk(&bench),
        "[pool]\nswitch_threshold = 0.9 # by bucket\n"
    );
    let own = bench.core.with(|state, _, _| {
        let thresholds = state.pool.settings().thresholds();
        (thresholds.default_ratio(), thresholds.own(Bucket::Weekly))
    });
    assert_eq!(own, (ratio(0.9), None));

    let edited = bench.core.edit(vec![whole(0.85)]).await.unwrap();
    assert_eq!(edited.dropped, []);

    let entry = |key: Bucket, value: f64| {
        SettingsEdit::PoolThreshold(ThresholdEdit::Entry(
            ThresholdKey::Bucket(key),
            ratio(value),
        ))
    };
    let edits = vec![
        entry(Bucket::Fable, 0.8),
        entry(Bucket::Weekly, 0.7),
        SettingsEdit::PoolThreshold(ThresholdEdit::Drop(Bucket::Weekly)),
        whole(0.95),
    ];
    let edited = bench.core.edit(edits).await.unwrap();
    assert_eq!(edited.dropped, [ThresholdKey::Bucket(Bucket::Fable)]);
    assert_eq!(
        on_disk(&bench),
        "[pool]\nswitch_threshold = 0.95 # by bucket\n"
    );
}

/// A rename moves the account's table to its new name with comments intact,
/// saves the record, and settles the file so the account keeps its priority
/// across reloads. Re-running after a crash between the file edit and the
/// record save finds no old table left, saves the record, and applies the
/// table's priority.
#[tokio::test(start_paused = true)]
async fn a_rename_moves_the_accounts_table_and_keeps_its_priority() {
    let mut bench = started().await;
    let disk = bench.disk();
    let outcome = bench.core.command(rename(1, "work")).await.unwrap();
    let view = outcome.account.unwrap();
    assert_eq!(
        (view.account().name().as_str(), view.account().priority()),
        ("work", 3)
    );
    assert_eq!(outcome.eligibility, None);
    let renamed = TEXT.replace("[accounts.account-1]", "[accounts.work]");
    assert_eq!(on_disk(&bench), renamed);
    let saved = Record::Renamed {
        account: id(1),
        name: name("work"),
    };
    assert_eq!(disk.kept(), [(Kept::Records(vec![saved]), true)]);
    bench.core.reload().await.unwrap();
    assert_eq!(named(&bench, 1), ("work".to_owned(), 3));

    // A crash after step 2: the table has the new name, the account the old.
    let cut_short = renamed.replace("[accounts.account-2]", "[accounts.spare]");
    bench.write_config(&cut_short);
    bench.core.reload().await.unwrap();
    assert_eq!(named(&bench, 2), ("account-2".to_owned(), 0));
    bench.core.command(rename(2, "spare")).await.unwrap();
    assert_eq!(on_disk(&bench), cut_short);
    assert_eq!(named(&bench, 2), ("spare".to_owned(), 5));
}

/// The next save that waits for an answer, past batched records.
async fn next_save(saves: &mut mpsc::Receiver<Save>) -> Save {
    loop {
        match saves.recv().await {
            Some(Save::Batched(_)) => {}
            Some(save) => return save,
            None => panic!("the core stopped"),
        }
    }
}

/// Step 3 of a rename: when the store does not save the record, the table
/// is renamed back, so the file is as it was and the account keeps its
/// name. When the way back fails too, here because another program wrote a
/// table for the old name meanwhile, the caller is told the change was not
/// saved, and the reason names the config file.
#[tokio::test(start_paused = true)]
async fn a_rename_whose_record_is_not_saved_puts_the_table_back() {
    let mut bench = started().await;
    let disk = bench.disk();
    disk.fail(true);
    let refused = bench.core.command(rename(1, "work")).await;
    assert!(matches!(refused, Err(Error::NotSaved(_))), "{refused:?}");
    assert_eq!(on_disk(&bench), TEXT);
    assert_eq!(named(&bench, 1), ("account-1".to_owned(), 3));

    let mut bench = started().await;
    let core = bench.core.clone();
    let renamed = tokio::spawn(async move { core.command(rename(1, "work")).await });
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written after the file");
    };
    let theirs = format!("{}\n[accounts.account-1]\npriority = 9\n", on_disk(&bench));
    bench.write_config(&theirs);
    let not = NotSaved {
        reason: "the disk is full".to_owned(),
    };
    done.send(Err(not)).unwrap();
    let Err(Error::NotSaved(not)) = renamed.await.unwrap() else {
        panic!("saved");
    };
    let path = config_path(&bench);
    assert_eq!(
        not.reason,
        format!(
            "the disk is full; the config file {} keeps the account's table under its new name",
            path.display()
        )
    );
    assert_eq!(on_disk(&bench), theirs);
    assert_eq!(named(&bench, 1).0, "account-1");
}

/// A removal deletes the account's table from `config.toml` while preserving
/// the rest of the file. When the cleanup fails (such as a held lock), the
/// removal still stands and the orphaned table remains behind.
#[tokio::test(start_paused = true)]
async fn a_removal_takes_the_accounts_table_out_of_the_file() {
    let mut bench = started().await;
    let _disk = bench.disk();
    let outcome = bench
        .core
        .command(Command::Remove { account: id(2) })
        .await
        .unwrap();
    assert_eq!((outcome.account, outcome.eligibility), (None, None));
    let without = TEXT.replace("\n[accounts.account-2]\npriority = 5\n", "");
    assert_eq!(on_disk(&bench), without);
    let left = bench.core.with(|state, _, _| state.pool.accounts().len());
    assert_eq!(left, 1);

    let lock = hold_lock(&bench);
    bench
        .core
        .command(Command::Remove { account: id(1) })
        .await
        .unwrap();
    drop(lock);
    let current = bench
        .core
        .with(|state, _, _| state.pool.current(Provider::Anthropic));
    assert_eq!(current, Current::None);
    assert_eq!(on_disk(&bench), without);
}

/// Editing a config file that has gone missing or been emptied since active
/// settings were loaded is refused just like a reload, preventing a fallback
/// to defaults from wiping active priorities. Nothing is written, active
/// settings stay in force, and the fault is recorded.
#[tokio::test(start_paused = true)]
async fn an_edit_of_a_file_gone_missing_or_blank_is_refused_as_a_reload_is() {
    for (gone, reason) in [(true, "is missing"), (false, "is empty")] {
        let bench = started().await;
        if gone {
            std::fs::remove_file(config_path(&bench)).unwrap();
        } else {
            std::fs::write(config_path(&bench), "\n").unwrap();
        }
        let edited = bench.core.edit(vec![whole(0.5)]).await.unwrap();
        let Reloaded::Refused { fault } = &edited.reloaded else {
            panic!("not refused: {edited:?}");
        };
        assert!(fault.ends_with(reason), "{fault}");
        assert_eq!(config_path(&bench).exists(), !gone);
        if !gone {
            assert_eq!(on_disk(&bench), "\n");
        }
        assert_eq!((named(&bench, 1).1, named(&bench, 2).1), (3, 5));
        assert!((default_threshold(&bench) - 0.95).abs() < 1e-9);
        let kept = bench.core.with(|state, _, _| state.config_fault.clone());
        assert_eq!(kept.as_deref(), Some(fault.as_str()));
    }
}

/// Renaming onto a name whose config table was left behind by an earlier
/// removal is refused with [`Error::TableLeft`] rather than a generic config
/// error, leaving both the account name and the file unchanged.
#[tokio::test(start_paused = true)]
async fn a_rename_onto_a_name_whose_table_is_left_is_refused_with_its_own_error() {
    let mut bench = started().await;
    let _disk = bench.disk();
    let lock = hold_lock(&bench);
    bench
        .core
        .command(Command::Remove { account: id(2) })
        .await
        .unwrap();
    drop(lock);
    let left = on_disk(&bench);
    assert!(left.contains("[accounts.account-2]"), "{left}");
    let refused = bench.core.command(rename(1, "account-2")).await;
    assert!(matches!(refused, Err(Error::TableLeft)), "{refused:?}");
    assert_eq!(named(&bench, 1).0, "account-1");
    assert_eq!(on_disk(&bench), left);
}

/// A removal whose config-file cleanup fails (such as a held lock) still
/// succeeds and sets `Outcome::table_left = true` so callers can inform the
/// operator. A clean removal reports `table_left = false`.
#[tokio::test(start_paused = true)]
async fn a_removal_says_when_the_accounts_table_stayed_in_the_file() {
    let mut bench = started().await;
    let _disk = bench.disk();
    let lock = hold_lock(&bench);
    let held = bench
        .core
        .command(Command::Remove { account: id(2) })
        .await
        .unwrap();
    drop(lock);
    assert!(held.table_left);
    assert!(on_disk(&bench).contains("[accounts.account-2]"));
    let taken = bench
        .core
        .command(Command::Remove { account: id(1) })
        .await
        .unwrap();
    assert!(!taken.table_left);
    assert!(!on_disk(&bench).contains("[accounts.account-1]"));
}

/// Settings edits, `SettingsView` sources, `route_previews`, and
/// `recent_models` + `RequestStarted`/`RequestFinished` lifecycle events.
#[tokio::test(start_paused = true)]
async fn edits_settings_view_route_previews_and_activity_events() {
    let bench = started().await;
    let (_, mut events) = bench.core.subscribe();
    let edits = vec![
        SettingsEdit::DisplayOrder {
            account: id(1),
            order: Some(2),
        },
        SettingsEdit::QuotaBarPercent(true),
        SettingsEdit::QuotaBarStretch(true),
        SettingsEdit::AccountSort(tug_config::AccountSort::WeeklyReset),
        SettingsEdit::TerminalOnly(true),
        SettingsEdit::SessionTitlesWidth(24),
        SettingsEdit::UpsertStandingRule(tug_config::StandingRuleConfig {
            name: tug_domain::RuleName::new("fable").unwrap(),
            when: tug_config::WhenConfig {
                provider: Some(Provider::Anthropic),
                models: vec![tug_domain::ModelPattern::new("*fable*").unwrap()],
            },
            accounts: Some(tug_config::AccountChoiceConfig::Prefer(vec![name(
                "account-1",
            )])),
            model: None,
            bucket: None,
            on_unavailable: None,
            color: Some(tug_config::RouteColor::Yellow),
        }),
    ];
    let edited = bench.core.edit(edits).await.unwrap();
    assert_eq!(
        edited.reloaded,
        Reloaded::InForce {
            restart: Vec::new()
        }
    );
    let (settings, _) = bench.core.settings();
    assert!(settings.proxy().terminal_only());
    assert_eq!(settings.proxy().session_titles_width(), 24);
    assert!(settings.display().quota_bar_percent());
    assert!(settings.display().quota_bar_stretch());
    assert_eq!(
        settings.display().account_sort(),
        tug_config::AccountSort::WeeklyReset
    );
    assert_eq!(
        settings.source("proxy.terminal_only"),
        tug_config::ValueSource::File
    );

    let (routes, _) = bench.core.route_previews();
    assert!(
        routes
            .iter()
            .any(|r| r.name.as_str() == "fable" && !r.auto_created)
    );

    // Request lifecycle events + recent_models tracking.
    let req_id = tug_domain::Text::new("req-42").unwrap();
    let mut flight = bench.open(crate::flight::Opening {
        request_id: Some(req_id.clone()),
        method: Some(tug_domain::Text::new("POST").unwrap()),
        path: Some(tug_domain::Text::new("/v1/messages").unwrap()),
        ..ask(Some("sess-1"))
    });
    let sent = lease(flight.next().await);
    assert_eq!(
        flight.head(sent, crate::testing::served()),
        crate::flight::After::Relay
    );
    flight.end(crate::flight::End::Completed {
        status: http::StatusCode::OK,
        usage: None,
    });
    drop(flight);
    let told = received(&mut events);
    let started_id = told.iter().find_map(|e| {
        if let Event::RequestStarted { flight_id, .. } = e {
            Some(*flight_id)
        } else {
            None
        }
    });
    let finished_id = told.iter().find_map(|e| {
        if let Event::RequestFinished { flight_id, .. } = e {
            Some(*flight_id)
        } else {
            None
        }
    });
    assert!(started_id.is_some() && started_id == finished_id);
    let (accounts, _) = bench.core.accounts();
    let acc1 = accounts.iter().find(|a| a.account().id() == id(1)).unwrap();
    assert_eq!(acc1.display_order(), Some(2));
    assert_eq!(acc1.recent_models().len(), 1);
}
