//! A stream on its way to the client: its head read for a failure worth one
//! hop, the rest relayed as it comes, and what happens when the client
//! leaves, stops reading, or the upstream drops.

use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use tug_core::Event;
use tug_testkit::{AccountId, Gate, Reply, Rule};

use crate::bench::{
    Bench, PATIENCE, STREAM, Setup, WHOLE, blames, eventually, sent, settled, sse, whole,
};
use crate::upstream::Server;

/// The frames of, as Anthropic sends them.
const MESSAGE_START: &str = r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-x","usage":{"input_tokens":5,"output_tokens":1}}}"#;
const TEXT_DELTA: &str =
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#;
const MESSAGE_STOP: &str = r#"{"type":"message_stop"}"#;
const OVERLOADED: &str =
    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
const INVALID: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#;

/// A served turn's frames.
fn turn() -> Vec<String> {
    vec![
        sse("message_start", MESSAGE_START),
        sse("content_block_delta", TEXT_DELTA),
        sse("message_stop", MESSAGE_STOP),
    ]
}

/// A stream whose only event is an overload.
fn overloaded() -> Vec<String> {
    vec![sse("error", OVERLOADED)]
}

fn stream(frames: Vec<String>) -> Reply {
    Reply::Frames {
        frames,
        content_type: true,
    }
}

fn on(account: &str, reply: Reply) -> Rule {
    Rule::for_account(&AccountId::new(account), reply)
}

/// A stream request to the proxy.
fn asking(bench: &Bench) -> Request<Full<Bytes>> {
    bench
        .client
        .to("/v1/messages")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(STREAM.as_bytes())))
        .unwrap()
}

#[tokio::test]
async fn a_stream_that_fails_at_its_head_goes_to_another_account() {
    // "an Anthropic overloaded_error as the first event hops once": the client
    // reads exactly the sibling's stream and never sees the refusal.
    let bench = Setup::new(&["a", "b", "c"]).start().await;
    bench.fake.script(on("a", stream(overloaded())));
    bench.fake.script(on("b", stream(turn())));
    let answer = bench.client.stream().await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "b"]);
    assert_eq!(answer.text(), turn().concat());

    // "a stream-failure hop leaves the cursor where it was": the next
    // request starts on the account the hop left.
    let next = bench.client.stream().await;
    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "b", "a"]);

    // "a refusal every account shares is relayed after exactly one hop", byte
    // for byte.
    let shared = Setup::new(&["a", "b", "c"]).start().await;
    for account in ["a", "b", "c"] {
        shared.fake.script(on(account, stream(overloaded())));
    }
    let answer = shared.client.stream().await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        shared.served(),
        ["a", "b"],
        "two attempts, not one per account"
    );
    assert_eq!(answer.text(), overloaded().concat());

    // "a stream-failure hop never lands on an account the request already
    // tried": a per-minute 429 detours to b, whose stream fails at its head,
    // and the request ends on c.
    let tried = Setup::new(&["a", "b", "c"]).start().await;
    tried
        .fake
        .script(on("a", Reply::RateLimited { retry_after: 30 }));
    tried.fake.script(on("b", stream(overloaded())));
    tried.fake.script(on("c", stream(turn())));
    let answer = tried.client.stream().await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(tried.served(), ["a", "b", "c"]);
    assert_eq!(answer.text(), turn().concat());

    // "a headerless Codex stream is peeked on the same rule the relay uses":
    // a 200 with no content type to a request that asked for a stream is a
    // stream, and is told so.
    let bare = Setup::new(&["a", "b"]).start().await;
    let headerless = |frames| Reply::Frames {
        frames,
        content_type: false,
    };
    bare.fake.script(on("a", headerless(overloaded())));
    bare.fake.script(on("b", headerless(turn())));
    let answer = bare.client.stream().await;
    assert_eq!(bare.served(), ["a", "b"]);
    assert_eq!(answer.text(), turn().concat());
    assert_eq!(answer.header("content-type"), Some("text/event-stream"));
}

#[tokio::test]
async fn one_that_fails_after_it_is_relayed() {
    // "a failure after output is relayed untouched, on one account": committed
    // output has no retry behind it. The account's state does not change.
    let late = [
        sse("message_start", MESSAGE_START),
        sse("content_block_delta", TEXT_DELTA),
        sse("error", OVERLOADED),
    ]
    .to_vec();
    // "a request-fault failure is relayed without a hop".
    let fault = vec![sse("error", INVALID)];
    // "failure-shaped text inside the echoed instructions does not trigger a
    // hop": the failure is text in a delta, not an event.
    let decoy = vec![
        sse("message_start", MESSAGE_START),
        sse(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}"}}"#,
        ),
        sse("message_stop", MESSAGE_STOP),
    ];
    // A stream that ends before any event ends its head undecided, and is
    // relayed as it came.
    let quiet = vec![": ping\n\n".to_owned()];
    // "an Anthropic stream starting with message_start is relayed with no
    // added hop".
    for frames in [late, fault, decoy, quiet, turn()] {
        let bench = Setup::new(&["a", "b"]).start().await;
        let mut events = bench.events();
        bench.fake.script(on("a", stream(frames.clone())));
        let answer = bench.client.stream().await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(bench.served(), ["a"], "{frames:?}");
        assert_eq!(answer.text(), frames.concat());
        let blamed: Vec<_> = sent(&mut events).into_iter().filter(blames).collect();
        assert!(blamed.is_empty(), "{blamed:?}");
        let next = bench.client.stream().await;
        assert_eq!(next.status, StatusCode::OK);
        assert_eq!(bench.served(), ["a", "a"], "the account stayed in rotation");
    }
}

#[tokio::test]
async fn a_slow_first_token_is_relayed_at_the_hold_and_the_body_is_unbroken() {
    // "a slow first token releases the stream at the hold and the body is
    // unbroken" and "bytes arriving right after the hold reach the client in
    // order": a ping decides nothing, the upstream says no more until the
    // client has the reply's head, and only the hold, 10 seconds, can send it.
    let bench = Setup::new(&["a", "b"]).start().await;
    let first_token = Gate::new();
    let mut frames = vec![": ping\n\n".to_owned()];
    frames.extend(turn());
    bench
        .fake
        .script(on("a", stream(frames.clone())).paused_after(1, &first_token));
    let started = Instant::now();
    let head = bench.client.open(asking(&bench)).await.unwrap();
    let held = started.elapsed();
    assert!(held >= Duration::from_secs(9), "released after {held:?}");
    first_token.open();
    let answer = whole(head).await.unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        bench.served(),
        ["a"],
        "a stream that is merely slow spent no sibling"
    );
    assert_eq!(answer.text(), frames.concat());

    // With no other account to go to, the head is not read: the stream goes to
    // the client at once.
    let alone = Setup::new(&["a"]).start().await;
    let first_token = Gate::new();
    alone
        .fake
        .script(on("a", stream(frames.clone())).paused_after(1, &first_token));
    let started = Instant::now();
    let head = alone.client.open(asking(&alone)).await.unwrap();
    let held = started.elapsed();
    assert!(held < Duration::from_secs(5), "released after {held:?}");
    first_token.open();
    assert_eq!(whole(head).await.unwrap().text(), frames.concat());
}

#[tokio::test]
async fn a_stream_past_the_byte_budget_is_relayed_undecided() {
    // "a stream past the byte budget is released untouched": 256 KiB with no
    // event let the stream through, and a refusal after them is relayed. The
    // refusal comes once the client has the head, so the budget is what sent
    // it.
    let bench = Setup::new(&["a", "b"]).start().await;
    let budget_spent = Gate::new();
    let frames = vec![
        format!(": {}\n\n", "x".repeat(300 * 1024)),
        sse("error", OVERLOADED),
    ];
    bench
        .fake
        .script(on("a", stream(frames.clone())).paused_after(1, &budget_spent));
    let head = bench.client.open(asking(&bench)).await.unwrap();
    budget_spent.open();
    let answer = whole(head).await.unwrap();
    assert_eq!(
        bench.served(),
        ["a"],
        "past the budget the head judges nothing"
    );
    assert!(
        answer.text() == frames.concat(),
        "the stream changed on its way"
    );
}

#[tokio::test]
async fn a_client_that_leaves_mid_stream_frees_the_upstream_and_blames_no_account() {
    // "client disconnect cancels a silent upstream immediately, not at idle
    // timeout": the upstream stalls after its first event, the client leaves,
    // and the upstream connection goes at once. The usage read so far is the
    // relay's to report; its unit test holds that, since the core shows no
    // session's tokens.
    let bench = Setup::new(&["a", "b"]).start().await;
    bench.fake.script(Rule::next(Reply::StallStream));
    let mut events = bench.events();
    let (head, driver) = bench.client.held(asking(&bench)).await;
    let mut body = head.unwrap().into_body();
    let first = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    let first = first.unwrap().unwrap().into_data().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    assert_eq!(bench.fake.connections().open, 1);

    driver.abort();
    drop(body);
    eventually("the upstream connection closes", || {
        bench.fake.connections().open == 0
    })
    .await;
    let blamed: Vec<_> = sent(&mut events).into_iter().filter(blames).collect();
    assert!(blamed.is_empty(), "{blamed:?}");
    // The slot came back and the account is where it was.
    let next = bench.client.stream().await;
    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "a"]);
}

#[tokio::test]
async fn an_upstream_that_drops_after_the_head_cuts_the_client() {
    // "an upstream that fails after the hold limit leaves the client with a
    // broken answer, not a clean end": the client sees its reply cut, so it
    // does not take a truncated stream for a whole one, and no account is
    // blamed.
    let bench = Setup::new(&["a", "b"]).start().await;
    bench.fake.script(Rule::next(Reply::CutStream));
    let mut events = bench.events();
    let head = bench.client.open(asking(&bench)).await.unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert!(whole(head).await.is_err(), "the client got a clean end");
    let blamed: Vec<_> = sent(&mut events).into_iter().filter(blames).collect();
    assert!(blamed.is_empty(), "{blamed:?}");
    let next = bench.client.stream().await;
    assert_eq!(next.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "a"]);
}

#[tokio::test]
async fn an_upstream_that_drops_before_the_head_cuts_the_client_so_it_retries() {
    // "fails fast (does not hang) when upstream never sends headers": the
    // head's deadline ends the wait, and a failure another account would meet
    // too cuts the client's request, with no reply, so that it retries.
    let bench = Setup::new(&["a", "b"])
        .proxy("upstream_headers_timeout_ms = 300")
        .start()
        .await;
    let never = Gate::new();
    bench
        .fake
        .script(Rule::next(Reply::Text("late".to_owned())).held_by(&never));
    let started = Instant::now();
    let cut = bench.client.open(asking(&bench)).await;
    assert!(
        cut.is_err(),
        "the client got a reply: {:?}",
        cut.map(|r| r.status())
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    // :69, "evicts the dead socket and reconnects on the same origin": the
    // client's retry goes up on a new connection, on the same account.
    let opened = bench.fake.connections().opened;
    let retry = bench.client.stream().await;
    assert_eq!(retry.status, StatusCode::OK);
    assert!(
        bench.fake.connections().opened > opened,
        "the dead socket was used again"
    );
    assert_eq!(bench.served(), ["a", "a"]);

    // A connection closed before any byte of a reply is cut the same way.
    bench.fake.script(Rule::next(Reply::Disconnect));
    let cut = bench.client.open(asking(&bench)).await;
    assert!(cut.is_err(), "the client got a reply");
    let retry = bench.client.stream().await;
    assert_eq!(retry.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a", "a", "a", "a"]);

    // So is a reply that breaks off while the proxy still reads it, before
    // anything of it went to the client: a JSON error body held to classify it,
    // whose failure `holdBody` throws to the catch block, and a stream's head
    // (`peekStreamFailure`, ).
    let error = Reply::Json {
        status: 403,
        body: r#"{"type":"error","error":{"type":"permission_error"}}"#.to_owned(),
    };
    let ping = stream(vec![": ping\n\n".to_owned()]);
    for broken in [
        Rule::next(error).cut_after(0),
        Rule::next(ping).cut_after(1),
    ] {
        bench.fake.script(broken);
        let cut = bench.client.open(asking(&bench)).await;
        assert!(cut.is_err(), "the client got a reply");
        let retry = bench.client.stream().await;
        assert_eq!(retry.status, StatusCode::OK);
    }
    assert_eq!(bench.served(), ["a"; 8]);
}

#[tokio::test]
async fn a_client_that_stops_reading_stops_the_upstream() {
    // "a relay past the hold limit reads no further while its client has not
    // drained", and the transport's half. The upstream offers a stream with no
    // end as fast as it is taken; while the client holds still, the upstream is
    // held to what the buffers between take, and it goes on when the client
    // does.
    let bench = Setup::new(&["a"]).start().await;
    bench.fake.script(Rule::next(Reply::Endless));
    let (head, driver) = bench.client.held(asking(&bench)).await;
    let mut body = head.unwrap().into_body();
    tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();

    let held = settled(|| bench.fake.streamed()).await;
    assert!(
        held < 64 * 1024 * 1024,
        "the upstream wrote {held} bytes to a client that stopped"
    );
    // Reading as much again as the buffers between held drains them, so the
    // upstream has to write more.
    let mut read = 0;
    while read < 2 * held {
        let frame = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
        read += frame.unwrap().unwrap().into_data().unwrap().len() as u64;
    }
    let resumed = settled(|| bench.fake.streamed()).await;
    assert!(
        resumed > held,
        "reading on let the upstream go on: {held} then {resumed}"
    );

    // A client that leaves drops the upstream connection.
    driver.abort();
    drop(body);
    eventually("the upstream connection closes", || {
        bench.fake.connections().open == 0
    })
    .await;
}

/// A completion in a message thread, for `session`.
fn threaded(bench: &Bench, session: &str, thread: &str, stream: bool) -> Request<Full<Bytes>> {
    let body = format!(
        r#"{{"model":"claude-opus-5","max_tokens":1,"stream":{stream},"thread":{thread},"messages":[{{"role":"user","content":"task"}}]}}"#
    );
    bench
        .client
        .to("/v1/messages?beta=true")
        .header("content-type", "application/json")
        .header(tug_testkit::SESSION_HEADER, session)
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

/// The message ID a reply names.
fn message_id(text: &str) -> String {
    let at = text.find("\"id\":\"msg_").unwrap() + 6;
    let end = at + text[at..].find('"').unwrap();
    text[at..end].to_owned()
}

#[tokio::test]
async fn a_continue_reaches_the_account_that_holds_its_thread() {
    // A thread continuation reaches the account holding its thread (streamed
    // and buffered). The fake answers continuations on any other account with
    // 404 `thread_not_found`.
    for streamed in [true, false] {
        let bench = Setup::new(&["a", "b", "c"]).start().await;
        let session = "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
        let create = r#"{"type":"create"}"#;
        let alpha = whole(
            bench
                .client
                .open(threaded(&bench, session, create, streamed))
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(alpha.status, StatusCode::OK);
        let owner = bench.served()[0].clone();
        let mut previous = message_id(&alpha.text());
        for turn in 0..3 {
            let thread = format!(r#"{{"type":"continue","previous_message_id":"{previous}"}}"#);
            let request = threaded(&bench, session, &thread, streamed);
            let reply = whole(bench.client.open(request).await.unwrap())
                .await
                .unwrap();
            assert_eq!(
                reply.status,
                StatusCode::OK,
                "turn {turn}: {}",
                reply.text()
            );
            assert_eq!(bench.served().last(), Some(&owner), "turn {turn}");
            previous = message_id(&reply.text());
        }
    }
}

#[tokio::test]
async fn a_reply_that_can_have_no_body_ends_as_delivered() {
    // hyper never polls the body of a reply to `HEAD`, nor of a 204 or a 304,
    // so such a reply must not end as a client that left. A completion
    // delivered whole clears a lapsed entitlement denial on its account, which
    // shows the end it got.
    let upstream = Server::start(|seen| {
        let status = if seen.method == "HEAD" { 200 } else { 204 };
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::new()))
            .unwrap()
    })
    .await;
    let cleared = Event::Pool(tug_domain::Event::EntitlementCleared {
        account: tug_domain::AccountId::from(1),
    });
    for method in [Method::POST, Method::HEAD] {
        let bench = Setup::new(&["a"])
            .lapsed("a")
            .upstream(&upstream.origin())
            .start()
            .await;
        let mut events = bench.events();
        let mut request = bench.client.request(method.clone(), "/v1/messages", &[]);
        if method == Method::POST {
            *request.body_mut() = Full::new(Bytes::from_static(WHOLE.as_bytes()));
        }
        let answer = bench.client.call(request).await.unwrap();
        let status = if method == Method::HEAD { 200 } else { 204 };
        assert_eq!(answer.status.as_u16(), status, "{method}");
        eventually("the flight's report", || {
            bench.core.server().0.in_flight() == 0
        })
        .await;
        let seen = sent(&mut events);
        assert!(
            seen.contains(&cleared),
            "{method}: no end as delivered: {seen:?}"
        );
    }
}
