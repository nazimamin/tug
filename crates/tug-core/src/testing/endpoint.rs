//! A token endpoint on loopback that answers each refresh as the test
//! scripted it, and grants one when nothing is scripted. Each grant gives
//! new tokens, `renewed-access-<n>` and `renewed-refresh-<n>`, made up.
//! It hears each request whole and keeps the refresh token it carried.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use http::Uri;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// How the endpoint answers one refresh.
#[derive(Debug, Clone)]
pub(crate) enum Scripted {
    /// A 200 with new tokens for eight hours, the refresh token's lapse
    /// stated in seconds when given.
    Grant { lapse_in: Option<u64> },
    /// A 200 with a new access token and no refresh token: the one sent
    /// stays.
    GrantKeeping,
    /// A reply with this status, these headers and this body.
    Reply(u16, Vec<(&'static str, String)>, String),
    /// No answer: the connection stays open until the client leaves.
    Silent,
    /// Closes the socket immediately after reading the request, simulating a
    /// post-send transport reset.
    Reset,
    /// The answer, once the gate opens.
    Gated(Arc<Notify>, Box<Scripted>),
}

impl Scripted {
    /// A JSON reply with `status` and `body`.
    pub(crate) fn json(status: u16, body: &str) -> Scripted {
        Scripted::Reply(status, Vec::new(), body.to_owned())
    }

    /// `invalid_grant`, as the endpoint refuses a dead refresh token.
    pub(crate) fn invalid_grant(status: u16) -> Scripted {
        Scripted::json(
            status,
            r#"{"error":"invalid_grant","error_description":"Refresh token not found or invalid"}"#,
        )
    }

    /// A 429, with its `Retry-After` in seconds when given.
    pub(crate) fn rate_limited(retry_after: Option<u64>) -> Scripted {
        let headers = retry_after
            .map(|seconds| ("retry-after", seconds.to_string()))
            .into_iter()
            .collect();
        Scripted::Reply(
            429,
            headers,
            r#"{"error":{"type":"rate_limit_error"}}"#.to_owned(),
        )
    }
}

/// One request the endpoint heard.
#[derive(Debug, Clone)]
pub(crate) struct Heard {
    /// The refresh token it carried.
    pub(crate) refresh: String,
    /// Its head, as sent.
    pub(crate) head: String,
    /// When it arrived, on Tokio's clock.
    pub(crate) at: Instant,
}

/// The endpoint. Dropping it stops it.
pub(crate) struct Endpoint {
    uri: Uri,
    script: Arc<Mutex<Script>>,
    heard: watch::Receiver<Vec<Heard>>,
    server: JoinHandle<()>,
}

#[derive(Debug, Default)]
struct Script {
    answers: VecDeque<Scripted>,
    granted: u32,
}

impl Endpoint {
    pub(crate) async fn start() -> Endpoint {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let script = Arc::new(Mutex::new(Script::default()));
        let (tell, heard) = watch::channel(Vec::new());
        let tell = Arc::new(tell);
        let answers = Arc::clone(&script);
        let server = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(answer(tcp, Arc::clone(&answers), Arc::clone(&tell)));
            }
        });
        Endpoint {
            uri: format!("http://{address}/v1/oauth/token").parse().unwrap(),
            script,
            heard,
            server,
        }
    }

    /// Where it listens.
    pub(crate) fn uri(&self) -> Uri {
        self.uri.clone()
    }

    /// Answers the next refreshes with these, in order.
    pub(crate) fn script(&self, answers: impl IntoIterator<Item = Scripted>) {
        self.script.lock().unwrap().answers.extend(answers);
    }

    /// Every request heard so far.
    pub(crate) fn heard(&self) -> Vec<Heard> {
        self.heard.borrow().clone()
    }

    /// How many requests it has heard.
    pub(crate) fn count(&self) -> usize {
        self.heard.borrow().len()
    }

    /// Waits until it has heard `count` requests.
    pub(crate) async fn hears(&self, count: usize) {
        let mut heard = self.heard.clone();
        heard.wait_for(|heard| heard.len() >= count).await.unwrap();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Reads one request, notes it, and answers it as scripted.
async fn answer(
    mut tcp: TcpStream,
    script: Arc<Mutex<Script>>,
    tell: Arc<watch::Sender<Vec<Heard>>>,
) {
    let Some((head, body)) = read(&mut tcp).await else {
        return;
    };
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let refresh = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|body| body["refresh_token"].as_str().map(str::to_owned))
        .or_else(|| {
            body_text
                .split('&')
                .find_map(|pair| pair.strip_prefix("refresh_token=").map(str::to_owned))
        })
        .unwrap_or_default();
    let next = script
        .lock()
        .unwrap()
        .answers
        .pop_front()
        .unwrap_or(Scripted::Grant { lapse_in: None });
    tell.send_modify(|heard| {
        heard.push(Heard {
            refresh,
            head,
            at: Instant::now(),
        });
    });
    let mut next = next;
    while let Scripted::Gated(gate, inner) = next {
        gate.notified().await;
        next = *inner;
    }
    if matches!(next, Scripted::Reset) {
        return;
    }
    let Some(reply) = written(next, &script) else {
        let mut rest = Vec::new();
        let _ = tcp.read_to_end(&mut rest).await;
        return;
    };
    let _ = tcp.write_all(reply.as_bytes()).await;
    let _ = tcp.shutdown().await;
}

/// The reply `next` writes, or `None` for no answer. A grant counts as the
/// next one.
fn written(next: Scripted, script: &Mutex<Script>) -> Option<String> {
    let granted = || {
        let mut script = script.lock().unwrap();
        script.granted += 1;
        script.granted
    };
    let (status, headers, body) = match next {
        Scripted::Grant { lapse_in } => {
            let lapse = lapse_in
                .map(|seconds| format!(r#","refresh_token_expires_in":{seconds}"#))
                .unwrap_or_default();
            let n = granted();
            let body = format!(
                r#"{{"access_token":"renewed-access-{n}","refresh_token":"renewed-refresh-{n}","token_type":"Bearer","expires_in":28800{lapse}}}"#
            );
            (200, Vec::new(), body)
        }
        Scripted::GrantKeeping => {
            let n = granted();
            let body = format!(
                r#"{{"access_token":"renewed-access-{n}","token_type":"Bearer","expires_in":28800}}"#
            );
            (200, Vec::new(), body)
        }
        Scripted::Reply(status, headers, body) => (status, headers, body),
        Scripted::Silent | Scripted::Reset | Scripted::Gated(..) => return None,
    };
    let mut reply = format!(
        "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        reply.push_str(&format!("{name}: {value}\r\n"));
    }
    reply.push_str("\r\n");
    reply.push_str(&body);
    Some(reply)
}

/// A request's head and the body its `content-length` states.
async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).ok()?;
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((head, body))
}
