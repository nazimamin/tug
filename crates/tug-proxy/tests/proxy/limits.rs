//! The refusals an account's reply carries, as the client sees them and as
//! the request moves: a spent window, a per-minute limit, a 401 and a 403,
//! and the proxy's own full queue, which moves nothing.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::StatusCode;
use tug_testkit::{AccountId, Gate, Refusal, Reply, Rule, TokenReply, Window};

use crate::bench::{PATIENCE, STREAM, Setup, WHOLE, blames, sent};

fn a() -> AccountId {
    AccountId::new("a")
}

fn b() -> AccountId {
    AccountId::new("b")
}

/// An hour from now, in seconds since the epoch.
fn in_an_hour() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_secs() + 3600
}

#[tokio::test]
async fn a_spent_window_is_resent_on_another_account() {
    // "a quota-rejection 429 rotates to the next account": the spent window is
    // the account's verdict, the request succeeds on the next, and the pool
    // stays there.
    let bench = Setup::new(&["a", "b"]).start().await;
    let spent = Reply::WindowSpent {
        window: Window::FiveHour,
        retry_after: 60,
        resets_at: in_an_hour(),
    };
    bench.fake.script(Rule::for_account(&a(), spent));
    let answer = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert_eq!(bench.served(), ["a", "b"]);
    let next = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(
        bench.served(),
        ["a", "b", "b"],
        "the spent account was left"
    );
}

/// Scripts `count` per-minute 429s with `retry_after` for `account`.
fn limited(bench: &crate::bench::Bench, account: &AccountId, retry_after: u64, count: usize) {
    for _ in 0..count {
        bench.fake.script(Rule::for_account(
            account,
            Reply::RateLimited { retry_after },
        ));
    }
}

#[tokio::test]
async fn a_per_minute_limit_takes_one_detour_and_then_waits() {
    // "persistent upstream 429 terminates with a bounded number of retries":
    // one account, `retry-after: 1`, every time.
    let alone = Setup::new(&["a"]).start().await;
    limited(&alone, &a(), 1, 8);
    let answer = alone.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    let hits = alone.served().len();
    assert!((1..=4).contains(&hits), "{hits} attempts");

    // "long upstream Retry-After is surfaced without sleeping in client
    // request": 300 seconds is not waited out inline.
    let long = Setup::new(&["a"]).start().await;
    limited(&long, &a(), 300, 1);
    let started = Instant::now();
    let answer = long.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(answer.header("retry-after").is_some());
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(
        long.served(),
        ["a"],
        "a long retry-after is not retried inline"
    );

    // "a rate-limit 429 rotates at most once, never into a carousel": both
    // accounts throttled, one hop and no third account; the waits after the
    // hop stay on the accounts already drawn in.
    let both = Setup::new(&["a", "b", "c"]).start().await;
    limited(&both, &a(), 1, 8);
    limited(&both, &b(), 1, 8);
    limited(&both, &AccountId::new("c"), 1, 8);
    let mut events = both.events();
    let answer = both.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    let mut drawn = both.served();
    drawn.dedup();
    let mut accounts = drawn.clone();
    accounts.sort();
    accounts.dedup();
    assert_eq!(accounts.len(), 2, "one hop, not a walk: {drawn:?}");
    // A rate limit pauses the account; it does not retire it.
    let blamed: Vec<_> = sent(&mut events).into_iter().filter(blames).collect();
    assert!(blamed.is_empty(), "{blamed:?}");
}

#[tokio::test]
async fn a_full_upstream_queue_is_a_503_and_moves_no_account() {
    // A request past the upstream pool and its queue gets a 503 with
    // `retry-after: 1`, is never sent to another account, and blames none.
    let bench = Setup::new(&["a", "b"])
        .proxy("upstream_max_sockets = 1\nupstream_max_queue = 0")
        .start()
        .await;
    let gate = Gate::new();
    bench
        .fake
        .script(Rule::next(Reply::Text("held".to_owned())).held_by(&gate));
    let client = bench.client;
    let first = tokio::spawn(async move { client.post("/v1/messages", &[], WHOLE).await });
    tokio::time::timeout(PATIENCE, gate.wait_until_held(1))
        .await
        .unwrap();

    let mut events = bench.events();
    let second = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(second.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(second.header("retry-after"), Some("1"));
    assert_eq!(second.json()["error"]["type"], "overloaded_error");
    assert_eq!(
        bench.fake.requests().len(),
        1,
        "the refused request never went up"
    );
    let blamed: Vec<_> = sent(&mut events).into_iter().filter(blames).collect();
    assert!(blamed.is_empty(), "{blamed:?}");

    // The permit comes back when the held reply ends, and the next request
    // goes through on the same account.
    gate.open();
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
    let third = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(third.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "a"]);
}

#[tokio::test]
async fn a_401_and_a_403_never_reach_the_client() {
    // "401 with a rejected refresh errors the account and fails over": the
    // client never sees the 401, and the request ends on the healthy account.
    // Whether the refused token is sent once more before the request moves is
    // the core's choice, so the test reads only the first account and the last.
    let bench = Setup::new(&["a", "b"]).start().await;
    bench.fake.revoke_access_token(&a()).unwrap();
    bench.fake.script_token(&a(), TokenReply::Refused).unwrap();
    let answer = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let served = bench.served();
    assert_eq!(served.first().map(String::as_str), Some("a"));
    assert_eq!(served.last().map(String::as_str), Some("b"));
    assert_eq!(served.iter().filter(|name| *name == "b").count(), 1);

    // "with every account rejected the client gets a proxy error, not a relayed
    // 401".
    let alone = Setup::new(&["a"]).no_refresh("a").start().await;
    alone.fake.revoke_access_token(&a()).unwrap();
    let answer = alone.client.post("/v1/messages", &[], WHOLE).await;
    assert_ne!(answer.status, StatusCode::UNAUTHORIZED);
    assert!(!answer.status.is_success(), "{}", answer.status);
    assert_eq!(answer.json()["type"], "error");

    // A 403 refuses the account, not the client's login, so the request moves
    // on; with no account left the client gets the pool's 502, never the 403.
    let bench = Setup::new(&["a", "b"]).start().await;
    bench
        .fake
        .script(Rule::for_account(&a(), Reply::Refused(Refusal::NotAllowed)));
    let answer = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "b"]);
    let alone = Setup::new(&["a"]).start().await;
    alone
        .fake
        .script(Rule::for_account(&a(), Reply::Refused(Refusal::NotAllowed)));
    let answer = alone.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{}", answer.text());
}

#[tokio::test]
async fn a_credits_refusal_every_account_shares_reaches_the_client_as_it_came() {
    // "all-held requests re-check just the oldest hold and receive a fresh
    // answer", its first request: each account holds the model's family for
    // usage credits, and with none left the client gets the last refusal the
    // request drew, its status, head and body as the provider sent them. The
    // first refusal's body is exactly the 64 KiB an error body is held to, so
    // it is read whole.
    let bench = Setup::new(&["a", "b"]).start().await;
    let refusal = |call: u32| {
        format!(
            r#"{{"type":"error","error":{{"type":"rate_limit_error","message":"Usage credits are required for this model. (call {call})","details":{{"error_code":"credits_required","model":"claude-opus-5"}}}}}}"#
        )
    };
    let mut first = refusal(1);
    first.insert_str(first.len() - 1, &" ".repeat(64 * 1024 - first.len()));
    assert_eq!(first.len(), 64 * 1024);
    let second = refusal(2);
    for (account, body, id) in [(a(), &first, "req_1"), (b(), &second, "req_2")] {
        let credits = Reply::Json {
            status: 429,
            body: body.clone(),
        };
        let rule = Rule::for_account(&account, credits)
            .with_header("request-id", id)
            .with_header("x-should-retry", "false");
        bench.fake.script(rule);
    }
    let answer = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(answer.text(), second);
    assert_eq!(answer.header("request-id"), Some("req_2"));
    assert_eq!(answer.header("x-should-retry"), Some("false"));
    assert_eq!(answer.header("content-type"), Some("application/json"));
    assert_eq!(bench.served(), ["a", "b"]);
}

#[tokio::test]
async fn an_account_refused_in_its_error_body_is_put_in_error_and_the_request_moves_on() {
    // A 403 whose body says the account is on hold takes the account out of
    // rotation, which only the body can say, so the proxy holds it to read it.
    let bench = Setup::new(&["a", "b"]).start().await;
    let mut events = bench.events();
    let on_hold = Rule::for_account(&a(), Reply::Refused(Refusal::AccountOnHold));
    bench.fake.script(on_hold);
    let answer = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "b"]);
    let errored = sent(&mut events).into_iter().any(|event| {
        matches!(
            event,
            tug_core::Event::Pool(tug_domain::Event::Errored { account, .. })
                if account == tug_core::AccountId::from(1)
        )
    });
    assert!(errored, "the account on hold was not put in error");
    let next = bench.client.post("/v1/messages", &[], STREAM).await;
    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "b", "b"]);
}
