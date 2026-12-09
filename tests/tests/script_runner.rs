//! Integration tests for `tug_tests::script` using the fake bench directly as
//! the proxy target.
//!
//! Because the client sends a token unknown to the fake upstream, every request
//! returns HTTP 401 without an account, which is sufficient to test step
//! execution and table recording.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tug_testkit::{Account, AccountId};
use tug_tests::proxy::{Proxy, play};
use tug_tests::script::{FakeCall, Request, Step, run};
use tug_tests::{Bench, Call, Endpoint, Error, Route, Row, Table};

async fn bench() -> (Bench, Route) {
    let bench = Bench::start(vec![Account::new("a")]).await.unwrap();
    let route = Route::BaseUrl(bench.upstream());
    (bench, route)
}

fn send(session: &str) -> Step {
    Step::Send(Request::new(session, "claude-opus-5"))
}

#[tokio::test]
async fn a_row_records_the_call_its_status_and_the_error() {
    let (bench, route) = bench().await;

    let table = run(&route, &bench, &[send("s")]).await.unwrap();

    let row = table.exchanges().next().unwrap();
    assert_eq!((row.number(), row.session(), row.status()), (1, "s", 401));
    assert_eq!(
        row.calls(),
        [Call::new(Endpoint::Messages, None, Some(401))]
    );
    assert_eq!(
        row.error().and_then(|error| error.kind()),
        Some("authentication_error")
    );
    let timing = table.lines()[0].timing();
    assert_eq!(timing.calls().len(), 1);
    assert!(timing.calls()[0].answered().is_some());
}

#[tokio::test]
async fn a_wait_delays_the_next_step_and_a_moment_past_does_not() {
    let (bench, route) = bench().await;
    let script = [
        Step::WaitUntil { unix_secs: 1 },
        send("s"),
        Step::Wait(Duration::from_millis(300)),
        send("s"),
    ];

    let table = run(&route, &bench, &script).await.unwrap();

    let at: Vec<Duration> = table.lines().iter().map(|l| l.timing().at()).collect();
    assert!(at[0] < Duration::from_millis(250), "{at:?}");
    assert!(at[1] >= at[0] + Duration::from_millis(300), "{at:?}");
}

#[tokio::test]
async fn requests_sent_at_once_each_get_their_own_calls_in_script_order() {
    let (bench, route) = bench().await;
    let batch = ["s1", "s2", "s3", "s1"]
        .into_iter()
        .map(|session| Request::new(session, "claude-opus-5"))
        .collect();

    let table = run(&route, &bench, &[send("s0"), Step::SendAtOnce(batch)])
        .await
        .unwrap();

    let got: Vec<(usize, &str, usize)> = table
        .exchanges()
        .map(|row| (row.number(), row.session(), row.calls().len()))
        .collect();
    assert_eq!(
        got,
        [
            (1, "s0", 1),
            (2, "s1", 1),
            (3, "s2", 1),
            (4, "s3", 1),
            (5, "s1", 1)
        ]
    );
    assert_eq!(bench.fake().requests().len(), 5);
}

#[tokio::test]
async fn a_continue_whose_create_carried_no_message_id_cannot_be_played() {
    let (bench, route) = bench().await;
    let script = [
        Step::Send(Request::new("s", "m").thread_create()),
        Step::Send(Request::new("s", "m").thread_continue(1)),
    ];

    let outcome = run(&route, &bench, &script).await;

    assert!(matches!(outcome, Err(Error::Script { .. })), "{outcome:?}");
}

#[tokio::test]
async fn a_step_only_the_proxy_can_take_is_refused_by_run() {
    let (bench, route) = bench().await;
    for step in [Step::Restart, Step::ReadCurrentAccount] {
        let outcome = run(&route, &bench, &[step]).await;
        assert!(matches!(outcome, Err(Error::Script { .. })), "{outcome:?}");
    }
}

#[tokio::test]
async fn a_call_on_the_fake_is_made_where_the_script_puts_it() {
    let (bench, route) = bench().await;
    let called = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&called);
    let call = FakeCall::new("note", move |_fake| {
        seen.store(true, Ordering::SeqCst);
        Ok(())
    });

    let table: Table = run(&route, &bench, &[Step::OnFake(call)]).await.unwrap();

    assert!(called.load(Ordering::SeqCst));
    assert_eq!(table.rows().count(), 0);
    assert!(
        !table
            .rows()
            .any(|row| matches!(row, Row::CurrentAccount { .. }))
    );
}

/// A proxy that is no proxy: before its restart a client reaches one bench,
/// after it another, and it names the current account it is told to.
struct Stand {
    routes: [SocketAddr; 2],
    restarts: usize,
    current: [Option<AccountId>; 2],
}

impl Proxy for Stand {
    fn route(&self) -> Route {
        Route::BaseUrl(self.routes[self.restarts])
    }

    async fn restart(&mut self) -> Result<(), Error> {
        self.restarts += 1;
        Ok(())
    }

    async fn current_account(&self) -> Result<Option<AccountId>, Error> {
        Ok(self.current[self.restarts].clone())
    }
}

#[tokio::test]
async fn play_takes_a_restart_and_a_read_to_the_proxy_and_asks_for_its_route_again() {
    let (moved_to, _) = bench().await;
    let (bench, _) = bench().await;
    let mut stand = Stand {
        routes: [bench.upstream(), moved_to.upstream()],
        restarts: 0,
        current: [Some(AccountId::new("a")), None],
    };
    let script = [
        send("s"),
        Step::ReadCurrentAccount,
        Step::Restart,
        Step::ReadCurrentAccount,
        send("s"),
    ];

    let table = play(&mut stand, &bench, &script).await.unwrap();

    assert_eq!(stand.restarts, 1);
    let rows: Vec<&Row> = table.rows().collect();
    assert_eq!(rows.len(), 4, "{rows:#?}");
    assert!(matches!(rows[0], Row::Request(x) if x.calls().len() == 1));
    assert_eq!(
        rows[1..3],
        [
            &Row::CurrentAccount {
                account: Some(AccountId::new("a"))
            },
            &Row::CurrentAccount { account: None }
        ]
    );
    // The request after the restart went where the proxy then was.
    assert!(matches!(rows[3], Row::Request(x) if x.calls().is_empty()));
    assert_eq!(moved_to.fake().requests().len(), 1);
}

#[tokio::test]
async fn a_session_a_proxy_would_ignore_is_refused_before_it_is_sent() {
    let (bench, route) = bench().await;

    let outcome = run(&route, &bench, &[send("not a session")]).await;

    assert!(matches!(outcome, Err(Error::Script { .. })), "{outcome:?}");
    assert!(bench.fake().requests().is_empty());
}
