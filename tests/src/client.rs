//! Loopback HTTP client sending Claude Code style streamed requests to a proxy.
//!
//! Sends `POST /v1/messages?beta=true` with `stream: true` and reads the full
//! SSE reply over either [`Route::BaseUrl`] (plain HTTP/1.1) or [`Route::Mitm`]
//! (`CONNECT` tunnel with TLS). Never reads environment proxy variables or
//! connects off loopback.

mod mitm;

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::http::response::Parts;
use hyper::{HeaderMap, Request};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::error::{Error, http};
use crate::guard;

pub use mitm::{Authority, Mitm, Protocol};

/// Maximum duration allowed for one message exchange, including streaming body.
///
/// Allows room for short inline `retry-after` waits while preventing hung runs.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(90);

/// Path and query used by Claude Code message requests.
pub(crate) const MESSAGES_PATH: &str = "/v1/messages?beta=true";

/// Synthetic bearer token sent as the client's own credential.
///
/// The proxy replaces this with a pooled account token on pooled routes, so it
/// must never appear on pooled upstream requests.
pub const CLIENT_LOGIN_TOKEN: &str = "tug-harness-made-up-client-login";

/// Header tagging each request with its 1-based sequence number in the run.
///
/// Forwarded unchanged by the proxy so the bench recorder can correlate
/// upstream calls with overlapping client requests.
pub(crate) const REQUEST_TAG: &str = "x-tug-harness-request";

/// Maximum accepted length of `x-claude-code-session-id` (1..=128 ASCII word/dot/dash chars).
const SESSION_MAX: usize = 128;

/// Payload shape carried by a [`ClientRequest`] alongside its model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Single user message. Requests with the same opening text share a conversation.
    Plain {
        /// User message text.
        text: String,
    },
    /// Single user message paired with an `advisor_20260301` tool declaration.
    Advisor {
        /// User message text.
        text: String,
        /// Model ID requested by the advisor tool.
        model: String,
    },
    /// Message-thread `create` request carrying one user message.
    ThreadCreate {
        /// User message text.
        text: String,
    },
    /// Message-thread `continue` request following a prior assistant message.
    ThreadContinue {
        /// Assistant message ID referenced in `thread.previous_message_id`.
        previous_message_id: String,
    },
}

impl Body {
    fn to_json(&self, model: &str) -> Value {
        let user = |text: &str| json!([{ "role": "user", "content": text }]);
        let (messages, extra) = match self {
            Self::Plain { text } => (user(text), None),
            Self::Advisor { text, model } => (
                user(text),
                Some((
                    "tools",
                    json!([{ "type": "advisor_20260301", "name": "advisor", "model": model }]),
                )),
            ),
            Self::ThreadCreate { text } => {
                (user(text), Some(("thread", json!({ "type": "create" }))))
            }
            Self::ThreadContinue {
                previous_message_id,
            } => (
                json!([
                    { "role": "user",
                      "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok" }] },
                    { "role": "system", "content": [{ "type": "text", "text": "directive" }] },
                ]),
                Some((
                    "thread",
                    json!({ "type": "continue", "previous_message_id": previous_message_id }),
                )),
            ),
        };
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(model));
        body.insert("max_tokens".to_owned(), json!(64));
        body.insert("stream".to_owned(), json!(true));
        body.insert("messages".to_owned(), messages);
        if let Some((key, value)) = extra {
            body.insert(key.to_owned(), value);
        }
        Value::Object(body)
    }
}

/// One request as the client sends it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientRequest {
    session: String,
    model: String,
    body: Body,
    tag: Option<usize>,
}

impl ClientRequest {
    /// A request on `session` for `model` with `body`.
    pub fn new(session: &str, model: &str, body: Body) -> Self {
        Self {
            session: session.to_owned(),
            model: model.to_owned(),
            body,
            tag: None,
        }
    }

    /// The request, carrying its number in a run so that the bench can tie
    /// the calls it serves to it.
    #[must_use]
    pub fn tagged(mut self, number: usize) -> Self {
        self.tag = Some(number);
        self
    }

    /// The `x-claude-code-session-id` header.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The `model` field of the body.
    pub fn model(&self) -> &str {
        &self.model
    }

    fn check(&self) -> Result<(), Error> {
        let shaped = (1..=SESSION_MAX).contains(&self.session.len())
            && self
                .session
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if shaped {
            Ok(())
        } else {
            Err(Error::Script {
                detail: format!(
                    "the session `{}` is not 1 to {SESSION_MAX} of A-Za-z0-9._-, so a proxy \
                     would ignore it",
                    self.session
                ),
            })
        }
    }

    /// The HTTP request, addressed for how it is sent.
    fn http(&self, target: Target) -> Result<Request<Full<Bytes>>, Error> {
        let body = Bytes::from(self.body.to_json(&self.model).to_string());
        message_request(target, &self.session, self.tag, body)
    }
}

/// A message request on `session` with `body` as JSON, as Claude Code sends
/// it, carrying `tag` when there is one and addressed for how it is sent.
fn message_request(
    target: Target,
    session: &str,
    tag: Option<usize>,
    body: Bytes,
) -> Result<Request<Full<Bytes>>, Error> {
    let mut builder = match target {
        Target::BaseUrl(proxy) => Request::post(MESSAGES_PATH).header(HOST, proxy.to_string()),
        Target::Tunnel(Protocol::Http1) => {
            Request::post(MESSAGES_PATH).header(HOST, mitm::ANTHROPIC_HOST)
        }
        // HTTP/2 carries the host as `:authority`, which hyper takes from
        // an absolute URI.
        Target::Tunnel(Protocol::Http2) => {
            Request::post(format!("https://{}{MESSAGES_PATH}", mitm::ANTHROPIC_HOST))
        }
    };
    builder = builder
        .header(CONTENT_TYPE, "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-app", "cli")
        .header("x-claude-code-session-id", session)
        .header(AUTHORIZATION, format!("Bearer {CLIENT_LOGIN_TOKEN}"));
    if let Some(number) = tag {
        builder = builder.header(REQUEST_TAG, number);
    }
    builder
        .body(Full::new(body))
        .map_err(http("build a message request"))
}

/// A message request on `session` with `body`, sent through a tunnel with
/// HTTP/1.1 inside, as the bench sends its own bodies.
pub(crate) fn tunnel_message(
    session: &str,
    tag: Option<usize>,
    body: Bytes,
) -> Result<Request<Full<Bytes>>, Error> {
    message_request(Target::Tunnel(Protocol::Http1), session, tag, body)
}

/// Where a request is addressed.
#[derive(Clone, Copy, Debug)]
enum Target {
    BaseUrl(SocketAddr),
    Tunnel(Protocol),
}

/// How a request reaches the proxy under test.
#[derive(Clone, Debug)]
pub enum Route {
    /// Base-URL mode: plain HTTP/1.1 to the proxy's address, as Claude Code
    /// sends it when `ANTHROPIC_BASE_URL` names the proxy.
    BaseUrl(SocketAddr),
    /// MITM mode: a `CONNECT` tunnel to `api.anthropic.com:443` through the
    /// proxy, and TLS inside it.
    Mitm(Mitm),
}

impl From<SocketAddr> for Route {
    fn from(proxy: SocketAddr) -> Self {
        Self::BaseUrl(proxy)
    }
}

/// What the proxy answered.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
    ending: Ending,
}

impl Reply {
    fn new(head: &Parts, body: Bytes) -> Self {
        let content_type = head
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        Self {
            status: head.status.as_u16(),
            ending: classify_ending(content_type, &body),
            headers: head.headers.clone(),
            body,
        }
    }

    /// Returns the HTTP response status code.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// Returns how the response stream terminated.
    pub fn ending(&self) -> Ending {
        self.ending
    }

    /// Returns the raw response body bytes.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Returns the first UTF-8 value of header `name`, if present.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// Extracts `message.id` from a `message_start` SSE frame or `id` from JSON.
    pub fn message_id(&self) -> Option<String> {
        let message = match self.ending {
            Ending::MessageStop | Ending::Error => parse_sse_events(&self.body)
                .find(|(event, _)| event == "message_start")
                .and_then(|(_, data)| serde_json::from_str::<Value>(&data).ok())?
                .get("message")?
                .clone(),
            Ending::Neither => serde_json::from_slice(&self.body).ok()?,
        };
        message.get("id")?.as_str().map(str::to_owned)
    }

    /// Parses the JSON `data:` payload of the final SSE event, if any.
    pub(crate) fn last_event_data(&self) -> Option<Value> {
        let (_, data) = parse_sse_events(&self.body).last()?;
        serde_json::from_str(&data).ok()
    }
}

/// Classification of how a response stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// Event stream whose last event was `message_stop`.
    MessageStop,
    /// Event stream whose last event was `error` after a 200 status.
    Error,
    /// Non-stream response or stream ending on another event.
    Neither,
}

/// Classifies a response body by its content type and final `event:` line.
fn classify_ending(content_type: &str, body: &[u8]) -> Ending {
    if !content_type.starts_with("text/event-stream") {
        return Ending::Neither;
    }
    let text = String::from_utf8_lossy(body);
    let last = text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("event:"))
        .map(str::trim);
    match last {
        Some("message_stop") => Ending::MessageStop,
        Some("error") => Ending::Error,
        Some(_) | None => Ending::Neither,
    }
}

/// Parses SSE blocks into `(event, data)` pairs in wire order.
fn parse_sse_events(body: &[u8]) -> impl Iterator<Item = (String, String)> {
    let text = String::from_utf8_lossy(body).into_owned();
    let blocks: Vec<(String, String)> = text
        .split("\n\n")
        .filter_map(|block| {
            let field = |name: &str| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(|value| value.trim().to_owned())
            };
            Some((field("event:")?, field("data:").unwrap_or_default()))
        })
        .collect();
    blocks.into_iter()
}

/// Sends a streamed message request over `route` and collects its full [`Reply`].
///
/// Rejects invalid session IDs before dialing so scripts fail fast.
pub async fn send_message(route: &Route, request: &ClientRequest) -> Result<Reply, Error> {
    request.check()?;
    let (head, body) = match route {
        Route::BaseUrl(proxy) => {
            guard::refuse_address(*proxy, "the proxy under test")?;
            let outgoing = request.http(Target::BaseUrl(*proxy))?;
            exchange(*proxy, outgoing, MESSAGE_TIMEOUT, "send a message").await?
        }
        Route::Mitm(mitm) => {
            let outgoing = request.http(Target::Tunnel(mitm.protocol()))?;
            with_timeout(
                MESSAGE_TIMEOUT,
                "send a message",
                mitm::send(mitm, outgoing),
            )
            .await?
        }
    };
    Ok(Reply::new(&head, body))
}

/// Executes one HTTP/1.1 request on a fresh TCP connection within `limit`.
async fn exchange(
    addr: SocketAddr,
    request: Request<Full<Bytes>>,
    limit: Duration,
    action: &'static str,
) -> Result<(Parts, Bytes), Error> {
    with_timeout(limit, action, async {
        let stream = TcpStream::connect(addr).await.map_err(http(action))?;
        exchange_on(stream, Protocol::Http1, request, action).await
    })
    .await
}

/// Bounds `work` by `limit`, returning [`Error::Http`] on timeout.
async fn with_timeout<T>(
    limit: Duration,
    action: &'static str,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, work)
        .await
        .map_err(|_| Error::Http {
            action,
            detail: format!("no whole reply within {limit:?}"),
        })?
}

/// One request over `io` in `protocol`, its reply read to the end.
pub async fn exchange_on<IO>(
    io: IO,
    protocol: Protocol,
    request: Request<Full<Bytes>>,
    action: &'static str,
) -> Result<(Parts, Bytes), Error>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match protocol {
        Protocol::Http1 => {
            let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
                .await
                .map_err(http(action))?;
            drive(connection, async move {
                let response = sender.send_request(request).await.map_err(http(action))?;
                read_whole(response, action).await
            })
            .await
        }
        Protocol::Http2 => {
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(io))
                    .await
                    .map_err(http(action))?;
            drive(connection, async move {
                let response = sender.send_request(request).await.map_err(http(action))?;
                read_whole(response, action).await
            })
            .await
        }
    }
}

async fn read_whole(
    response: hyper::Response<hyper::body::Incoming>,
    action: &'static str,
) -> Result<(Parts, Bytes), Error> {
    let (head, body) = response.into_parts();
    let body = body.collect().await.map_err(http(action))?.to_bytes();
    Ok((head, body))
}

/// Runs `work` while polling the connection it talks over, in this task, so
/// that no task outlives the exchange. When the connection ends first, `work`
/// is polled on: it finishes with what was read, or fails because the
/// connection is gone.
async fn drive<C, T>(
    connection: C,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error>
where
    C: Future,
{
    tokio::pin!(connection);
    tokio::pin!(work);
    let mut open = true;
    loop {
        tokio::select! {
            biased;
            done = &mut work => return done,
            _ = &mut connection, if open => open = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_ends_on_its_last_event() {
        // The frames at Tug, as fixtures/anthropic/stream-events.json holds
        // them.
        let finished = "event: message_start\ndata: {}\n\nevent: message_delta\ndata: {}\n\n\
                        event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let failed = "event: message_start\ndata: {}\n\nevent: error\ndata: \
                      {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}\n\n";
        let cut = "event: message_start\ndata: {}\n\n";
        let stream = "text/event-stream; charset=utf-8";
        assert_eq!(
            classify_ending(stream, finished.as_bytes()),
            Ending::MessageStop
        );
        assert_eq!(classify_ending(stream, failed.as_bytes()), Ending::Error);
        assert_eq!(classify_ending(stream, cut.as_bytes()), Ending::Neither);
        let refusal = br#"{"type":"error","error":{"type":"rate_limit_error"}}"#;
        assert_eq!(
            classify_ending("application/json", refusal),
            Ending::Neither
        );
    }

    #[test]
    fn each_body_has_the_expected_request_shape() {
        let advisor = Body::Advisor {
            text: "t".to_owned(),
            model: "claude-fable-5".to_owned(),
        }
        .to_json("claude-opus-5");
        assert_eq!(
            advisor["tools"],
            json!([{ "type": "advisor_20260301", "name": "advisor", "model": "claude-fable-5" }])
        );
        assert_eq!(advisor["model"], "claude-opus-5");
        assert_eq!(advisor["stream"], true);

        let create = Body::ThreadCreate {
            text: "t".to_owned(),
        }
        .to_json("m");
        assert_eq!(create["thread"], json!({ "type": "create" }));
        assert_eq!(
            create["messages"],
            json!([{ "role": "user", "content": "t" }])
        );

        let next = Body::ThreadContinue {
            previous_message_id: "msg_1".to_owned(),
        }
        .to_json("m");
        assert_eq!(
            next["thread"],
            json!({ "type": "continue", "previous_message_id": "msg_1" })
        );
        assert_eq!(next["messages"][0]["content"][0]["type"], "tool_result");
        assert!(
            Body::Plain {
                text: "t".to_owned()
            }
            .to_json("m")
            .get("thread")
            .is_none()
        );
    }

    #[test]
    fn a_session_a_proxy_would_ignore_is_refused() {
        let body = || Body::Plain {
            text: "t".to_owned(),
        };
        assert!(ClientRequest::new("session-1", "m", body()).check().is_ok());
        for session in ["", "a b", "naïve", &"s".repeat(129)] {
            assert!(
                ClientRequest::new(session, "m", body()).check().is_err(),
                "{session}"
            );
        }
    }

    #[test]
    fn a_message_id_is_read_from_a_stream_or_a_json_reply() {
        let head = |content_type: &str| {
            let (parts, ()) = hyper::Response::builder()
                .header(CONTENT_TYPE, content_type)
                .body(())
                .unwrap()
                .into_parts();
            parts
        };
        let stream = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_7\"}}\n\n\
                      event: message_stop\ndata: {}\n\n";
        let reply = Reply::new(&head("text/event-stream"), Bytes::from(stream));
        assert_eq!(reply.message_id().as_deref(), Some("msg_7"));
        let json = Reply::new(&head("application/json"), Bytes::from(r#"{"id":"msg_8"}"#));
        assert_eq!(json.message_id().as_deref(), Some("msg_8"));
    }
}
