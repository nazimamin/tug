//! The wire shape of every type of the control API, as snapshots; what the
//! replies of an older server read as; the secrets and addresses that must
//! never print; and the text of a reply, which is safe to print whatever the
//! server sent.
//!
//! Each module holds the made-up values of one resource, the JSON each is
//! written as, and the replies the text test poisons.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "json/account.rs"]
mod account;

#[path = "json/api_call.rs"]
mod api_call;

#[path = "json/callback.rs"]
mod callback;

#[path = "json/clients.rs"]
mod clients;

#[path = "json/event.rs"]
mod event;

#[path = "json/launch.rs"]
mod launch;

#[path = "json/newer.rs"]
mod newer;

#[path = "json/warmup_resets_advice.rs"]
mod warmup_resets_advice;

#[path = "json/probe.rs"]
mod probe;

#[path = "json/problem.rs"]
mod problem;

#[path = "json/quota.rs"]
mod quota;

#[path = "json/rules.rs"]
mod rules;

#[path = "json/server.rs"]
mod server;

#[path = "json/session.rs"]
mod session;

#[path = "json/settings.rs"]
mod settings;

#[path = "json/sign_in.rs"]
mod sign_in;

#[path = "json/usage.rs"]
mod usage;

use std::fmt::Debug;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tug_protocol::{
    AccountList, AccountRef, AddAccount, NewSignIn, PastedCode, RenameAccount, Secret, ServerState,
    SettingsEdit, SignIn, SignInMethod, SignInStarted, Text, Timestamp,
};

/// The moment `text`, an RFC 3339 time.
pub fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

/// `value` is written as `json`, pretty printed, and `json` reads as
/// `value`.
pub fn shape<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T, json: &str) {
    assert_eq!(serde_json::to_string_pretty(value).unwrap(), json);
    assert_eq!(&serde_json::from_str::<T>(json).unwrap(), value);
}

/// `value` is written as `json` on one line, and `json` reads as `value`.
pub fn line<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T, json: &str) {
    assert_eq!(serde_json::to_string(value).unwrap(), json);
    assert_eq!(&serde_json::from_str::<T>(json).unwrap(), value);
}

/// Pretty JSON indented to sit `depth` spaces in inside another.
pub fn nest(json: &str, depth: usize) -> String {
    json.replace('\n', &format!("\n{}", " ".repeat(depth)))
}

/// A reply as the server writes it, and how to read it back as its type.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) name: &'static str,
    pub(crate) json: String,
    pub(crate) reread: fn(&Value) -> serde_json::Result<Value>,
}

/// `value` as a reply of its type.
pub(crate) fn reply<T: Serialize + DeserializeOwned>(name: &'static str, value: &T) -> Reply {
    Reply {
        name,
        json: serde_json::to_string(value).unwrap(),
        reread: |json| serde_json::from_value::<T>(json.clone()).and_then(serde_json::to_value),
    }
}

#[test]
fn every_type_has_its_json_shape() {
    server::shapes();
    account::shapes();
    launch::shapes();
    problem::shapes();
    session::shapes();
    quota::shapes();
    settings::shapes();
    sign_in::shapes();
    event::shapes();
    rules::shapes();
    usage::shapes();
    probe::shapes();
    warmup_resets_advice::shapes();
    callback::shapes();
    clients::shapes();
}

/// Revision 3 is the base: a reply that leaves out a field the server
/// always sends is no reply of it, and does not read. An optional field
/// left out reads as `None`, as `serde` reads one.
#[test]
fn a_reply_without_a_field_the_server_always_sends_does_not_read() {
    let mut state = serde_json::to_value(server::server_state()).unwrap();
    state.as_object_mut().unwrap().remove("thresholds");
    let refused = serde_json::from_value::<ServerState>(state).unwrap_err();
    assert!(refused.to_string().contains("thresholds"), "{refused}");
    let mut list = serde_json::to_value(account::account_list()).unwrap();
    list["accounts"][0]
        .as_object_mut()
        .unwrap()
        .remove("serves");
    let refused = serde_json::from_value::<AccountList>(list).unwrap_err();
    assert!(refused.to_string().contains("serves"), "{refused}");
}

#[test]
fn a_reader_ignores_a_field_it_does_not_know_and_takes_a_missing_option_as_none() {
    launch::a_newer_and_an_older_launch_read();
    // A sign-in of a newer server, with a field this side does not know.
    let read: SignIn = serde_json::from_str(
        r#"{"id":7,"renewed":false,"state":"waiting","gives_up_at":"2026-11-28T09:32:00Z","device":"phone"}"#,
    )
    .unwrap();
    assert_eq!(read, sign_in::waiting());
}

/// Flattened tag objects sit beside their parent fields rather than inside a
/// nested field of the same name. Keep these canonical wire shapes exact.
#[test]
fn flattened_tag_shapes_match_exact_json() {
    let ruled: [(&str, String); 4] = [
        (
            r#"{"name": "work", "method": "browser"}"#,
            serde_json::to_string(&sign_in::new_browser()).unwrap(),
        ),
        (
            r#"{"method": "credential", "credential": {"access_token": "marked-access-token-0002", "refresh_token": null, "expires_at": "2026-11-28T15:33:20.000Z", "refresh_expires_at": null}}"#,
            serde_json::to_string(&sign_in::new_credential()).unwrap(),
        ),
        (
            r#"{"id": 7, "renewed": false, "state": "waiting", "gives_up_at": "2026-11-28T09:32:00.000Z"}"#,
            serde_json::to_string(&sign_in::waiting()).unwrap(),
        ),
        (
            r#"{"edit": "priority", "account": 1795858200001, "place": "at", "priority": 3}"#,
            serde_json::to_string(&settings::priority_at()).unwrap(),
        ),
    ];
    for (text, written) in &ruled {
        assert_eq!(written, &without_spaces(text));
    }
    let read: NewSignIn = serde_json::from_str(ruled[0].0).unwrap();
    assert_eq!(read, sign_in::new_browser());
    let read: NewSignIn = serde_json::from_str(ruled[1].0).unwrap();
    assert_eq!(read, sign_in::new_credential());
    let read: SignIn = serde_json::from_str(ruled[2].0).unwrap();
    assert_eq!(read, sign_in::waiting());
    let read: SettingsEdit = serde_json::from_str(ruled[3].0).unwrap();
    assert_eq!(read, settings::priority_at());
}

/// `text` with the spaces outside its strings taken out, as a writer of
/// compact JSON leaves them.
fn without_spaces(text: &str) -> String {
    let mut out = String::new();
    let (mut inside, mut escaped) = (false, false);
    for c in text.chars() {
        if inside {
            (inside, escaped) = (escaped || c != '"', !escaped && c == '\\');
        } else if c == '"' {
            inside = true;
        } else if c == ' ' {
            continue;
        }
        out.push(c);
    }
    out
}

/// Made-up secrets, marked so that a search for them finds any leak.
pub(crate) const ACCESS: &str = "marked-access-token-0001";
pub(crate) const REFRESH: &str = "marked-refresh-token-0001";
pub(crate) const LAUNCH_TOKEN: &str =
    "5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffe";
pub(crate) const EMAIL: &str = "ada@example.com";
pub(crate) const LINK: &str = "marked-sign-in-link-0001";
pub(crate) const BROWSER_LINK: &str = "marked-sign-in-link-0002";
pub(crate) const CODE: &str = "marked-pasted-code-0001";

#[test]
fn a_secret_prints_redacted() {
    let printed = [
        format!("{:?}", account::add_account()),
        format!("{:#?}", account::add_account()),
        format!("{:?}", launch::launch()),
        format!("{:?}", Secret::new(ACCESS)),
        format!("{:?}", sign_in::new_credential()),
    ];
    for text in &printed {
        for secret in [
            ACCESS,
            REFRESH,
            LAUNCH_TOKEN,
            EMAIL,
            "marked-access-token-0002",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("[redacted]"), "{text}");
    }
    assert_eq!(
        format!("{:?}", account::add_account().credential),
        "NewCredential { access_token: [redacted], refresh_token: Some([redacted]), \
         expires_at: Timestamp { millis: 1795880000000 }, refresh_expires_at: None }"
    );
    let identity = account::add_account().identity.unwrap();
    assert_eq!(
        format!("{identity:?}"),
        "NewIdentity { account_uuid: Some(\"4f8c1d2e-0000-4000-8000-000000000001\"), \
         org_uuid: None, org_name: Some(\"Example\"), email: Some([redacted]), \
         codex_account_id: None, codex_user_id: None, codex_plan_type: None }"
    );
    // The secret is still there for the one place that sends it.
    assert_eq!(
        account::add_account().credential.access_token.expose(),
        ACCESS
    );
}

/// Sign-in authorization URLs carry OAuth state and PKCE challenges, and a
/// pasted code finishes the flow, so all of them must redact in `Debug`.
#[test]
fn a_sign_ins_links_and_a_pasted_code_print_redacted() {
    let started: SignInStarted = sign_in::started();
    let code = PastedCode {
        text: Secret::new(CODE),
    };
    let printed = [
        format!("{started:?}"),
        format!("{started:#?}"),
        format!("{:?}", started.url),
        format!("{code:?}"),
        format!("{code:#?}"),
    ];
    for text in &printed {
        for secret in [LINK, BROWSER_LINK, CODE] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("[redacted]"), "{text}");
    }
    assert_eq!(format!("{code:?}"), "PastedCode { text: [redacted] }");
    // Each still reaches the one place that uses it.
    assert_eq!(started.url.as_ref().map(Secret::expose), Some(LINK));
    assert_eq!(
        started.browser_url.as_ref().map(Secret::expose),
        Some(BROWSER_LINK)
    );
    assert_eq!(code.text.expose(), CODE);
}

/// An account's name is often its email address, so its identity's address
/// never reaches a log through `Debug`.
#[test]
fn an_identity_prints_no_email_address() {
    let work = account::work();
    let identity = work.identity.clone().unwrap();
    assert_eq!(identity.email.as_ref().map(Text::as_str), Some(EMAIL));
    let printed = [
        format!("{identity:?}"),
        format!("{identity:#?}"),
        format!("{work:?}"),
        format!("{:?}", account::account_list()),
        format!("{:?}", sign_in::signed_in()),
    ];
    for text in &printed {
        assert!(!text.contains(EMAIL), "{text}");
        assert!(!text.contains('@'), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    }
    assert_eq!(
        format!("{identity:?}"),
        "Identity { email: Some([redacted]), \
         account_uuid: Some(\"4f8c1d2e-0000-4000-8000-000000000001\"), \
         org_uuid: Some(\"9b2e4c6a-0000-4000-8000-0000000000aa\"), org_name: Some(\"Example\"), \
         workspace_id: None, codex_account_id: None, codex_user_id: None }"
    );
    let unknown = tug_protocol::Identity::default();
    assert_eq!(
        format!("{unknown:?}"),
        "Identity { email: None, account_uuid: None, org_uuid: None, org_name: None, \
         workspace_id: None, codex_account_id: None, codex_user_id: None }"
    );
}

/// The `Debug` of each type that holds an account's name, with the name
/// an email address, and whether it names the account by its ID too.
fn printed_with_a_name() -> Vec<(String, bool)> {
    let named = |name: &str| -> Text { name.into() };
    let mut work = account::work();
    work.name = named(EMAIL);
    let reference = AccountRef {
        id: account::WORK,
        name: Some(named(EMAIL)),
    };
    let mut list = account::account_list();
    list.accounts[0] = work.clone();
    let mut switched = account::switched();
    switched.account = work.clone();
    switched.outranked_by = Some(reference.clone());
    let mut signed_in = sign_in::signed_in();
    if let tug_protocol::SignInState::SignedIn { account, .. } = &mut signed_in.state {
        **account = work.clone();
    }
    let mut state = server::server_state();
    state.current[0].account = Some(reference.clone());
    let mut sessions = session::session_list();
    sessions.sessions[0].models[0].account = Some(reference.clone());
    let mut changed = settings::settings_changed();
    changed.accounts = vec![work.clone()];
    let add = AddAccount {
        name: EMAIL.to_owned(),
        ..account::add_account()
    };
    vec![
        (format!("{work:?}"), true),
        (format!("{work:#?}"), true),
        (format!("{reference:?}"), true),
        (format!("{list:?}"), true),
        (format!("{switched:?}"), true),
        (format!("{signed_in:?}"), true),
        (format!("{state:?}"), true),
        (format!("{sessions:?}"), true),
        (format!("{changed:?}"), true),
        (format!("{add:?}"), false),
        (
            format!(
                "{:?}",
                RenameAccount {
                    name: EMAIL.to_owned()
                }
            ),
            false,
        ),
        (
            format!(
                "{:?}",
                NewSignIn {
                    provider: None,
                    name: Some(EMAIL.to_owned()),
                    method: SignInMethod::Browser,
                    routing: None,
                }
            ),
            false,
        ),
    ]
}

/// An account signed in with no name is named by its email address, so no type
/// that holds an account's name prints it through `Debug`. Each prints the
/// account's ID, which a log names it by, and `[redacted]` for the name.
#[test]
fn an_accounts_name_prints_redacted_beside_its_id() {
    for (text, with_id) in printed_with_a_name() {
        let id = !with_id || text.contains(&account::WORK.to_string());
        let redacted = text.contains("[redacted]") && !text.contains('@');
        assert!(id && redacted && !text.contains(EMAIL), "{text}");
    }
    let work = account::work();
    let reference = AccountRef {
        id: account::WORK,
        name: Some(EMAIL.into()),
    };
    assert_eq!(
        format!("{reference:?}"),
        "AccountRef { id: 1795858200001, name: Some([redacted]) }"
    );
    let gone = AccountRef { id: 7, name: None };
    assert_eq!(format!("{gone:?}"), "AccountRef { id: 7, name: None }");
    assert!(format!("{work:?}").starts_with("Account { id: 1795858200001, name: [redacted], "));
    // The name is still there for whoever prints it on purpose.
    assert_eq!(reference.name.as_ref().map(Text::as_str), Some(EMAIL));
}

/// What a terminal would obey, put around each string of a reply.
const HOSTILE_HEAD: &str = "\u{1b}[2J\u{1b}]0;title\u{7}";
const HOSTILE_TAIL: &str = "\r\nforged line\u{202e}\u{200b}\u{1b}[31m";
/// The fields of a reply that are not text to print: the certificate's
/// path, which a consumer hands on as it is, and the secrets, which never
/// print.
const NOT_TEXT: [&str; 4] = ["authority_certificate", "token", "url", "browser_url"];

/// Text from the server cannot drive the terminal of whoever prints it. Every
/// string of every reply that its type can take is wrapped in escape sequences,
/// line breaks and characters that reorder a line; read back, each holds none
/// of them. A reply field that is a `String` keeps them and fails here.
#[test]
fn hostile_text_in_any_field_of_a_reply_is_clean_once_read() {
    let replies = [
        server::replies(),
        account::replies(),
        launch::replies(),
        problem::replies(),
        session::replies(),
        quota::replies(),
        settings::replies(),
        sign_in::replies(),
        event::replies(),
        rules::replies(),
        usage::replies(),
        probe::replies(),
        warmup_resets_advice::replies(),
        callback::replies(),
        clients::replies(),
    ];
    let replies: Vec<Reply> = replies.into_iter().flatten().collect();
    for reply in &replies {
        let (poisoned, count) = poison(reply);
        assert!(count > 0, "{}: no string was poisoned", reply.name);
        let read = (reply.reread)(&poisoned).unwrap();
        for (pointer, text) in strings(&read) {
            let field = pointer.rsplit('/').next().unwrap_or_default();
            if NOT_TEXT.contains(&field) {
                continue;
            }
            assert_eq!(
                Text::new(&text).as_str(),
                text,
                "{}: {pointer} is not clean",
                reply.name
            );
        }
    }
}

/// `reply` with each string its type still reads poisoned, and how many
/// were. An event's `type` is left alone, because a poisoned one reads as
/// an unknown event, which drops every other field.
fn poison(reply: &Reply) -> (Value, usize) {
    let mut value: Value = serde_json::from_str(&reply.json).unwrap();
    let mut count = 0;
    for (pointer, text) in strings(&value) {
        if pointer.ends_with("/type") {
            continue;
        }
        let mut tried = value.clone();
        *tried.pointer_mut(&pointer).unwrap() =
            Value::String(format!("{HOSTILE_HEAD}{text}{HOSTILE_TAIL}"));
        if (reply.reread)(&tried).is_ok() {
            value = tried;
            count += 1;
        }
    }
    (value, count)
}

/// Every string in `value`, with its JSON pointer.
fn strings(value: &Value) -> Vec<(String, String)> {
    fn walk(value: &Value, at: &str, out: &mut Vec<(String, String)>) {
        match value {
            Value::String(text) => out.push((at.to_owned(), text.clone())),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    walk(item, &format!("{at}/{index}"), out);
                }
            }
            Value::Object(fields) => {
                for (key, item) in fields {
                    walk(item, &format!("{at}/{key}"), out);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    out
}
