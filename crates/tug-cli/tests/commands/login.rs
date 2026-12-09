//! Tests for `tug login` against an in-process stub server and a fake browser
//! opener script on `PATH`.
//!
//! Because sign-in status is polled every 250 ms and the browser opener runs
//! detached, these tests execute in real time and finish within a few polls.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tempfile::TempDir;
use tug_cli::Exit;
use tug_protocol::{
    Account, ErrorCode, NewSignIn, PastedCode, Secret, SignIn, SignInFailure, SignInMethod,
    SignInOutcome, SignInStarted, SignInState, SignInStep,
};

use crate::fake::{Answer, Replies};
use crate::replies::{MINUTE, at, text, work};
use crate::snapshot::snapshot;
use crate::support::{Streams, World, keyboard, until};

/// The sign-in the server starts.
pub const ID: u64 = 7;
/// The link that works from any device. Made up, on a name that is no host.
const LINK: &str = "https://sign-in.example/oauth/authorize?code=true&client_id=made-up&response_type=code&redirect_uri=https%3A%2F%2Fsign-in.example%2Fcode&state=made-up-state";
/// The link for a browser on this machine, which comes back to the listener.
const BROWSER_LINK: &str = "https://sign-in.example/oauth/authorize?code=true&client_id=made-up&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback&state=made-up-state";
const PROMPT: &str = "Paste the code here, or wait for the browser: ";
/// The refusal of a pasted sign-in link (`PasteRefusal::AuthorizeLink`).
const LINK_PASTED: &str = "That is the sign-in link itself. Open it in a browser, sign in, and paste the code the page shows";

/// A stand-in for `open` and `xdg-open`: it writes each argument it got
/// where `TUG_TEST_OUT` says, and exits as `TUG_TEST_OPENER_EXIT` says.
const OPENER: &str = r#"#!/bin/sh
printf '%s\n' "$@" >> "$TUG_TEST_OUT/opened"
exit "${TUG_TEST_OPENER_EXIT:-0}"
"#;

/// The folder that holds the opener under both its names, made once for
/// the whole binary: a file written while another test forks can be held
/// open for writing in the fork, and running it then fails.
fn openers() -> &'static Path {
    static BIN: OnceLock<TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let folder = tempfile::tempdir().unwrap();
        for name in ["open", "xdg-open"] {
            let script = folder.path().join(name);
            fs::write(&script, OPENER).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        folder
    })
    .path()
}

/// The opener's name on this system, as the command names it.
fn opener_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    }
}

pub const START: &str = "POST /v1/logins";

pub fn poll() -> String {
    format!("GET /v1/logins/{ID}")
}

fn code() -> String {
    format!("POST /v1/logins/{ID}/code")
}

fn cancel() -> String {
    format!("DELETE /v1/logins/{ID}")
}

pub fn sign_in(state: SignInState) -> SignIn {
    SignIn {
        id: ID,
        renewed: false,
        state,
    }
}

pub fn waiting() -> SignIn {
    sign_in(SignInState::Waiting {
        gives_up_at: at(2 * MINUTE),
    })
}

pub fn finishing(step: SignInStep) -> SignIn {
    sign_in(SignInState::Finishing { step })
}

/// The account of every sign-in here: `work` of the other examples, named
/// by its email address as a sign-in with no name names it.
pub fn account() -> Account {
    Account {
        name: text("ada@example.com"),
        ..work()
    }
}

pub fn signed_in(outcome: SignInOutcome, unidentified: Option<&str>) -> SignIn {
    sign_in(SignInState::SignedIn {
        account: Box::new(account()),
        outcome,
        unidentified: unidentified.map(text),
    })
}

pub fn failed(reason: SignInFailure, detail: Option<&str>) -> SignIn {
    sign_in(SignInState::Failed {
        reason,
        detail: detail.map(text),
    })
}

fn started(browser_link: &str) -> SignInStarted {
    SignInStarted {
        sign_in: waiting(),
        url: Some(Secret::new(LINK)),
        browser_url: Some(Secret::new(browser_link)),
    }
}

pub fn ok(sign_in: &SignIn) -> Answer {
    Answer::json(200, sign_in)
}

/// A world whose `PATH` holds `bin` alone, with a folder for what the
/// opener writes.
fn world_with(bin: &Path) -> (World, PathBuf) {
    let mut world = World::new();
    let out = world.home.join("out");
    fs::create_dir(&out).unwrap();
    world.set("PATH", bin.to_str().unwrap());
    world.set("TUG_TEST_OUT", out.to_str().unwrap());
    (world, out)
}

fn opened(out: &Path) -> String {
    fs::read_to_string(out.join("opened")).unwrap_or_default()
}

#[tokio::test]
async fn login_prints_the_link_opens_the_browser_and_reports_the_account() {
    // Prints the device-agnostic manual URL, launches the browser on the local
    // callback URL, and completes when the browser callback arrives first.
    for json in [false, true] {
        let (world, out) = world_with(openers());
        let fake = world.serve(
            Replies::new()
                .status(START, 201, &started(BROWSER_LINK))
                .in_turn(
                    &poll(),
                    vec![
                        ok(&waiting()),
                        ok(&finishing(SignInStep::Exchanging)),
                        ok(&finishing(SignInStep::Identifying)),
                        ok(&signed_in(SignInOutcome::Added, None)),
                    ],
                ),
        );
        let (typist, keys) = keyboard();
        let args: &[&str] = if json {
            &["login", "--json"]
        } else {
            &["login"]
        };
        let ran = world
            .run_typing(args, keys, true, &Streams::default(), false)
            .await;
        drop(typist);
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        if json {
            // The last sign-in as it came, and the same lines of progress.
            snapshot("login.json", &ran.out);
            let printed: SignIn = serde_json::from_str(&ran.out).unwrap();
            assert_eq!(printed, signed_in(SignInOutcome::Added, None));
            assert_eq!(ran.err.last().unwrap(), "Exchanging the code for tokens.");
        } else {
            snapshot("login.txt", &ran.both);
            assert_eq!(
                ran.out,
                "Detected a Claude Max account.\nAdded account \"ada@example.com\".\n"
            );
        }

        let browser = NewSignIn {
            provider: None,
            name: None,
            method: SignInMethod::Browser,
            routing: None,
        };
        {
            let sent = fake.sent();
            assert_eq!(sent.bodies::<NewSignIn>(START), [browser]);
            assert_eq!(sent.routes[0], START);
            assert!(sent.routes[1..].iter().all(|route| *route == poll()));
            assert_eq!(sent.routes.len(), 5);
        }
        // The opener got the browser's link as its one argument.
        let link = format!("{BROWSER_LINK}\n");
        assert!(until(|| opened(&out) == link).await, "{}", opened(&out));
    }
}

#[tokio::test]
async fn login_reads_a_paste_and_asks_again_after_a_refusal() {
    // A refused paste prints the server's message and re-prompts; empty lines
    // re-prompt silently until a valid paste succeeds.
    let (world, _out) = world_with(openers());
    let fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .json(&poll(), &waiting())
            .in_turn(
                &code(),
                vec![
                    Answer::problem(ErrorCode::PasteRefused, Some(LINK_PASTED)),
                    ok(&signed_in(SignInOutcome::Updated, None)),
                ],
            ),
    );
    let (typist, keys) = keyboard();
    typist.line(LINK);
    typist.line("  ");
    typist.line("made-up-code#made-up-state");
    let ran = world
        .run_typing(
            &["login", "--name", "work"],
            keys,
            true,
            &Streams::default(),
            false,
        )
        .await;
    drop(typist);
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let messages = ran.err.join("\n");
    assert_eq!(messages.matches(PROMPT).count(), 3, "{messages}");
    assert_eq!(messages.matches(LINK_PASTED).count(), 1, "{messages}");
    assert_eq!(
        ran.out,
        "Detected a Claude Max account.\nUpdated account \"ada@example.com\".\n"
    );

    let sent = fake.sent();
    let named = NewSignIn {
        provider: None,
        name: Some("work".to_owned()),
        method: SignInMethod::Browser,
        routing: None,
    };
    assert_eq!(sent.bodies::<NewSignIn>(START), [named]);
    // The blank line was not sent.
    let pasted = [LINK, "made-up-code#made-up-state"].map(|text| PastedCode {
        text: Secret::new(text),
    });
    assert_eq!(sent.bodies::<PastedCode>(&code()), pasted);
    assert!(!sent.routes.contains(&cancel()));
}

#[tokio::test]
async fn the_end_of_input_cancels_on_a_terminal_and_not_on_a_pipe() {
    // On an interactive terminal, EOF cancels the sign-in on the server.
    let (world, _out) = world_with(openers());
    let fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .json(&poll(), &waiting())
            .empty(&cancel()),
    );
    let ran = world
        .run_typing(
            &["login"],
            std::io::empty(),
            true,
            &Streams::default(),
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::FAILURE, "{ran:?}");
    assert_eq!(ran.out, "");
    assert_eq!(ran.err.last().unwrap(), "tug: the sign-in was cancelled.");
    assert!(fake.sent().routes.contains(&cancel()));

    // On a pipe, stdin reading stops without showing a prompt and the command
    // keeps waiting for the browser callback.
    let (world, _out) = world_with(openers());
    let fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .in_turn(
                &poll(),
                vec![
                    ok(&waiting()),
                    ok(&waiting()),
                    ok(&signed_in(SignInOutcome::Added, None)),
                ],
            ),
    );
    let ran = world
        .run_typing(
            &["login"],
            std::io::empty(),
            false,
            &Streams::default(),
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(!ran.both.contains(PROMPT), "{}", ran.both);
    assert!(!fake.sent().routes.contains(&cancel()));
}

#[tokio::test]
async fn a_browser_that_does_not_open_costs_one_line_and_only_an_http_link_is_opened() {
    // A browser that cannot be opened is one line, and the sign-in goes on with
    // the printed link.
    let ends_well = |browser_link: &str| {
        Replies::new()
            .status(START, 201, &started(browser_link))
            .in_turn(
                &poll(),
                vec![ok(&waiting()), ok(&signed_in(SignInOutcome::Added, None))],
            )
    };
    let failure = |why: &str| {
        format!(
            "tug: could not open a browser ({}): {why}. Open the link by hand.",
            opener_name()
        )
    };

    // No opener on the `PATH`.
    let nothing = tempfile::tempdir().unwrap();
    let (world, _out) = world_with(nothing.path());
    let _fake = world.serve(ends_well(BROWSER_LINK));
    let ran = world.run(&["login"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.err[1], failure("it is not on the PATH"));
    assert_eq!(ran.err[3], format!("  {LINK}"));

    // A link that is not http or https is never handed to the opener.
    for link in ["file:///made-up/page.html", "javascript:alert(1)"] {
        let (world, out) = world_with(openers());
        let _fake = world.serve(ends_well(link));
        let ran = world.run(&["login"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(
            ran.err[1],
            failure("the link is not an http or https link"),
            "{link}"
        );
        assert_eq!(opened(&out), "", "{link}");
    }

    // An opener that fails is seen when it ends, while the sign-in waits.
    let (mut world, _out) = world_with(openers());
    world.set("TUG_TEST_OPENER_EXIT", "3");
    let _fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .json(&poll(), &waiting())
            .json(&code(), &signed_in(SignInOutcome::Added, None)),
    );
    let (typist, keys) = keyboard();
    let streams = Streams::default();
    let line = failure("exit code 3");
    let type_after_the_failure = async {
        let seen = until(|| streams.err.text().contains(&line)).await;
        typist.line("made-up-code#made-up-state");
        seen
    };
    let (ran, seen) = tokio::join!(
        world.run_typing(&["login"], keys, false, &streams, false),
        type_after_the_failure
    );
    assert!(seen, "{ran:?}");
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.both.matches(&line).count(), 1);
}

/// How a run went wrong: the replies, the arguments, the last lines it
/// printed and its exit.
type Case = (Replies, &'static [&'static str], Vec<String>, Exit);

fn ends_as(state: SignIn) -> Replies {
    Replies::new()
        .status(START, 201, &started(BROWSER_LINK))
        .json(&poll(), &state)
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// Exhaustive table of sign-in failure cases and expected exit codes.
fn failures() -> Vec<Case> {
    use SignInFailure as Why;
    let login: &[&str] = &["login"];
    let failed_as = |why, detail, printed: &[&str], exit| {
        (ends_as(failed(why, detail)), login, lines(printed), exit)
    };
    vec![
        (
            Replies::new().problem(START, ErrorCode::Internal, None),
            login,
            lines(&[
                "tug: the server could not start a sign-in. The terminal that runs tug serve shows why.",
            ]),
            Exit::FAILURE,
        ),
        (
            Replies::new().problem(START, ErrorCode::TooManySignIns, None),
            login,
            lines(&[
                "tug: four sign-ins are under way already. Finish or cancel one, or wait two minutes.",
            ]),
            Exit::CONFLICT,
        ),
        failed_as(
            Why::TimedOut,
            None,
            &["tug: the sign-in timed out after 2 minutes. Run tug login again."],
            Exit::FAILURE,
        ),
        failed_as(
            Why::RefusedByProvider,
            Some("access_denied (the person said no)"),
            &["tug: the sign-in was refused: access_denied (the person said no)"],
            Exit::FAILURE,
        ),
        failed_as(
            Why::CodeRefused,
            Some("HTTP 400"),
            &["tug: the token endpoint did not accept the code (HTTP 400). Run tug login again."],
            Exit::FAILURE,
        ),
        failed_as(
            Why::TokenEndpointUnreachable,
            Some("no answer within 30 seconds"),
            &[
                "tug: the token endpoint could not be reached (no answer within 30 seconds). Run tug login again.",
            ],
            Exit::FAILURE,
        ),
        failed_as(
            Why::NoToken,
            None,
            &["tug: the token endpoint's answer carried no token."],
            Exit::FAILURE,
        ),
        failed_as(
            Why::TokenRejected,
            None,
            &["tug: could not identify the account: the provider rejected its token."],
            Exit::FAILURE,
        ),
        failed_as(
            Why::NotIdentified,
            Some("HTTP 500: overloaded"),
            &[
                "tug: could not identify the account (HTTP 500: overloaded).",
                "Run tug login again, or pass --name to add the account without reading its profile.",
            ],
            Exit::FAILURE,
        ),
        (
            ends_as(signed_in(
                SignInOutcome::Added,
                Some("HTTP 500: overloaded"),
            )),
            &["login", "--name", "work"],
            lines(&[
                "Exchanging the code for tokens.",
                "tug: warning: added without reading the account's profile (HTTP 500: overloaded).",
            ]),
            Exit::SUCCESS,
        ),
        failed_as(
            Why::NameTaken,
            None,
            &["tug: another account has that name. Pass --name with a name that is free."],
            Exit::CONFLICT,
        ),
        failed_as(
            Why::NotSaved,
            None,
            &["tug: the account could not be saved. The terminal that runs tug serve shows why."],
            Exit::FAILURE,
        ),
        failed_as(
            Why::Stopped,
            None,
            &["tug: the server stopped during the sign-in."],
            Exit::NOT_RUNNING,
        ),
        (
            // The server is gone after the start.
            Replies::new()
                .status(START, 201, &started(BROWSER_LINK))
                .stop_after_one(),
            login,
            lines(&["tug: the server stopped during the sign-in."]),
            Exit::NOT_RUNNING,
        ),
        (
            ends_as(sign_in(SignInState::Cancelled)),
            login,
            lines(&["tug: the sign-in was cancelled."]),
            Exit::FAILURE,
        ),
        (
            // The server restarted and forgot it.
            Replies::new()
                .status(START, 201, &started(BROWSER_LINK))
                .problem(&poll(), ErrorCode::UnknownSignIn, None),
            login,
            lines(&["tug: the server no longer knows this sign-in. Run tug login again."]),
            Exit::FAILURE,
        ),
    ]
}

#[tokio::test]
async fn each_way_a_sign_in_fails_prints_its_lines_and_its_exit() {
    let nothing = tempfile::tempdir().unwrap();
    for (replies, args, printed, exit) in failures() {
        let (world, _out) = world_with(nothing.path());
        let _fake = world.serve(replies);
        let ran = world.run(args).await;
        assert_eq!(ran.exit, exit, "{ran:?}");
        let tail = &ran.err[ran.err.len().saturating_sub(printed.len())..];
        assert_eq!(tail, printed, "{ran:?}");
        if exit != Exit::SUCCESS {
            assert_eq!(ran.out, "", "{ran:?}");
        }
    }
}

/// A sign-in that ended with the account `work` of the other examples saved
/// under `name`, `outcome`, and `unidentified` when given.
pub fn saved_as(name: &str, outcome: SignInOutcome, unidentified: Option<&str>) -> SignIn {
    sign_in(SignInState::SignedIn {
        account: Box::new(Account {
            name: text(name),
            ..work()
        }),
        outcome,
        unidentified: unidentified.map(text),
    })
}

#[tokio::test]
async fn a_sign_in_saved_without_reading_the_profile_says_what_it_did_and_shows_no_plan() {
    // Passing `--name` for an existing account when the profile cannot be read
    // updates that account, warns that ownership could not be verified, omits
    // the stale plan label, and prints no rename notice because the name matches.
    let (world, _out) = world_with(openers());
    let _fake = world.serve(ends_as(saved_as(
        "work",
        SignInOutcome::Updated,
        Some("HTTP 503: {}"),
    )));
    let ran = world.run(&["login", "--name", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Updated account \"work\".\n");
    assert_eq!(
        ran.err.last().unwrap(),
        "tug: warning: updated \"work\" without reading the account's profile (HTTP 503: {}). \
         Tug could not check whose login this is."
    );
    assert!(!ran.both.contains("in the pool already"), "{}", ran.both);
    snapshot("login-unidentified.txt", &ran.both);

    // A new account under the name given: the warning says it was added,
    // and no plan is shown either.
    let (world, _out) = world_with(openers());
    let _fake = world.serve(ends_as(saved_as(
        "work",
        SignInOutcome::Added,
        Some("HTTP 503: {}"),
    )));
    let ran = world.run(&["login", "--name", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "Added account \"work\".\n");
    assert_eq!(
        ran.err.last().unwrap(),
        "tug: warning: added without reading the account's profile (HTTP 503: {})."
    );
}

#[tokio::test]
async fn a_login_with_a_name_onto_an_account_the_pool_has_says_it_keeps_its_name() {
    // `--name` applies only to newly added accounts; an already-known account
    // retains its existing name.
    let (world, _out) = world_with(openers());
    let _fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .json(&poll(), &signed_in(SignInOutcome::Updated, None)),
    );
    let ran = world.run(&["login", "--name", "work"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        ran.out,
        "Detected a Claude Max account.\nUpdated account \"ada@example.com\".\n"
    );
    assert_eq!(
        ran.err.last().unwrap(),
        "tug: warning: the account was in the pool already as \"ada@example.com\" and keeps \
         that name; tug accounts rename changes it."
    );

    // The name the account has already: nothing to say.
    let (world, _out) = world_with(openers());
    let _fake = world.serve(
        Replies::new()
            .status(START, 201, &started(BROWSER_LINK))
            .json(&poll(), &signed_in(SignInOutcome::Updated, None)),
    );
    let ran = world.run(&["login", "--name", "ada@example.com"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.err.last().unwrap(), "Exchanging the code for tokens.");
}

#[tokio::test]
async fn long_lived_token_remote_and_interactive_menu_follow_contract() {
    // 1. `--long-lived` without `--name` exits 2 (usage) before calling server.
    let (world, _out) = world_with(openers());
    let ran = world.run(&["login", "--long-lived"]).await;
    assert_eq!(ran.exit, Exit::USAGE, "{ran:?}");
    assert!(
        ran.both.contains("--long-lived needs --name"),
        "{}",
        ran.both
    );

    // 2. `--long-lived --name ll-work` sends method=long_lived, does not open a
    // browser, and prints the inference-only confirmation.
    let (world, out) = world_with(openers());
    let mut ll_acct = account();
    ll_acct.name = text("ll-work");
    ll_acct.login.as_mut().unwrap().long_lived = true;
    ll_acct.login.as_mut().unwrap().renewable = false;
    let fake = world.serve(
        Replies::new()
            .status(
                START,
                201,
                &SignInStarted {
                    sign_in: waiting(),
                    url: Some(Secret::new(LINK)),
                    browser_url: None,
                },
            )
            .json(
                &poll(),
                &sign_in(SignInState::SignedIn {
                    account: Box::new(ll_acct.clone()),
                    outcome: SignInOutcome::Added,
                    unidentified: None,
                }),
            ),
    );
    let ran = world
        .run(&["login", "--long-lived", "--name", "ll-work"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(!out.join("opened").exists());
    assert!(
        ran.out
            .contains("A long-lived token serves inference only: saved as \"ll-work\""),
        "{}",
        ran.out
    );
    let sent: NewSignIn = fake.sent().bodies::<NewSignIn>(START).remove(0);
    assert_eq!(sent.method, SignInMethod::LongLived);
    assert_eq!(sent.name.as_deref(), Some("ll-work"));

    // 3. `--token` and `TUG_REMOTE=1` both send method=paste and open no browser.
    let (mut world, out) = world_with(openers());
    world.set("TUG_REMOTE", "1");
    let fake = world.serve(
        Replies::new()
            .status(
                START,
                201,
                &SignInStarted {
                    sign_in: waiting(),
                    url: Some(Secret::new(LINK)),
                    browser_url: None,
                },
            )
            .json(&poll(), &signed_in(SignInOutcome::Added, None)),
    );
    let ran = world.run(&["login"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(!out.join("opened").exists());
    assert!(
        ran.both.contains("This looks like a remote session"),
        "{}",
        ran.both
    );
    let sent: NewSignIn = fake.sent().bodies::<NewSignIn>(START).remove(0);
    assert_eq!(sent.method, SignInMethod::Paste);

    // 3b. In a remote session with the server offline, `tug login` reports the
    // offline error alone without printing the remote-session hint first.
    let (mut offline, _out) = world_with(openers());
    offline.set("TUG_REMOTE", "1");
    let ran = offline.run(&["login"]).await;
    assert_eq!(ran.exit, Exit::NOT_RUNNING, "{ran:?}");
    assert!(
        !ran.both.contains("This looks like a remote session"),
        "{}",
        ran.both
    );
    assert_eq!(
        ran.both,
        "tug: the server is not running.\nStart it with: tug serve\n"
    );

    // 4. Interactive TTY menu: choosing `4` prompts for a name and starts LongLived.
    let (world, out) = world_with(openers());
    let fake = world.serve(
        Replies::new()
            .status(
                START,
                201,
                &SignInStarted {
                    sign_in: waiting(),
                    url: Some(Secret::new(LINK)),
                    browser_url: None,
                },
            )
            .json(
                &poll(),
                &sign_in(SignInState::SignedIn {
                    account: Box::new(ll_acct),
                    outcome: SignInOutcome::Added,
                    unidentified: None,
                }),
            ),
    );
    let streams = Streams::default();
    let (typist, input) = keyboard();
    typist.line("4");
    typist.line("ll-work");
    let ran = world
        .run_typing(&["login"], input, true, &streams, true)
        .await;
    drop(typist);
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(!out.join("opened").exists());
    assert!(ran.both.contains("Select login method:"), "{}", ran.both);
    assert!(ran.both.contains("4. Claude long-lived"), "{}", ran.both);
    let sent: NewSignIn = fake.sent().bodies::<NewSignIn>(START).remove(0);
    assert_eq!(sent.method, SignInMethod::LongLived);
    assert_eq!(sent.name.as_deref(), Some("ll-work"));

    // 5. On a TTY stderr inside tmux, `tug login --token` emits OSC-8 hyperlink
    // and OSC-52 + tmux DCS passthrough; `--json` suppresses both.
    let (mut world, _out) = world_with(openers());
    world.set("TMUX", "/tmp/tmux-1000/default,123,0");
    let _fake = world.serve(
        Replies::new()
            .status(
                START,
                201,
                &SignInStarted {
                    sign_in: waiting(),
                    url: Some(Secret::new(LINK)),
                    browser_url: None,
                },
            )
            .json(&poll(), &signed_in(SignInOutcome::Added, None)),
    );
    let err_buf = crate::support::Buffer::default();
    let out_buf = crate::support::Buffer::default();
    let ctx = world
        .context(err_buf.clone())
        .with_messages_terminal(true)
        .with_output(out_buf.clone(), true);
    let exit = tug_cli::execute_in(world.parse(&["login", "--token"]), ctx).await;
    assert_eq!(exit, Exit::SUCCESS);
    let err_text = err_buf.text();
    assert!(err_text.contains("\x1b]8;id=tug-login;"), "{err_text:?}");
    assert!(err_text.contains("\x1b]52;c;"), "{err_text:?}");
    assert!(err_text.contains("\x1bPtmux;"), "{err_text:?}");

    let (mut world, _out) = world_with(openers());
    world.set("TMUX", "/tmp/tmux-1000/default,123,0");
    let _fake = world.serve(
        Replies::new()
            .status(
                START,
                201,
                &SignInStarted {
                    sign_in: waiting(),
                    url: Some(Secret::new(LINK)),
                    browser_url: None,
                },
            )
            .json(&poll(), &signed_in(SignInOutcome::Added, None)),
    );
    let err_json = crate::support::Buffer::default();
    let ctx = world
        .context(err_json.clone())
        .with_messages_terminal(true)
        .with_output(crate::support::Buffer::default(), true);
    let exit = tug_cli::execute_in(world.parse(&["login", "--token", "--json"]), ctx).await;
    assert_eq!(exit, Exit::SUCCESS);
    let err_text = err_json.text();
    assert!(!err_text.contains("\x1b]8;"), "{err_text:?}");
    assert!(!err_text.contains("\x1b]52;"), "{err_text:?}");
}
