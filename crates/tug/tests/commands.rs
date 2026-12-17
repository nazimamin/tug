//! The commands of the built program against a whole `tug serve` from the
//! same program, on a temporary folder, with the fake provider in this
//! test's own process. Each command runs as a process with an environment
//! built from nothing and no terminal, as a script would run it, and its
//! output, its messages and its exit are read back.
//!
//! Nothing here reads the owner's config, state or `~/.claude`, and nothing
//! listens anywhere but on `127.0.0.1`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::process::Output;

use nix::sys::signal::Signal;
use serde_json::{Value, json};
use tug_protocol::{
    AccountList, ClientMode, NewIdentity, ServerState, SessionList, SettingsChanged, Text,
};
use tug_testkit::{AccountId, Quota, Usage};

use program::{Bed, DAY, HOUR, MINUTE, ask, launch_in, listed, new_account, now, seconds, session};

const OPUS: &str = "claude-opus-5";
const FABLE: &str = "claude-fable-5";
/// The two sessions of the pool at work, as Claude Code names a session.
const FIRST: &str = "4f0c2a9e-6b1d-4c3a-9e7f-2d5b8a1c0e93";
const SECOND: &str = "9a7e3b10-2c4d-4e6f-8a1b-3c5d7e9f0a2b";

/// A session as F3 reads it: its ID, folder and title, and each model with
/// the name of the account it is on.
type Row<'r> = (
    &'r str,
    Option<&'r str>,
    Option<&'r str>,
    Vec<(&'r str, Option<&'r str>)>,
);

/// What a command printed on standard output.
fn printed(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// What a command said on standard error.
fn said(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// What a command printed, once it exited 0.
fn succeeded(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{}", said(output));
    printed(output)
}

/// Checks `screen` line by line against `expected`. A `*` in an expected
/// line stands for text that depends on the time, such as a duration: the
/// line must start with what is before it and end with what is after it.
fn assert_screen(screen: &str, expected: &[String]) {
    let lines: Vec<&str> = screen.lines().collect();
    let shown = || format!("the screen:\n{screen}\nexpected:\n{}", expected.join("\n"));
    assert_eq!(lines.len(), expected.len(), "{}", shown());
    for (line, wanted) in lines.iter().zip(expected) {
        let fits = match wanted.split_once('*') {
            Some((head, tail)) => {
                line.len() >= head.len() + tail.len()
                    && line.starts_with(head)
                    && line.ends_with(tail)
            }
            None => line == wanted,
        };
        assert!(fits, "`{line}` is not `{wanted}`\n{}", shown());
    }
}

/// `lines` as owned strings, for [`assert_screen`].
fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// A JSON reply as the command printed it, read as `T`.
fn json<T: serde::de::DeserializeOwned>(text: &str) -> T {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

/// The usage of a window, `used` of it, resetting at `resets_at` in
/// milliseconds since the Unix epoch.
fn usage(used: f64, resets_at: i64) -> Option<Usage> {
    Some(Usage {
        utilization: used,
        resets_at: seconds(resets_at),
    })
}

// ------------------------------------------------------ the pool at work

/// The owner's scenarios F3 and F4 through the built program. Accounts `a`
/// and `b` come from a seed, `a` current, its Fable window spent at 99%;
/// `c` comes through the API with who it is, and is disabled. Two stand-in
/// clients run in two folders, each under a launch registered through the
/// API, and send their requests through the launch's base address: the
/// first one Opus request, the second Opus and then Fable, which goes
/// around `a` to `b`. The first session has a title, which Claude Code keeps
/// beside its transcript.
///
/// Every row of `tug status`, `tug accounts` and `tug sessions` is read
/// back: F3 is the one list of sessions with each one's folder, title and
/// the account of each model, and F4 the sessions on each account, in the
/// status screen and through `tug sessions --account`. Each `--json` form
/// is the API's reply as it came: the three replies under their names for
/// `tug status`, and the one reply for the others.
#[tokio::test]
async fn status_accounts_and_sessions_show_a_pool_at_work() {
    let start = now();
    let fable_spent =
        json!({"fable": {"used": 0.99, "resets_at": start + 3 * DAY, "seen_at": start - MINUTE}});
    let bed = Bed::new(
        &["a", "b", "c"],
        &[(1, "a", fable_spent), (2, "b", json!({}))],
        "\n[accounts.b]\npriority = 1\n\n[accounts.c]\npriority = 2\n",
    )
    .await;
    let quota = |five_hour: f64, weekly: f64, fable: f64, later: i64| Quota {
        five_hour: usage(five_hour, start + 2 * HOUR + later),
        weekly: usage(weekly, start + 3 * DAY + later),
        fable_weekly: usage(fable, start + 3 * DAY + later),
    };
    let fake = &bed.fake;
    fake.set_quota(&AccountId::new("a"), quota(0.25, 0.5, 0.99, 0))
        .unwrap();
    fake.set_quota(&AccountId::new("b"), quota(0.1, 0.2, 0.3, 2 * DAY))
        .unwrap();
    let (mut served, at) = bed.start().await;
    let client = at.client();
    let who = NewIdentity {
        account_uuid: Some("0d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6".to_owned()),
        org_uuid: Some("7c6b5a49-3827-4615-a4b3-c2d1e0f9a8b7".to_owned()),
        org_name: Some("Acme".to_owned()),
        email: Some("ada@example.com".to_owned()),
        codex_account_id: None,
        codex_user_id: None,
        codex_plan_type: None,
    };
    let c = client
        .add_account(&new_account("c", Some(who)))
        .await
        .unwrap();
    client.disable_account(c.id).await.unwrap();
    let mut prefixes = Vec::new();
    for place in ["site", "api"] {
        let cwd = bed.folder.path(place);
        std::fs::create_dir(&cwd).unwrap();
        let launch = client
            .register_launch(&launch_in(&cwd, ClientMode::BaseUrl))
            .await
            .unwrap();
        prefixes.push(format!("/tug-launch/{}", launch.token.expose()));
    }
    // Claude Code keeps a session's title beside its transcript, under a
    // folder named for the project.
    let titled = bed.folder.path("claude/projects/-site").join(FIRST);
    std::fs::create_dir_all(&titled).unwrap();
    let title = r#"{"customTitle":"fix the login page"}"#;
    std::fs::write(titled.join("custom-title.json"), title).unwrap();

    assert_eq!(ask(at.proxy, &prefixes[0], FIRST, OPUS).await, 200);
    // The session's request ends a moment after its reply has gone out, and the
    // end is when it was last seen, to the millisecond. The second session's
    // requests wait for that end and for the clock, which the server reads too,
    // to pass it, so that the list's order, newest first, is the order sent:
    // two sessions seen in the same millisecond are ordered by their IDs, which
    // put the first ahead (item 20 of the held list).
    let first_seen = served
        .until("the first session's request to end", || async {
            let list = client.sessions(None).await.ok()?;
            let first = list.sessions.iter().find(|row| row.id.as_str() == FIRST)?;
            (first.in_flight == 0).then_some(first.last_seen.unix_millis())
        })
        .await;
    while now() <= first_seen {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(ask(at.proxy, &prefixes[1], SECOND, OPUS).await, 200);
    assert_eq!(ask(at.proxy, &prefixes[1], SECOND, FABLE).await, 200);
    let served_by: Vec<Option<String>> = fake
        .requests()
        .iter()
        .filter(|request| request.path.starts_with("/v1/messages"))
        .map(|request| request.account.as_ref().map(|id| id.as_str().to_owned()))
        .collect();
    assert_eq!(
        served_by,
        [
            Some("a".to_owned()),
            Some("a".to_owned()),
            Some("b".to_owned())
        ]
    );
    // The screens are read once the first session's title is known and the
    // second session's last request has ended, as the first one's did.
    served
        .until(
            "the first session's title, last request's end, and startup probe",
            || async {
                let list = client.sessions(None).await.ok()?;
                let titled = list.sessions.iter().any(|row| row.title.is_some());
                let ended = list.sessions.iter().all(|row| row.in_flight == 0);
                let probed = client
                    .server()
                    .await
                    .ok()?
                    .probe
                    .and_then(|p| p.last_run_finished_at)
                    .is_some();
                (titled && ended && probed).then_some(())
            },
        )
        .await;

    let status = succeeded(&bed.folder.tug(&["status"]).await);
    let server_line = format!(
        "Server       up *, version {}, pid {}, proxy {}",
        env!("CARGO_PKG_VERSION"),
        served.pid(),
        at.proxy
    );
    let mut expected = lines(&[
        "Tug status",
        "Active       a",
        "Switch at    98%",
        "Next         Opus on a, Fable on b",
        "Probe        every 5m, last *",
        "Sessions     2 active / 2 known",
    ]);
    expected.push(server_line);
    expected.extend(lines(&[
        "Warning      testing = true: test settings are in force",
        "Warning      2 accounts have no account UUID yet (waiting for profile backfill)",
        "",
        "> a (anthropic, prio 0) active",
        "  Session  [█████░░░░░░░░░░░░░] 25% reset *",
        "  Weekly   [█████████░░░░░░░░░] 50% reset *",
        "  Fable    [██████████████████] 99% reset *",
        "  Models   Opus ✓   Fable ✗",
        "  Sessions 9a7e3b10 (no title), 4f0c2a9e fix the login page",
        "",
        "  b (anthropic, prio 1) active",
        "  Session  [██░░░░░░░░░░░░░░░░] 10% reset *",
        "  Weekly   [████░░░░░░░░░░░░░░] 20% reset *",
        "  Fable    [█████░░░░░░░░░░░░░] 30% reset *",
        "  Models   Opus ✓   Fable ✓",
        "  Sessions 9a7e3b10 (no title)",
        "",
        "  c (anthropic, prio 2) disabled  Acme",
        "  Quota    unknown",
        "  Blocked  disabled by the operator",
    ]));
    assert_screen(&status, &expected);

    let accounts = succeeded(&bed.folder.tug(&["accounts"]).await);
    let c_id = format!("       ID:    {}", c.id);
    let mut expected = lines(&[
        "> a (plan unknown)  prio 0  unidentified",
        "       ID:    1",
        "  b (plan unknown)  prio 1  unidentified",
        "       ID:    2",
        "  c (plan unknown)  prio 2  disabled",
        "       Email: ada@example.com",
        "       Org:   Acme",
    ]);
    expected.push(c_id.clone());
    assert_screen(&accounts, &expected);
    let verbose = succeeded(&bed.folder.tug(&["accounts", "-v"]).await);
    let mut expected = lines(&[
        "> a (plan unknown)  prio 0  unidentified",
        "       ID:    1",
        "       Token: expires in 2*",
        "  b (plan unknown)  prio 1  unidentified",
        "       ID:    2",
        "       Token: expires in 2*",
        "  c (plan unknown)  prio 2  disabled",
        "       Email: ada@example.com",
        "       Org:   Acme",
    ]);
    expected.push(c_id);
    expected.extend(lines(&[
        "       Token: expires in 2*",
        "       UUID:  0d1e2f3a-4b5c-4d6e-8f70-81a2b3c4d5e6",
    ]));
    assert_screen(&verbose, &expected);

    let site = bed.folder.path("site").display().to_string();
    let api = bed.folder.path("api").display().to_string();
    let second_block = [
        "9a7e3b10  (no title)".to_owned(),
        format!("  Folder   {api}"),
        "  Seen     active, 2 requests, 1 conversation".to_owned(),
        "  Models   claude-opus-5 on a (in 5, out 1, cache read 0, cache write 0)".to_owned(),
        "           claude-fable-5 on b (in 5, out 1, cache read 0, cache write 0)".to_owned(),
        "  Last     served on b, around the current account (a: at its switch threshold)"
            .to_owned(),
    ];
    let first_block = [
        "4f0c2a9e  fix the login page".to_owned(),
        format!("  Folder   {site}"),
        "  Seen     active, 1 request, 1 conversation".to_owned(),
        "  Models   claude-opus-5 on a (in 5, out 1, cache read 0, cache write 0)".to_owned(),
        "  Last     served on a, the current account".to_owned(),
    ];
    let both: Vec<String> = second_block
        .iter()
        .cloned()
        .chain([String::new()])
        .chain(first_block.iter().cloned())
        .collect();
    assert_screen(&succeeded(&bed.folder.tug(&["sessions"]).await), &both);
    // F4: the sessions on each account.
    let on = |account: &str| {
        let folder = &bed.folder;
        let account = account.to_owned();
        async move { succeeded(&folder.tug(&["sessions", "--account", &account]).await) }
    };
    assert_screen(&on("a").await, &both);
    assert_screen(&on("b").await, &second_block);
    assert_screen(
        &on("c").await,
        &lines(&["No session has sent a request in the last hour."]),
    );

    // Each `--json` form is what the API answers, as it came.
    let status: Value = json(&succeeded(&bed.folder.tug(&["status", "--json"]).await));
    let server: ServerState = serde_json::from_value(status["server"].clone()).unwrap();
    let accounts: AccountList = serde_json::from_value(status["accounts"].clone()).unwrap();
    let sessions: SessionList = serde_json::from_value(status["sessions"].clone()).unwrap();
    assert_eq!(server, client.server().await.unwrap());
    assert_eq!(accounts, client.accounts().await.unwrap());
    assert_eq!(sessions, client.sessions(None).await.unwrap());
    let accounts: AccountList = json(&succeeded(&bed.folder.tug(&["accounts", "--json"]).await));
    assert_eq!(accounts, client.accounts().await.unwrap());
    let sessions: SessionList = json(&succeeded(&bed.folder.tug(&["sessions", "--json"]).await));
    assert_eq!(sessions, client.sessions(None).await.unwrap());
    let on_b: SessionList = json(&succeeded(
        &bed.folder
            .tug(&["sessions", "--account", "b", "--json"])
            .await,
    ));
    assert_eq!(on_b, client.sessions(Some(2)).await.unwrap());
    // F3, from the reply: each session's folder, title and launch, and the
    // account each of its models is on.
    let rows: Vec<Row<'_>> = sessions
        .sessions
        .iter()
        .map(|row| {
            let models = row
                .models
                .iter()
                .map(|model| {
                    let on = model
                        .account
                        .as_ref()
                        .and_then(|account| account.name.as_ref())
                        .map(Text::as_str);
                    (model.model.as_str(), on)
                })
                .collect();
            (
                row.id.as_str(),
                row.folder.as_ref().map(|folder| folder.as_str()),
                row.title.as_ref().map(|title| title.as_str()),
                models,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                SECOND,
                Some(api.as_str()),
                None,
                vec![(OPUS, Some("a")), (FABLE, Some("b"))]
            ),
            (
                FIRST,
                Some(site.as_str()),
                Some("fix the login page"),
                vec![(OPUS, Some("a"))]
            ),
        ]
    );
    assert!(sessions.sessions.iter().all(|row| row.launch.is_some()));
}

// ------------------------------------------------------- the settings

/// `tug accounts priority b --first` against a running server: the server
/// writes the number into the config file, whose comments and other lines are
/// kept byte for byte, and puts it in force, so that the next request goes to
/// `b`. The command prints the number the server wrote, and its `--json` form
/// is the server's reply (cli-atomic-config and tests).
#[tokio::test]
async fn a_priority_set_from_the_command_line_keeps_the_files_comments_and_is_in_force() {
    let tables =
        "\n# The order of the pool, by hand.\n[accounts.b]\n# The spare.\npriority = 5 # after a\n";
    let bed = Bed::new(
        &["a", "b"],
        &[(1, "a", json!({})), (2, "b", json!({}))],
        tables,
    )
    .await;
    let (_served, at) = bed.start().await;
    let before = bed.folder.configured();
    assert_eq!(ask(at.proxy, "", &session(1), OPUS).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("a")));

    let output = bed
        .folder
        .tug(&["accounts", "priority", "b", "--first"])
        .await;

    assert_eq!(
        succeeded(&output),
        "Set priority of \"b\" to -1 (lower is preferred).\n"
    );
    assert_eq!(
        bed.folder.configured(),
        before.replace("priority = 5 # after a", "priority = -1 # after a")
    );
    assert_eq!(ask(at.proxy, "", &session(2), OPUS).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("b")));
    // The list keeps the pool's order, and marks the account the pool
    // moved to.
    assert_eq!(
        succeeded(&bed.folder.tug(&["accounts"]).await),
        "  a (plan unknown)  prio 0  unidentified\n       ID:    1\n> b (plan unknown)  prio -1  unidentified\n       ID:    2\n"
    );

    let output = bed
        .folder
        .tug(&["accounts", "priority", "a", "7", "--json"])
        .await;

    let changed: SettingsChanged = json(&succeeded(&output));
    let numbers: Vec<(u64, i32)> = changed
        .accounts
        .iter()
        .map(|account| (account.id, account.priority))
        .collect();
    assert_eq!(numbers, [(1, 7)]);
    assert_eq!(listed(&at.client()).await[&1].priority, 7);
    assert!(
        bed.folder
            .configured()
            .ends_with("\n[accounts.a]\npriority = 7\n"),
        "{}",
        bed.folder.configured()
    );
}

/// `tug threshold 90` with the server down makes the edit itself, keeping the
/// file's comments, and the next start puts it in force: `a`, whose weekly
/// window reads 92%, served before the edit and is passed over after it, and
/// every screen shows 90% (`cli-atomic-config and `cli-threshold tests).
#[tokio::test]
async fn a_threshold_set_with_the_server_down_is_in_force_at_the_next_start() {
    let pool = "\n# Rotate a little early.\n[pool]\nswitch_threshold = 0.98 # the default\n";
    let bed = Bed::new(
        &["a", "b"],
        &[(1, "a", json!({})), (2, "b", json!({}))],
        pool,
    )
    .await
    .without_startup_probe();
    let weekly = Quota {
        weekly: usage(0.92, now() + 3 * DAY),
        ..Quota::default()
    };
    let later = Quota {
        weekly: usage(0.10, now() + 5 * DAY),
        ..Quota::default()
    };
    bed.fake.set_quota(&AccountId::new("a"), weekly).unwrap();
    bed.fake.set_quota(&AccountId::new("b"), later).unwrap();
    let (served, at) = bed.start().await;
    assert_eq!(ask(at.proxy, "", &session(1), OPUS).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("a")));
    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");
    let before = bed.folder.configured();

    let output = bed.folder.tug(&["threshold", "90"]).await;

    assert_eq!(succeeded(&output), "Switch threshold set to 90%.\n");
    assert_eq!(
        bed.folder.configured(),
        before.replace("= 0.98 # the default", "= 0.9 # the default")
    );
    let (_served, at) = bed.start().await;
    let table = succeeded(&bed.folder.tug(&["threshold"]).await);
    assert!(table.starts_with("Switch threshold: 90%\n"), "{table}");
    let status = succeeded(&bed.folder.tug(&["status"]).await);
    assert!(status.contains("\nSwitch at    90%\n"), "{status}");
    assert_eq!(ask(at.proxy, "", &session(2), OPUS).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("b")));
}

/// `tug accounts rename` moves the account's table in the config file to its
/// new name, with its comments and its priority, and `tug accounts remove`
/// takes the table out with the account and its credential (`cli-rename,
/// `cli-atomic-config and tests). A rename to a name another account has is
/// refused, exit 4, and changes nothing.
#[tokio::test]
async fn rename_and_remove_follow_into_the_config_file() {
    let table = "\n[accounts.b]\n# The spare.\npriority = 3 # by hand\n";
    let bed = Bed::new(
        &["a", "b"],
        &[(1, "a", json!({})), (2, "b", json!({}))],
        table,
    )
    .await;
    let (_served, at) = bed.start().await;
    let before = bed.folder.configured();

    let renamed = bed.folder.tug(&["accounts", "rename", "b", "spare"]).await;

    assert_eq!(succeeded(&renamed), "Renamed \"b\" to \"spare\".\n");
    assert_eq!(
        bed.folder.configured(),
        before.replace("[accounts.b]", "[accounts.spare]")
    );
    let accounts = listed(&at.client()).await;
    assert_eq!(accounts[&2].name.as_str(), "spare");
    assert_eq!(accounts[&2].priority, 3);

    let taken = bed.folder.tug(&["accounts", "rename", "spare", "a"]).await;

    assert_eq!(taken.status.code(), Some(4), "{}", said(&taken));
    assert!(said(&taken).starts_with("tug: "), "{}", said(&taken));
    assert_eq!(printed(&taken), "");
    assert_eq!(listed(&at.client()).await[&2].name.as_str(), "spare");

    let token = tug_testkit::Account::new("b").access_token;
    assert!(bed.credentials().contains(&token));
    let removed = bed
        .folder
        .tug(&["accounts", "remove", "spare", "--json"])
        .await;

    let reply: Value = json(&succeeded(&removed));
    assert_eq!(
        reply,
        json!({"account": {"id": 2, "name": "spare"}, "table_left": false})
    );
    assert_eq!(bed.folder.configured(), before.replace(table, ""));
    let accounts = listed(&at.client()).await;
    assert_eq!(accounts.keys().copied().collect::<Vec<_>>(), [1]);
    assert!(!bed.credentials().contains(&token));
}

/// `tug reload` puts a file edited by hand in force at once and names the
/// setting that waits for a restart; a file that fails its check is exit
/// 1, in the check's own words, and the settings in force stay.
#[tokio::test]
async fn a_reload_from_the_command_line_puts_an_edited_file_in_force() {
    let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
    let (_served, _at) = bed.start().await;
    let before = bed.folder.configured();
    bed.folder.configure(&format!(
        "{before}\n[pool]\nswitch_threshold = 0.9\nhold_seconds = 60\n"
    ));

    let reloaded = bed.folder.tug(&["reload"]).await;

    assert_eq!(
        succeeded(&reloaded),
        "Reloaded the config file.\nThese settings wait for a restart: pool.hold_seconds.\n"
    );
    let table = succeeded(&bed.folder.tug(&["threshold"]).await);
    assert!(table.starts_with("Switch threshold: 90%\n"), "{table}");

    bed.folder
        .configure(&format!("{before}\n[pool]\nswitch_threshold = 2\n"));
    let refused = bed.folder.tug(&["reload"]).await;

    assert_eq!(refused.status.code(), Some(1), "{}", said(&refused));
    assert_eq!(printed(&refused), "");
    assert!(
        said(&refused).contains("pool.switch_threshold"),
        "{}",
        said(&refused)
    );
    let table = succeeded(&bed.folder.tug(&["threshold"]).await);
    assert!(table.starts_with("Switch threshold: 90%\n"), "{table}");
}

// --------------------------------------------------- where traffic goes

/// `tug switch`, `tug accounts disable` and `tug accounts enable` each change
/// where the next request goes. A switch to a disabled account is recorded and
/// warned about, exit 0, and traffic does not follow it (`cli-switch and,
/// `server-switch tests). With both accounts disabled no request is served, and
/// enabling one sends the next request to it.
#[tokio::test]
async fn switch_enable_and_disable_change_where_the_next_request_goes() {
    let bed = Bed::new(
        &["a", "b"],
        &[(1, "a", json!({})), (2, "b", json!({}))],
        "\n[pool]\nhold_seconds = 0\n",
    )
    .await;
    let (_served, at) = bed.start().await;
    let mut sent = 0;
    let mut next_goes_to = async |account: Option<&str>| {
        sent += 1;
        let count_messages = || {
            bed.fake
                .requests()
                .iter()
                .filter(|request| request.path.starts_with("/v1/messages"))
                .count()
        };
        let before = count_messages();
        let status = ask(at.proxy, "", &session(sent), OPUS).await;
        let reached = count_messages() > before;
        match account {
            Some(account) => {
                assert_eq!(status, 200, "request {sent}");
                assert_eq!(
                    bed.last_served(),
                    Some(AccountId::new(account)),
                    "request {sent}"
                );
            }
            None => {
                assert_ne!(status, 200, "request {sent}");
                assert!(!reached, "request {sent} reached the fake");
            }
        }
    };
    next_goes_to(Some("a")).await;

    let switched = bed.folder.tug(&["switch", "b"]).await;
    assert_eq!(succeeded(&switched), "Switched to \"b\".\n");
    assert_eq!(said(&switched), "");
    next_goes_to(Some("b")).await;

    let disabled = bed.folder.tug(&["accounts", "disable", "b"]).await;
    assert_eq!(succeeded(&disabled), "Disabled account \"b\".\n");
    next_goes_to(Some("a")).await;

    let warned = bed.folder.tug(&["switch", "b"]).await;
    assert_eq!(succeeded(&warned), "Switched to \"b\".\n");
    assert_eq!(
        said(&warned),
        "tug: warning: \"b\" is disabled, so requests will not go to it until that changes.\n"
    );
    next_goes_to(Some("a")).await;

    succeeded(&bed.folder.tug(&["accounts", "disable", "a"]).await);
    next_goes_to(None).await;

    let enabled = bed.folder.tug(&["accounts", "enable", "b"]).await;
    assert_eq!(succeeded(&enabled), "Enabled account \"b\".\n");
    next_goes_to(Some("b")).await;
    assert_eq!(
        succeeded(&bed.folder.tug(&["switch"]).await),
        "  a  (disabled)\n> b\n\nSwitch with: tug switch <name>\n"
    );
}

// ------------------------------------------------ the program's surface

/// With no server on the state folder, a command of each kind that needs it
/// says so in two lines and exits 3, with nothing on standard output: a read,
/// an action on an account, a switch, a reload, a sign-in and a launch
/// (cli-switch tests).
#[tokio::test]
async fn a_command_with_the_server_down_is_exit_3() {
    let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
    for args in [
        &["status"][..],
        &["accounts"],
        &["sessions"],
        &["accounts", "disable", "a"],
        &["accounts", "rename", "a", "b"],
        &["switch", "a"],
        &["reload"],
        &["login"],
    ] {
        let output = bed.folder.tug(args).await;
        assert_eq!(output.status.code(), Some(3), "{args:?}: {}", said(&output));
        assert_eq!(
            said(&output),
            "tug: the server is not running.\nStart it with: tug serve\n",
            "{args:?}"
        );
        assert_eq!(printed(&output), "", "{args:?}");
    }
    let launch = bed.folder.tug(&["claude", "--", "-p", "hello"]).await;
    assert_eq!(launch.status.code(), Some(3), "{}", said(&launch));
    assert!(said(&launch).starts_with("tug: the server is not running.\n"));
    assert!(!bed.folder.state().exists());
}

/// `tug --help` lists every subcommand (including `reload`) and exits `0`,
/// invalid CLI usage exits `2`, and `tug version` matches `tug --version`.
#[tokio::test]
async fn the_help_lists_every_command_and_wrong_usage_is_exit_2() {
    let bed = Bed::new(&["a"], &[], "").await;
    let help = succeeded(&bed.folder.tug(&["--help"]).await);
    let named: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        named,
        [
            "setup",
            "serve",
            "tui",
            "dashboard",
            "mcp",
            "claude",
            "codex",
            "status",
            "quota",
            "probe",
            "warmup",
            "resets",
            "advice",
            "distribute",
            "accounts",
            "switch",
            "threshold",
            "sessions",
            "pin",
            "unpin",
            "reserve",
            "unreserve",
            "hold-model",
            "rules",
            "why",
            "usage",
            "events",
            "statusline",
            "hook",
            "env",
            "config",
            "doctor",
            "service",
            "alias",
            "completions",
            "reload",
            "drain",
            "undrain",
            "login",
            "import",
            "api",
            "callback",
            "skill",
            "version",
            "help"
        ]
    );
    for wrong in [
        &["accounts", "rename", "a"][..],
        &["serve", "now"],
        &["fly"],
    ] {
        let output = bed.folder.tug(wrong).await;
        assert_eq!(output.status.code(), Some(2), "{wrong:?}");
    }
    let skill = succeeded(&bed.folder.tug(&["skill"]).await);
    assert!(skill.contains("name: switch"), "{skill}");
    let version = succeeded(&bed.folder.tug(&["version"]).await);
    assert_eq!(version, succeeded(&bed.folder.tug(&["--version"]).await));
    assert_eq!(version, format!("tug {}\n", env!("CARGO_PKG_VERSION")));
}
