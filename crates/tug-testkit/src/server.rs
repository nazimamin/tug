//! Loopback HTTP/1.1 fake Anthropic server ([`FakeAnthropic`]) and test control methods.

use std::collections::VecDeque;
use std::fmt;
use std::future::{Future, poll_fn};
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::http::request::Parts;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, Sleep};

use crate::account::{Account, AccountId, Quota, Tokens};
use crate::clock::Clock;
use crate::error::Error;
use crate::gate::Gate;
use crate::profile::Profile;
use crate::record::RecordedRequest;
use crate::script::{Pause, ProfileReply, Rule, TokenReply};
use crate::sign_in::Authorization;
use crate::state::State;
use crate::wire::{self, Ending, Outcome};

/// How long the fake waits for a request's body before it drops the
/// connection.
const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// Loopback HTTP/1.1 stand-in for the Anthropic API on `127.0.0.1`.
///
/// Serves `POST /v1/messages`, `POST /v1/oauth/token`, `GET /api/oauth/profile`,
/// and `GET /api/oauth/usage`. Other paths return HTTP 404, and every incoming
/// request is recorded.
///
/// Dropping the handle aborts the listener and closes all open connections,
/// including replies waiting at a [`Gate`]. Multiple instances may
/// run concurrently in one process.
#[derive(Debug)]
pub struct FakeAnthropic {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    counters: Arc<Counters>,
    /// Monotonic origin for all recorded request and ping timestamps.
    started: Instant,
    accept: JoinHandle<()>,
}

/// Counts of TCP connections accepted by [`FakeAnthropic`].
///
/// A connection stays open until either side closes it, allowing tests to
/// verify socket reuse and teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Connections {
    /// Total TCP connections accepted since the server started.
    pub opened: usize,
    /// TCP connections currently open.
    pub open: usize,
}

#[derive(Debug, Default)]
struct Counters {
    opened: AtomicUsize,
    open: AtomicUsize,
    /// Total reply body bytes handed to connections.
    streamed: AtomicU64,
}

/// RAII guard tracking one active TCP connection until it closes or aborts.
struct ConnectionGuard(Arc<Counters>);

impl ConnectionGuard {
    fn new(counters: &Arc<Counters>) -> ConnectionGuard {
        counters.opened.fetch_add(1, Ordering::SeqCst);
        counters.open.fetch_add(1, Ordering::SeqCst);
        ConnectionGuard(Arc::clone(counters))
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FakeAnthropic {
    /// Starts a fake server preloaded with `accounts` and no automatic reset clock.
    ///
    /// Must be called inside a Tokio runtime. Quota windows remain fixed until
    /// updated with [`FakeAnthropic::set_quota`]. Use
    /// [`FakeAnthropic::start_with_clock`] to reset windows automatically.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DuplicateAccount`], [`Error::DuplicateToken`],
    /// [`Error::SpentWindow`] (for windows at `>= 1.0`), or [`Error::Listen`].
    pub async fn start(accounts: Vec<Account>) -> Result<FakeAnthropic, Error> {
        FakeAnthropic::listen(State::new(accounts, None)?).await
    }

    /// Starts a fake server that resets expired quota windows using `clock`.
    ///
    /// Before handling each request on an account, any window whose reset
    /// timestamp is at or before `clock` is cleared and rolled forward by whole
    /// periods. See [`Clock`].
    ///
    /// # Errors
    ///
    /// Returns the same validation and listener errors as [`FakeAnthropic::start`].
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{Account, Clock, FakeAnthropic, TestClock};
    ///
    /// let clock = TestClock::new(1_800_000_000);
    /// let fake = FakeAnthropic::start_with_clock(
    ///     vec![Account::new("a")],
    ///     Clock::Test(clock.clone()),
    /// )
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn start_with_clock(
        accounts: Vec<Account>,
        clock: Clock,
    ) -> Result<FakeAnthropic, Error> {
        FakeAnthropic::listen(State::new(accounts, Some(clock))?).await
    }

    async fn listen(state: State) -> Result<FakeAnthropic, Error> {
        let started = state.started();
        let state = Arc::new(Mutex::new(state));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(Error::Listen)?;
        let address = listener.local_addr().map_err(Error::Listen)?;
        let counters = Arc::new(Counters::default());
        let accept = tokio::spawn(accept(
            listener,
            Arc::clone(&state),
            Arc::clone(&counters),
            started,
        ));
        Ok(FakeAnthropic {
            address,
            state,
            counters,
            started,
            accept,
        })
    }

    /// Returns the monotonic start instant anchoring all recorded timestamps.
    ///
    /// Applies to [`RecordedRequest::arrived_at`],
    /// [`RecordedRequest::head_arrived_at`],
    /// [`RecordedRequest::headers_sent_at`], and
    /// [`Reply::Pings`](crate::Reply::Pings) timestamps. Uses Tokio's clock,
    /// matching [`std::time::Instant`] unless time is paused.
    pub fn started(&self) -> std::time::Instant {
        self.started.into_std()
    }

    /// Returns the loopback base URL without a trailing slash (for example `http://127.0.0.1:50123`).
    pub fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Replaces the quota reported for `account` and clears any spent-window locks.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownAccount`] or [`Error::SpentWindow`] if any
    /// configured window has utilization `>= 1.0`. Use
    /// [`Reply::WindowSpent`](crate::Reply::WindowSpent) to spend a window.
    pub fn set_quota(&self, account: &AccountId, quota: Quota) -> Result<(), Error> {
        lock(&self.state).set_quota(account, quota)
    }

    /// Returns the current access and refresh tokens accepted for `account`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownAccount`] when `account` is not registered.
    pub fn tokens(&self, account: &AccountId) -> Result<Tokens, Error> {
        lock(&self.state).tokens(account)
    }

    /// Appends a one-shot reply `rule` to the end of the matching queue.
    pub fn script(&self, rule: Rule) {
        lock(&self.state).script(rule);
    }

    /// Returns a snapshot of all requests recorded so far in arrival order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.state).requests()
    }

    /// Drains and returns all requests recorded since the previous call.
    ///
    /// Useful in load tests to release large request bodies. Requests drained
    /// while their reply is still held retain `None` for
    /// [`RecordedRequest::headers_sent_at`].
    pub fn take_requests(&self) -> Vec<RecordedRequest> {
        lock(&self.state).take_requests()
    }

    /// Returns cumulative accepted and currently open TCP connection counts.
    pub fn connections(&self) -> Connections {
        Connections {
            opened: self.counters.opened.load(Ordering::SeqCst),
            open: self.counters.open.load(Ordering::SeqCst),
        }
    }

    /// Returns total response body bytes delivered across all connections so far.
    ///
    /// Because `hyper` only polls the next frame when the socket accepts writes,
    /// pairing this with [`Reply::Endless`](crate::Reply::Endless) verifies
    /// proxy back-pressure when a client stops reading.
    pub fn streamed(&self) -> u64 {
        self.counters.streamed.load(Ordering::SeqCst)
    }

    /// Revokes the access token `account` holds now, as the real API revokes
    /// one before its clock expiry when something else refreshed the same token
    /// family. Every request with it, to the API and to the profile, gets a 401
    /// and uses up no rule, until the account refreshes through the token
    /// endpoint or signs in again.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::AccountId;
    ///
    /// fake.revoke_access_token(&AccountId::new("b"))?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn revoke_access_token(&self, account: &AccountId) -> Result<(), Error> {
        lock(&self.state).revoke(account)
    }

    /// Answers the next refresh of `account` on the token endpoint with
    /// `reply` instead of a grant. Replies scripted for one account are used
    /// in the order scripted, one for each refresh, and a refresh with none
    /// left is granted.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{AccountId, TokenReply};
    ///
    /// let a = AccountId::new("a");
    /// fake.script_token(&a, TokenReply::RateLimited { retry_after: Some(120) })?;
    /// fake.script_token(&a, TokenReply::ServerError { status: 503 })?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn script_token(&self, account: &AccountId, reply: TokenReply) -> Result<(), Error> {
        lock(&self.state).script_token(account, reply)
    }

    /// Grants the next refresh of `account` and holds the reply until
    /// `gate` opens. The account's tokens are replaced when the refresh
    /// arrives, so the refresh token it carried is spent while the reply
    /// that carries the new pair waits: a client killed meanwhile never
    /// learns the new refresh token. It takes its turn among the replies of
    /// [`FakeAnthropic::script_token`].
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{AccountId, Gate};
    ///
    /// let gate = Gate::new();
    /// fake.hold_token(&AccountId::new("a"), &gate)?;
    /// // ... a refresh of `a` arrives and its reply waits ...
    /// gate.open();
    /// # Ok(())
    /// # }
    /// ```
    pub fn hold_token(&self, account: &AccountId, gate: &Gate) -> Result<(), Error> {
        lock(&self.state).hold_token(account, gate)
    }

    /// Gives `account` the profile that `GET /api/oauth/profile` answers with
    /// its access token, and that a sign-in's token reply names. Without one
    /// the profile endpoint answers the account with a 404.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{AccountId, Profile};
    ///
    /// let profile = Profile::new("account-ada", "ada@example.com", "org-1", "Acme")?;
    /// fake.set_profile(&AccountId::new("a"), profile)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_profile(&self, account: &AccountId, profile: Profile) -> Result<(), Error> {
        lock(&self.state).set_profile(account, profile)
    }

    /// Gives `account` a custom JSON body that `GET /api/oauth/usage` answers
    /// with when called using `account`'s access token.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    pub fn set_usage(&self, account: &AccountId, usage: serde_json::Value) -> Result<(), Error> {
        lock(&self.state).set_usage(account, usage)
    }

    /// Answers the next request for `account`'s profile with `reply`
    /// instead of the profile or its 404. Replies scripted for one account
    /// are used in the order scripted, one for each request. A token the
    /// fake does not know, or one the test revoked, still gets its 401 and
    /// uses up none.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{AccountId, ProfileReply};
    ///
    /// fake.script_profile(&AccountId::new("a"), ProfileReply::Forbidden)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn script_profile(&self, account: &AccountId, reply: ProfileReply) -> Result<(), Error> {
        lock(&self.state).script_profile(account, reply)
    }

    /// Answers the next request for `account`'s profile as it would be
    /// answered, with its headers held until `gate` opens, so that a test
    /// can stop or kill the program under test while a sign-in reads the
    /// profile. It takes its turn among the replies of
    /// [`FakeAnthropic::script_profile`].
    ///
    /// # Errors
    ///
    /// [`Error::UnknownAccount`] when the fake has no such account.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::{AccountId, Gate};
    ///
    /// let gate = Gate::new();
    /// fake.hold_profile(&AccountId::new("a"), &gate)?;
    /// // ... a profile read of `a` arrives and its reply waits ...
    /// gate.open();
    /// # Ok(())
    /// # }
    /// ```
    pub fn hold_profile(&self, account: &AccountId, gate: &Gate) -> Result<(), Error> {
        lock(&self.state).hold_profile(account, gate)
    }

    /// Approves an OAuth sign-in URL for `account` and issues a single-use authorization code.
    ///
    /// Validates the required authorize query parameters, records `state`,
    /// `redirect_uri`, and the PKCE challenge, and returns an
    /// [`Authorization`] carrying both the callback URL and paste code.
    ///
    /// `POST /v1/oauth/token` with `grant_type: "authorization_code"` exchanges
    /// the code once when `state`, `redirect_uri`, `client_id`, and the S256
    /// `code_verifier` match. A failed check consumes the code and returns HTTP
    /// 400 `invalid_grant`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownAccount`] when `account` is unknown, or
    /// [`Error::AuthorizeUrl`] when `authorize_url` fails validation.
    ///
    /// ```no_run
    /// # fn example(fake: tug_testkit::FakeAnthropic, printed: &str) -> Result<(), tug_testkit::Error> {
    /// use tug_testkit::AccountId;
    ///
    /// let approved = fake.authorize(&AccountId::new("c"), printed)?;
    /// let paste = approved.pasted_code();
    /// # Ok(())
    /// # }
    /// ```
    pub fn authorize(
        &self,
        account: &AccountId,
        authorize_url: &str,
    ) -> Result<Authorization, Error> {
        lock(&self.state).authorize(account, authorize_url)
    }
}

impl Drop for FakeAnthropic {
    fn drop(&mut self) {
        // The accept task owns every connection's task, so aborting it ends
        // them all, a stalled stream and a reply held at a gate included.
        self.accept.abort();
    }
}

/// A poisoned lock still holds consistent state here: no code path leaves it
/// half changed when a thread panics, so the guard is taken as it is.
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn accept(
    listener: TcpListener,
    state: Arc<Mutex<State>>,
    counters: Arc<Counters>,
    started: Instant,
) {
    let mut connections = JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let (stream, peer_addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file handles, most likely. Wait a moment instead of
            // spinning on the same error.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let state = Arc::clone(&state);
        let guard = ConnectionGuard::new(&counters);
        let counters = Arc::clone(&counters);
        connections.spawn(async move {
            let _guard = guard;
            let service = service_fn(move |request| {
                serve(
                    Arc::clone(&state),
                    Arc::clone(&counters),
                    started,
                    peer_addr,
                    request,
                )
            });
            // A connection's error ends that connection and nothing else: a
            // client that went away, or a reply scripted to drop it.
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// The error a request's service returns to close its connection without a
/// reply.
#[derive(Debug)]
struct Dropped;

impl fmt::Display for Dropped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("connection dropped by the fake")
    }
}

impl std::error::Error for Dropped {}

async fn serve(
    state: Arc<Mutex<State>>,
    counters: Arc<Counters>,
    started: Instant,
    peer_addr: SocketAddr,
    request: Request<Incoming>,
) -> Result<Response<ReplyBody>, Dropped> {
    // hyper calls the service once it has read the head, and the body comes
    // after.
    let head_arrived = started.elapsed();
    let (parts, body) = request.into_parts();
    let body = tokio::time::timeout(BODY_TIMEOUT, read_body(body))
        .await
        .ok()
        .flatten()
        .ok_or(Dropped)?;
    // The body is parsed here, before the lock.
    let recorded = record(&parts, body, peer_addr, head_arrived);
    let (answer, number) = lock(&state).answer(recorded);
    // The wait is outside the lock, so other requests are answered meanwhile.
    if let Some(hold) = &answer.hold {
        hold.wait().await;
    }
    let response = respond(answer.outcome, answer.pause, counters, started)?;
    lock(&state).headers_sent(number);
    Ok(response)
}

async fn read_body(mut body: Incoming) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        if let Ok(data) = frame.ok()?.into_data() {
            bytes.extend_from_slice(&data);
        }
    }
    Some(bytes)
}

fn record(
    parts: &Parts,
    body: Vec<u8>,
    peer_addr: SocketAddr,
    head_arrived: Duration,
) -> RecordedRequest {
    let path = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path().to_owned(), ToString::to_string);
    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
            (name.as_str().to_owned(), value)
        })
        .collect();
    RecordedRequest::new(
        parts.method.as_str().to_owned(),
        path,
        headers,
        body,
        peer_addr,
        head_arrived,
    )
}

fn respond(
    outcome: Outcome,
    pause: Option<Pause>,
    counters: Arc<Counters>,
    started: Instant,
) -> Result<Response<ReplyBody>, Dropped> {
    let Outcome::Send {
        status,
        headers,
        frames,
        ending,
    } = outcome
    else {
        return Err(Dropped);
    };
    let mut response = Response::builder().status(status);
    for (name, value) in headers {
        response = response.header(name, value);
    }
    let repeat = (ending == Ending::Repeats).then(|| Bytes::from(wire::endless_delta()));
    let pause = pause.map(|Pause { after, gate }| {
        let wait: PauseFuture = Box::pin(async move { gate.pass().await });
        (after, wait)
    });
    let pings = match ending {
        Ending::Pings { count, every } => Some(Pings {
            left: count,
            every,
            next: Box::pin(tokio::time::sleep(every)),
            started,
            end: wire::pings_end().into_iter().map(Bytes::from).collect(),
        }),
        Ending::Complete | Ending::Stalls | Ending::Cut | Ending::Repeats => None,
    };
    let body = ReplyBody {
        frames: frames.into_iter().map(Bytes::from).collect(),
        sent: 0,
        pause,
        ending,
        repeat,
        pings,
        flushed: false,
        counters,
    };
    response.body(body).map_err(|_| Dropped)
}

/// Future waiting on a gate embedded in a streaming reply body.
type PauseFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Streamed HTTP reply body delivering frames one by one according to [`Ending`].
struct ReplyBody {
    frames: VecDeque<Bytes>,
    /// Number of frames handed to `hyper` so far.
    sent: usize,
    /// Optional mid-body gate wait `(after_frame_count, future)`.
    pause: Option<(usize, PauseFuture)>,
    ending: Ending,
    /// Repeated chunk used by [`Ending::Repeats`].
    repeat: Option<Bytes>,
    /// Active ping schedule used by [`Ending::Pings`].
    pings: Option<Pings>,
    /// Whether `hyper` has had one pending poll to flush buffered frames before a cut.
    flushed: bool,
    counters: Arc<Counters>,
}

/// A stream of pings under way: how many are left, the time between two,
/// the wait for the next, the zero of their stamps, and the frames that end
/// the stream. The waits keep one pace from the first, so a ping handed out
/// late does not push the ones after it.
struct Pings {
    left: usize,
    every: Duration,
    next: Pin<Box<Sleep>>,
    started: Instant,
    end: VecDeque<Bytes>,
}

impl fmt::Debug for ReplyBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyBody")
            .field("frames", &self.frames.len())
            .field("sent", &self.sent)
            .field("paused", &self.pause.as_ref().map(|(after, _)| after))
            .field("ending", &self.ending)
            .field("pings_left", &self.pings.as_ref().map(|pings| pings.left))
            .finish_non_exhaustive()
    }
}

impl ReplyBody {
    /// Hands `data` to hyper, counted.
    fn send(&mut self, data: Bytes) -> Poll<Option<Result<Frame<Bytes>, Dropped>>> {
        self.sent += 1;
        let length = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.counters.streamed.fetch_add(length, Ordering::SeqCst);
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    /// The next ping once its time has come, stamped as it is handed on,
    /// then the frames that end the stream, then the end.
    fn poll_ping(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Dropped>>> {
        let Some(pings) = &mut self.pings else {
            return Poll::Ready(None);
        };
        let data = if pings.left == 0 {
            match pings.end.pop_front() {
                Some(data) => data,
                None => return Poll::Ready(None),
            }
        } else {
            if pings.next.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            pings.left -= 1;
            let deadline = pings.next.deadline() + pings.every;
            pings.next.as_mut().reset(deadline);
            Bytes::from(wire::ping(pings.started.elapsed()))
        };
        self.send(data)
    }
}

impl Body for ReplyBody {
    type Data = Bytes;
    type Error = Dropped;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Dropped>>> {
        let body = self.get_mut();
        if let Some((after, wait)) = &mut body.pause
            && *after == body.sent
        {
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            body.pause = None;
        }
        if let Some(data) = body.frames.pop_front() {
            return body.send(data);
        }
        match body.ending {
            Ending::Complete => Poll::Ready(None),
            Ending::Repeats => match body.repeat.clone() {
                Some(data) => body.send(data),
                None => Poll::Ready(None),
            },
            // Nothing will wake this body again: the connection stays open
            // until the client closes it or the fake is dropped.
            Ending::Stalls => Poll::Pending,
            // hyper writes what it holds when the body is not ready, so the
            // frames go out before the error, which makes hyper close the
            // connection with the chunked body unfinished.
            Ending::Cut if !body.flushed => {
                body.flushed = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Ending::Cut => Poll::Ready(Some(Err(Dropped))),
            Ending::Pings { .. } => body.poll_ping(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.frames.is_empty() && self.ending == Ending::Complete && self.pause.is_none()
    }

    /// Emits `content-length` for single-frame bodies and chunked encoding for streams.
    fn size_hint(&self) -> SizeHint {
        match (self.frames.len(), self.ending) {
            (0 | 1, Ending::Complete) => {
                let length = self.frames.iter().map(Bytes::len).sum::<usize>();
                SizeHint::with_exact(u64::try_from(length).unwrap_or(u64::MAX))
            }
            (_, _) => SizeHint::default(),
        }
    }
}
