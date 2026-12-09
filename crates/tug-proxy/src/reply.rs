//! Response body wrappers, synthetic proxy responses, and request correlation IDs.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, PROXY_AUTHENTICATE};
use http::{HeaderMap, HeaderValue, Response, StatusCode};
use hyper::body::{Frame, SizeHint};
use tug_core::{DrainGuard, net};
use tug_providers::{CORRELATION_HEADER, OwnReply, read_caller};

use crate::error::Cut;
use crate::path::relay::RelayBody;

/// The body of a reply: one the proxy wrote, held whole, a pooled reply
/// relayed as it comes, or a reply that no account took part in, piped as it
/// comes. Carries an optional [`DrainGuard`] so `DrainState::in_flight` stays
/// held until the last frame finishes or the client disconnects.
pub(crate) struct Body {
    kind: BodyKind,
    drain: Option<DrainGuard>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "a reply is built once and moved a few times; a box would add an allocation to every pooled request"
)]
enum BodyKind {
    /// A reply the proxy writes itself, sent as one frame.
    Full(Option<Bytes>),
    /// A pooled reply, relayed chunk by chunk.
    Relay(RelayBody),
    /// A reply on the client's own credential, or from a forwarded
    /// request's destination, passed on frame by frame. One that breaks off
    /// is cut, so that the client sees no clean end.
    Pipe(net::Body),
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            BodyKind::Full(bytes) => f
                .debug_struct("Full")
                .field("bytes", &bytes.as_ref().map_or(0, Bytes::len))
                .finish(),
            BodyKind::Relay(relay) => f.debug_tuple("Relay").field(relay).finish(),
            BodyKind::Pipe(body) => f.debug_tuple("Pipe").field(body).finish(),
        }
    }
}

impl Body {
    pub(crate) fn full(bytes: Option<Bytes>) -> Body {
        Body {
            kind: BodyKind::Full(bytes),
            drain: None,
        }
    }

    pub(crate) fn relay(relay: RelayBody) -> Body {
        Body {
            kind: BodyKind::Relay(relay),
            drain: None,
        }
    }

    pub(crate) fn pipe(body: net::Body) -> Body {
        Body {
            kind: BodyKind::Pipe(body),
            drain: None,
        }
    }

    pub(crate) fn attach_drain(&mut self, guard: DrainGuard) {
        self.drain = Some(guard);
    }

    pub(crate) fn full_bytes(&self) -> Option<&Bytes> {
        match &self.kind {
            BodyKind::Full(bytes) => bytes.as_ref(),
            BodyKind::Relay(_) | BodyKind::Pipe(_) => None,
        }
    }

    pub(crate) fn length(&self) -> Option<u64> {
        match &self.kind {
            BodyKind::Full(bytes) => u64::try_from(bytes.as_ref().map_or(0, Bytes::len)).ok(),
            BodyKind::Relay(relay) => relay.length(),
            BodyKind::Pipe(body) => remaining_bytes(body),
        }
    }
}

/// Returns the known remaining byte count of an upstream body, if bounded.
pub(crate) fn remaining_bytes(body: &net::Body) -> Option<u64> {
    use hyper::body::Body as _;
    if body.is_end_stream() {
        return Some(0);
    }
    body.size_hint().exact()
}

/// Wrapper that formats only the header names of a [`HeaderMap`] for `Debug`.
pub(crate) struct HeaderNames<'h>(pub(crate) &'h HeaderMap);

impl fmt::Debug for HeaderNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Cut;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Cut>>> {
        let body = self.get_mut();
        match &mut body.kind {
            BodyKind::Full(bytes) => {
                let frame = bytes
                    .take()
                    .filter(|b| !b.is_empty())
                    .map(|b| Ok(Frame::data(b)));
                if frame.is_none() {
                    body.drain = None;
                }
                Poll::Ready(frame)
            }
            BodyKind::Relay(relay) => {
                let polled = Pin::new(relay).poll_frame(cx);
                if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
                    body.drain = None;
                }
                polled
            }
            BodyKind::Pipe(pipe) => {
                let polled = Pin::new(pipe)
                    .poll_frame(cx)
                    .map(|frame| frame.map(|frame| frame.map_err(Cut::UpstreamDropped)));
                if matches!(polled, Poll::Ready(None | Some(Err(_)))) {
                    body.drain = None;
                }
                polled
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.kind {
            BodyKind::Full(bytes) => bytes.as_ref().is_none_or(Bytes::is_empty),
            BodyKind::Relay(relay) => relay.is_end_stream(),
            BodyKind::Pipe(body) => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.kind {
            BodyKind::Full(bytes) => {
                let length = bytes.as_ref().map_or(0, Bytes::len);
                SizeHint::with_exact(u64::try_from(length).unwrap_or(u64::MAX))
            }
            BodyKind::Relay(relay) => relay.size_hint(),
            BodyKind::Pipe(body) => body.size_hint(),
        }
    }
}

/// Builds a response written locally by the proxy (refusals and pool answers).
pub(crate) fn own(reply: OwnReply) -> Response<Body> {
    let (status, headers, body) = reply.into_parts();
    build_response(status, headers, body)
}

/// Returns `200 OK` with `{}` when telemetry blocking (`event_logging = "block"`) is active.
pub(crate) fn telemetry_blocked() -> Response<Body> {
    let mut headers = HeaderMap::with_capacity(1);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    build_response(StatusCode::OK, headers, Bytes::from_static(b"{}"))
}

/// Returns `200 OK` with an empty body to establish a `CONNECT` tunnel.
pub(crate) fn established() -> Response<Body> {
    build_response(StatusCode::OK, HeaderMap::new(), Bytes::new())
}

/// Returns `407 Proxy Authentication Required` with `Basic realm="tug"` and `Connection: close`.
pub(crate) fn proxy_auth_required() -> Response<Body> {
    let mut headers = HeaderMap::with_capacity(2);
    headers.insert(
        PROXY_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"tug\""),
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    build_response(
        StatusCode::PROXY_AUTHENTICATION_REQUIRED,
        headers,
        Bytes::new(),
    )
}

/// Returns an empty `status` response with `Connection: close`.
pub(crate) fn closed(status: StatusCode) -> Response<Body> {
    let mut headers = HeaderMap::with_capacity(1);
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    build_response(status, headers, Bytes::new())
}

fn build_response(status: StatusCode, headers: HeaderMap, body: Bytes) -> Response<Body> {
    let mut response = Response::new(Body::full(Some(body)));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Request correlation ID stamped onto every response in [`CORRELATION_HEADER`].
///
/// Reuses a valid caller-supplied `x-request-id` when present, or generates a
/// fresh version 4 UUID. Generated IDs are stamped only on the response and
/// never sent upstream.
#[derive(Debug)]
pub(crate) struct Correlation(HeaderValue);

impl Correlation {
    pub(crate) fn of(headers: &HeaderMap) -> Correlation {
        let caller = read_caller(headers).and_then(|id| HeaderValue::from_str(id.as_str()).ok());
        Correlation(caller.unwrap_or_else(generate_uuid_v4))
    }

    pub(crate) fn as_text(&self) -> Option<tug_core::Text> {
        self.0.to_str().ok().and_then(tug_core::Text::new)
    }

    pub(crate) fn stamp(self, headers: &mut HeaderMap) {
        headers.insert(CORRELATION_HEADER, self.0);
    }
}

/// Generates a lowercase hyphenated UUIDv4 header value (RFC 9562 section 5.4).
fn generate_uuid_v4() -> HeaderValue {
    let mut bytes = [0_u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        bytes = fallback_uuid_bytes();
    }
    // Version 4 and RFC 9562 variant bits (section 5.4).
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = [0_u8; 36];
    let mut at = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text[at] = b'-';
            at += 1;
        }
        text[at] = HEX[usize::from(byte >> 4)];
        text[at + 1] = HEX[usize::from(byte & 0x0f)];
        at += 2;
    }
    HeaderValue::from_bytes(&text).unwrap_or_else(|_| HeaderValue::from_static(NIL_V4))
}

const HEX: &[u8; 16] = b"0123456789abcdef";

const NIL_V4: &str = "00000000-0000-4000-8000-000000000000";

/// Fallback unique bytes combining a monotonic counter and wall-clock time if
/// OS randomness fails. Correlation IDs are not secrets.
fn fallback_uuid_bytes() -> [u8; 16] {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&count.to_be_bytes());
    bytes[8..].copy_from_slice(&nanos.to_be_bytes()[8..]);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_v4(text: &str) -> bool {
        let bytes = text.as_bytes();
        bytes.len() == 36
            && bytes.iter().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => *byte == b'-',
                14 => *byte == b'4',
                19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
                _ => byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(),
            })
    }

    #[test]
    fn a_made_up_id_is_a_version_4_uuid_and_each_is_new() {
        let first = generate_uuid_v4();
        let second = generate_uuid_v4();
        assert!(is_v4(first.to_str().unwrap()), "{first:?}");
        assert_ne!(first, second);
        assert_ne!(fallback_uuid_bytes(), fallback_uuid_bytes());
        assert!(is_v4(NIL_V4));
    }

    #[test]
    fn the_callers_id_is_kept_and_anything_else_is_replaced() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("req-1.a_b:c"));
        let mut reply = HeaderMap::new();
        reply.insert(
            CORRELATION_HEADER,
            HeaderValue::from_static("upstream-copy"),
        );
        Correlation::of(&headers).stamp(&mut reply);
        assert_eq!(reply[CORRELATION_HEADER], "req-1.a_b:c");
        assert_eq!(reply.get_all(CORRELATION_HEADER).iter().count(), 1);

        headers.insert("x-request-id", HeaderValue::from_static("has space"));
        let mut reply = HeaderMap::new();
        Correlation::of(&headers).stamp(&mut reply);
        assert!(is_v4(reply[CORRELATION_HEADER].to_str().unwrap()));
    }
}
