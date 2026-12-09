//! Sanitized `debug`-level summary log line emitted once per classified request.
//!
//! Written when response headers arrive (or when dropped unanswered) with only
//! structural metadata:
//!
//! - `method`: HTTP request method.
//! - `path_shape`: normalized path from [`path_shape`] with query stripped and
//!   dynamic segments replaced by `*`.
//! - `class`: `completion`, `pooled`, `telemetry`, `client_credential`, or
//!   `client_token_refresh`.
//! - `role`: `main` or `subagent`.
//! - `request_headers`: deduplicated, sorted comma-separated request header names.
//! - `request_length`: buffered or stated request body length, or `none`.
//! - `reply_status`: HTTP response status code, or `none` if unanswered.
//! - `reply_headers`: deduplicated, sorted comma-separated reply header names.
//! - `reply_length`: known reply byte count from headers/buffer, or `none` for
//!   unbounded streams or unanswered requests.
//!
//! Never logs header values, query parameters, tokens, session IDs, or payload
//! bytes. When `debug` logging is disabled, [`Capture::of`] performs a single
//! level check and allocates nothing.

use std::fmt;

use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Request, Response};
use tracing::Level;
use tug_providers::{PathClass, Role, path_shape, read_role};

use crate::reply::Body;

/// Guard holding sanitized request metadata until a response arrives or drops.
pub(crate) struct Capture(Option<Box<CapturedRequest>>);

struct CapturedRequest {
    method: Method,
    target: PathAndQuery,
    class: PathClass,
    role: Role,
    headers: String,
    length: Option<u64>,
}

impl Capture {
    pub(crate) fn none() -> Capture {
        Capture(None)
    }

    pub(crate) fn of<B: hyper::body::Body>(request: &Request<B>, class: PathClass) -> Capture {
        if !tracing::enabled!(Level::DEBUG) {
            return Capture(None);
        }
        Capture(Some(Box::new(CapturedRequest {
            method: request.method().clone(),
            target: request
                .uri()
                .path_and_query()
                .cloned()
                .unwrap_or_else(|| PathAndQuery::from_static("/")),
            class,
            role: read_role(request.headers()),
            headers: sorted_header_names(request.headers()),
            length: request.body().size_hint().exact(),
        })))
    }

    pub(crate) fn read(&mut self, length: usize) {
        if let Some(seen) = &mut self.0 {
            seen.length = u64::try_from(length).ok();
        }
    }

    pub(crate) fn answered(mut self, reply: &Response<Body>) {
        if let Some(seen) = self.0.take() {
            emit_debug_line(&seen, Some(reply));
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(seen) = self.0.take() {
            emit_debug_line(&seen, None);
        }
    }
}

fn emit_debug_line(seen: &CapturedRequest, reply: Option<&Response<Body>>) {
    tracing::debug!(
        method = %seen.method,
        path_shape = %path_shape(seen.target.as_str()),
        class = %path_class_name(seen.class),
        role = %role_name(seen.role),
        request_headers = %seen.headers,
        request_length = %DisplayOpt(seen.length),
        reply_status = %DisplayOpt(reply.map(|reply| reply.status().as_u16())),
        reply_headers = %reply.map(|reply| sorted_header_names(reply.headers())).unwrap_or_default(),
        reply_length = %DisplayOpt(reply.and_then(|reply| reply.body().length())),
        "a request on the request path"
    );
}

fn sorted_header_names(headers: &HeaderMap) -> String {
    let mut names: Vec<&str> = headers.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    names.join(",")
}

fn path_class_name(class: PathClass) -> &'static str {
    match class {
        PathClass::Completion => "completion",
        PathClass::Pooled => "pooled",
        PathClass::Telemetry => "telemetry",
        PathClass::ClientCredential => "client_credential",
        PathClass::ClientTokenRefresh => "client_token_refresh",
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Main => "main",
        Role::Subagent => "subagent",
    }
}

struct DisplayOpt<T>(Option<T>);

impl<T: fmt::Display> fmt::Display for DisplayOpt<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("none"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex, PoisonError};

    use bytes::Bytes;
    use http::HeaderValue;
    use http_body_util::Full;
    use tracing_subscriber::filter::LevelFilter;
    use tug_testkit::LogCapture;

    use super::*;

    /// Every line logged on this thread while it is held, at `level`, as
    /// `tug serve` writes them. The test kit's capture keeps every line on
    /// for this thread, whichever thread reached it first.
    struct Log {
        text: Arc<Mutex<Vec<u8>>>,
        _capture: LogCapture,
    }

    impl Log {
        fn at(level: LevelFilter) -> Log {
            let text = Arc::new(Mutex::new(Vec::new()));
            let writer = Writer(Arc::clone(&text));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(level)
                .with_writer(move || writer.clone())
                .finish();
            Log {
                text,
                _capture: LogCapture::of(subscriber),
            }
        }

        fn lines(&self) -> Vec<String> {
            let bytes = self.text.lock().unwrap_or_else(PoisonError::into_inner);
            let text = String::from_utf8(bytes.clone()).unwrap();
            text.lines().map(str::to_owned).collect()
        }
    }

    #[derive(Clone)]
    struct Writer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            text.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A request whose values, query and body are marked.
    fn request() -> Request<Full<Bytes>> {
        Request::post("/v1/messages?beta=SECRET-QUERY")
            .header("x-api-key", "SECRET-KEY")
            .header("authorization", "Bearer SECRET-BEARER")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from_static(b"{\"text\":\"SECRET\"}")))
            .unwrap()
    }

    fn reply() -> Response<Body> {
        let mut reply = Response::new(Body::full(Some(Bytes::from_static(b"{\"ok\":1}"))));
        let headers = reply.headers_mut();
        headers.insert("x-b", HeaderValue::from_static("SECRET-B"));
        headers.insert("content-type", HeaderValue::from_static("SECRET-TYPE"));
        headers.append("x-b", HeaderValue::from_static("SECRET-B2"));
        reply
    }

    #[test]
    fn the_capture_line_builds_nothing_at_the_default_level() {
        // `info` is `tug serve`'s level when `TUG_LOG` is unset: nothing of
        // the request is collected, and no line is written, whether the
        // request is answered or ends with no reply.
        let info = Log::at(LevelFilter::INFO);
        let answered = Capture::of(&request(), PathClass::Completion);
        assert!(answered.0.is_none(), "the request was collected at info");
        answered.answered(&reply());
        let unanswered = Capture::of(&request(), PathClass::Pooled);
        assert!(unanswered.0.is_none(), "the request was collected at info");
        drop(unanswered);
        // A line at `info` reaches the capture, so the capture line's
        // absence is the capture line's own doing.
        tracing::info!("the log is captured");
        let lines = info.lines();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].ends_with(" INFO tug_proxy::path::capture::tests: the log is captured"),
            "{lines:#?}"
        );
    }

    #[test]
    fn at_debug_the_capture_line_holds_names_and_lengths_and_no_value() {
        // At `debug` the requests of the test above write one line each,
        // with the reply's head or with `none` in its place, and no value,
        // query or body.
        let debug = Log::at(LevelFilter::DEBUG);
        Capture::of(&request(), PathClass::Completion).answered(&reply());
        let mut read = Capture::of(&request(), PathClass::Pooled);
        read.read(7);
        drop(read);
        let lines = debug.lines();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        let fields = |line: &str| {
            line.split_once(" a request on the request path ")
                .map(|(_, f)| f.to_owned())
        };
        assert_eq!(
            fields(&lines[0]).as_deref(),
            Some(
                "method=POST path_shape=/v1/messages class=completion role=main \
                 request_headers=authorization,content-type,x-api-key request_length=17 \
                 reply_status=200 reply_headers=content-type,x-b reply_length=8"
            ),
            "{lines:#?}"
        );
        assert_eq!(
            fields(&lines[1]).as_deref(),
            Some(
                "method=POST path_shape=/v1/messages class=pooled role=main \
                 request_headers=authorization,content-type,x-api-key request_length=7 \
                 reply_status=none reply_headers= reply_length=none"
            ),
            "{lines:#?}"
        );
        for line in &lines {
            assert!(line.contains(" DEBUG tug_proxy::path::capture: "), "{line}");
            assert!(!line.contains("SECRET"), "{line}");
        }
    }
}
