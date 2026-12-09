//! A small server of the control API on `tug.sock` in a state folder. It
//! answers each route with the reply the test gave it, a 404 problem for
//! any other, and keeps what it was sent. A route is its method and its
//! path with the query, such as `GET /v1/sessions?account=7`.

#![allow(dead_code, reason = "each test binary uses a part of this server")]

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixListener;
use tug_client::SOCKET_NAME;
use tug_protocol::{
    ClientMode, Counts, ErrorCode, Launch, LaunchEnd, NewLaunch, Problem, ProxyState, Secret,
    ServerState, SessionCounts, Text, Thresholds, Timestamp,
};

/// The launch the server registers for `tug claude`.
pub const LAUNCH: u64 = 1_795_858_200_009;
/// Its token: made up, and marked so that a search finds any leak.
pub const TOKEN: &str = "5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffee5e1fa11c0ffe";

/// What the server does with a request on one route.
#[derive(Debug, Clone)]
pub enum Answer {
    /// It answers with this status, content type and body.
    Reply {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    },
    /// It reads the request and closes the connection with no reply, as a
    /// server that took the request and never answered.
    Silent,
    /// It reads the request and never replies, leaving the connection open.
    Hang,
    /// The first request gets the first answer, the second the second, and
    /// the last answers every request after it, as a sign-in that is polled
    /// moves on.
    InTurn(Vec<Answer>),
}

impl Answer {
    /// `status` with `value` as JSON.
    pub fn json(status: u16, value: &impl Serialize) -> Answer {
        Answer::Reply {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(value).unwrap(),
        }
    }

    /// 204 and no body.
    pub fn empty() -> Answer {
        Answer::Reply {
            status: 204,
            content_type: "application/json",
            body: Vec::new(),
        }
    }

    /// The problem of `code`, with `detail`.
    pub fn problem(code: ErrorCode, detail: Option<&str>) -> Answer {
        let problem = Problem::new(code, detail.map(Text::new));
        Answer::Reply {
            status: problem.status,
            content_type: Problem::CONTENT_TYPE,
            body: serde_json::to_vec(&problem).unwrap(),
        }
    }

    /// The answer to the `nth` request on its route, counted from 0.
    fn nth(self, nth: usize) -> Answer {
        match self {
            Answer::InTurn(answers) => {
                let last = answers.len().saturating_sub(1);
                answers
                    .into_iter()
                    .nth(nth.min(last))
                    .expect("an answer in turn")
                    .nth(nth)
            }
            answer @ (Answer::Reply { .. } | Answer::Silent | Answer::Hang) => answer,
        }
    }
}

/// The replies the server gives, by route.
#[derive(Debug, Clone, Default)]
pub struct Replies {
    routes: BTreeMap<String, Answer>,
    stop_after_one: bool,
}

impl Replies {
    pub fn new() -> Replies {
        Replies::default()
    }

    /// 200 with `value` as JSON.
    pub fn json(self, route: &str, value: &impl Serialize) -> Replies {
        self.status(route, 200, value)
    }

    /// `status` with `value` as JSON.
    pub fn status(self, route: &str, status: u16, value: &impl Serialize) -> Replies {
        self.raw(route, status, &serde_json::to_string(value).unwrap())
    }

    /// `status` with `body` as it is, as JSON.
    pub fn raw(self, route: &str, status: u16, body: &str) -> Replies {
        self.answer(
            route,
            Answer::Reply {
                status,
                content_type: "application/json",
                body: body.as_bytes().to_vec(),
            },
        )
    }

    /// 200 `text/event-stream` SSE reply with `body`.
    pub fn sse(self, route: &str, body: &str) -> Replies {
        self.answer(
            route,
            Answer::Reply {
                status: 200,
                content_type: "text/event-stream",
                body: body.as_bytes().to_vec(),
            },
        )
    }

    /// 204 and no body.
    pub fn empty(self, route: &str) -> Replies {
        self.answer(route, Answer::empty())
    }

    /// The problem of `code`, with `detail`.
    pub fn problem(self, route: &str, code: ErrorCode, detail: Option<&str>) -> Replies {
        self.answer(route, Answer::problem(code, detail))
    }

    /// `answers` one after another, the last for every request after it.
    pub fn in_turn(self, route: &str, answers: Vec<Answer>) -> Replies {
        self.answer(route, Answer::InTurn(answers))
    }

    /// No reply at all.
    pub fn silent(self, route: &str) -> Replies {
        self.answer(route, Answer::Silent)
    }

    /// Leave the connection open without answering.
    pub fn hang(self, route: &str) -> Replies {
        self.answer(route, Answer::Hang)
    }

    /// Stop after the first connection, as a server that dies between two
    /// calls, and take the socket file with it.
    pub fn stop_after_one(mut self) -> Replies {
        self.stop_after_one = true;
        self
    }

    pub fn answer(mut self, route: &str, answer: Answer) -> Replies {
        self.routes.insert(route.to_owned(), answer);
        self
    }
}

/// What the server was sent: each route, and each body with its route.
#[derive(Debug, Default)]
pub struct Sent {
    pub routes: Vec<String>,
    pub bodies: Vec<(String, Vec<u8>)>,
}

impl Sent {
    /// Each body sent on `route`, read as `T`.
    pub fn bodies<T: DeserializeOwned>(&self, route: &str) -> Vec<T> {
        self.bodies
            .iter()
            .filter(|(sent_on, _)| sent_on == route)
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    }

    pub fn launches(&self) -> Vec<NewLaunch> {
        self.bodies("POST /v1/launches")
    }

    pub fn ends(&self) -> Vec<LaunchEnd> {
        self.bodies(&format!("POST /v1/launches/{LAUNCH}/end"))
    }
}

pub struct Fake {
    sent: Arc<Mutex<Sent>>,
}

impl Fake {
    /// The server, on `tug.sock` in `state_dir`. Its tasks run on the
    /// test's runtime and end with it.
    pub fn start(state_dir: &Path, replies: Replies) -> Fake {
        let socket = state_dir.join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let sent = Arc::new(Mutex::new(Sent::default()));
        let kept = Arc::clone(&sent);
        let stop_after_one = replies.stop_after_one;
        let routes = Arc::new(replies.routes);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (kept, routes) = (Arc::clone(&kept), Arc::clone(&routes));
                let service = service_fn(move |request: Request<Incoming>| {
                    let (kept, routes) = (Arc::clone(&kept), Arc::clone(&routes));
                    async move { answer(request, &kept, &routes).await }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
                if stop_after_one {
                    std::fs::remove_file(&socket).unwrap();
                    break;
                }
            }
        });
        Fake { sent }
    }

    pub fn sent(&self) -> MutexGuard<'_, Sent> {
        self.sent.lock().unwrap()
    }
}

/// The reply to `request`. A silent route fails the service, and hyper
/// then closes the connection without a reply.
async fn answer(
    request: Request<Incoming>,
    sent: &Mutex<Sent>,
    routes: &BTreeMap<String, Answer>,
) -> Result<Response<Full<Bytes>>, io::Error> {
    let route = format!("{} {}", request.method(), request.uri());
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let nth = {
        let mut sent = sent.lock().unwrap();
        let before = sent.routes.iter().filter(|sent| **sent == route).count();
        sent.routes.push(route.clone());
        sent.bodies.push((route.clone(), body.to_vec()));
        before
    };
    let answer = routes
        .get(&route)
        .cloned()
        .unwrap_or_else(|| Answer::problem(ErrorCode::NotFound, None));
    match answer.nth(nth) {
        Answer::Reply {
            status,
            content_type,
            body,
        } => Ok(Response::builder()
            .status(status)
            .header("content-type", content_type)
            .body(Full::new(Bytes::from(body)))
            .unwrap()),
        Answer::Silent => Err(io::Error::other("this route never answers")),
        Answer::Hang => std::future::pending().await,
        Answer::InTurn(_) => unreachable!("an answer in turn is one of its answers"),
    }
}

/// How the server answers `tug claude`.
#[derive(Debug, Clone, Copy)]
pub struct Answers {
    pub default_mode: ClientMode,
    pub hold_seconds: u64,
    /// Refuse to register a launch with `not_saved`.
    pub refuse_launch: bool,
    /// Stop after the first connection.
    pub stop_after_one: bool,
}

impl Answers {
    /// The three routes `tug claude` calls, answered as `tug-api` answers them.
    pub fn replies(self, state_dir: &Path) -> Replies {
        let state = server_state(&state_dir.join("ca").join("ca.pem"), self);
        let launch = Launch {
            id: LAUNCH,
            token: Secret::new(TOKEN),
        };
        let replies = Replies::new()
            .json("GET /v1/server", &state)
            .empty(&format!("POST /v1/launches/{LAUNCH}/end"));
        let replies = if self.refuse_launch {
            replies.problem("POST /v1/launches", ErrorCode::NotSaved, None)
        } else {
            replies.status("POST /v1/launches", 201, &launch)
        };
        if self.stop_after_one {
            replies.stop_after_one()
        } else {
            replies
        }
    }
}

/// A server's state, with the proxy `tug claude` is given.
pub fn server_state(authority: &Path, answers: Answers) -> ServerState {
    let at = |millis| Timestamp::from_unix_millis(millis).unwrap();
    ServerState {
        version: "0.0.0".into(),
        api_revision: tug_protocol::API_REVISION,
        capabilities: vec!["launches".into()],
        pid: 1,
        started_at: at(1_795_858_200_000),
        run: "7f3a09c2".into(),
        testing: true,
        proxy: ProxyState {
            address: "127.0.0.1:3457".parse().unwrap(),
            default_client_mode: answers.default_mode,
            hold_seconds: answers.hold_seconds,
            authority_certificate: authority.to_str().unwrap().to_owned(),
            authority_renews_from: at(1_865_000_000_000),
        },
        current: Vec::new(),
        counts: Counts::default(),
        config_fault: None,
        thresholds: Thresholds::default(),
        next: Vec::new(),
        narrowing: Vec::new(),
        sessions: SessionCounts::default(),
        stall_count: 0,
        max_lag_ms: 0,
        probe: None,
        fleet_forecast: None,
        fleet_timeline: None,
        compact_before_switch: None,
        distribute_mode: tug_protocol::DistributionMode::Off,
        draining_count: 0,
        adaptive: Vec::new(),
        expiry_routing: None,
        warmup: None,
        callback_sync: None,
        drain: tug_protocol::DrainStatus::default(),
        drain_timeout_seconds: None,
        client_limits: Vec::new(),
        caller: None,
        control_url: None,
        starved_max: 0,
        upstream_proxy: None,
        sx: None,
        last_event: "7f3a09c2:0".into(),
    }
}
