//! The two bodies of an upstream call: [`Chunks`], the request's, which
//! shares the client's buffer, and [`Body`], the reply's, which watches for
//! silence and gives its connection back when it ends.

use std::convert::Infallible;
use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Frame, SizeHint};
use hyper::client::conn::http1::SendRequest;
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio::time::{Instant, Sleep};
use tug_providers::{Cause, UpstreamBody};

use super::cause;
use super::dial::Stop;
use super::{Conn, LanePool};

/// A request's body: at most three parts, each a slice of a buffer that is
/// shared and never copied. A prepared body has one part, or three with an
/// account's UUID spliced in. Its `Debug` shows the parts' lengths.
#[derive(Clone, Default)]
pub struct Chunks {
    parts: [Bytes; 3],
    next: usize,
}

impl Chunks {
    /// The bytes not yet sent.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rest().iter().map(Bytes::len).sum()
    }

    /// Whether no byte is left to send.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rest().iter().all(Bytes::is_empty)
    }

    fn rest(&self) -> &[Bytes] {
        self.parts.get(self.next..).unwrap_or_default()
    }
}

impl From<UpstreamBody> for Chunks {
    fn from(body: UpstreamBody) -> Chunks {
        let mut chunks = Chunks::default();
        for (slot, part) in chunks.parts.iter_mut().zip(body.into_chunks()) {
            *slot = part;
        }
        chunks
    }
}

impl From<Bytes> for Chunks {
    fn from(bytes: Bytes) -> Chunks {
        let mut chunks = Chunks::default();
        if let Some(first) = chunks.parts.first_mut() {
            *first = bytes;
        }
        chunks
    }
}

impl fmt::Debug for Chunks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lengths: Vec<usize> = self.rest().iter().map(Bytes::len).collect();
        f.debug_tuple("Chunks").field(&lengths).finish()
    }
}

/// Each part is one data frame, handed to hyper as it is. hyper queues it
/// for a vectored write with the request's head.
impl hyper::body::Body for Chunks {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let chunks = self.get_mut();
        while let Some(part) = chunks.parts.get_mut(chunks.next) {
            chunks.next += 1;
            if !part.is_empty() {
                return Poll::Ready(Some(Ok(Frame::data(std::mem::take(part)))));
            }
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(u64::try_from(self.len()).unwrap_or(u64::MAX))
    }
}

/// A reply's body, frame by frame as hyper reads them, with nothing held
/// back: hyper reads more from the socket only when this body is polled
/// again, so a reader that stops slows the upstream through TCP.
///
/// It fails with `BodyTimeout` when a wait for the next frame lasts the body's
/// silence limit. Only time spent waiting on the upstream counts: time a reader
/// spends between two polls does not. The timer is created once and reset only
/// when it fires, so each frame costs one clock read.
///
/// At a clean end its connection goes back among the idle ones, if hyper
/// still has it open, and then its permit goes back. Dropped before the end,
/// or failed, it stops the connection's driver, which closes the socket,
/// and gives the permit back. A body that is dropped once hyper knows it is
/// whole, such as an empty one, ends cleanly.
pub struct Body {
    inner: hyper::body::Incoming,
    stop: Option<Stop>,
    back: Option<(SendRequest<Chunks>, Arc<LanePool>, Arc<Notify>)>,
    permit: Option<OwnedSemaphorePermit>,
    silence: Option<Duration>,
    timer: Option<Pin<Box<Sleep>>>,
    since: Instant,
    waiting: bool,
}

impl Body {
    /// Creates a reply body for a request admitted through the gate.
    ///
    /// When `back` is `Some`, the connection returns to that lane's idle pool
    /// on a clean end. When `back` is `None` (an ephemeral lane), the
    /// connection closes at the end while the permit stays held until then.
    pub(crate) fn pooled(
        inner: hyper::body::Incoming,
        conn: Conn,
        back: Option<(Arc<LanePool>, Arc<Notify>)>,
        permit: OwnedSemaphorePermit,
        silence: Duration,
    ) -> Body {
        let Conn { sender, stop } = conn;
        Body {
            inner,
            stop: Some(stop),
            back: back.map(|(pool, wake)| (sender, pool, wake)),
            permit: Some(permit),
            silence: Some(silence),
            timer: None,
            since: Instant::now(),
            waiting: false,
        }
    }

    /// The body of a reply on a connection of its own, which closes when the
    /// body ends or is dropped and goes back to no pool. It holds no permit.
    /// `silence = None` disables the inter-frame silence deadline (for untimed
    /// long-poll streams).
    pub(crate) fn own(inner: hyper::body::Incoming, stop: Stop, silence: Option<Duration>) -> Body {
        Body {
            inner,
            stop: Some(stop),
            back: None,
            permit: None,
            silence,
            timer: None,
            since: Instant::now(),
            waiting: false,
        }
    }

    /// The next data frame, or `None` at the end. A trailer is skipped.
    ///
    /// # Errors
    ///
    /// The [`Cause`] the reply failed with: a reset when the connection
    /// closed inside the body, the connector's shutdown included, and
    /// `BodyTimeout` after the silence limit. hyper reports a connection
    /// whose driver was stopped as a message cut short, never as an end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Cause> {
        loop {
            let frame = poll_fn(|cx| hyper::body::Body::poll_frame(Pin::new(&mut *self), cx)).await;
            match frame {
                None => return Ok(None),
                Some(Err(cause)) => return Err(cause),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }

    /// Ends the body once. A clean end puts the connection back, and any
    /// other end drops its [`Stop`], which closes it. The permit goes back
    /// last, so the waiter it wakes finds the connection idle.
    fn end(&mut self, clean: bool) {
        let stop = self.stop.take();
        if let (true, Some(stop), Some((sender, pool, wake))) = (clean, stop, self.back.take()) {
            pool.put(Conn { sender, stop }, &wake);
        }
        self.back = None;
        self.permit = None;
        self.timer = None;
    }

    /// Called when hyper has no frame ready: starts the wait if this is its
    /// first poll, and fails the body when the wait has lasted `silence`.
    /// When `silence` is `None`, returns `Poll::Pending` directly without
    /// allocating a timer.
    fn poll_silence(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Cause>>> {
        let Some(silence) = self.silence else {
            return Poll::Pending;
        };
        if !self.waiting {
            self.waiting = true;
            self.since = Instant::now();
        }
        let deadline = self.since + silence;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
        loop {
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            if timer.deadline() >= deadline {
                self.end(false);
                return Poll::Ready(Some(Err(Cause::BodyTimeout)));
            }
            timer.as_mut().reset(deadline);
        }
    }
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = Cause;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Cause>>> {
        let body = self.get_mut();
        if body.stop.is_none() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut body.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                body.waiting = false;
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => {
                body.end(false);
                Poll::Ready(Some(Err(cause::of_hyper(&error))))
            }
            Poll::Ready(None) => {
                body.end(true);
                Poll::Ready(None)
            }
            Poll::Pending => body.poll_silence(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.stop.is_none() || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        if self.stop.is_some() {
            let whole = hyper::body::Body::is_end_stream(&self.inner);
            self.end(whole);
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("ended", &self.stop.is_none())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use hyper::body::Body as _;
    use tug_providers::{AccessToken, AccountUuid, OutgoingBody, prepare};

    use super::*;

    fn frames(mut chunks: Chunks) -> Vec<Bytes> {
        let mut seen = Vec::new();
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        while let Poll::Ready(Some(frame)) = Pin::new(&mut chunks).poll_frame(&mut cx) {
            seen.push(frame.unwrap().into_data().unwrap());
        }
        assert!(chunks.is_end_stream());
        seen
    }

    #[test]
    fn a_spliced_body_goes_as_its_three_parts_and_none_is_copied() {
        let uuid = "11111111-2222-3333-4444-555555555555";
        let raw = format!(
            r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{}\"}}"}},"model":"m"}}"#,
            "4c39e915-eb47-450d-9bf4-4cbbcd049a08"
        );
        let client = Bytes::from(raw);
        let outgoing = OutgoingBody::new("/v1/messages", &http::HeaderMap::new(), client.clone());
        let token = AccessToken::new("token").unwrap();
        let account = AccountUuid::try_from(uuid).unwrap();
        let (_, body) = prepare(
            &http::Method::POST,
            &http::HeaderMap::new(),
            &outgoing,
            &token,
            Some(&account),
            tug_providers::WirePolicy::default(),
        )
        .into_parts();
        let length = body.len();
        let chunks = Chunks::from(body);
        assert_eq!(chunks.len(), length);
        assert_eq!(chunks.size_hint().exact(), Some(length as u64));
        let sent = frames(chunks);
        assert_eq!(sent.len(), 3);
        // The first part starts at the client's own buffer.
        assert_eq!(sent[0].as_ptr(), client.as_ptr());
        assert_eq!(&sent[1][..], uuid.as_bytes());
    }

    #[test]
    fn one_buffer_is_one_frame_of_the_same_bytes_and_no_body_is_none() {
        let megabyte = Bytes::from(vec![b'a'; 1024 * 1024]);
        let sent = frames(Chunks::from(megabyte.clone()));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].as_ptr(), megabyte.as_ptr());
        assert_eq!(sent[0].len(), megabyte.len());
        let none = Chunks::default();
        assert!(none.is_end_stream());
        assert_eq!(none.size_hint().exact(), Some(0));
        assert!(frames(none).is_empty());
        assert!(Chunks::from(Bytes::new()).is_empty());
    }

    #[test]
    fn debug_shows_lengths_alone() {
        let chunks = Chunks::from(Bytes::from_static(b"secret text"));
        assert_eq!(format!("{chunks:?}"), "Chunks([11, 0, 0])");
    }
}
