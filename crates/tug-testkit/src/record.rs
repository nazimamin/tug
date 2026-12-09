//! Request records captured by [`FakeAnthropic`](crate::FakeAnthropic).

use std::net::SocketAddr;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::account::AccountId;

/// Session header sent by Claude Code (`x-claude-code-session-id`).
///
/// Exposed here so test suites outside `tug-providers` can tag synthetic
/// requests without hardcoding provider header literals.
pub const SESSION_HEADER: &str = "x-claude-code-session-id";

/// Subagent header sent by Claude Code (`x-claude-code-agent-id`).
///
/// Present on subagent requests and absent on main-task requests.
pub const AGENT_HEADER: &str = "x-claude-code-agent-id";

/// Single HTTP request captured by [`FakeAnthropic`](crate::FakeAnthropic).
///
/// Timestamps are measured on a monotonic clock anchored at
/// [`FakeAnthropic::started`](crate::FakeAnthropic::started), so tests can
/// measure how many requests waited simultaneously for response headers on one
/// account:
///
/// ```no_run
/// # fn example(fake: tug_testkit::FakeAnthropic, b: tug_testkit::AccountId) {
/// let requests = fake.requests();
/// let most_waiting = requests
///     .iter()
///     .map(|r| r.arrived_at())
///     .map(|moment| {
///         requests
///             .iter()
///             .filter(|r| r.account.as_ref() == Some(&b) && r.waiting_for_headers_at(moment))
///             .count()
///     })
///     .max();
/// # }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRequest {
    /// HTTP method, such as `POST`.
    pub method: String,
    /// Request path and optional query string, such as `/v1/messages?beta=true`.
    pub path: String,
    /// Received headers with lowercased names in wire order (non-UTF-8 values lossily decoded).
    pub headers: Vec<(String, String)>,
    /// Raw request body bytes.
    pub body: Vec<u8>,
    /// Matched account ID inferred from the request's credential, if known.
    ///
    /// Matched by access token on API routes, by refresh token on token
    /// refresh, and by authorization code on OAuth code exchange.
    pub account: Option<AccountId>,
    /// Parsed routing fields extracted once before locking server state.
    facts: BodyFacts,
    peer_addr: SocketAddr,
    head_arrived: Duration,
    arrived: Duration,
    headers_sent: Option<Duration>,
}

/// Routing fields parsed from a request body once before acquiring the state lock.
///
/// Parsing upfront avoids re-parsing megabyte payloads under the lock during
/// load benchmarks.
#[derive(Debug, Clone, PartialEq, Default)]
struct BodyFacts {
    model: Option<String>,
    stream: bool,
    thread: Option<Thread>,
}

/// Top-level JSON fields inspected by the fake.
///
/// Other keys (such as large `messages` arrays) are skipped during
/// deserialization without allocating a full JSON DOM.
#[derive(Deserialize)]
struct RawBodyFacts {
    #[serde(default)]
    model: Option<Value>,
    #[serde(default)]
    stream: Option<Value>,
    #[serde(default)]
    thread: Option<Value>,
}

impl BodyFacts {
    fn read(body: &[u8]) -> BodyFacts {
        let Ok(raw) = serde_json::from_slice::<RawBodyFacts>(body) else {
            return BodyFacts::default();
        };
        BodyFacts {
            model: raw
                .model
                .as_ref()
                .and_then(Value::as_str)
                .map(str::to_owned),
            stream: raw
                .stream
                .as_ref()
                .and_then(Value::as_bool)
                .unwrap_or(false),
            thread: raw.thread.as_ref().and_then(parse_thread),
        }
    }
}

/// Parses the optional `thread` object into a create or continue action.
fn parse_thread(value: &Value) -> Option<Thread> {
    let thread = value.as_object()?;
    if thread.get("type").and_then(Value::as_str) != Some("continue") {
        return Some(Thread::Create);
    }
    let previous = thread.get("previous_message_id").and_then(Value::as_str);
    Some(Thread::Continue(previous.map(str::to_owned)))
}

impl RecordedRequest {
    /// Creates a request record whose head arrived at `head_arrived` from `peer_addr`.
    pub(crate) fn new(
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        peer_addr: SocketAddr,
        head_arrived: Duration,
    ) -> RecordedRequest {
        RecordedRequest {
            method,
            path,
            headers,
            facts: BodyFacts::read(&body),
            body,
            account: None,
            peer_addr,
            head_arrived,
            arrived: Duration::ZERO,
            headers_sent: None,
        }
    }

    /// Returns the client TCP address (IP and ephemeral port) that sent this request.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Returns the first header value matching `name` (ASCII case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(have, _)| have.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Parses the raw request body as JSON, returning `None` if it is not valid JSON.
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// Returns when the full request body was received, relative to server start.
    ///
    /// [`FakeAnthropic::requests`](crate::FakeAnthropic::requests) returns
    /// records ordered by this timestamp.
    pub fn arrived_at(&self) -> Duration {
        self.arrived
    }

    /// Returns when the request head reached the fake, before reading the body.
    ///
    /// Benchmarks treat this moment as when the proxy dispatched the request
    /// upstream.
    pub fn head_arrived_at(&self) -> Duration {
        self.head_arrived
    }

    /// Returns when response headers were handed to the connection, relative to server start.
    ///
    /// Returns `None` while the reply is still held at a delay or gate, or when
    /// the connection was closed without a reply.
    pub fn headers_sent_at(&self) -> Option<Duration> {
        self.headers_sent
    }

    /// Returns whether this request had arrived and was still waiting for reply headers at `moment`.
    pub fn waiting_for_headers_at(&self, moment: Duration) -> bool {
        self.arrived <= moment && self.headers_sent.is_none_or(|sent| moment < sent)
    }

    pub(crate) fn arrive(&mut self, at: Duration) {
        self.arrived = at;
    }

    pub(crate) fn send_headers(&mut self, at: Duration) {
        self.headers_sent = Some(at);
    }

    /// The path without its query.
    pub(crate) fn path_only(&self) -> &str {
        self.path.split('?').next().unwrap_or_default()
    }

    /// The `model` the body names, when it is JSON and names one.
    pub(crate) fn model(&self) -> Option<&str> {
        self.facts.model.as_deref()
    }

    /// Whether the body asks for a streamed reply.
    pub(crate) fn wants_stream(&self) -> bool {
        self.facts.stream
    }

    /// The message thread the body takes part in.
    pub(crate) fn thread(&self) -> Option<&Thread> {
        self.facts.thread.as_ref()
    }

    /// The token the request carries for an account: the bearer token of
    /// `authorization`, or else `x-api-key`.
    pub(crate) fn access_token(&self) -> Option<&str> {
        self.header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .or_else(|| self.header("x-api-key"))
    }
}

/// How a request takes part in a message thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Thread {
    /// It opens a thread, or names one in a way that is not a continue.
    Create,
    /// It continues the thread whose newest message has this ID.
    Continue(Option<String>),
}
