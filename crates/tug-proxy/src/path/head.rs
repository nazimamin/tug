//! Pre-relay inspection of upstream response headers, error bodies, and stream starts.
//!
//! Most replies are classified from status and headers alone. Error responses
//! whose body identifies the refusal reason buffer up to [`ERROR_BODY_LIMIT`],
//! and retryable streams peek ahead up to the first deciding event or
//! [`HEAD_WAIT`] before committing to relay to the client. All classification
//! logic lives in `tug-providers`.

use std::fmt;

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Response, StatusCode};
use tokio::time::Instant;
use tug_core::net::{Body, Incoming};
use tug_core::{Flight, Head, Model};
use tug_providers::{
    Cause, ERROR_BODY_LIMIT, HEAD_WAIT, Provider as WireProvider, ReplyHead, ReplyTo,
    StreamScanner, WirePolicy,
};

use crate::reply;

/// Upstream reply inspected before relay, holding any already-read chunks and
/// optional stream scanner state.
pub(crate) struct PendingReply {
    pub(crate) status: StatusCode,
    pub(crate) head: ReplyHead,
    pub(crate) held: Vec<Bytes>,
    pub(crate) body: Body,
    /// Transport error encountered while peeking, delivered after held chunks.
    pub(crate) failed: Option<Cause>,
    /// Scanner pre-fed with `held` when peeking a stream head.
    pub(crate) scanner: Option<StreamScanner>,
}

/// Saved upstream refusal (usage-credits or unsupported-model) relayed verbatim
/// if every candidate account refuses for the same reason.
#[derive(Clone)]
pub(crate) struct KeptRefusal {
    pub(crate) status: StatusCode,
    pub(crate) head: ReplyHead,
    pub(crate) body: Bytes,
}

impl KeptRefusal {
    pub(crate) fn reply(self) -> Response<reply::Body> {
        let mut response = Response::new(reply::Body::full(Some(self.body)));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.head.into_headers();
        response
    }
}

impl fmt::Debug for PendingReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held: usize = self.held.iter().map(Bytes::len).sum();
        f.debug_struct("PendingReply")
            .field("status", &self.status)
            .field("head", &self.head)
            .field("held_chunks", &self.held.len())
            .field("held_bytes", &held)
            .field("body", &self.body)
            .field("failed", &self.failed)
            .field("scanned", &self.scanner.is_some())
            .finish()
    }
}

impl fmt::Debug for KeptRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeptRefusal")
            .field("status", &self.status)
            .field("head", &self.head)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

impl PendingReply {
    pub(crate) fn kept(&self) -> KeptRefusal {
        KeptRefusal {
            status: self.status,
            head: self.head.clone(),
            body: self.held.first().cloned().unwrap_or_default(),
        }
    }
}

/// Inspects an upstream reply and returns its domain [`Head`] classification
/// alongside a [`PendingReply`] ready for relay (or `None` if peeking failed
/// before any bytes could be relayed).
pub(crate) async fn read(
    flight: &Flight,
    streams: bool,
    to: ReplyTo,
    policy: WirePolicy,
    incoming: Incoming,
) -> (Head, Option<PendingReply>) {
    let Incoming {
        status,
        headers,
        body,
    } = incoming;
    let prov = tug_providers::provider(flight.provider());
    let model = flight.model();
    let head = prov.reply_head(status, &headers, streams, policy);
    if prov.wants_body(status, &headers) {
        return error_body(prov, model, status, &headers, head, body, to).await;
    }
    if status.as_u16() < 400 && head.is_stream() && flight.has_detour() {
        return stream_head(prov, model, status, &headers, head, body, to).await;
    }
    let verdict = prov.classify_reply(status, &headers, None, model, to);
    (verdict, Some(pending(status, head, Vec::new(), body)))
}

fn pending(status: StatusCode, head: ReplyHead, held: Vec<Bytes>, body: Body) -> PendingReply {
    PendingReply {
        status,
        head,
        held,
        body,
        failed: None,
        scanner: None,
    }
}

/// Buffers an error body up to [`ERROR_BODY_LIMIT`] for classification, falling
/// back to header-only classification if the body exceeds the limit.
async fn error_body(
    prov: &'static dyn WireProvider,
    model: Option<&Model>,
    status: StatusCode,
    headers: &HeaderMap,
    head: ReplyHead,
    mut body: Body,
    to: ReplyTo,
) -> (Head, Option<PendingReply>) {
    let mut held = Vec::new();
    let mut length = 0;
    loop {
        match body.chunk().await {
            Ok(Some(chunk)) => {
                length += chunk.len();
                held.push(chunk);
                if length > ERROR_BODY_LIMIT {
                    let verdict = prov.classify_reply(status, headers, None, model, to);
                    return (verdict, Some(pending(status, head, held, body)));
                }
            }
            Ok(None) => {
                let whole = join_chunks(held, length);
                let verdict = prov.classify_reply(status, headers, Some(&whole), model, to);
                return (verdict, Some(pending(status, head, vec![whole], body)));
            }
            Err(cause) => {
                let verdict = prov.classify_failed_body(status, headers, cause, model, to);
                let mut pending = pending(status, head, held, body);
                pending.failed = Some(cause);
                return (verdict, Some(pending));
            }
        }
    }
}

fn join_chunks(mut held: Vec<Bytes>, length: usize) -> Bytes {
    if held.len() < 2 {
        return held.pop().unwrap_or_default();
    }
    let mut whole = BytesMut::with_capacity(length);
    held.iter().for_each(|chunk| whole.extend_from_slice(chunk));
    whole.freeze()
}

/// Peeks at a retryable stream until the first deciding event, 256 KiB without
/// an event, [`HEAD_WAIT`], or stream end.
///
/// Timing out is not treated as an error so a slow first token still relays to
/// the client. Dropping the pending chunk future on timeout leaves unread data
/// in hyper's body for the relay to poll intact.
async fn stream_head(
    prov: &'static dyn WireProvider,
    model: Option<&Model>,
    status: StatusCode,
    headers: &HeaderMap,
    head: ReplyHead,
    mut body: Body,
    to: ReplyTo,
) -> (Head, Option<PendingReply>) {
    let deadline = Instant::now() + HEAD_WAIT;
    let mut scanner = prov.scanner(true);
    let mut held = Vec::new();
    let failed = loop {
        let chunk = tokio::select! {
            chunk = body.chunk() => chunk,
            () = tokio::time::sleep_until(deadline) => break false,
        };
        match chunk {
            Ok(Some(chunk)) => {
                let verdict = scanner.feed(&chunk);
                held.push(chunk);
                match verdict {
                    Some(tug_providers::Head::Relay) => break false,
                    Some(tug_providers::Head::Failed(_)) => break true,
                    None => {}
                }
            }
            Ok(None) => break false,
            Err(cause) => return (cause.head(), None),
        }
    };
    let verdict = if failed {
        Head::StreamFailed {
            readings: prov.read_quota(headers),
        }
    } else {
        prov.classify_reply(status, headers, None, model, to)
    };
    let mut pending = pending(status, head, held, body);
    pending.scanner = Some(scanner);
    (verdict, Some(pending))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_body_is_joined_once_and_one_chunk_is_kept_as_it_came() {
        let one = Bytes::from_static(b"{\"type\":\"error\"}");
        let kept = join_chunks(vec![one.clone()], one.len());
        assert_eq!(kept.as_ptr(), one.as_ptr());
        let two = join_chunks(
            vec![Bytes::from_static(b"{\"a\":"), Bytes::from_static(b"1}")],
            7,
        );
        assert_eq!(&two[..], b"{\"a\":1}");
        assert!(join_chunks(Vec::new(), 0).is_empty());
    }
}
