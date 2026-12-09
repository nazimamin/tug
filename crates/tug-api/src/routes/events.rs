//! `/v1/events`: the stream of what changed, with 4,096-event replay.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Uri};
use axum::response::{IntoResponse, Response};
use tug_core::EventId;
use tug_protocol::ErrorCode;

use crate::reply::Refused;
use crate::routes::{Api, Routes, Verb};
use crate::stream::Stream;

const LAST_EVENT_ID: &str = "last-event-id";

pub(super) fn routes(routes: Routes) -> Routes {
    routes.add(Verb::Get, "/v1/events", Some("events"), follow)
}

/// Streams pool and server events as Server-Sent Events (`text/event-stream`).
///
/// Honors `Last-Event-ID` or `?after=` against the 4,096-event replay ring.
/// Opens with `reset` when the cursor is malformed, from a previous server
/// run, or older than the buffered window, followed by `hello`, any replayed
/// frames strictly after the cursor, and live events.
#[utoipa::path(
    get,
    path = "/v1/events",
    operation_id = "follow_events",
    tag = "events",
    params(
        ("Last-Event-ID" = Option<String>, Header,
            description = "The ID of the last event the reader saw (`<run>:<seq>`). Missed events \
                within the 4,096-event buffer are replayed after `hello`; an older cursor or one \
                from an earlier run opens with `reset`."),
        ("after" = Option<String>, Query,
            description = "Query-parameter equivalent of `Last-Event-ID` (`<run>:<seq>`), used \
                when `Last-Event-ID` is absent."),
    ),
    responses(
        (status = 200,
            description = "The stream, as server-sent events. The first frames are `reset`, \
                whose data is `{}` and which has no ID, when the cursor could not be replayed, \
                then `hello`, whose data is a `Hello`, followed by any replayed frames strictly \
                after the cursor and then live events. Each event frame carries its `id`, its \
                `type` as `event`, and the `Event` as `data`. The server ends the stream when the \
                reader falls 256 events behind and when it stops.",
            body = tug_protocol::Event, content_type = "text/event-stream"),
        (status = 503,
            description = "`too_many_streams` on the TCP control listener when its concurrent \
                SSE stream cap is reached.",
            body = tug_protocol::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn follow(State(api): State<Api>, headers: HeaderMap, uri: Uri) -> Response {
    let permit = match &api.sse_limit {
        Some(limit) => match Arc::clone(limit).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => return Refused::new(ErrorCode::TooManyStreams, None).into_response(),
        },
        None => None,
    };
    let raw_cursor = header_cursor(&headers).or_else(|| after_query(uri.query()));
    let (parsed, malformed) = match raw_cursor.as_deref() {
        None => (None, false),
        Some(raw) => match EventId::parse(raw) {
            Some(id) => (Some(id), false),
            None => (None, true),
        },
    };
    // The replay slice, live receiver, and last ID come from one hold of the
    // core's lock, so nothing falls between replay and the first live event.
    let sub = api.core.subscribe_after(parsed);
    let body = Stream::new(sub, malformed, api.stop.clone(), permit);
    let mut response = Response::new(Body::new(body));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn header_cursor(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(LAST_EVENT_ID)?;
    // Non-UTF-8 header bytes count as malformed rather than absent so the
    // caller gets `reset`.
    Some(raw.to_str().map_or_else(|_| String::new(), str::to_owned))
}

fn after_query(query: Option<&str>) -> Option<String> {
    let query = query?;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("after=") {
            return Some(decode_cursor(value));
        }
    }
    None
}

/// Decodes `%3A` / `%3a` (colon) in a `?after=` query value while leaving
/// everything else verbatim so malformed cursors trigger `reset`.
fn decode_cursor(raw: &str) -> String {
    raw.replace("%3A", ":").replace("%3a", ":")
}
