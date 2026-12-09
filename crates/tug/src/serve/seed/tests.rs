//! Seeds written to a temporary folder and read by a real store.

use std::path::Path;

use serde_json::{Value, json};
use tug_core::Core;
use tug_domain::{Account, AccountThresholds, Quota, Window};

use super::*;
use crate::serve::snapshot;
use crate::serve::testing::{Captured, DAY, Folder, HOUR, START, add, clock, id, keep, served};

const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

/// Account `number` of a seed, named `name`, with made-up tokens and no
/// reading.
fn seeded(number: u64, name: &str) -> SeedAccount {
    SeedAccount {
        id: number,
        name: name.to_owned(),
        provider: None,
        codex_account_id: None,
        codex_plan_type: None,
        access_token: format!("seed-access-{number}"),
        refresh_token: Some(format!("seed-refresh-{number}")),
        expires_at: (START + HOUR).as_millis(),
        five_hour: None,
        weekly: None,
        fable: None,
    }
}

fn seed(accounts: Vec<SeedAccount>) -> Seed {
    Seed {
        version: Seed::VERSION,
        accounts,
    }
}

/// The config of a test whose seed is the file `path`.
fn seeding(path: &Path) -> Config {
    format!(
        "testing = true\n[test]\nseed = {:?}\n",
        path.to_str().unwrap()
    )
    .parse()
    .unwrap()
}

/// Writes `seed` as the file `seed.json` in `folder`, and gives its path.
fn write_seed(folder: &Folder, seed: &Seed) -> std::path::PathBuf {
    let path = folder.path("seed.json");
    fs::write(&path, serde_json::to_vec_pretty(seed).unwrap()).unwrap();
    path
}

/// Returns the snapshot and store after running `seed::fill` on `folder`.
fn filled(folder: &Folder, config: &Config) -> Result<(Snapshot, Store), Error> {
    fill(config, &folder.state(), folder.open())
}

fn names(snapshot: &Snapshot) -> Vec<&str> {
    snapshot
        .accounts
        .iter()
        .map(|account| account.name().as_str())
        .collect()
}

fn restored(snapshot: &Snapshot, place: usize) -> Account {
    snapshot.accounts[place]
        .clone()
        .restore(AccountSettings::new(0, AccountThresholds::Inherit))
}

#[test]
fn a_seed_fills_an_empty_folder_and_a_folder_with_an_account_ignores_it() {
    let folder = Folder::new();
    let path = write_seed(&folder, &seed(vec![seeded(3, "work"), seeded(1, "spare")]));
    let config = seeding(&path);

    let (snapshot, store) = filled(&folder, &config).unwrap();
    assert_eq!(names(&snapshot), ["work", "spare"]);
    let ids: Vec<u64> = snapshot.accounts.iter().map(|a| a.id().into()).collect();
    assert_eq!(ids, [3, 1]);
    let kept = &snapshot.credentials[&id(3)];
    assert_eq!(kept.access().expose(), "seed-access-3");
    assert_eq!(
        kept.refresh().map(tug_store::Secret::expose),
        Some("seed-refresh-3")
    );
    assert_eq!(kept.expires_at(), START + HOUR);
    assert_eq!(snapshot.credentials.len(), 2);
    drop((snapshot, store));

    // A restart inside a test reads the folder the first start left, though
    // the seed file now says otherwise.
    write_seed(&folder, &seed(vec![seeded(5, "other")]));
    let (snapshot, _store) = filled(&folder, &config).unwrap();
    assert_eq!(names(&snapshot), ["work", "spare"]);
}

/// A folder that holds a credential and no account, as a crash between the
/// two writes of an added account leaves it, is not empty either.
#[test]
fn a_folder_with_a_credential_alone_ignores_the_seed() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        keep(&store, 9);
    }
    let path = write_seed(&folder, &seed(vec![seeded(1, "work")]));
    let (snapshot, _store) = filled(&folder, &seeding(&path)).unwrap();
    assert!(snapshot.accounts.is_empty());
    assert_eq!(snapshot.credentials.len(), 1);
}

/// With no seed named, or with `testing` off, no file is read: the path
/// below names nothing, and the folder is handed back as it was.
#[test]
fn a_config_with_no_seed_reads_no_file() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
    }
    for text in [
        "",
        "testing = true\n",
        "testing = true\n[test]\nallow_loopback = true\n",
    ] {
        let config: Config = text.parse().unwrap();
        let (snapshot, _store) = filled(&folder, &config).unwrap();
        assert_eq!(names(&snapshot), ["work"], "{text}");
    }
    let empty = Folder::new();
    let (snapshot, _store) = filled(&empty, &Config::default()).unwrap();
    assert!(snapshot.accounts.is_empty());
}

/// Readings go in as the domain's quota with the time each was seen, and a
/// seeded 5-hour or weekly reading says which shared windows the plan has.
#[test]
fn a_seed_with_readings_starts_from_them() {
    let folder = Folder::new();
    let mut work = seeded(1, "work");
    work.five_hour = Some(SeedReading {
        used: 0.5,
        resets_at: Some((START + HOUR).as_millis()),
        seen_at: START.as_millis(),
    });
    work.fable = Some(SeedReading {
        used: 1.01,
        resets_at: None,
        seen_at: (START - 31 * MINUTE).as_millis(),
    });
    let mut spare = seeded(2, "spare");
    spare.weekly = Some(SeedReading {
        used: 0.2,
        resets_at: Some((START + DAY).as_millis()),
        seen_at: START.as_millis(),
    });
    let plain = seeded(3, "plain");
    let path = write_seed(&folder, &seed(vec![work, spare, plain]));
    let (snapshot, _store) = filled(&folder, &seeding(&path)).unwrap();

    let work = restored(&snapshot, 0);
    let quota = work.quota();
    let five_hour = quota.five_hour().reading().unwrap();
    assert_eq!((five_hour.value().value(), five_hour.at()), (0.5, START));
    assert_eq!(quota.five_hour().resets_at(), Some(START + HOUR));
    let fable = quota.fable().reading().unwrap();
    assert_eq!(fable.value().value(), 1.01);
    assert_eq!(fable.at(), START - 31 * MINUTE);
    assert_eq!(quota.fable().resets_at(), None);
    assert_eq!(quota.weekly(), &Window::default());
    assert_eq!(
        (quota.five_hour_stated(), quota.weekly_stated()),
        (Some(true), Some(false))
    );

    let spare = restored(&snapshot, 1);
    assert_eq!(
        (
            spare.quota().five_hour_stated(),
            spare.quota().weekly_stated()
        ),
        (Some(false), Some(true))
    );
    assert_eq!(restored(&snapshot, 2).quota(), &Quota::default());
}

/// A seeded folder starts a core as any folder does: the first account in
/// the seed's order serves, with its seeded token.
#[tokio::test]
async fn a_seeded_folder_starts_a_core_that_serves_from_it() {
    let folder = Folder::new();
    let path = write_seed(&folder, &seed(vec![seeded(4, "work"), seeded(2, "spare")]));
    let config_text = format!(
        "testing = true\n[test]\nseed = {:?}\n",
        path.to_str().unwrap()
    );
    let config = folder.config(&config_text);
    let (snapshot, _store) = fill(config.config(), &folder.state(), folder.open()).unwrap();
    let start =
        snapshot::build_start(config, snapshot, Vec::new(), folder.claude(), clock()).unwrap();
    let running = Core::start(start).unwrap();
    let sent = served(&running.core).await;
    assert_eq!(sent, Some((id(4), "seed-access-4".to_owned())));
    running
        .core
        .shutdown(std::time::Duration::from_secs(5))
        .await;
}

/// A seed of a version this Tug does not know is refused by its version,
/// whatever else it holds, and nothing is written.
#[test]
fn a_seed_of_an_unknown_version_is_refused_and_nothing_is_written() {
    let folder = Folder::new();
    let path = folder.path("seed.json");
    let newer = json!({ "version": 2, "accounts": [{ "shape": "new" }] });
    fs::write(&path, newer.to_string()).unwrap();
    let error = filled(&folder, &seeding(&path)).unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Seed {
                fault: SeedFault::Version(2),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .ends_with("it has version 2, and this Tug reads version 1"),
        "{error}"
    );
    let (snapshot, _store) = folder.open();
    assert!(snapshot.accounts.is_empty() && snapshot.credentials.is_empty());
}

/// A seed is checked whole before anything is written: an account the
/// pool or the core would refuse leaves the folder empty, and the message
/// names the account by its place and never repeats what the file holds.
#[test]
fn a_seed_with_an_account_the_pool_would_refuse_writes_nothing() {
    let mut spaced = seeded(2, "spare");
    spaced.access_token = "two words".to_owned();
    let mut no_refresh = seeded(2, "spare");
    no_refresh.refresh_token = Some(String::new());
    let mut nan = seeded(2, "spare");
    nan.weekly = Some(SeedReading {
        used: f64::INFINITY,
        resets_at: None,
        seen_at: 0,
    });
    let cases = [
        (seeded(1, "spare"), "an ID an earlier account has"),
        (seeded(2, " work "), "a name an earlier account has"),
        (seeded(2, "red\u{1b}[31m"), "a name that is empty"),
        (spaced, "a token that is empty"),
        (no_refresh, "a token that is empty"),
        (nan, "a reading that is not a finite number"),
    ];
    for (second, problem) in cases {
        let seed = seed(vec![seeded(1, "work"), second]);
        let error = match check(&seed) {
            Ok(_) => panic!("{seed:?} passed"),
            Err(fault) => fault,
        };
        assert!(
            matches!(error, SeedFault::Account { place: 2, problem: found } if found.starts_with(problem)),
            "{error:?}"
        );
        // JSON has no infinity, so only the others go through a file.
        if seed.accounts[1].weekly.is_none() {
            refused_whole(&seed);
        }
    }
}

/// `seed`, written to a file and filled into an empty folder, is refused by
/// the place of its second account, and the folder stays empty.
fn refused_whole(seed: &Seed) {
    let folder = Folder::new();
    let path = write_seed(&folder, seed);
    let message = filled(&folder, &seeding(&path)).unwrap_err().to_string();
    assert!(message.contains("its account number 2 has"), "{message}");
    for secret in ["seed-access", "two words", "red"] {
        assert!(!message.contains(secret), "{message}");
    }
    let (snapshot, _store) = folder.open();
    assert!(snapshot.accounts.is_empty() && snapshot.credentials.is_empty());
}

/// A file that is not a seed is refused by line and column alone, because
/// serde's own message can repeat a value, such as a token in the wrong
/// field. A missing file is refused with the system's reason.
#[test]
fn a_file_that_is_not_a_seed_is_refused_without_its_content() {
    let folder = Folder::new();
    let path = folder.path("seed.json");
    let texts = [
        r#"{"version":1,"accounts":[{"id":1,"name":"work","access_token":"a","expires_at":"secret-token-y"}]}"#,
        r#"{"version":1,"accounts":[],"extra":"secret-token-y"}"#,
        r#"{"version":"secret-token-y"}"#,
        "secret-token-y",
    ];
    for text in texts {
        fs::write(&path, text).unwrap();
        let error = filled(&folder, &seeding(&path)).unwrap_err();
        assert!(
            matches!(
                &error,
                Error::Seed {
                    fault: SeedFault::Syntax { line: 1, .. },
                    ..
                }
            ),
            "{text}: {error:?}"
        );
        assert!(!error.to_string().contains("secret-token-y"), "{error}");
    }
    let missing = folder.path("missing.json");
    let error = filled(&folder, &seeding(&missing)).unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Seed {
                fault: SeedFault::Read(_),
                ..
            }
        ),
        "{error:?}"
    );
}

/// Verifies the serialized JSON structure and optional-field defaults of
/// [`Seed`].
#[test]
fn seed_json_matches_expected_schema() {
    let mut work = seeded(1, "work");
    work.weekly = Some(SeedReading {
        used: 0.2,
        resets_at: Some(1_800_086_400_000),
        seen_at: 1_800_000_000_000,
    });
    let mut spare = seeded(2, "spare");
    spare.refresh_token = None;
    let seed = seed(vec![work, spare]);
    let written: Value = serde_json::to_value(&seed).unwrap();
    assert_eq!(
        written,
        json!({
            "version": 1,
            "accounts": [
                {
                    "id": 1, "name": "work",
                    "access_token": "seed-access-1", "refresh_token": "seed-refresh-1",
                    "expires_at": 1_800_003_600_000_i64,
                    "five_hour": null,
                    "weekly": { "used": 0.2, "resets_at": 1_800_086_400_000_i64, "seen_at": 1_800_000_000_000_i64 },
                    "fable": null,
                },
                {
                    "id": 2, "name": "spare",
                    "access_token": "seed-access-2", "refresh_token": null,
                    "expires_at": 1_800_003_600_000_i64,
                    "five_hour": null, "weekly": null, "fable": null,
                },
            ],
        })
    );
    // The fields that may be left out read as absent.
    let short = json!({
        "version": 1,
        "accounts": [{ "id": 2, "name": "spare", "access_token": "seed-access-2", "expires_at": 1_800_003_600_000_i64 }],
    });
    let read: Seed = serde_json::from_value(short).unwrap();
    assert_eq!(read.accounts, seed.accounts[1..]);
}

/// No token reaches a `Debug` line or a log line.
#[test]
fn a_seed_prints_no_token() {
    let printed = format!("{:?}", seed(vec![seeded(1, "work")]));
    for secret in ["seed-access-1", "seed-refresh-1"] {
        assert!(!printed.contains(secret), "{printed}");
    }
    assert!(printed.contains("[redacted]"), "{printed}");

    let captured = Captured::new();
    let folder = Folder::new();
    let path = write_seed(&folder, &seed(vec![seeded(1, "work")]));
    filled(&folder, &seeding(&path)).unwrap();
    let text = captured.text();
    assert!(
        text.contains("the state folder was filled from the seed"),
        "{text}"
    );
    assert!(
        !text.contains("seed-access") && !text.contains("seed-refresh"),
        "{text}"
    );
}
