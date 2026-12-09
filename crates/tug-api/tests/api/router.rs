//! The router: a path or a method no route serves, and a body the route
//! cannot take.

use std::io::ErrorKind;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tug_protocol::ErrorCode;
use tug_testkit::clock_held;

use crate::bench::{STEP, Setup, parse, raw_within, request};

#[tokio::test]
async fn an_unknown_route_is_a_404_problem() {
    // An unclaimed path under the control prefix is answered here with a
    // problem of its own, and so is a near miss, a path with a trailing slash
    // and one that spells the prefix with an escape.
    let bench = Setup::new().start().await;
    let paths = [
        "/v1/serverr",
        "/v1",
        "/v1/",
        "/v1/server/",
        "/%761/server",
        "/v1\\server",
        "/",
        "/v2/server",
        "/v1/launches/7",
        "/v1/launches/7/end/now",
    ];
    for path in paths {
        let reply = bench.raw(&request("GET", path, None)).await;
        assert_eq!(reply.status, 404, "{path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::NotFound, "{path}");
        assert_eq!(problem.title.as_str(), "no such route; check the path");
        assert_eq!(problem.detail, None, "{path}");
    }
    // The real routes answer as before.
    assert!(bench.client.server().await.is_ok());
}

#[tokio::test]
async fn a_method_a_route_does_not_take_is_a_405_problem_that_names_the_methods_it_does() {
    // Known paths called with an unsupported method return `405` with an
    // `Allow` header listing the accepted methods.
    let bench = Setup::new().start().await;
    let cases = [
        ("POST", "/v1/server", "GET,HEAD"),
        ("DELETE", "/v1/accounts", "GET,HEAD,POST"),
        ("GET", "/v1/launches", "POST"),
        ("PUT", "/v1/launches/7/end", "POST"),
    ];
    for (method, path, allow) in cases {
        let reply = bench.raw(&request(method, path, Some("{}"))).await;
        assert_eq!(reply.status, 405, "{method} {path}");
        assert_eq!(reply.header("allow"), Some(allow), "{method} {path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::MethodNotAllowed);
        assert_eq!(
            problem.title.as_str(),
            "the path does not take this method; the Allow header names those it takes"
        );
        assert_eq!(problem.detail, None);
    }
}

#[tokio::test]
async fn a_body_over_64_kib_is_refused() {
    // Request bodies are capped at 64 KiB.
    let bench = Setup::new().start().await;
    let over = format!(
        r#"{{"client":"claude-code","cwd":"{}","pid":1,"mode":"mitm"}}"#,
        "a".repeat(64 * 1024)
    );
    // Declared by its length: refused before it is read.
    let reply = bench
        .raw(&request("POST", "/v1/launches", Some(&over)))
        .await;
    assert_body_over(&reply);
    // Sent in chunks with no length: refused once 64 KiB have come.
    let mut chunked = b"POST /v1/launches HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
        transfer-encoding: chunked\r\n\r\n"
        .to_vec();
    for piece in over.as_bytes().chunks(4096) {
        chunked.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
        chunked.extend_from_slice(piece);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    assert_body_over(&bench.raw(&chunked).await);
    assert!(bench.disk.saved().is_empty());

    // A body of 64 KiB exactly is read and served.
    let head = r#"{"client":"claude-code","cwd":"/work","pid":1,"mode":"mitm"}"#;
    let exact = format!("{head}{}", " ".repeat(64 * 1024 - head.len()));
    assert_eq!(exact.len(), 64 * 1024);
    let reply = bench
        .raw(&request("POST", "/v1/launches", Some(&exact)))
        .await;
    assert_eq!(reply.status, 201);
}

fn assert_body_over(reply: &crate::bench::Raw) {
    assert_eq!(reply.status, 400);
    let problem = reply.problem();
    assert_eq!(problem.code, ErrorCode::BadRequest);
    assert_eq!(problem.detail.unwrap().as_str(), "the body is over 64 KiB");
}

#[tokio::test]
async fn a_body_that_is_not_the_json_the_route_takes_is_a_400_problem() {
    let bench = Setup::new().start().await;
    let cases = [
        (
            "/v1/accounts",
            "",
            "the route takes a JSON body, and the body is empty",
        ),
        (
            "/v1/accounts",
            "name=work",
            "the body is not JSON (line 1, column 2)",
        ),
        (
            "/v1/launches",
            r#"{"client":"claude-code","cwd":"/w","pid":"secret-text","mode":"mitm"}"#,
            "the body's JSON is not what the route takes (line 1, column 54)",
        ),
        (
            "/v1/launches",
            r#"{"client":"other-cli","cwd":"/w","pid":1,"mode":"mitm"}"#,
            "the body's JSON is not what the route takes (line 1, column 21)",
        ),
        (
            "/v1/launches/7/end",
            "{\"signal\":",
            "the body's JSON ends too soon (line 1, column 10)",
        ),
    ];
    for (path, body, detail) in cases {
        let reply = bench.raw(&request("POST", path, Some(body))).await;
        assert_eq!(reply.status, 400, "{body}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::BadRequest, "{body}");
        assert_eq!(problem.detail.unwrap().as_str(), detail, "{body}");
        assert!(!String::from_utf8_lossy(&reply.bytes).contains("secret-text"));
    }
    assert!(bench.disk.saved().is_empty());
}

#[tokio::test]
async fn a_body_declared_over_64_kib_is_refused_before_it_is_read() {
    // Only the head is sent: the length it declares is enough.
    let bench = Setup::new().start().await;
    let head = b"POST /v1/launches HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
        content-type: application/json\r\ncontent-length: 65537\r\n\r\n";
    let reply = raw_within(&bench.socket, head, Duration::from_secs(2)).await;
    assert_body_over(&reply);
}

#[tokio::test(start_paused = true)]
async fn a_body_that_does_not_arrive_within_10_seconds_is_refused() {
    // The clock is paused. Left to itself it moves on to the next timer
    // whenever every task waits, also while bytes are on their way, so it
    // is held for the whole exchange and the test moves it: no reply one
    // step before 10 seconds, and the refusal at 10.
    let bench = Setup::new().start().await;
    let head = b"POST /v1/launches HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
        content-type: application/json\r\ncontent-length: 10\r\n\r\n{\"pid\"";
    let before = bench.tasks.len();
    let sent = tokio::time::Instant::now();
    let reply = clock_held(async {
        let stream = UnixStream::connect(&bench.socket).await.unwrap();
        let (mut reading, mut writing) = stream.into_split();
        writing.write_all(head).await.unwrap();
        // The API takes the connection and reads the head, which is in its
        // socket already, and starts its wait for the rest of the body.
        bench.tasks_rise_above(before).await;
        settle().await;
        let limit = Duration::from_secs(10);
        tokio::time::advance(limit - STEP).await;
        settle().await;
        let mut early = [0; 1];
        assert!(
            matches!(reading.try_read(&mut early), Err(error) if error.kind() == ErrorKind::WouldBlock),
            "answered before 10 seconds"
        );
        tokio::time::advance(STEP).await;
        let mut bytes = Vec::new();
        reading.read_to_end(&mut bytes).await.unwrap();
        drop(writing);
        parse(bytes)
    })
    .await;
    assert_eq!(sent.elapsed(), Duration::from_secs(10));
    assert_eq!(reply.status, 400);
    let problem = reply.problem();
    assert_eq!(problem.code, ErrorCode::BadRequest);
    assert_eq!(
        problem.detail.unwrap().as_str(),
        "the body did not arrive within 10 seconds"
    );
}

/// Lets every task that can run, run, while the clock stands still: each
/// yield lets the runtime poll its sockets first.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}
