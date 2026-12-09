//! Tests of the refresh, on Tokio's paused clock with the token endpoint on
//! loopback. The clock is frozen while the sockets work and moved by the test.

use std::sync::Arc;

use tokio::sync::Notify;
use tug_domain::{
    Account, ErrorCode, Health, Link, RefusalCode, RenewalFailed, Reply, UnrenewedAccount,
};

use super::*;
use crate::flight::{After, Step};
use crate::login::Login;
use crate::testing::{
    Bench, DAY, Disk, Endpoint, Frozen, HOUR, MINUTE, SECOND, START, Scripted, Setup,
    advance_until, ask, credential, credential_until, freeze, fresh, id, lease, real_pause, served,
    spawn_next, within,
};

/// No storm control: a frozen clock would hold a ramp's steps for good.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// A core whose account 1 is current and whose token expires `expiring`
/// from the start, with the other accounts' tokens a day from it, its token
/// endpoint on loopback, its saves answered by a stand-in, and the clock
/// frozen.
struct Refreshing {
    bench: Bench,
    disk: Disk,
    endpoint: Endpoint,
    _frozen: Frozen,
}

impl Refreshing {
    async fn new(accounts: Vec<Account>, expiring: Duration) -> Refreshing {
        Refreshing::with(accounts, expiring, |setup| setup).await
    }

    async fn with(
        accounts: Vec<Account>,
        expiring: Duration,
        setup: impl FnOnce(Setup) -> Setup,
    ) -> Refreshing {
        let frozen = freeze();
        let endpoint = Endpoint::start().await;
        let logins = accounts
            .iter()
            .map(|account| {
                let number = account.id();
                if number == id(1) {
                    (number, credential_until(number, START + expiring))
                } else {
                    (number, credential(number))
                }
            })
            .collect();
        let base = Setup::new(NO_RAMP, accounts)
            .on(1)
            .logins(logins)
            .token_endpoint(endpoint.uri());
        let mut bench = setup(base).start();
        let disk = bench.disk();
        Refreshing {
            bench,
            disk,
            endpoint,
            _frozen: frozen,
        }
    }

    /// The step of a new request with no session.
    async fn step(&self) -> Step {
        let mut flight = self.bench.open(ask(None));
        let step = within(flight.next()).await;
        drop(flight);
        step
    }

    /// The token account 1's login holds.
    fn token(&self) -> String {
        self.bench.core.with(|state, _, _| {
            state.logins[&id(1)]
                .credential()
                .access()
                .expose()
                .to_owned()
        })
    }

    /// Account 1's health.
    fn health(&self) -> Health {
        self.bench
            .core
            .with(|state, _, _| state.pool.account(id(1)).unwrap().health().clone())
    }

    /// Until when account 1's refreshes wait, now.
    fn held(&self) -> Option<Time> {
        self.bench
            .core
            .with(|state, _, now| state.logins[&id(1)].held(now))
    }

    /// The refresh tokens the endpoint was sent, in order.
    fn sent(&self) -> Vec<String> {
        self.endpoint
            .heard()
            .into_iter()
            .map(|heard| heard.refresh)
            .collect()
    }
}

/// The 401 of a token the provider revoked.
fn unauthorized() -> tug_domain::Head {
    tug_domain::Head::Unauthorized {
        readings: tug_domain::Readings::default(),
        renewable: true,
    }
}

/// The token a step sends with.
fn token_of(step: Step) -> String {
    lease(step).token().expose().to_owned()
}

/// Ten concurrent requests finding an access token inside its last five minutes
/// coalesce into a single refresh and all proceed with the renewed token.
#[tokio::test(start_paused = true)]
async fn a_token_near_its_end_is_renewed_once_for_many_requests() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    let flights: Vec<_> = (0..10)
        .map(|_| spawn_next(at.bench.open(ask(None))))
        .collect();
    for task in flights {
        let (_flight, step, _) = within(task).await.unwrap();
        assert_eq!(token_of(step), "renewed-access-1");
    }
    assert_eq!(at.sent(), ["refresh-1"]);
    let head = &at.endpoint.heard()[0].head;
    assert!(
        head.starts_with("POST /v1/oauth/token HTTP/1.1\r\n"),
        "{head}"
    );
    let saved = at.disk.credentials(id(1));
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].access().expose(), "renewed-access-1");
    assert_eq!(
        saved[0].refresh().map(RefreshToken::expose),
        Some("renewed-refresh-1")
    );
    assert_eq!(saved[0].expires_at(), START + 8 * HOUR);
    assert_eq!(
        saved[0].identity(),
        credential(id(1)).identity(),
        "the account's UUID stays with its new tokens"
    );
    // A request after it goes out with the new token, and asks for nothing.
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    assert_eq!(at.endpoint.count(), 1);
}

/// Rotated tokens are persisted to `credentials.json` before any waiting
/// request carries them. Holding the store acknowledgment blocks both the
/// triggering request and later arrivals until the write completes.
#[tokio::test(start_paused = true)]
async fn a_rotated_token_is_on_disk_before_a_request_carries_it() {
    let _frozen = freeze();
    let endpoint = Endpoint::start().await;
    let expiring = (id(1), credential_until(id(1), START + 4 * MINUTE));
    let mut bench = Setup::new(NO_RAMP, vec![fresh(1)])
        .logins(vec![expiring])
        .token_endpoint(endpoint.uri())
        .start();
    let first = spawn_next(bench.open(ask(None)));
    let save = within(waited(&mut bench.saves)).await;
    let Save::Credential {
        account,
        credential,
        done,
    } = save
    else {
        panic!("not the credential: {save:?}");
    };
    assert_eq!(account, id(1));
    assert_eq!(credential.access().expose(), "renewed-access-1");
    let second = spawn_next(bench.open(ask(None)));
    for _ in 0..5 {
        real_pause().await;
    }
    assert!(!first.is_finished() && !second.is_finished());
    let in_use = bench.core.with(|state, _, _| {
        state.logins[&id(1)]
            .credential()
            .access()
            .expose()
            .to_owned()
    });
    assert_eq!(in_use, "access-1", "not in use before it is saved");

    done.send(Ok(())).unwrap();
    for task in [first, second] {
        let (_flight, step, _) = within(task).await.unwrap();
        assert_eq!(token_of(step), "renewed-access-1");
    }
    assert_eq!(endpoint.count(), 1);
}

/// A refresh whose tokens are being written, held by the test, with the
/// endpoint on loopback and the clock frozen.
struct Writing {
    bench: Bench,
    _endpoint: Endpoint,
    _frozen: Frozen,
    flight: tokio::task::JoinHandle<crate::testing::Stepped>,
    done: Option<crate::Ack>,
}

impl Writing {
    async fn new() -> Writing {
        let frozen = freeze();
        let endpoint = Endpoint::start().await;
        let expiring = (id(1), credential_until(id(1), START + 4 * MINUTE));
        let mut bench = Setup::new(NO_RAMP, vec![fresh(1), fresh(2)])
            .on(1)
            .logins(vec![expiring, (id(2), credential(id(2)))])
            .token_endpoint(endpoint.uri())
            .start();
        let flight = spawn_next(bench.open(ask(None)));
        let save = within(waited(&mut bench.saves)).await;
        let Save::Credential { done, .. } = save else {
            panic!("not the credential: {save:?}");
        };
        Writing {
            bench,
            _endpoint: endpoint,
            _frozen: frozen,
            flight,
            done: Some(done),
        }
    }

    /// Says the renewed tokens are written.
    fn written(&mut self) {
        self.done.take().unwrap().send(Ok(())).unwrap();
    }

    /// The next save that waits for an answer.
    async fn next_save(&mut self) -> Save {
        within(waited(&mut self.bench.saves)).await
    }
}

/// If an account is removed while its renewed tokens are being written, the
/// refresh task removes the stale credential from disk afterward and the
/// waiting request fails over to another account.
#[tokio::test(start_paused = true)]
async fn an_account_removed_while_its_tokens_are_written_takes_them_off_again() {
    let mut writing = Writing::new().await;
    writing.bench.core.with(|state, changed, now| {
        let remove = tug_domain::Command::Remove { account: id(1) };
        changed.absorb(tug_domain::apply(&mut state.pool, &remove, now).unwrap());
        state.logins.remove(&id(1));
    });
    writing.written();
    let Save::RemoveCredential { account, done } = writing.next_save().await else {
        panic!("the credential stays on file");
    };
    assert_eq!(account, id(1));
    done.send(Ok(())).unwrap();
    let (_flight, step, _) = within(writing.flight).await.unwrap();
    assert_eq!(lease(step).account(), id(2));
}

/// If a new sign-in lands while renewed tokens are being written, the sign-in
/// tokens stay in memory and are re-written to disk so the file never keeps
/// stale credentials.
#[tokio::test(start_paused = true)]
async fn a_sign_in_while_renewed_tokens_are_written_keeps_its_own() {
    let mut writing = Writing::new().await;
    let signed_in = Credential::from_stored(
        "signed-in-access",
        Some("signed-in-refresh"),
        START + DAY,
        1,
        &serde_json::json!({}),
    )
    .unwrap();
    let kept = signed_in.clone();
    writing.bench.core.with(|state, _, _| {
        state.logins.insert(id(1), Login::new(kept));
    });
    writing.written();
    let Save::Credential {
        account,
        credential,
        done,
    } = writing.next_save().await
    else {
        panic!("the file keeps the stale tokens");
    };
    assert_eq!((account, credential), (id(1), signed_in));
    done.send(Ok(())).unwrap();
    let (_flight, step, _) = within(writing.flight).await.unwrap();
    assert_eq!(token_of(step), "signed-in-access");
}

/// If an account is removed while re-writing a concurrent sign-in's tokens,
/// the refresh task removes those credentials from disk once the write returns.
#[tokio::test(start_paused = true)]
async fn a_sign_ins_tokens_written_after_their_account_left_are_taken_off() {
    let mut writing = Writing::new().await;
    let signed_in = Credential::from_stored(
        "signed-in-access",
        Some("signed-in-refresh"),
        START + DAY,
        1,
        &serde_json::json!({}),
    )
    .unwrap();
    writing.bench.core.with(|state, _, _| {
        state.logins.insert(id(1), Login::new(signed_in));
    });
    writing.written();
    let Save::Credential { account, done, .. } = writing.next_save().await else {
        panic!("the sign-in's tokens are written");
    };
    assert_eq!(account, id(1));
    writing.bench.core.with(|state, changed, now| {
        let remove = tug_domain::Command::Remove { account: id(1) };
        changed.absorb(tug_domain::apply(&mut state.pool, &remove, now).unwrap());
        state.logins.remove(&id(1));
    });
    done.send(Ok(())).unwrap();
    let Save::RemoveCredential { account, done } = writing.next_save().await else {
        panic!("the sign-in's tokens stay on file with no account");
    };
    assert_eq!(account, id(1));
    done.send(Ok(())).unwrap();
    let (_flight, step, _) = within(writing.flight).await.unwrap();
    assert_eq!(lease(step).account(), id(2));
}

/// A `400`, `401`, or `403` `invalid_grant` immediately errors the account,
/// fails over to another account, never resends the rejected refresh token,
/// and records only the HTTP status code without upstream error text.
#[tokio::test(start_paused = true)]
async fn a_refused_grant_puts_the_account_in_error_and_is_not_sent_again() {
    for status in [400, 401, 403] {
        let at = Refreshing::new(vec![fresh(1), fresh(2)], Duration::ZERO).await;
        at.endpoint.script([Scripted::invalid_grant(status)]);
        let (_, mut events) = at.bench.core.subscribe();
        assert_eq!(lease(at.step().await).account(), id(2), "{status}");
        let Health::Error(reason) = at.health() else {
            panic!("{status}: not in error: {:?}", at.health());
        };
        assert_eq!(reason.code(), ErrorCode::RefreshRejected, "{status}");
        let detail = format!("upstream rejected its refresh token ({status})");
        assert_eq!(reason.detail().as_str(), detail);
        let errored = std::iter::from_fn(|| events.try_recv().ok()).any(|stamped| {
            matches!(
                stamped.event,
                Event::Pool(tug_domain::Event::Errored { account, .. }) if account == id(1)
            )
        });
        assert!(errored, "{status}");
        for _ in 0..3 {
            assert_eq!(lease(at.step().await).account(), id(2), "{status}");
        }
        assert_eq!(at.sent(), ["refresh-1"], "{status}: sent once");
    }
}

/// Re-enabling an account clears the dead-token guard and allows its refresh
/// token to be attempted again.
#[tokio::test(start_paused = true)]
async fn an_enable_lets_a_refused_refresh_token_be_tried_again() {
    let at = Refreshing::new(vec![fresh(1), fresh(2)], Duration::ZERO).await;
    at.endpoint.script([Scripted::invalid_grant(400)]);
    assert_eq!(lease(at.step().await).account(), id(2));
    assert!(matches!(at.health(), Health::Error(_)));
    let enable = crate::Command::Enable { account: id(1) };
    within(at.bench.core.command(enable)).await.unwrap();
    assert_eq!(at.health(), Health::Ok);
    // The pool moved to account 2 meanwhile; the operator moves it back.
    let switch = crate::Command::Switch { account: id(1) };
    within(at.bench.core.command(switch)).await.unwrap();
    let sent = lease(at.step().await);
    assert_eq!(
        (sent.account(), sent.token().expose()),
        (id(1), "renewed-access-1")
    );
    assert_eq!(at.sent(), ["refresh-1", "refresh-1"]);
}

/// An `account_on_hold` refresh refusal marks the account with `AccountOnHold`
/// and the provider's appeal link (or default fallback) and does not resend the
/// refresh token.
#[tokio::test(start_paused = true)]
async fn an_account_on_hold_is_refused_with_its_appeal_link() {
    let cases = [
        (
            400,
            r#"{"error":"invalid_grant","error_description":"account_on_hold","error_uri":"https://support.anthropic.com/appeal"}"#,
            "https://support.anthropic.com/appeal",
        ),
        (
            403,
            r#"{"error":"access_denied","error_description":"account_on_hold"}"#,
            "https://claude.ai/restricted",
        ),
    ];
    for (status, body, link) in cases {
        let at = Refreshing::new(vec![fresh(1), fresh(2)], Duration::ZERO).await;
        at.endpoint.script([Scripted::json(status, body)]);
        assert_eq!(lease(at.step().await).account(), id(2));
        let Health::Error(reason) = at.health() else {
            panic!("not in error: {:?}", at.health());
        };
        assert_eq!(
            reason.code(),
            ErrorCode::Refused(RefusalCode::AccountOnHold)
        );
        assert_eq!(reason.link(), Some(&Link::new(link).unwrap()));
        let text = format!(
            "Your account is on hold and can't use Claude Code. View details or appeal: {link}"
        );
        assert_eq!(reason.detail().as_str(), text);
        assert_eq!(lease(at.step().await).account(), id(2));
        assert_eq!(
            at.endpoint.count(),
            1,
            "the refused token is not sent again"
        );
    }
}

/// A `429` holds refreshes for `Retry-After` (or 30 seconds if omitted), while
/// `Retry-After: 0` sets no hold. While held, unexpired tokens are still sent
/// and a `401` does not force a refresh until the hold expires and a subsequent
/// renewal succeeds.
#[tokio::test(start_paused = true)]
async fn a_429_holds_refreshes_for_its_retry_after_or_30_seconds() {
    for (retry_after, hold) in [(Some(120), 120 * SECOND), (None, 30 * SECOND)] {
        let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
        at.endpoint.script([Scripted::rate_limited(retry_after)]);
        let (_, mut events) = at.bench.core.subscribe();
        let mut flight = at.bench.open(ask(None));
        let sent = lease(within(flight.next()).await);
        assert_eq!(sent.token().expose(), "access-1", "the old token goes out");
        assert_eq!(at.held(), Some(START + hold));
        let told = std::iter::from_fn(|| events.try_recv().ok()).any(|stamped| {
            stamped.event
                == (Event::RenewalHeld {
                    account: id(1),
                    until: START + hold,
                })
        });
        assert!(told);
        // Its 401 forces a renewal, which the hold refuses; the retry goes
        // out once more on the same token, and its 401 ends the account's
        // part in the request.
        assert_eq!(flight.head(sent, unauthorized()), After::Again);
        let again = lease(within(flight.next()).await);
        assert_eq!(again.token().expose(), "access-1");
        assert_eq!(flight.head(again, unauthorized()), After::Again);
        assert!(matches!(within(flight.next()).await, Step::Answer(_)));
        drop(flight);
        for _ in 0..10 {
            assert_eq!(token_of(at.step().await), "access-1");
        }
        assert_eq!(at.endpoint.count(), 1, "one call, not one per attempt");
        assert_eq!(at.health(), Health::Ok, "a 429 is no refusal of the token");

        tokio::time::advance(hold - Duration::from_millis(1)).await;
        assert_eq!(token_of(at.step().await), "access-1");
        assert_eq!(at.endpoint.count(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(token_of(at.step().await), "renewed-access-1");
        assert_eq!(at.endpoint.count(), 2);
        assert_eq!(at.held(), None, "a success clears the hold");
    }

    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.endpoint.script([Scripted::rate_limited(Some(0))]);
    assert_eq!(token_of(at.step().await), "access-1");
    assert_eq!(at.held(), None, "a stated zero holds nothing");
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    assert_eq!(at.endpoint.count(), 2);
}

/// A `5xx` refresh failure retries three times (500 ms then 1 s pauses), leaves
/// the account in rotation with no hold, sends the still-valid token, and lets
/// the next request try again.
#[tokio::test(start_paused = true)]
async fn a_5xx_is_tried_three_times_and_the_account_stays_in_rotation() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.endpoint
        .script((0..3).map(|_| Scripted::json(503, "{}")));
    let flight = spawn_next(at.bench.open(ask(None)));
    advance_until(Duration::from_millis(50), || flight.is_finished()).await;
    let (_flight, step, _) = within(flight).await.unwrap();
    assert_eq!(token_of(step), "access-1");
    let heard = at.endpoint.heard();
    assert_eq!(heard.len(), 3);
    let (first, second) = (heard[1].at - heard[0].at, heard[2].at - heard[1].at);
    assert!(
        first >= Duration::from_millis(500) && first < Duration::from_millis(600),
        "{first:?}"
    );
    assert!(
        second >= SECOND && second < Duration::from_millis(1100),
        "{second:?}"
    );
    assert_eq!((at.health(), at.held()), (Health::Ok, None));
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    assert_eq!(at.endpoint.count(), 4);
}

/// Post-send refresh failures (timeout or connection reset) are classified as
/// `Ambiguous`, are not retried, and hold refreshes for 30 seconds so a rotated
/// single-use refresh token is not burned. Pre-send failures retry three times
/// with backoff and leave no hold.
#[tokio::test(start_paused = true)]
async fn post_send_refresh_failures_stop_with_hold_while_pre_send_retries_three_times() {
    // Post-send silent timeout: 1 attempt, 30s hold starting after the 30s timeout.
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.endpoint.script((0..3).map(|_| Scripted::Silent));
    let flight = spawn_next(at.bench.open(ask(None)));
    advance_until(SECOND, || flight.is_finished()).await;
    let (_flight, step, _) = within(flight).await.unwrap();
    assert_eq!(token_of(step), "access-1");
    let heard = at.endpoint.heard();
    assert_eq!(heard.len(), 1, "post-send timeout must not retry");
    assert_eq!(at.health(), Health::Ok);
    let held_until = at.held().expect("post-send timeout must set a 30s hold");
    assert!(
        held_until >= START + 60 * SECOND,
        "expected hold 30s past the 30s timeout, got {held_until:?}"
    );

    // Post-send connection reset: 1 attempt, 30s hold on the sent token.
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.endpoint.script((0..3).map(|_| Scripted::Reset));
    let flight = spawn_next(at.bench.open(ask(None)));
    advance_until(Duration::from_millis(50), || flight.is_finished()).await;
    let (_flight, step, _) = within(flight).await.unwrap();
    assert_eq!(token_of(step), "access-1");
    assert_eq!(at.endpoint.count(), 1, "post-send reset must not retry");
    assert_eq!(at.health(), Health::Ok);
    assert_eq!(at.held(), Some(at.bench.now() + 30 * SECOND));

    // Pre-send ConnectionRefused: retried 3 times (500 ms + 1000 ms pauses) with no hold.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let refused: http::Uri = format!("http://{closed}/v1/oauth/token").parse().unwrap();
    let at = Refreshing::with(vec![fresh(1)], 4 * MINUTE, |setup| {
        setup.token_endpoint(refused)
    })
    .await;
    let began = tokio::time::Instant::now();
    let flight = spawn_next(at.bench.open(ask(None)));
    advance_until(Duration::from_millis(100), || flight.is_finished()).await;
    let (_flight, step, _) = within(flight).await.unwrap();
    assert_eq!(token_of(step), "access-1");
    assert!(
        began.elapsed() >= Duration::from_millis(1500),
        "3 attempts require 500ms + 1000ms pauses, elapsed {:?}",
        began.elapsed()
    );
    assert_eq!((at.health(), at.held()), (Health::Ok, None));
}

/// Non-grant `400`, `401`, and `403` refresh replies hold refreshes for 30
/// seconds while keeping the token. Other `4xx` replies and `2xx` replies
/// missing an access token set no hold, and none are retried within the refresh.
#[tokio::test(start_paused = true)]
async fn a_refusal_that_says_nothing_of_the_token_holds_only_after_a_400_401_or_403() {
    let cases = [
        (
            Scripted::json(403, "<html>Access denied</html>"),
            Some(30 * SECOND),
            Some(403),
        ),
        (Scripted::json(401, ""), Some(30 * SECOND), Some(401)),
        (
            Scripted::json(400, r#"{"error":"invalid_client"}"#),
            Some(30 * SECOND),
            Some(400),
        ),
        (Scripted::json(404, "{}"), None, Some(404)),
        (Scripted::json(200, r#"{"access_token":""}"#), None, None),
    ];
    for (answer, hold, status) in cases {
        let at = Refreshing::new(vec![fresh(1)], Duration::ZERO).await;
        at.endpoint.script([answer]);
        let Step::Answer(Reply::Unrenewed {
            retry_after,
            accounts,
        }) = at.step().await
        else {
            panic!("{status:?}: the expired token went out");
        };
        assert_eq!(at.endpoint.count(), 1, "{status:?}: asked once");
        assert_eq!(at.held(), hold.map(|hold| START + hold), "{status:?}");
        assert_eq!(
            at.health(),
            Health::Ok,
            "{status:?}: no refusal of the token"
        );
        assert_eq!(retry_after, 30, "{status:?}");
        assert_eq!(
            accounts[0].failed,
            RenewalFailed::Held { status },
            "{status:?}"
        );
        assert_eq!(at.token(), "access-1");
        // The next request asks again at once unless refreshes are held.
        let _ = at.step().await;
        let asked = if hold.is_some() { 1 } else { 2 };
        assert_eq!(at.endpoint.count(), asked, "{status:?}");
    }
}

/// An expired token that could not be renewed is never sent upstream. With no
/// fallback account the pool returns `Reply::Unrenewed`, and with another
/// healthy account the request fails over immediately.
#[tokio::test(start_paused = true)]
async fn an_expired_token_that_could_not_be_renewed_is_not_sent() {
    let page = || Scripted::json(403, "<html>Access denied</html>");
    let at = Refreshing::new(vec![fresh(1)], Duration::ZERO).await;
    at.endpoint.script([page()]);
    let Step::Answer(Reply::Unrenewed {
        retry_after,
        accounts,
    }) = at.step().await
    else {
        panic!("the expired token went out");
    };
    let held = UnrenewedAccount {
        name: tug_domain::AccountName::new("account-1").unwrap(),
        failed: RenewalFailed::Held { status: Some(403) },
    };
    assert_eq!((retry_after, accounts), (30, vec![held]));

    let at = Refreshing::new(vec![fresh(1), fresh(2)], Duration::ZERO).await;
    at.endpoint.script([page()]);
    let sent = lease(at.step().await);
    assert_eq!((sent.account(), sent.token().expose()), (id(2), "access-2"));
}

/// An upstream `401` on a non-expired token forces one refresh and retries the
/// same account. Another `401` within the 10-second cooldown does not trigger a
/// second refresh until the cooldown elapses.
#[tokio::test(start_paused = true)]
async fn a_401_forces_one_renewal_and_a_second_within_10_seconds_makes_none() {
    let at = Refreshing::new(vec![fresh(1)], DAY).await;
    let mut flight = at.bench.open(ask(None));
    let sent = lease(within(flight.next()).await);
    assert_eq!(sent.token().expose(), "access-1");
    assert_eq!(flight.head(sent, unauthorized()), After::Again);
    let again = lease(within(flight.next()).await);
    assert_eq!(
        (again.account(), again.token().expose()),
        (id(1), "renewed-access-1")
    );
    assert_eq!(flight.head(again, served()), After::Relay);
    drop(flight);
    assert_eq!(at.endpoint.count(), 1);

    tokio::time::advance(9 * SECOND).await;
    let mut stale = at.bench.open(ask(None));
    let sent = lease(within(stale.next()).await);
    assert_eq!(stale.head(sent, unauthorized()), After::Again);
    let again = lease(within(stale.next()).await);
    assert_eq!(again.token().expose(), "renewed-access-1");
    assert_eq!(at.endpoint.count(), 1, "no renewal within 10 seconds");
    drop(stale);

    tokio::time::advance(SECOND).await;
    let mut later = at.bench.open(ask(None));
    let sent = lease(within(later.next()).await);
    assert_eq!(later.head(sent, unauthorized()), After::Again);
    assert_eq!(token_of(within(later.next()).await), "renewed-access-2");
    assert_eq!(at.endpoint.count(), 2);
}

/// A `401` whose forced refresh returns `invalid_grant` errors the account and
/// fails the request over to another account.
#[tokio::test(start_paused = true)]
async fn a_401_whose_renewal_is_refused_moves_to_another_account() {
    let at = Refreshing::new(vec![fresh(1), fresh(2)], DAY).await;
    at.endpoint.script([Scripted::invalid_grant(400)]);
    let mut flight = at.bench.open(ask(None));
    let sent = lease(within(flight.next()).await);
    assert_eq!(flight.head(sent, unauthorized()), After::Again);
    assert_eq!(lease(within(flight.next()).await).account(), id(2));
    assert!(matches!(at.health(), Health::Error(_)));
}

/// A persistent `401` whose forced refresh fails retries once on the existing
/// token, then terminates with the pool's `502` carrying the refresh failure
/// status.
#[tokio::test(start_paused = true)]
async fn a_401_whose_renewal_fails_names_why_in_the_pools_answer() {
    let at = Refreshing::new(vec![fresh(1)], DAY).await;
    at.endpoint
        .script([Scripted::json(403, "<html>Access denied</html>")]);
    let mut flight = at.bench.open(ask(None));
    let sent = lease(within(flight.next()).await);
    assert_eq!(flight.head(sent, unauthorized()), After::Again);
    let again = lease(within(flight.next()).await);
    assert_eq!(again.token().expose(), "access-1");
    assert_eq!(flight.head(again, unauthorized()), After::Again);
    let Step::Answer(Reply::Refused { accounts }) = within(flight.next()).await else {
        panic!("not the pool's 502");
    };
    assert_eq!(
        accounts[0].renewal,
        Some(RenewalFailed::Held { status: Some(403) })
    );
    assert_eq!(at.endpoint.count(), 1);
}

/// Tokens installed by a concurrent sign-in survive whatever an in-flight
/// refresh of the older token returns, and stale tokens are never written. A
/// `429` still applies an account-wide hold, whereas a `403` error page does not.
#[tokio::test(start_paused = true)]
async fn a_sign_in_during_a_refresh_keeps_its_own_tokens() {
    let answers = [
        (Scripted::Grant { lapse_in: None }, None),
        (Scripted::invalid_grant(400), None),
        (Scripted::rate_limited(None), Some(START + 30 * SECOND)),
        (Scripted::json(403, "<html>Access denied</html>"), None),
    ];
    for (answer, held) in answers {
        let at = Refreshing::new(vec![fresh(1)], Duration::ZERO).await;
        let gate = Arc::new(Notify::new());
        at.endpoint
            .script([Scripted::Gated(Arc::clone(&gate), Box::new(answer.clone()))]);
        let flight = spawn_next(at.bench.open(ask(None)));
        within(at.endpoint.hears(1)).await;
        let signed_in = Credential::from_stored(
            "signed-in-access",
            Some("signed-in-refresh"),
            START + DAY,
            1,
            &serde_json::json!({}),
        )
        .unwrap();
        at.bench.core.with(|state, _, _| {
            state.logins.insert(id(1), Login::new(signed_in));
        });
        gate.notify_one();
        let (_flight, step, _) = within(flight).await.unwrap();
        assert_eq!(token_of(step), "signed-in-access", "{answer:?}");
        assert_eq!(at.token(), "signed-in-access", "{answer:?}");
        assert_eq!(at.health(), Health::Ok, "{answer:?}");
        assert!(
            at.disk.credentials(id(1)).is_empty(),
            "{answer:?}: nothing stale written"
        );
        let dead = at
            .bench
            .core
            .with(|state, _, _| state.logins[&id(1)].dead.clone());
        assert_eq!(dead, None, "{answer:?}");
        assert_eq!(at.held(), held, "{answer:?}");
    }
}

/// A failed credential write still installs the rotated tokens in memory
/// (because the provider already retired the old refresh token), marks them
/// unsaved, emits `CredentialNotSaved`, and clears the mark when a later retry
/// succeeds.
#[tokio::test(start_paused = true)]
async fn a_failed_write_keeps_the_new_tokens_in_use_and_is_tried_again() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.disk.fail(true);
    let (_, mut events) = at.bench.core.subscribe();
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    let told: Vec<Event> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|stamped| stamped.event.clone())
        .filter(|event| {
            matches!(
                event,
                Event::LoginRenewed { .. } | Event::CredentialNotSaved { .. }
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            Event::LoginRenewed { account: id(1) },
            Event::CredentialNotSaved { account: id(1) }
        ]
    );
    assert_eq!(at.bench.core.server().0.unsaved_credentials(), 1);
    assert!(at.disk.credentials(id(1)).is_empty());

    at.disk.fail(false);
    within(at.bench.core.save_unsaved()).await;
    let saved = at.disk.credentials(id(1));
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].access().expose(), "renewed-access-1");
    assert_eq!(at.bench.core.server().0.unsaved_credentials(), 0);
    within(at.bench.core.save_unsaved()).await;
    assert_eq!(at.disk.credentials(id(1)).len(), 1, "nothing left to write");
}

/// The refresh is a task of its own: the client of the request that started
/// it leaves while the token endpoint has not answered, and the refresh ends
/// all the same, with its tokens saved and in use.
#[tokio::test(start_paused = true)]
async fn a_request_that_leaves_does_not_end_the_refresh_it_started() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    let gate = Arc::new(Notify::new());
    at.endpoint.script([Scripted::Gated(
        Arc::clone(&gate),
        Box::new(Scripted::Grant { lapse_in: None }),
    )]);
    let (_, mut events) = at.bench.core.subscribe();
    let flight = spawn_next(at.bench.open(ask(None)));
    within(at.endpoint.hears(1)).await;
    flight.abort();
    assert!(flight.await.unwrap_err().is_cancelled());
    gate.notify_one();
    loop {
        let stamped = within(events.recv()).await.unwrap();
        if stamped.event == (Event::LoginRenewed { account: id(1) }) {
            break;
        }
    }
    assert_eq!(at.token(), "renewed-access-1");
    assert_eq!(at.disk.credentials(id(1)).len(), 1);
}

/// With `login_lost`: a refused grant puts the account in error at once, from
/// the refresh itself, though no request waits on it any more, so the next
/// request does not reach it.
#[tokio::test(start_paused = true)]
async fn a_refused_grant_puts_the_account_in_error_when_no_request_waits() {
    let at = Refreshing::new(vec![fresh(1), fresh(2)], 4 * MINUTE).await;
    let gate = Arc::new(Notify::new());
    at.endpoint.script([Scripted::Gated(
        Arc::clone(&gate),
        Box::new(Scripted::invalid_grant(400)),
    )]);
    let (_, mut events) = at.bench.core.subscribe();
    let flight = spawn_next(at.bench.open(ask(None)));
    within(at.endpoint.hears(1)).await;
    flight.abort();
    assert!(flight.await.unwrap_err().is_cancelled());
    gate.notify_one();
    loop {
        let stamped = within(events.recv()).await.unwrap();
        if matches!(
            stamped.event,
            Event::Pool(tug_domain::Event::Errored { account, .. }) if account == id(1)
        ) {
            break;
        }
    }
    assert!(matches!(at.health(), Health::Error(_)));
}

/// A `429` returned to an older refresh holds a newly signed-in token pair
/// too, and a subsequent successful renewal of those new tokens lifts the hold.
#[tokio::test(start_paused = true)]
async fn a_renewal_ends_a_hold_another_refresh_left() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    let (first, second) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    at.endpoint.script([
        Scripted::Gated(Arc::clone(&first), Box::new(Scripted::rate_limited(None))),
        Scripted::Gated(
            Arc::clone(&second),
            Box::new(Scripted::Grant { lapse_in: None }),
        ),
    ]);
    let old = spawn_next(at.bench.open(ask(None)));
    within(at.endpoint.hears(1)).await;
    let signed_in = Credential::from_stored(
        "signed-in-access",
        Some("signed-in-refresh"),
        START + 4 * MINUTE,
        1,
        &serde_json::json!({}),
    )
    .unwrap();
    at.bench.core.with(|state, _, _| {
        state.logins.insert(id(1), Login::new(signed_in));
    });
    let new = spawn_next(at.bench.open(ask(None)));
    within(at.endpoint.hears(2)).await;
    first.notify_one();
    for _ in 0..1000 {
        if at.held().is_some() {
            break;
        }
        real_pause().await;
    }
    assert_eq!(
        at.held(),
        Some(START + 30 * SECOND),
        "the 429 holds the new tokens"
    );
    second.notify_one();
    let (_flight, step, _) = within(new).await.unwrap();
    assert_eq!(token_of(step), "renewed-access-1");
    assert_eq!(at.held(), None, "their renewal ended the hold");
    assert_eq!(at.sent(), ["refresh-1", "signed-in-refresh"]);
    within(old).await.unwrap();
}

/// A refresh interrupted by shutdown during a retry pause stops without making
/// another attempt, leaves no failure state on the login, and lets waiting
/// requests settle with `Reply::Unrenewed`.
#[tokio::test(start_paused = true)]
async fn a_refresh_stopped_by_shutdown_leaves_nothing() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.endpoint
        .script([Scripted::json(403, "<html>Access denied</html>")]);
    assert_eq!(token_of(at.step().await), "access-1");
    tokio::time::advance(30 * SECOND).await;
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    // Eight hours on, the renewed token has expired.
    tokio::time::advance(8 * HOUR).await;
    at.endpoint.script([Scripted::json(503, "{}")]);
    let flight = spawn_next(at.bench.open(ask(None)));
    within(at.endpoint.hears(3)).await;
    real_pause().await;
    within(at.bench.core.shutdown(SECOND)).await;
    let (_flight, step, _) = within(flight).await.unwrap();
    let Step::Answer(Reply::Unrenewed { accounts, .. }) = step else {
        panic!("not the 503: {step:?}");
    };
    assert_eq!(accounts[0].failed, RenewalFailed::Held { status: None });
    assert_eq!(at.endpoint.count(), 3);
    assert_eq!((at.health(), at.held()), (Health::Ok, None));
}

/// A refresh that returns no new refresh token preserves the sent one, and
/// `lapse` keeps the earlier of the existing and newly stated lapse dates. A
/// past lapse date is discarded on rotation and kept when the token did not
/// rotate.
#[tokio::test(start_paused = true)]
async fn a_renewed_refresh_token_keeps_the_earlier_lapse_date() {
    let soon = Some(START + DAY);
    let later = Some(START + 9 * DAY);
    let past = Some(START - DAY);
    let rows = [
        (
            "rotated: the earlier",
            lapse(later, soon, true, START),
            soon,
        ),
        (
            "rotated: the date held alone",
            lapse(soon, None, true, START),
            soon,
        ),
        (
            "rotated: the date stated alone",
            lapse(None, soon, true, START),
            soon,
        ),
        (
            "rotated: a past date is dropped",
            lapse(past, later, true, START),
            later,
        ),
        ("rotated: none", lapse(None, None, true, START), None),
        ("kept: the earlier", lapse(later, soon, false, START), soon),
        (
            "kept: a past date stays",
            lapse(past, later, false, START),
            past,
        ),
        (
            "kept: the date held alone",
            lapse(soon, None, false, START),
            soon,
        ),
    ];
    for (row, found, expected) in rows {
        assert_eq!(found, expected, "{row}");
    }

    let lapsing = serde_json::json!({ "refresh_expires_at": (START + 3 * DAY).as_millis() });
    let held = Credential::from_stored("access-1", Some("refresh-1"), START, 1, &lapsing).unwrap();
    let at = Refreshing::with(vec![fresh(1)], Duration::ZERO, |setup| {
        setup.logins(vec![(id(1), held)])
    })
    .await;
    at.endpoint.script([Scripted::GrantKeeping]);
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    let saved = &at.disk.credentials(id(1))[0];
    assert_eq!(saved.refresh().map(RefreshToken::expose), Some("refresh-1"));
    assert_eq!(saved.refresh_expires_at(), Some(START + 3 * DAY));
}

/// The failure table as a function of the endpoint's answer, row by row.
#[test]
fn each_failure_leaves_expected_account_state() {
    let refused = |refusal, status| Answer::Refused {
        refusal,
        status: StatusCode::from_u16(status).unwrap(),
    };
    let failed = |status: StatusCode| TokenRefusal::Failed {
        status,
        summary: None,
    };
    let appeal = Link::new("https://claude.ai/restricted").unwrap();
    let nothing = Failure {
        dead: None,
        hold: None,
        status: None,
    };
    let rows = [
        (
            "invalid_grant",
            refused(TokenRefusal::GrantRefused { summary: None }, 401),
            Failure {
                dead: Some(rejected(Some(401))),
                status: Some(401),
                ..nothing.clone()
            },
        ),
        (
            "on hold",
            refused(
                TokenRefusal::OnHold {
                    appeal: appeal.clone(),
                },
                400,
            ),
            Failure {
                dead: Some(NotRenewed::OnHold { appeal }),
                status: Some(400),
                ..nothing.clone()
            },
        ),
        (
            "429 with a wait",
            refused(
                TokenRefusal::RateLimited {
                    retry_after: Some(Duration::from_secs(7)),
                },
                429,
            ),
            Failure {
                hold: Some((Duration::from_secs(7), Whose::Any)),
                status: Some(429),
                ..nothing.clone()
            },
        ),
        (
            "429 with none",
            refused(TokenRefusal::RateLimited { retry_after: None }, 429),
            Failure {
                hold: Some((DEFAULT_HOLD, Whose::Any)),
                status: Some(429),
                ..nothing.clone()
            },
        ),
        (
            "429 with zero",
            refused(
                TokenRefusal::RateLimited {
                    retry_after: Some(Duration::ZERO),
                },
                429,
            ),
            Failure {
                status: Some(429),
                ..nothing.clone()
            },
        ),
        (
            "a page's 403",
            refused(failed(StatusCode::FORBIDDEN), 403),
            Failure {
                hold: Some((DEFAULT_HOLD, Whose::Sent)),
                status: Some(403),
                ..nothing.clone()
            },
        ),
        (
            "a 404",
            refused(failed(StatusCode::NOT_FOUND), 404),
            Failure {
                status: Some(404),
                ..nothing.clone()
            },
        ),
        (
            "a 503",
            refused(failed(StatusCode::SERVICE_UNAVAILABLE), 503),
            Failure {
                status: Some(503),
                ..nothing.clone()
            },
        ),
        (
            "a 200 with no access token",
            refused(TokenRefusal::NoAccessToken, 200),
            nothing.clone(),
        ),
        ("no answer", Answer::Failed(Cause::Aborted), nothing.clone()),
        ("stopped", Answer::Stopped, nothing.clone()),
    ];
    for (row, answer, expected) in rows {
        assert_eq!(failure(&answer), expected, "{row}");
    }
}

/// No word of the endpoint's reply is kept where a client or a log could
/// see it: the reason a refused grant leaves holds its status alone.
#[test]
fn a_refused_grant_is_described_by_its_status_alone() {
    let NotRenewed::GrantRefused { detail } = rejected(Some(400)) else {
        panic!("not a refused grant");
    };
    assert_eq!(detail.as_str(), "upstream rejected its refresh token (400)");
}

/// A removal and a refresh at once, through the queue. Renewed tokens whose
/// write the store answers before the removal's record are put in use, and
/// taken off the file by the removal, which writes after the account has
/// left. Renewed tokens whose write is answered only once the account has
/// left find no login and are taken off the file by the refresh itself.
/// Either way no credential stays on file without its account.
#[tokio::test(start_paused = true)]
async fn renewed_tokens_and_a_removal_leave_no_credential_without_its_account() {
    for answered_first in [true, false] {
        let _frozen = freeze();
        let endpoint = Endpoint::start().await;
        let gate = Arc::new(Notify::new());
        endpoint.script([Scripted::Gated(
            Arc::clone(&gate),
            Box::new(Scripted::Grant { lapse_in: None }),
        )]);
        let expiring = (id(1), credential_until(id(1), START + 4 * MINUTE));
        let mut bench = Setup::new(NO_RAMP, vec![fresh(1), fresh(2)])
            .on(1)
            .logins(vec![expiring, (id(2), credential(id(2)))])
            .token_endpoint(endpoint.uri())
            .start();
        let (_, mut events) = bench.core.subscribe();
        let flight = spawn_next(bench.open(ask(None)));
        within(endpoint.hears(1)).await;

        let core = bench.core.clone();
        let removed = tokio::spawn(async move {
            core.command(tug_domain::Command::Remove { account: id(1) })
                .await
        });
        let Save::Records { done: record, .. } = within(waited(&mut bench.saves)).await else {
            panic!("the record is written first");
        };
        let mut saves = Vec::new();
        if answered_first {
            gate.notify_one();
            let Save::Credential { done, .. } = within(waited(&mut bench.saves)).await else {
                panic!("the renewed tokens are written");
            };
            done.send(Ok(())).unwrap();
            loop {
                let stamped = within(events.recv()).await.unwrap();
                if stamped.event == (Event::LoginRenewed { account: id(1) }) {
                    break;
                }
            }
            saves.push("credential");
            record.send(Ok(())).unwrap();
            let Save::RemoveCredential { done, .. } = within(waited(&mut bench.saves)).await else {
                panic!("the removal takes the tokens off");
            };
            done.send(Ok(())).unwrap();
            saves.push("removal");
            within(removed).await.unwrap().unwrap();
        } else {
            // The tokens' write goes out before the record is answered, and
            // its answer is heard after the account has left.
            gate.notify_one();
            let Save::Credential { done: written, .. } = within(waited(&mut bench.saves)).await
            else {
                panic!("the renewed tokens are written");
            };
            saves.push("credential");
            record.send(Ok(())).unwrap();
            let Save::RemoveCredential { done: off, .. } = within(waited(&mut bench.saves)).await
            else {
                panic!("the removal takes the tokens off");
            };
            saves.push("removal");
            written.send(Ok(())).unwrap();
            let last = within(waited(&mut bench.saves)).await;
            let Save::RemoveCredential { account, done } = last else {
                panic!("the renewed tokens stay on file with no account: {last:?}");
            };
            assert_eq!(account, id(1));
            done.send(Ok(())).unwrap();
            saves.push("removal");
            off.send(Ok(())).unwrap();
            within(removed).await.unwrap().unwrap();
        }
        let expected: &[&str] = if answered_first {
            &["credential", "removal"]
        } else {
            &["credential", "removal", "removal"]
        };
        assert_eq!(saves, expected);
        within(flight).await.unwrap();
    }
}

/// After a failed `5xx` refresh lets a request go out on the old token and get
/// quota-held, the next routing attempt clears `waited` and re-attempts
/// refresh instead of failing on expiry.
#[tokio::test(start_paused = true)]
async fn a_request_that_waited_for_a_refresh_asks_again_at_its_next_attempt() {
    let _frozen = freeze();
    let endpoint = Endpoint::start().await;
    endpoint.script((0..3).map(|_| Scripted::json(503, "{}")));
    let logins = vec![(id(1), credential_until(id(1), START + 4 * MINUTE))];
    let config = format!("[pool]\nhold_seconds = 600\n{NO_RAMP}");
    let mut bench = Setup::new(&config, vec![fresh(1)])
        .on(1)
        .logins(logins)
        .token_endpoint(endpoint.uri())
        .start();
    let _disk = bench.disk();
    let task = spawn_next(bench.open(ask(None)));
    advance_until(Duration::from_millis(50), || task.is_finished()).await;
    let (mut flight, step, _) = within(task).await.unwrap();
    let sent = lease(step);
    assert_eq!(sent.token().expose(), "access-1");
    assert_eq!(endpoint.count(), 3);
    let now = bench.now();
    let reset = now + 9 * MINUTE;
    assert_eq!(
        flight.head(sent, crate::testing::refused_until(reset, now)),
        After::Again
    );

    let task = spawn_next(flight);
    advance_until(SECOND, || task.is_finished()).await;
    let (_flight, step, _) = within(task).await.unwrap();
    assert_eq!(
        token_of(step),
        "renewed-access-1",
        "the endpoint's first grant"
    );
    assert_eq!(endpoint.count(), 4);
}

/// A request that waited on a proactive refresh and then receives a `401`
/// after the 10-second cooldown forces a new refresh rather than being blocked
/// by its earlier wait.
#[tokio::test(start_paused = true)]
async fn a_401_after_a_refresh_the_request_waited_for_forces_another() {
    let _frozen = freeze();
    let endpoint = Endpoint::start().await;
    let logins = vec![(id(1), credential_until(id(1), START + 4 * MINUTE))];
    let mut bench = Setup::new(NO_RAMP, vec![fresh(1)])
        .on(1)
        .logins(logins)
        .token_endpoint(endpoint.uri())
        .start();
    let _disk = bench.disk();
    let mut flight = bench.open(ask(None));
    let sent = lease(within(flight.next()).await);
    assert_eq!(sent.token().expose(), "renewed-access-1");
    tokio::time::advance(11 * SECOND).await;
    assert_eq!(flight.head(sent, unauthorized()), After::Again);
    assert_eq!(token_of(within(flight.next()).await), "renewed-access-2");
    assert_eq!(endpoint.count(), 2);
}

/// A stalled store write never blocks requests past `WRITE_LIMIT`. Once the
/// limit elapses, the rotated tokens take effect marked unsaved and waiting
/// requests proceed.
#[tokio::test(start_paused = true)]
async fn a_store_that_never_answers_a_credential_write_holds_no_request_past_its_bound() {
    let _frozen = freeze();
    let endpoint = Endpoint::start().await;
    let logins = vec![
        (id(1), credential_until(id(1), START + 4 * MINUTE)),
        (id(2), credential(id(2))),
    ];
    let mut bench = Setup::new(NO_RAMP, vec![fresh(1), fresh(2)])
        .on(1)
        .logins(logins)
        .token_endpoint(endpoint.uri())
        .start();
    let (_, mut events) = bench.core.subscribe();
    let first = spawn_next(bench.open(ask(None)));
    let held = loop {
        if let Save::Credential { done, .. } = within(waited(&mut bench.saves)).await {
            break done;
        }
    };
    let second = spawn_next(bench.open(ask(None)));
    tokio::time::advance(WRITE_LIMIT - Duration::from_millis(1)).await;
    for _ in 0..5 {
        real_pause().await;
    }
    assert!(!first.is_finished() && !second.is_finished());
    tokio::time::advance(Duration::from_millis(1)).await;
    for task in [first, second] {
        let (_flight, step, _) = within(task).await.unwrap();
        assert_eq!(token_of(step), "renewed-access-1");
    }
    assert_eq!(bench.core.server().0.unsaved_credentials(), 1);
    let told = std::iter::from_fn(|| events.try_recv().ok())
        .any(|stamped| stamped.event == (Event::CredentialNotSaved { account: id(1) }));
    assert!(told);
    drop(held);
}

/// Shutdown flushes unsaved in-memory credentials once before returning so a
/// subsequent start never falls back to a spent refresh token.
#[tokio::test(start_paused = true)]
async fn a_stop_writes_tokens_that_are_in_use_and_not_on_file() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    at.disk.fail(true);
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    assert_eq!(at.bench.core.server().0.unsaved_credentials(), 1);
    at.disk.fail(false);
    within(at.bench.core.shutdown(10 * SECOND)).await;
    let saved = at.disk.credentials(id(1));
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].access().expose(), "renewed-access-1");
    assert_eq!(at.bench.core.server().0.unsaved_credentials(), 0);
}

/// Logging is I/O and never happens while the pool mutex is held, including
/// when reporting a failed credential write after token rotation.
#[tokio::test(start_paused = true)]
async fn no_line_is_logged_under_the_lock_when_a_renewed_tokens_write_fails() {
    let at = Refreshing::new(vec![fresh(1)], 4 * MINUTE).await;
    let (_guard, watched) = crate::testing::LockWatch::set(&at.bench.core);
    at.disk.fail(true);
    assert_eq!(token_of(at.step().await), "renewed-access-1");
    assert!(watched.lines() > 0, "the failure is logged");
    assert_eq!(watched.under_lock(), Vec::<String>::new());
}

/// The next save that waits for an answer, past batched records.
async fn waited(saves: &mut tokio::sync::mpsc::Receiver<Save>) -> Save {
    loop {
        match saves.recv().await.unwrap() {
            Save::Batched(_)
            | Save::Session(_)
            | Save::Decision(_)
            | Save::Usage(_)
            | Save::Prune(_)
            | Save::BurnRate { .. }
            | Save::OutsideSpend { .. }
            | Save::QuotaSample { .. }
            | Save::PruneSeries { .. }
            | Save::ConcCap { .. }
            | Save::SessionAffinity(_)
            | Save::ClientUsage(_)
            | Save::CreditLedger { .. } => {}
            save @ (Save::Records { .. }
            | Save::Credential { .. }
            | Save::RemoveCredential { .. }
            | Save::Launch { .. }
            | Save::LaunchEnded { .. }
            | Save::AdviceNotice { .. }
            | Save::CallbackToken { .. }) => return save,
        }
    }
}

fn codex_account(number: u64, plan_type: &str, denied: bool) -> Account {
    let name = tug_domain::AccountName::new(&format!("codex-{number}")).unwrap();
    let plan = tug_domain::Plan::default().with_codex_plan_type(tug_domain::Text::new(plan_type));
    let new = tug_domain::NewAccount::new(
        id(number),
        tug_domain::Provider::Codex,
        name,
        tug_domain::AccountSettings::default(),
        plan,
    );
    let mut saved = tug_domain::Saved::new(
        tug_domain::Quota::default(),
        Health::Ok,
        None,
        None,
        Vec::new(),
    );
    if denied {
        let denial = tug_domain::ModelDenial::new(
            tug_domain::ModelId::new("gpt-5.4").unwrap(),
            Some(START + 5 * MINUTE),
            None,
            START,
            std::num::NonZeroU32::MIN,
        );
        saved = saved.with_model_denials(vec![denial]);
    }
    Account::restore(new, false, saved)
}

fn codex_ask() -> crate::flight::Opening {
    crate::flight::Opening {
        provider: tug_domain::Provider::Codex,
        model: Some(tug_domain::Model::new(
            tug_domain::ModelId::new("gpt-5.3").unwrap(),
            tug_domain::Family::Other,
        )),
        ..ask(None)
    }
}

/// Codex token refresh posts only to the Codex token endpoint (never Anthropic),
/// runs a single attempt on 5xx, marks 400/401/403 fatal, and when `id_token`
/// changes `codex_plan_type` updates the account's plan and clears model denials.
#[tokio::test(start_paused = true)]
async fn codex_refresh_isolates_endpoint_retries_once_and_updates_plan() {
    let _frozen = freeze();
    let anthropic_ep = Endpoint::start().await;
    let codex_ep = Endpoint::start().await;
    let fake_profile = tug_testkit::FakeAnthropic::start(Vec::new()).await.unwrap();
    let upgraded_id = tug_testkit::codex_id_token(
        Some("dev@example.com"),
        Some("acct-codex-1"),
        Some("user-codex-1"),
        Some("pro"),
    );
    codex_ep.script([
        Scripted::json(503, r#"{"error":"server_error"}"#),
        Scripted::json(
            200,
            &format!(
                r#"{{"access_token":"codex-new-1","refresh_token":"codex-ref-1","expires_in":3600,"id_token":"{upgraded_id}"}}"#
            ),
        ),
        Scripted::invalid_grant(400),
    ]);
    let codex_origin_uri: http::Uri = fake_profile.base_url().parse().unwrap();
    let mut bench = Setup::new(NO_RAMP, vec![codex_account(1, "plus", true)])
        .logins(vec![(id(1), credential_until(id(1), START + 4 * MINUTE))])
        .token_endpoint(anthropic_ep.uri())
        .codex_token_endpoint(codex_ep.uri())
        .codex_upstream(crate::net::Origin::try_from(&codex_origin_uri).unwrap())
        .profile_url(
            format!("{}/api/oauth/profile", fake_profile.base_url())
                .parse()
                .unwrap(),
        )
        .start();
    let _disk = bench.disk();
    assert!(bench.core.with(|state, _, _| {
        !state
            .pool
            .account(id(1))
            .unwrap()
            .model_denials()
            .is_empty()
    }));

    // 1. 503 on Codex refresh is a single attempt (never retries 3x like Anthropic)
    // and never touches Anthropic's token endpoint or profile endpoint.
    let mut f1 = bench.open(codex_ask());
    let _ = within(f1.next()).await;
    drop(f1);
    assert_eq!(codex_ep.count(), 1);
    assert_eq!(anthropic_ep.count(), 0);
    assert!(fake_profile.requests().is_empty());

    // Advance past the 60s refresh backoff so the second request refreshes cleanly.
    tokio::time::advance(65 * SECOND).await;
    let mut f2 = bench.open(codex_ask());
    let step2 = within(f2.next()).await;
    assert_eq!(token_of(step2), "codex-new-1");
    drop(f2);
    assert_eq!(codex_ep.count(), 2);
    assert_eq!(anthropic_ep.count(), 0);
    let (plan_type, denials_empty) = bench.core.with(|state, _, _| {
        let acc = state.pool.account(id(1)).unwrap();
        (
            acc.plan().codex_plan_type().map(|t| t.as_str().to_owned()),
            acc.model_denials().is_empty(),
        )
    });
    assert_eq!(plan_type.as_deref(), Some("pro"));
    assert!(denials_empty, "plan upgrade clears model denials");

    // 2. After the 30s recently-renewed window, a force-refresh on 401 meeting
    // a 400 from the Codex token endpoint marks RefreshRejected.
    tokio::time::advance(35 * SECOND).await;
    let mut f3 = bench.open(codex_ask());
    let lease3 = lease(within(f3.next()).await);
    assert_eq!(f3.head(lease3, unauthorized()), After::Again);
    let _ = within(f3.next()).await;
    drop(f3);
    let health = bench
        .core
        .with(|state, _, _| state.pool.account(id(1)).unwrap().health().clone());
    assert!(
        matches!(health, Health::Error(ref reason) if reason.code() == ErrorCode::RefreshRejected),
        "{health:?}"
    );
    assert_eq!(anthropic_ep.count(), 0);
    assert!(fake_profile.requests().is_empty());
}
