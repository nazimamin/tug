//! `GET /v1/events`: the stream of what changed, as server-sent events.

use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tug_client::{Events, Frame};
use tug_core::{EventId, Step};
use tug_protocol::{API_REVISION, Event, EventKind, Hello, Text};
use tug_providers::{PathClass, RequestFacts, read_request};

use crate::bench::{PATIENCE, Setup, frames_until};

/// A ramp that never holds a request back.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// A settings file whose every value here takes effect at a restart and
/// differs from the defaults the bench starts with, so that each reload of
/// it sends an event for each of them and one for the reload.
const WAITING: &str = "[pool]\nhold_seconds = 77\nmax_held = 77\n\
    [pool.storm_ramp]\nenabled = false\n\
    [proxy]\nport = 4999\nhttp1_only = true\nmax_body_bytes = 1000000\n\
    upstream_headers_timeout_ms = 7777\nupstream_body_timeout_ms = 7777\n\
    upstream_max_sockets = 7\nupstream_max_queue = 7\nupstream_queue_timeout_ms = 7777\n";

/// The next frame, which must come within [`PATIENCE`].
async fn next(events: &mut Events) -> Frame {
    tokio::time::timeout(PATIENCE, events.next())
        .await
        .expect("no frame came")
        .unwrap()
        .expect("the stream ended")
}

/// What a request for Opus in `session` says, as the proxy reads it.
fn in_session(session: &str, body: &[u8]) -> RequestFacts {
    let mut headers = HeaderMap::new();
    headers.insert(
        tug_testkit::SESSION_HEADER,
        HeaderValue::from_str(session).unwrap(),
    );
    read_request(&headers, body).unwrap()
}

/// The place of an event's ID in its run.
fn seq(id: &str) -> u64 {
    id.rsplit_once(':').unwrap().1.parse().unwrap()
}

/// The hello a stream that starts after `last` opens with.
fn hello(last: EventId) -> Frame {
    Frame::Hello(Hello {
        run: Text::new(&last.run.to_string()),
        last_event: Text::new(&last.to_string()),
        api_revision: API_REVISION,
    })
}

#[tokio::test]
async fn the_event_stream_shows_an_account_change_and_a_new_session() {
    // A consumer following `/v1/events` observes both an operator's account
    // mutation and a client's first request after the opening `hello` frame.
    let bench = Setup::new()
        .config(NO_RAMP)
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;
    let mut events = bench.client.events(None).await.unwrap();
    let opened = bench.core.subscribe().0;
    assert_eq!(next(&mut events).await, hello(opened));

    bench.client.disable_account(2).await.unwrap();
    let disabled = |frame: &Frame| {
        matches!(
            frame,
            Frame::Event(Event {
                kind: EventKind::Disabled { account: 2 },
                ..
            })
        )
    };
    let frames = frames_until(&mut events, disabled).await;

    let facts = in_session("s-1", br#"{"model":"claude-opus-5","messages":[]}"#);
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(_) = flight.next().await else {
        panic!("the request was not sent");
    };
    let seen = |frame: &Frame| matches!(frame, Frame::Event(Event { kind: EventKind::SessionSeen { session, launch: None }, .. }) if session.as_str() == "s-1");
    let more = frames_until(&mut events, seen).await;

    // Every event of the stream comes after the hello, in the order the
    // state changed, and names the account by its ID alone.
    let ids: Vec<u64> = frames
        .iter()
        .chain(&more)
        .map(|frame| {
            let Frame::Event(event) = frame else {
                panic!("not an event: {frame:?}");
            };
            seq(event.id.as_str())
        })
        .collect();
    assert!(ids.iter().all(|id| *id > opened.seq), "{ids:?}");
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
    let Some(Frame::Event(event)) = frames.last() else {
        panic!("no event");
    };
    assert_eq!(event.at.to_string(), "2026-11-28T09:30:00.000Z");
    assert!(!format!("{frames:?}{more:?}").contains("spare"));
}

#[tokio::test]
async fn a_stream_starts_with_hello_and_a_stale_last_event_id_gets_reset_first() {
    let bench = Setup::new().account(1, "work").start().await;
    bench.client.disable_account(1).await.unwrap();
    let last = bench.core.subscribe().0;

    // With no ID, and with the ID of the server's last event: the stream
    // goes on from there, and opens with hello.
    let mut events = bench.client.events(None).await.unwrap();
    assert_eq!(next(&mut events).await, hello(last));
    let mut events = bench.client.events(Some(&last.to_string())).await.unwrap();
    assert_eq!(next(&mut events).await, hello(last));

    // An ID inside the same run's 4,096-event ring buffer replays the missed
    // event after `hello` without a `reset`.
    let behind = format!("{}:{}", last.run, last.seq - 1);
    let mut replayed = bench.client.events(Some(&behind)).await.unwrap();
    assert_eq!(next(&mut replayed).await, hello(last));
    let Frame::Event(missed) = next(&mut replayed).await else {
        panic!("expected replayed event after hello");
    };
    assert_eq!(missed.id.as_str(), last.to_string());
    assert_eq!(missed.kind, EventKind::Disabled { account: 1 });

    // Query parameter `?after=` replays identically when `Last-Event-ID` is absent.
    let mut query_stream = UnixStream::connect(&bench.socket).await.unwrap();
    let query_req = format!(
        "GET /v1/events?after={} HTTP/1.1\r\nhost: localhost\r\n\r\n",
        behind.replace(':', "%3A")
    );
    query_stream.write_all(query_req.as_bytes()).await.unwrap();
    let expected_replay = format!("id: {last}\nevent: account.disabled\n");
    let query_text = read_until(&mut query_stream, String::new(), &expected_replay).await;
    assert!(!query_text.contains("event: reset"), "{query_text}");

    // An ID of another run or one that is no ID cannot be replayed, so the
    // reader gets `reset` followed by `hello`.
    for stale in ["00000000:1", "not an event"] {
        let mut events = bench.client.events(Some(stale)).await.unwrap();
        assert_eq!(next(&mut events).await, Frame::Reset, "{stale}");
        assert_eq!(next(&mut events).await, hello(last), "{stale}");
    }

    // On the wire: the head, a reset with no ID for another run, the hello with
    // the last event's ID, and then an event with its own.
    let mut stream = UnixStream::connect(&bench.socket).await.unwrap();
    let request = "GET /v1/events HTTP/1.1\r\nhost: localhost\r\nlast-event-id: 00000000:1\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    let head = read_until(&mut stream, String::new(), "event: hello").await;
    let lower = head.to_ascii_lowercase();
    assert!(lower.starts_with("http/1.1 200 ok\r\n"), "{head}");
    assert!(
        lower.contains("\r\ncontent-type: text/event-stream\r\n"),
        "{head}"
    );
    assert!(lower.contains("\r\ncache-control: no-store\r\n"), "{head}");
    let reset = "event: reset\ndata: {}\n\n";
    let hello = format!(
        "id: {last}\nevent: hello\ndata: {{\"run\":\"{}\",\"last_event\":\"{last}\",\"api_revision\":{API_REVISION}}}\n\n",
        last.run
    );
    let text = read_until(&mut stream, head, &hello).await;
    let at = text.find(reset).expect("no reset");
    assert!(at < text.find(&hello).unwrap(), "{text}");
    assert!(!text[..at].contains("id: "), "{text}");

    bench.client.enable_account(1).await.unwrap();
    let enabled = bench.core.subscribe().0;
    let frame = format!(
        "id: {enabled}\nevent: account.enabled\ndata: {{\"id\":\"{enabled}\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"account.enabled\",\"account\":1}}\n\n"
    );
    read_until(&mut stream, text, &frame).await;
}

/// What `stream` gives after `read` until `wanted` is in it.
async fn read_until(stream: &mut UnixStream, mut read: String, wanted: &str) -> String {
    let started = Instant::now();
    let mut buffer = vec![0; 4096];
    while !read.contains(wanted) {
        assert!(
            started.elapsed() < PATIENCE,
            "never came: {wanted:?} in {read}"
        );
        let count = tokio::time::timeout(PATIENCE, stream.read(&mut buffer))
            .await
            .expect("nothing came")
            .unwrap();
        assert!(count > 0, "the stream closed before {wanted:?} in {read}");
        read.push_str(std::str::from_utf8(&buffer[..count]).unwrap());
    }
    read
}

#[tokio::test]
async fn a_reader_that_falls_256_events_behind_is_disconnected() {
    // The reader stops reading while thousands of events go out, more than the
    // socket holds and the 256 the core keeps for a reader. The server then
    // ends the stream, and the reader that comes back with the last ID it saw
    // is told to load its lists again.
    let bench = Setup::new().start().await;
    let mut events = bench.client.events(None).await.unwrap();
    let opened = bench.core.subscribe().0;
    assert_eq!(next(&mut events).await, hello(opened));

    bench.write_config(WAITING);
    for _ in 0..400 {
        let reloaded = bench.core.reload().await.unwrap();
        assert!(matches!(reloaded, tug_core::Reloaded::InForce { .. }));
    }
    let after = bench.core.subscribe().0;
    let sent = after.seq - opened.seq;
    assert!(sent > 4_000, "{sent}");

    let mut read: u64 = 0;
    let mut seen = None;
    loop {
        let frame = tokio::time::timeout(PATIENCE, events.next())
            .await
            .expect("the stream neither went on nor ended")
            .unwrap();
        match frame {
            Some(Frame::Event(event)) => {
                read += 1;
                seen = Some(event.id);
            }
            Some(other) => panic!("not an event: {other:?}"),
            None => break,
        }
    }
    assert!(read > 0 && read < sent, "{read} of {sent}");
    let seen = seen.unwrap();
    assert!(seq(seen.as_str()) < after.seq, "{seen} of {after}");

    let mut again = bench.client.events(Some(seen.as_str())).await.unwrap();
    assert_eq!(next(&mut again).await, Frame::Reset);
    assert_eq!(next(&mut again).await, hello(after));
}

#[tokio::test]
async fn a_stop_ends_every_stream_inside_the_two_seconds() {
    // Tug's stop without a drain cuts the stream in flight. A stream never ends
    // by itself, so a stop ends it, and every connection with it, well inside
    // the two seconds a reply in hand is given.
    let bench = Setup::new().start().await;
    let mut first = bench.client.events(None).await.unwrap();
    let mut second = bench.client.events(Some("00000000:1")).await.unwrap();
    assert!(matches!(next(&mut first).await, Frame::Hello(_)));
    assert_eq!(next(&mut second).await, Frame::Reset);
    assert!(matches!(next(&mut second).await, Frame::Hello(_)));

    let stopped = Instant::now();
    bench.stop.cancel();
    bench.tasks.close();
    for events in [&mut first, &mut second] {
        let end = tokio::time::timeout(PATIENCE, events.next())
            .await
            .expect("the stream outlived the stop")
            .unwrap();
        assert_eq!(end, None);
    }
    tokio::time::timeout(PATIENCE, bench.tasks.wait())
        .await
        .expect("an API task outlived the stop");
    let waited = stopped.elapsed();
    assert!(waited < Duration::from_secs(2), "{waited:?}");
    assert!(!bench.socket.exists());
}
