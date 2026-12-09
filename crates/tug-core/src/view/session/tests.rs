//! Tests of the session list, on Tokio's paused clock with no socket. A test
//! plays the proxy as the flight's tests do.

use std::path::Path;
use std::time::Duration;

use http::StatusCode;
use serde_json::json;
use tug_domain::{
    Account, AccountSettings, Current, Family, How, NewAccount, Plan, Provider, Quota, Reason,
    Saved, Serve, Why,
};

use super::*;
use crate::flight::{After, End, Opening};
use crate::launch::{Exit, Launch};
use crate::testing::{
    Bench, DAY, HOUR, MINUTE, SECOND, START, Setup, a_week, ask, fable, fresh, id, lease, restored,
    served, session, spent, window,
};

/// A ramp that never holds a request back.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// Launch `number`, which `tug claude` started in `cwd`.
fn launch(number: u8, cwd: &str) -> Launch {
    Launch {
        id: LaunchId::from(u64::from(number)),
        token_hash: [number; 32],
        started_at: START,
        body: (1, json!({ "client": "claude-code", "cwd": cwd, "pid": 1 })),
    }
}

/// Opens `opening` from `launch`, sends it, reports a served head, ends it
/// with `usage` reported, and says which account it went to.
async fn serve(
    bench: &Bench,
    opening: Opening,
    launch: Option<u64>,
    usage: Option<&[u8]>,
) -> AccountId {
    let mut flight = bench.core.open_with(opening, launch.map(LaunchId::from));
    let sent = lease(flight.next().await);
    let account = sent.account();
    assert_eq!(flight.head(sent, served()), After::Relay);
    flight.end(End::Completed {
        status: StatusCode::OK,
        usage: usage.and_then(read_usage),
    });
    drop(flight);
    account
}

fn read_usage(json: &[u8]) -> Option<tug_providers::Usage> {
    let mut scanner = tug_providers::StreamScanner::json();
    scanner.feed(json);
    scanner.finish();
    scanner.usage()
}

/// A Fable completion in `session`.
fn ask_fable(session: &str) -> Opening {
    Opening {
        model: Some(fable()),
        ..ask(Some(session))
    }
}

/// Keeps `title` as `session`'s, as the title job would. The tests' session
/// IDs are no UUIDs, so the job itself never reads a file for them.
fn title(bench: &Bench, session: &str, title: &str) {
    bench.core.with(|state, _, now| {
        let text = Text::new(title);
        let _ = state
            .sessions
            .titled(&self::session(session), text, None, now);
    });
}

/// Account 1 is current and its Fable bucket is spent, while account 2 is
/// fresh. Session `a`, from launch 101 in `/work/site`, asks for Opus.
/// Session `b`, from launch 102 in `/work/api`, asks for Opus and then Fable,
/// which goes around account 1 to account 2.
async fn two_sessions() -> Bench {
    let fable_spent = a_week().with_fable(window(0.99, START + 3 * DAY));
    let bench = Setup::new(NO_RAMP, vec![restored(1, fable_spent, None), fresh(2)])
        .on(1)
        .launches(vec![launch(101, "/work/site"), launch(102, "/work/api")])
        .start();
    assert_eq!(serve(&bench, ask(Some("a")), Some(101), None).await, id(1));
    assert_eq!(serve(&bench, ask(Some("b")), Some(102), None).await, id(1));
    assert_eq!(serve(&bench, ask_fable("b"), Some(102), None).await, id(2));
    title(&bench, "a", "fix the login page");
    bench
}

/// A model by its ID and family, with the ID and name of the account it is
/// placed on.
type Placement<'v> = (&'v str, Family, Option<(u64, &'v str)>);

/// The models of `row`, each with the ID of the account it is placed on and
/// that account's name.
fn models(row: &SessionView) -> Vec<Placement<'_>> {
    row.models()
        .iter()
        .map(|model| {
            let account = model
                .account()
                .map(|(account, name)| (u64::from(account), name.as_str()));
            (model.model().id().as_str(), model.model().family(), account)
        })
        .collect()
}

/// Lists all live sessions with their launch working directory, title, and
/// per-model account placements. Session `b` requested both Opus and Fable,
/// with Fable diverting around account 1 to account 2.
#[tokio::test(start_paused = true)]
async fn f3_one_list_of_sessions_with_folder_title_and_account_for_each_model() {
    let bench = two_sessions().await;
    let (rows, last) = bench.core.sessions();
    assert_eq!(last, bench.core.subscribe().0);
    let ids: Vec<&str> = rows.iter().map(|row| row.id().as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    let (a, b) = (&rows[0], &rows[1]);

    assert_eq!(a.folder(), Some(Path::new("/work/site")));
    assert_eq!(a.launch(), Some(LaunchId::from(101)));
    assert_eq!(a.title().map(Text::as_str), Some("fix the login page"));
    assert_eq!(
        models(a),
        [("claude-opus-5", Family::Opus, Some((1, "account-1")))]
    );
    assert_eq!((a.requests(), a.conversations(), a.in_flight()), (1, 1, 0));
    assert!(a.is_active());

    assert_eq!(b.folder(), Some(Path::new("/work/api")));
    assert_eq!(b.title(), None);
    assert_eq!(
        models(b),
        [
            ("claude-opus-5", Family::Opus, Some((1, "account-1"))),
            ("claude-fable-5", Family::Fable, Some((2, "account-2"))),
        ]
    );
    assert_eq!((b.requests(), b.conversations()), (2, 1));
    let (_, decision) = b.last_decision().unwrap();
    let diverted = Answer::Serve(Serve {
        account: id(2),
        how: How::Diverted,
    });
    assert_eq!(decision.answer, diverted);
    assert_eq!(b.models()[1].placed_at(), Some(START));
}

/// Filters live sessions by account via [`SessionView::is_on`]: a session with
/// models placed on two accounts appears under both, and unused accounts have
/// none.
#[tokio::test(start_paused = true)]
async fn f4_for_each_account_the_sessions_on_it() {
    let bench = two_sessions().await;
    let (rows, _) = bench.core.sessions();
    let on = |account: u64| -> Vec<&str> {
        rows.iter()
            .filter(|row| row.is_on(id(account)))
            .map(|row| row.id().as_str())
            .collect()
    };
    assert_eq!(on(1), ["a", "b"]);
    assert_eq!(on(2), ["b"]);
    assert_eq!(on(3), [""; 0]);
}

/// A session captures its launch working directory on its first request and
/// retains it after the launch ends. A session that first arrived without a
/// launch stays without one even if a later request carries a launch.
#[tokio::test(start_paused = true)]
async fn a_session_keeps_its_folder_after_its_launch_ends_and_has_none_without_a_launch() {
    let mut bench = Setup::new(NO_RAMP, vec![fresh(1)])
        .launches(vec![launch(101, "/work/site"), launch(102, "/work/api")])
        .start();
    let _disk = bench.disk();
    serve(&bench, ask(Some("a")), Some(101), None).await;
    let exit = Exit {
        code: Some(0),
        signal: None,
    };
    bench
        .core
        .end_launch(LaunchId::from(101), exit)
        .await
        .unwrap();
    serve(&bench, ask(Some("a")), None, None).await;
    serve(&bench, ask(Some("b")), None, None).await;
    serve(&bench, ask(Some("b")), Some(102), None).await;
    let (rows, _) = bench.core.sessions();
    let folders: Vec<(&str, Option<&Path>, Option<LaunchId>)> = rows
        .iter()
        .map(|row| (row.id().as_str(), row.folder(), row.launch()))
        .collect();
    assert_eq!(
        folders,
        [
            (
                "a",
                Some(Path::new("/work/site")),
                Some(LaunchId::from(101))
            ),
            ("b", None, None),
        ]
    );
}

/// Sessions are sorted newest-first (breaking ties by ID), turn inactive past
/// the 2-minute active window, and are forgotten once idle for more than an
/// hour so a later request starts a fresh record.
#[tokio::test(start_paused = true)]
async fn sessions_come_newest_first_and_an_idle_hour_forgets_one() {
    let bench = Setup::new(NO_RAMP, vec![fresh(1)]).start();
    let order = |bench: &Bench| -> Vec<String> {
        let (rows, _) = bench.core.sessions();
        rows.iter().map(|row| row.id().to_string()).collect()
    };
    serve(&bench, ask(Some("old")), None, None).await;
    tokio::time::sleep(SECOND).await;
    serve(&bench, ask(Some("new-b")), None, None).await;
    serve(&bench, ask(Some("new-a")), None, None).await;
    assert_eq!(order(&bench), ["new-a", "new-b", "old"]);
    assert_eq!(bench.core.server().0.sessions(), (3, 3));

    tokio::time::sleep(3 * MINUTE).await;
    assert_eq!(
        bench.core.server().0.sessions(),
        (3, 0),
        "known, not active"
    );
    tokio::time::sleep(HOUR - 3 * MINUTE).await;
    assert_eq!(
        order(&bench),
        ["new-a", "new-b"],
        "old is an hour and a second idle, the others an hour"
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(order(&bench), [""; 0]);
    assert_eq!(bench.core.server().0.sessions(), (0, 0));

    // The upkeep last swept when `new-a` was not yet an hour idle, so its
    // record is still kept, and its next request starts it again.
    let kept = bench
        .core
        .with(|state, _, _| state.sessions.requests(&session("new-a")));
    assert_eq!(kept, Some(1));
    let at = bench.now();
    serve(&bench, ask(Some("new-a")), None, None).await;
    let (rows, _) = bench.core.sessions();
    assert_eq!((rows[0].first_seen(), rows[0].requests()), (at, 1));
}

/// `last_seen` updates on both request arrival and completion, ordering
/// sessions by whichever happened most recently. A session with an in-flight
/// request stays active regardless of how long the request runs.
#[tokio::test(start_paused = true)]
async fn sessions_are_listed_by_their_latest_arrival_or_end_and_an_open_request_keeps_one_active() {
    let bench = Setup::new(NO_RAMP, vec![fresh(1)]).start();
    let listed = |bench: &Bench| -> Vec<(String, Time, bool)> {
        let (rows, _) = bench.core.sessions();
        rows.iter()
            .map(|row| (row.id().to_string(), row.last_seen(), row.is_active()))
            .collect()
    };
    let one = |text: &str, at: Time, active: bool| (text.to_owned(), at, active);
    let long = bench.open(ask(Some("long")));
    tokio::time::sleep(SECOND).await;
    let short = bench.open(ask(Some("short")));
    assert_eq!(
        listed(&bench),
        [one("short", START + SECOND, true), one("long", START, true)],
        "both open: by arrival"
    );

    tokio::time::sleep(SECOND).await;
    drop(short);
    tokio::time::sleep(5 * MINUTE).await;
    assert_eq!(
        listed(&bench),
        [
            one("short", START + 2 * SECOND, false),
            one("long", START, true)
        ],
        "the long request still open, five minutes after the short one ended"
    );

    let ended = bench.now();
    drop(long);
    assert_eq!(
        listed(&bench),
        [
            one("long", ended, true),
            one("short", START + 2 * SECOND, false)
        ],
        "both ended: by end"
    );
}

/// Request counts and input, output, cache-read, and cache-creation token
/// totals accumulate independently per model within a session.
#[tokio::test(start_paused = true)]
async fn a_sessions_tokens_add_up_by_model() {
    let bench = Setup::new(NO_RAMP, vec![fresh(1)]).start();
    let start = br#"{"usage":{"input_tokens":12,"cache_read_input_tokens":4000,"cache_creation_input_tokens":300,"output_tokens":1}}"#;
    let smaller =
        br#"{"usage":{"input_tokens":3,"cache_read_input_tokens":90,"output_tokens":500}}"#;
    serve(&bench, ask(Some("s")), None, Some(start)).await;
    serve(&bench, ask(Some("s")), None, Some(start)).await;
    serve(&bench, ask_fable("s"), None, Some(smaller)).await;
    serve(&bench, ask(Some("s")), None, None).await;
    let (rows, _) = bench.core.sessions();
    let found: Vec<(&str, u64, Totals)> = rows[0]
        .models()
        .iter()
        .map(|model| {
            let id = model.model().id().as_str();
            (id, model.requests(), model.totals())
        })
        .collect();
    let opus = Totals {
        input: 24,
        output: 2,
        cache_read: 8000,
        cache_creation: 600,
    };
    let fable = Totals {
        input: 3,
        output: 500,
        cache_read: 90,
        cache_creation: 0,
    };
    assert_eq!(
        found,
        [("claude-opus-5", 3, opus), ("claude-fable-5", 1, fable)]
    );
    assert_eq!(rows[0].requests(), 4);
}

/// Keeps the session's most recent routing decision with its timestamp, every
/// passed-over account and reason, and resolved account names for display.
#[tokio::test(start_paused = true)]
async fn the_last_decision_is_kept_with_its_time_and_every_account_passed_over() {
    let disabled = Account::restore(
        NewAccount::new(
            id(3),
            Provider::Anthropic,
            AccountName::new("account-3").unwrap(),
            AccountSettings::default(),
            Plan::default(),
        ),
        true,
        Saved::new(a_week(), tug_domain::Health::Ok, None, None, Vec::new()),
    );
    let accounts = vec![spent(1, START + 2 * HOUR), fresh(2), disabled];
    let bench = Setup::new(NO_RAMP, accounts).start();
    tokio::time::sleep(5 * MINUTE).await;
    let first = bench.now();
    assert_eq!(serve(&bench, ask(Some("s")), None, None).await, id(2));
    let (rows, _) = bench.core.sessions();
    let (at, decision) = rows[0].last_decision().unwrap();
    assert_eq!(at, first);
    let current = Answer::Serve(Serve {
        account: id(2),
        how: How::Current,
    });
    assert_eq!(decision.answer, current);
    let passed: Vec<(AccountId, &Why)> = decision
        .passed_over
        .iter()
        .map(|passed| (passed.account, &passed.why))
        .collect();
    assert_eq!(
        passed,
        [
            (id(1), &Why::Cannot(Reason::Quota)),
            (id(3), &Why::Cannot(Reason::Disabled)),
        ]
    );
    let names: Vec<Option<&str>> = [1, 2, 3]
        .iter()
        .map(|number| rows[0].name_of(id(*number)).map(AccountName::as_str))
        .collect();
    assert_eq!(
        names,
        [Some("account-1"), Some("account-2"), Some("account-3")]
    );

    tokio::time::sleep(MINUTE).await;
    serve(&bench, ask(Some("s")), None, None).await;
    let (rows, _) = bench.core.sessions();
    let at = rows[0].last_decision().map(|(at, _)| at);
    assert_eq!(at, Some(first + MINUTE));
}

/// Read-only session and quota views never shift the current account as a side
/// effect. Reading advances expired windows so reset buckets show as clear,
/// while switching traffic waits for the next routed request.
#[tokio::test(start_paused = true)]
async fn reading_the_sessions_or_the_quota_moves_no_traffic() {
    let soon = Quota::default()
        .with_five_hour(window(0.5, START + MINUTE))
        .with_weekly(window(0.2, START + 2 * DAY));
    let bench = Setup::new(NO_RAMP, vec![fresh(1), restored(2, soon, None)])
        .on(1)
        .start();
    let current = |bench: &Bench| {
        bench
            .core
            .with(|state, _, _| state.pool.current(Provider::Anthropic))
    };
    serve(&bench, ask(Some("s")), None, None).await;
    tokio::time::sleep(2 * MINUTE).await;

    let (rows, _) = bench.core.sessions();
    assert_eq!(rows.len(), 1);
    let (quota, _) = bench.core.quota();
    let five_hour = quota.accounts()[1].bucket(tug_domain::Bucket::FiveHour);
    assert_eq!(five_hour, None, "the reset has passed");
    assert_eq!(current(&bench), Current::Auto(id(1)));

    assert_eq!(serve(&bench, ask(Some("s")), None, None).await, id(2));
    assert_eq!(current(&bench), Current::Auto(id(2)));
}

/// Models sharing the shared weekly bucket (Opus and Haiku) keep distinct
/// per-model placements when routed to different accounts, in-flight streams
/// show their placement on `Admit::Go` before `head`/`end`, and removing an
/// account clears placements pointing to it.
#[tokio::test(start_paused = true)]
async fn models_in_the_same_weekly_bucket_keep_distinct_account_placements() {
    let mut bench = Setup::new(NO_RAMP, vec![fresh(1), fresh(2)]).on(1).start();
    let _disk = bench.disk();

    // Serve Opus on account 1 at START.
    assert_eq!(serve(&bench, ask(Some("s")), None, None).await, id(1));

    // Switch the pool to account 2 so the next request in the same session goes
    // to account 2, and open a Haiku request (same weekly bucket as Opus).
    bench
        .core
        .command(tug_domain::Command::Switch { account: id(2) })
        .await
        .unwrap();
    tokio::time::sleep(SECOND).await;
    let haiku = Model::new(
        tug_domain::ModelId::new("claude-haiku-4-5").unwrap(),
        Family::Haiku,
    );
    let mut in_flight = bench.open(Opening {
        model: Some(haiku),
        ..ask(Some("s"))
    });
    let sent = lease(in_flight.next().await);
    assert_eq!(sent.account(), id(2));

    // While Haiku is still in flight (before head/end), Opus stays on account 1
    // and Haiku immediately shows account 2 at START + 1s.
    let (rows, _) = bench.core.sessions();
    assert_eq!(
        models(&rows[0]),
        [
            ("claude-opus-5", Family::Opus, Some((1, "account-1"))),
            ("claude-haiku-4-5", Family::Haiku, Some((2, "account-2"))),
        ]
    );
    assert_eq!(rows[0].models()[0].placed_at(), Some(START));
    assert_eq!(rows[0].models()[1].placed_at(), Some(START + SECOND));

    // Completing Haiku at START + 2s updates Haiku's placed_at without touching Opus.
    tokio::time::sleep(SECOND).await;
    assert_eq!(in_flight.head(sent, served()), After::Relay);
    in_flight.end(End::Completed {
        status: StatusCode::OK,
        usage: None,
    });
    drop(in_flight);
    let (rows, _) = bench.core.sessions();
    assert_eq!(
        models(&rows[0]),
        [
            ("claude-opus-5", Family::Opus, Some((1, "account-1"))),
            ("claude-haiku-4-5", Family::Haiku, Some((2, "account-2"))),
        ]
    );
    assert_eq!(rows[0].models()[0].placed_at(), Some(START));
    assert_eq!(rows[0].models()[1].placed_at(), Some(START + 2 * SECOND));

    // Removing account 1 clears Opus's placement and placed_at while keeping Haiku on 2.
    bench
        .core
        .command(tug_domain::Command::Remove { account: id(1) })
        .await
        .unwrap();
    let (rows, _) = bench.core.sessions();
    assert_eq!(
        models(&rows[0]),
        [
            ("claude-opus-5", Family::Opus, None),
            ("claude-haiku-4-5", Family::Haiku, Some((2, "account-2"))),
        ]
    );
    assert_eq!(rows[0].models()[0].placed_at(), None);
}
