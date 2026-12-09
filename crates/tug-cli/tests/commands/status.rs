//! Tests for `tug status` plain, colored, error/cooldown, and `--json` output.

use std::io::Read;
use std::thread;

use serde_json::Value;
use tug_cli::{Exit, execute_in};
use tug_protocol::{AccountList, ServerState, SessionList};

use crate::fake::Replies;
use crate::replies::{
    accounts, no_sessions, server, status_sessions, troubled_accounts, troubled_server, work,
};
use crate::snapshot::snapshot;
use crate::support::{Buffer, World};

/// The three replies `tug status` reads.
pub fn status_replies(
    server: &ServerState,
    accounts: &AccountList,
    sessions: &SessionList,
) -> Replies {
    Replies::new()
        .json("GET /v1/server", server)
        .json("GET /v1/accounts", accounts)
        .json("GET /v1/sessions", sessions)
}

#[tokio::test]
async fn status_is_the_snapshot() {
    // Pool header, quota bars, and reset countdowns.
    let world = World::new();
    let fake = world.serve(status_replies(&server(), &accounts(), &status_sessions()));
    let ran = world.run(&["status"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.err, [""; 0]);
    snapshot("status.txt", &ran.out);
    assert_eq!(
        fake.sent().routes,
        ["GET /v1/server", "GET /v1/accounts", "GET /v1/sessions"]
    );
}

#[tokio::test]
async fn status_in_color_is_the_snapshot() {
    // `active` renders green and quota bars follow the green-to-red gradient.
    let world = World::new();
    let _fake = world.serve(status_replies(&server(), &accounts(), &status_sessions()));
    let ran = world.run(&["status", "--color", "always"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("status-color.txt", &ran.out);
    assert!(ran.out.contains("\x1b[32mactive\x1b[0m"));
    assert!(ran.out.contains("\x1b[38;2;35;209;96m█"));
    assert!(ran.out.contains("\x1b[38;2;239;68;68m█"));
}

#[tokio::test]
async fn status_with_trouble_is_the_snapshot() {
    // Cooldowns, provider denial counts, account errors, credit holds, and config faults.
    let world = World::new();
    let _fake = world.serve(status_replies(
        &troubled_server(),
        &troubled_accounts(),
        &no_sessions(),
    ));
    let ran = world.run(&["status"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("status-trouble.txt", &ran.out);
}

#[tokio::test]
async fn color_is_off_in_a_pipe_and_under_no_color_and_on_with_color_always() {
    // A terminal, `NO_COLOR`, the flag, and whether the screen is colored.
    let cases = [
        (false, None, None, false),
        (true, None, None, true),
        (true, Some("1"), None, false),
        (true, Some(""), None, true),
        (true, None, Some("auto"), true),
        (false, None, Some("always"), true),
        (true, Some("1"), Some("always"), true),
        (true, None, Some("never"), false),
    ];
    for (terminal, no_color, flag, colored) in cases {
        let mut world = World::new();
        if let Some(no_color) = no_color {
            world.set("NO_COLOR", no_color);
        }
        let _fake = world.serve(status_replies(&server(), &accounts(), &status_sessions()));
        let args: Vec<&str> = ["status"]
            .into_iter()
            .chain(flag.map(|flag| ["--color", flag]).into_iter().flatten())
            .collect();
        let ran = if terminal {
            world.run_on_terminal(&args).await
        } else {
            world.run(&args).await
        };
        let case = format!("{terminal} {no_color:?} {flag:?}");
        assert_eq!(ran.out.contains('\x1b'), colored, "{case}");
        // Every colored thing also has its word or its number.
        let plain = strip(&ran.out);
        assert!(
            plain.contains("> work (anthropic, prio 0) active  Acme"),
            "{case}"
        );
    }
}

#[tokio::test]
async fn status_json_is_the_three_replies_and_reaches_a_pipe_whole() {
    let world = World::new();
    let _fake = world.serve(status_replies(&server(), &accounts(), &status_sessions()));
    let ran = world.run(&["status", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("status.json", &ran.out);
    let printed: Value = serde_json::from_str(&ran.out).unwrap();
    let expected = serde_json::json!({
        "server": server(),
        "accounts": accounts(),
        "sessions": status_sessions(),
    });
    assert_eq!(printed, expected);

    // Large status output exceeding a pipe buffer flushes completely before exit.
    let world = World::new();
    let mut big = accounts();
    big.accounts = (0..200)
        .map(|index| tug_protocol::Account {
            id: 1_795_858_300_000 + index,
            ..work()
        })
        .collect();
    let _fake = world.serve(status_replies(&server(), &big, &status_sessions()));
    let (mut reader, writer) = std::io::pipe().unwrap();
    let read = thread::spawn(move || {
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        text
    });
    let command = world.parse(&["status", "--json"]);
    let context = world.context(Buffer::default()).with_output(writer, false);
    let exit = execute_in(command, context).await;
    let text = read.join().unwrap();
    assert_eq!(exit, Exit::SUCCESS);
    /// The three replies under their names, in the order the command
    /// writes them.
    #[derive(serde::Serialize)]
    struct Three<'a> {
        server: &'a ServerState,
        accounts: &'a AccountList,
        sessions: &'a SessionList,
    }
    let expected = serde_json::to_string_pretty(&Three {
        server: &server(),
        accounts: &big,
        sessions: &status_sessions(),
    })
    .unwrap();
    assert!(
        expected.len() > 64 * 1024,
        "the reply must outgrow the pipe"
    );
    assert_eq!(text.len(), expected.len() + 1);
    assert_eq!(text, format!("{expected}\n"));
}

/// `text` without the escape sequences of its colors.
fn strip(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('\x1b') {
        plain.push_str(&rest[..at]);
        let end = rest[at..].find('m').map_or(rest.len(), |end| at + end + 1);
        rest = &rest[end..];
    }
    plain.push_str(rest);
    plain
}

#[tokio::test]
async fn json_writes_a_character_a_terminal_acts_on_as_an_escape() {
    // The certificate's path is the one string of a reply that is no `Text`,
    // and a state folder's name can hold a character that reverses a line or a
    // C1 control. `--json` writes each such character as a `\u` escape: the
    // value is the same, and the terminal sees plain ASCII.
    let mut odd = server();
    let path = "/home/ada/st\u{202e}ate\u{9b}31m/\u{200b}ca\u{e000}.pem\u{2028}";
    odd.proxy.authority_certificate = path.to_owned();
    let world = World::new();
    let _fake = world.serve(status_replies(&odd, &accounts(), &status_sessions()));
    let ran = world.run(&["status", "--json"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let acted: Vec<char> = ran
        .out
        .chars()
        .filter(|c| (c.is_control() && *c != '\n') || !c.is_ascii() && !c.is_alphanumeric())
        .collect();
    assert_eq!(acted, [], "{}", ran.out);
    let escaped = "st\\u202eate\\u009b31m/\\u200bca\\ue000.pem\\u2028";
    assert!(ran.out.contains(escaped), "{}", ran.out);
    let printed: Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed["server"]["proxy"]["authority_certificate"], path);
}
