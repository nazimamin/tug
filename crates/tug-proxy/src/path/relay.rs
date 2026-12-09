//! Pull-driven streaming relay for pooled responses.
//!
//! [`RelayBody`] implements hyper's body polling directly on top of the
//! upstream body with no intermediate task or channel. Backpressure propagates
//! naturally through TCP when a client reads slowly, while incremental
//! scanning extracts token usage, stream failures, and message IDs as chunks
//! pass through. Dropping `RelayBody` early reports a client disconnect to the
//! flight.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use http::{Method, Response, StatusCode};
use hyper::body::{Body as _, Frame, SizeHint};
use tug_core::net::Body;
use tug_core::{End, Flight, Text};
use tug_providers::{Cause, StreamScanner};

use super::head::PendingReply;
use crate::error::Cut;
use crate::reply;
use crate::request_log::RequestLogFile;

/// Streaming response body that relays chunks to the client, scans usage and
/// thread metadata incrementally, and reports final request completion.
pub(crate) struct RelayBody {
    held: std::vec::IntoIter<Bytes>,
    held_already_scanned: bool,
    body: Body,
    failed: Option<Cause>,
    scanner: StreamScanner,
    flight: Flight,
    status: StatusCode,
    error_type: Option<Text>,
    tracks_thread: bool,
    ended: bool,
    log: Option<RequestLogFile>,
}

impl std::fmt::Debug for RelayBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayBody")
            .field("status", &self.status)
            .field("held", &self.held.len())
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// Wraps `pending` into a streaming HTTP response bound to `flight`.
///
/// Responses that cannot carry a body (`HEAD`, `204`, `304`) finalize the
/// flight immediately because hyper never polls their body.
pub(crate) fn start(
    flight: Flight,
    pending: PendingReply,
    method: &Method,
    log: Option<RequestLogFile>,
) -> Response<reply::Body> {
    let PendingReply {
        status,
        head,
        held,
        body,
        failed,
        scanner,
    } = pending;
    let held_already_scanned = scanner.is_some();
    let prov = tug_providers::provider(flight.provider());
    let scanner = scanner.unwrap_or_else(|| prov.scanner(head.is_stream()));
    let error_type = if status.as_u16() >= 400 {
        held.first()
            .and_then(|bytes| tug_providers::error_type(bytes))
    } else {
        None
    };
    let bodiless = *method == Method::HEAD
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    let mut relay = RelayBody {
        held: held.into_iter(),
        held_already_scanned,
        body,
        failed,
        scanner,
        tracks_thread: flight.traces_thread(),
        flight,
        status,
        error_type,
        ended: false,
        log,
    };
    if bodiless {
        relay.finish();
    }
    let mut response = Response::new(reply::Body::relay(relay));
    *response.status_mut() = status;
    *response.headers_mut() = head.into_headers();
    response
}

impl RelayBody {
    fn record_thread_message(&mut self) {
        if !self.tracks_thread {
            return;
        }
        if let Some(message) = self.scanner.message() {
            self.tracks_thread = false;
            self.flight.note_message(message);
        }
    }

    fn finish(&mut self) {
        self.scanner.finish();
        self.record_thread_message();
        self.ended = true;
        if let Some(log) = self.log.as_mut() {
            log.finish();
        }
        let end = classify_completion(self.status, &self.scanner, self.error_type.take());
        self.flight.end(end);
    }

    /// Cuts the response after headers were sent so the client retries, while
    /// still crediting any usage parsed before the upstream failed.
    fn fail_upstream(&mut self, cause: Cause) -> Cut {
        self.scanner.finish();
        self.ended = true;
        if let Some(log) = self.log.as_mut() {
            log.write_error(&cause.to_string());
        }
        tracing::warn!(%cause, status = self.status.as_u16(), "the upstream dropped a reply after its head; the client's reply is cut");
        let usage = self.scanner.usage();
        self.flight.end(End::UpstreamDropped { usage });
        Cut::UpstreamDropped(cause)
    }

    pub(crate) fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Cut>>> {
        let relay = self.get_mut();
        if relay.ended {
            return Poll::Ready(None);
        }
        if let Some(chunk) = relay.held.next() {
            if !relay.held_already_scanned {
                relay.scanner.feed(&chunk);
            }
            if let Some(log) = relay.log.as_mut() {
                log.push_response_chunk(&chunk);
            }
            relay.record_thread_message();
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if let Some(cause) = relay.failed.take() {
            return Poll::Ready(Some(Err(relay.fail_upstream(cause))));
        }
        loop {
            match ready!(Pin::new(&mut relay.body).poll_frame(cx)) {
                Some(Ok(frame)) => {
                    // Drop trailers: providers send none and HTTP/1.1 clients only accept them when negotiated.
                    let Ok(chunk) = frame.into_data() else {
                        continue;
                    };
                    relay.scanner.feed(&chunk);
                    if let Some(log) = relay.log.as_mut() {
                        log.push_response_chunk(&chunk);
                    }
                    relay.record_thread_message();
                    return Poll::Ready(Some(Ok(Frame::data(chunk))));
                }
                Some(Err(cause)) => return Poll::Ready(Some(Err(relay.fail_upstream(cause)))),
                None => {
                    relay.finish();
                    return Poll::Ready(None);
                }
            }
        }
    }

    pub(crate) fn is_end_stream(&self) -> bool {
        self.ended
    }

    pub(crate) fn length(&self) -> Option<u64> {
        if self.ended {
            return Some(0);
        }
        if self.failed.is_some() {
            return None;
        }
        let held: usize = self.held.as_slice().iter().map(Bytes::len).sum();
        u64::try_from(held)
            .ok()?
            .checked_add(reply::remaining_bytes(&self.body)?)
    }

    pub(crate) fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

/// Reports a client disconnect (or completion if the scanner already saw the
/// terminal event) when the body is dropped before EOF.
impl Drop for RelayBody {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.scanner.finish();
        if self.scanner.is_complete() && self.status.as_u16() < 400 {
            self.record_thread_message();
            let end = classify_completion(self.status, &self.scanner, self.error_type.take());
            self.flight.end(end);
            return;
        }
        let usage = self.scanner.usage();
        self.flight.end(End::ClientLeft { usage });
    }
}

/// Maps the final status and scanned stream state into the domain [`End`] outcome.
fn classify_completion(
    status: StatusCode,
    scanner: &StreamScanner,
    error_type: Option<Text>,
) -> End {
    if status.as_u16() >= 400 {
        return End::Refused { status, error_type };
    }
    let usage = scanner.usage();
    match scanner.failure() {
        Some(failure) => End::FailedInStream { failure, usage },
        None => End::Completed { status, usage },
    }
}

#[cfg(test)]
mod tests {
    use tug_providers::StreamFailure;

    use super::*;

    const START: &[u8] = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";
    const DELTA: &[u8] = b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\n";

    fn events(chunks: &[&[u8]]) -> StreamScanner {
        let mut scanner = StreamScanner::events();
        chunks.iter().for_each(|chunk| {
            scanner.feed(chunk);
        });
        scanner.finish();
        scanner
    }

    fn error(kind: &str) -> Vec<u8> {
        format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\"}}}}\n\n")
            .into_bytes()
    }

    #[test]
    fn a_reply_ends_as_its_status_and_its_stream_say() {
        let whole = events(&[START, DELTA]);
        let usage = whole.usage();
        assert_eq!(usage.map(|u| (u.input(), u.output())), Some((5, 9)));
        assert_eq!(
            classify_completion(StatusCode::OK, &whole, None),
            End::Completed {
                status: StatusCode::OK,
                usage
            }
        );
        // Provider errors in-stream and client request faults both relay whole.
        for (kind, failure) in [
            ("overloaded_error", StreamFailure::Overloaded),
            ("api_error", StreamFailure::ApiError),
            ("rate_limit_error", StreamFailure::RateLimit),
            ("invalid_request_error", StreamFailure::Other),
        ] {
            let failed = events(&[START, &error(kind)]);
            assert_eq!(
                classify_completion(StatusCode::OK, &failed, None),
                End::FailedInStream {
                    failure,
                    usage: failed.usage()
                },
                "{kind}"
            );
        }
        let refused = events(&[br#"{"type":"error","error":{"type":"invalid_request_error"}}"#]);
        assert_eq!(
            classify_completion(StatusCode::BAD_REQUEST, &refused, None),
            End::Refused {
                status: StatusCode::BAD_REQUEST,
                error_type: None,
            }
        );
    }

    #[test]
    fn a_stream_cut_after_message_start_keeps_the_input_it_spent() {
        // Aborted streams still record any input tokens reported before cut.
        let cut = events(&[&START[..START.len() / 2], &START[START.len() / 2..]]);
        assert_eq!(cut.usage().map(|u| u.input()), Some(5));
        let none = events(&[b"event: ping\ndata: {\"type\":\"ping\"}\n\n"]);
        assert_eq!(
            none.usage(),
            None,
            "a stream that reports no usage records none"
        );
    }
}
