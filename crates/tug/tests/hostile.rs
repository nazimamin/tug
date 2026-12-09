//! Text from outside reaches no terminal and no log with a control in it: the
//! built program on a temporary folder, with the fake provider in this test's
//! own process, fed text that tries to take over the screen, and read back from
//! every command that shows it, from their `--json` forms, from the control
//! API's own replies and from the server's log.
//!
//! Each hostile text carries an escape sequence, a C1 control, and a
//! bidirectional override character. Where it enters, the program sanitizes it
//! with `Text`, stripping controls while preserving printable characters so
//! every screen shows safe text and the test confirms the sanitized output
//! took the expected path.
//!
//! Nothing here reads the owner's config, state, Keychain or `~/.claude`,
//! and nothing listens anywhere but on `127.0.0.1`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use nix::sys::signal::Signal;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tug_protocol::Text;
use tug_testkit::{AccountId, Plan, Profile, Reply, Rule};

use program::{Bed, HOUR, PATIENCE, ask, finished, listed, now, stand_ins};

/// The model every request of this test asks for.
const MODEL: &str = "claude-opus-5";
/// The session whose transcript holds the hostile title, in Claude Code's
/// form.
const SESSION: &str = "4f0c2a9e-6b1d-4c3a-9e7f-2d5b8a1c0e93";

/// The profile's email address: a CSI sequence that turns text red, the
/// C1 control CSI (U+009B) that a terminal reads as the start of one, and a
/// right-to-left override (U+202E) that shows the rest of a line reversed.
const EMAIL: &str = "ada\u{1b}[31mred\u{9b}2Jx\u{202e}moc@example.com";
/// The profile's organization name: an operating system command that would
/// set the window's title, ended by a bell, the C1 control NEL (U+0085),
/// and a right-to-left isolate (U+2067).
const ORGANIZATION: &str = "Acme\u{1b}]0;owned\u{7}\u{85}Corp\u{2067}Ltd";
/// A session title in Claude Code's transcript: a CSI sequence that clears
/// the line, the C1 control DCS (U+0090), and a right-to-left override.
const TITLE: &str = "fix\u{1b}[2Kthe\u{90}login\u{202e}page";
/// What the provider says when it refuses an account: a CSI sequence that
/// makes text blink, the C1 control CSI, and a left-to-right isolate
/// (U+2066).
const PROVIDER_SAYS: &str = "Your account\u{1b}[5m is\u{9b}1m on hold\u{2066} for now";

/// The characters a terminal acts on, written as JSON and as Rust's `Debug`
/// write them, which a reply or a log line could carry in place of the
/// character itself.
const WRITTEN: [&str; 18] = [
    "\\u001b",
    "\\u009b",
    "\\u0085",
    "\\u0090",
    "\\u0007",
    "\\u202e",
    "\\u2066",
    "\\u2067",
    "\\x1b",
    "\\u{1b}",
    "\\u{9b}",
    "\\u{85}",
    "\\u{90}",
    "\\u{7}",
    "\\u{202e}",
    "\\u{2066}",
    "\\u{2067}",
    "\\e[",
];

/// Unicode's format characters that reorder, join or hide what a line
/// shows: the marks and overrides of direction, the isolates, and the
/// characters of no width.
const REORDERING: [(char, char); 4] = [
    ('\u{200b}', '\u{200f}'),
    ('\u{202a}', '\u{202e}'),
    ('\u{2060}', '\u{206f}'),
    ('\u{feff}', '\u{feff}'),
];

/// Whether a terminal acts on `c` in place of showing it: a control
/// character other than the line break, or one of [`REORDERING`].
fn acted_on(c: char) -> bool {
    (c.is_control() && c != '\n')
        || REORDERING
            .iter()
            .any(|&(low, high)| (low..=high).contains(&c))
}

/// What in `text` a terminal would act on: each character of [`acted_on`],
/// and each of [`WRITTEN`], in any case. Empty when there is none.
fn hostile_in(text: &str) -> Vec<String> {
    let mut found: Vec<String> = text
        .chars()
        .filter(|c| acted_on(*c))
        .map(|c| format!("U+{:04X}", u32::from(c)))
        .collect();
    let lower = text.to_lowercase();
    found.extend(
        WRITTEN
            .iter()
            .filter(|written| lower.contains(&written.to_lowercase()))
            .map(|written| (*written).to_owned()),
    );
    found
}

/// What the program shows of `raw`: the text `Text`'s rules leave of it.
fn shown(raw: &str) -> String {
    Text::new(raw).as_str().to_owned()
}

/// The body of one `GET` of the control API at `socket`, as it came. The
/// request is HTTP/1.0, so that the body comes whole with no chunk sizes in
/// it. The head's line breaks are the protocol's and are left out.
async fn read_api(socket: &std::path::Path, path: &str) -> String {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let sent =
        format!("GET {path} HTTP/1.0\r\nhost: localhost\r\naccept: application/json\r\n\r\n");
    stream.write_all(sent.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8(reply).unwrap();
    let (head, body) = reply.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.0 200 ") || head.starts_with("HTTP/1.1 200 "),
        "{head}"
    );
    body.to_owned()
}

/// Verifies hostile-text sanitization end to end. An email address and an
/// organization name come from the profile of an account that `tug import
/// claude-code` adds; a session title comes from Claude Code's transcript
/// of a session that sends a request; and the provider's text comes in its
/// refusal of another account, which goes into error with it. Each holds
/// an escape sequence, a C1 control, and a bidirectional override character.
///
/// `tug status`, `tug accounts` (also with `-v`), `tug sessions`, their
/// `--json` forms, the import's own lines, the control API's replies and
/// the server's log at `debug` are read back. None holds a control
/// character but the line break, a character that reorders a line, or one
/// of those written as an escape. Each text is there as the rules leave it:
/// the address as the account's name, the organization in the status and
/// the list, the title in the status and the session list, and the
/// provider's words in the status.
#[tokio::test]
async fn hostile_text_reaches_no_terminal_and_no_log() {
    stand_ins();
    let bed = Bed::new(&["e", "h"], &[(1, "e", json!({}))], "").await;
    let (e, h) = (AccountId::new("e"), AccountId::new("h"));
    let profile = Profile::new("account-h", EMAIL, "org-h", ORGANIZATION)
        .unwrap()
        .with_plan(Plan::Max);
    bed.fake.set_profile(&h, profile).unwrap();
    let refusal = json!({
        "type": "error",
        "error": {
            "type": "permission_error",
            "message": PROVIDER_SAYS,
            "details": {"error_code": "account_on_hold"},
        },
    });
    bed.fake.script(Rule::for_account(
        &e,
        Reply::Json {
            status: 403,
            body: refusal.to_string(),
        },
    ));
    let (mut served, at) = bed
        .start_with(|command| {
            command.env("TUG_LOG", "debug");
        })
        .await;
    let client = at.client();

    let tokens = bed.fake.tokens(&h).unwrap();
    let stored = json!({"claudeAiOauth": {
        "accessToken": tokens.access,
        "refreshToken": tokens.refresh,
        "expiresAt": now() + HOUR,
    }});
    // `/usr/bin` is never on the `PATH` of a test that runs the import, so
    // the real `security` cannot be reached.
    let mut import = bed.folder.tug_command(&["import", "claude-code", "--json"]);
    import.env("PATH", stand_ins());
    let imported = finished(import, stored.to_string().as_bytes()).await;
    let import_said = String::from_utf8(imported.stderr).unwrap();
    assert_eq!(imported.status.code(), Some(0), "{import_said}");
    let import_printed = String::from_utf8(imported.stdout).unwrap();
    let transcript = bed.folder.path("claude/projects/-work");
    std::fs::create_dir_all(&transcript).unwrap();
    let record = json!({"type": "ai-title", "aiTitle": TITLE});
    std::fs::write(
        transcript.join(format!("{SESSION}.jsonl")),
        format!("{record}\n"),
    )
    .unwrap();
    // `e` is the pool's first account: the provider refuses it, it goes into
    // error with the provider's words, and `h` serves the request.
    assert_eq!(ask(at.proxy, "", SESSION, MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(h.clone()));
    served
        .until("the session's title", || async {
            let list = client.sessions(None).await.ok()?;
            list.sessions
                .iter()
                .any(|row| row.title.is_some())
                .then_some(())
        })
        .await;
    let accounts = listed(&client).await;
    assert!(
        accounts
            .values()
            .any(|account| account.name.as_str() == shown(EMAIL)),
        "{accounts:?}"
    );

    let mut screens: Vec<(String, String)> = vec![
        ("tug import claude-code".to_owned(), import_printed.clone()),
        (
            "tug import claude-code, standard error".to_owned(),
            import_said,
        ),
    ];
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["accounts"],
        &["accounts", "-v"],
        &["accounts", "--json"],
        &["sessions"],
        &["sessions", "--json"],
    ] {
        let output = bed.folder.tug(args).await;
        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(0), "tug {args:?}: {said}");
        let name = format!("tug {}", args.join(" "));
        screens.push((name.clone(), String::from_utf8(output.stdout).unwrap()));
        screens.push((format!("{name}, standard error"), said));
    }
    for path in ["/v1/accounts", "/v1/sessions", "/v1/server", "/v1/quota"] {
        screens.push((format!("GET {path}"), read_api(&at.socket, path).await));
    }
    served.signal(Signal::SIGTERM);
    let exited = served.finish().await;
    assert_eq!(exited.status.code(), Some(0), "{}", exited.log);
    screens.push(("the server's log".to_owned(), exited.log.clone()));

    let found: Vec<String> = screens
        .iter()
        .filter_map(|(name, text)| {
            let hostile = hostile_in(text);
            (!hostile.is_empty()).then(|| format!("{name}: {}", hostile.join(", ")))
        })
        .collect();
    assert!(
        found.is_empty(),
        "a terminal or the log got:\n{}",
        found.join("\n")
    );

    let screen = |name: &str| {
        screens
            .iter()
            .find(|(shown_as, _)| shown_as == name)
            .map(|(_, text)| text.as_str())
            .unwrap()
    };
    let (email, organization) = (shown(EMAIL), shown(ORGANIZATION));
    let (title, provider_says) = (shown(TITLE), shown(PROVIDER_SAYS));
    assert!(
        import_printed.contains(&format!("Added account \"{email}\".")),
        "{import_printed}"
    );
    let status = screen("tug status");
    for text in [&email, &organization, &title, &provider_says] {
        assert!(
            status.contains(text.as_str()),
            "`{text}` is not in the status:\n{status}"
        );
    }
    let list = screen("tug accounts");
    for text in [&email, &organization] {
        assert!(
            list.contains(text.as_str()),
            "`{text}` is not in the list:\n{list}"
        );
    }
    let sessions = screen("tug sessions");
    assert!(sessions.contains(&title), "{sessions}");
    let listed_json: Value = serde_json::from_str(screen("tug accounts --json")).unwrap();
    let hostile_account = listed_json["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["name"] == json!(email))
        .unwrap();
    assert_eq!(hostile_account["identity"]["email"], json!(email));
    assert_eq!(hostile_account["identity"]["org_name"], json!(organization));
    let refused = listed_json["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["name"] == json!("e"))
        .unwrap();
    assert_eq!(
        refused["state"]["detail"],
        json!(provider_says),
        "{refused}"
    );
}
