//! End-to-end tests for `tug login` and `tug import claude-code` running the
//! built binary against `tug serve` and an in-process fake provider
//! (`FakeAnthropic::authorize`).
//!
//! The browser and the Keychain are stand-ins: a shell script named `open`
//! (`xdg-open` off a Mac) in a folder that is the only entry of `tug login`'s
//! `PATH`, and a `security` script wired through `test.keychain_binary` under
//! `testing = true`, so the real ones cannot be reached even if a stand-in
//! were missing. `/usr/bin` is never on `tug login`'s `PATH`, and the home
//! folder is the test's own. Each command runs with no terminal, as a
//! script would run it.
//!
//! Nothing here reads the owner's config, state, Keychain or `~/.claude`,
//! and nothing listens anywhere but on `127.0.0.1`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};

use nix::sys::signal::Signal;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tug_protocol::{
    AccountState, NewCredential, NewSignIn, Secret, SignInMethod, Source, Timestamp,
};
use tug_testkit::{AccountId, Gate, ProfileReply, TokenReply, Tokens};

use program::{
    Bed, Folder, HOUR, MINUTE, PATIENCE, ask, finished, lines_of, listed, now, profile_of, session,
    stand_ins, visit,
};

/// The model every request of these tests asks for.
const MODEL: &str = "claude-opus-5";
/// What `tug login` says on standard error before its link.
const OPENING: [&str; 2] = [
    "Opening the browser to sign in.",
    "If it does not open, visit this link on any device and paste the code it shows:",
];
/// What a sign-in says once it has its answer.
const EXCHANGING: &str = "Exchanging the code for tokens.";
/// The token endpoint's path on the fake.
const TOKEN_PATH: &str = "/v1/oauth/token";

// ---------------------------------------------------------------- helpers

/// A command of the built program that runs while the test reads what it
/// says on standard error and types on its standard input.
struct Running {
    child: Child,
    said: UnboundedReceiver<String>,
    /// Every line it said that the test has read.
    heard: Vec<String>,
    printed: JoinHandle<Vec<u8>>,
}

/// How a [`Running`] command ended.
struct Ended {
    status: ExitStatus,
    /// Its standard output.
    printed: String,
    /// Its standard error, line by line.
    said: Vec<String>,
}

impl Running {
    /// Starts `command`, with a pipe on its standard input when `typing`
    /// and no input at all otherwise.
    fn start(mut command: Command, typing: bool) -> Running {
        command.stdin(if typing {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = command.spawn().unwrap();
        let said = lines_of(child.stderr.take().unwrap());
        let mut stdout = child.stdout.take().unwrap();
        let printed = tokio::spawn(async move {
            let mut printed = Vec::new();
            let _ = stdout.read_to_end(&mut printed).await;
            printed
        });
        Running {
            child,
            said,
            heard: Vec::new(),
            printed,
        }
    }

    /// Reads what the command says until a line holds `needle`, and gives
    /// that line.
    async fn line_with(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let line = tokio::time::timeout_at(deadline, self.said.recv())
                .await
                .unwrap_or_else(|_| panic!("no line with `{needle}`:\n{}", self.heard.join("\n")))
                .unwrap_or_else(|| panic!("the command ended:\n{}", self.heard.join("\n")));
            self.heard.push(line.clone());
            if line.contains(needle) {
                return line;
            }
        }
    }

    /// Types `line` and a line break on the command's input.
    async fn types(&mut self, line: &str) {
        let input = self.child.stdin.as_mut().unwrap();
        input
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        input.flush().await.unwrap();
    }

    /// Ends the command's input, waits for the command to end, and gives
    /// how it ended.
    async fn finish(mut self) -> Ended {
        drop(self.child.stdin.take());
        let status = tokio::time::timeout(PATIENCE, self.child.wait())
            .await
            .unwrap_or_else(|_| panic!("the command did not end:\n{}", self.heard.join("\n")))
            .unwrap();
        while let Some(line) = tokio::time::timeout(PATIENCE, self.said.recv())
            .await
            .unwrap()
        {
            self.heard.push(line);
        }
        let printed = tokio::time::timeout(PATIENCE, self.printed)
            .await
            .unwrap()
            .unwrap();
        Ended {
            status,
            printed: String::from_utf8(printed).unwrap(),
            said: self.heard,
        }
    }
}

/// `tug login` with `args` on `folder`, the stand-ins alone on its `PATH`,
/// and each link its opener is given added to the file `opened`.
fn login(folder: &Folder, args: &[&str]) -> Command {
    let mut command = folder.tug_command(&[&["login"][..], args].concat());
    command
        .env("PATH", stand_ins())
        .env("TUG_TEST_OPENED", folder.path("opened"))
        // Keep browser-login tests in desktop mode on headless Linux CI.
        .env("DISPLAY", ":0");
    command
}

/// The `count`-th link the stand-in opener was given on `folder`, once it
/// has been given that many.
async fn opened(folder: &Folder, count: usize) -> String {
    let file = folder.path("opened");
    let deadline = Instant::now() + PATIENCE;
    loop {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        // A line is whole once its line break is written.
        let whole: Vec<&str> = text
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .collect();
        if let Some(line) = whole.get(count - 1) {
            return line.trim_end().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the opener was given {} links",
            whole.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// What `tug login` says on standard error when it opens the browser and
/// prints `link`, then its answer comes, with `between` said before the
/// answer.
fn said_by_login(link: &str, between: &[&str]) -> Vec<String> {
    let mut said: Vec<String> = OPENING.iter().map(|line| (*line).to_owned()).collect();
    said.push(format!("  {link}"));
    said.push(String::new());
    said.extend(between.iter().map(|line| (*line).to_owned()));
    said.push(EXCHANGING.to_owned());
    said
}

/// The link `tug login` printed, from the line it said it on.
fn link_in(line: &str) -> String {
    line.trim().to_owned()
}

/// `tug login`, answered by the browser's return: the stand-in opener is
/// given the link, the fake approves it as its account `name`, and the
/// test visits the sign-in's listener as the browser would. `opens` is how
/// many links the opener had been given before.
async fn login_by_the_browser(bed: &Bed, name: &str, opens: usize) -> Ended {
    let mut running = Running::start(login(&bed.folder, &[]), false);
    let printed = link_in(&running.line_with("  http").await);
    let link = opened(&bed.folder, opens + 1).await;
    // The link printed works from any device; the one opened brings the
    // browser back to this machine.
    assert_ne!(printed, link);
    let approved = bed.fake.authorize(&name.into(), &link).unwrap();
    let back = approved.callback_url();
    assert!(back.starts_with("http://localhost:"), "{back}");
    assert_eq!(visit(&back).await, 302);
    let ended = running.finish().await;
    assert_eq!(ended.said, said_by_login(&printed, &[]));
    ended
}

/// `tug login` with `args`, answered by a pasted code: the fake approves
/// the printed link as its account `name`, and the code its page would
/// show is typed on the command's input, after an empty line, which is no
/// paste, and a code from another sign-in, which the server refuses in its
/// own words.
async fn login_by_a_paste(bed: &Bed, name: &str, args: &[&str]) -> Ended {
    let mut running = Running::start(login(&bed.folder, args), true);
    let printed = link_in(&running.line_with("  http").await);
    let approved = bed.fake.authorize(&name.into(), &printed).unwrap();
    running.types("").await;
    running
        .types("made-up-code#a-state-of-another-sign-in")
        .await;
    let refused = running.line_with("OAuth state mismatch").await;
    running.types(&approved.pasted_code()).await;
    let ended = running.finish().await;
    assert_eq!(ended.said, said_by_login(&printed, &[&refused]));
    ended
}

/// The account lines `tug login` prints for an account named `name` with
/// Claude Max, `added` or updated.
fn signed_in_lines(name: &str, added: bool) -> String {
    let done = if added { "Added" } else { "Updated" };
    format!("Detected a Claude Max account.\n{done} account \"{name}\".\n")
}

/// How many refreshes reached the fake's token endpoint for `account`.
fn refreshes(bed: &Bed, account: &str) -> usize {
    let id = AccountId::new(account);
    bed.fake
        .requests()
        .iter()
        .filter(|request| request.path == TOKEN_PATH && request.account.as_ref() == Some(&id))
        .filter(|request| {
            let body = request.json();
            let grant = body
                .as_ref()
                .and_then(|body| body.get("grant_type")?.as_str());
            grant == Some("refresh_token")
        })
        .count()
}

// -------------------------------------------------------------- tug login

/// Verifies browser-callback `tug login` end to end: opens the stand-in
/// browser on the loopback link, prints the remote link, completes the
/// callback against the sign-in listener, prints the detected plan and added
/// account, persists credentials, and serves a proxied request on the new
/// account.
#[tokio::test]
async fn tug_login_signs_in_by_the_browsers_return_and_the_account_serves_a_request() {
    stand_ins();
    let bed = Bed::new(&["c"], &[], "").await;
    bed.fake.set_profile(&"c".into(), profile_of("c")).unwrap();
    let (_served, at) = bed.start().await;

    let ended = login_by_the_browser(&bed, "c", 0).await;

    assert_eq!(ended.status.code(), Some(0), "{:?}", ended.said);
    assert_eq!(ended.printed, signed_in_lines("c@example.com", true));
    let accounts = listed(&at.client()).await;
    let [account] = accounts.values().collect::<Vec<_>>()[..] else {
        panic!("{accounts:?}");
    };
    assert_eq!(account.name.as_str(), "c@example.com");
    assert_eq!(account.source, Some(Source::Login));
    assert_eq!(account.plan.max, Some(true));
    let tokens = bed.fake.tokens(&"c".into()).unwrap();
    assert!(bed.credentials().contains(&tokens.refresh));
    assert_eq!(ask(at.proxy, "", &session(1), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("c")));
    let sent = bed.fake.requests();
    let last = sent
        .iter()
        .rev()
        .find(|request| request.path.starts_with("/v1/messages"));
    let bearer = format!("Bearer {}", tokens.access);
    assert_eq!(
        last.and_then(|request| request.header("authorization")),
        Some(bearer.as_str())
    );
}

/// Verifies non-TTY pasted-code `tug login`: reads each stdin line as a pasted
/// code, skips blank lines, reports mismatched codes while continuing to wait,
/// and signs in the account once the matching code arrives.
#[tokio::test]
async fn tug_login_signs_in_by_a_pasted_code_and_the_account_serves_a_request() {
    stand_ins();
    let bed = Bed::new(&["c"], &[], "").await;
    bed.fake.set_profile(&"c".into(), profile_of("c")).unwrap();
    let (_served, at) = bed.start().await;

    let ended = login_by_a_paste(&bed, "c", &[]).await;

    assert_eq!(ended.status.code(), Some(0), "{:?}", ended.said);
    assert_eq!(ended.printed, signed_in_lines("c@example.com", true));
    assert!(opened(&bed.folder, 1).await.contains("redirect_uri=http"));
    let accounts = listed(&at.client()).await;
    let names: Vec<&str> = accounts
        .values()
        .map(|account| account.name.as_str())
        .collect();
    assert_eq!(names, ["c@example.com"]);
    assert_eq!(ask(at.proxy, "", &session(1), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("c")));
}

/// Verifies that a second `tug login` for an existing account matches it by
/// identity, rotates its tokens in place while keeping its ID and name, clears
/// `refresh_rejected`, prints `Updated account`, removes the spent tokens from
/// `credentials.json`, and restores traffic.
#[tokio::test]
async fn a_second_tug_login_replaces_an_accounts_tokens_and_ends_its_error() {
    stand_ins();
    let bed = Bed::new(&["c"], &[], "").await;
    let c = AccountId::new("c");
    bed.fake.set_profile(&c, profile_of("c")).unwrap();
    let (_served, at) = bed.start().await;
    let client = at.client();
    let first = login_by_a_paste(&bed, "c", &[]).await;
    assert_eq!(first.status.code(), Some(0), "{:?}", first.said);
    let id = *listed(&client).await.keys().next().unwrap();
    let spent = bed.fake.tokens(&c).unwrap();
    bed.fake.revoke_access_token(&c).unwrap();
    bed.fake.script_token(&c, TokenReply::Refused).unwrap();
    assert_ne!(ask(at.proxy, "", &session(1), MODEL).await, 200);
    let broken = listed(&client).await;
    let AccountState::Error { code, remedy, .. } = &broken[&id].state else {
        panic!("not in error: {:?}", broken[&id].state);
    };
    assert_eq!(code.as_str(), "refresh_rejected");
    assert_eq!(
        remedy.as_ref().map(|remedy| remedy.as_str()),
        Some("tug login")
    );

    let second = login_by_the_browser(&bed, "c", 1).await;

    assert_eq!(second.status.code(), Some(0), "{:?}", second.said);
    assert_eq!(second.printed, signed_in_lines("c@example.com", false));
    let accounts = listed(&client).await;
    assert_eq!(accounts.keys().copied().collect::<Vec<_>>(), [id]);
    assert_eq!(accounts[&id].name.as_str(), "c@example.com");
    assert_eq!(accounts[&id].state, AccountState::Ok);
    let new = bed.fake.tokens(&c).unwrap();
    let file = bed.credentials();
    assert!(file.contains(&new.access) && file.contains(&new.refresh));
    assert!(
        !file.contains(&spent.refresh),
        "the spent login is still on file"
    );
    assert_eq!(ask(at.proxy, "", &session(2), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(c));
}

/// Verifies `--name` fallback when the profile endpoint fails with `503`:
/// `tug login --name work` updates existing account `work` with the new
/// tokens, warns that identity could not be verified, omits plan output, and
/// preserves the account ID and prior identity while replacing stored tokens.
#[tokio::test]
async fn tug_login_with_the_name_of_an_account_takes_it_over_when_the_profile_cannot_be_read() {
    stand_ins();
    let bed = Bed::new(&["c", "d"], &[], "").await;
    for name in ["c", "d"] {
        bed.fake
            .set_profile(&name.into(), profile_of(name))
            .unwrap();
    }
    let (_served, at) = bed.start().await;
    let client = at.client();
    let first = login_by_a_paste(&bed, "c", &["--name", "work"]).await;
    assert_eq!(first.status.code(), Some(0), "{:?}", first.said);
    assert_eq!(first.printed, signed_in_lines("work", true));
    let before = listed(&client).await;
    let [(&id, account)] = before.iter().collect::<Vec<_>>()[..] else {
        panic!("{before:?}");
    };
    let c = bed.fake.tokens(&"c".into()).unwrap();

    bed.fake
        .script_profile(&"d".into(), ProfileReply::ServerError { status: 503 })
        .unwrap();
    let mut running = Running::start(login(&bed.folder, &["--name", "work"]), true);
    let printed = link_in(&running.line_with("  http").await);
    let approved = bed.fake.authorize(&"d".into(), &printed).unwrap();
    running.types(&approved.pasted_code()).await;
    let ended = running.finish().await;

    assert_eq!(ended.status.code(), Some(0), "{:?}", ended.said);
    assert_eq!(ended.printed, "Updated account \"work\".\n");
    let warning = "tug: warning: updated \"work\" without reading the account's profile \
                   (HTTP 503: {}). Tug could not check whose login this is.";
    let mut said = said_by_login(&printed, &[]);
    said.push(warning.to_owned());
    assert_eq!(ended.said, said);
    let after = listed(&client).await;
    assert_eq!(after.keys().copied().collect::<Vec<_>>(), [id]);
    assert_eq!(after[&id].name.as_str(), "work");
    assert_eq!(after[&id].identity, account.identity);
    let d = bed.fake.tokens(&"d".into()).unwrap();
    let file: serde_json::Value = serde_json::from_str(&bed.credentials()).unwrap();
    let on_file = &file["accounts"][id.to_string()];
    assert_eq!(on_file["access_token"], d.access.as_str());
    assert_eq!(on_file["refresh_token"], d.refresh.as_str());
    let body = &on_file["body"]["value"];
    assert_eq!(body["account_uuid"], "account-c");
    assert_eq!(body["email"], "c@example.com");
    assert!(
        !bed.credentials().contains(&c.refresh),
        "c's login is still on file"
    );
}

// ----------------------------------------------------- tug import claude-code

/// Claude Code's stored login holding `tokens`, its access token expiring at
/// `expires_at`: under `claudeAiOauth` when `nested`, as Claude Code writes it,
/// and flat otherwise.
fn stored(tokens: &Tokens, expires_at: i64, nested: bool) -> String {
    let login = json!({
        "accessToken": tokens.access,
        "refreshToken": tokens.refresh,
        "expiresAt": expires_at,
        "subscriptionType": "max",
    });
    if nested {
        json!({ "claudeAiOauth": login }).to_string()
    } else {
        login.to_string()
    }
}

/// Checks `text` line by line against `expected`. A `*` in an expected line
/// stands for text that depends on the time: the line must start with what
/// is before it and end with what is after it.
fn assert_lines(text: &str, expected: &[&str]) {
    let lines: Vec<&str> = text.lines().collect();
    let shown = || format!("the text:\n{text}\nexpected:\n{}", expected.join("\n"));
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

/// Warning lines printed when an imported login is still shared with Claude
/// Code.
const SHARED: [&str; 2] = [
    "Tug and Claude Code now share this login. The first of them to renew it signs the other out.",
    "Tug renews it in about *. To stop sharing, sign one of them in again: tug login, or claude /login",
];
/// What an import that had to renew the login prints instead.
const SIGNED_OUT: [&str; 2] = [
    "The login had expired, and Tug renewed it to read the account. Claude Code is signed out now.",
    "Sign Claude Code in again: claude /login",
];

/// Verifies `tug import claude-code` across all three input modes: `--from`
/// with tilde expansion, `--json` on stdin with an expired token that triggers
/// renewal, and default discovery (Keychain stand-in taking precedence over
/// `~/.claude/.credentials.json` on macOS, file fallback elsewhere). Every
/// imported account is recorded with source `import`.
#[tokio::test]
async fn tug_import_takes_a_login_from_a_file_and_from_a_stand_in_for_the_keychain() {
    let keychain = format!("keychain_binary = {:?}\n", stand_ins().join("security"));
    let names = ["f", "j", "k", "s"];
    let bed = Bed::new(&names, &[], &keychain).await;
    for name in names {
        bed.fake
            .set_profile(&name.into(), profile_of(name))
            .unwrap();
    }
    let (_served, at) = bed.start().await;
    let lookups = bed.folder.path("lookups");
    let import = |extra: &[&str]| {
        let mut command = bed
            .folder
            .tug_command(&[&["import", "claude-code"][..], extra].concat());
        command.env("USER", "ada").env("TUG_TEST_LOOKUPS", &lookups);
        command
    };
    let tokens = |name: &str| bed.fake.tokens(&name.into()).unwrap();

    let f = tokens("f");
    let exported = bed.folder.path("home").join("exported.json");
    std::fs::write(&exported, stored(&f, now() + HOUR, true)).unwrap();
    let from_file = finished(import(&["--from", "~/exported.json"]), b"").await;
    let said = String::from_utf8_lossy(&from_file.stderr).into_owned();
    assert_eq!(from_file.status.code(), Some(0), "{said}");
    assert_eq!(said, "");
    let printed = String::from_utf8(from_file.stdout).unwrap();
    assert_lines(
        &printed,
        &[
            &[
                "Detected a Claude Max account.",
                "Added account \"f@example.com\".",
            ][..],
            &SHARED,
        ]
        .concat(),
    );
    assert_eq!(refreshes(&bed, "f"), 0);

    let j = tokens("j");
    let document = stored(&j, now() - MINUTE, false);
    let from_input = finished(import(&["--json"]), document.as_bytes()).await;
    let said = String::from_utf8_lossy(&from_input.stderr).into_owned();
    assert_eq!(from_input.status.code(), Some(0), "{said}");
    let printed = String::from_utf8(from_input.stdout).unwrap();
    assert_lines(
        &printed,
        &[
            &[
                "Detected a Claude Max account.",
                "Added account \"j@example.com\".",
            ][..],
            &SIGNED_OUT,
        ]
        .concat(),
    );
    assert_eq!(refreshes(&bed, "j"), 1);
    let renewed = tokens("j");
    assert_ne!(renewed.refresh, j.refresh);
    assert!(bed.credentials().contains(&renewed.refresh));

    let (k, s) = (tokens("k"), tokens("s"));
    let claude = bed.folder.path("home").join(".claude");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        stored(&s, now() + HOUR, true),
    )
    .unwrap();
    let mut command = import(&[]);
    command.env("TUG_TEST_KEYCHAIN", stored(&k, now() + HOUR, true));
    let from_store = finished(command, b"").await;
    let said = String::from_utf8_lossy(&from_store.stderr).into_owned();
    assert_eq!(from_store.status.code(), Some(0), "{said}");
    let (found, asked) = if cfg!(target_os = "macos") {
        (
            "k",
            vec!["find-generic-password -s Claude Code-credentials -a ada -w"],
        )
    } else {
        ("s", vec![])
    };
    let printed = String::from_utf8(from_store.stdout).unwrap();
    let added = format!("Added account \"{found}@example.com\".");
    assert_lines(
        &printed,
        &[
            &["Detected a Claude Max account.", added.as_str()][..],
            &SHARED,
        ]
        .concat(),
    );
    let looked = std::fs::read_to_string(&lookups).unwrap_or_default();
    assert_eq!(looked.lines().collect::<Vec<_>>(), asked);

    let accounts = listed(&at.client()).await;
    let imported: Vec<(&str, Option<Source>)> = accounts
        .values()
        .map(|account| (account.name.as_str(), account.source))
        .collect();
    let wanted = format!("{found}@example.com");
    assert_eq!(
        imported,
        [
            ("f@example.com", Some(Source::Import)),
            ("j@example.com", Some(Source::Import)),
            (wanted.as_str(), Some(Source::Import)),
        ]
    );
    assert_eq!(ask(at.proxy, "", &session(1), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("f")));
}

/// Verifies graceful `SIGTERM` waits for an in-flight import token renewal to
/// finish and persist. Once the renewal request leaves for the provider,
/// shutdown lets the response arrive and writes the rotated token pair to
/// `credentials.json` before exiting so the next startup serves cleanly.
#[tokio::test]
async fn a_stop_during_an_imports_renewal_still_puts_the_renewed_login_on_file() {
    stand_ins();
    let bed = Bed::new(&["c"], &[], "").await;
    let c = AccountId::new("c");
    bed.fake.set_profile(&c, profile_of("c")).unwrap();
    let gate = Gate::new();
    bed.fake.hold_token(&c, &gate).unwrap();
    let (mut served, at) = bed.start().await;
    let given = bed.fake.tokens(&c).unwrap();
    let new = NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Credential {
            credential: NewCredential {
                access_token: Secret::new(given.access.clone()),
                refresh_token: Some(Secret::new(given.refresh.clone())),
                expires_at: Timestamp::from_unix_millis(now() - MINUTE).unwrap(),
                refresh_expires_at: None,
            },
            identity: None,
        },
        routing: None,
    };
    at.client().start_sign_in(&new).await.unwrap();
    served
        .until("the renewal at the gate", || async {
            (gate.held() == 1).then_some(())
        })
        .await;
    let renewed = bed.fake.tokens(&c).unwrap();
    assert_ne!(
        renewed.refresh, given.refresh,
        "the fake rotated the tokens"
    );

    served.signal(Signal::SIGTERM);
    served.line_with("stopping").await;
    gate.open();
    let (status, log) = served.exit().await;

    assert_eq!(status.code(), Some(0), "{log}");
    let file = bed.credentials();
    assert!(
        file.contains(&renewed.access) && file.contains(&renewed.refresh),
        "the renewed login is not on file:\n{log}"
    );
    assert!(!file.contains(&given.refresh), "the spent login is on file");
    let (_served, again) = bed.start().await;
    let accounts = listed(&again.client()).await;
    let [account] = accounts.values().collect::<Vec<_>>()[..] else {
        panic!("{accounts:?}");
    };
    assert_eq!(account.name.as_str(), "c@example.com");
    assert_eq!(account.source, Some(Source::Import));
    assert_eq!(account.state, AccountState::Ok);
    assert_eq!(ask(again.proxy, "", &session(1), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(c));
    assert_eq!(refreshes(&bed, "c"), 1, "only the import renewed the login");
}

/// A `security` that waits, as one waits on a Keychain dialog nobody answers,
/// outlived an import killed with `SIGKILL`, which no handler sees. The lookup
/// ends with the command however it ends. The Keychain is asked on a Mac alone.
#[tokio::test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "the Keychain is asked on a Mac alone"
)]
async fn a_keychain_lookup_ends_with_the_import_also_when_the_import_is_killed() {
    let keychain = format!("keychain_binary = {:?}\n", stand_ins().join("security"));
    let bed = Bed::new(&["k"], &[], &keychain).await;
    let (_served, _at) = bed.start().await;
    let waits = bed.folder.path("security.pid");
    let mut command = bed.folder.tug_command(&["import", "claude-code"]);
    command.env("USER", "ada").env("TUG_TEST_WAITS", &waits);
    let mut import = command.spawn().unwrap();
    let lookup = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(pid) = std::fs::read_to_string(&waits)
                .ok()
                .and_then(|pid| pid.parse::<i32>().ok())
            {
                return nix::unistd::Pid::from_raw(pid);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the lookup did not start");
    // Ends the stand-in should the test fail, so that nothing outlives it.
    let mut ends = Ends(Some(lookup));

    import.start_kill().unwrap();
    let status = import.wait().await.unwrap();
    assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));

    let ended = tokio::time::timeout(PATIENCE, async {
        while nix::sys::signal::kill(lookup, None).is_ok() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "the lookup outlived the import");
    // It is gone, and its ID may be another process's now.
    ends.0 = None;
}

/// Regression test for F-21: placing a fake `security` binary on `PATH`
/// without configuring `test.keychain_binary` is completely ignored. On macOS
/// the command runs under a sandbox that denies `/usr/bin/security` (so the
/// owner's real Keychain is never touched) while allowing the `PATH` stand-in;
/// `tug import` skips the `PATH` stand-in and falls back to the stored file.
#[tokio::test]
async fn tug_import_ignores_a_security_binary_on_path_without_test_keychain_binary() {
    stand_ins();
    let names = ["k", "s"];
    let bed = Bed::new(&names, &[], "").await;
    for name in names {
        bed.fake
            .set_profile(&name.into(), profile_of(name))
            .unwrap();
    }
    let (_served, at) = bed.start().await;
    let (k, s) = (
        bed.fake.tokens(&"k".into()).unwrap(),
        bed.fake.tokens(&"s".into()).unwrap(),
    );
    let claude = bed.folder.path("home").join(".claude");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        stored(&s, now() + HOUR, true),
    )
    .unwrap();
    let lookups = bed.folder.path("lookups");

    let mut command = if cfg!(target_os = "macos") {
        let profile = bed.folder.path("no-security.sb");
        std::fs::write(
            &profile,
            "(version 1)\n(allow default)\n(deny process-exec (literal \"/usr/bin/security\"))\n",
        )
        .unwrap();
        let mut command = Command::new(program::SANDBOX_EXEC);
        command
            .arg("-f")
            .arg(&profile)
            .arg(program::TUG)
            .args(["import", "claude-code"])
            .env_clear()
            .envs(bed.folder.vars())
            .current_dir(bed.folder.path("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    } else {
        bed.folder.tug_command(&["import", "claude-code"])
    };
    command
        .env("PATH", stand_ins())
        .env("USER", "ada")
        .env("TUG_TEST_LOOKUPS", &lookups)
        .env("TUG_TEST_KEYCHAIN", stored(&k, now() + HOUR, true));

    let output = finished(command, b"").await;
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{said}");
    let printed = String::from_utf8(output.stdout).unwrap();
    assert_lines(
        &printed,
        &[
            &[
                "Detected a Claude Max account.",
                "Added account \"s@example.com\".",
            ][..],
            &SHARED,
        ]
        .concat(),
    );
    assert!(
        !lookups.exists(),
        "the PATH stand-in for security was executed"
    );
    let accounts = listed(&at.client()).await;
    let imported: Vec<&str> = accounts
        .values()
        .map(|account| account.name.as_str())
        .collect();
    assert_eq!(imported, ["s@example.com"]);
}

/// A process that is ended when this is dropped, unless it was let go.
struct Ends(Option<nix::unistd::Pid>);

impl Drop for Ends {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = nix::sys::signal::kill(pid, Signal::SIGKILL);
        }
    }
}
