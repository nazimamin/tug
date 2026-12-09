//! Server-sent event stream reader (`GET /v1/events`) and auto-reconnecting
//! consumer wrapper.
//!
//! Parses standard `text/event-stream` framing (LF, CRLF, or CR line endings
//! terminated by a blank line) into typed [`Frame`] values (`hello`, `reset`,
//! or [`Event`]).

use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, Connection};
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use tokio::time::{sleep, timeout};
use tug_protocol::{Event, Hello};

use crate::client::{
    Client, DEFAULT_EXCHANGE_TIMEOUT, MAX_REPLY_BYTES, Route, TransportStream, map_body_error,
    map_hyper_error, map_pre_response_error,
};
use crate::error::Error;

const EVENTS_PATH: &str = "/v1/events";
const EVENT_STREAM_MEDIA_TYPE: &str = "text/event-stream";
const LAST_EVENT_ID_HEADER: &str = "last-event-id";
/// Maximum buffered bytes allowed for a single SSE frame. Bounds memory
/// usage against a misbehaving server.
const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// HTTP/1.1 connection driver polled inline by [`Events::next`] so no
/// background task outlives the reader.
type ConnectionDriver = Pin<Box<Connection<TokioIo<TransportStream>, Full<Bytes>>>>;

/// Single parsed frame from `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Frame {
    /// Initial `hello` frame (sent after any `reset`) carrying the server's
    /// run ID and latest event cursor.
    ///
    /// Consumers typically load state snapshots after `Hello` and skip any
    /// subsequent events at or before each snapshot's `last_event`.
    Hello(Hello),
    /// `reset` frame indicating the server could not resume from the requested
    /// `Last-Event-ID`. Consumers should discard cached state and reload
    /// snapshots.
    Reset,
    /// Live or replayed state-change event.
    Event(Event),
}

impl Client {
    /// Opens a single server-sent event stream (`GET /v1/events`).
    ///
    /// Pass `last_event` (sent as `Last-Event-ID`) to replay missed events
    /// from the server's replay buffer. If the cursor is stale or belongs to a
    /// previous server run, the server emits [`Frame::Reset`] before
    /// [`Frame::Hello`].
    ///
    /// Opening the stream and reading response headers enforces the standard
    /// 5-second exchange deadline. Once open, the stream has no idle timeout
    /// and [`Events::next`] waits indefinitely until the server sends a frame
    /// or closes the connection.
    ///
    /// # Errors
    ///
    /// Fails as [`Client::server`], plus [`Error::Protocol`] if the response
    /// `Content-Type` is not `text/event-stream` or if `last_event` is not a
    /// valid HTTP header value.
    pub async fn events(&self, last_event: Option<&str>) -> Result<Events, Error> {
        let request = build_events_request(last_event, &self.host_header(), self.auth_header()?)?;
        let stream = self.connect().await?;
        timeout(DEFAULT_EXCHANGE_TIMEOUT, open_event_stream(stream, request))
            .await
            .map_err(|_| Error::NoAnswer)?
    }

    /// Creates an auto-reconnecting [`EventStream`] that resumes from `after`
    /// (`Last-Event-ID`) across server restarts and slow-reader disconnects.
    #[must_use]
    pub fn event_stream(&self, after: Option<String>) -> EventStream {
        EventStream {
            client: self.clone(),
            last_event: after,
            active: None,
            disconnected: false,
            was_connected: false,
            backoff: MIN_RECONNECT_BACKOFF,
        }
    }
}

const MIN_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

/// Item yielded by [`EventStream::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamItem {
    /// Parsed frame from the live or replayed event stream.
    Frame(Box<Frame>),
    /// Connection dropped or could not be established (emitted once per outage).
    Disconnected,
    /// Connection re-established after an outage (followed by `Reset` or
    /// `Hello` frames).
    Reconnected,
}

/// Auto-reconnecting wrapper around [`Events`] for long-lived consumers such
/// as `tug-tui` and `tug events --follow`.
///
/// Tracks the latest event ID automatically and reconnects with exponential
/// backoff between 250 ms and 2 s on disconnect.
#[derive(Debug)]
pub struct EventStream {
    client: Client,
    last_event: Option<String>,
    active: Option<Events>,
    disconnected: bool,
    was_connected: bool,
    backoff: Duration,
}

impl EventStream {
    /// Returns the last event ID tracked by this stream, if any.
    #[must_use]
    pub fn last_event(&self) -> Option<&str> {
        self.last_event.as_deref()
    }

    /// Updates the tracked event cursor (for example after loading fresh
    /// snapshots).
    pub fn set_last_event(&mut self, id: String) {
        self.last_event = Some(id);
    }

    /// Waits for and returns the next stream frame or connection state
    /// transition.
    pub async fn next(&mut self) -> StreamItem {
        loop {
            if let Some(events) = self.active.as_mut() {
                match events.next().await {
                    Ok(Some(frame)) => {
                        self.record_cursor(&frame);
                        return StreamItem::Frame(Box::new(frame));
                    }
                    Ok(None) | Err(_) => {
                        self.active = None;
                        if !self.disconnected {
                            self.disconnected = true;
                            return StreamItem::Disconnected;
                        }
                    }
                }
            }
            if let Some(item) = self.connect_once().await {
                return item;
            }
        }
    }

    fn record_cursor(&mut self, frame: &Frame) {
        match frame {
            Frame::Event(event) => self.last_event = Some(event.id.as_str().to_owned()),
            Frame::Hello(hello) if self.last_event.is_none() => {
                self.last_event = Some(hello.last_event.as_str().to_owned());
            }
            Frame::Reset => self.last_event = None,
            Frame::Hello(_) => {}
        }
    }

    async fn connect_once(&mut self) -> Option<StreamItem> {
        match self.client.events(self.last_event.as_deref()).await {
            Ok(events) => {
                self.active = Some(events);
                self.backoff = MIN_RECONNECT_BACKOFF;
                let reconnected = self.disconnected && self.was_connected;
                self.disconnected = false;
                self.was_connected = true;
                reconnected.then_some(StreamItem::Reconnected)
            }
            Err(_) => {
                if !self.disconnected {
                    self.disconnected = true;
                    return Some(StreamItem::Disconnected);
                }
                sleep(self.backoff).await;
                self.backoff = (self.backoff * 2).min(MAX_RECONNECT_BACKOFF);
                None
            }
        }
    }
}

/// Active single-connection SSE stream returned by [`Client::events`].
///
/// Drives its underlying HTTP/1.1 connection only while [`Events::next`] is
/// polled, applying backpressure if the consumer stops reading.
pub struct Events {
    body: Incoming,
    connection: Option<ConnectionDriver>,
    /// Bytes read from the socket that do not yet form a complete line.
    buffer: Vec<u8>,
    /// Accumulated fields of the SSE frame currently being parsed.
    frame: FrameFields,
    /// Whether the stream has terminated cleanly or due to a fatal error.
    ended: bool,
}

impl Events {
    /// Reads the next SSE [`Frame`], waiting as long as the server stays idle.
    ///
    /// Returns `Ok(None)` when the server closes the stream (for example on
    /// shutdown or if the reader falls too far behind). Any partial trailing
    /// frame is discarded. Callers wishing to resume should open a new stream
    /// with the last received event ID.
    ///
    /// # Errors
    ///
    /// - Returns [`Error::Protocol`] without echoing payload content if a
    ///   frame's JSON does not match its `event` type. The stream remains open
    ///   and subsequent calls continue with the next frame.
    /// - Returns [`Error::Protocol`] if a single frame exceeds 1 MiB, or a
    ///   transport error on connection failure. Either condition ends the
    ///   stream so future calls return `Ok(None)`.
    pub async fn next(&mut self) -> Result<Option<Frame>, Error> {
        loop {
            if let Some(frame) = self.take_buffered_frame()? {
                return Ok(Some(frame));
            }
            if self.ended {
                return Ok(None);
            }
            if self.buffer.len() + self.frame.data.len() > MAX_FRAME_BYTES {
                self.mark_ended();
                return Err(Error::Protocol(format!(
                    "a frame of the event stream is over {} MiB",
                    MAX_FRAME_BYTES >> 20
                )));
            }
            self.read_chunk().await?;
        }
    }

    fn take_buffered_frame(&mut self) -> Result<Option<Frame>, Error> {
        let mut at = 0;
        let mut found = None;
        while let Some((line_len, consumed)) = next_line(&self.buffer[at..]) {
            let line = &self.buffer[at..at + line_len];
            at += consumed;
            if line.is_empty() {
                found = std::mem::take(&mut self.frame).dispatch().transpose();
                if found.is_some() {
                    break;
                }
            } else {
                self.frame.add(line);
            }
        }
        self.buffer.drain(..at);
        found.transpose()
    }

    async fn read_chunk(&mut self) -> Result<(), Error> {
        let read = match &mut self.connection {
            Some(connection) => tokio::select! {
                frame = self.body.frame() => ReadOutcome::Body(frame),
                done = connection.as_mut() => ReadOutcome::Connection(done),
            },
            None => ReadOutcome::Body(self.body.frame().await),
        };
        match read {
            ReadOutcome::Connection(Ok(())) => self.connection = None,
            ReadOutcome::Body(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    self.buffer.extend_from_slice(&data);
                }
            }
            ReadOutcome::Body(None) => self.mark_ended(),
            ReadOutcome::Connection(Err(error)) | ReadOutcome::Body(Some(Err(error))) => {
                self.mark_ended();
                return Err(map_hyper_error(error));
            }
        }
        Ok(())
    }

    fn mark_ended(&mut self) {
        self.ended = true;
        self.connection = None;
        self.buffer = Vec::new();
        self.frame = FrameFields::default();
    }
}

impl fmt::Debug for Events {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Events")
            .field("buffered", &self.buffer.len())
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

enum ReadOutcome {
    Body(Option<Result<hyper::body::Frame<Bytes>, hyper::Error>>),
    Connection(Result<(), hyper::Error>),
}

/// Accumulated SSE fields for the frame currently being parsed.
///
/// `id` and `retry` are ignored because every event JSON payload already
/// carries its ID and callers control reconnection backoff.
#[derive(Debug, Default)]
struct FrameFields {
    event: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
}

impl FrameFields {
    /// Parses one non-blank SSE line (lines starting with `:` are comments).
    fn add(&mut self, line: &[u8]) {
        let (name, value) = match line.iter().position(|&byte| byte == b':') {
            Some(0) => return,
            Some(colon) => {
                let value = &line[colon + 1..];
                (&line[..colon], value.strip_prefix(b" ").unwrap_or(value))
            }
            None => (line, &[][..]),
        };
        match name {
            b"event" => self.event = value.to_vec(),
            b"data" => {
                if self.has_data {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                self.has_data = true;
            }
            _ => {}
        }
    }

    /// Dispatches the frame on a blank line. Frames without a `data` field are
    /// ignored per the SSE specification.
    fn dispatch(self) -> Result<Option<Frame>, Error> {
        if !self.has_data {
            return Ok(None);
        }
        let frame = match self.event.as_slice() {
            b"hello" => Frame::Hello(decode_frame_json(&self.data, "hello")?),
            b"reset" => Frame::Reset,
            _ => Frame::Event(decode_frame_json(&self.data, "an event")?),
        };
        Ok(Some(frame))
    }
}

/// Finds the first complete line in `bytes`, returning `(line_len, consumed)`.
/// A trailing bare CR waits for the next chunk in case it starts a CRLF pair.
fn next_line(bytes: &[u8]) -> Option<(usize, usize)> {
    let end = bytes
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')?;
    match (bytes[end], bytes.get(end + 1)) {
        (b'\r', Some(b'\n')) => Some((end, end + 2)),
        (b'\r', None) => None,
        _ => Some((end, end + 1)),
    }
}

/// Deserializes a frame's JSON data without repeating payload text in errors.
fn decode_frame_json<T: DeserializeOwned>(data: &[u8], what: &str) -> Result<T, Error> {
    serde_json::from_slice(data).map_err(|error| {
        Error::Protocol(format!(
            "a frame of the event stream is not {what} (line {}, column {})",
            error.line(),
            error.column()
        ))
    })
}

fn build_events_request(
    last_event: Option<&str>,
    host: &str,
    auth: Option<HeaderValue>,
) -> Result<Request<Full<Bytes>>, Error> {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(EVENTS_PATH)
        .header(HOST, host)
        .header(ACCEPT, EVENT_STREAM_MEDIA_TYPE);
    if let Some(auth) = auth {
        request = request.header(AUTHORIZATION, auth);
    }
    if let Some(id) = last_event {
        let id = HeaderValue::from_str(id).map_err(|_| {
            Error::Protocol("the last event's ID cannot be sent in a header".to_owned())
        })?;
        request = request.header(LAST_EVENT_ID_HEADER, id);
    }
    request.body(Full::new(Bytes::new())).map_err(|_| {
        Error::Protocol(format!(
            "GET {EVENTS_PATH} could not be written as a request"
        ))
    })
}

async fn open_event_stream(
    stream: TransportStream,
    request: Request<Full<Bytes>>,
) -> Result<Events, Error> {
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(map_hyper_error)?;
    let mut connection = Some(Box::pin(connection));
    let answer = sender.send_request(request);
    tokio::pin!(answer);
    let response = match &mut connection {
        Some(driving) => tokio::select! {
            response = &mut answer => response,
            // If the connection finishes first, its result surfaces immediately
            // when awaiting `answer`.
            _ = driving.as_mut() => {
                connection = None;
                answer.await
            }
        },
        None => answer.await,
    }
    .map_err(map_pre_response_error)?;
    let route = Route::new(Method::GET, EVENTS_PATH.to_owned(), StatusCode::OK);
    if response.status() != StatusCode::OK {
        let status = response.status();
        let reply = read_error_body(response, connection).await?;
        return Err(route.parse_error_response(status, &reply));
    }
    let media = media_type(&response);
    if media.as_deref() != Some(EVENT_STREAM_MEDIA_TYPE) {
        let media = media.unwrap_or_else(|| "no content type".to_owned());
        return Err(Error::Protocol(format!(
            "{route} was answered with {media} where the route promises {EVENT_STREAM_MEDIA_TYPE}"
        )));
    }
    Ok(Events {
        body: response.into_body(),
        connection,
        buffer: Vec::new(),
        frame: FrameFields::default(),
        ended: false,
    })
}

/// Extracts the lowercased media type from `Content-Type`, stripping parameters.
fn media_type(response: &Response<Incoming>) -> Option<String> {
    let value = response.headers().get(CONTENT_TYPE)?.to_str().ok()?;
    let media = value.split(';').next().unwrap_or_default().trim();
    Some(media.to_ascii_lowercase())
}

async fn read_error_body(
    response: Response<Incoming>,
    connection: Option<ConnectionDriver>,
) -> Result<Bytes, Error> {
    let read = Limited::new(response.into_body(), MAX_REPLY_BYTES).collect();
    tokio::pin!(read);
    let body = match connection {
        Some(mut driving) => tokio::select! {
            body = &mut read => body,
            _ = driving.as_mut() => read.await,
        },
        None => read.await,
    };
    body.map(|body| body.to_bytes()).map_err(map_body_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_ends_with_lf_crlf_or_cr_and_a_cr_at_the_end_waits() {
        assert_eq!(next_line(b"data: {}\nrest"), Some((8, 9)));
        assert_eq!(next_line(b"data: {}\r\nrest"), Some((8, 10)));
        assert_eq!(next_line(b"data: {}\rrest"), Some((8, 9)));
        assert_eq!(next_line(b"data: {}\r"), None);
        assert_eq!(next_line(b"data: {}"), None);
        assert_eq!(next_line(b"\n"), Some((0, 1)));
    }

    #[test]
    fn a_frame_joins_its_data_lines_and_ignores_comments_and_other_fields() {
        let mut fields = FrameFields::default();
        for line in [
            &b": a comment"[..],
            b"id: 7f3a09c2:1",
            b"retry: 1000",
            b"event:hello",
            b"data: {\"run\":\"7f3a09c2\",",
            b"data:\"last_event\":\"7f3a09c2:1\",\"api_revision\":3}",
        ] {
            fields.add(line);
        }
        let hello = Hello {
            run: "7f3a09c2".into(),
            last_event: "7f3a09c2:1".into(),
            api_revision: 3,
        };
        assert_eq!(fields.dispatch().unwrap(), Some(Frame::Hello(hello)));
        let mut fields = FrameFields::default();
        fields.add(b"event: reset");
        assert_eq!(fields.dispatch().unwrap(), None);
    }
}
