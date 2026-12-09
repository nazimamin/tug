//! `tug threshold` and `tug accounts priority`: through the server, with a held
//! lock asked again for 5 seconds, and with the server down through the config
//! file itself.

use std::fs::{self, File};
use std::time::{Duration, Instant};

use serde_json::Value;
use tug_cli::Exit;
use tug_protocol::{
    Account, ErrorCode, Place, Settings, SettingsChanged, SettingsEdit, ThresholdKey, Thresholds,
};

use crate::actions::settings;
use crate::fake::{Fake, Replies};
use crate::replies::{WORK, account_list, work};
use crate::snapshot::snapshot;
use crate::support::World;

const SETTINGS: &str = "GET /v1/settings";
const EDIT: &str = "PATCH /v1/settings";

/// The settings after an edit: the pool's threshold `thresholds`.
fn changed(
    thresholds: Thresholds,
    dropped: Vec<ThresholdKey>,
    accounts: Vec<Account>,
) -> SettingsChanged {
    let mut settings = settings();
    settings.pool.switch_threshold = thresholds;
    SettingsChanged {
        settings,
        dropped,
        accounts,
    }
}

fn whole(default: f64) -> Thresholds {
    Thresholds::from_iter([(ThresholdKey::Default, default)])
}

/// The edits the server was sent, one list for each `PATCH`.
fn edits_sent(fake: &Fake) -> Vec<Vec<SettingsEdit>> {
    let patches: Vec<Value> = fake.sent().bodies(EDIT);
    patches
        .into_iter()
        .map(|patch| serde_json::from_value(patch["edits"].clone()).unwrap())
        .collect()
}

#[tokio::test]
async fn threshold_with_no_argument_shows_the_table() {
    // Shows the default threshold, each per-bucket entry, and usage help.
    let world = World::new();
    let fake = world.serve(Replies::new().json(SETTINGS, &settings()));
    let ran = world.run(&["threshold"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("threshold.txt", &ran.out);
    let ran = world.run(&["threshold", "--json"]).await;
    snapshot("threshold.json", &ran.out);
    let printed: Settings = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed, settings());
    assert_eq!(fake.sent().routes, [SETTINGS; 2]);
}

#[tokio::test]
async fn a_percent_is_sent_as_a_ratio_with_its_tenths() {
    // 98.5 becomes 0.985; setting a whole threshold clears per-bucket overrides
    // and reports which entries were removed.
    let world = World::new();
    let reply = changed(whole(0.985), vec![ThresholdKey::Unified7d], Vec::new());
    let fake = world.serve(Replies::new().json(EDIT, &reply));
    let ran = world.run(&["threshold", "98.5"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Dropped the per-bucket thresholds (unified7d): one number governs every bucket.\n\
         Switch threshold set to 98.5%.\n"
    );
    assert_eq!(
        edits_sent(&fake),
        [vec![SettingsEdit::SwitchThreshold { ratio: 0.985 }]]
    );
    let ran = world.run(&["threshold", "98.5", "--json"]).await;
    snapshot("threshold-set.json", &ran.out);
    assert_eq!(
        serde_json::from_str::<SettingsChanged>(&ran.out).unwrap(),
        reply
    );
}

#[tokio::test]
async fn a_bucket_is_set_and_default_drops_it() {
    // Sets a bucket entry and removes one with `=default`, printing the updated
    // table.
    let world = World::new();
    let table = Thresholds::from_iter([
        (ThresholdKey::Default, 0.95),
        (ThresholdKey::Unified7d, 0.9),
        (ThresholdKey::Unified7dFable, 0.8),
    ]);
    let fake = world.serve(Replies::new().json(EDIT, &changed(table, Vec::new(), Vec::new())));
    let ran = world
        .run(&[
            "threshold",
            "unified7d=90",
            "unified7d_fable=80",
            "default=95",
            "unified5h=default",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Switch threshold: 95%\n  unified7d: 90%\n  unified7d_fable: 80%\n"
    );
    assert_eq!(
        edits_sent(&fake),
        [vec![
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Unified7d,
                ratio: 0.9
            },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Unified7dFable,
                ratio: 0.8
            },
            SettingsEdit::SwitchThresholdEntry {
                key: ThresholdKey::Default,
                ratio: 0.95
            },
            SettingsEdit::SwitchThresholdDrop {
                key: ThresholdKey::Unified5h
            },
        ]]
    );
}

#[tokio::test]
async fn a_percent_out_of_range_an_unknown_bucket_and_a_mix_of_forms_are_exit_2() {
    // Invalid forms exit 2 locally without sending any request.
    let world = World::new();
    let fake = world.serve(Replies::new());
    let usage = [
        "Usage: tug threshold                       show the thresholds",
        "       tug threshold <1-100>               one number for every bucket",
        "       tug threshold <key>=<1-100|default>...   one entry of the table each",
    ];
    let cases: [(&[&str], &str); 7] = [
        (
            &["0"],
            "tug: a threshold is a percent from 1 to 100, not \"0\"",
        ),
        (
            &["101"],
            "tug: a threshold is a percent from 1 to 100, not \"101\"",
        ),
        (
            &["abc"],
            "tug: a threshold is a percent from 1 to 100, not \"abc\"",
        ),
        (
            &["unified7d=0"],
            "tug: a threshold is a percent from 1 to 100, not \"0\"",
        ),
        (
            &["weekly=90"],
            "tug: unknown quota bucket \"weekly\": expected one of default, unified5h, \
             unified7d, unified7d_sonnet, unified7d_fable, tokens, requests",
        ),
        (
            &["90", "unified7d=80"],
            "tug: give one percent, or one or more <key>=<percent> pairs, but not both",
        ),
        (
            &["default=default"],
            "tug: the default threshold is the fallback: set it to a number",
        ),
    ];
    for (args, reason) in cases {
        let line: Vec<&str> = ["threshold"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let ran = world.run(&line).await;
        assert_eq!(ran.exit, Exit::USAGE, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(ran.err[0], reason, "{args:?}");
        assert_eq!(ran.err[1..], usage, "{args:?}");
    }
    assert_eq!(fake.sent().routes, [""; 0], "nothing is sent");
}

#[tokio::test]
async fn priority_first_prints_the_number_the_server_wrote() {
    // Prints the concrete priority computed by the server for `--first`.
    let world = World::new();
    let placed = Account {
        priority: -6,
        ..work()
    };
    let reply = changed(settings().pool.switch_threshold, Vec::new(), vec![placed]);
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(EDIT, &reply),
    );
    let ran = world
        .run(&["accounts", "priority", "work", "--first"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Set priority of \"work\" to -6 (lower is preferred).\n"
    );
    let ran = world
        .run(&["accounts", "priority", "ada@example.com", "-3"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Set priority of \"work\" to -6 (lower is preferred).\n"
    );
    let ran = world
        .run(&["accounts", "priority", "work", "--last", "--json"])
        .await;
    assert_eq!(
        serde_json::from_str::<SettingsChanged>(&ran.out).unwrap(),
        reply
    );
    let edit = |place| {
        vec![SettingsEdit::Priority {
            account: WORK,
            place,
        }]
    };
    assert_eq!(
        edits_sent(&fake),
        [
            edit(Place::First),
            edit(Place::At { priority: -3 }),
            edit(Place::Last)
        ]
    );
}

/// A config file with the user's own comments.
const COMMENTED: &str = "\
# Mine.
[pool] # the pool
switch_threshold = { default = 0.95, unified7d = 0.9 } # by bucket

# Work.
[accounts.work]
priority = 1 # first
";

#[tokio::test]
async fn with_the_server_down_threshold_and_priority_edit_the_file_and_every_other_command_is_exit_3()
 {
    // Offline edits modify `config.toml` in place while preserving comments.
    let world = World::new();
    fs::write(&world.config, COMMENTED).unwrap();
    let ran = world.run(&["threshold"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(
        ran.out
            .starts_with("Switch threshold: 95%\n  unified7d: 90%\nSet with:"),
        "{ran:?}"
    );

    let ran = world
        .run(&["threshold", "unified7d_fable=80", "unified7d=default"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Switch threshold: 95%\n  unified7d_fable: 80%\n");
    let ran = world.run(&["accounts", "priority", "alt", "--last"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Set priority of \"alt\" to 2 (lower is preferred).\n"
    );
    assert_eq!(
        ran.err,
        ["tug: the server is not running, so the name was not checked against the pool."]
    );
    let expected = "\
# Mine.
[pool] # the pool
switch_threshold = { default = 0.95, unified7d_fable = 0.8 } # by bucket

# Work.
[accounts.work]
priority = 1 # first

[accounts.alt]
priority = 2
";
    assert_eq!(fs::read_to_string(&world.config).unwrap(), expected);

    // With the server down, `--org` and all-digit IDs are refused with exit 3
    // without touching the file because pool metadata is unavailable offline.
    let refused: [(&[&str], &str); 3] = [
        (
            &[
                "accounts",
                "priority",
                "ada@example.com",
                "5",
                "--org",
                "Acme",
            ],
            "tug: the server is not running, and only the server knows each account's \
             organization, so --org cannot narrow the account.",
        ),
        (
            &["accounts", "priority", "1", "5"],
            "tug: the server is not running, and only the server knows each account's ID, so \
             \"1\" cannot name an account.",
        ),
        (
            &["accounts", "priority", "1795858200001", "--first"],
            "tug: the server is not running, and only the server knows each account's ID, so \
             \"1795858200001\" cannot name an account.",
        ),
    ];
    for (args, line) in refused {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::NOT_RUNNING, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(ran.err, [line, "Start it with: tug serve"], "{args:?}");
    }
    assert_eq!(fs::read_to_string(&world.config).unwrap(), expected);

    // A whole number takes the table out and says which entries went, and
    // the `--json` has the reply's shape, built from the file.
    let ran = world.run(&["threshold", "90", "--json"]).await;
    let printed: SettingsChanged = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed.dropped, [ThresholdKey::Unified7dFable]);
    assert_eq!(printed.settings.pool.switch_threshold, whole(0.9));
    assert!(printed.settings.file.restart_needed.is_empty());
    assert!(printed.accounts.is_empty());
    assert!(
        fs::read_to_string(&world.config)
            .unwrap()
            .contains("switch_threshold = 0.9 # by bucket")
    );

    // A file that fails its check is refused in the check's words, after the
    // file and its path, and nothing is written. The command reads the file
    // itself, so the words are the full form, which names an account's key as
    // the file writes it.
    let config = world.config.display().to_string();
    let cases = [
        (
            "[pool]\nhold_seconds = -5\n",
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not -5",
        ),
        (
            "[accounts.\"ada@example.com\"]\nprio = 1\n",
            "unknown key `accounts.\"ada@example.com\".prio`; the nearest known key is \
             `accounts.\"ada@example.com\".priority`",
        ),
        (
            "[pool\n",
            "the file is not valid TOML at line 1, column 6: unclosed table, expected `]`",
        ),
    ];
    for (text, fault) in cases {
        fs::write(&world.config, text).unwrap();
        let line = format!("tug: the config file {config} does not pass its check: {fault}");
        for args in [
            &["threshold", "90"][..],
            &["threshold"],
            &["env"],
            &["accounts", "priority", "work", "3"],
        ] {
            let ran = world.run(args).await;
            assert_eq!(ran.exit, Exit::FAILURE, "{args:?}");
            assert_eq!(ran.err.last(), Some(&line), "{args:?}");
        }
        assert_eq!(fs::read_to_string(&world.config).unwrap(), text);
    }
    // A file that cannot be read names itself in the system's words.
    fs::remove_file(&world.config).unwrap();
    fs::create_dir(&world.config).unwrap();
    let ran = world.run(&["threshold"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(
        ran.err,
        [format!(
            "tug: cannot read the config file {config}: Is a directory (os error 21)"
        )]
    );
    fs::remove_dir(&world.config).unwrap();

    // Every other command needs the server.
    for args in [
        &["status"][..],
        &["accounts"],
        &["switch", "work"],
        &["sessions"],
        &["reload"],
    ] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::NOT_RUNNING, "{args:?}");
    }
}

#[tokio::test]
async fn an_edit_the_server_refuses_for_a_file_that_fails_its_check_names_the_file_and_the_fault() {
    // The command's own sentence, with the fault in the full words of the
    // server's settings, and never the problem's title.
    let (safe, full) = crate::actions::faults();
    let world = World::new();
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .problem(EDIT, ErrorCode::ConfigInvalid, Some(safe))
            .json(SETTINGS, &crate::actions::faulty(full)),
    );
    let line = format!(
        "tug: the config file /Users/ada/.config/tug/config.toml does not pass its check: {full}"
    );
    for args in [
        &["threshold", "90"][..],
        &["accounts", "priority", "work", "3"],
    ] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::FAILURE, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(ran.err, [line.as_str()], "{args:?}");
    }
    assert_eq!(
        fake.sent().routes,
        [EDIT, SETTINGS, "GET /v1/accounts", EDIT, SETTINGS]
    );
}

#[tokio::test]
async fn a_lock_the_server_reports_is_asked_again_for_5_seconds_and_then_named() {
    // In real time: a server that answers 423 every time.
    let world = World::new();
    let lock = "/Users/ada/.config/tug/config.toml.lock";
    let fake = world.serve(Replies::new().problem(EDIT, ErrorCode::ConfigLocked, Some(lock)));
    let started = Instant::now();
    let ran = world.run(&["threshold", "90"]).await;
    let took = started.elapsed();
    assert_eq!(ran.exit, Exit::CONFLICT, "{ran:?}");
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug: another program has held the config file's lock for 5 seconds, so nothing was \
             changed."
                .to_owned(),
            format!("The lock file is {lock}."),
        ]
    );
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(9), "{took:?}");
    // Asked again every 250 ms: about twenty times, and never once a busy
    // loop.
    let asked = fake.sent().routes.len();
    assert!((15..=22).contains(&asked), "{asked}");
}

#[tokio::test]
async fn a_rename_asks_again_for_5_seconds_of_a_held_lock_as_the_settings_commands_do() {
    // The rename edits the config file too, and gave up at the first 423 where
    // `threshold` and `priority` ask again. In real time: a server that answers
    // 423 every time, then one that lets the lock go after a second.
    let world = World::new();
    let lock = "/Users/ada/.config/tug/config.toml.lock";
    let rename = format!("POST /v1/accounts/{WORK}/rename");
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .problem(&rename, ErrorCode::ConfigLocked, Some(lock)),
    );
    let started = Instant::now();
    let ran = world.run(&["accounts", "rename", "work", "main"]).await;
    let took = started.elapsed();
    assert_eq!(ran.exit, Exit::CONFLICT, "{ran:?}");
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug: another program has held the config file's lock for 5 seconds, so nothing was \
             changed."
                .to_owned(),
            format!("The lock file is {lock}."),
        ]
    );
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(9), "{took:?}");
    let asked = fake.sent().bodies::<Value>(&rename).len();
    assert!((15..=22).contains(&asked), "{asked}");

    let world = World::new();
    let held = crate::fake::Answer::problem(ErrorCode::ConfigLocked, Some(lock));
    let renamed = Account {
        name: tug_protocol::Text::new("main"),
        ..work()
    };
    let mut answers = vec![held; 4];
    answers.push(crate::fake::Answer::json(200, &renamed));
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .in_turn(&rename, answers),
    );
    let ran = world.run(&["accounts", "rename", "work", "main"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Renamed \"work\" to \"main\".\n");
    assert_eq!(fake.sent().bodies::<Value>(&rename).len(), 5);
}

#[tokio::test]
async fn an_edit_with_the_server_down_gives_up_after_5_seconds_of_a_held_lock_and_names_it() {
    // In real time, with the lock held by the test: the owner's fifth decision
    // of part A.
    let world = World::new();
    fs::write(&world.config, COMMENTED).unwrap();
    let lock_path = world.home.join("config.toml.lock");
    let lock = File::create(&lock_path).unwrap();
    lock.lock().unwrap();
    let started = Instant::now();
    let ran = world.run(&["threshold", "90"]).await;
    let took = started.elapsed();
    assert_eq!(ran.exit, Exit::CONFLICT, "{ran:?}");
    assert_eq!(
        ran.err,
        [
            "tug: another program has held the config file's lock for 5 seconds, so nothing was \
             changed."
                .to_owned(),
            format!("The lock file is {}.", lock_path.display()),
        ]
    );
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert_eq!(fs::read_to_string(&world.config).unwrap(), COMMENTED);
    drop(lock);
}

#[tokio::test]
async fn a_relative_state_folder_and_config_path_are_read_from_the_working_folder() {
    // Relative `TUG_STATE_DIR` and `TUG_CONFIG` paths resolve against the
    // command's working directory via `tug_config::absolute`, matching `tug serve`.
    let mut world = World::new();
    fs::write(&world.config, COMMENTED).unwrap();
    world.set("TUG_STATE_DIR", "../state");
    world.set("TUG_CONFIG", "../home/config.toml");
    // With the server down, the file is the one in the home folder.
    let ran = world.run(&["threshold"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(
        ran.out
            .starts_with("Switch threshold: 95%\n  unified7d: 90%\n"),
        "{ran:?}"
    );
    // With it up, its socket is the one in the state folder.
    let fake = world.serve(Replies::new().json(SETTINGS, &settings()));
    let ran = world.run(&["threshold"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(fake.sent().routes, [SETTINGS]);
}
