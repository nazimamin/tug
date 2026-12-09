//! Tests for `tug accounts` and `tug sessions` listing output.

use tug_cli::Exit;
use tug_protocol::{
    AccountList, AccountRef, DecisionAnswer, LastDecision, PassedOver, Session, SessionList,
};

use crate::fake::Replies;
use crate::replies::{
    ALT, MINUTE, SPARE, WORK, account_list, accounts, at, code, no_sessions, reference, sessions,
    text,
};
use crate::snapshot::snapshot;
use crate::support::World;

#[tokio::test]
async fn accounts_is_the_snapshot() {
    let world = World::new();
    let fake = world.serve(Replies::new().json("GET /v1/accounts", &account_list()));
    for args in [&["accounts"][..], &["accounts", "list"]] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(ran.err, [""; 0]);
        snapshot("accounts.txt", &ran.out);
    }
    let ran = world.run(&["accounts", "--json"]).await;
    snapshot("accounts.json", &ran.out);
    let printed: AccountList = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(printed, account_list());
    // The command reads the server and nothing else.
    assert_eq!(fake.sent().routes, ["GET /v1/accounts"; 3]);

    // An empty pool says how to add an account.
    let world = World::new();
    let empty = AccountList {
        accounts: Vec::new(),
        last_event: text("7f3a09c2:1"),
    };
    let _fake = world.serve(Replies::new().json("GET /v1/accounts", &empty));
    let ran = world.run(&["accounts"]).await;
    assert_eq!(
        ran.out,
        "No accounts.\nAdd one with: tug login, or tug import claude-code\n"
    );

    // An account named by its email address has no `Email` line.
    let world = World::new();
    let mut named = account_list();
    named.accounts.truncate(1);
    named.accounts[0].name = text("ada@example.com");
    let _fake = world.serve(Replies::new().json("GET /v1/accounts", &named));
    let ran = world.run(&["accounts"]).await;
    assert_eq!(
        ran.out,
        "> ada@example.com (Claude Max, login)  prio 0\n       Org:   Acme\n       ID:    \
         1795858200001\n"
    );
}

#[tokio::test]
async fn accounts_verbose_is_the_snapshot() {
    let world = World::new();
    let _fake = world.serve(Replies::new().json("GET /v1/accounts", &account_list()));
    for args in [&["accounts", "-v"][..], &["accounts", "list", "--verbose"]] {
        let ran = world.run(args).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        snapshot("accounts-verbose.txt", &ran.out);
    }
}

#[tokio::test]
async fn sessions_is_the_snapshot() {
    // The screen reads the accounts too, for their order of preference; the
    // JSON is the one reply.
    let world = World::new();
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/sessions", &sessions()),
    );
    let ran = world.run(&["sessions"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions.txt", &ran.out);
    let ran = world.run(&["sessions", "--json"]).await;
    snapshot("sessions.json", &ran.out);
    assert_eq!(
        fake.sent().routes,
        ["GET /v1/accounts", "GET /v1/sessions", "GET /v1/sessions"]
    );

    // `--account` names an account as every command does, and the server
    // keeps the sessions with a model on it.
    let world = World::new();
    let on_work = format!("GET /v1/sessions?account={WORK}");
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &account_list())
            .json(&on_work, &sessions()),
    );
    let ran = world
        .run(&["sessions", "--account", "ADA@example.com"])
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    snapshot("sessions.txt", &ran.out);
    assert_eq!(fake.sent().routes, ["GET /v1/accounts".to_owned(), on_work]);
}

/// Three-account fixture in priority order: `work` (current), `alt`, and `spare`.
fn three() -> AccountList {
    let mut list = accounts();
    let mut spare = account_list().accounts[1].clone();
    spare.priority = 5;
    list.accounts.push(spare);
    list
}

/// A session whose last decision served on `served`, `how`, with each of
/// `passed` passed over by its ID, `why` and reason.
fn decided(served: (u64, &str), how: &str, passed: &[(u64, &str, &str, Option<&str>)]) -> Session {
    let mut session = sessions().sessions[1].clone();
    session.last_decision = Some(LastDecision {
        at: session.last_seen,
        answer: DecisionAnswer::Serve {
            account: reference(served.0, served.1),
            how: code(how),
        },
        passed_over: passed
            .iter()
            .map(|(id, name, why, reason)| PassedOver {
                account: reference(*id, name),
                why: code(why),
                reason: reason.map(code),
            })
            .collect(),
    });
    session
}

#[tokio::test]
async fn a_decision_that_served_names_only_the_accounts_the_pool_would_have_preferred() {
    // After a served decision, parentheses name only accounts the pool would
    // have preferred and could not use: the current account, higher-priority
    // accounts, and any account the request failed on. Eligible accounts ranked
    // lower are omitted. After a refusal, every passed-over account is named.
    let cases = [
        (
            decided(
                (WORK, "work"),
                "current",
                &[
                    (ALT, "alt", "ranked", None),
                    (SPARE, "spare", "cannot", Some("disabled")),
                ],
            ),
            "served on work, the current account",
        ),
        (
            decided(
                (ALT, "alt"),
                "diverted",
                &[
                    (WORK, "work", "cannot", Some("quota")),
                    (SPARE, "spare", "cannot", Some("disabled")),
                ],
            ),
            "served on alt, around the current account (work: at its switch threshold)",
        ),
        (
            decided(
                (SPARE, "spare"),
                "moved",
                &[
                    (WORK, "work", "tried", None),
                    (ALT, "alt", "cannot", Some("error")),
                ],
            ),
            "served on spare, the pool moved to it (work: failed this request, alt: in error)",
        ),
        (
            decided(
                (ALT, "alt"),
                "moved",
                &[
                    (SPARE, "spare", "tried", None),
                    (9, "gone", "cannot", Some("quota")),
                ],
            ),
            "served on alt, the pool moved to it (spare: failed this request)",
        ),
    ];
    for (session, last) in cases {
        let list = SessionList {
            sessions: vec![session],
            last_event: text("7f3a09c2:4812"),
        };
        let world = World::new();
        let _fake = world.serve(
            Replies::new()
                .json("GET /v1/accounts", &three())
                .json("GET /v1/sessions", &list),
        );
        let ran = world.run(&["sessions"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        let shown = ran.out.lines().last().unwrap();
        assert_eq!(shown, format!("  Last     {last}"));
        // The JSON keeps the whole list.
        let ran = world.run(&["sessions", "--json"]).await;
        let printed: SessionList = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(printed, list);
    }
}

#[tokio::test]
async fn a_held_request_reads_as_a_span_as_every_other_time_on_the_screens() {
    // A wait read `waiting until 2026-11-28T09:34.000Z`, the one time on any
    // screen that was no span. A wait still ahead reads how long is left, and
    // one that is over how long ago it ended.
    for (until, last) in [
        (
            at(4 * MINUTE),
            "waiting 4m (work: at its switch threshold, alt: in error)",
        ),
        (
            at(-2 * MINUTE),
            "waited until 2m ago (work: at its switch threshold, alt: in error)",
        ),
    ] {
        let mut list = sessions();
        let Some(decision) = &mut list.sessions[1].last_decision else {
            panic!("the second session has a decision");
        };
        decision.answer = DecisionAnswer::Wait {
            until,
            wait: code("hold"),
        };
        let world = World::new();
        let _fake = world.serve(
            Replies::new()
                .json("GET /v1/accounts", &accounts())
                .json("GET /v1/sessions", &list),
        );
        let ran = world.run(&["sessions"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        assert_eq!(
            ran.out.lines().last().unwrap(),
            format!("  Last     {last}")
        );
    }
}

#[tokio::test]
async fn no_sessions_is_one_line() {
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/sessions", &no_sessions()),
    );
    let ran = world.run(&["sessions"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(ran.out, "No session has sent a request in the last hour.\n");
}

#[tokio::test]
async fn an_account_since_removed_is_named_so() {
    // A session still names an account the pool no longer has, by its ID and no
    // name.
    let mut list = sessions();
    let session = &mut list.sessions[0];
    session.models[0].account = Some(AccountRef { id: 9, name: None });
    if let Some(LastDecision {
        answer: DecisionAnswer::Serve { account, .. },
        ..
    }) = &mut session.last_decision
    {
        account.name = None;
    }
    let world = World::new();
    let _fake = world.serve(
        Replies::new()
            .json("GET /v1/accounts", &accounts())
            .json("GET /v1/sessions", &list),
    );
    let ran = world.run(&["sessions"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(
        ran.out
            .contains("  Models   claude-opus-5-5 on an account since removed (in"),
        "{}",
        ran.out
    );
    assert!(
        ran.out
            .contains("  Last     served on an account since removed, the current account\n"),
        "{}",
        ran.out
    );
    let ran = world.run(&["sessions", "--json"]).await;
    let printed: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(
        printed["sessions"][0]["models"][0]["account"],
        serde_json::json!({"id": 9, "name": null})
    );
}
