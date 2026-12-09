//! Loopback test bench combining [`FakeAnthropic`] with a recording HTTP relay.
//!
//! Because `FakeAnthropic` records incoming requests without response statuses,
//! the relay forwards every request unchanged while tagging it with
//! `x-tug-harness-call` and recording arrival time, status code, and quota
//! headers. Joining both records yields the per-call account, status, and
//! timing data captured in scenario tables.
//!
//! Replies stream frame by frame so stalled streams and dropped connections
//! propagate faithfully. Listens on `127.0.0.1` only.

use std::fmt;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::client::conn::http1 as client_http1;
use hyper::header::HeaderValue;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tug_testkit::{Account, AccountId, Clock, FakeAnthropic, RecordedRequest};

use crate::client::REQUEST_TAG;
use crate::error::{Error, io};
use crate::guard;
use crate::table::{Call, CallTiming, Endpoint, FakeReply};

/// The header the recorder numbers each call with, which the fake records.
const CALL_TAG: &str = "x-tug-harness-call";
/// How long the recorder waits for a call's body before it drops the
/// connection, as the fake does.
const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Fake Anthropic upstream paired with a loopback call recorder.
#[derive(Debug)]
pub struct Bench {
    fake: FakeAnthropic,
    accounts: Vec<Account>,
    recorder: Recorder,
}

impl Bench {
    /// Starts a fake upstream for `accounts` behind a recording loopback relay.
    ///
    /// Must be called inside a Tokio runtime.
    pub async fn start(accounts: Vec<Account>) -> Result<Self, Error> {
        let fake = FakeAnthropic::start(accounts.clone())
            .await
            .map_err(Error::Fake)?;
        Self::around(fake, accounts).await
    }

    /// Starts a [`Bench`] whose fake upstream resets quota windows using `clock`.
    pub async fn start_with_clock(accounts: Vec<Account>, clock: Clock) -> Result<Self, Error> {
        let fake = FakeAnthropic::start_with_clock(accounts.clone(), clock)
            .await
            .map_err(Error::Fake)?;
        Self::around(fake, accounts).await
    }

    async fn around(fake: FakeAnthropic, accounts: Vec<Account>) -> Result<Self, Error> {
        let base_url = fake.base_url();
        let fake_addr: SocketAddr = base_url
            .strip_prefix("http://")
            .unwrap_or(&base_url)
            .parse()
            .map_err(|error: std::net::AddrParseError| Error::Unexpected {
                what: "the fake's base URL",
                detail: error.to_string(),
            })?;
        guard::refuse_address(fake_addr, "the fake provider")?;
        let recorder = Recorder::start(fake_addr).await?;
        Ok(Self {
            fake,
            accounts,
            recorder,
        })
    }

    /// Returns a reference to the underlying [`FakeAnthropic`] server.
    pub fn fake(&self) -> &FakeAnthropic {
        &self.fake
    }

    /// Returns the accounts registered on this bench in config order.
    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    /// Returns the recorder's loopback socket address to configure as upstream.
    pub fn upstream(&self) -> SocketAddr {
        self.recorder.addr
    }

    /// Returns the total number of calls received by the recorder so far.
    pub(crate) fn call_count(&self) -> usize {
        self.recorder.lock().len()
    }

    /// Returns all calls recorded starting at index `from`, joined with matched accounts.
    pub(crate) fn calls_from(&self, from: usize) -> Vec<RecordedCall> {
        let notes: Vec<CallNote> = self.recorder.lock().iter().skip(from).cloned().collect();
        let seen = self.fake.requests();
        notes
            .into_iter()
            .map(|note| {
                let account = account_of(&seen, note.number);
                RecordedCall::new(note, account)
            })
            .collect()
    }
}

impl Bench {
    /// For each account, the most message calls of the requests numbered in
    /// `requests` that were waiting at once for the fake's reply headers, read
    /// from the fake's own arrival and header times. The count is taken at
    /// each arrival, which is when it can grow.
    pub(crate) fn most_waiting(&self, requests: &[usize]) -> Vec<(AccountId, usize)> {
        let seen: Vec<RecordedRequest> = self
            .fake
            .requests()
            .into_iter()
            .filter(|request| {
                request.method == "POST"
                    && request.path.split('?').next() == Some("/v1/messages")
                    && request
                        .header(REQUEST_TAG)
                        .and_then(|tag| tag.parse::<usize>().ok())
                        .is_some_and(|tag| requests.contains(&tag))
            })
            .collect();
        let mut accounts: Vec<AccountId> = seen.iter().filter_map(|r| r.account.clone()).collect();
        accounts.sort();
        accounts.dedup();
        accounts
            .into_iter()
            .map(|account| {
                let own: Vec<&RecordedRequest> = seen
                    .iter()
                    .filter(|request| request.account.as_ref() == Some(&account))
                    .collect();
                let most = own
                    .iter()
                    .map(|request| {
                        let moment = request.arrived_at();
                        own.iter()
                            .filter(|other| other.waiting_for_headers_at(moment))
                            .count()
                    })
                    .max()
                    .unwrap_or_default();
                (account, most)
            })
            .collect()
    }
}

/// The account the fake read in the call numbered `number`.
fn account_of(seen: &[RecordedRequest], number: u64) -> Option<AccountId> {
    let wanted = number.to_string();
    seen.iter()
        .find(|request| request.header(CALL_TAG) == Some(wanted.as_str()))
        .and_then(|request| request.account.clone())
}

/// One upstream call joined with its matched account, response headers, and timing.
#[derive(Clone, Debug)]
pub(crate) struct RecordedCall {
    call: Call,
    reply: FakeReply,
    arrived: Instant,
    answered: Option<Instant>,
    request: Option<usize>,
}

impl RecordedCall {
    fn new(note: CallNote, account: Option<AccountId>) -> Self {
        let endpoint = Endpoint::of(&note.method, &note.path);
        let status = note.answer.status();
        let answered = note.answer.at();
        Self {
            call: Call::new(endpoint, account, status),
            reply: FakeReply::new(status, note.reply_headers),
            arrived: note.arrived,
            answered,
            request: note.request,
        }
    }

    pub(crate) fn call(&self) -> &Call {
        &self.call
    }

    pub(crate) fn reply(&self) -> &FakeReply {
        &self.reply
    }

    /// Returns the `x-tug-harness-request` tag carried by this call, if any.
    pub(crate) fn request(&self) -> Option<usize> {
        self.request
    }

    pub(crate) fn timing(&self, epoch: Instant) -> CallTiming {
        CallTiming::new(
            self.arrived.saturating_duration_since(epoch),
            self.answered
                .map(|answered| answered.saturating_duration_since(epoch)),
        )
    }
}

/// Raw record captured by the relay for one upstream call.
#[derive(Clone, Debug)]
struct CallNote {
    number: u64,
    method: String,
    path: String,
    request: Option<usize>,
    arrived: Instant,
    answer: Answer,
    /// Upstream `retry-after` and quota headers forwarded to the proxy.
    reply_headers: Vec<(String, String)>,
}

/// What became of a call at the fake.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// No reply head yet.
    Waiting,
    /// A reply head with this status, at this moment.
    Status(u16, Instant),
    /// The fake closed the connection without a reply.
    Closed,
}

impl Answer {
    fn status(self) -> Option<u16> {
        match self {
            Self::Status(status, _) => Some(status),
            Self::Waiting | Self::Closed => None,
        }
    }

    fn at(self) -> Option<Instant> {
        match self {
            Self::Status(_, at) => Some(at),
            Self::Waiting | Self::Closed => None,
        }
    }
}

type Notes = Arc<Mutex<Vec<CallNote>>>;

/// Loopback recorder server and its captured call log.
#[derive(Debug)]
struct Recorder {
    addr: SocketAddr,
    notes: Notes,
    accept: JoinHandle<()>,
}

impl Recorder {
    async fn start(fake: SocketAddr) -> Result<Self, Error> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(io("start the bench's recorder"))?;
        let addr = listener
            .local_addr()
            .map_err(io("start the bench's recorder"))?;
        guard::refuse_address(addr, "the bench's recorder")?;
        let notes: Notes = Arc::default();
        let accept = tokio::spawn(accept(listener, fake, Arc::clone(&notes)));
        Ok(Self {
            addr,
            notes,
            accept,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<CallNote>> {
        lock(&self.notes)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The accept task owns every connection's task, so aborting it ends
        // them all, a stalled stream included.
        self.accept.abort();
    }
}

/// Acquires the notes mutex even if poisoned, because each mutation is atomic.
fn lock(notes: &Mutex<Vec<CallNote>>) -> MutexGuard<'_, Vec<CallNote>> {
    notes.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn accept(listener: TcpListener, fake: SocketAddr, notes: Notes) {
    let mut connections = JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            // Out of file handles, most likely. Wait a moment instead of
            // spinning on the same error.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let notes = Arc::clone(&notes);
        connections.spawn(async move {
            let service = service_fn(move |request| relay(fake, Arc::clone(&notes), request));
            // A connection's error ends that connection and nothing else.
            let _ = server_http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// The error that closes a proxy's connection without a reply, as the fake
/// closed its own.
#[derive(Debug)]
struct Dropped;

impl fmt::Display for Dropped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the fake closed the connection without a reply")
    }
}

impl std::error::Error for Dropped {}

/// Notes one call, passes it on to the fake on a connection of its own, and
/// streams the reply back.
async fn relay(
    fake: SocketAddr,
    notes: Notes,
    request: Request<Incoming>,
) -> Result<Response<RelayedBody>, Dropped> {
    let arrived = Instant::now();
    let (mut head, body) = request.into_parts();
    let body = tokio::time::timeout(BODY_TIMEOUT, body.collect())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(Dropped)?
        .to_bytes();
    let tag = head
        .headers
        .get(REQUEST_TAG)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let number = {
        let mut held = lock(&notes);
        let number = u64::try_from(held.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        held.push(CallNote {
            number,
            method: head.method.as_str().to_owned(),
            path: head
                .uri
                .path_and_query()
                .map_or_else(|| head.uri.path().to_owned(), ToString::to_string),
            request: tag,
            arrived,
            answer: Answer::Waiting,
            reply_headers: Vec::new(),
        });
        number
    };
    head.headers.insert(CALL_TAG, HeaderValue::from(number));
    let answered = forward(fake, Request::from_parts(head, Full::new(body))).await;
    let answer = match &answered {
        Ok(response) => Answer::Status(response.status().as_u16(), Instant::now()),
        Err(Dropped) => Answer::Closed,
    };
    let reply_headers = answered.as_ref().map(quota_headers).unwrap_or_default();
    if let Some(note) = lock(&notes).iter_mut().find(|note| note.number == number) {
        note.answer = answer;
        note.reply_headers = reply_headers;
    }
    answered
}

/// Extracts `retry-after` and unified rate-limit headers from an upstream reply.
fn quota_headers(response: &Response<RelayedBody>) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter(|(name, _)| {
            name.as_str() == "retry-after" || name.as_str().starts_with("anthropic-ratelimit-")
        })
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

type FakeConnection = client_http1::Connection<TokioIo<TcpStream>, Full<Bytes>>;

/// Forwards one request to `fake`, keeping the client connection alive while the body streams.
async fn forward(
    fake: SocketAddr,
    request: Request<Full<Bytes>>,
) -> Result<Response<RelayedBody>, Dropped> {
    let stream = TcpStream::connect(fake).await.map_err(|_| Dropped)?;
    let (mut sender, connection) = client_http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| Dropped)?;
    let mut connection: Pin<Box<FakeConnection>> = Box::pin(connection);
    let mut open = true;
    let sent = sender.send_request(request);
    tokio::pin!(sent);
    let response = loop {
        tokio::select! {
            biased;
            response = &mut sent => break response.map_err(|_| Dropped)?,
            _ = connection.as_mut(), if open => open = false,
        }
    };
    let (head, body) = response.into_parts();
    Ok(Response::from_parts(
        head,
        RelayedBody {
            body,
            connection: open.then_some(connection),
        },
    ))
}

/// Streaming response body that co-polls its upstream HTTP/1.1 connection.
///
/// Dropping this body closes the upstream connection.
struct RelayedBody {
    body: Incoming,
    connection: Option<Pin<Box<FakeConnection>>>,
}

impl fmt::Debug for RelayedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayedBody").finish_non_exhaustive()
    }
}

impl Body for RelayedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let relayed = self.get_mut();
        if let Some(connection) = &mut relayed.connection
            && connection.as_mut().poll(cx).is_ready()
        {
            relayed.connection = None;
        }
        Pin::new(&mut relayed.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{
        Body as RequestBody, ClientRequest, Protocol, Route, exchange_on, send_message,
    };
    use tug_testkit::{Reply, Rule};

    /// The bench answered directly, with no proxy between: the client's own
    /// login is a token the fake does not know, so every call is a 401 on no
    /// account, which is enough to see what the recorder notes.
    #[tokio::test]
    async fn each_call_is_noted_with_its_status_and_its_request() {
        let bench = Bench::start(vec![Account::new("a")]).await.unwrap();
        let route = Route::BaseUrl(bench.upstream());
        let body = RequestBody::Plain {
            text: "t".to_owned(),
        };
        let request = ClientRequest::new("s", "claude-opus-5", body).tagged(7);

        let reply = send_message(&route, &request).await.unwrap();

        assert_eq!(reply.status(), 401);
        let calls = bench.calls_from(0);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].call(),
            &Call::new(Endpoint::Messages, None, Some(401))
        );
        assert_eq!(calls[0].request(), Some(7));
        let seen = bench.fake().requests();
        assert_eq!(seen[0].header(CALL_TAG), Some("1"));
        assert_eq!(seen[0].header(REQUEST_TAG), Some("7"));
    }

    /// A reply the fake streams arrives whole through the recorder, and a
    /// connection the fake drops is dropped on to the client.
    #[tokio::test]
    async fn a_stream_is_relayed_whole_and_a_dropped_connection_stays_dropped() {
        let a = Account::new("a");
        let bench = Bench::start(vec![a.clone()]).await.unwrap();
        bench.fake().script(Rule::next(Reply::Disconnect));
        let call = |token: &str| {
            let body = r#"{"model":"claude-opus-5","max_tokens":8,"stream":true,"messages":[{"role":"user","content":"x"}]}"#;
            Request::post("/v1/messages")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(body)))
                .unwrap()
        };
        let addr = bench.upstream();

        let connect = || TcpStream::connect(addr);
        let dropped = exchange_on(
            connect().await.unwrap(),
            Protocol::Http1,
            call(&a.access_token),
            "test",
        )
        .await;
        let (head, body) = exchange_on(
            connect().await.unwrap(),
            Protocol::Http1,
            call(&a.access_token),
            "test",
        )
        .await
        .unwrap();

        assert!(dropped.is_err());
        assert_eq!(head.status, 200);
        assert!(String::from_utf8_lossy(&body).contains("event: message_stop"));
        let calls = bench.calls_from(0);
        let statuses: Vec<Option<u16>> = calls.iter().map(|c| c.call().status()).collect();
        assert_eq!(statuses, [None, Some(200)]);
        assert_eq!(calls[1].call().account(), Some(&a.id));
    }
}
