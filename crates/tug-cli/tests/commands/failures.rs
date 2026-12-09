//! What a command prints when the server is down, silent or not the API, and
//! that hostile text in a reply reaches no line and no JSON.

use serde_json::{Value, json};
use tug_cli::Exit;

use crate::fake::Replies;
use crate::replies::{WORK, account_list, server, sessions};
use crate::support::World;

/// Every command that needs the server, by its arguments.
const NEED_THE_SERVER: [&[&str]; 11] = [
    &["status"],
    &["status", "--json"],
    &["accounts"],
    &["accounts", "rename", "work", "main"],
    &["accounts", "remove", "work"],
    &["accounts", "enable", "work"],
    &["accounts", "disable", "work"],
    &["switch"],
    &["switch", "work"],
    &["sessions"],
    &["reload"],
];

#[tokio::test]
async fn a_server_that_is_down_is_two_lines_and_exit_3() {
    // Exit code 3 indicates that `tug serve` is not running.
    let world = World::new();
    for args in NEED_THE_SERVER {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::NOT_RUNNING, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(
            ran.err,
            [
                "tug: the server is not running.",
                "Start it with: tug serve"
            ],
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn a_socket_path_too_long_for_the_system_says_so_and_names_the_state_folder() {
    // A path the system cannot connect to is the fault the server finds
    // when it cannot listen on it, and the command says what `tug serve`
    // says: the path, its length, the system's limit, and the variable that
    // moves the folder.
    let mut world = World::new();
    let state = world.state.join("s".repeat(120));
    world.set("TUG_STATE_DIR", state.to_str().unwrap());
    let socket = state.join("tug.sock");
    let said = format!(
        "tug: the socket's path {socket:?} is {} bytes, too long for a Unix socket on this \
         system, which takes at most {}; set TUG_STATE_DIR to a shorter path",
        socket.as_os_str().len(),
        tug_protocol::SOCKET_PATH_MAX
    );
    for args in NEED_THE_SERVER.iter().chain([&&["claude"][..]]) {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::FAILURE, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(ran.err, [said.as_str()], "{args:?}");
    }
}

#[tokio::test]
async fn a_server_that_does_not_answer_is_said_to_be_stalled() {
    // An accepted connection that never answers is reported as a stalled
    // server rather than a stopped one. Closing immediately avoids waiting the
    // full 5-second timeout in the test.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .silent("GET /v1/server")
            .silent("GET /v1/accounts"),
    );
    for args in [&["status"][..], &["switch", "work"]] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::FAILURE, "{args:?}");
        assert_eq!(
            ran.err,
            [
                "tug: the server took the request and did not answer within 5 seconds.",
                "It may be overloaded or stalled. The terminal that runs tug serve shows its log.",
            ],
            "{args:?}"
        );
        assert!(!ran.err.concat().contains("not running"));
    }
}

#[tokio::test]
async fn a_reply_that_is_not_the_apis_is_said_to_be_another_version() {
    // Rejects both non-API responses and non-problem error payloads as version
    // mismatches.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .raw("GET /v1/accounts", 200, "<html>not tug</html>")
            .raw(
                "GET /v1/sessions",
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}"#,
            ),
    );
    for args in [&["switch"][..], &["switch", "work"], &["sessions"]] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::FAILURE, "{args:?}");
        assert_eq!(ran.out, "", "{args:?}");
        assert_eq!(
            ran.err,
            [
                "tug: the server's reply is not one this tug understands. tug and the server may \
                 be different versions."
            ],
            "{args:?}"
        );
    }
}

/// The rule of a name, in the domain's words.
const NAME_RULE: &str = "an account name must be 1 to 128 characters, not digits alone, with \
                         single spaces and no control, format or private-use character";

#[tokio::test]
async fn a_name_no_account_may_have_is_wrong_usage_with_the_server_up_and_down() {
    // A name was refused with exit 1 through the server and exit 2 by `tug
    // accounts priority` with the server down. Each command that gives a name
    // checks it as the server does before anything is sent or read, and refuses
    // it as wrong usage.
    for up in [true, false] {
        let world = World::new();
        let fake =
            up.then(|| world.serve(Replies::new().json("GET /v1/accounts", &account_list())));
        let cases: [(&[&str], &str); 5] = [
            (&["accounts", "rename", "work", "1795"], "1795"),
            (&["accounts", "rename", "work", "a\u{1b}[2Jb"], "a b"),
            (
                &["accounts", "rename", "work", "rtl\u{202e}evil"],
                "rtl evil",
            ),
            // A terminal shows a run of spaces as one.
            (&["login", "--name", "two  spaces"], "two spaces"),
            (&["import", "claude-code", "--json", "--name", " "], ""),
        ];
        for (args, shown) in cases {
            let ran = world.run(args).await;
            assert_eq!(ran.exit, Exit::USAGE, "{up} {args:?} {ran:?}");
            assert_eq!(ran.out, "", "{args:?}");
            assert_eq!(
                ran.err,
                [format!(
                    "tug: \"{shown}\" is not a name an account may have: {NAME_RULE}"
                )],
                "{up} {args:?}"
            );
        }
        if let Some(fake) = fake {
            assert_eq!(fake.sent().routes, [""; 0], "nothing is sent");
        }
    }
    // With the server down the priority's name is checked the same way.
    let ran = World::new()
        .run(&["accounts", "priority", "a\u{7}b", "3"])
        .await;
    assert_eq!(ran.exit, Exit::USAGE, "{ran:?}");
    assert_eq!(
        ran.err.last().unwrap(),
        &format!("tug: \"a b\" is not a name an account may have: {NAME_RULE}")
    );
}

#[tokio::test]
async fn a_name_the_server_refuses_is_wrong_usage_in_the_domains_words() {
    // A server whose check is stricter than this tug's refuses the name
    // with `invalid_name`, and the command says so as wrong usage.
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .problem(
                &format!("POST /v1/accounts/{WORK}/rename"),
                tug_protocol::ErrorCode::InvalidName,
                None,
            ),
    );
    let ran = world.run(&["accounts", "rename", "work", "main"]).await;
    assert_eq!(ran.exit, Exit::USAGE, "{ran:?}");
    assert_eq!(
        ran.err,
        [format!(
            "tug: the name is not one an account may have: {NAME_RULE}"
        )]
    );
}

/// An escape sequence that clears the screen, a C1 control that starts
/// another, and a character that reverses the rest of a line.
const HOSTILE: &str = "\u{1b}[2J\u{9b}31m\u{202e}";

#[tokio::test]
async fn hostile_text_in_a_reply_reaches_no_line_and_no_json() {
    // The same marks a provider or a transcript could put in an account's
    // name, an organization, a session's title and an error's detail.
    let with = |text: &str| format!("{text}{HOSTILE}gone");
    let mut accounts = serde_json::to_value(account_list()).unwrap();
    accounts["accounts"][0]["name"] = json!(with("work"));
    accounts["accounts"][0]["identity"]["org_name"] = json!(with("Acme"));
    accounts["accounts"][1]["cannot_serve"] = json!("error");
    accounts["accounts"][1]["state"] = json!({
        "kind": "error",
        "code": "refresh_rejected",
        "detail": with("refused"),
        "remedy": with("tug login"),
    });
    let mut sessions = serde_json::to_value(sessions()).unwrap();
    sessions["sessions"][0]["title"] = json!(with("fix the login page"));
    sessions["sessions"][0]["models"][0]["account"]["name"] = json!(with("work"));
    let mut server = serde_json::to_value(server()).unwrap();
    server["current"][0]["account"]["name"] = json!(with("work"));
    server["config_fault"] = json!(with("`pool.hold_seconds` is wrong"));
    let raw = |value: &Value| serde_json::to_string(value).unwrap();
    assert!(
        raw(&accounts).contains("\\u001b[2J"),
        "the reply carries the marks"
    );

    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .raw("GET /v1/server", 200, &raw(&server))
            .raw("GET /v1/accounts", 200, &raw(&accounts))
            .raw("GET /v1/sessions", 200, &raw(&sessions))
            .raw(
                &format!("GET /v1/sessions?account={WORK}"),
                200,
                &raw(&sessions),
            ),
    );
    let commands: [&[&str]; 8] = [
        &["status"],
        &["status", "--json"],
        &["accounts"],
        &["accounts", "-v", "--json"],
        &["sessions"],
        &["sessions", "--json"],
        &["sessions", "--account", "ada@example.com"],
        &["switch"],
    ];
    for args in commands {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{args:?} {ran:?}");
        let printed = format!("{}{}", ran.out, ran.err.concat());
        for mark in ['\u{1b}', '\u{9b}', '\u{202e}'] {
            assert!(
                !printed.contains(mark),
                "{args:?} printed {mark:?}: {printed}"
            );
        }
        for escaped in ["\\u001b", "\\u009b", "\\u202e", "\\u202E"] {
            assert!(!printed.contains(escaped), "{args:?} printed {escaped}");
        }
        // What was around the marks is still there, a space between.
        assert!(printed.contains("31m gone"), "{args:?}: {printed}");
    }
}
