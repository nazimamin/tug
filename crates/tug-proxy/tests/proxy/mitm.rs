//! MITM mode: a `CONNECT` for the intercepted host, TLS with the local
//! chain, and HTTP/1.1 or HTTP/2 inside it, every request on the request
//! path; the self-test host; and the upgrades the proxy never sends up.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tug_core::{Event, LaunchId, Stamped};
use tug_providers::CORRELATION_HEADER;
use tug_testkit::{AccountId, Gate, Reply, Rule, SESSION_HEADER, Window};

use crate::bench::{
    Bench, PATIENCE, STEP, STREAM, Setup, WHOLE, clock_held, eventually, sent, whole,
};
use crate::through::{BOTH, H2, HTTP11, INTERCEPTED, Mitm, chosen, connect, tls};

const TOKEN: &str = "5d0c6a3e9f1b2c4d7e8f9a0b1c2d3e4f5d0c6a3e9f1b2c4d7e8f9a0b1c2d3e4f";

/// A completion through `mitm` with the client's own credentials beside it,
/// which never go up.
fn completion(mitm: &Mitm, body: &'static str, session: &str) -> Request<Full<Bytes>> {
    mitm.to("/v1/messages?beta=true")
        .header("authorization", "Bearer the-clients-own")
        .header("x-api-key", "sk-the-clients-own")
        .header("content-type", "application/json")
        .header(SESSION_HEADER, session)
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap()
}

/// The sessions the core saw opened, with their launches.
fn opened(
    events: &mut tokio::sync::broadcast::Receiver<Arc<Stamped>>,
) -> Vec<(String, Option<LaunchId>)> {
    sent(events)
        .into_iter()
        .filter_map(|event| {
            if let Event::SessionSeen { session, launch } = event {
                Some((session.as_str().to_owned(), launch))
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn mitm_http11_serves_a_request_with_the_accounts_token() {
    // Over HTTP/1.1 MITM, authorization is injected, the client API-key header
    // is dropped, and the tunnel stays alive for subsequent requests. The
    // launch token rides in the `CONNECT` Basic password.
    let bench = Setup::new(&["a"]).launch(7, TOKEN).start().await;
    let mut events = bench.events();
    let credentials = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("tug:{TOKEN}"))
    );
    let mut mitm = Mitm::open(&bench, &[HTTP11], Some(&credentials)).await;
    assert!(!mitm.is_http2());
    for session in ["mitm-1", "mitm-2"] {
        let request = completion(&mitm, WHOLE, session);
        let answer = whole(mitm.send(request).await.unwrap()).await.unwrap();
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
        assert!(answer.header(CORRELATION_HEADER.as_str()).is_some());
        assert!(
            answer.text().contains("\"type\":\"message\""),
            "{}",
            answer.text()
        );
    }
    let ups = bench.fake.requests();
    assert_eq!(ups.len(), 2, "both requests went on the one tunnel");
    for up in &ups {
        assert_eq!(up.path, "/v1/messages?beta=true");
        assert_eq!(up.account, Some(AccountId::new("a")), "the account's token");
        assert_ne!(up.header("authorization"), Some("Bearer the-clients-own"));
        assert_eq!(up.header("x-api-key"), None);
        assert_eq!(up.body, WHOLE.as_bytes());
    }
    let launch = Some(LaunchId::from(7));
    assert_eq!(
        opened(&mut events),
        [("mitm-1".to_owned(), launch), ("mitm-2".to_owned(), launch)]
    );

    // A tunnel with no credentials, or with ones the core does not know,
    // is served with no launch, never refused.
    let mut stranger = Mitm::open(&bench, &[HTTP11], Some("Basic dHVnOm5vdC1hLWxhdW5jaA==")).await;
    let answer = whole(
        stranger
            .send(completion(&stranger, WHOLE, "stray-1"))
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    let mut bare = Mitm::open(&bench, &[HTTP11], None).await;
    let answer = whole(bare.send(completion(&bare, WHOLE, "bare-1")).await.unwrap())
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    let after = opened(&mut events);
    assert_eq!(
        after,
        [("stray-1".to_owned(), None), ("bare-1".to_owned(), None)]
    );
}

#[tokio::test]
async fn mitm_http2_serves_two_streams_and_a_reset_of_one_leaves_the_other() {
    // "MITM h2: authorization injected, x-api-key dropped": h2 is chosen when
    // the client offers it, and a spent window on one account is resent on the
    // other inside the tunnel ("a quota-429 on one account is transparently
    // retried on another").
    let bench = Setup::new(&["a", "b"]).start().await;
    let mut mitm = Mitm::open(&bench, BOTH, None).await;
    assert!(mitm.is_http2());
    bench.fake.script(Rule::for_account(
        &AccountId::new("a"),
        Reply::WindowSpent {
            window: Window::Weekly,
            retry_after: 3600,
            resets_at: 4_000_000_000,
        },
    ));
    let first = whole(mitm.send(completion(&mitm, WHOLE, "h2-1")).await.unwrap())
        .await
        .unwrap();
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(bench.served(), ["a", "b"]);
    for up in bench.fake.requests() {
        assert_eq!(up.header("x-api-key"), None);
        assert_ne!(up.header("authorization"), Some("Bearer the-clients-own"));
    }

    // Two streams at once: one stalls after its first event, and the other
    // is served whole beside it.
    bench.fake.script(Rule::next(Reply::StallStream));
    let mut stalled_sender = mitm.stream();
    let stalled = tokio::time::timeout(
        PATIENCE,
        stalled_sender.send_request(completion(&mitm, STREAM, "h2-2")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stalled.status(), StatusCode::OK);
    let mut stalled = stalled.into_body();
    let first_event = tokio::time::timeout(PATIENCE, stalled.frame())
        .await
        .unwrap();
    assert!(matches!(first_event, Some(Ok(_))));
    let beside = whole(mitm.send(completion(&mitm, WHOLE, "h2-3")).await.unwrap())
        .await
        .unwrap();
    assert_eq!(beside.status, StatusCode::OK);

    // "a cancelled stream does not strand the request handler": the client
    // resets the stalled stream, and its upstream connection closes. The
    // connection to the proxy goes on serving.
    let open = bench.fake.connections().open;
    drop(stalled);
    eventually("the reset stream's upstream connection closes", || {
        bench.fake.connections().open == open - 1
    })
    .await;
    let after = whole(mitm.send(completion(&mitm, WHOLE, "h2-4")).await.unwrap())
        .await
        .unwrap();
    assert_eq!(after.status, StatusCode::OK);
    assert!(!mitm.driver.is_finished(), "the reset ended the connection");

    // HTTP/2 accepts header lists up to 64 KiB (larger than hyper's 16 KiB default).
    let mut large = completion(&mitm, WHOLE, "h2-5");
    let value = http::HeaderValue::from_str(&"x".repeat(32 * 1024)).unwrap();
    large.headers_mut().insert("x-large", value);
    let answer = whole(mitm.send(large).await.unwrap()).await.unwrap();
    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn a_reset_stream_stops_its_request_before_another_account_is_tried() {
    // "MITM h2: a cancelled request stops the retry ladder instead of spending
    // every account": the first account's reply is held until the client has
    // reset its stream, and is one that would send the request to the second
    // account.
    let bench = Setup::new(&["a", "b"]).start().await;
    let gate = Gate::new();
    bench
        .fake
        .script(Rule::next(Reply::ServerError { status: 529 }).held_by(&gate));
    let mut mitm = Mitm::open(&bench, &[H2], None).await;
    assert!(mitm.is_http2());
    let mut sender = mitm.stream();
    let request = completion(&mitm, WHOLE, "ladder-1");
    let sending = tokio::spawn(async move { sender.send_request(request).await });
    eventually("the first account's reply is held", || gate.held() == 1).await;
    sending.abort();
    // The reset reaches the proxy, which drops the request and with it the
    // upstream connection that waits for the held reply.
    eventually("the held request's upstream connection closes", || {
        bench.fake.connections().open == 0
    })
    .await;
    gate.open();
    let next = whole(
        mitm.send(completion(&mitm, WHOLE, "ladder-2"))
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(next.status, StatusCode::OK);
    let ups = bench.fake.requests();
    assert_eq!(
        ups.len(),
        2,
        "the reset request was tried again: {:?}",
        bench.served()
    );
}

#[tokio::test]
async fn http1_only_offers_no_h2() {
    // `mitm.http1Only`: the tunnel offers `http/1.1` alone, so a client that
    // offers both speaks HTTP/1.1, and is served. Without the setting the same
    // client gets HTTP/2.
    let bench = Setup::new(&["a"]).http1_only().start().await;
    let mut mitm = Mitm::open(&bench, BOTH, None).await;
    assert!(!mitm.is_http2());
    let answer = whole(
        mitm.send(completion(&mitm, WHOLE, "h1-only"))
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    let (answered, stream) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert_eq!(answered.status, 200);
    let refused = tls(stream, &bench.ca, INTERCEPTED, &[H2]).await;
    assert!(refused.is_err(), "h2 alone was accepted: {refused:?}");

    let both = Setup::new(&["a"]).start().await;
    assert!(Mitm::open(&both, BOTH, None).await.is_http2());
}

/// What the self-test answers for a `GET` of `path` through a tunnel to
/// `target`, and the protocol it spoke.
async fn self_test(
    bench: &Bench,
    target: &str,
    path: &str,
) -> (Option<Vec<u8>>, crate::bench::Answer) {
    let (answered, stream) = connect(bench.client.address, target).await;
    assert_eq!(answered.status, 200, "{target}: {answered:?}");
    let tls = tls(stream, &bench.ca, "www.example.org", BOTH)
        .await
        .unwrap();
    let protocol = chosen(&tls);
    let mut mitm = Mitm::over(tls).await;
    let request = Request::get(path)
        .header("host", "www.example.org")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let answer = whole(mitm.send(request).await.unwrap()).await.unwrap();
    (protocol, answer)
}

#[tokio::test]
async fn the_self_test_host_answers_inside_tls() {
    // "CONNECT to the test host is intercepted and answered locally (proxy + CA
    // proof)": the certificate is trusted through `ca.pem`, and the answer
    // names the path. HTTP/1.1 alone host offers. No account takes part: the
    // fake sees nothing.
    let bench = Setup::new(&["a"]).start().await;
    let (protocol, answer) = self_test(&bench, "www.example.org:443", "/hello?x=1").await;
    assert_eq!(protocol.as_deref(), Some(HTTP11));
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("content-type"), Some("application/json"));
    assert_eq!(answer.header("connection"), Some("close"));
    assert_eq!(
        answer.json(),
        json!({"tug": "mitm-proxy-ok", "host": "www.example.org", "path": "/hello?x=1"})
    );
    // A differently cased test host with a root dot is still the test host, on
    // any port.
    for target in ["WWW.EXAMPLE.ORG.:443", "www.example.org:8443"] {
        let (_, answer) = self_test(&bench, target, "/upper").await;
        assert_eq!(answer.json()["tug"], "mitm-proxy-ok", "{target}");
        assert_eq!(answer.json()["path"], "/upper", "{target}");
    }
    assert!(bench.fake.requests().is_empty());

    // And a target the proxy cannot dial is a 400 that closes the connection.
    for bad in [
        "example.org:0",
        "host:65536",
        "a*b:443",
        "[::1]x",
        "http://www.example.org:443/",
    ] {
        let (answered, mut stream) = connect(bench.client.address, bad).await;
        assert_eq!(answered.status, 400, "{bad}");
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "{bad}: the connection stayed open");
    }
}

#[tokio::test]
async fn a_client_that_does_not_trust_the_authority_gets_no_reply() {
    // A handshake that fails drops the connection with no reply, and the proxy
    // goes on serving: a client trusting another authority refuses the proxy's
    // certificate.
    let bench = Setup::new(&["a"]).start().await;
    let stranger = Setup::new(&["a"]).start().await;
    let (answered, stream) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert_eq!(answered.status, 200);
    assert!(tls(stream, &stranger.ca, INTERCEPTED, BOTH).await.is_err());
    // A name the certificate does not list is refused by the client too.
    let (_, stream) = connect(bench.client.address, &format!("{INTERCEPTED}:443")).await;
    assert!(tls(stream, &bench.ca, "other.example", BOTH).await.is_err());
    let mut mitm = Mitm::open(&bench, BOTH, None).await;
    let answer = whole(mitm.send(completion(&mitm, WHOLE, "after")).await.unwrap())
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a"]);
}

/// Whether `waited` is `seconds`, read to within one [`STEP`].
fn about(waited: Duration, seconds: u64) -> bool {
    let seconds = Duration::from_secs(seconds);
    (seconds..=seconds + STEP).contains(&waited)
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_is_closed_when_its_client_goes_quiet() {
    // `HANDSHAKE_TIMEOUT_MS`: a client that sends `CONNECT` and then nothing
    // holds no tunnel past 30 seconds. An intercepted HTTP/1.1 connection is
    // kept for 120 seconds between requests, as the base listener is. Tokio's
    // clock is paused. It is held while bytes travel, so that each wait starts
    // on the clock as the proxy sends its last byte, and each wait ends when
    // the proxy's task for the tunnel does, which no socket delays.
    let bench = Setup::new(&["a"]).start().await;
    let before = bench.tasks.len();
    let started = tokio::time::Instant::now();
    let (answered, mut quiet) =
        clock_held(connect(bench.client.address, &format!("{INTERCEPTED}:443"))).await;
    assert_eq!(answered.status, 200);
    bench.tasks_fall_to(before).await;
    let waited = started.elapsed();
    assert!(about(waited, 30), "a handshake was waited for {waited:?}");

    let (mut mitm, started) = clock_held(async {
        let mut rest = Vec::new();
        quiet.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
        let mut mitm = Mitm::open(&bench, &[HTTP11], None).await;
        let answer = whole(mitm.send(completion(&mitm, WHOLE, "idle")).await.unwrap())
            .await
            .unwrap();
        assert_eq!(answer.status, StatusCode::OK);
        (mitm, tokio::time::Instant::now())
    })
    .await;
    bench.tasks_fall_to(before).await;
    let waited = started.elapsed();
    assert!(about(waited, 120), "an idle tunnel was kept {waited:?}");
    clock_held(&mut mitm.driver).await.unwrap();
}

#[tokio::test]
async fn an_upgrade_is_refused_and_never_sent_upstream() {
    // Pooled-path upgrades (and HTTP/2 `CONNECT`) are never sent up with a
    // pooled token: they get 501 in base-URL mode, inside an HTTP/1.1 tunnel,
    // and as a `CONNECT` stream inside an HTTP/2 tunnel, where the reply
    // carries no `connection`. Client-credential HTTP/1.1 upgrades are
    // relayed instead (tested in `upgrade.rs`).
    let bench = Setup::new(&["a"]).start().await;
    let upgrade = |request: http::request::Builder| {
        request
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
            .unwrap()
    };
    let direct = bench
        .client
        .call(upgrade(bench.client.to("/v1/messages")))
        .await
        .unwrap();
    assert_eq!(direct.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(direct.header("connection"), Some("close"));

    let mut http1 = Mitm::open(&bench, &[HTTP11], None).await;
    let request = upgrade(http1.to("/v1/messages"));
    let tunnelled = whole(http1.send(request).await.unwrap()).await.unwrap();
    assert_eq!(tunnelled.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(tunnelled.header("connection"), Some("close"));

    let http2 = Mitm::open(&bench, &[H2], None).await;
    assert!(http2.is_http2());
    let request = Request::builder()
        .method(Method::CONNECT)
        .uri(format!("{INTERCEPTED}:443"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let mut sender = http2.stream();
    let answer = tokio::time::timeout(PATIENCE, sender.send_request(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(answer.headers().get("connection"), None);
    assert!(
        bench.fake.requests().is_empty(),
        "an upgrade went up: {:?}",
        bench.fake.requests()
    );
}
