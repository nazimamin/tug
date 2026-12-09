//! A newer server's replies, with a word this `tug` does not know in every enum
//! they carry: each screen still prints, in words that say so, and each
//! `--json` prints what it read.

use serde_json::Value;
use tug_cli::Exit;

use crate::fake::Replies;
use crate::replies::{account_list, server, status_sessions, troubled_accounts};
use crate::support::World;

/// A word no revision of the API has.
const NEWER: &str = "from_a_newer_server";
/// The fields that hold a word of an open enum, or the tag of one.
const OPEN: [&str; 17] = [
    "provider",
    "kind",
    "source",
    "family",
    "value",
    "reason",
    "code",
    "cannot_serve",
    "how",
    "wait",
    "reply",
    "why",
    "default_client_mode",
    "advisor_eligibility",
    "step",
    "outcome",
    "bucket",
];

/// `value` with each word of an open enum in it replaced by [`NEWER`].
fn newer(value: &impl serde::Serialize) -> String {
    fn replace(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, field) in fields.iter_mut() {
                    if OPEN.contains(&key.as_str()) && field.is_string() {
                        *field = Value::String(NEWER.to_owned());
                    } else {
                        replace(field);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(replace),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    let mut json = serde_json::to_value(value).unwrap();
    replace(&mut json);
    let text = json.to_string();
    assert!(text.contains(NEWER));
    text
}

#[tokio::test]
async fn a_reply_with_words_this_tug_does_not_know_still_prints() {
    let mut accounts = account_list();
    accounts.accounts.extend(troubled_accounts().accounts);
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .raw("GET /v1/server", 200, &newer(&server()))
            .raw("GET /v1/accounts", 200, &newer(&accounts))
            .raw("GET /v1/sessions", 200, &newer(&status_sessions())),
    );
    for args in [
        &["status"][..],
        &["accounts", "-v"],
        &["sessions"],
        &["switch"],
        &["status", "--json"],
        &["accounts", "--json"],
        &["sessions", "--json"],
    ] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{args:?}: {ran:?}");
        assert!(!ran.out.contains(NEWER), "{args:?}: {}", ran.out);
    }
    let status = world.run(&["status"]).await;
    for words in [
        "in a state this tug does not know",
        "another provider",
        "another family",
    ] {
        assert!(status.out.contains(words), "{words}: {}", status.out);
    }
    let sessions = world.run(&["sessions"]).await;
    assert!(
        sessions.out.contains("an answer this tug does not know"),
        "{}",
        sessions.out
    );
    // `--json` prints what it read: a word it does not know as `unknown`.
    let json = world.run(&["accounts", "--json"]).await;
    assert!(
        json.out.contains(r#""provider": "unknown""#),
        "{}",
        json.out
    );
}
