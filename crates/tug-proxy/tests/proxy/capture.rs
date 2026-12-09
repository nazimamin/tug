//! The capture line: one line at `debug` for each request the request path
//! classifies, which the live proof reads, and the line a pass-through tunnel
//! leaves, which names its host and nothing that went through it.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use base64::Engine;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::Full;
use hyper::body::Frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing_subscriber::filter::LevelFilter;
use tug_providers::CORRELATION_HEADER;
use tug_testkit::{AGENT_HEADER, LogCapture, SESSION_HEADER};

use crate::bench::{Answer, PATIENCE, STREAM, Setup, eventually, whole};
use crate::through::{H2, Mitm, connect_with};

/// What every header value, query, key in a path and body below carries.
/// Upper case and digits, so that no path shape keeps it as a word.
const MARK: &str = "M4RK3R";

/// The module whose lines are the capture.
const CAPTURE: &str = " tug_proxy::path::capture: ";

/// Every line logged on this thread while it is held, written as `tug serve`
/// writes its log: `tracing_subscriber`'s plain text at `level`. The test
/// kit's capture keeps every line on for this thread, whichever thread
/// reached it first.
struct Log {
    text: Arc<Mutex<Vec<u8>>>,
    _capture: LogCapture,
}

impl Log {
    fn at(level: LevelFilter) -> Log {
        let text = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer(Arc::clone(&text));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_writer(move || writer.clone())
            .finish();
        Log {
            text,
            _capture: LogCapture::of(subscriber),
        }
    }

    fn text(&self) -> String {
        let bytes = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).unwrap()
    }

    /// The capture lines so far, each as its fields by name, read as the
    /// live proof's reader reads them: every word that holds `=` is a field.
    fn captured(&self) -> Vec<BTreeMap<String, String>> {
        self.text()
            .lines()
            .filter(|line| line.contains(CAPTURE))
            .map(|line| {
                line.split_whitespace()
                    .filter_map(|word| word.split_once('='))
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
                    .collect()
            })
            .collect()
    }
}

#[derive(Clone)]
struct Writer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `request` with a marked value in each header a client keeps its secrets
/// in, and its own request ID, which is a value too.
fn marked(request: http::request::Builder) -> http::request::Builder {
    request
        .header("authorization", format!("Bearer {MARK}-bearer"))
        .header("x-api-key", format!("{MARK}-key"))
        .header("cookie", format!("c={MARK}-cookie"))
        .header("x-request-id", format!("{MARK}-request"))
}

/// The names of `request`'s headers, sorted, with the one hyper's client
/// adds for its body: `content-length`, or `transfer-encoding` for a body
/// that states no length.
fn names<B>(request: &Request<B>, added: Option<&'static str>) -> String {
    let mut names: Vec<&str> = request.headers().keys().map(|name| name.as_str()).collect();
    names.extend(added);
    names.sort_unstable();
    names.join(",")
}

/// A body of one frame that states no length, so that hyper's client sends
/// it chunked, as a client that streams its body does.
struct Unsized(Option<Bytes>);

impl Unsized {
    fn new(body: &str) -> Unsized {
        Unsized(Some(Bytes::from(body.to_owned())))
    }
}

impl hyper::body::Body for Unsized {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(self.get_mut().0.take().map(|bytes| Ok(Frame::data(bytes))))
    }
}

const SIZED: Option<&str> = Some("content-length");
const CHUNKED: Option<&str> = Some("transfer-encoding");

/// The headers hyper and the connection may add to a reply after the proxy
/// hands it over.
const ADDED: [&str; 4] = ["content-length", "date", "keep-alive", "transfer-encoding"];

/// Checks one capture line against what was sent and what came back.
fn check(line: &BTreeMap<String, String>, want: &[(&str, &str)], headers: &str, answer: &Answer) {
    for (name, value) in want {
        assert_eq!(
            line.get(*name).map(String::as_str),
            Some(*value),
            "{name}: {line:?}"
        );
    }
    assert_eq!(line["request_headers"], headers, "{line:?}");
    assert_eq!(
        line["reply_status"],
        answer.status.as_u16().to_string(),
        "{line:?}"
    );
    check_reply_names(line, answer);
}

/// The reply's names in the line are sorted, hold the request ID's header,
/// and are those the client got, less any that hyper added.
fn check_reply_names(line: &BTreeMap<String, String>, answer: &Answer) {
    let reply: Vec<String> = line["reply_headers"]
        .split(',')
        .map(str::to_owned)
        .collect();
    let mut sorted = reply.clone();
    sorted.sort_unstable();
    assert_eq!(reply, sorted, "the reply's names are sorted: {line:?}");
    assert!(
        reply.contains(&CORRELATION_HEADER.as_str().to_owned()),
        "{line:?}"
    );
    for name in answer.headers.keys() {
        let named = reply.iter().any(|seen| seen == name.as_str());
        assert!(named || ADDED.contains(&name.as_str()), "{name}: {line:?}");
    }
    for seen in &reply {
        assert!(
            answer.headers.contains_key(seen.as_str()),
            "{seen}: {line:?}"
        );
    }
}

fn basic(credentials: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(credentials)
    )
}

#[tokio::test]
async fn each_request_is_logged_at_debug_by_shape_role_and_header_names_and_never_a_value() {
    let log = Log::at(LevelFilter::DEBUG);
    let bench = Setup::new(&["a"]).allow_loopback().start().await;
    // The core logs the session a request names, as `serve.log` may; the
    // capture line never does.
    let session = "session-7f3a";

    // A completion on the pooled path in base-URL mode, whose body states
    // no length: the line has the length the proxy read.
    let body = format!(
        r#"{{"model":"claude-opus-5","max_tokens":1,"messages":[{{"role":"user","content":"{MARK}"}}]}}"#
    );
    let request = marked(bench.client.to(&format!("/v1/messages?beta={MARK}")))
        .header(SESSION_HEADER, session)
        .header("content-type", "application/json")
        .body(Unsized::new(&body))
        .unwrap();
    let completion = (names(&request, CHUNKED), body.len());
    let completed = whole(bench.client.open(request).await.unwrap())
        .await
        .unwrap();
    assert_eq!(completed.status, StatusCode::OK, "{}", completed.text());

    // A subagent's pooled `GET` with a key in its path, and no body.
    let request = marked(
        bench
            .client
            .to(&format!("/v1/models/{MARK}-model?x={MARK}"))
            .method(Method::GET),
    )
    .header(SESSION_HEADER, session)
    .header(AGENT_HEADER, format!("{MARK}-agent"))
    .body(Full::new(Bytes::new()))
    .unwrap();
    let model_names = names(&request, None);
    let model = bench.client.call(request).await.unwrap();

    // The client's own path, with a key in it: its body goes up unread, so
    // the line has the length it stated.
    let body = format!(r#"{{"key":"{MARK}"}}"#);
    let request = marked(bench.client.to(&format!("/api/eval/sdk-{MARK}?k={MARK}")))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.clone())))
        .unwrap();
    let eval = (names(&request, SIZED), body.len());
    let evaluated = bench.client.call(request).await.unwrap();

    // And one that states no length, which the line cannot know.
    let request = marked(
        bench
            .client
            .to(&format!("/v1/code/sessions/{MARK}-s/events")),
    )
    .header("content-type", "application/json")
    .body(Unsized::new(&format!(r#"{{"events":["{MARK}"]}}"#)))
    .unwrap();
    let events_names = names(&request, CHUNKED);
    let events = whole(bench.client.open(request).await.unwrap())
        .await
        .unwrap();

    // The client's own token refresh, whose body the proxy reads whole.
    let body = format!(r#"{{"grant_type":"refresh_token","refresh_token":"{MARK}-refresh"}}"#);
    let request = marked(bench.client.to("/v1/oauth/token"))
        .header("content-type", "application/json")
        .body(Unsized::new(&body))
        .unwrap();
    let refresh = (names(&request, CHUNKED), body.len());
    let refreshed = whole(bench.client.open(request).await.unwrap())
        .await
        .unwrap();

    // A subagent's stream through an intercepted tunnel on HTTP/2, which
    // carries a marked launch token in its `CONNECT`.
    let launch = basic(&format!("tug:{MARK}-launch"));
    let mut mitm = Mitm::open(&bench, &[H2], Some(&launch)).await;
    assert!(mitm.is_http2());
    let body = STREAM.replace("hi", MARK);
    let request = marked(mitm.to(&format!("/v1/messages?beta={MARK}")))
        .header(SESSION_HEADER, session)
        .header(AGENT_HEADER, format!("{MARK}-agent"))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.clone())))
        .unwrap();
    let tunnelled_names = names(&request, SIZED);
    let streamed = whole(mitm.send(request).await.unwrap()).await.unwrap();
    assert_eq!(streamed.status, StatusCode::OK, "{}", streamed.text());

    // A pass-through tunnel, whose bytes are never read.
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = destination.local_addr().unwrap().to_string();
    let answering = tokio::spawn(async move {
        let (mut stream, _) = destination.accept().await.unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).await.unwrap();
        stream
            .write_all(format!("{MARK}-down").as_bytes())
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        got
    });
    let credentials = [("proxy-authorization", launch.as_str())];
    let early = format!("{MARK}-early");
    let (answered, mut stream) = connect_with(
        bench.client.address,
        &target,
        &credentials,
        early.as_bytes(),
    )
    .await;
    assert_eq!(answered.status, 200, "{answered:?}");
    stream
        .write_all(format!("{MARK}-up").as_bytes())
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    let mut down = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut down))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(down, format!("{MARK}-down").as_bytes());
    assert_eq!(
        answering.await.unwrap(),
        format!("{early}{MARK}-up").as_bytes()
    );
    eventually("the tunnel's line", || {
        log.text().contains("a pass-through tunnel ended")
    })
    .await;

    let lines = log.captured();
    assert_eq!(lines.len(), 6, "one line for each request:\n{}", log.text());
    let length = |n: usize| n.to_string();
    let (completed_length, evaluated_length, events_length, refreshed_length) = (
        length(completed.body.len()),
        length(evaluated.body.len()),
        length(events.body.len()),
        length(refreshed.body.len()),
    );
    let (completion_body, eval_body, refresh_body) =
        (length(completion.1), length(eval.1), length(refresh.1));
    check(
        &lines[0],
        &[
            ("method", "POST"),
            ("path_shape", "/v1/messages"),
            ("class", "completion"),
            ("role", "main"),
            ("request_length", &completion_body),
            ("reply_length", &completed_length),
        ],
        &completion.0,
        &completed,
    );
    check(
        &lines[1],
        &[
            ("method", "GET"),
            ("path_shape", "/v1/models/*"),
            ("class", "pooled"),
            ("role", "subagent"),
            ("request_length", "0"),
        ],
        &model_names,
        &model,
    );
    check(
        &lines[2],
        &[
            ("method", "POST"),
            ("path_shape", "/api/eval/*"),
            ("class", "client_credential"),
            ("role", "main"),
            ("request_length", &eval_body),
            ("reply_length", &evaluated_length),
        ],
        &eval.0,
        &evaluated,
    );
    check(
        &lines[3],
        &[
            ("method", "POST"),
            ("path_shape", "/v1/code/sessions/*/events"),
            ("class", "client_credential"),
            ("role", "main"),
            ("request_length", "none"),
            ("reply_length", &events_length),
        ],
        &events_names,
        &events,
    );
    check(
        &lines[4],
        &[
            ("method", "POST"),
            ("path_shape", "/v1/oauth/token"),
            ("class", "client_token_refresh"),
            ("role", "main"),
            ("request_length", &refresh_body),
            ("reply_length", &refreshed_length),
        ],
        &refresh.0,
        &refreshed,
    );
    // A stream states no length in its head.
    let tunnelled_body = length(STREAM.replace("hi", MARK).len());
    check(
        &lines[5],
        &[
            ("method", "POST"),
            ("path_shape", "/v1/messages"),
            ("class", "completion"),
            ("role", "subagent"),
            ("request_length", &tunnelled_body),
            ("reply_length", "none"),
        ],
        &tunnelled_names,
        &streamed,
    );

    // The tunnel is named by its host and port, and nothing of what went
    // through it, its credentials included, is anywhere in the log.
    let text = log.text();
    let tunnel = text
        .lines()
        .find(|line| line.contains("a pass-through tunnel ended"))
        .unwrap();
    assert!(tunnel.contains(" DEBUG "), "{tunnel}");
    assert!(tunnel.contains(&format!("target={target}")), "{tunnel}");
    for secret in [MARK, &launch[6..]] {
        assert!(!text.contains(secret), "{secret} is in the log:\n{text}");
    }
    let capture: Vec<&str> = text.lines().filter(|line| line.contains(CAPTURE)).collect();
    for line in &capture {
        assert!(!line.contains(session), "{line}");
        assert!(line.contains(" DEBUG "), "{line}");
    }
}
