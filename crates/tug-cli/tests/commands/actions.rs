//! `tug switch`, the actions of `tug accounts` on one account, `tug reload`
//! and `tug version`.

use clap::Parser;
use serde_json::{Value, json};
use tug_cli::{Cli, Exit};
use tug_protocol::{
    Account, AccountList, AdvisorEligibility, ErrorCode, PoolSettings, RenameAccount, Settings,
    SettingsFile, Switched, ThresholdKey, Thresholds,
};

use crate::fake::Replies;
use crate::replies::{ALT, SPARE, WORK, account_list, code, reference, text, work};
use crate::snapshot::snapshot;
use crate::support::World;

/// A fault of the config file in a table of an account named by its email
/// address: as a problem's detail gives it, the safe form, and as the
/// server's settings give it, the full form, which names the key as the
/// file writes it (`tug_config::Error::safe` and `full`).
pub fn faults() -> (&'static str, &'static str) {
    (
        "unknown key `accounts.<an account>.prio`; the nearest known key is \
         `accounts.<an account>.priority` (line 2, column 1)",
        "unknown key `accounts.\"ada@example.com\".prio`; the nearest known key is \
         `accounts.\"ada@example.com\".priority`",
    )
}

/// The settings of a server whose config file fails its check with
/// `fault`.
pub fn faulty(fault: &str) -> Settings {
    let mut settings = settings();
    settings.file.fault = Some(text(fault));
    settings
}

/// The settings of a running server, as `GET /v1/settings` and a reload
/// answer them.
pub fn settings() -> Settings {
    Settings {
        file: SettingsFile {
            path: text("/Users/ada/.config/tug/config.toml"),
            exists: true,
            fault: None,
            restart_needed: Vec::new(),
        },
        pool: PoolSettings {
            switch_threshold: Thresholds::from_iter([
                (ThresholdKey::Default, 0.98),
                (ThresholdKey::Unified7d, 0.9),
            ]),
            hold_seconds: 0,
            prefer_soonest_weekly_reset: false,
            switch_on_session_reset: true,
            advisor_eligibility: AdvisorEligibility::Strict,
            quota_probe_seconds: 0,
            probe_disabled_accounts: false,
            max_held: 256,
            compact_before_switch: None,
            distribute_sessions: tug_protocol::DistributionMode::Off,
            persist_session_affinity: false,
            adaptive_distribution: None,
            expiry_routing: None,
            warmup_seconds: 0,
            warmup_schedule: None,
            auto_redeem_resets: false,
            codex_redeem_policy: None,
            session_advice: None,
        },
        proxy: None,
        sx: None,
        control: None,
        display: None,
        sources: std::collections::BTreeMap::new(),
        last_event: text("7f3a09c2:4812"),
    }
}

fn spare() -> Account {
    account_list().accounts[1].clone()
}

fn switched(account: Account, eligible: bool, reason: Option<&str>) -> Switched {
    Switched {
        account,
        eligible,
        reason: reason.map(code),
        outranked_by: None,
    }
}

#[tokio::test]
async fn switch_names_the_account_and_warns_when_traffic_will_not_follow() {
    // Switching by account name sends `POST /v1/accounts/{id}/switch`.
    let world = World::new();
    let to_work = format!("POST /v1/accounts/{WORK}/switch");
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(&to_work, &switched(work(), true, None)),
    );
    let ran = world.run(&["switch", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Switched to \"work\".\n");
    assert_eq!(ran.err, [""; 0]);
    assert_eq!(fake.sent().routes, ["GET /v1/accounts".to_owned(), to_work]);

    // The switch is still recorded, with a warning explaining why traffic will
    // not move immediately.
    let reasons = [
        (Some("disabled"), None, "disabled"),
        (
            Some("error"),
            None,
            "in an error state and needs a new sign-in",
        ),
        (Some("resting"), None, "rate-limited"),
        (
            Some("entitlement"),
            None,
            "refused by its organization for now",
        ),
        (Some("quota"), None, "at or above the switch threshold"),
        (Some("billing"), None, "in a billing cooldown"),
        (Some("credits_required"), None, "held for usage credits"),
        (
            Some("upstream_rejected"),
            None,
            "reported as rejected by the provider",
        ),
        (
            Some("outranked_by_priority"),
            Some(ALT),
            "outranked by higher-priority account \"alt\"",
        ),
        (
            Some("outranked_by_reset"),
            Some(ALT),
            "outranked by \"alt\", whose weekly quota resets sooner",
        ),
        (Some("route"), None, "excluded by a standing route"),
        (
            Some("advisor_route"),
            None,
            "excluded by an advisor standing route",
        ),
        (Some("reserved"), None, "reserved for another holder"),
        (Some("cordoned"), None, "cordoned"),
        (
            Some("budget_exceeded"),
            None,
            "held back for a reason this tug does not know",
        ),
        (None, None, "not able to take traffic now"),
    ];
    for (reason, outranked_by, words) in reasons {
        let world = World::new();
        let reply = Switched {
            outranked_by: outranked_by.map(|id| reference(id, "alt")),
            ..switched(spare(), false, reason)
        };
        let _fake = world.serve(
            Replies::new()
                .json("GET /v1/accounts", &account_list())
                .json(&format!("POST /v1/accounts/{SPARE}/switch"), &reply),
        );
        let ran = world.run(&["switch", "spare"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{reason:?}");
        assert_eq!(ran.out, "Switched to \"spare\".\n", "{reason:?}");
        assert_eq!(
            ran.err,
            [format!(
                "tug: warning: \"spare\" is {words}, so requests will not go to it until that \
                 changes."
            )],
            "{reason:?}"
        );
        if reason == Some("disabled") {
            let ran = world.run(&["switch", "spare", "--json"]).await;
            snapshot("switch.json", &ran.out);
            assert_eq!(ran.err, [""; 0]);
        }
    }
}

#[tokio::test]
async fn switch_with_no_account_lists_them_and_marks_the_current_one() {
    // Marks the current account, flags disabled ones, and leaves healthy ones unmarked.
    let world = World::new();
    let fake = world.serve(Replies::new().json("GET /v1/accounts", &account_list()));
    let ran = world.run(&["switch"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("switch.txt", &ran.out);
    let ran = world.run(&["switch", "--json"]).await;
    let printed: AccountList = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed, account_list());
    assert_eq!(fake.sent().routes, ["GET /v1/accounts"; 2]);
}

#[tokio::test]
async fn an_unknown_account_is_exit_1_with_the_known_names() {
    // Unknown account names exit 1 without sending a switch request.
    let world = World::new();
    let fake = world.serve(Replies::new().json("GET /v1/accounts", &account_list()));
    let ran = world.run(&["switch", "nobody@example.com"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug: no account is named \"nobody@example.com\".",
            "Known accounts:",
            "  work",
            "  spare",
        ]
    );
    assert_eq!(fake.sent().routes, ["GET /v1/accounts"]);
}

#[tokio::test]
async fn switch_inside_a_session_says_it_moved_every_session() {
    // An empty session ID is treated as outside any session.
    for (id, said) in [("3f2a1b9c-0000-4000-8000-000000000001", true), ("", false)] {
        let mut world = World::new();
        world.set("CLAUDE_CODE_SESSION_ID", id);
        let _fake = world.serve(
            Replies::new()
                .json("GET /v1/accounts", &account_list())
                .json(
                    &format!("POST /v1/accounts/{WORK}/switch"),
                    &switched(work(), true, None),
                ),
        );
        let ran = world.run(&["switch", "1795858200001"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        let expected = if said {
            "Switched to \"work\".\nThis moved every session. To move this session alone, run: \
             tug pin . <account>\n"
        } else {
            "Switched to \"work\".\n"
        };
        assert_eq!(ran.out, expected, "{id:?}");
    }
}

#[tokio::test]
async fn rename_remove_enable_and_disable_print_their_lines_and_a_taken_name_is_exit_4() {
    let world = World::new();
    let renamed = Account {
        name: text("main"),
        ..work()
    };
    let enabled = Account {
        disabled: false,
        ..spare()
    };
    let disabled = Account {
        disabled: true,
        ..work()
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(&format!("POST /v1/accounts/{WORK}/rename"), &renamed)
            .json(
                &format!("DELETE /v1/accounts/{SPARE}"),
                &json!({"account": {"id": SPARE, "name": "spare"}, "table_left": false}),
            )
            .json(&format!("POST /v1/accounts/{SPARE}/enable"), &enabled)
            .json(&format!("POST /v1/accounts/{WORK}/disable"), &disabled),
    );
    // And.
    let cases: [(&[&str], &str); 4] = [
        (
            &["accounts", "rename", "work", "main"],
            "Renamed \"work\" to \"main\".\n",
        ),
        (
            &["accounts", "remove", "spare"],
            "Removed account \"spare\".\n",
        ),
        (
            &["accounts", "enable", "spare"],
            "Enabled account \"spare\".\n",
        ),
        (
            &["accounts", "disable", "ada@example.com"],
            "Disabled account \"work\".\n",
        ),
    ];
    for (args, out) in cases {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{args:?} {ran:?}");
        assert_eq!(ran.out, out, "{args:?}");
    }
    let names: Vec<RenameAccount> = fake
        .sent()
        .bodies(&format!("POST /v1/accounts/{WORK}/rename"));
    assert_eq!(
        names,
        [RenameAccount {
            name: "main".to_owned()
        }]
    );
    // `--json` prints the server's reply as it came.
    let ran = world.run(&["accounts", "remove", "spare", "--json"]).await;
    let printed: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        printed,
        json!({"account": {"id": SPARE, "name": "spare"}, "table_left": false})
    );
    let ran = world.run(&["accounts", "enable", "spare", "--json"]).await;
    let printed: Account = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed, enabled);

    // A name another account has is a conflict, exit 4, in the server's
    // own words.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .problem(
                &format!("POST /v1/accounts/{WORK}/rename"),
                ErrorCode::NameTaken,
                Some("account 1795858200002"),
            ),
    );
    let ran = world.run(&["accounts", "rename", "work", "spare"]).await;
    assert_eq!(ran.exit, Exit::CONFLICT);
    assert_eq!(
        ran.err,
        ["tug: an account has this name (account 1795858200002)"]
    );
    // A missing word is clap's usage error, exit 2.
    let missing = Cli::try_parse_from(["tug", "accounts", "rename", "work"]).unwrap_err();
    assert_eq!(missing.exit_code(), 2);
}

#[tokio::test]
async fn reload_says_what_waits_for_a_restart_and_a_refused_file_is_exit_1() {
    let reload = "POST /v1/server/reload";
    let waiting = Settings {
        file: SettingsFile {
            restart_needed: vec![text("pool.hold_seconds"), text("proxy.port")],
            ..settings().file
        },
        ..settings()
    };
    let cases = [
        (settings(), "Reloaded the config file.\n"),
        (
            waiting.clone(),
            "Reloaded the config file.\nThese settings wait for a restart: pool.hold_seconds, \
             proxy.port.\n",
        ),
    ];
    for (reply, out) in cases {
        let world = World::new();
        let fake = world.serve(Replies::new().json(reload, &reply));
        let ran = world.run(&["reload"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(ran.out, out);
        assert_eq!(fake.sent().routes, [reload]);
        let ran = world.run(&["reload", "--json"]).await;
        let printed: Settings = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(printed, reply);
    }

    // A file that fails its check is refused with the check's words, and the
    // settings in force stay as they were. The command says it in its own
    // sentence, with the file's path and the fault in the full words of `GET
    // /v1/settings`, which name the key as the file writes it; the problem's
    // detail is the safe form, and its title is for programs.
    let (safe, full) = faults();
    let world = World::new();
    let fake = world.serve(
        Replies::new()
            .problem(reload, ErrorCode::ConfigInvalid, Some(safe))
            .json("GET /v1/settings", &faulty(full)),
    );
    let ran = world.run(&["reload"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [format!(
            "tug: the config file /Users/ada/.config/tug/config.toml does not pass its check: \
             {full}"
        )]
    );
    assert_eq!(fake.sent().routes, [reload, "GET /v1/settings"]);
    // A server that names no fault in its settings leaves the detail.
    let world = World::new();
    let _fake = world.serve(Replies::new().problem(reload, ErrorCode::ConfigInvalid, Some(safe)));
    let ran = world.run(&["reload"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(
        ran.err,
        [format!(
            "tug: the config file does not pass its check: {safe}"
        )]
    );

    // With the server down there is nothing to reload.
    let ran = World::new().run(&["reload"]).await;
    assert_eq!(ran.exit, Exit::NOT_RUNNING);
    assert_eq!(
        ran.err,
        [
            "tug: the server is not running.",
            "Start it with: tug serve"
        ]
    );
}

#[tokio::test]
async fn version_prints_the_line_that_the_version_flag_prints() {
    let flag = Cli::try_parse_from(["tug", "--version"]).unwrap_err();
    assert_eq!(flag.kind(), clap::error::ErrorKind::DisplayVersion);
    let ran = World::new().run(&["version"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS);
    assert_eq!(ran.out, flag.to_string());
    assert_eq!(ran.out, format!("tug {}\n", env!("CARGO_PKG_VERSION")));
}

#[tokio::test]
async fn a_rename_onto_a_table_left_in_the_config_file_is_a_conflict() {
    // A removal whose file step failed leaves its table, which blocks a rename
    // onto its name. The server says so with a code of its own, a conflict,
    // exit 4.
    let table_exists: ErrorCode = serde_json::from_str("\"config_table_exists\"").unwrap();
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .problem(
                &format!("POST /v1/accounts/{WORK}/rename"),
                table_exists,
                None,
            ),
    );
    let ran = world.run(&["accounts", "rename", "work", "old"]).await;
    assert_eq!(ran.exit, Exit::CONFLICT, "{ran:?}");
    // The command's own sentence, naming the name.
    assert_eq!(
        ran.err,
        [
            "tug: the config file still has a table for \"old\", left by an account removed \
             before, so nothing was renamed. Take the table out of the file, or choose another \
             name."
        ]
    );
}

#[tokio::test]
async fn a_removal_that_left_its_table_in_the_config_file_says_so() {
    // With the config file's lock held, or the file failing its check, the
    // account goes and its table stays, and the next account that takes the
    // name takes its settings.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(
                &format!("DELETE /v1/accounts/{SPARE}"),
                &json!({"account": {"id": SPARE, "name": "spare"}, "table_left": true}),
            ),
    );
    let ran = world.run(&["accounts", "remove", "spare"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Removed account \"spare\".\n");
    assert_eq!(
        ran.err,
        [
            "tug: warning: the table of \"spare\" stayed in the config file, and the next account \
          to take the name takes its settings."
        ]
    );
}

#[tokio::test]
async fn accounts_ends_sets_clears_warns_when_past_and_refuses_bad_time() {
    let future_ts = tug_protocol::Timestamp::from_unix_millis(1_796_463_000_000).unwrap();
    let updated_work = Account {
        ends_at: Some(future_ts),
        ..work()
    };
    let set_reply = tug_protocol::SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: vec![updated_work],
    };
    let cleared_reply = tug_protocol::SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: vec![work()],
    };
    let mut world = World::new();
    world.set("TZ", "UTC");
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json("PATCH /v1/settings", &set_reply),
    );
    let ran = world
        .run(&["accounts", "ends", "work", "2026-12-05T09:30:00Z"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("accounts-ends.txt", &ran.out);
    let ran_json = world
        .run(&["accounts", "ends", "work", "2026-12-05T09:30:00Z", "--json"])
        .await;
    assert_eq!(ran_json.exit, Exit::SUCCESS, "{ran_json:?}");
    snapshot("accounts-ends.json", &ran_json.out);

    // Clear with --clear.
    let mut clear_world = World::new();
    clear_world.set("TZ", "UTC");
    let _clear_fake = clear_world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json("PATCH /v1/settings", &cleared_reply),
    );
    let cleared = clear_world
        .run(&["accounts", "ends", "work", "--clear"])
        .await;
    assert_eq!(cleared.exit, Exit::SUCCESS, "{cleared:?}");
    assert_eq!(cleared.out, "Cleared the end time of \"work\".\n");

    // Past time prints the advisory notice.
    let past_ts = tug_protocol::Timestamp::from_unix_millis(1_795_771_800_000).unwrap();
    let past_reply = tug_protocol::SettingsChanged {
        settings: settings(),
        dropped: Vec::new(),
        accounts: vec![Account {
            ends_at: Some(past_ts),
            ..work()
        }],
    };
    let mut past_world = World::new();
    past_world.set("TZ", "UTC");
    let _past_fake = past_world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json("PATCH /v1/settings", &past_reply),
    );
    let past = past_world
        .run(&["accounts", "ends", "work", "2026-11-27T09:30:00Z"])
        .await;
    assert_eq!(past.exit, Exit::SUCCESS, "{past:?}");
    assert!(past.out.contains("already passed"), "{past:?}");

    // Bad time is refused with exit 2 before contacting the server.
    let bad = World::new()
        .run(&["accounts", "ends", "work", "not-a-time"])
        .await;
    assert_eq!(bad.exit, Exit::USAGE, "{bad:?}");
    assert!(bad.err[0].contains("is not a time"), "{bad:?}");

    // Offline edit writes config.toml directly.
    let mut offline = World::new();
    offline.set("TZ", "UTC");
    let ran_off = offline
        .run(&["accounts", "ends", "work", "2026-12-05T09:30:00Z"])
        .await;
    assert_eq!(ran_off.exit, Exit::SUCCESS, "{ran_off:?}");
    assert!(
        ran_off
            .out
            .contains("Account \"work\" ends 2026-12-05 09:30 (in 7 days).")
    );
}
