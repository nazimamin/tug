//! `tug import claude-code`, against the small server. The choice of the store
//! is tested beside its code, with closures in place of the Keychain. Here the
//! command runs whole: with `--json`, with `--from`, and with neither, where
//! the config sets `testing = true` and `test.keychain_binary` to a stand-in
//! for `security`, so the real Keychain cannot be reached, and its home is a
//! temporary folder. No test reads `~/.claude` or the Keychain.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::OnceLock;

use tempfile::TempDir;
use tug_cli::Exit;
use tug_protocol::{
    Account, Login, NewCredential, NewSignIn, Secret, SignIn, SignInFailure, SignInMethod,
    SignInOutcome, SignInStarted, SignInState, SignInStep,
};

use crate::fake::Replies;
use crate::login::{START, account, failed, finishing, poll, sign_in};
use crate::replies::{MINUTE, at, server};
use crate::snapshot::snapshot;
use crate::support::{Streams, World};

/// Claude Code's stored login, with made-up tokens, as its file and the
/// Keychain item hold it. It expires 57 minutes from the tests' clock.
const DOCUMENT: &str = r#"{"claudeAiOauth":{"accessToken":"made-up-access","refreshToken":"made-up-refresh","expiresAt":1795861620000,"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}"#;

/// A stand-in for `security`: it writes its arguments where `TUG_TEST_OUT`
/// says, and prints `TUG_TEST_KEYCHAIN` as the item's password. It uses the
/// shell's own commands alone, since its `PATH` holds nothing else.
const SECURITY: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TUG_TEST_OUT/security"
printf '%s\n' "$TUG_TEST_KEYCHAIN"
"#;

/// The folder that holds the stand-in, and nothing else.
fn keychain() -> &'static Path {
    static BIN: OnceLock<TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("security");
        fs::write(&script, SECURITY).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        folder
    })
    .path()
}

/// Writes a test config enabling the stand-in Keychain binary.
fn enable_test_keychain(config: &Path) {
    let binary = keychain().join("security");
    fs::write(
        config,
        format!(
            "testing = true\n[test]\nkeychain_binary = {:?}\n",
            binary.to_str().unwrap()
        ),
    )
    .unwrap();
}

/// The credential `DOCUMENT` holds, as the command sends it.
fn credential() -> NewCredential {
    NewCredential {
        access_token: Secret::new("made-up-access"),
        refresh_token: Some(Secret::new("made-up-refresh")),
        expires_at: at(57 * MINUTE),
        refresh_expires_at: None,
    }
}

fn imported(name: Option<&str>) -> NewSignIn {
    NewSignIn {
        provider: None,
        name: name.map(str::to_owned),
        method: SignInMethod::Credential {
            credential: credential(),
            identity: None,
        },
        routing: None,
    }
}

/// The account the import saved, its login expiring as the document says.
fn saved() -> Account {
    Account {
        login: Some(Login {
            expires_at: at(57 * MINUTE),
            refresh_expires_at: None,
            renewed_at: None,
            renewable: true,
            long_lived: false,
            held_until: None,
            unsaved: false,
        }),
        ..account()
    }
}

/// A server that takes the import and ends it as `end`, after the step an
/// import starts at. It answers `GET /v1/server`, which the command asks
/// before it reads a login.
fn serving(end: SignIn) -> Replies {
    let started = SignInStarted {
        sign_in: finishing(SignInStep::Identifying),
        url: None,
        browser_url: None,
    };
    Replies::new()
        .json(SERVER, &server())
        .status(START, 201, &started)
        .json(&poll(), &end)
}

const SERVER: &str = "GET /v1/server";

fn added(renewed: bool) -> SignIn {
    SignIn {
        renewed,
        ..sign_in(SignInState::SignedIn {
            account: Box::new(saved()),
            outcome: SignInOutcome::Added,
            unidentified: None,
        })
    }
}

#[tokio::test]
async fn import_tells_the_person_that_claude_code_shares_the_login() {
    // Imported Claude Code logins are shared until one side renews and signs
    // the other out. With no `--from`, macOS queries Keychain first while other
    // platforms read the credentials file.
    let mut world = World::new();
    let out = world.home.join("out");
    let claude = world.home.join(".claude");
    for folder in [&out, &claude] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(claude.join(".credentials.json"), DOCUMENT).unwrap();
    enable_test_keychain(&world.config);
    world.set("TUG_TEST_OUT", out.to_str().unwrap());
    world.set("TUG_TEST_KEYCHAIN", DOCUMENT);
    world.set("USER", "ada");
    let fake = world.serve(serving(added(false)));
    let ran = world.run(&["import", "claude-code"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("import.txt", &ran.both);
    assert_eq!(ran.err, [""; 0]);
    assert_eq!(fake.sent().bodies::<NewSignIn>(START), [imported(None)]);
    let asked = fs::read_to_string(out.join("security")).unwrap_or_default();
    if cfg!(target_os = "macos") {
        // The user's own item answered, so the service alone was not asked.
        assert_eq!(
            asked,
            "find-generic-password -s Claude Code-credentials -a ada -w\n"
        );
    } else {
        assert_eq!(asked, "");
    }

    // An import that had to renew the login says that Claude Code is signed
    // out now.
    let world = World::new();
    let file = world.home.join("login.json");
    fs::write(&file, DOCUMENT).unwrap();
    let fake = world.serve(serving(added(true)));
    let ran = world
        .run(&["import", "claude-code", "--from", file.to_str().unwrap()])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("import-renewed.txt", &ran.both);
    assert_eq!(fake.sent().bodies::<NewSignIn>(START), [imported(None)]);

    // So does one that renewed it and then failed: the renewed tokens are
    // held by nobody.
    let world = World::new();
    fs::write(world.home.join("login.json"), DOCUMENT).unwrap();
    let mut rejected = failed(SignInFailure::TokenRejected, None);
    rejected.renewed = true;
    let fake = world.serve(serving(rejected));
    let ran = world
        .run(&[
            "import",
            "claude-code",
            "--from",
            "~/login.json",
            "--name",
            "work",
        ])
        .await;
    assert_eq!(ran.exit, Exit::FAILURE, "{ran:?}");
    assert_eq!(
        fake.sent().bodies::<NewSignIn>(START),
        [imported(Some("work"))]
    );
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug: could not identify the account: the provider rejected its token.",
            "The login had expired, and Tug renewed it to read the account. Claude Code is \
             signed out now.",
            "Sign Claude Code in again: claude /login",
        ]
    );
}

#[tokio::test]
async fn import_json_reads_standard_input_and_needs_an_access_token() {
    // Both nested and flat credential documents are accepted on stdin.
    let flat = r#"{"accessToken":"made-up-access","refreshToken":"made-up-refresh","expiresAt":1795861620}"#;
    for document in [DOCUMENT, flat] {
        let world = World::new();
        let fake = world.serve(serving(added(false)));
        let ran = world
            .run_typing(
                &["import", "claude-code", "--json"],
                Cursor::new(document.as_bytes().to_vec()),
                false,
                &Streams::default(),
                false,
            )
            .await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(fake.sent().bodies::<NewSignIn>(START), [imported(None)]);
    }

    // Each refusal is made before anything is sent, and none quotes the
    // input.
    let refused = [
        (
            r#"{"accessToken":"made-up-secret-text"#.to_owned(),
            "tug: standard input is not JSON.",
        ),
        (
            r#"{"claudeAiOauth":{"refreshToken":"made-up-secret-text"}}"#.to_owned(),
            "tug: the JSON must hold \"accessToken\", directly or under \"claudeAiOauth\".",
        ),
        (
            r#"{"accessToken":"   ","refreshToken":"made-up-secret-text"}"#.to_owned(),
            "tug: the JSON must hold \"accessToken\", directly or under \"claudeAiOauth\".",
        ),
        (
            format!(
                r#"{{"accessToken":"made-up-access","padding":"{}"}}"#,
                "made-up-secret-text".repeat(4_000)
            ),
            "tug: standard input is over 64 KiB, more than a stored login holds.",
        ),
    ];
    for (input, line) in refused {
        let world = World::new();
        let fake = world.serve(serving(added(false)));
        let ran = world
            .run_typing(
                &["import", "claude-code", "--json"],
                Cursor::new(input.into_bytes()),
                false,
                &Streams::default(),
                false,
            )
            .await;
        assert_eq!(ran.exit, Exit::FAILURE, "{ran:?}");
        assert_eq!(ran.err, [line]);
        assert!(!ran.both.contains("made-up-secret-text"));
        assert_eq!(fake.sent().routes, [SERVER]);
    }
}

#[tokio::test]
async fn an_import_older_than_the_login_on_file_changes_nothing() {
    // After Tug renewed a login it shares with Claude Code, a second import
    // brings the older pair, and the server refuses it. The protocol's word is
    // `older_than_on_file`.
    let world = World::new();
    fs::write(world.home.join("login.json"), DOCUMENT).unwrap();
    let older: SignInFailure = serde_json::from_str("\"older_than_on_file\"").unwrap();
    let _fake = world.serve(serving(failed(older, None)));
    let ran = world
        .run(&["import", "claude-code", "--from", "~/login.json"])
        .await;
    assert_eq!(ran.exit, Exit::FAILURE, "{ran:?}");
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        ["tug: Tug already holds a newer login for this account. Nothing was changed."]
    );
}

#[tokio::test]
async fn a_name_given_for_an_account_the_pool_has_says_the_account_keeps_its_name() {
    // An import with `--name` that lands on an account the pool already has
    // updates it and keeps its name, by design, and said nothing of the name it
    // was given.
    let updated = |name: &str| SignIn {
        renewed: false,
        ..sign_in(SignInState::SignedIn {
            account: Box::new(Account {
                name: tug_protocol::Text::new(name),
                ..saved()
            }),
            outcome: SignInOutcome::Updated,
            unidentified: None,
        })
    };
    let kept = "tug: warning: the account was in the pool already as \"ada@example.com\" and \
                keeps that name; tug accounts rename changes it.";
    let cases = [
        // Another name: said.
        (updated("ada@example.com"), Some("work"), Some(kept)),
        // The name it has, or no name: nothing to say.
        (updated("work"), Some(" work "), None),
        (updated("ada@example.com"), None, None),
        // A new account takes the name.
        (added(false), Some("work"), None),
    ];
    for (end, name, said) in cases {
        let world = World::new();
        fs::write(world.home.join("login.json"), DOCUMENT).unwrap();
        let _fake = world.serve(serving(end));
        let mut args = vec!["import", "claude-code", "--from", "~/login.json"];
        args.extend(name.iter().flat_map(|name| ["--name", name]));
        let ran = world.run(&args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(ran.err, said.into_iter().collect::<Vec<_>>(), "{name:?}");
    }
}

#[tokio::test]
async fn an_import_saved_without_reading_the_profile_says_what_it_did_and_shows_no_plan() {
    // Importing with `--name` matching an existing pool account when the
    // profile cannot be read updates that account, warns that ownership was not
    // verified, and omits the stale plan label.
    let unread = |name: &str, outcome, renewed| SignIn {
        renewed,
        ..sign_in(SignInState::SignedIn {
            account: Box::new(Account {
                name: tug_protocol::Text::new(name),
                ..saved()
            }),
            outcome,
            unidentified: Some(tug_protocol::Text::new("HTTP 503: {}")),
        })
    };
    let world = World::new();
    fs::write(world.home.join("login.json"), DOCUMENT).unwrap();
    let _fake = world.serve(serving(unread("work", SignInOutcome::Updated, false)));
    let ran = world
        .run(&[
            "import",
            "claude-code",
            "--from",
            "~/login.json",
            "--name",
            "work",
        ])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.err,
        [
            "tug: warning: updated \"work\" without reading the account's profile (HTTP 503: {}). \
             Tug could not check whose login this is."
        ]
    );
    let printed: Vec<&str> = ran.out.lines().collect();
    assert_eq!(printed[0], "Updated account \"work\".", "{}", ran.out);
    assert_eq!(printed.len(), 3, "{}", ran.out);

    // An import that renewed and could not read the profile, with no name, is
    // kept as `account-<n>` with a warning.
    let world = World::new();
    fs::write(world.home.join("login.json"), DOCUMENT).unwrap();
    let _fake = world.serve(serving(unread("account-1", SignInOutcome::Added, true)));
    let ran = world
        .run(&["import", "claude-code", "--from", "~/login.json"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.err,
        ["tug: warning: added without reading the account's profile (HTTP 503: {})."]
    );
    assert_eq!(
        ran.out.lines().collect::<Vec<_>>(),
        [
            "Added account \"account-1\".",
            "The login had expired, and Tug renewed it to read the account. Claude Code is \
             signed out now.",
            "Sign Claude Code in again: claude /login",
        ]
    );
}

#[tokio::test]
async fn import_asks_whether_the_server_runs_before_it_reads_a_login() {
    // A login was read, on a Mac after a possible Keychain prompt, and only
    // then did the command find the server down. Now nothing is read: no
    // Keychain lookup, no file, not even one that would never answer, and not
    // standard input.
    let mut world = World::new();
    let out = world.home.join("out");
    fs::create_dir(&out).unwrap();
    enable_test_keychain(&world.config);
    world.set("TUG_TEST_OUT", out.to_str().unwrap());
    world.set("TUG_TEST_KEYCHAIN", DOCUMENT);
    let pipe = fifo(&world.home);
    let from_pipe = ["import", "claude-code", "--from", pipe.to_str().unwrap()];
    for args in [
        &["import", "claude-code"][..],
        &from_pipe,
        &["import", "claude-code", "--json"],
    ] {
        let ran = world
            .run_typing(
                args,
                Cursor::new(DOCUMENT.as_bytes().to_vec()),
                false,
                &Streams::default(),
                false,
            )
            .await;
        assert_eq!(ran.exit, Exit::NOT_RUNNING, "{args:?} {ran:?}");
        assert_eq!(
            ran.err,
            [
                "tug: the server is not running.",
                "Start it with: tug serve"
            ],
            "{args:?}"
        );
    }
    assert!(!out.join("security").exists(), "the Keychain was asked");
}

/// A named pipe that nobody writes, in `folder`.
fn fifo(folder: &Path) -> std::path::PathBuf {
    let pipe = folder.join("login.json");
    let made = std::process::Command::new("/usr/bin/mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(made.success());
    pipe
}

#[tokio::test]
async fn a_path_that_is_no_regular_file_is_refused_before_it_is_opened() {
    // `--from` a named pipe nobody writes waited for ever in the open, and a
    // device could be read without end. Each is refused before it is opened, as
    // a folder is.
    let world = World::new();
    let pipe = fifo(&world.home);
    let fake = world.serve(serving(added(false)));
    for path in [pipe.as_path(), Path::new("/dev/zero"), world.home.as_path()] {
        let ran = world
            .run(&["import", "claude-code", "--from", path.to_str().unwrap()])
            .await;
        assert_eq!(ran.exit, Exit::FAILURE, "{path:?} {ran:?}");
        assert_eq!(
            ran.err,
            [format!(
                "tug: cannot import from {}: it is not a regular file",
                path.display()
            )]
        );
    }
    assert_eq!(fake.sent().routes, [SERVER; 3], "no sign-in was started");
}
