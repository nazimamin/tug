//! Server-Sent Events (`text/event-stream`) body for `GET /v1/events`.
//!
//! Formats each event into a single buffer on demand and yields it before
//! reading the next event. A stalled client only consumes its socket buffer,
//! hyper's small frame buffer (roughly 10 KiB), and a slot in the broadcast
//! channel. The stream closes cleanly without further frames when the client
//! lags past the broadcast buffer (`Lagged`) or when the control API stops.
//! Reconnecting with `Last-Event-ID` or `?after=` replays buffered events or
//! opens with a `reset` frame if the cursor is outside the buffer window.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Bytes, HttpBody};
use hyper::body::Frame;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::{CancellationToken, ReusableBoxFuture, WaitForCancellationFutureOwned};
use tug_core::{EventId, Replay, Stamped, Subscription};
use tug_protocol::{API_REVISION, Hello, Text};

use crate::map;

/// What the receiver gave, with the receiver, for the next wait.
type Taken = (Result<Arc<Stamped>, RecvError>, Receiver<Arc<Stamped>>);

/// An event stream's body.
pub(crate) struct Stream {
    /// The frames queued before live events: optional `reset`, `hello`, and
    /// any replayed events, sent front to back.
    opening: VecDeque<Bytes>,
    /// The wait for the next event. It owns the receiver, and hands it back
    /// with the event.
    next: ReusableBoxFuture<'static, Taken>,
    stop: Pin<Box<WaitForCancellationFutureOwned>>,
    ended: bool,
    /// Optional TCP SSE stream concurrency permit released on drop.
    _permit: Option<OwnedSemaphorePermit>,
}

impl Stream {
    /// A stream from `sub`: opens with `reset` when `malformed` is true or
    /// `sub.replay` is [`Replay::Reset`], then `hello`, then any replayed
    /// frames, then live events until `stop` fires or the reader lags.
    pub(crate) fn new(
        sub: Subscription,
        malformed: bool,
        stop: CancellationToken,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Stream {
        let mut opening = VecDeque::new();
        let replayed = match sub.replay {
            Replay::Reset => {
                opening.push_back(Bytes::from_static(b"event: reset\ndata: {}\n\n"));
                Vec::new()
            }
            Replay::Events(events) => {
                if malformed {
                    opening.push_back(Bytes::from_static(b"event: reset\ndata: {}\n\n"));
                    Vec::new()
                } else {
                    events
                }
            }
        };
        opening.push_back(hello(sub.last));
        for stamped in replayed {
            if let Some(frame) = frame(&stamped) {
                opening.push_back(frame);
            }
        }
        Stream {
            opening,
            next: ReusableBoxFuture::new(take(sub.live)),
            stop: Box::pin(stop.cancelled_owned()),
            ended: false,
            _permit: permit,
        }
    }

    /// The end of the stream: no frame after it.
    fn end(&mut self) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.ended = true;
        Poll::Ready(None)
    }
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("opening", &self.opening.len())
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// Waits for the next event of `events`.
async fn take(mut events: Receiver<Arc<Stamped>>) -> Taken {
    let taken = events.recv().await;
    (taken, events)
}

impl HttpBody for Stream {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.ended || self.stop.as_mut().poll(cx).is_ready() {
            return self.end();
        }
        if let Some(frame) = self.opening.pop_front() {
            return Poll::Ready(Some(Ok(Frame::data(frame))));
        }
        loop {
            let (taken, events) = match self.next.poll(cx) {
                Poll::Ready(taken) => taken,
                Poll::Pending => return Poll::Pending,
            };
            match taken {
                Ok(stamped) => {
                    self.next.set(take(events));
                    // A frame that cannot be written is left out, and the
                    // stream goes on with the next.
                    if let Some(frame) = frame(&stamped) {
                        return Poll::Ready(Some(Ok(Frame::data(frame))));
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::debug!(missed, "an event stream fell behind and was ended");
                    return self.end();
                }
                Err(RecvError::Closed) => return self.end(),
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }
}

/// The `hello` frame of a stream that starts after `last`.
fn hello(last: EventId) -> Bytes {
    let hello = Hello {
        run: Text::new(&last.run.to_string()),
        last_event: Text::new(&last.to_string()),
        api_revision: API_REVISION,
    };
    // A hello is plain data and always serializes.
    let data = serde_json::to_string(&hello).unwrap_or_default();
    Bytes::from(format!("id: {last}\nevent: hello\ndata: {data}\n\n"))
}

/// The frame of one event: its ID, its type and its JSON, each on a line
/// of its own, and a blank line. `None` when the event cannot be written.
fn frame(stamped: &Stamped) -> Option<Bytes> {
    let event = map::event::map_event(stamped);
    let data = match serde_json::to_string(&event) {
        Ok(data) => data,
        Err(error) => {
            tracing::error!(id = %stamped.id, %error, "an event was left out of the stream");
            return None;
        }
    };
    let kind = event_type(&data)?;
    let mut text = String::with_capacity(data.len() + kind.len() + 48);
    // Writing to a `String` does not fail.
    let _ = write!(text, "id: {}\nevent: {kind}\ndata: {data}\n\n", stamped.id);
    Some(Bytes::from(text))
}

/// The `type` of an event's JSON, which the protocol writes as one of its
/// fixed words, such as `account.resting`.
fn event_type(data: &str) -> Option<&str> {
    let start = data.find(r#""type":""#)? + r#""type":""#.len();
    let length = data[start..].find('"')?;
    Some(&data[start..start + length])
}
