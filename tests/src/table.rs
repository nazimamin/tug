//! Recorded scenario execution tables pairing deterministic rows with timing data.
//!
//! A [`Table`] holds ordered [`Line`]s, one per sent request or current-account
//! query. Each line separates three views:
//!
//! - [`Row`]: deterministic behavior compared with `PartialEq` (request shape,
//!   status, stream ending, upstream calls, and error details).
//! - [`Timing`]: wall-clock timestamps, durations, and `retry-after` seconds
//!   compared with tolerances by individual tests rather than `PartialEq`.
//! - [`FakeReply`]: upstream statuses and quota headers fed back during
//!   pure-domain replay.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tug_testkit::AccountId;

use crate::bench::RecordedCall;
use crate::client::{Ending, Reply};
use crate::error::Error;

/// Request body variant recorded alongside a model name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// Single user message.
    Plain,
    /// Single user message accompanied by an advisor tool.
    Advisor {
        /// Model ID named in the advisor tool declaration.
        model: String,
    },
    /// Message-thread `create` request.
    ThreadCreate,
    /// Message-thread `continue` following an earlier request in the run.
    ThreadContinue {
        /// 1-based request number whose reply produced the previous message ID.
        follows: usize,
    },
}

/// Deterministic portion of a [`Line`] compared across proxy runs and replays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Row {
    /// Client request and its recorded upstream outcome.
    Request(Exchange),
    /// Active account reported by the proxy at this point in the script.
    CurrentAccount {
        /// Active account ID, or `None` when unassigned.
        #[serde(with = "account_id")]
        account: Option<AccountId>,
    },
}

/// A request and what became of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    number: usize,
    session: String,
    model: String,
    shape: Shape,
    status: u16,
    ending: Ending,
    calls: Vec<Call>,
    error: Option<ErrorReply>,
}

impl Exchange {
    /// Constructs an [`Exchange`] produced by pure-domain replay.
    pub(crate) fn replayed(
        meta: &RequestMeta<'_>,
        status: u16,
        ending: Ending,
        calls: Vec<Call>,
        error: Option<ErrorReply>,
    ) -> Self {
        Self {
            number: meta.number,
            session: meta.session.to_owned(),
            model: meta.model.to_owned(),
            shape: meta.shape.clone(),
            status,
            ending,
            calls,
            error,
        }
    }

    /// The request's number in the run, from 1.
    pub fn number(&self) -> usize {
        self.number
    }

    /// The `x-claude-code-session-id` it carried.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The `model` its body named.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// What else its body asked for.
    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    /// The HTTP status the client got.
    pub fn status(&self) -> u16 {
        self.status
    }

    /// How the reply's stream ended.
    pub fn ending(&self) -> Ending {
        self.ending
    }

    /// Every call the fake answered for this request, in the order they
    /// reached it: each account a message was tried on, a resend showing as a
    /// second entry, and each token refresh. In a batch sent at once only the
    /// message calls are listed, because a refresh carries nothing that ties
    /// it to one request of the batch.
    pub fn calls(&self) -> &[Call] {
        &self.calls
    }

    /// The account of the last message call: the one whose reply the client
    /// got, or `None` when no message reached the fake or the last one carried
    /// a token the fake does not know.
    pub fn account(&self) -> Option<&AccountId> {
        self.calls
            .iter()
            .rfind(|call| call.endpoint == Endpoint::Messages)
            .and_then(|call| call.account.as_ref())
    }

    /// The error the client got, when its status was 400 or more or its
    /// stream ended on an `error` event.
    pub fn error(&self) -> Option<&ErrorReply> {
        self.error.as_ref()
    }

    pub(crate) fn error_mut(&mut self) -> Option<&mut ErrorReply> {
        self.error.as_mut()
    }
}

/// One call the proxy made to the fake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    endpoint: Endpoint,
    #[serde(with = "account_id")]
    account: Option<AccountId>,
    status: Option<u16>,
}

impl Call {
    /// A call to `endpoint` on `account`'s token that the fake answered with
    /// `status`, for a test that states the calls it expects.
    pub fn new(endpoint: Endpoint, account: Option<AccountId>, status: Option<u16>) -> Self {
        Self {
            endpoint,
            account,
            status,
        }
    }

    /// Where the call went.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The account whose token the call carried, as the fake read it: its
    /// access token on the API, its refresh token on the token endpoint.
    pub fn account(&self) -> Option<&AccountId> {
        self.account.as_ref()
    }

    /// The status the fake answered with, or `None` when no reply head came
    /// back: the fake closed the connection, or the proxy left first.
    pub fn status(&self) -> Option<u16> {
        self.status
    }
}

/// Upstream endpoint called by the proxy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    /// `POST /v1/messages`.
    Messages,
    /// `POST /v1/oauth/token` refresh call.
    Token,
    /// Any other upstream endpoint identified by HTTP method and path.
    Other {
        /// HTTP method name (for example `GET`).
        method: String,
        /// Request path without query string.
        path: String,
    },
}

impl Endpoint {
    pub(crate) fn of(method: &str, path: &str) -> Self {
        let path = path.split('?').next().unwrap_or_default();
        match (method, path) {
            ("POST", "/v1/messages") => Self::Messages,
            ("POST", "/v1/oauth/token") => Self::Token,
            (_, _) => Self::Other {
                method: method.to_owned(),
                path: path.to_owned(),
            },
        }
    }
}

/// The error a client got: the body's `error.type` and its `error.details`,
/// without `retry_after_seconds`, which is kept in [`Timing`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReply {
    kind: Option<String>,
    details: BTreeMap<String, Value>,
}

impl ErrorReply {
    /// An error of `kind` with `details`, for a replay that works out what
    /// the client would get.
    pub(crate) fn new(kind: Option<String>, details: BTreeMap<String, Value>) -> Self {
        Self { kind, details }
    }

    /// `error.type`, such as `rate_limit_error`, when the body had one.
    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    /// `error.details` without `retry_after_seconds`.
    pub fn details(&self) -> &BTreeMap<String, Value> {
        &self.details
    }

    /// `error.details.error_code`, such as `pool_exhausted`.
    pub fn code(&self) -> Option<&str> {
        self.details.get("error_code").and_then(Value::as_str)
    }

    pub(crate) fn details_mut(&mut self) -> &mut BTreeMap<String, Value> {
        &mut self.details
    }
}

/// The part of a line that comes from a clock. Every moment is counted from
/// the start of the run.
#[derive(Clone, Debug)]
pub struct Timing {
    at_ms: u64,
    elapsed_ms: u64,
    retry_after: Option<u64>,
    retry_after_seconds: Option<u64>,
    calls: Vec<CallTiming>,
}

impl Timing {
    /// When the request went out, or the account was read.
    pub fn at(&self) -> Duration {
        Duration::from_millis(self.at_ms)
    }

    /// How long the whole exchange took, the stream read to its end.
    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(self.elapsed_ms)
    }

    /// The reply's `retry-after` header, in seconds.
    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }

    /// The error body's `error.details.retry_after_seconds`.
    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }

    /// When each call of the row reached the fake and was answered, in the
    /// order of [`Exchange::calls`].
    pub fn calls(&self) -> &[CallTiming] {
        &self.calls
    }
}

/// When one call reached the fake, and when the fake's reply head went back.
#[derive(Clone, Copy, Debug)]
pub struct CallTiming {
    arrived_ms: u64,
    answered_ms: Option<u64>,
}

impl CallTiming {
    pub(crate) fn new(arrived: Duration, answered: Option<Duration>) -> Self {
        Self {
            arrived_ms: millis(arrived),
            answered_ms: answered.map(millis),
        }
    }

    /// When the call reached the fake.
    pub fn arrived(&self) -> Duration {
        Duration::from_millis(self.arrived_ms)
    }

    /// When the fake's reply head went back, if it did.
    pub fn answered(&self) -> Option<Duration> {
        self.answered_ms.map(Duration::from_millis)
    }
}

/// What the fake answered one call with: its status, or `None` when it
/// closed the connection, and the reply's `retry-after` and quota headers, as
/// the proxy read them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FakeReply {
    status: Option<u16>,
    headers: Vec<(String, String)>,
}

impl FakeReply {
    pub(crate) fn new(status: Option<u16>, headers: Vec<(String, String)>) -> Self {
        Self { status, headers }
    }

    /// The status the fake answered with.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The value of the header `name`, when the reply had it.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(have, _)| have == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every quota header, in the order the fake sent them.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }
}

/// One line of a table.
#[derive(Clone, Debug)]
pub struct Line {
    row: Row,
    timing: Timing,
    replies: Vec<FakeReply>,
}

impl Line {
    /// What is compared exactly.
    pub fn row(&self) -> &Row {
        &self.row
    }

    /// What is compared within a tolerance.
    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    /// What the fake answered each call of the row with, in the order of
    /// [`Exchange::calls`].
    pub fn replies(&self) -> &[FakeReply] {
        &self.replies
    }
}

/// Everything a run recorded, in the order of its script.
#[derive(Clone, Debug, Default)]
pub struct Table {
    lines: Vec<Line>,
    batches: Vec<Vec<usize>>,
}

impl Table {
    pub(crate) fn new(lines: Vec<Line>, batches: Vec<Vec<usize>>) -> Self {
        Self { lines, batches }
    }

    /// The numbers of the requests of each batch sent at once, in script
    /// order.
    pub fn batches(&self) -> &[Vec<usize>] {
        &self.batches
    }

    /// Every line.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// Every row, the part two proxies must agree on. Two tables agree when
    /// `a.rows().eq(b.rows())`.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.lines.iter().map(Line::row)
    }

    /// The rows that are requests.
    pub fn exchanges(&self) -> impl Iterator<Item = &Exchange> {
        self.rows().filter_map(|row| match row {
            Row::Request(exchange) => Some(exchange),
            Row::CurrentAccount { .. } => None,
        })
    }
}

impl fmt::Display for Table {
    /// A table for a reader: one line for each row, with each call as
    /// `account:status` and the time the exchange took.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{:>4}  {:<10}  {:<16}  {:<16}  {:>6}  {:<12}  {:>8}  calls",
            "#", "session", "model", "shape", "status", "ending", "elapsed"
        )?;
        for line in &self.lines {
            match &line.row {
                Row::Request(exchange) => write_exchange(f, exchange, &line.timing)?,
                Row::CurrentAccount { account } => writeln!(
                    f,
                    "{:>4}  current account: {}",
                    "",
                    account.as_ref().map_or("(none)", AccountId::as_str)
                )?,
            }
        }
        Ok(())
    }
}

fn write_exchange(f: &mut fmt::Formatter<'_>, exchange: &Exchange, timing: &Timing) -> fmt::Result {
    let calls: Vec<String> = exchange.calls.iter().map(call_label).collect();
    let shape = match &exchange.shape {
        Shape::Plain => "plain".to_owned(),
        Shape::Advisor { model } => format!("advisor {model}"),
        Shape::ThreadCreate => "create".to_owned(),
        Shape::ThreadContinue { follows } => format!("continue {follows}"),
    };
    let elapsed = format!("{}ms", timing.elapsed_ms);
    writeln!(
        f,
        "{:>4}  {:<10}  {:<16}  {:<16}  {:>6}  {:<12}  {elapsed:>8}  {}",
        exchange.number,
        exchange.session,
        exchange.model,
        shape,
        exchange.status,
        format!("{:?}", exchange.ending),
        calls.join(" ")
    )
}

/// A call as `account:status`, or `token(account):status` for a refresh.
pub(crate) fn call_label(call: &Call) -> String {
    let account = call.account.as_ref().map_or("?", AccountId::as_str);
    let status = call
        .status
        .map_or_else(|| "closed".to_owned(), |status| status.to_string());
    match &call.endpoint {
        Endpoint::Messages => format!("{account}:{status}"),
        Endpoint::Token => format!("token({account}):{status}"),
        Endpoint::Other { method, path } => format!("{method} {path}:{status}"),
    }
}

/// Script metadata identifying one client request.
#[derive(Debug)]
pub(crate) struct RequestMeta<'a> {
    pub(crate) number: usize,
    pub(crate) session: &'a str,
    pub(crate) model: &'a str,
    pub(crate) shape: &'a Shape,
}

/// Start and completion instants for one client exchange relative to run epoch.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExchangeSpan {
    pub(crate) epoch: Instant,
    pub(crate) sent: Instant,
    pub(crate) finished: Instant,
}

/// Builds a recorded [`Line`] from a client reply and its upstream calls.
pub(crate) fn request_line(
    meta: &RequestMeta<'_>,
    reply: &Reply,
    recorded: &[RecordedCall],
    span: ExchangeSpan,
) -> Result<Line, Error> {
    let error = error_object(reply);
    let retry_after = reply
        .header("retry-after")
        .map(|value| {
            value.trim().parse::<u64>().map_err(|_| Error::Unexpected {
                what: "a reply's retry-after",
                detail: format!("`{value}` is not whole seconds"),
            })
        })
        .transpose()?;
    let retry_after_seconds = error
        .as_ref()
        .and_then(|error| error.pointer("/details/retry_after_seconds"))
        .and_then(Value::as_u64);
    let row = Row::Request(Exchange {
        number: meta.number,
        session: meta.session.to_owned(),
        model: meta.model.to_owned(),
        shape: meta.shape.clone(),
        status: reply.status(),
        ending: reply.ending(),
        calls: recorded.iter().map(|call| call.call().clone()).collect(),
        error: error_reply(reply, error.as_ref()),
    });
    let timing = Timing {
        at_ms: millis(span.sent.saturating_duration_since(span.epoch)),
        elapsed_ms: millis(span.finished.saturating_duration_since(span.sent)),
        retry_after,
        retry_after_seconds,
        calls: recorded
            .iter()
            .map(|call| call.timing(span.epoch))
            .collect(),
    };
    let replies = recorded.iter().map(|call| call.reply().clone()).collect();
    Ok(Line {
        row,
        timing,
        replies,
    })
}

/// The line of a read of the proxy's current account.
pub(crate) fn current_account_line(account: Option<AccountId>, at: Duration) -> Line {
    Line {
        row: Row::CurrentAccount { account },
        timing: Timing {
            at_ms: millis(at),
            elapsed_ms: 0,
            retry_after: None,
            retry_after_seconds: None,
            calls: Vec::new(),
        },
        replies: Vec::new(),
    }
}

/// The `error` object of a refusal's JSON body, or of the last `error` event
/// of a stream that ended on one.
fn error_object(reply: &Reply) -> Option<Value> {
    let body: Value = match reply.ending() {
        Ending::Error => reply.last_event_data()?,
        Ending::MessageStop | Ending::Neither => serde_json::from_slice(reply.body()).ok()?,
    };
    body.get("error").cloned()
}

fn error_reply(reply: &Reply, error: Option<&Value>) -> Option<ErrorReply> {
    if reply.status() < 400 && reply.ending() != Ending::Error {
        return None;
    }
    let kind = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut details: BTreeMap<String, Value> = error
        .and_then(|error| error.get("details"))
        .and_then(Value::as_object)
        .map(|details| details.clone().into_iter().collect())
        .unwrap_or_default();
    details.remove("retry_after_seconds");
    Some(ErrorReply { kind, details })
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// An account ID as plain text in a saved table.
pub(crate) mod account_id {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use tug_testkit::AccountId;

    pub(super) fn serialize<S: Serializer>(
        id: &Option<AccountId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        id.as_ref().map(AccountId::as_str).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<AccountId>, D::Error> {
        Ok(Option::<String>::deserialize(deserializer)?.map(AccountId::new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(status: u16, elapsed_ms: u64) -> Line {
        Line {
            row: Row::Request(Exchange {
                number: 1,
                session: "session-1".to_owned(),
                model: "claude-opus-5".to_owned(),
                shape: Shape::Plain,
                status: 200,
                ending: Ending::MessageStop,
                calls: vec![Call::new(
                    Endpoint::Messages,
                    Some(AccountId::new("a")),
                    Some(status),
                )],
                error: None,
            }),
            timing: Timing {
                at_ms: 5,
                elapsed_ms,
                retry_after: None,
                retry_after_seconds: None,
                calls: Vec::new(),
            },
            replies: Vec::new(),
        }
    }

    #[test]
    fn rows_differ_where_a_proxy_could_and_timings_do_not_count() {
        let first = Table::new(vec![line(200, 40)], Vec::new());
        let slower = Table::new(vec![line(200, 4_000)], Vec::new());
        assert!(first.rows().eq(slower.rows()));
        let other = Table::new(vec![line(429, 40)], Vec::new());
        assert!(!first.rows().eq(other.rows()));
    }
}
