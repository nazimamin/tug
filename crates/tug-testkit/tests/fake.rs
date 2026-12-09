//! Integration tests for [`FakeAnthropic`](tug_testkit::FakeAnthropic).
//!
//! Sends requests through a real HTTP/1.1 client and verifies the wire bytes
//! against the sanitized fixtures under `fixtures/anthropic/`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::future::poll_fn;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyper::Request;
use hyper::body::{Body, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tug_testkit::{
    Account, AccountId, Clock, Connections, Error, ErrorType, FakeAnthropic, Gate, Plan, Profile,
    ProfileReply, Quota, Refusal, Reply, Rule, TestClock, TokenReply, Usage, Window,
};

const QUOTA_HEADERS: &str = include_str!("../../../fixtures/anthropic/quota-headers.json");
const REFUSALS: &str = include_str!("../../../fixtures/anthropic/refusals.json");
const STREAM_EVENTS: &str = include_str!("../../../fixtures/anthropic/stream-events.json");
const TOKEN_REFRESH: &str = include_str!("../../../fixtures/anthropic/token-refresh.json");
const SIGN_IN: &str = include_str!("../../../fixtures/anthropic/sign-in.json");
const LIVE_TURN: &str = include_str!("../../../fixtures/anthropic/live-subscription-turn.json");

/// The content type of a streamed reply, as the live API sent it.
const EVENT_STREAM: &str = "text/event-stream; charset=utf-8";

const RESET: u64 = 1_800_000_000;

/// A reply as the client read it.
#[derive(Debug)]
struct Received {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(have, _)| have == name)
            .map(|(_, value)| value.as_str())
    }

    /// The `anthropic-ratelimit-*` headers, in the order received.
    fn rate_limit_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .filter(|(name, _)| name.starts_with("anthropic-ratelimit-"))
            .cloned()
            .collect()
    }
}

/// A request to send: method, path, headers and body.
struct Send<'a> {
    method: &'a str,
    path: &'a str,
    headers: Vec<(String, String)>,
    body: String,
}

impl<'a> Send<'a> {
    fn post(path: &'a str, token: &str, body: Value) -> Send<'a> {
        Send {
            method: "POST",
            path,
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {token}")),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            body: body.to_string(),
        }
    }

    fn messages(token: &str, body: Value) -> Send<'a> {
        Send::post("/v1/messages?beta=true", token, body)
    }

    fn get(path: &'a str, token: &str) -> Send<'a> {
        Send {
            method: "GET",
            path,
            headers: vec![("authorization".to_owned(), format!("Bearer {token}"))],
            body: String::new(),
        }
    }

    /// A request to the token endpoint, which carries no token in a header.
    fn token(body: Value) -> Send<'a> {
        Send {
            method: "POST",
            path: "/v1/oauth/token",
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: body.to_string(),
        }
    }
}

/// Opens a connection to the fake and sends the request, returning the
/// response with its body not yet read.
async fn open(
    fake: &FakeAnthropic,
    send: Send<'_>,
) -> Result<hyper::Response<Incoming>, hyper::Error> {
    open_at(&fake.base_url(), send).await
}

async fn open_at(
    base_url: &str,
    send: Send<'_>,
) -> Result<hyper::Response<Incoming>, hyper::Error> {
    let address = base_url.trim_start_matches("http://").to_owned();
    let stream = TcpStream::connect(&address).await.unwrap();
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(connection);
    let mut request = Request::builder()
        .method(send.method)
        .uri(send.path)
        .header("host", &address);
    for (name, value) in &send.headers {
        request = request.header(name, value);
    }
    sender.send_request(request.body(send.body).unwrap()).await
}

async fn next_chunk(body: &mut Incoming) -> Option<Vec<u8>> {
    loop {
        let frame = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await?;
        if let Ok(data) = frame.unwrap().into_data() {
            return Some(data.to_vec());
        }
    }
}

async fn send(fake: &FakeAnthropic, request: Send<'_>) -> Received {
    send_at(fake.base_url(), request).await
}

/// [`send`] by address, for a request sent from a task of its own.
async fn send_at(base_url: String, send: Send<'_>) -> Received {
    let response = open_at(&base_url, send).await.unwrap();
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = next_chunk(&mut body).await {
        bytes.extend_from_slice(&chunk);
    }
    Received {
        status,
        headers,
        body: String::from_utf8(bytes).unwrap(),
    }
}

fn usage(utilization: f64) -> Option<Usage> {
    Some(Usage {
        utilization,
        resets_at: RESET,
    })
}

fn quota(five_hour: f64, weekly: f64, fable: f64) -> Quota {
    Quota {
        five_hour: usage(five_hour),
        weekly: usage(weekly),
        fable_weekly: usage(fable),
    }
}

fn pairs(value: &Value) -> Vec<(String, String)> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let pair = pair.as_array().unwrap();
            (
                pair[0].as_str().unwrap().to_owned(),
                pair[1].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn frame(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// The data of each event in an event stream, in order.
fn event_data(stream: &str) -> Vec<String> {
    stream
        .split("\n\n")
        .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
        .map(str::to_owned)
        .collect()
}

async fn start_one() -> (FakeAnthropic, Account) {
    let a = Account::new("a");
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    (fake, a)
}

#[tokio::test]
async fn a_text_reply_is_a_stream_when_asked_and_json_otherwise() {
    let (fake, a) = start_one().await;
    fake.set_quota(&a.id, quota(0.2, 0.4, 0.5)).unwrap();
    fake.script(Rule::next(Reply::Text("hello".to_owned())));
    fake.script(Rule::next(Reply::Text("hello".to_owned())));

    let request = json!({"model": "claude-opus-5-5", "stream": true, "messages": []});
    let streamed = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(streamed.status, 200);
    assert_eq!(streamed.header("content-type"), Some(EVENT_STREAM));
    assert_eq!(streamed.header("cache-control"), Some("no-cache"));
    assert_eq!(streamed.header("transfer-encoding"), Some("chunked"));
    let expected = [
        frame("message_start", r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5-5","usage":{"input_tokens":5,"output_tokens":1}}}"#),
        frame("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
        frame("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#),
        frame("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
        frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#),
        frame("message_stop", r#"{"type":"message_stop"}"#),
    ]
    .concat();
    assert_eq!(streamed.body, expected);

    let request = json!({"model": "claude-opus-5-5", "messages": []});
    let plain = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(plain.status, 200);
    assert_eq!(plain.header("content-type"), Some("application/json"));
    assert_eq!(
        plain.header("content-length"),
        Some(plain.body.len().to_string().as_str())
    );
    assert_eq!(
        plain.body,
        r#"{"id":"msg_2","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}],"model":"claude-opus-5-5","stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":1}}"#
    );

    // Both carry the account's quota, without the Fable window, since the
    // model is not a Fable model.
    for reply in [&streamed, &plain] {
        assert_eq!(
            reply.rate_limit_headers(),
            pairs(&json!([
                ["anthropic-ratelimit-unified-5h-status", "allowed"],
                ["anthropic-ratelimit-unified-5h-utilization", "0.2"],
                ["anthropic-ratelimit-unified-5h-reset", "1800000000"],
                ["anthropic-ratelimit-unified-7d-status", "allowed"],
                ["anthropic-ratelimit-unified-7d-utilization", "0.4"],
                ["anthropic-ratelimit-unified-7d-reset", "1800000000"],
                ["anthropic-ratelimit-unified-status", "allowed"],
            ]))
        );
    }
}

#[tokio::test]
async fn a_tool_call_sends_its_input_as_one_json_delta() {
    let (fake, a) = start_one().await;
    let input = json!({"description": "look", "prompt": "say \"hi\""});
    let call = Reply::ToolCall {
        name: "Agent".to_owned(),
        input: input.clone(),
    };
    fake.script(Rule::next(call.clone()));
    fake.script(Rule::next(call));

    let request = json!({"model": "m", "stream": true, "messages": []});
    let streamed = send(&fake, Send::messages(&a.access_token, request)).await;
    let partial = Value::from(input.to_string()).to_string();
    let expected = [
        frame("message_start", r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"m","usage":{"input_tokens":5,"output_tokens":1}}}"#),
        frame("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"Agent","input":{}}}"#),
        frame("content_block_delta", &format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{partial}}}}}"#)),
        frame("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
        frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}"#),
        frame("message_stop", r#"{"type":"message_stop"}"#),
    ]
    .concat();
    assert_eq!(streamed.body, expected);

    let plain = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    let body: Value = serde_json::from_str(&plain.body).unwrap();
    assert_eq!(
        body["content"],
        json!([{"type": "tool_use", "id": "toolu_2", "name": "Agent", "input": input}])
    );
    assert_eq!(body["stop_reason"], "tool_use");
}

#[tokio::test]
async fn stream_events_match_the_fixtures() {
    let fixture: Value = serde_json::from_str(STREAM_EVENTS).unwrap();
    let data = |list: &Value, name: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|event| event["name"] == name)
            .map(|event| event["data"].as_str().unwrap().to_owned())
            .unwrap()
    };
    let standard = &fixture["standard"];
    let extra = &fixture["extra"]["events"];

    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::Text("hi".to_owned())));
    let tool = Reply::ToolCall {
        name: "Agent".to_owned(),
        input: json!({"prompt": "hi"}),
    };
    fake.script(Rule::next(tool));
    for error in [ErrorType::Overloaded, ErrorType::Api] {
        fake.script(Rule::next(Reply::StreamError {
            error,
            after_message_start: false,
        }));
    }
    let request = || json!({"model": "claude-x", "stream": true, "messages": []});

    let text = event_data(
        &send(&fake, Send::messages(&a.access_token, request()))
            .await
            .body,
    );
    assert_eq!(text[0], data(standard, "message_start"));
    assert_eq!(text[1], data(extra, "text block start"));
    assert_eq!(text[2], data(standard, "text delta"));
    assert_eq!(text[3], data(extra, "block stop"));
    assert_eq!(text[4], data(standard, "message_delta"));
    assert_eq!(text[5], data(standard, "message_stop"));

    let tool = event_data(
        &send(&fake, Send::messages(&a.access_token, request()))
            .await
            .body,
    );
    // The second reply of this fake: its IDs are numbered 2.
    let start = data(extra, "tool_use block start").replace("toolu_1", "toolu_2");
    assert_eq!(tool[1], start);
    assert_eq!(tool[2], data(extra, "tool input delta"));
    assert_eq!(tool[4], data(extra, "message_delta for a tool call"));

    let overloaded = event_data(
        &send(&fake, Send::messages(&a.access_token, request()))
            .await
            .body,
    );
    assert_eq!(overloaded, [data(standard, "overload inside a stream")]);
    let api = event_data(
        &send(&fake, Send::messages(&a.access_token, request()))
            .await
            .body,
    );
    assert_eq!(api, [data(standard, "other failure inside a stream")]);
}

/// The reply scripted for each refusal in `fixtures/anthropic/refusals.json`,
/// with the quota the account starts with.
fn refusal_script(name: &str) -> Option<(Reply, Quota)> {
    let reply = match name {
        "window spent" => Reply::WindowSpent {
            window: Window::FiveHour,
            retry_after: 3600,
            resets_at: RESET,
        },
        "per-minute limit" => Reply::RateLimited { retry_after: 1 },
        "not retryable" => Reply::NotRetryable,
        "headerless" => Reply::HeaderlessRateLimit,
        "overloaded" => Reply::ServerError { status: 529 },
        "server error" => Reply::ServerError { status: 500 },
        "revoked token" => Reply::Unauthorized,
        "not allowed" => Reply::Refused(Refusal::NotAllowed),
        "entitlement denied" => Reply::Refused(Refusal::EntitlementDenied),
        "scope insufficient" => Reply::Refused(Refusal::ScopeInsufficient),
        "verification hold" => Reply::Refused(Refusal::VerificationHold),
        "verification required" => Reply::Refused(Refusal::VerificationRequired),
        "account on hold" => Reply::Refused(Refusal::AccountOnHold),
        "organization on hold" => Reply::Refused(Refusal::OrganizationOnHold),
        "organization disabled" => Reply::Refused(Refusal::OrganizationDisabled),
        "restricted regime endpoint" => Reply::Refused(Refusal::RestrictedRegimeEndpoint),
        "ip not in allowed range" => Reply::Refused(Refusal::IpNotInAllowedRange),
        "organization disabled without a code" => {
            Reply::Refused(Refusal::OrganizationDisabledWithoutCode)
        }
        "verification required without a code" => {
            Reply::Refused(Refusal::VerificationRequiredWithoutCode)
        }
        _ => return None,
    };
    Some((reply, Quota::default()))
}

#[tokio::test]
async fn refusals_match_the_fixtures() {
    let fixture: Value = serde_json::from_str(REFUSALS).unwrap();
    for refusal in fixture["refusals"].as_array().unwrap() {
        let name = refusal["name"].as_str().unwrap();
        let (fake, a) = start_one().await;
        let request = json!({"model": "claude-opus-5-5", "stream": true, "messages": []});
        let send_it = match (name, refusal_script(name)) {
            (_, Some((reply, quota))) => {
                fake.set_quota(&a.id, quota).unwrap();
                fake.script(Rule::next(reply));
                Send::messages(&a.access_token, request)
            }
            ("unknown token", None) => Send::messages("not-a-known-token", request),
            ("unknown path", None) => Send::post("/v1/models", &a.access_token, json!({})),
            ("thread not found", None) => {
                Send::messages(&a.access_token, continue_thread("msg_0", true))
            }
            (other, None) => panic!("no script for the refusal {other:?}"),
        };
        let received = send(&fake, send_it).await;

        assert_eq!(
            u64::from(received.status),
            refusal["status"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(received.body, refusal["body"].as_str().unwrap(), "{name}");
        for (header, value) in pairs(&refusal["headers"]) {
            assert_eq!(
                received.header(&header),
                Some(value.as_str()),
                "{name}: {header}"
            );
        }
    }
}

#[tokio::test]
async fn a_spent_fable_window_reads_as_the_live_capture() {
    let fixture: Value = serde_json::from_str(QUOTA_HEADERS).unwrap();
    let (fake, a) = start_one().await;
    // The Fable window is short of spent until the refusal spends it.
    fake.set_quota(&a.id, quota(0.01, 0.52, 0.9)).unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::FableWeekly,
        retry_after: 60,
        resets_at: RESET,
    }));
    let request = json!({"model": "claude-fable-5-1", "stream": true, "messages": []});
    let received = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(
        u64::from(received.status),
        fixture["status"].as_u64().unwrap()
    );
    assert_eq!(received.rate_limit_headers(), pairs(&fixture["headers"]));
    assert_eq!(received.header("retry-after"), Some("60"));
}

#[tokio::test]
async fn quota_follows_the_test_and_the_fable_window_rides_on_fable_requests() {
    let (fake, a) = start_one().await;
    let request = |model: &str| json!({"model": model, "messages": []});
    let weekly = |received: &Received| {
        received
            .header("anthropic-ratelimit-unified-7d-utilization")
            .map(str::to_owned)
    };
    let fable = |received: &Received| {
        received
            .header("anthropic-ratelimit-unified-7d_oi-utilization")
            .map(str::to_owned)
    };

    // No window stated: no quota header at all.
    let first = send(
        &fake,
        Send::messages(&a.access_token, request("claude-opus-5-5")),
    )
    .await;
    assert_eq!(first.rate_limit_headers(), []);

    fake.set_quota(&a.id, quota(0.1, 0.3, 0.6)).unwrap();
    let opus = send(
        &fake,
        Send::messages(&a.access_token, request("claude-opus-5-5")),
    )
    .await;
    assert_eq!(weekly(&opus).as_deref(), Some("0.3"));
    assert_eq!(fable(&opus), None);
    let fable_reply = send(
        &fake,
        Send::messages(&a.access_token, request("claude-Fable-5")),
    )
    .await;
    assert_eq!(fable(&fable_reply).as_deref(), Some("0.6"));
    assert_eq!(
        fable_reply.header("anthropic-ratelimit-unified-7d_oi-reset"),
        Some("1800000000")
    );

    // A window that is not stated is left out, as for a plan without it.
    let weekly_only = Quota {
        weekly: Some(Usage {
            utilization: 0.97,
            resets_at: 1_900_000_000,
        }),
        ..Quota::default()
    };
    fake.set_quota(&a.id, weekly_only).unwrap();
    let later = send(
        &fake,
        Send::messages(&a.access_token, request("claude-opus-5-5")),
    )
    .await;
    assert_eq!(
        later.rate_limit_headers(),
        pairs(&json!([
            ["anthropic-ratelimit-unified-7d-status", "allowed"],
            ["anthropic-ratelimit-unified-7d-utilization", "0.97"],
            ["anthropic-ratelimit-unified-7d-reset", "1900000000"],
            ["anthropic-ratelimit-unified-status", "allowed"],
        ]))
    );
}

#[tokio::test]
async fn the_four_kinds_of_429_differ_in_their_headers() {
    let (fake, a) = start_one().await;
    fake.set_quota(&a.id, quota(0.5, 0.9, 0.0)).unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::Weekly,
        retry_after: 120,
        resets_at: RESET,
    }));
    fake.script(Rule::next(Reply::RateLimited { retry_after: 7 }));
    fake.script(Rule::next(Reply::NotRetryable));
    fake.script(Rule::next(Reply::HeaderlessRateLimit));
    let mut replies = Vec::new();
    for _ in 0..4 {
        let request = json!({"model": "claude-opus-5-5", "messages": []});
        replies.push(send(&fake, Send::messages(&a.access_token, request)).await);
        // The weekly window resets, so the next refusals are of other kinds.
        fake.set_quota(&a.id, quota(0.5, 0.9, 0.0)).unwrap();
    }
    let [spent, throttled, refused, headerless] = &replies[..] else {
        panic!("four replies")
    };
    for reply in &replies {
        assert_eq!(reply.status, 429);
    }

    assert_eq!(spent.header("retry-after"), Some("120"));
    assert_eq!(
        spent.header("anthropic-ratelimit-unified-7d-status"),
        Some("rejected")
    );
    assert_eq!(
        spent.header("anthropic-ratelimit-unified-5h-status"),
        Some("allowed")
    );
    assert_eq!(
        spent.header("anthropic-ratelimit-unified-status"),
        Some("rejected")
    );

    assert_eq!(throttled.header("retry-after"), Some("7"));
    assert_eq!(
        throttled.header("anthropic-ratelimit-unified-7d-status"),
        Some("allowed")
    );
    assert_eq!(
        throttled.header("anthropic-ratelimit-unified-status"),
        Some("allowed")
    );

    assert_eq!(refused.header("x-should-retry"), Some("false"));
    assert_eq!(refused.header("retry-after"), None);
    assert_eq!(
        refused.header("anthropic-ratelimit-unified-status"),
        Some("allowed")
    );

    assert_eq!(headerless.header("retry-after"), None);
    assert_eq!(headerless.rate_limit_headers(), []);
}

#[tokio::test]
async fn a_server_error_carries_no_quota_headers() {
    let (fake, a) = start_one().await;
    fake.set_quota(&a.id, quota(0.2, 0.4, 0.0)).unwrap();
    fake.script(Rule::next(Reply::ServerError { status: 503 }));
    fake.script(Rule::next(Reply::ServerError { status: 529 }));
    for status in [503, 529] {
        let request = Send::messages(&a.access_token, json!({"model": "m"}));
        let received = send(&fake, request).await;
        assert_eq!(received.status, status);
        assert_eq!(received.rate_limit_headers(), []);
    }
}

#[tokio::test]
async fn a_stream_error_comes_first_or_after_message_start_and_is_always_a_stream() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::StreamError {
        error: ErrorType::Overloaded,
        after_message_start: false,
    }));
    fake.script(Rule::next(Reply::StreamError {
        error: ErrorType::InvalidRequest,
        after_message_start: true,
    }));
    fake.script(Rule::next(Reply::StreamError {
        error: ErrorType::RateLimit,
        after_message_start: false,
    }));
    let streamed = json!({"model": "m", "stream": true, "messages": []});

    let first = send(&fake, Send::messages(&a.access_token, streamed.clone())).await;
    assert_eq!(first.status, 200);
    assert_eq!(
        first.body,
        frame(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
        )
    );

    let second = send(&fake, Send::messages(&a.access_token, streamed)).await;
    let expected = [
        frame("message_start", r#"{"type":"message_start","message":{"id":"msg_2","type":"message","role":"assistant","content":[],"model":"m","usage":{"input_tokens":5,"output_tokens":1}}}"#),
        frame("error", r#"{"type":"error","error":{"type":"invalid_request_error","message":"invalid_request_error"}}"#),
    ]
    .concat();
    assert_eq!(second.body, expected);

    let not_asked = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(not_asked.header("content-type"), Some(EVENT_STREAM));
    assert_eq!(
        not_asked.body,
        frame(
            "error",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"rate_limit_error"}}"#
        )
    );
}

#[tokio::test]
async fn a_stalled_stream_sends_message_start_and_then_nothing() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::StallStream));
    let request = json!({"model": "m", "stream": true, "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    let first = next_chunk(&mut body).await.unwrap();
    assert_eq!(
        String::from_utf8(first).unwrap(),
        frame(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"m","usage":{"input_tokens":5,"output_tokens":1}}}"#
        )
    );
    // Nothing more comes, and the stream does not end either.
    let more = tokio::time::timeout(Duration::from_millis(500), next_chunk(&mut body)).await;
    assert!(more.is_err(), "the stalled stream sent {more:?}");

    // Dropping the fake cuts the stalled connection in the middle of its
    // chunked body.
    drop(fake);
    let after = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
    let after = tokio::time::timeout(Duration::from_secs(5), after)
        .await
        .unwrap();
    let error = after.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("error reading a body"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_cut_stream_sends_message_start_and_then_closes_inside_its_body() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::CutStream));
    let request = json!({"model": "m", "stream": true, "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], EVENT_STREAM);
    let mut body = response.into_body();
    let first = String::from_utf8(next_chunk(&mut body).await.unwrap()).unwrap();
    assert!(first.starts_with("event: message_start\n"), "{first}");
    let after = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
    let after = tokio::time::timeout(Duration::from_secs(5), after)
        .await
        .unwrap();
    let error = after.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("error reading a body"),
        "{error:?}"
    );
    assert_eq!(fake.requests()[0].account, Some(a.id));
}

/// Waits up to five seconds for the fake's open connections to reach `open`.
async fn open_connections_reach(fake: &FakeAnthropic, open: usize) {
    for _ in 0..500 {
        if fake.connections().open == open {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{:?}, not {open} open", fake.connections());
}

#[tokio::test]
async fn connections_are_counted_as_accepted_and_while_open() {
    let (fake, a) = start_one().await;
    assert_eq!(fake.connections(), Connections::default());
    fake.script(Rule::next(Reply::StallStream));
    let request = json!({"model": "m", "stream": true, "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request.clone()))
        .await
        .unwrap();
    let mut body = response.into_body();
    next_chunk(&mut body).await.unwrap();
    assert_eq!(fake.connections(), Connections { opened: 1, open: 1 });
    // A second client on a connection of its own, answered whole.
    let answered = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(answered.status, 200);
    assert_eq!(fake.connections().opened, 2);
    open_connections_reach(&fake, 1).await;
    // The client drops the stalled body, which closes its connection.
    drop(body);
    open_connections_reach(&fake, 0).await;
    assert_eq!(fake.connections().opened, 2);
}

#[tokio::test]
async fn a_disconnect_closes_the_connection_without_a_reply() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::Disconnect));
    let request = json!({"model": "m", "stream": true, "messages": []});
    let error = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap_err();
    assert!(error.is_incomplete_message(), "{error:?}");
    // The request was recorded all the same, and no headers went out for it.
    assert_eq!(fake.requests().len(), 1);
    assert_eq!(fake.requests()[0].account, Some(a.id));
    assert_eq!(fake.requests()[0].headers_sent_at(), None);
}

#[tokio::test]
async fn a_refresh_rotates_both_tokens_and_forgets_the_old_ones() {
    let fixture: Value = serde_json::from_str(TOKEN_REFRESH).unwrap();
    let a = Account::new("a");
    let b = Account::new("b");
    let fake = FakeAnthropic::start(vec![a.clone(), b.clone()])
        .await
        .unwrap();
    let request = &fixture["request"];
    let refresh = |body: Value| Send {
        method: "POST",
        path: "/v1/oauth/token",
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.to_string(),
    };

    let granted = send(&fake, refresh(request["body"].clone())).await;
    assert_eq!(
        u64::from(granted.status),
        fixture["granted"]["status"].as_u64().unwrap()
    );
    assert_eq!(granted.header("content-type"), Some("application/json"));
    assert_eq!(granted.body, fixture["granted"]["body"].as_str().unwrap());
    let tokens = fake.tokens(&a.id).unwrap();
    assert_eq!(tokens.access, "fake-access-a-1");
    assert_eq!(tokens.refresh, "fake-refresh-a-1");
    assert_eq!(
        fake.tokens(&b.id).unwrap().access,
        b.access_token,
        "b is untouched"
    );

    // The old refresh token is refused, and the old access token too.
    let again = send(&fake, refresh(request["body"].clone())).await;
    assert_eq!(
        u64::from(again.status),
        fixture["refused"]["status"].as_u64().unwrap()
    );
    assert_eq!(again.body, fixture["refused"]["body"].as_str().unwrap());
    let old = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(old.status, 401);
    let new = send(&fake, Send::messages(&tokens.access, json!({"model": "m"}))).await;
    assert_eq!(new.status, 200);

    // A second refresh rotates again, from the new refresh token.
    let body = json!({"grant_type": "refresh_token", "refresh_token": tokens.refresh});
    let second = send(&fake, refresh(body)).await;
    assert_eq!(second.status, 200);
    assert_eq!(fake.tokens(&a.id).unwrap().access, "fake-access-a-2");

    // A body that is not a refresh at all.
    let wrong = send(&fake, refresh(json!({"grant_type": "authorization_code"}))).await;
    assert_eq!(wrong.status, 400);
    assert_eq!(wrong.body, r#"{"error":"invalid_request"}"#);

    let accounts: Vec<_> = fake.requests().into_iter().map(|r| r.account).collect();
    assert_eq!(
        accounts,
        [
            Some(a.id.clone()),
            None,
            None,
            Some(a.id.clone()),
            Some(a.id.clone()),
            None
        ]
    );
}

#[tokio::test]
async fn an_unknown_token_gets_a_401_and_uses_up_no_rule() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::Text("kept".to_owned())));
    let refused = send(&fake, Send::messages("fake-unknown", json!({"model": "m"}))).await;
    assert_eq!(refused.status, 401);
    assert_eq!(refused.rate_limit_headers(), []);
    let mut no_token = Send::messages("x", json!({"model": "m"}));
    no_token.headers.retain(|(name, _)| name != "authorization");
    assert_eq!(send(&fake, no_token).await.status, 401);

    let served = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert!(served.body.contains(r#""text":"kept""#), "{}", served.body);
    let accounts: Vec<_> = fake.requests().into_iter().map(|r| r.account).collect();
    assert_eq!(accounts, [None, None, Some(a.id)]);
}

#[tokio::test]
async fn an_api_key_names_the_account_as_a_bearer_token_does() {
    let (fake, a) = start_one().await;
    let mut keyed = Send::messages("x", json!({"model": "m"}));
    keyed.headers = vec![("x-api-key".to_owned(), a.access_token.clone())];
    assert_eq!(send(&fake, keyed).await.status, 200);
    assert_eq!(fake.requests()[0].account, Some(a.id));
}

#[tokio::test]
async fn other_paths_get_a_404_and_are_recorded() {
    let (fake, a) = start_one().await;
    let mut get = Send::post("/api/hello?x=1", &a.access_token, json!({}));
    get.method = "GET";
    get.body = String::new();
    let missing = send(&fake, get).await;
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.body,
        r#"{"type":"error","error":{"type":"not_found_error"}}"#
    );
    // A method the messages path does not serve is a 404 as well.
    let mut get_messages = Send::messages(&a.access_token, json!({}));
    get_messages.method = "GET";
    assert_eq!(send(&fake, get_messages).await.status, 404);

    let recorded = fake.requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].path, "/api/hello?x=1");
    assert_eq!(recorded[0].account, Some(a.id));
}

#[tokio::test]
async fn every_request_is_recorded_as_received() {
    let (fake, a) = start_one().await;
    let body = json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]});
    let mut request = Send::messages(&a.access_token, body.clone());
    request
        .headers
        .push(("x-claude-code-session-id".to_owned(), "abc".to_owned()));
    request
        .headers
        .push(("anthropic-beta".to_owned(), "one,two".to_owned()));
    send(&fake, request).await;

    let recorded = &fake.requests()[0];
    assert_eq!(recorded.method, "POST");
    assert_eq!(recorded.path, "/v1/messages?beta=true");
    assert_eq!(recorded.body, body.to_string().into_bytes());
    assert_eq!(recorded.json(), Some(body));
    assert_eq!(recorded.account, Some(a.id.clone()));
    assert_eq!(
        recorded.header("Authorization"),
        Some(format!("Bearer {}", a.access_token).as_str())
    );
    assert_eq!(recorded.header("x-claude-code-session-id"), Some("abc"));
    assert_eq!(recorded.header("anthropic-beta"), Some("one,two"));
    assert_eq!(
        recorded.header("host"),
        Some(fake.base_url().trim_start_matches("http://"))
    );
    let names: Vec<_> = recorded
        .headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "host",
            "authorization",
            "content-type",
            "x-claude-code-session-id",
            "anthropic-beta",
            "content-length"
        ]
    );
}

#[tokio::test]
async fn rules_answer_in_order_by_account_model_and_test() {
    let a = Account::new("a");
    let b = Account::new("b");
    let fake = FakeAnthropic::start(vec![a.clone(), b.clone()])
        .await
        .unwrap();
    let text = |text: &str| Reply::Text(text.to_owned());
    fake.script(Rule::for_account(&b.id, text("for b")));
    fake.script(Rule::for_model("claude-haiku-4-5", text("for haiku")));
    fake.script(Rule::matching(
        |request| request.json().is_some_and(|body| body["tools"].is_array()),
        text("for tools"),
    ));
    fake.script(Rule::next(text("first in line")));
    fake.script(Rule::next(text("second in line")));

    let ask = |token: &str, body: Value| Send::messages(token, body);
    let said = |received: Received| {
        let body: Value = serde_json::from_str(&received.body).unwrap();
        body["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let opus = || json!({"model": "claude-opus-5-5"});
    // The first rule that matches is used, and each is used once.
    assert_eq!(
        said(send(&fake, ask(&a.access_token, opus())).await),
        "first in line"
    );
    assert_eq!(
        said(send(&fake, ask(&b.access_token, opus())).await),
        "for b"
    );
    assert_eq!(
        said(send(&fake, ask(&b.access_token, opus())).await),
        "second in line"
    );
    let tools = json!({"model": "claude-opus-5-5", "tools": []});
    assert_eq!(
        said(send(&fake, ask(&a.access_token, tools.clone())).await),
        "for tools"
    );
    let haiku = json!({"model": "claude-haiku-4-5"});
    assert_eq!(
        said(send(&fake, ask(&a.access_token, haiku)).await),
        "for haiku"
    );
    // With every rule used, a request gets the default text.
    assert_eq!(said(send(&fake, ask(&a.access_token, tools)).await), "ok");
}

#[tokio::test]
async fn a_reply_built_from_the_request_calls_the_tool_that_request_names() {
    // The real client's subagent tool is known only from the request that
    // offers it: the rule reads the tool's name and the account from the
    // request it answers, and is used once.
    let (fake, a) = start_one().await;
    fake.script(Rule::built_from(
        |request| request.json().is_some_and(|body| body["tools"].is_array()),
        |request| {
            let body = request.json().unwrap();
            Reply::ToolCall {
                name: body["tools"][0]["name"].as_str().unwrap().to_owned(),
                input: json!({"for": request.account.as_ref().unwrap().as_str()}),
            }
        },
    ));
    let offered = json!({"model": "claude-opus-5-5", "tools": [{"name": "Spawn"}]});

    let called = send(&fake, Send::messages(&a.access_token, offered.clone())).await;
    let again = send(&fake, Send::messages(&a.access_token, offered)).await;

    let body: Value = serde_json::from_str(&called.body).unwrap();
    assert_eq!(body["content"][0]["type"], "tool_use");
    assert_eq!(body["content"][0]["name"], "Spawn");
    assert_eq!(body["content"][0]["input"], json!({"for": "a"}));
    let body: Value = serde_json::from_str(&again.body).unwrap();
    assert_eq!(body["content"][0]["text"], "ok");
}

#[tokio::test]
async fn two_fakes_run_side_by_side_without_sharing_anything() {
    let a = Account::new("a");
    let first = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    let second = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    assert_ne!(first.base_url(), second.base_url());
    first.script(Rule::next(Reply::ServerError { status: 529 }));
    let request = || Send::messages(&a.access_token, json!({"model": "m"}));
    assert_eq!(send(&second, request()).await.status, 200);
    assert_eq!(send(&first, request()).await.status, 529);
    assert_eq!(first.requests().len(), 1);
    assert_eq!(second.requests().len(), 1);
}

#[tokio::test]
async fn start_and_set_quota_refuse_what_they_cannot_hold() {
    let a = Account::new("a");
    let twice = FakeAnthropic::start(vec![a.clone(), a.clone()]).await;
    assert!(matches!(twice, Err(Error::DuplicateAccount(id)) if id == a.id));

    let mut b = Account::new("b");
    b.access_token = a.refresh_token.clone();
    let shared = FakeAnthropic::start(vec![a.clone(), b]).await;
    assert!(matches!(shared, Err(Error::DuplicateToken(id)) if id == AccountId::new("b")));

    let fake = FakeAnthropic::start(vec![a]).await.unwrap();
    let missing = fake.set_quota(&AccountId::new("z"), Quota::default());
    assert!(matches!(missing, Err(Error::UnknownAccount(_))));
    assert!(matches!(
        fake.tokens(&AccountId::new("z")),
        Err(Error::UnknownAccount(_))
    ));
}

#[tokio::test]
async fn a_stream_has_the_live_content_type() {
    let live: Value = serde_json::from_str(LIVE_TURN).unwrap();
    let (fake, a) = start_one().await;
    let request = json!({"model": "m", "stream": true, "messages": []});
    let received = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(
        received.header("content-type"),
        live["messages_reply"]["headers"]["content-type"].as_str()
    );
}

#[tokio::test]
async fn a_spent_window_holds_its_reading_and_refuses_until_the_quota_changes() {
    let (fake, a) = start_one().await;
    let weekly = Quota {
        weekly: usage(0.4),
        ..Quota::default()
    };
    fake.set_quota(&a.id, weekly).unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::Weekly,
        retry_after: 60,
        resets_at: 1_900_000_000,
    }));
    fake.script(Rule::next(Reply::Text("served".to_owned())));
    let request = || Send::messages(&a.access_token, json!({"model": "claude-opus-5-5"}));
    let spent = pairs(&json!([
        ["anthropic-ratelimit-unified-7d-status", "rejected"],
        ["anthropic-ratelimit-unified-7d-utilization", "1"],
        ["anthropic-ratelimit-unified-7d-reset", "1900000000"],
        ["anthropic-ratelimit-unified-status", "rejected"],
    ]));

    // The refusal states the spent window with its reset, and so does every
    // later request until the test changes the quota: they are refused the
    // same way, and the rule waiting behind them is not used up.
    for _ in 0..2 {
        let refused = send(&fake, request()).await;
        assert_eq!(refused.status, 429);
        assert_eq!(refused.header("retry-after"), Some("60"));
        assert_eq!(refused.rate_limit_headers(), spent);
    }

    fake.set_quota(&a.id, weekly).unwrap();
    let served = send(&fake, request()).await;
    assert_eq!(served.status, 200);
    assert!(served.body.contains("served"), "{}", served.body);
    assert_eq!(
        served.header("anthropic-ratelimit-unified-7d-utilization"),
        Some("0.4")
    );
}

#[tokio::test]
async fn a_spent_fable_window_refuses_only_fable_requests() {
    let (fake, a) = start_one().await;
    fake.set_quota(&a.id, quota(0.01, 0.52, 0.9)).unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::FableWeekly,
        retry_after: 60,
        resets_at: RESET,
    }));
    let ask = |model: &str| Send::messages(&a.access_token, json!({"model": model}));
    assert_eq!(send(&fake, ask("claude-fable-5-1")).await.status, 429);

    let fable = send(&fake, ask("claude-fable-5-1")).await;
    assert_eq!(fable.status, 429);
    assert_eq!(
        fable.header("anthropic-ratelimit-unified-7d_oi-utilization"),
        Some("1.01")
    );
    let opus = send(&fake, ask("claude-opus-5-5")).await;
    assert_eq!(opus.status, 200);
    assert_eq!(
        opus.header("anthropic-ratelimit-unified-status"),
        Some("allowed")
    );
    assert_eq!(
        opus.header("anthropic-ratelimit-unified-7d_oi-status"),
        None
    );
}

#[tokio::test]
async fn a_spent_window_is_refused_by_set_quota_and_by_start() {
    let (fake, a) = start_one().await;
    let spent = Quota {
        five_hour: usage(1.0),
        ..Quota::default()
    };
    let error = fake.set_quota(&a.id, spent).unwrap_err();
    assert!(
        matches!(&error, Error::SpentWindow { account, window: Window::FiveHour } if *account == a.id),
        "{error:?}"
    );
    assert!(error.to_string().contains("Reply::WindowSpent"), "{error}");
    // Nothing changed: the account still states no window.
    let served = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(served.status, 200);
    assert_eq!(served.rate_limit_headers(), []);

    let mut b = Account::new("b");
    b.quota = quota(0.1, 1.3, 0.1);
    let started = FakeAnthropic::start(vec![b]).await;
    assert!(
        matches!(
            started,
            Err(Error::SpentWindow {
                window: Window::Weekly,
                ..
            })
        ),
        "{started:?}"
    );
}

async fn start_two() -> (FakeAnthropic, Account, Account) {
    let a = Account::new("a");
    let b = Account::new("b");
    let fake = FakeAnthropic::start(vec![a.clone(), b.clone()])
        .await
        .unwrap();
    (fake, a, b)
}

fn accounts_seen(fake: &FakeAnthropic) -> Vec<Option<&'static str>> {
    fake.requests()
        .into_iter()
        .map(|r| {
            r.account.map(|id| match id.as_str() {
                "a" => "a",
                "b" => "b",
                "c" => "c",
                other => panic!("unexpected account {other}"),
            })
        })
        .collect()
}

// ------------------------------------------------- 401, 403 and revocation

#[tokio::test]
async fn a_revoked_token_is_refused_until_the_account_refreshes() {
    let (fake, a, b) = start_two().await;
    fake.set_quota(&a.id, quota(0.2, 0.4, 0.5)).unwrap();
    fake.set_profile(
        &a.id,
        Profile::new("account-ada", "ada@example.com", "org-1", "Acme").unwrap(),
    )
    .unwrap();
    fake.script(Rule::next(Reply::Text("kept".to_owned())));
    fake.revoke_access_token(&a.id).unwrap();

    // Every request on the revoked token is refused, with no quota headers,
    // and the rule waiting is not used up.
    for _ in 0..2 {
        let refused = send(
            &fake,
            Send::messages(&a.access_token, json!({"model": "m"})),
        )
        .await;
        assert_eq!(refused.status, 401);
        assert_eq!(
            refused.body,
            r#"{"type":"error","error":{"type":"authentication_error","message":"OAuth access token has been revoked"}}"#
        );
        assert_eq!(refused.rate_limit_headers(), []);
    }
    let profile = send(&fake, Send::get("/api/oauth/profile", &a.access_token)).await;
    assert_eq!(profile.status, 401);
    let served = send(
        &fake,
        Send::messages(&b.access_token, json!({"model": "m"})),
    )
    .await;
    assert!(served.body.contains("kept"), "{}", served.body);

    // A refresh gives the account a token that works.
    let body = json!({"grant_type": "refresh_token", "refresh_token": a.refresh_token});
    assert_eq!(send(&fake, Send::token(body)).await.status, 200);
    let fresh = fake.tokens(&a.id).unwrap().access;
    let again = send(&fake, Send::messages(&fresh, json!({"model": "m"}))).await;
    assert_eq!(again.status, 200);
    assert_eq!(
        accounts_seen(&fake),
        [
            Some("a"),
            Some("a"),
            Some("a"),
            Some("b"),
            Some("a"),
            Some("a")
        ]
    );
}

#[tokio::test]
async fn a_scripted_401_or_refusal_answers_one_request() {
    let (fake, a) = start_one().await;
    fake.set_quota(&a.id, quota(0.2, 0.4, 0.5)).unwrap();
    fake.script(Rule::next(Reply::Unauthorized));
    fake.script(Rule::next(Reply::Refused(Refusal::EntitlementDenied)));
    let ask = || Send::messages(&a.access_token, json!({"model": "m"}));
    let unauthorized = send(&fake, ask()).await;
    let refused = send(&fake, ask()).await;
    let served = send(&fake, ask()).await;
    assert_eq!(
        [unauthorized.status, refused.status, served.status],
        [401, 403, 200]
    );
    // Neither refusal states the account's quota, while the served reply does.
    assert_eq!(unauthorized.rate_limit_headers(), []);
    assert_eq!(refused.rate_limit_headers(), []);
    assert_ne!(served.rate_limit_headers(), []);
}

// ------------------------------------------------------------ threads

/// A thread `continue` payload sent after a tool call: tool result plus directive.
fn continue_thread(previous: &str, stream: bool) -> Value {
    json!({
        "model": "claude-opus-5",
        "stream": stream,
        "thread": {"type": "continue", "previous_message_id": previous},
        "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]},
            {"role": "system", "content": [{"type": "text", "text": "directive"}]},
        ],
    })
}

fn create_thread(stream: bool) -> Value {
    json!({
        "model": "claude-opus-5",
        "stream": stream,
        "thread": {"type": "create"},
        "messages": [{"role": "user", "content": "task alpha"}],
    })
}

/// The message ID a reply names: in `message_start` for a stream, at the top
/// for JSON.
fn message_id(received: &Received) -> String {
    let first = event_data(&received.body)
        .into_iter()
        .next()
        .unwrap_or_else(|| received.body.clone());
    let value: Value = serde_json::from_str(&first).unwrap();
    value["message"]["id"]
        .as_str()
        .or_else(|| value["id"].as_str())
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_thread_continues_only_on_the_account_that_holds_it() {
    let (fake, a, b) = start_two().await;
    let created = send(&fake, Send::messages(&a.access_token, create_thread(true))).await;
    assert_eq!(created.status, 200);
    let opened = message_id(&created);
    assert_eq!(opened, "msg_1");
    fake.script(Rule::next(Reply::Text("kept".to_owned())));

    // Another account does not hold the thread, and uses up no rule saying so.
    let elsewhere = send(
        &fake,
        Send::messages(&b.access_token, continue_thread(&opened, false)),
    )
    .await;
    assert_eq!(elsewhere.status, 404);
    assert_eq!(
        elsewhere.body,
        r#"{"type":"error","error":{"type":"not_found_error","message":"No thread state","details":{"error_code":"thread_not_found"}}}"#
    );

    // The account that holds it continues it, turn after turn.
    let next = send(
        &fake,
        Send::messages(&a.access_token, continue_thread(&opened, false)),
    )
    .await;
    assert_eq!(next.status, 200);
    assert!(next.body.contains("kept"), "{}", next.body);
    let then = message_id(&next);
    let after = send(
        &fake,
        Send::messages(&a.access_token, continue_thread(&then, true)),
    )
    .await;
    assert_eq!(after.status, 200);

    // A message no account produced continues nothing.
    let unknown = send(
        &fake,
        Send::messages(&a.access_token, continue_thread("msg_99", false)),
    )
    .await;
    assert_eq!(unknown.status, 404);

    // A refused create opens no thread: the ID its reply would have had, the
    // fourth, continues nothing.
    fake.script(Rule::for_account(&b.id, Reply::ServerError { status: 529 }));
    let refused = send(&fake, Send::messages(&b.access_token, create_thread(false))).await;
    assert_eq!(refused.status, 529);
    let nothing = send(
        &fake,
        Send::messages(&b.access_token, continue_thread("msg_4", false)),
    )
    .await;
    assert_eq!(nothing.status, 404);

    // A request in no thread is never refused for one, and the continue
    // reached the fake with its body as sent.
    let plain = send(
        &fake,
        Send::messages(&b.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(plain.status, 200);
    let recorded = fake.requests();
    assert_eq!(recorded[1].json(), Some(continue_thread(&opened, false)));
}

// ------------------------------------------- holding a reply's headers

#[tokio::test]
async fn a_gate_holds_headers_until_opened_while_other_requests_are_answered() {
    let (fake, a, b) = start_two().await;
    let gate = Gate::new();
    for _ in 0..2 {
        fake.script(Rule::for_account(&a.id, Reply::Text("held".to_owned())).held_by(&gate));
    }
    // A gate set after a delay replaces it.
    let replaced = Rule::for_account(&a.id, Reply::Text("held".to_owned()))
        .delayed(Duration::from_secs(60))
        .held_by(&gate);
    fake.script(replaced);

    let waiting: Vec<_> = (0..3)
        .map(|_| {
            let request = Send::messages(&a.access_token, json!({"model": "m"}));
            tokio::spawn(send_at(fake.base_url(), request))
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(10), gate.wait_until_held(3))
        .await
        .unwrap();
    assert_eq!(gate.held(), 3);

    // Another account is served while the three wait.
    let other = send(
        &fake,
        Send::messages(&b.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(other.status, 200);
    let before = fake.requests();
    let on_b = before
        .iter()
        .find(|r| r.account == Some(b.id.clone()))
        .unwrap();
    let held: Vec<_> = before
        .iter()
        .filter(|r| r.account == Some(a.id.clone()))
        .collect();
    assert_eq!(held.len(), 3);
    assert!(held.iter().all(|r| r.headers_sent_at().is_none()));
    assert!(
        held.iter()
            .all(|r| r.waiting_for_headers_at(on_b.arrived_at()))
    );
    assert!(on_b.headers_sent_at().is_some());

    gate.open();
    for reply in waiting {
        let reply = tokio::time::timeout(Duration::from_secs(10), reply)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.body.contains("held"), "{}", reply.body);
    }
    assert_eq!(gate.held(), 0);

    // Every time is on one clock: arrivals in list order, headers after them,
    // and three requests waiting on `a` at the most.
    let after = fake.requests();
    assert!(
        after
            .windows(2)
            .all(|pair| pair[0].arrived_at() <= pair[1].arrived_at())
    );
    assert!(after.iter().all(|r| {
        r.headers_sent_at()
            .is_some_and(|sent| sent >= r.arrived_at())
    }));
    let most_waiting_on_a = after
        .iter()
        .map(|r| r.arrived_at())
        .map(|moment| {
            after
                .iter()
                .filter(|r| r.account == Some(a.id.clone()) && r.waiting_for_headers_at(moment))
                .count()
        })
        .max();
    assert_eq!(most_waiting_on_a, Some(3));
    let last_sent = after
        .iter()
        .filter_map(|r| r.headers_sent_at())
        .max()
        .unwrap();
    assert!(after.iter().all(|r| !r.waiting_for_headers_at(last_sent)));

    // Once open, the gate holds nothing more.
    fake.script(Rule::next(Reply::Text("late".to_owned())).held_by(&gate));
    let late = Send::messages(&a.access_token, json!({"model": "m"}));
    let passed = tokio::time::timeout(Duration::from_secs(10), send(&fake, late))
        .await
        .unwrap();
    assert!(passed.body.contains("late"), "{}", passed.body);
}

#[tokio::test]
async fn a_delay_holds_headers_for_its_time() {
    let (fake, a) = start_one().await;
    let pause = Duration::from_millis(300);
    fake.script(Rule::next(Reply::Text("late".to_owned())).delayed(pause));
    let reply = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(reply.status, 200);
    let recorded = &fake.requests()[0];
    let waited = recorded.headers_sent_at().unwrap() - recorded.arrived_at();
    assert!(waited >= pause, "{waited:?}");
}

#[tokio::test]
async fn a_gate_never_opened_lets_go_when_the_fake_is_dropped() {
    let (fake, a) = start_one().await;
    let gate = Gate::new();
    fake.script(Rule::next(Reply::Text("never".to_owned())).held_by(&gate));
    let request = Send::messages(&a.access_token, json!({"model": "m"}));
    let base_url = fake.base_url();
    let client = tokio::spawn(async move { open_at(&base_url, request).await.map(|_| ()) });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_until_held(1))
        .await
        .unwrap();

    drop(fake);
    let ended = tokio::time::timeout(Duration::from_secs(5), client)
        .await
        .unwrap()
        .unwrap();
    assert!(ended.unwrap_err().is_incomplete_message());
    // The held reply's task is gone, and it counted itself out of the gate.
    tokio::time::timeout(Duration::from_secs(5), async {
        while gate.held() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

// -------------------------------------------------- windows and a clock

const NOW: u64 = 1_800_000_000;
const HOURS_5: u64 = 5 * 3600;
const DAYS_7: u64 = 7 * 24 * 3600;

fn at(utilization: f64, resets_at: u64) -> Option<Usage> {
    Some(Usage {
        utilization,
        resets_at,
    })
}

#[tokio::test]
async fn with_a_test_clock_a_window_starts_afresh_once_its_reset_passes() {
    let clock = TestClock::new(NOW);
    let mut a = Account::new("a");
    a.quota = Quota {
        five_hour: at(0.5, NOW + 10),
        weekly: at(0.4, NOW + 86_400),
        fable_weekly: None,
    };
    let fake = FakeAnthropic::start_with_clock(vec![a.clone()], Clock::Test(clock.clone()))
        .await
        .unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::FiveHour,
        retry_after: 10,
        resets_at: NOW + 10,
    }));
    let ask = || Send::messages(&a.access_token, json!({"model": "claude-opus-5-5"}));

    // Spent, and still spent a second before its reset.
    assert_eq!(send(&fake, ask()).await.status, 429);
    clock.set(NOW + 9);
    assert_eq!(send(&fake, ask()).await.status, 429);

    // At its reset the window starts afresh, one period on, and the weekly
    // window, whose reset is ahead, is left as it was.
    clock.set(NOW + 10);
    let fresh = send(&fake, ask()).await;
    assert_eq!(fresh.status, 200);
    assert_eq!(
        fresh.rate_limit_headers(),
        pairs(&json!([
            ["anthropic-ratelimit-unified-5h-status", "allowed"],
            ["anthropic-ratelimit-unified-5h-utilization", "0"],
            [
                "anthropic-ratelimit-unified-5h-reset",
                (NOW + 10 + HOURS_5).to_string()
            ],
            ["anthropic-ratelimit-unified-7d-status", "allowed"],
            ["anthropic-ratelimit-unified-7d-utilization", "0.4"],
            [
                "anthropic-ratelimit-unified-7d-reset",
                (NOW + 86_400).to_string()
            ],
            ["anthropic-ratelimit-unified-status", "allowed"],
        ]))
    );

    // A reset more than a period behind moves on by whole periods.
    let weekly = Quota {
        weekly: at(0.9, NOW - 8 * 24 * 3600),
        ..Quota::default()
    };
    fake.set_quota(&a.id, weekly).unwrap();
    let moved = send(&fake, ask()).await;
    assert_eq!(
        moved.header("anthropic-ratelimit-unified-7d-reset"),
        Some((NOW - 8 * 24 * 3600 + 2 * DAYS_7).to_string().as_str())
    );
    assert_eq!(
        moved.header("anthropic-ratelimit-unified-7d-utilization"),
        Some("0")
    );
}

#[tokio::test]
async fn the_system_clock_ends_a_window_whose_reset_has_passed() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut a = Account::new("a");
    a.quota = Quota {
        fable_weekly: at(0.99, now - 1),
        ..Quota::default()
    };
    let fake = FakeAnthropic::start_with_clock(vec![a.clone()], Clock::System)
        .await
        .unwrap();
    let fable = Send::messages(&a.access_token, json!({"model": "claude-fable-5"}));
    let reply = send(&fake, fable).await;
    assert_eq!(
        reply.header("anthropic-ratelimit-unified-7d_oi-utilization"),
        Some("0")
    );
    assert_eq!(
        reply.header("anthropic-ratelimit-unified-7d_oi-reset"),
        Some((now - 1 + DAYS_7).to_string().as_str())
    );
}

#[tokio::test]
async fn without_a_clock_a_window_stays_as_set_past_its_reset() {
    let long_ago = 1_000_000_000;
    let mut a = Account::new("a");
    a.quota = Quota {
        five_hour: at(0.99, long_ago),
        ..Quota::default()
    };
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    fake.script(Rule::next(Reply::WindowSpent {
        window: Window::Weekly,
        retry_after: 60,
        resets_at: long_ago,
    }));
    let ask = || Send::messages(&a.access_token, json!({"model": "m"}));
    for _ in 0..2 {
        let refused = send(&fake, ask()).await;
        assert_eq!(refused.status, 429);
        assert_eq!(
            refused.header("anthropic-ratelimit-unified-5h-utilization"),
            Some("0.99")
        );
    }
}

// ------------------------------------------------------- the token endpoint

#[tokio::test]
async fn scripted_token_replies_answer_refreshes_in_order_before_a_grant() {
    let fixture: Value = serde_json::from_str(TOKEN_REFRESH).unwrap();
    let (fake, a, b) = start_two().await;
    fake.script_token(
        &a.id,
        TokenReply::RateLimited {
            retry_after: Some(120),
        },
    )
    .unwrap();
    fake.script_token(&a.id, TokenReply::RateLimited { retry_after: None })
        .unwrap();
    fake.script_token(&a.id, TokenReply::ServerError { status: 503 })
        .unwrap();
    let refresh =
        |token: &str| Send::token(json!({"grant_type": "refresh_token", "refresh_token": token}));

    let limited = send(&fake, refresh(&a.refresh_token)).await;
    let expected = &fixture["rate_limited"];
    assert_eq!(
        u64::from(limited.status),
        expected["status"].as_u64().unwrap()
    );
    assert_eq!(limited.body, expected["body"].as_str().unwrap());
    for (name, value) in pairs(&expected["headers"]) {
        assert_eq!(limited.header(&name), Some(value.as_str()), "{name}");
    }

    let bare = send(&fake, refresh(&a.refresh_token)).await;
    assert_eq!(bare.status, 429);
    assert_eq!(bare.header("retry-after"), None);

    let failing = send(&fake, refresh(&a.refresh_token)).await;
    let expected = &fixture["server_error"];
    assert_eq!(
        u64::from(failing.status),
        expected["status"].as_u64().unwrap()
    );
    assert_eq!(failing.body, expected["body"].as_str().unwrap());
    assert_eq!(failing.header("content-type"), Some("application/json"));

    // None of them changed the tokens, and the scripts are the account's own.
    assert_eq!(fake.tokens(&a.id).unwrap().access, a.access_token);
    assert_eq!(send(&fake, refresh(&b.refresh_token)).await.status, 200);
    assert_eq!(send(&fake, refresh(&a.refresh_token)).await.status, 200);
    assert_eq!(fake.tokens(&a.id).unwrap().access, "fake-access-a-1");
    assert_eq!(
        accounts_seen(&fake),
        [Some("a"), Some("a"), Some("a"), Some("b"), Some("a")]
    );
}

#[tokio::test]
async fn a_refused_refresh_token_stays_refused_until_a_sign_in() {
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let (fake, a) = start_one().await;
    fake.script_token(&a.id, TokenReply::Refused).unwrap();
    let refresh =
        |token: &str| Send::token(json!({"grant_type": "refresh_token", "refresh_token": token}));
    for _ in 0..2 {
        let refused = send(&fake, refresh(&a.refresh_token)).await;
        assert_eq!(refused.status, 400);
        assert_eq!(refused.body, r#"{"error":"invalid_grant"}"#);
    }
    // The access token is not touched by it.
    let served = send(
        &fake,
        Send::messages(&a.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(served.status, 200);

    // A sign-in brings tokens that refresh again.
    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    fake.authorize(&a.id, url).unwrap();
    let signed_in = send(&fake, Send::token(fixture["exchange"]["body"].clone())).await;
    assert_eq!(signed_in.status, 200);
    let tokens = fake.tokens(&a.id).unwrap();
    assert_eq!(send(&fake, refresh(&tokens.refresh)).await.status, 200);
    assert_eq!(
        accounts_seen(&fake),
        [Some("a"), Some("a"), Some("a"), Some("a"), Some("a")]
    );
}

/// A refresh held at a gate has already spent the refresh token it carried and
/// given the account its new pair, and only the reply that carries that pair
/// waits: the window in which a server killed meanwhile has lost the one copy
/// of the new refresh token. A hold takes its turn among the scripted token
/// replies.
#[tokio::test]
async fn a_token_reply_is_held_at_a_gate_after_the_tokens_have_rotated() {
    let (fake, a) = start_one().await;
    let gate = Gate::new();
    fake.script_token(&a.id, TokenReply::ServerError { status: 503 })
        .unwrap();
    fake.hold_token(&a.id, &gate).unwrap();
    let refresh =
        |token: &str| Send::token(json!({"grant_type": "refresh_token", "refresh_token": token}));

    let first = send(&fake, refresh(&a.refresh_token)).await;
    assert_eq!(first.status, 503, "the scripted reply comes first");
    assert_eq!(gate.held(), 0);

    let base_url = fake.base_url();
    let spent = a.refresh_token.clone();
    let held = tokio::spawn(async move { send_at(base_url, refresh(&spent)).await });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_until_held(1))
        .await
        .unwrap();

    // The account has its new pair, and the old one is spent.
    let rotated = fake.tokens(&a.id).unwrap();
    assert_eq!(rotated.access, "fake-access-a-1");
    assert_eq!(rotated.refresh, "fake-refresh-a-1");
    let old_access = Send::messages(&a.access_token, json!({"model": "m"}));
    assert_eq!(send(&fake, old_access).await.status, 401);
    let old_refresh = send(&fake, refresh(&a.refresh_token)).await;
    assert_eq!(old_refresh.status, 400);
    assert_eq!(old_refresh.body, r#"{"error":"invalid_grant"}"#);
    assert!(
        !held.is_finished(),
        "the reply went out before the gate opened"
    );
    assert_eq!(fake.requests()[1].headers_sent_at(), None);

    gate.open();
    let granted = tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(granted.status, 200);
    let body: Value = serde_json::from_str(&granted.body).unwrap();
    assert_eq!(body["access_token"], rotated.access.as_str());
    assert_eq!(body["refresh_token"], rotated.refresh.as_str());
    assert!(fake.requests()[1].headers_sent_at().is_some());

    // The hold was for one refresh: the next is granted at once.
    let next = send(&fake, refresh(&rotated.refresh)).await;
    assert_eq!(next.status, 200);
    assert_eq!(fake.tokens(&a.id).unwrap().access, "fake-access-a-2");
    // The old pair named no account once it was spent.
    assert_eq!(
        accounts_seen(&fake),
        [Some("a"), Some("a"), None, None, Some("a")]
    );
}

// ------------------------------------------------------- sign-in and profile

fn ada() -> Profile {
    Profile::new("account-ada", "ada@example.com", "org-1", "Acme")
        .unwrap()
        .with_display_name("Ada")
        .with_plan(Plan::Max)
        .with_organization_type("claude_team")
        .with_rate_limit_tier("default_raven")
        .with_seat_tier("team_standard")
}

#[tokio::test]
async fn a_sign_in_exchanges_its_code_once_and_the_profile_names_the_account() {
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let c = Account::new("c");
    let fake = FakeAnthropic::start(vec![Account::new("a"), c.clone()])
        .await
        .unwrap();
    fake.set_profile(&c.id, ada()).unwrap();

    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    let approved = fake.authorize(&c.id, url).unwrap();
    let state = "fake-state-made-up-for-the-fixture";
    assert_eq!(approved.code(), "fake-code-1");
    assert_eq!(approved.state(), state);
    assert_eq!(
        approved.callback_url(),
        format!("https://console.anthropic.com/oauth/code/callback?code=fake-code-1&state={state}")
    );
    assert_eq!(approved.pasted_code(), format!("fake-code-1#{state}"));

    let exchange = &fixture["exchange"];
    let granted = send(&fake, Send::token(exchange["body"].clone())).await;
    assert_eq!(
        u64::from(granted.status),
        fixture["granted"]["status"].as_u64().unwrap()
    );
    assert_eq!(granted.header("content-type"), Some("application/json"));
    assert_eq!(granted.body, fixture["granted"]["body"].as_str().unwrap());
    let tokens = fake.tokens(&c.id).unwrap();
    assert_eq!(tokens.access, "fake-access-c-1");
    let old = send(
        &fake,
        Send::messages(&c.access_token, json!({"model": "m"})),
    )
    .await;
    assert_eq!(old.status, 401);

    let profile = send(&fake, Send::get("/api/oauth/profile", &tokens.access)).await;
    assert_eq!(
        u64::from(profile.status),
        fixture["profile"]["status"].as_u64().unwrap()
    );
    assert_eq!(profile.header("content-type"), Some("application/json"));
    assert_eq!(profile.body, fixture["profile"]["body"].as_str().unwrap());
    let stale = send(&fake, Send::get("/api/oauth/profile", &c.access_token)).await;
    assert_eq!(
        u64::from(stale.status),
        fixture["profile_refused"]["status"].as_u64().unwrap()
    );
    assert_eq!(
        stale.body,
        fixture["profile_refused"]["body"].as_str().unwrap()
    );

    // The code was good for one exchange.
    let again = send(&fake, Send::token(exchange["body"].clone())).await;
    assert_eq!(again.status, 400);
    assert_eq!(
        again.body,
        r#"{"error":"invalid_grant","error_description":"code is unknown or already exchanged"}"#
    );
    assert_eq!(
        accounts_seen(&fake),
        [Some("c"), None, Some("c"), None, None]
    );
}

#[tokio::test]
async fn a_code_exchange_that_differs_from_its_sign_in_is_refused_and_spends_the_code() {
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    let body = &fixture["exchange"]["body"];
    for (field, value, why) in [
        (
            "code_verifier",
            "a-verifier-of-another-sign-in",
            "code_verifier does not match the code_challenge",
        ),
        (
            "state",
            "another-state",
            "state is not the one the code was issued for",
        ),
        (
            "redirect_uri",
            "http://localhost:1/callback",
            "redirect_uri is not the one the code was issued for",
        ),
        (
            "client_id",
            "another-client",
            "client_id is not Claude Code's",
        ),
    ] {
        let (fake, a) = start_one().await;
        fake.authorize(&a.id, url).unwrap();
        let mut wrong = body.clone();
        wrong[field] = json!(value);
        let refused = send(&fake, Send::token(wrong)).await;
        assert_eq!(refused.status, 400, "{field}");
        assert_eq!(
            refused.body,
            format!(r#"{{"error":"invalid_grant","error_description":"{why}"}}"#)
        );
        assert_eq!(
            fake.tokens(&a.id).unwrap().access,
            a.access_token,
            "{field}"
        );
        let spent = send(&fake, Send::token(body.clone())).await;
        assert_eq!(spent.status, 400, "{field}");
        assert_eq!(fake.requests()[0].account, Some(a.id.clone()), "{field}");
    }

    // An exchange that lacks a field is not an exchange at all.
    let (fake, a) = start_one().await;
    fake.authorize(&a.id, url).unwrap();
    let mut partial = body.clone();
    partial.as_object_mut().unwrap().remove("code_verifier");
    let malformed = send(&fake, Send::token(partial)).await;
    assert_eq!(malformed.status, 400);
    assert_eq!(malformed.body, r#"{"error":"invalid_request"}"#);
    // The code is still good.
    assert_eq!(send(&fake, Send::token(body.clone())).await.status, 200);
}

#[tokio::test]
async fn authorize_refuses_a_url_that_is_not_a_sign_in() {
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    let (fake, a) = start_one().await;
    for (from, to, parameter) in [
        ("code=true&", "", "code"),
        ("client_id=9d1c", "client_id=0d1c", "client_id"),
        ("response_type=code", "response_type=token", "response_type"),
        (
            "code_challenge_method=S256",
            "code_challenge_method=plain",
            "code_challenge_method",
        ),
        ("&code_challenge=E9M", "&other=E9M", "code_challenge"),
        ("&state=fake", "&other=fake", "state"),
        ("redirect_uri=", "redirect=", "redirect_uri"),
        ("user%3Ainference+", "", "scope"),
        ("/oauth/authorize", "/oauth/other", "path"),
    ] {
        let changed = url.replace(from, to);
        assert_ne!(changed, url, "{from}");
        let refused = fake.authorize(&a.id, &changed);
        assert!(
            matches!(&refused, Err(Error::AuthorizeUrl { parameter: p }) if *p == parameter),
            "{parameter}: {refused:?}"
        );
    }
    let without_query = url.split('?').next().unwrap();
    assert!(matches!(
        fake.authorize(&a.id, without_query),
        Err(Error::AuthorizeUrl { parameter: "query" })
    ));
    // Refused URLs issue no code: the first good one gets the first code.
    assert_eq!(fake.authorize(&a.id, url).unwrap().code(), "fake-code-1");
}

#[tokio::test]
async fn a_profile_states_only_what_was_set_and_its_email_is_made_up() {
    let (fake, a, b) = start_two().await;
    let plain = Profile::new("account-ada", "ada@example.org", "org-1", "Acme").unwrap();
    fake.set_profile(&a.id, plain).unwrap();
    let profile = send(&fake, Send::get("/api/oauth/profile", &a.access_token)).await;
    assert_eq!(profile.status, 200);
    assert_eq!(
        profile.body,
        r#"{"account":{"uuid":"account-ada","email":"ada@example.org"},"organization":{"uuid":"org-1","name":"Acme"}}"#
    );
    // An account with no profile, and a token the fake does not know.
    let none = send(&fake, Send::get("/api/oauth/profile", &b.access_token)).await;
    assert_eq!(none.status, 404);
    let unknown = send(&fake, Send::get("/api/oauth/profile", "fake-unknown")).await;
    assert_eq!(unknown.status, 401);
    assert_eq!(
        unknown.body,
        r#"{"error":{"message":"invalid bearer token"}}"#
    );
    assert_eq!(accounts_seen(&fake), [Some("a"), Some("b"), None]);

    // A sign-in of an account with no profile names nobody.
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    fake.authorize(&b.id, url).unwrap();
    let granted = send(&fake, Send::token(fixture["exchange"]["body"].clone())).await;
    assert_eq!(
        granted.body,
        r#"{"access_token":"fake-access-b-1","refresh_token":"fake-refresh-b-1","token_type":"Bearer","expires_in":28800}"#
    );

    for (fields, refused) in [
        (["", "ada@example.com", "org-1", "Acme"], "account_uuid"),
        (["u", "ada@example.com", "", "Acme"], "organization_uuid"),
        (["u", "ada@example.com", "org-1", ""], "organization_name"),
        (["u", "ada@gmail.com", "org-1", "Acme"], "email"),
        (["u", "ada@example.com.evil.test", "org-1", "Acme"], "email"),
        (["u", "example.com", "org-1", "Acme"], "email"),
    ] {
        let [uuid, email, org, name] = fields;
        let error = Profile::new(uuid, email, org, name).unwrap_err();
        assert!(
            matches!(error, Error::InvalidProfile { field } if field == refused),
            "{fields:?}: {error:?}"
        );
    }
}

/// Scripted profile failures are served in FIFO order before falling back to
/// the configured profile or 404. Unknown and revoked tokens still return 401
/// without consuming queued profile replies.
#[tokio::test]
async fn a_profile_answers_403_or_a_5xx_on_demand() {
    let (fake, a, b) = start_two().await;
    fake.set_profile(&a.id, ada()).unwrap();
    fake.script_profile(&a.id, ProfileReply::Forbidden).unwrap();
    fake.script_profile(&a.id, ProfileReply::ServerError { status: 503 })
        .unwrap();
    fake.script_profile(&b.id, ProfileReply::ServerError { status: 500 })
        .unwrap();
    let profile = |token: &str| Send::get("/api/oauth/profile", token);

    let forbidden = send(&fake, profile(&a.access_token)).await;
    assert_eq!(forbidden.status, 403);
    assert_eq!(forbidden.header("content-type"), Some("application/json"));
    assert_eq!(
        forbidden.body,
        r#"{"error":{"message":"Request not allowed"}}"#
    );
    let failing = send(&fake, profile(&a.access_token)).await;
    assert_eq!(failing.status, 503);
    assert_eq!(failing.body, "{}");
    let served = send(&fake, profile(&a.access_token)).await;
    assert_eq!(served.status, 200);
    assert!(served.body.contains("account-ada"), "{}", served.body);

    // An account with no profile fails as scripted, then has its 404.
    let failing = send(&fake, profile(&b.access_token)).await;
    assert_eq!(failing.status, 500);
    assert_eq!(failing.body, "{}");
    assert_eq!(send(&fake, profile(&b.access_token)).await.status, 404);

    // A revoked token is refused before the script is read.
    fake.script_profile(&a.id, ProfileReply::Forbidden).unwrap();
    fake.revoke_access_token(&a.id).unwrap();
    assert_eq!(send(&fake, profile(&a.access_token)).await.status, 401);
    let unknown = send(&fake, profile("fake-unknown")).await;
    assert_eq!(unknown.status, 401);
    assert_eq!(
        accounts_seen(&fake),
        [
            Some("a"),
            Some("a"),
            Some("a"),
            Some("b"),
            Some("b"),
            Some("a"),
            None
        ]
    );
}

#[tokio::test]
async fn the_calls_on_an_account_refuse_one_the_fake_does_not_know() {
    let (fake, _) = start_one().await;
    let z = AccountId::new("z");
    let unknown = |result: Result<(), Error>| matches!(result, Err(Error::UnknownAccount(id)) if id.as_str() == "z");
    assert!(unknown(fake.revoke_access_token(&z)));
    assert!(unknown(fake.script_token(&z, TokenReply::Refused)));
    assert!(unknown(fake.hold_token(&z, &Gate::new())));
    assert!(unknown(fake.set_profile(&z, ada())));
    assert!(unknown(fake.script_profile(&z, ProfileReply::Forbidden)));
    let fixture: Value = serde_json::from_str(SIGN_IN).unwrap();
    let url = fixture["authorize_url"]["url"].as_str().unwrap();
    assert!(unknown(fake.authorize(&z, url).map(|_| ())));
}

#[tokio::test]
async fn frames_go_out_as_written_with_or_without_a_content_type() {
    let (fake, a) = start_one().await;
    let frames = vec![": ping\n\n".to_owned(), frame("message_stop", "{}")];
    for content_type in [true, false] {
        fake.script(Rule::next(Reply::Frames {
            frames: frames.clone(),
            content_type,
        }));
        let request = json!({"model": "m", "stream": true, "messages": []});
        let received = send(&fake, Send::messages(&a.access_token, request)).await;
        assert_eq!(received.status, 200);
        assert_eq!(received.body, frames.concat());
        let named = received.header("content-type");
        assert_eq!(
            named,
            content_type.then_some(EVENT_STREAM),
            "{content_type}"
        );
    }
}

#[tokio::test]
async fn a_pause_holds_a_body_after_its_first_chunks_until_the_gate_opens() {
    let (fake, a) = start_one().await;
    let gate = Gate::new();
    let frames = vec!["one\n".to_owned(), "two\n".to_owned(), "three\n".to_owned()];
    let rule = Rule::next(Reply::Frames {
        frames,
        content_type: true,
    })
    .paused_after(1, &gate);
    fake.script(rule);
    let request = json!({"model": "m", "stream": true, "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    let mut body = response.into_body();
    assert_eq!(next_chunk(&mut body).await.unwrap(), b"one\n");
    let held = tokio::time::timeout(Duration::from_millis(300), next_chunk(&mut body)).await;
    assert!(held.is_err(), "the body went on before the gate opened");
    assert_eq!(gate.held(), 1);
    gate.open();
    assert_eq!(next_chunk(&mut body).await.unwrap(), b"two\n");
    assert_eq!(next_chunk(&mut body).await.unwrap(), b"three\n");
    assert!(next_chunk(&mut body).await.is_none());
}

#[tokio::test]
async fn an_endless_stream_counts_what_it_streamed_and_stops_with_its_reader() {
    let (fake, a) = start_one().await;
    fake.script(Rule::next(Reply::Endless));
    let request = json!({"model": "m", "stream": true, "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    let mut body = response.into_body();
    let first = String::from_utf8(next_chunk(&mut body).await.unwrap()).unwrap();
    assert!(first.starts_with("event: message_start\n"), "{first}");
    // A reader that holds still holds the fake to what the buffers take.
    let mut seen = fake.streamed();
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if fake.streamed() == seen {
            break;
        }
        seen = fake.streamed();
    }
    assert!(seen < 64 * 1024 * 1024, "{seen} bytes streamed to nobody");
    let delta = String::from_utf8(next_chunk(&mut body).await.unwrap()).unwrap();
    assert!(
        delta.contains("content_block_delta") || delta.starts_with('x'),
        "{delta:.80}"
    );
}

#[tokio::test]
async fn a_rule_adds_its_headers_after_those_the_reply_has() {
    let (fake, a) = start_one().await;
    let rule = Rule::next(Reply::Text("ok".to_owned()))
        .with_header("request-id", "req_1")
        .with_header("x-extra", "two");
    fake.script(rule);
    let request = json!({"model": "m", "messages": []});
    let received = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(received.status, 200);
    assert_eq!(received.header("content-type"), Some("application/json"));
    assert_eq!(received.header("request-id"), Some("req_1"));
    assert_eq!(received.header("x-extra"), Some("two"));
}

#[tokio::test]
async fn a_json_reply_goes_out_with_its_status_and_body_as_written() {
    let (fake, a) = start_one().await;
    let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"m"}}"#;
    fake.script(Rule::next(Reply::Json {
        status: 402,
        body: body.to_owned(),
    }));
    let request = json!({"model": "m", "messages": []});
    let received = send(&fake, Send::messages(&a.access_token, request)).await;
    assert_eq!(received.status, 402);
    assert_eq!(received.header("content-type"), Some("application/json"));
    assert_eq!(received.body, body);
    assert!(received.rate_limit_headers().is_empty());
}

#[tokio::test]
async fn a_body_cut_after_its_first_chunks_breaks_off_with_no_last_chunk() {
    let (fake, a) = start_one().await;
    let body = r#"{"type":"error","error":{"type":"permission_error"}}"#;
    let broken = Rule::next(Reply::Json {
        status: 403,
        body: body.to_owned(),
    })
    .cut_after(0);
    fake.script(broken);
    let request = json!({"model": "m", "messages": []});
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let mut body = response.into_body();
    let after = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
    let after = tokio::time::timeout(Duration::from_secs(5), after)
        .await
        .unwrap();
    assert!(after.unwrap().is_err(), "the body ended cleanly");
}

// ------------------------------------------------ what the bench measures

/// The number of nanoseconds in a ping's `sent_at_ns`.
fn ping_stamp(data: &str) -> Option<Duration> {
    let event: Value = serde_json::from_str(data).ok()?;
    (event["type"] == "ping").then_some(())?;
    event["sent_at_ns"].as_u64().map(Duration::from_nanos)
}

/// A stream of pings opens with `message_start`, carries each ping `every`
/// apart, each stamped with the moment the fake handed it on, on the clock
/// that starts at `FakeAnthropic::started`, and ends as a message does.
#[tokio::test]
async fn a_stream_of_pings_carries_the_time_each_was_sent() {
    let (fake, a) = start_one().await;
    let every = Duration::from_millis(20);
    fake.script(Rule::next(Reply::Pings { count: 5, every }));
    let started = fake.started();
    let request = json!({"model": "m", "stream": true, "messages": []});
    let asked = started.elapsed();
    let response = open(&fake, Send::messages(&a.access_token, request))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"].to_str().unwrap(),
        EVENT_STREAM
    );

    // Each chunk is read as it comes, and the time it came is noted.
    let mut body = response.into_body();
    let mut text = String::new();
    let mut pings = Vec::new();
    while let Some(chunk) = next_chunk(&mut body).await {
        let came = started.elapsed();
        let chunk = String::from_utf8(chunk).unwrap();
        for stamp in event_data(&chunk)
            .iter()
            .filter_map(|data| ping_stamp(data))
        {
            pings.push((stamp, came));
        }
        text.push_str(&chunk);
    }

    let events: Vec<String> = text
        .split("\n\n")
        .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("event: ")))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        events,
        [
            "message_start",
            "ping",
            "ping",
            "ping",
            "ping",
            "ping",
            "message_delta",
            "message_stop"
        ]
    );
    assert!(event_data(&text)[0].contains(r#""id":"msg_1""#), "{text}");
    assert_eq!(pings.len(), 5);
    for (stamp, came) in &pings {
        assert!(
            asked < *stamp && stamp <= came,
            "{asked:?} {stamp:?} {came:?}"
        );
    }
    assert!(pings.windows(2).all(|pair| pair[0].0 < pair[1].0));
    // The pace is fixed from the start, so a late ping lets the next catch
    // up, and the k-th is never handed out before k intervals have passed.
    for (k, (stamp, _)) in (1..).zip(&pings) {
        assert!(*stamp >= asked + every * k, "ping {k} at {stamp:?}");
    }
    let headers = fake.requests()[0].headers_sent_at().unwrap();
    assert!(headers <= pings[0].0);
}

/// The fake notes when a request's head came, before it reads the body, as
/// well as when it had the whole request. A client that sends its body late
/// shows the two apart.
#[tokio::test]
async fn a_request_is_stamped_when_its_head_comes_and_when_its_body_is_whole() {
    let (fake, a) = start_one().await;
    let address = fake.base_url().trim_start_matches("http://").to_owned();
    let body = json!({"model": "m"}).to_string();
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: {address}\r\nauthorization: Bearer {}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n",
        a.access_token,
        body.len()
    );
    let pause = Duration::from_millis(300);
    let mut tcp = TcpStream::connect(&address).await.unwrap();
    tcp.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(pause).await;
    tcp.write_all(body.as_bytes()).await.unwrap();
    let mut answer = [0; 12];
    tcp.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 200");

    let recorded = &fake.requests()[0];
    let apart = recorded.arrived_at() - recorded.head_arrived_at();
    assert!(apart >= pause - Duration::from_millis(50), "{apart:?}");
    assert!(recorded.head_arrived_at() <= recorded.arrived_at());
}

/// A test that sends more than it should keep takes the requests away. The
/// record then starts empty, and a reply held across the take stamps no
/// request of the new record when its headers go out.
#[tokio::test]
async fn taking_the_requests_empties_the_record_and_a_held_reply_stamps_nothing_after() {
    let (fake, a) = start_one().await;
    let message = || Send::messages(&a.access_token, json!({"model": "m"}));
    assert_eq!(send(&fake, message()).await.status, 200);
    let gate = Gate::new();
    fake.script(Rule::next(Reply::Text("held".to_owned())).held_by(&gate));
    let base_url = fake.base_url();
    let held = tokio::spawn(send_at(base_url, message()));
    tokio::time::timeout(Duration::from_secs(10), gate.wait_until_held(1))
        .await
        .unwrap();

    let taken = fake.take_requests();
    assert_eq!(taken.len(), 2);
    assert!(taken[0].headers_sent_at().is_some());
    assert_eq!(taken[1].headers_sent_at(), None);
    assert!(fake.requests().is_empty());

    for _ in 0..2 {
        assert_eq!(send(&fake, message()).await.status, 200);
    }
    let before = fake.requests();
    gate.open();
    let reply = tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("held"), "{}", reply.body);
    assert_eq!(fake.requests(), before);
    assert_eq!(fake.take_requests().len(), 2);
}
