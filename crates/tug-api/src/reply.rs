//! Request body extraction, JSON responses, and RFC 9457 problem replies.
//!
//! Request bodies are capped at 64 KiB and read with a 10-second timeout.
//! External text never enters a problem detail or log line directly. Because
//! `serde_json` error messages can quote raw input bytes, JSON parse rejections
//! report only the error category plus line and column numbers.

use std::fmt;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{FromRequest, Request};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::error::Category;
use tug_protocol::{ErrorCode, Problem, Text};

/// The largest request body read.
const BODY_MAX: usize = 64 * 1024;
/// How long a request's body may take to arrive once its head has. A body
/// of 64 KiB on a local socket takes far less.
const BODY_WAIT: Duration = Duration::from_secs(10);
const JSON: &str = "application/json";

/// Reason [`read_limited_body`] rejected an incoming request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyReadError {
    TooLarge,
    Interrupted,
    TimedOut,
}

/// Reads an HTTP request body up to [`BODY_MAX`] bytes within [`BODY_WAIT`],
/// rejecting oversized `Content-Length` headers before reading any bytes.
pub(crate) async fn read_limited_body(
    request: Request,
) -> Result<axum::body::Bytes, BodyReadError> {
    let declared = request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.parse::<u64>().ok());
    if declared.is_some_and(|length| length > BODY_MAX as u64) {
        return Err(BodyReadError::TooLarge);
    }
    match tokio::time::timeout(
        BODY_WAIT,
        Limited::new(request.into_body(), BODY_MAX).collect(),
    )
    .await
    {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) if error.is::<LengthLimitError>() => Err(BodyReadError::TooLarge),
        Ok(Err(_)) => Err(BodyReadError::Interrupted),
        Err(_) => Err(BodyReadError::TimedOut),
    }
}

/// A request's body, read whole and parsed as the JSON `T`. A body over
/// 64 KiB, or one that is not that JSON, is refused with `bad_request`.
/// `Content-Type` is not checked: no browser can reach the socket, and
/// `curl --unix-socket` sends a body without one unless told.
#[derive(Debug)]
pub(crate) struct JsonBody<T>(pub(crate) T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = Refused;

    async fn from_request(request: Request, _: &S) -> Result<JsonBody<T>, Refused> {
        let bytes = read_limited_body(request).await.map_err(|error| {
            let detail = match error {
                BodyReadError::TooLarge => "the body is over 64 KiB",
                // The client broke off its body: it is gone, and the reply is
                // for the record.
                BodyReadError::Interrupted => "the body broke off",
                BodyReadError::TimedOut => "the body did not arrive within 10 seconds",
            };
            Refused::new(ErrorCode::BadRequest, Some(Text::new(detail)))
        })?;
        serde_json::from_slice(&bytes)
            .map(JsonBody)
            .map_err(|error| not_json(&error, bytes.is_empty()))
    }
}

/// The refusal of a body the parser refused: what kind of fault, and where.
fn not_json(error: &serde_json::Error, empty: bool) -> Refused {
    let what = match error.classify() {
        Category::Eof if empty => {
            return Refused::new(
                ErrorCode::BadRequest,
                Some(Text::new(
                    "the route takes a JSON body, and the body is empty",
                )),
            );
        }
        Category::Eof => "the body's JSON ends too soon",
        Category::Syntax | Category::Io => "the body is not JSON",
        Category::Data => "the body's JSON is not what the route takes",
    };
    let detail = format!("{what} (line {}, column {})", error.line(), error.column());
    Refused::new(ErrorCode::BadRequest, Some(Text::new(&detail)))
}

/// A success: its status and the JSON of its body.
#[derive(Debug)]
pub(crate) struct Reply<T> {
    status: StatusCode,
    body: T,
}

impl<T> Reply<T> {
    /// 200 with `body`.
    pub(crate) fn ok(body: T) -> Reply<T> {
        Reply {
            status: StatusCode::OK,
            body,
        }
    }

    /// 201 with `body`.
    pub(crate) fn created(body: T) -> Reply<T> {
        Reply {
            status: StatusCode::CREATED,
            body,
        }
    }
}

impl<T: Serialize> IntoResponse for Reply<T> {
    fn into_response(self) -> Response {
        match serde_json::to_vec(&self.body) {
            Ok(json) => respond(self.status, JSON, json),
            Err(error) => Refused::internal("a reply", &error).into_response(),
        }
    }
}

/// A refusal: the problem document the reply carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused(Problem);

impl Refused {
    /// The problem `code`, with `detail`, which holds nothing from outside
    /// that [`Text`] has not made safe.
    pub(crate) fn new(code: ErrorCode, detail: Option<Text>) -> Refused {
        Refused(Problem::new(code, detail))
    }

    /// A failure inside the server while serving `what`. Its cause is logged,
    /// and the reply says nothing of it beyond its code. A cause never holds a
    /// token, a key, an email address or message text: each is the core's error
    /// or one of this crate's.
    pub(crate) fn internal(what: &str, cause: &dyn fmt::Display) -> Refused {
        tracing::error!(what, %cause, "the API failed");
        Refused::new(ErrorCode::Internal, None)
    }

    /// The problem's code.
    pub(crate) fn code(&self) -> ErrorCode {
        self.0.code
    }

    /// The same refusal, with `detail` as its detail.
    pub(crate) fn with_detail(self, detail: Option<Text>) -> Refused {
        Refused::new(self.0.code, detail)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        // `Problem` contains only plain data and always serializes. If
        // serialization ever failed, fall back to a static 500 JSON payload.
        let json = serde_json::to_vec(&self.0).unwrap_or_else(|_| {
            br#"{"status":500,"code":"internal","title":"the server failed; its log says why"}"#
                .to_vec()
        });
        respond(status, Problem::CONTENT_TYPE, json)
    }
}

fn respond(status: StatusCode, content_type: &'static str, json: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(json));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Taken {
        pid: u32,
    }

    fn refusal_of(body: &str) -> Problem {
        let error = serde_json::from_str::<Taken>(body).unwrap_err();
        not_json(&error, body.is_empty()).0
    }

    #[test]
    fn a_failure_inside_the_server_says_nothing_of_its_cause() {
        let refused = Refused::internal("a test", &"the store at /state refused MARKED-TOKEN");
        assert_eq!(refused.0, Problem::new(ErrorCode::Internal, None));
        let response = refused.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            Problem::CONTENT_TYPE
        );
    }

    #[test]
    fn a_body_the_parser_refuses_is_described_without_its_text() {
        let cases = [
            ("", "the route takes a JSON body, and the body is empty"),
            (
                "{\"pid\":",
                "the body's JSON ends too soon (line 1, column 7)",
            ),
            ("secret-token", "the body is not JSON (line 1, column 1)"),
            (
                r#"{"pid":"secret-token"}"#,
                "the body's JSON is not what the route takes (line 1, column 21)",
            ),
            (
                r#"{"pid":1} secret"#,
                "the body is not JSON (line 1, column 11)",
            ),
        ];
        for (body, detail) in cases {
            let problem = refusal_of(body);
            assert_eq!(problem.code, ErrorCode::BadRequest, "{body}");
            assert_eq!(problem.status, 400);
            assert_eq!(problem.detail.unwrap().as_str(), detail, "{body}");
        }
        // serde's own message would have quoted the value.
        let error = serde_json::from_str::<Taken>(r#"{"pid":"secret-token"}"#).unwrap_err();
        assert!(error.to_string().contains("secret-token"));
    }
}
