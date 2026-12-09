//! The reader of the event stream against servers that write raw HTTP/1.1
//! on a socket in a temporary folder, so that each test chooses where the
//! bytes of a frame are cut.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tug_client::{Client, Error, Frame, SOCKET_NAME};
use tug_protocol::{ErrorCode, Event, EventKind, Hello, Timestamp};
use tug_testkit::clock_held;

/// What the server writes after the reply's head.
enum Part {
    /// One chunk of the body, which the client reads apart from the next.
    Chunk(&'static [u8]),
    /// A pause before the next part.
    Wait(Duration),
    /// The body's end.
    End,
}

/// A server that takes one connection, keeps its request's head, and
/// answers `head` and then `parts`.
struct Server {
    _folder: TempDir,
    socket: PathBuf,
    request: Arc<Mutex<String>>,
}

const STREAM: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
     cache-control: no-store\r\ntransfer-encoding: chunked\r\n\r\n";

impl Server {
    fn start(head: &'static str, parts: Vec<Part>) -> Server {
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let request = Arc::new(Mutex::new(String::new()));
        let kept = Arc::clone(&request);
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            *kept.lock().unwrap() = read_head(&mut stream).await;
            stream.write_all(head.as_bytes()).await.unwrap();
            for part in parts {
                write(&mut stream, part).await;
            }
            // Hold the connection until the client lets it go.
            let _ = stream.read(&mut [0; 1]).await;
        });
        Server {
            _folder: folder,
            socket,
            request,
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.socket)
    }

    fn request(&self) -> String {
        self.request.lock().unwrap().to_lowercase()
    }
}

async fn read_head(stream: &mut UnixStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

async fn write(stream: &mut UnixStream, part: Part) {
    match part {
        Part::Chunk(bytes) => {
            let chunk = [format!("{:x}\r\n", bytes.len()).as_bytes(), bytes, b"\r\n"].concat();
            stream.write_all(&chunk).await.unwrap();
        }
        Part::Wait(pause) => tokio::time::sleep(pause).await,
        Part::End => stream.write_all(b"0\r\n\r\n").await.unwrap(),
    }
    stream.flush().await.unwrap();
}

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

const HELLO: &[u8] = b"id: 7f3a09c2:4812\nevent: hello\n\
    data: {\"run\":\"7f3a09c2\",\"last_event\":\"7f3a09c2:4812\",\"api_revision\":3}\n\n";

fn hello() -> Frame {
    Frame::Hello(Hello {
        run: "7f3a09c2".into(),
        last_event: "7f3a09c2:4812".into(),
        api_revision: 3,
    })
}

fn event(id: &str, kind: EventKind) -> Frame {
    Frame::Event(Event {
        id: id.into(),
        at: at("2026-11-28T09:30:00Z"),
        kind,
    })
}

#[tokio::test]
async fn the_event_stream_is_read_frame_by_frame_and_its_end_is_none() {
    let parts = vec![
        Part::Chunk(b"event: reset\ndata: {}\n\n"),
        Part::Chunk(HELLO),
        // One event cut inside its data line, and its blank line alone.
        Part::Chunk(
            b"id: 7f3a09c2:4813\nevent: account.resting\n\
              data: {\"id\":\"7f3a09c2:4813\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"acc",
        ),
        Part::Chunk(
            b"ount.resting\",\"account\":1795858200001,\"until\":\"2026-11-28T14:00:00.000Z\"}\n",
        ),
        Part::Chunk(b"\n"),
        // Two frames in one read: a type this side does not know, with
        // CRLF line ends, and one with no field beside its type.
        Part::Chunk(
            b"id: 7f3a09c2:4814\r\nevent: rule.matched\r\n\
              data: {\"id\":\"7f3a09c2:4814\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"rule.matched\",\"rule\":4}\r\n\r\n\
              id: 7f3a09c2:4815\nevent: settings.reloaded\n\
              data: {\"id\":\"7f3a09c2:4815\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"settings.reloaded\"}\n\n",
        ),
        // A frame the end cuts short is no frame.
        Part::Chunk(b"id: 7f3a09c2:4816\nevent: account.added\ndata: {\"id\""),
        Part::End,
    ];
    let server = Server::start(STREAM, parts);
    let mut events = server.client().events(Some("7f3a09c2:4000")).await.unwrap();

    assert_eq!(events.next().await.unwrap(), Some(Frame::Reset));
    assert_eq!(events.next().await.unwrap(), Some(hello()));
    let resting = EventKind::Resting {
        account: 1_795_858_200_001,
        until: at("2026-11-28T14:00:00Z"),
    };
    assert_eq!(
        events.next().await.unwrap(),
        Some(event("7f3a09c2:4813", resting))
    );
    assert_eq!(
        events.next().await.unwrap(),
        Some(event("7f3a09c2:4814", EventKind::Unknown))
    );
    assert_eq!(
        events.next().await.unwrap(),
        Some(event("7f3a09c2:4815", EventKind::Reloaded))
    );
    assert_eq!(events.next().await.unwrap(), None);
    assert_eq!(events.next().await.unwrap(), None);

    let request = server.request();
    assert!(
        request.starts_with("get /v1/events http/1.1\r\n"),
        "{request}"
    );
    for header in [
        "host: localhost",
        "accept: text/event-stream",
        "last-event-id: 7f3a09c2:4000",
    ] {
        assert!(request.contains(&format!("\r\n{header}\r\n")), "{request}");
    }
}

/// Unlike every other call, the stream has no limit on the whole exchange:
/// a quiet server is a pool where nothing changed. The paused clock moves on
/// to the next timer whenever every task waits, also while bytes are on
/// their way, so it is held while the head and the hello travel: the
/// server's quiet hour starts as the test reads the hello. Past that, the
/// server's hour is the one timer left.
#[tokio::test(start_paused = true)]
async fn the_event_stream_waits_as_long_as_the_server_is_quiet() {
    let parts = vec![
        Part::Chunk(HELLO),
        Part::Wait(Duration::from_secs(3600)),
        Part::Chunk(
            b"id: 7f3a09c2:4813\nevent: account.added\n\
              data: {\"id\":\"7f3a09c2:4813\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"account.added\",\"account\":7}\n\n",
        ),
        Part::End,
    ];
    let server = Server::start(STREAM, parts);
    let (mut events, started) = clock_held(async {
        let mut events = server.client().events(None).await.unwrap();
        assert_eq!(events.next().await.unwrap(), Some(hello()));
        (events, tokio::time::Instant::now())
    })
    .await;
    assert_eq!(
        events.next().await.unwrap(),
        Some(event("7f3a09c2:4813", EventKind::Added { account: 7 }))
    );
    assert_eq!(started.elapsed(), Duration::from_secs(3600));
    assert_eq!(events.next().await.unwrap(), None);
    // No ID was given, so none was sent.
    assert!(!server.request().contains("last-event-id"));
}

#[tokio::test]
async fn a_stream_the_server_refuses_or_does_not_send_is_an_error() {
    const REFUSED: &str = "HTTP/1.1 404 Not Found\r\ncontent-type: application/problem+json\r\n\
         content-length: 52\r\n\r\n{\"status\":404,\"code\":\"not_found\",\"title\":\"no route\"}";
    let server = Server::start(REFUSED, Vec::new());
    let error = server.client().events(None).await.unwrap_err();
    let Error::Refused(problem) = error else {
        panic!("{error:?}");
    };
    assert_eq!(problem.code, ErrorCode::NotFound);

    const JSON: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
         content-length: 2\r\n\r\n{}";
    let server = Server::start(JSON, Vec::new());
    let error = server.client().events(None).await.unwrap_err();
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "GET /v1/events was answered with application/json where the route promises text/event-stream"
    );

    // A frame whose data is no event is an error that names no part of it,
    // and the frames after it still read.
    let parts = vec![
        Part::Chunk(b"event: account.added\ndata: {\"marked-secret-text\":1}\n\n"),
        Part::Chunk(HELLO),
        Part::End,
    ];
    let server = Server::start(STREAM, parts);
    let mut events = server.client().events(None).await.unwrap();
    let error = events.next().await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.starts_with("a frame of the event stream is not an event (line 1, column"),
        "{message}"
    );
    assert!(!message.contains("marked-secret-text"), "{message}");
    assert_eq!(events.next().await.unwrap(), Some(hello()));
    assert_eq!(events.next().await.unwrap(), None);
}

#[tokio::test]
async fn event_stream_reconnects_sending_last_event_id() {
    use tug_client::StreamItem;

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join(SOCKET_NAME);
    let listener = UnixListener::bind(&socket).unwrap();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let kept = Arc::clone(&requests);
    tokio::spawn(async move {
        // First connection sends hello + 1 event then closes.
        let (mut first, _) = listener.accept().await.unwrap();
        let head1 = read_head(&mut first).await;
        kept.lock().unwrap().push(head1);
        first.write_all(STREAM.as_bytes()).await.unwrap();
        write(&mut first, Part::Chunk(HELLO)).await;
        write(
            &mut first,
            Part::Chunk(
                b"id: 7f3a09c2:4813\nevent: settings.reloaded\n\
                  data: {\"id\":\"7f3a09c2:4813\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"settings.reloaded\"}\n\n",
            ),
        )
        .await;
        write(&mut first, Part::End).await;
        drop(first);

        // Second connection receives Last-Event-ID and sends next event.
        let (mut second, _) = listener.accept().await.unwrap();
        let head2 = read_head(&mut second).await;
        kept.lock().unwrap().push(head2);
        second.write_all(STREAM.as_bytes()).await.unwrap();
        write(&mut second, Part::Chunk(HELLO)).await;
        write(
            &mut second,
            Part::Chunk(
                b"id: 7f3a09c2:4814\nevent: account.added\n\
                  data: {\"id\":\"7f3a09c2:4814\",\"at\":\"2026-11-28T09:30:00.000Z\",\"type\":\"account.added\",\"account\":9}\n\n",
            ),
        )
        .await;
        let _ = second.read(&mut [0; 1]).await;
    });

    let mut stream = Client::new(&socket).event_stream(None);
    assert_eq!(stream.next().await, StreamItem::Frame(Box::new(hello())));
    assert_eq!(
        stream.next().await,
        StreamItem::Frame(Box::new(event("7f3a09c2:4813", EventKind::Reloaded)))
    );
    assert_eq!(stream.last_event(), Some("7f3a09c2:4813"));
    assert_eq!(stream.next().await, StreamItem::Disconnected);
    assert_eq!(stream.next().await, StreamItem::Reconnected);
    assert_eq!(stream.next().await, StreamItem::Frame(Box::new(hello())));
    assert_eq!(
        stream.next().await,
        StreamItem::Frame(Box::new(event(
            "7f3a09c2:4814",
            EventKind::Added { account: 9 }
        )))
    );

    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!seen[0].to_ascii_lowercase().contains("last-event-id"));
    assert!(
        seen[1]
            .to_ascii_lowercase()
            .contains("last-event-id: 7f3a09c2:4813\r\n"),
        "{}",
        seen[1]
    );
}
