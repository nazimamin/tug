//! Traffic generator for request latency, chunk delay, and per-request memory
//! benchmarks.
//!
//! Each conversation maintains its own `CONNECT` tunnel with MITM TLS and
//! HTTP/1.1 inside, matching how Claude Code talks to Tug in MITM mode. Each
//! connection records the timestamp of its final socket write before a
//! response arrives, and the fake upstream records header arrival time keyed
//! by request tag.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::{self, Connection, SendRequest};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_rustls::client::TlsStream;
use tug_testkit::{Account, FakeAnthropic, Gate, Reply, Rule};

use super::program::Server;
use super::{Alone, Chunk, PerRequest, Shape, Spread};
use crate::client::{MESSAGES_PATH, Mitm, REQUEST_TAG, tunnel_message};
use crate::error::Error;
use crate::guard;

/// How long a wave may take to be held whole at the fake, and then to have
/// every reply.
const WAVE_LIMIT: Duration = Duration::from_secs(120);
/// The model every request names.
const MODEL: &str = "claude-opus-5";
/// The text of each tool result, repeated to fill a body: made up.
const FILLER: &str = "the quick brown fox jumps over the lazy dog. ";
/// The size of each tool result in a body.
const RESULT_BYTES: usize = 4 * 1024;
/// The soft limit of open files the bench asks for: its 200 clients and
/// the fake's 200 connections from the proxy are 400 sockets in this
/// process, and macOS starts a process with a soft limit of 256.
const OPEN_FILES: u64 = 4096;
/// Maximum concurrent requests sent per batch while the proxy opens new
/// upstream connections.
///
/// macOS caps listening backlogs at 128 (`kern.ipc.somaxconn`) and resets
/// connections beyond that limit, which causes the proxy to abort requests
/// without a reply. Using half that limit lets the fake's accept loop lag by a
/// full batch without dropping connections.
const WARMUP_BATCH_SIZE: usize = 64;

/// Raises this process's soft limit of open files to [`OPEN_FILES`], within
/// the hard limit. Where it cannot, the run goes on and a wave that runs out
/// fails with the system's words.
pub(super) fn raise_open_files() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    if let Ok((soft, hard)) = getrlimit(Resource::RLIMIT_NOFILE)
        && soft < OPEN_FILES
    {
        // A refusal leaves the limit as it was, which is what failing would.
        let _ = setrlimit(Resource::RLIMIT_NOFILE, OPEN_FILES.min(hard), hard);
    }
}

/// The conversations of a run, the fake they reach through the proxy, and
/// the server whose memory a wave reads.
pub(super) struct Traffic<'a> {
    fake: &'a FakeAnthropic,
    server: &'a Server,
    conversations: Vec<Conversation>,
    tags: usize,
    /// Whether the fake asks the proxy to close each upstream connection
    /// after its reply, so that the proxy keeps none idle.
    close_upstream: bool,
    /// Whether a wave has had its replies with the upstream connections
    /// kept, so that the proxy holds one open for each conversation.
    warmed: bool,
    /// What the memory probe does while the next wave is held.
    while_held: Option<Box<dyn FnOnce() -> Result<(), Error> + 'a>>,
}

impl std::fmt::Debug for Traffic<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Traffic")
            .field("conversations", &self.conversations.len())
            .finish_non_exhaustive()
    }
}

/// What one request of a wave saw: its tag, when its last byte was written,
/// and the status of its reply.
#[derive(Debug, Clone, Copy)]
struct Sent {
    tag: usize,
    written: Instant,
    status: u16,
}

impl<'a> Traffic<'a> {
    /// One conversation for each of `shape`'s sessions and conversations,
    /// each with its own body and its connection open. The connections are
    /// opened one after another: no measure times them, and 200 opened at
    /// once can overflow the proxy's queue of connections to accept, which
    /// macOS holds to 128 (`kern.ipc.somaxconn`) and resets past that when
    /// the proxy is slow to accept on a busy machine.
    pub(super) async fn open(
        fake: &'a FakeAnthropic,
        server: &'a Server,
        shape: &Shape,
    ) -> Result<Traffic<'a>, Error> {
        let mitm = server.mitm()?;
        let mut conversations = Vec::with_capacity(shape.in_flight());
        for session in 0..shape.sessions {
            for conversation in 0..shape.conversations {
                let opening = format!("conversation {conversation} of session {session}");
                conversations.push(Conversation {
                    session: format!("bench-session-{session}"),
                    body: body(&opening, shape.body_bytes),
                    mitm: mitm.clone(),
                    link: None,
                });
            }
        }
        for conversation in &mut conversations {
            conversation.link().await?;
        }
        Ok(Traffic {
            fake,
            server,
            conversations,
            tags: 0,
            close_upstream: false,
            warmed: false,
            while_held: None,
        })
    }

    /// The warm-up wave alone, whose times and size are thrown away.
    pub(super) async fn warm_up(&mut self) -> Result<(), Error> {
        self.wave().await.map(|_| ())
    }

    /// Makes the fake ask the proxy to close each upstream connection after
    /// its reply, for the memory probe.
    pub(super) fn close_upstream(&mut self) {
        self.close_upstream = true;
    }

    /// One wave, as [`Traffic::requests`] sends it, for the memory probe:
    /// the resident size while it is held, after `while_held` has run.
    pub(super) async fn one_wave(
        &mut self,
        while_held: impl FnOnce() -> Result<(), Error> + 'a,
    ) -> Result<u64, Error> {
        self.while_held = Some(Box::new(while_held));
        self.wave().await.map(|(_, held)| held)
    }

    /// The first row and the memory of a request in flight. One wave warms
    /// the proxy's upstream connections, and its times are thrown away.
    /// Then `shape.timed_requests` requests are timed one at a time while
    /// every other conversation's request is held at the fake, which is the
    /// row. Then `shape.waves` bursts, kept beside the row. The server's
    /// resident size is read while each wave is held and after each has its
    /// replies, and the cost of a request is read against `fresh`, the size
    /// before any load.
    pub(super) async fn requests(&mut self, shape: &Shape, fresh: u64) -> Result<Requests, Error> {
        let mut held = Vec::with_capacity(shape.waves + 1);
        let mut after = Vec::with_capacity(shape.waves + 1);
        let (_, resident) = self.wave().await?;
        held.push(resident);
        after.push(self.server.resident()?);
        let alone = self.alone(shape.timed_requests).await?;
        let mut times = Vec::new();
        for _ in 0..shape.waves {
            let (measured, resident) = self.wave().await?;
            times.extend(measured);
            held.push(resident);
            after.push(self.server.resident()?);
        }
        let requests = self.conversations.len();
        let body = self.conversations.first().map_or(0, |c| c.body.len());
        Ok(Requests {
            alone,
            burst: Spread::of(times, "the bursts")?,
            per_request: PerRequest::new(fresh, held, after, requests, body),
        })
    }

    /// The first row: every conversation but one sends its request, held
    /// at the fake's gate as a wave holds it, and the one left sends
    /// `samples` requests one after another, each answered at once. Each is
    /// timed from its last write to the fake's having its head. The held
    /// requests then have their replies.
    async fn alone(&mut self, samples: usize) -> Result<Alone, Error> {
        let mut timed = self.conversations.pop().ok_or_else(|| Error::Unexpected {
            what: "the bench's shape",
            detail: "it has no conversation".to_owned(),
        })?;
        let others = std::mem::take(&mut self.conversations);
        let count = others.len();
        let gate = Gate::new();
        for _ in 0..count {
            self.fake
                .script(Rule::next(Reply::Text("ok".to_owned())).held_by(&gate));
        }
        let group = self.group(count);
        let mut holding = self.hold(others, &gate, group).await?;
        let started = self.fake.started();
        let mut times = Vec::with_capacity(samples);
        let mut others_in_flight = count;
        for _ in 0..samples {
            // The held rules are used up, so this one is the timed request's.
            self.fake.script(Rule::next(Reply::Text("ok".to_owned())));
            let sent = timed.exchange(self.tags).await?;
            self.tags += 1;
            others_in_flight = others_in_flight.min(gate.held());
            times.push(time(&heads(self.fake), started, &sent)?);
        }
        self.conversations.push(timed);
        gate.open();
        for sent in self.replies(&mut holding).await? {
            ensure_ok_status(&sent)?;
        }
        // The fake's record of the held requests is let go.
        drop(heads(self.fake));
        let spread = Spread::of(times, "the requests timed one at a time")?;
        Ok(Alone::new(spread, others_in_flight))
    }

    /// Returns the batch size for a wave of `count` requests: all at once once
    /// upstream connections are warm, or [`WARMUP_BATCH_SIZE`] while dialing
    /// fresh upstream connections.
    fn group(&self, count: usize) -> usize {
        if self.warmed && !self.close_upstream {
            count
        } else {
            WARMUP_BATCH_SIZE
        }
    }

    /// Waits for every request of `sending` to have its reply, gives each
    /// conversation back, and gives what each request saw.
    async fn replies(
        &mut self,
        sending: &mut JoinSet<(Conversation, Result<Sent, Error>)>,
    ) -> Result<Vec<Sent>, Error> {
        let mut sent = Vec::with_capacity(sending.len());
        while let Some(joined) = tokio::time::timeout(WAVE_LIMIT, sending.join_next())
            .await
            .map_err(chained_http_error("have every reply of a wave"))?
        {
            let (conversation, result) =
                joined.map_err(chained_http_error("join a request's task"))?;
            self.conversations.push(conversation);
            sent.push(result?);
        }
        Ok(sent)
    }

    /// Sends one wave of concurrent requests, holds them at a gate to measure
    /// server resident memory, and returns request latencies and RSS.
    ///
    /// Sends all requests together once upstream connections are warm, or in
    /// batches of [`WARMUP_BATCH_SIZE`] when dialing new upstream connections.
    async fn wave(&mut self) -> Result<(Vec<Duration>, u64), Error> {
        let count = self.conversations.len();
        let gate = Gate::new();
        for _ in 0..count {
            let mut rule = Rule::next(Reply::Text("ok".to_owned())).held_by(&gate);
            if self.close_upstream {
                rule = rule.with_header("connection", "close");
            }
            self.fake.script(rule);
        }
        let group = self.group(count);
        let conversations = std::mem::take(&mut self.conversations);
        let mut sending = self.hold(conversations, &gate, group).await?;
        if let Some(while_held) = self.while_held.take() {
            while_held()?;
        }
        let resident = self.server.resident()?;
        gate.open();
        let sent = self.replies(&mut sending).await?;
        self.warmed = !self.close_upstream;
        let heads = heads(self.fake);
        let started = self.fake.started();
        let times = sent
            .iter()
            .map(|one| time(&heads, started, one))
            .collect::<Result<Vec<_>, Error>>()?;
        Ok((times, resident))
    }

    /// Sends the request of each of `conversations`, `group` at a time, and
    /// waits after each group until every request sent so far is held at
    /// `gate`, so that each group's upstream connections are open at the
    /// fake before the next group starts. Gives the requests' tasks, which
    /// end when the gate opens.
    async fn hold(
        &mut self,
        conversations: Vec<Conversation>,
        gate: &Gate,
        group: usize,
    ) -> Result<JoinSet<(Conversation, Result<Sent, Error>)>, Error> {
        let count = conversations.len();
        let mut sending = JoinSet::new();
        let mut left = conversations.into_iter();
        let mut sent = 0;
        while sent < count {
            for conversation in left.by_ref().take(group.max(1)) {
                sending.spawn(conversation.send(self.tags));
                self.tags += 1;
                sent += 1;
            }
            let held = tokio::time::timeout(WAVE_LIMIT, gate.wait_until_held(sent));
            tokio::select! {
                held = held => held.map_err(|_| Error::Http {
                    action: "hold a wave at the fake",
                    detail: format!(
                        "{} of the {sent} requests sent of {count} reached it in {WAVE_LIMIT:?}",
                        gate.held()
                    ),
                })?,
                ended = sending.join_next() => return Err(ended_early(ended)),
            }
        }
        Ok(sending)
    }

    /// The second row: `shape.streams` streams of pings at once through the
    /// proxy, on the conversations' connections, then as many straight to
    /// the fake on `account`'s token. Both halves spread their starts evenly
    /// across one `shape.ping_every` interval on already-open connections so
    /// all `shape.streams` streams overlap without colliding in a synthetic
    /// sub-millisecond lockstep burst. Each ping's delay is the moment it
    /// arrived less the moment the fake handed it out.
    pub(super) async fn pings(&mut self, shape: &Shape, account: &Account) -> Result<Chunk, Error> {
        if shape.streams > self.conversations.len() {
            return Err(Error::Unexpected {
                what: "the bench's shape",
                detail: "more streams than conversations".to_owned(),
            });
        }
        let reply = Reply::Pings {
            count: shape.pings,
            every: shape.ping_every,
        };
        let started = self.fake.started();
        let through_tug = self.pings_through_tug(shape, &reply, started).await?;
        let direct = self.pings_direct(shape, account, &reply, started).await?;
        Ok(Chunk::new(through_tug, direct))
    }

    /// Runs `shape.streams` concurrent ping streams through the proxy on the
    /// conversations' open tunnels, staggered evenly across `shape.ping_every`.
    async fn pings_through_tug(
        &mut self,
        shape: &Shape,
        reply: &Reply,
        started: Instant,
    ) -> Result<Spread, Error> {
        for _ in 0..shape.streams {
            self.fake.script(Rule::next(reply.clone()));
        }
        let mut streaming = JoinSet::new();
        for (index, conversation) in self.conversations.drain(..shape.streams).enumerate() {
            let offset = stream_offset(index, shape.streams, shape.ping_every);
            streaming.spawn(conversation.stream(started, offset));
        }
        let mut through_tug = Vec::new();
        while let Some(joined) = streaming.join_next().await {
            let (conversation, delays) =
                joined.map_err(chained_http_error("join a stream's task"))?;
            self.conversations.push(conversation);
            through_tug.extend(delays?);
        }
        Spread::of(through_tug, "the pings through Tug")
    }

    /// Runs `shape.streams` concurrent ping streams straight to the fake on
    /// pre-opened connections, using the same stagger as [`Self::pings_through_tug`].
    async fn pings_direct(
        &self,
        shape: &Shape,
        account: &Account,
        reply: &Reply,
        started: Instant,
    ) -> Result<Spread, Error> {
        let token = self.fake.tokens(&account.id).map_err(Error::Fake)?.access;
        let origin = self.fake.base_url();
        let mut direct_links = Vec::with_capacity(shape.streams);
        for _ in 0..shape.streams {
            direct_links.push(connect_direct(&origin).await?);
        }
        for _ in 0..shape.streams {
            self.fake.script(Rule::next(reply.clone()));
        }
        let mut streaming = JoinSet::new();
        for (index, link) in direct_links.into_iter().enumerate() {
            let offset = stream_offset(index, shape.streams, shape.ping_every);
            streaming.spawn(direct_stream(link, token.clone(), started, offset));
        }
        let mut direct = Vec::new();
        while let Some(joined) = streaming.join_next().await {
            direct.extend(joined.map_err(chained_http_error("join a stream's task"))??);
        }
        Spread::of(direct, "the pings straight to the fake")
    }
}

/// Start offset for stream `index` of `streams`, spreading stream launches
/// evenly across one `every` interval so every stream runs concurrently at a
/// steady chunk rate instead of synchronizing into one microburst per tick.
fn stream_offset(index: usize, streams: usize, every: Duration) -> Duration {
    let Ok(index) = u32::try_from(index) else {
        return Duration::ZERO;
    };
    let Ok(streams) = u32::try_from(streams.max(1)) else {
        return Duration::ZERO;
    };
    (every / streams) * index
}

/// When the head of each tagged request reached the fake, as time since the
/// fake started. The fake's record is taken, so that the bodies of a wave
/// are let go.
fn heads(fake: &FakeAnthropic) -> HashMap<usize, Duration> {
    fake.take_requests()
        .iter()
        .filter_map(|request| {
            let tag = request.header(REQUEST_TAG)?.parse().ok()?;
            Some((tag, request.head_arrived_at()))
        })
        .collect()
}

/// The time of `sent` from its last write to the fake's having its head,
/// which `heads` holds by tag as time since `started`.
fn time(
    heads: &HashMap<usize, Duration>,
    started: Instant,
    sent: &Sent,
) -> Result<Duration, Error> {
    ensure_ok_status(sent)?;
    let head = heads.get(&sent.tag).ok_or_else(|| Error::Unexpected {
        what: "the fake's record of a wave",
        detail: format!("no request carried the tag {}", sent.tag),
    })?;
    Ok((started + *head).saturating_duration_since(sent.written))
}

/// Fails if the response status is not HTTP 200.
fn ensure_ok_status(sent: &Sent) -> Result<(), Error> {
    if sent.status == 200 {
        return Ok(());
    }
    Err(Error::Unexpected {
        what: "a reply of a wave",
        detail: format!("its status was {}", sent.status),
    })
}

/// What [`Traffic::requests`] measured.
#[derive(Debug)]
pub(super) struct Requests {
    /// The first row.
    pub(super) alone: Alone,
    /// The bursts, kept beside it.
    pub(super) burst: Spread,
    /// The memory of a request in flight.
    pub(super) per_request: PerRequest,
}

/// What a request's task gave back when it was joined.
type Joined = Option<Result<(Conversation, Result<Sent, Error>), tokio::task::JoinError>>;

/// The error of a request that ended before its wave was whole.
fn ended_early(ended: Joined) -> Error {
    let detail = match ended {
        Some(Ok((_, Ok(sent)))) => format!("its reply came at once, with status {}", sent.status),
        Some(Ok((_, Err(error)))) => error.to_string(),
        Some(Err(error)) => error.to_string(),
        None => "no request was sent".to_owned(),
    };
    Error::Http {
        action: "send a wave",
        detail: format!("a request ended before its wave was whole: {detail}"),
    }
}

/// Maps a client error to [`Error::Http`] while preserving the full source
/// error chain.
///
/// `hyper` reports peer resets as `connection error`, with the underlying cause
/// (such as missing TLS `close_notify`) carried only in `source()`.
fn chained_http_error<E: std::error::Error>(action: &'static str) -> impl FnOnce(E) -> Error {
    move |error| {
        let mut detail = error.to_string();
        let mut cause = error.source();
        while let Some(under) = cause {
            detail.push_str(": ");
            detail.push_str(&under.to_string());
            cause = under.source();
        }
        Error::Http { action, detail }
    }
}

/// A body of `bytes` bytes that holds tool blocks, so that the proxy's
/// repair check reads it whole: a first user message, then pairs of a
/// `tool_use` and its `tool_result`, as a session that reads files sends
/// them. The first message is padded to make the size exact.
fn body(opening: &str, bytes: usize) -> Bytes {
    let result: String = FILLER.chars().cycle().take(RESULT_BYTES).collect();
    let build = |padding: usize, pairs: usize| {
        let mut messages =
            vec![json!({"role": "user", "content": format!("{opening}{}", "x".repeat(padding))})];
        for pair in 0..pairs {
            let id = format!("toolu_{pair}");
            messages.push(json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "read", "input": {"file": format!("file-{pair}")}}
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": result}
            ]}));
        }
        json!({"model": MODEL, "max_tokens": 64, "stream": true, "messages": messages}).to_string()
    };
    let base = build(0, 0).len();
    let pair = build(0, 1).len() - base;
    // Later pairs have longer IDs, so the first guess can be a pair over.
    let mut pairs = bytes.saturating_sub(base) / pair.max(1);
    let mut unpadded = build(0, pairs).len();
    while pairs > 0 && unpadded > bytes {
        pairs -= 1;
        unpadded = build(0, pairs).len();
    }
    Bytes::from(build(bytes.saturating_sub(unpadded), pairs))
}

/// A short streamed request, which the fake answers with pings.
fn ping_body() -> Bytes {
    let body = json!({"model": MODEL, "max_tokens": 64, "stream": true,
        "messages": [{"role": "user", "content": "pings"}]});
    Bytes::from(body.to_string())
}

type Tunnel = TokioIo<TlsStream<TimestampedIo<TcpStream>>>;

/// One conversation: its session, its body, how it reaches the proxy, and
/// its open connection, which it keeps from one request to the next as a
/// client does.
struct Conversation {
    session: String,
    body: Bytes,
    mitm: Mitm,
    link: Option<Link>,
}

/// A connection to the proxy: the half that sends, the connection that
/// carries it, whether that connection is still open, and the moment of its
/// last write.
struct Link {
    sender: SendRequest<Full<Bytes>>,
    connection: Pin<Box<Connection<Tunnel, Full<Bytes>>>>,
    open: bool,
    stamp: WriteTimestamp,
}

impl Conversation {
    /// Sends the conversation's request tagged `tag`, reads its reply, and
    /// gives the conversation back with what it saw.
    async fn send(mut self, tag: usize) -> (Conversation, Result<Sent, Error>) {
        let result = self.exchange(tag).await;
        (self, result)
    }

    async fn exchange(&mut self, tag: usize) -> Result<Sent, Error> {
        let request = tunnel_message(&self.session, Some(tag), self.body.clone())?;
        let link = self.link().await?;
        let stamp = link.stamp.clone();
        let sender = &mut link.sender;
        let work = async move {
            sender
                .ready()
                .await
                .map_err(chained_http_error("wait for the connection"))?;
            let response = sender
                .send_request(request)
                .await
                .map_err(chained_http_error("send a request of a wave"))?;
            let written = stamp.last().ok_or_else(|| Error::Unexpected {
                what: "a request of a wave",
                detail: "nothing was written".to_owned(),
            })?;
            let status = response.status().as_u16();
            response
                .into_body()
                .collect()
                .await
                .map_err(chained_http_error("read a reply of a wave"))?;
            Ok(Sent {
                tag,
                written,
                status,
            })
        };
        drive(link.connection.as_mut(), &mut link.open, work).await
    }

    /// Sends a short request that the fake answers with pings after `offset`,
    /// and gives each ping's delay.
    async fn stream(
        mut self,
        started: Instant,
        offset: Duration,
    ) -> (Conversation, Result<Vec<Duration>, Error>) {
        let result = async {
            if !offset.is_zero() {
                tokio::time::sleep(offset).await;
            }
            let request = tunnel_message(&self.session, None, ping_body())?;
            let link = self.link().await?;
            let sender = &mut link.sender;
            let work = async move {
                sender
                    .ready()
                    .await
                    .map_err(chained_http_error("wait for the connection"))?;
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(chained_http_error("send a request for pings"))?;
                read_pings(response.into_body(), started).await
            };
            drive(link.connection.as_mut(), &mut link.open, work).await
        }
        .await;
        (self, result)
    }

    /// The open connection, made anew when there is none or the proxy
    /// closed the last.
    async fn link(&mut self) -> Result<&mut Link, Error> {
        let usable = self
            .link
            .as_ref()
            .is_some_and(|link| link.open && !link.sender.is_closed());
        if !usable {
            self.link = Some(connect(&self.mitm).await?);
        }
        self.link.as_mut().ok_or_else(|| Error::Unexpected {
            what: "a conversation",
            detail: "it has no connection".to_owned(),
        })
    }
}

/// Opens a tunnel through the proxy, with TLS and HTTP/1.1 inside it.
async fn connect(mitm: &Mitm) -> Result<Link, Error> {
    guard::refuse_address(mitm.proxy(), "the proxy under load")?;
    let tcp = TcpStream::connect(mitm.proxy())
        .await
        .map_err(chained_http_error("connect to the proxy"))?;
    let _ = tcp.set_nodelay(true);
    let stamp = WriteTimestamp::default();
    let tls = mitm
        .connect(TimestampedIo {
            io: tcp,
            stamp: stamp.clone(),
        })
        .await?;
    let (sender, connection) = http1::handshake(TokioIo::new(tls))
        .await
        .map_err(chained_http_error("start HTTP/1.1 in the tunnel"))?;
    Ok(Link {
        sender,
        connection: Box::pin(connection),
        open: true,
        stamp,
    })
}

/// An already-open HTTP/1.1 connection straight to the fake for one direct
/// ping stream.
struct DirectLink {
    address: String,
    sender: SendRequest<Full<Bytes>>,
    connection: Pin<Box<Connection<TokioIo<TcpStream>, Full<Bytes>>>>,
}

/// Opens a direct HTTP/1.1 connection to `origin` before timing ping streams.
async fn connect_direct(origin: &str) -> Result<DirectLink, Error> {
    let address = origin.trim_start_matches("http://").to_owned();
    let tcp = TcpStream::connect(&address)
        .await
        .map_err(chained_http_error("connect to the fake"))?;
    let _ = tcp.set_nodelay(true);
    guard::refuse_address(
        tcp.peer_addr()
            .map_err(chained_http_error("name the fake"))?,
        "the fake",
    )?;
    let (sender, connection) = http1::handshake(TokioIo::new(tcp))
        .await
        .map_err(chained_http_error("start HTTP/1.1 with the fake"))?;
    Ok(DirectLink {
        address,
        sender,
        connection: Box::pin(connection),
    })
}

/// A stream of pings straight from the fake on `link` with `token`, which the
/// fake knows, started after `offset`.
async fn direct_stream(
    mut link: DirectLink,
    token: String,
    started: Instant,
    offset: Duration,
) -> Result<Vec<Duration>, Error> {
    if !offset.is_zero() {
        tokio::time::sleep(offset).await;
    }
    let request = Request::post(MESSAGES_PATH)
        .header(HOST, link.address)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Full::new(ping_body()))
        .map_err(chained_http_error("build a request for pings"))?;
    let work = async move {
        let response = link
            .sender
            .send_request(request)
            .await
            .map_err(chained_http_error("send a request for pings"))?;
        read_pings(response.into_body(), started).await
    };
    let mut open = true;
    drive(link.connection.as_mut(), &mut open, work).await
}

/// Reads a stream of pings to its end, and gives the delay of each: when the
/// chunk that ended it arrived, less the `sent_at_ns` the fake stamped it
/// with, both as time since `started`.
async fn read_pings(mut body: Incoming, started: Instant) -> Result<Vec<Duration>, Error> {
    let mut delays = Vec::new();
    let mut pending = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(chained_http_error("read a stream of pings"))?;
        let arrived = started.elapsed();
        let Ok(data) = frame.into_data() else {
            continue;
        };
        pending.extend_from_slice(&data);
        while let Some(end) = pending.windows(2).position(|pair| pair == b"\n\n") {
            let event: Vec<u8> = pending.drain(..end + 2).collect();
            if let Some(sent) = ping_sent_at(&event) {
                delays.push(arrived.saturating_sub(sent));
            }
        }
    }
    Ok(delays)
}

/// The stamp of a `ping` event, from its `data` line.
fn ping_sent_at(event: &[u8]) -> Option<Duration> {
    let text = std::str::from_utf8(event).ok()?;
    let data = text.lines().find_map(|line| line.strip_prefix("data: "))?;
    let value: serde_json::Value = serde_json::from_str(data).ok()?;
    (value["type"] == "ping").then_some(())?;
    value["sent_at_ns"].as_u64().map(Duration::from_nanos)
}

/// Runs `work` while polling the connection it talks over, which hyper's
/// client needs to make progress, and leaves the connection for the next
/// request. A connection that ends is marked closed and not polled again.
async fn drive<C, T>(
    mut connection: Pin<&mut C>,
    open: &mut bool,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error>
where
    C: Future + ?Sized,
{
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return done,
            _ = connection.as_mut(), if *open => *open = false,
        }
    }
}

/// Shared timestamp recording when the last socket write completed.
#[derive(Debug, Clone, Default)]
struct WriteTimestamp(Arc<Mutex<Option<Instant>>>);

impl WriteTimestamp {
    fn note(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    fn last(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Transport wrapper that timestamps each completed socket write.
///
/// Sits underneath TLS so the last recorded write before a response header
/// corresponds to the final TLS record of the request.
#[derive(Debug)]
struct TimestampedIo<IO> {
    io: IO,
    stamp: WriteTimestamp,
}

impl<IO: AsyncRead + Unpin> AsyncRead for TimestampedIo<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for TimestampedIo<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_write(cx, buf);
        if matches!(polled, Poll::Ready(Ok(written)) if written > 0) {
            this.stamp.note();
        }
        polled
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.io).poll_write_vectored(cx, bufs);
        if matches!(polled, Poll::Ready(Ok(written)) if written > 0) {
            this.stamp.note();
        }
        polled
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_has_the_size_asked_and_pairs_of_tool_blocks() {
        for bytes in [16 * 1024, 1024 * 1024] {
            let body = body("conversation 0 of session 0", bytes);
            assert_eq!(body.len(), bytes);
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let messages = json["messages"].as_array().unwrap();
            assert!(messages.len() > 3, "{}", messages.len());
            assert_eq!(messages[1]["content"][0]["type"], "tool_use");
            assert_eq!(messages[2]["content"][0]["type"], "tool_result");
            assert_eq!(
                messages[2]["content"][0]["tool_use_id"],
                messages[1]["content"][0]["id"]
            );
        }
    }

    #[test]
    fn a_ping_is_read_by_its_stamp_and_other_events_are_not() {
        let ping = b"event: ping\ndata: {\"type\":\"ping\",\"sent_at_ns\":1500}\n\n";
        assert_eq!(ping_sent_at(ping), Some(Duration::from_nanos(1500)));
        let start = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
        assert_eq!(ping_sent_at(start), None);
    }

    #[test]
    fn stream_offsets_spread_evenly_across_one_ping_interval() {
        let every = Duration::from_millis(10);
        assert_eq!(stream_offset(0, 50, every), Duration::ZERO);
        assert_eq!(stream_offset(1, 50, every), Duration::from_micros(200));
        assert_eq!(stream_offset(49, 50, every), Duration::from_micros(9_800));
        assert_eq!(stream_offset(0, 0, every), Duration::ZERO);
    }
}
