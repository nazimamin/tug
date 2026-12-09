//! Request body buffering and draining under the configured size and time limits.
//!
//! Pooled requests buffer their full body so the request can be retried on
//! another account if the first attempt fails. Single-frame bodies are kept
//! zero-copy, and multi-frame bodies append once into a pre-sized buffer.

use std::future::poll_fn;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::header::CONTENT_LENGTH;
use http::{HeaderMap, Request, Response};
use hyper::body::Incoming;

use crate::error::Cut;

/// Maximum time allowed for a request body to finish arriving.
const BODY_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum buffer capacity preallocated from an untrusted `content-length` header.
const MAX_PREALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// Reason a client request body could not be buffered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyError {
    /// Body exceeded the configured size cap (maps to HTTP 413).
    TooLarge,
    /// Body timed out or failed mid-stream (cuts the client connection/stream).
    Cut(Cut),
}

/// Buffers `body` up to `limit` bytes within [`BODY_TIMEOUT`].
///
/// Rejects requests whose stated `content-length` exceeds `limit` immediately
/// without reading a byte, and aborts streaming reads as soon as the running
/// total exceeds `limit`.
pub(crate) async fn read<B>(
    body: B,
    headers: &HeaderMap,
    limit: Option<NonZeroU64>,
) -> Result<Bytes, BodyError>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let limit = limit.map_or(u64::MAX, NonZeroU64::get);
    let stated = parse_content_length(headers);
    if stated.is_some_and(|stated| stated > limit) {
        return Err(BodyError::TooLarge);
    }
    match tokio::time::timeout(BODY_TIMEOUT, collect(body, stated.unwrap_or(0), limit)).await {
        Ok(read) => read,
        Err(_) => Err(BodyError::Cut(Cut::BodySlow)),
    }
}

/// Reads and discards `body` up to `limit` bytes within [`BODY_TIMEOUT`].
///
/// Draining unread request bodies before returning early responses allows
/// hyper to keep HTTP/1.1 connections alive instead of closing them with a
/// reset while the client is still writing. Returns `false` if the body
/// exceeds `limit`, times out, or errors.
pub(crate) async fn drain<B>(body: B, headers: &HeaderMap, limit: Option<NonZeroU64>) -> bool
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let limit = limit.map_or(u64::MAX, NonZeroU64::get);
    if parse_content_length(headers).is_some_and(|stated| stated > limit) {
        return false;
    }
    let dropped = async move {
        let mut body = body;
        let mut total: u64 = 0;
        while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            let Ok(frame) = frame else {
                return false;
            };
            let length = frame.data_ref().map_or(0, Bytes::len);
            total = total.saturating_add(u64::try_from(length).unwrap_or(u64::MAX));
            if total > limit {
                return false;
            }
        }
        true
    };
    tokio::time::timeout(BODY_TIMEOUT, dropped)
        .await
        .unwrap_or(false)
}

/// Drains `request`'s body under `limit` (see [`drain`]) and returns `reply`.
pub(crate) async fn drain_and_reply(
    request: Request<Incoming>,
    limit: Option<NonZeroU64>,
    reply: Response<crate::reply::Body>,
) -> Response<crate::reply::Body> {
    let (parts, body) = request.into_parts();
    if !drain(body, &parts.headers, limit).await {
        tracing::debug!("a body was left unread; the connection closes after its reply");
    }
    reply
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

async fn collect<B>(mut body: B, stated: u64, limit: u64) -> Result<Bytes, BodyError>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let mut first: Option<Bytes> = None;
    let mut joined: Option<BytesMut> = None;
    let mut total: u64 = 0;
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.map_err(|_| BodyError::Cut(Cut::BodyFailed))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        total = total.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        if total > limit {
            return Err(BodyError::TooLarge);
        }
        if let Some(buffer) = &mut joined {
            buffer.extend_from_slice(&data);
        } else if let Some(head) = first.take() {
            let size = stated.min(MAX_PREALLOC_BYTES).max(total);
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            let mut buffer = BytesMut::with_capacity(size);
            buffer.extend_from_slice(&head);
            buffer.extend_from_slice(&data);
            joined = Some(buffer);
        } else {
            first = Some(data);
        }
    }
    Ok(joined.map(BytesMut::freeze).or(first).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::task::{Context, Poll};

    use http::HeaderValue;
    use hyper::body::Frame;

    use super::*;

    /// A body of these frames, as a client would send them.
    struct Frames(VecDeque<Bytes>);

    impl hyper::body::Body for Frames {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Ready(self.get_mut().0.pop_front().map(|b| Ok(Frame::data(b))))
        }
    }

    fn frames(parts: &[&'static [u8]]) -> Frames {
        Frames(parts.iter().map(|part| Bytes::from_static(part)).collect())
    }

    fn limit(bytes: u64) -> Option<NonZeroU64> {
        NonZeroU64::new(bytes)
    }

    fn stated(length: usize) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
        headers
    }

    #[tokio::test]
    async fn one_frame_is_kept_as_it_came_and_several_are_joined_once() {
        let frame = Bytes::from_static(b"{\"model\":\"m\"}");
        let one = Frames(VecDeque::from([frame.clone()]));
        let kept = read(one, &HeaderMap::new(), limit(64)).await.unwrap();
        assert_eq!(kept.as_ptr(), frame.as_ptr(), "no copy of a one-frame body");

        let several = frames(&[b"ab", b"cd", b"ef"]);
        let joined = read(several, &stated(6), limit(64)).await.unwrap();
        assert_eq!(&joined[..], b"abcdef");
        let empty = read(frames(&[]), &HeaderMap::new(), limit(64))
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn the_limit_rejects_bytes_over_the_cap() {
        let at = read(frames(&[b"abcd", b"ef"]), &HeaderMap::new(), limit(6)).await;
        assert_eq!(at.as_deref(), Ok(&b"abcdef"[..]));
        let over = read(frames(&[b"abcd", b"efg"]), &HeaderMap::new(), limit(6)).await;
        assert_eq!(over, Err(BodyError::TooLarge));
        let stated_over = read(frames(&[b"a"]), &stated(7), limit(6)).await;
        assert_eq!(stated_over, Err(BodyError::TooLarge));
        let none = read(frames(&[b"abcdefgh"]), &stated(8), None).await;
        assert_eq!(none.as_deref(), Ok(&b"abcdefgh"[..]));
    }

    #[tokio::test]
    async fn a_body_is_drained_to_its_end_under_the_limit_and_left_past_it() {
        assert!(drain(frames(&[b"abcd", b"ef"]), &HeaderMap::new(), limit(6)).await);
        assert!(!drain(frames(&[b"abcd", b"efg"]), &HeaderMap::new(), limit(6)).await);
        assert!(!drain(frames(&[b"a"]), &stated(7), limit(6)).await);
        assert!(drain(frames(&[]), &HeaderMap::new(), limit(6)).await);
        assert!(drain(frames(&[b"abcdefgh"]), &stated(8), None).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_does_not_arrive_in_300_seconds_is_left() {
        let started = tokio::time::Instant::now();
        assert!(!drain(Silent, &stated(10), limit(64)).await);
        assert_eq!(started.elapsed(), Duration::from_secs(300));
    }

    /// A body that never ends.
    struct Silent;

    impl hyper::body::Body for Silent {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Poll::Pending
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_has_not_arrived_in_300_seconds_is_cut() {
        let started = tokio::time::Instant::now();
        let read = read(Silent, &stated(10), limit(64)).await;
        assert_eq!(read, Err(BodyError::Cut(Cut::BodySlow)));
        assert_eq!(started.elapsed(), Duration::from_secs(300));
    }
}
