//! Scriptable reply rules for [`FakeAnthropic`](crate::FakeAnthropic).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::account::{AccountId, Window};
use crate::gate::{Gate, Hold};
use crate::record::RecordedRequest;

/// Scripted response for a single `POST /v1/messages` request.
///
/// Replies that carry quota headers emit the account's current quota set via
/// [`FakeAnthropic::set_quota`](crate::FakeAnthropic::set_quota).
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Text completion, streamed as SSE when `stream: true` and JSON otherwise.
    Text(String),
    /// Tool call for `name` with `input`, streamed as SSE or JSON to match the request.
    ToolCall {
        /// Tool name as declared in the request's `tools` list.
        name: String,
        /// JSON input arguments passed to the tool.
        input: Value,
    },
    /// HTTP 429 marking `window` as spent and rejecting subsequent requests on it.
    ///
    /// Emits `rejected` for both `window` and the overall unified status along
    /// with `retry-after`. Also marks the account's `window` utilization as
    /// spent (`1.0`, or `1.01` for [`Window::FableWeekly`]) with `resets_at`.
    /// Subsequent covered requests receive the same refusal without consuming
    /// queued rules until the test updates the account's quota or the window
    /// resets. [`Window::FableWeekly`] covers Fable models only. The other
    /// windows cover all requests.
    WindowSpent {
        /// Quota window marked spent.
        window: Window,
        /// Value of the `retry-after` header in seconds.
        retry_after: u64,
        /// Window reset timestamp in seconds since the Unix epoch.
        resets_at: u64,
    },
    /// HTTP 429 for a per-minute rate limit while all quota windows remain `allowed`.
    RateLimited {
        /// Value of the `retry-after` header in seconds.
        retry_after: u64,
    },
    /// HTTP 429 carrying `x-should-retry: false` to refuse only this request.
    NotRetryable,
    /// HTTP 429 carrying `x-should-retry: true` with no `retry-after` or quota headers.
    HeaderlessRateLimit,
    /// HTTP 5xx error (`529` emits `overloaded_error`, all others emit `api_error`).
    ServerError {
        /// HTTP status code to return.
        status: u16,
    },
    /// HTTP 200 SSE stream terminating in an `error` event regardless of `stream`.
    StreamError {
        /// Error type reported in the SSE `error` event.
        error: ErrorType,
        /// Whether to emit `message_start` before the `error` event.
        after_message_start: bool,
    },
    /// HTTP 200 SSE stream that emits `message_start` and then stalls indefinitely.
    StallStream,
    /// HTTP 200 SSE stream that emits `message_start` and abruptly drops the TCP connection.
    CutStream,
    /// HTTP 200 SSE stream emitting 16 KiB text deltas indefinitely to test back-pressure.
    ///
    /// Bytes delivered to the connection are tracked in
    /// [`FakeAnthropic::streamed`](crate::FakeAnthropic::streamed).
    Endless,
    /// HTTP 200 SSE stream emitting timestamped `ping` events at a fixed interval.
    ///
    /// Emits `message_start`, then `count` `ping` events spaced `every` apart,
    /// followed by `message_delta` and `message_stop`. Each ping carries
    /// `sent_at_ns` relative to
    /// [`FakeAnthropic::started`](crate::FakeAnthropic::started) so benchmarks
    /// can measure per-chunk forwarding delay.
    ///
    /// ```
    /// use std::time::Duration;
    /// use tug_testkit::{Reply, Rule};
    ///
    /// let paced = Rule::next(Reply::Pings { count: 200, every: Duration::from_millis(10) });
    /// ```
    Pings {
        /// Number of `ping` events to emit.
        count: usize,
        /// Interval between consecutive `ping` events.
        every: Duration,
    },
    /// HTTP 200 reply streaming verbatim chunks with the account's quota headers.
    ///
    /// Sets `content-type: text/event-stream` when `content_type` is `true`, or
    /// omits `content-type` to simulate headerless SSE streams.
    Frames {
        /// Body chunks sent in order.
        frames: Vec<String>,
        /// Whether to attach `content-type: text/event-stream`.
        content_type: bool,
    },
    /// Custom HTTP status and raw `application/json` body with no quota headers.
    Json {
        /// HTTP status code to return.
        status: u16,
        /// Raw JSON response body.
        body: String,
    },
    /// Closes the TCP connection before writing any response bytes.
    Disconnect,
    /// One-shot HTTP 401 `authentication_error` for a revoked access token.
    ///
    /// To reject every request for an account until it refreshes, call
    /// [`FakeAnthropic::revoke_access_token`](crate::FakeAnthropic::revoke_access_token).
    Unauthorized,
    /// Account-level HTTP 403 or 400 refusal.
    Refused(Refusal),
}

impl Reply {
    /// Whether the reply names a message ID, in its JSON body or in its
    /// stream's `message_start`.
    pub(crate) fn names_message(&self) -> bool {
        match self {
            Reply::Text(_)
            | Reply::ToolCall { .. }
            | Reply::StallStream
            | Reply::CutStream
            | Reply::Endless
            | Reply::Pings { .. } => true,
            Reply::StreamError {
                after_message_start,
                ..
            } => *after_message_start,
            Reply::WindowSpent { .. }
            | Reply::RateLimited { .. }
            | Reply::NotRetryable
            | Reply::HeaderlessRateLimit
            | Reply::ServerError { .. }
            | Reply::Frames { .. }
            | Reply::Json { .. }
            | Reply::Disconnect
            | Reply::Unauthorized
            | Reply::Refused(_) => false,
        }
    }
}

/// Account-level HTTP 403 or 400 refusal payloads.
///
/// None of these responses carry quota headers. Coded variants populate
/// `error.details.error_code`, while the legacy variants match text messages
/// without an error code.
///
/// ```
/// use tug_testkit::{AccountId, Refusal, Reply, Rule};
///
/// let denied = Rule::for_account(&AccountId::new("a"), Reply::Refused(Refusal::EntitlementDenied));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// 403 `permission_error` "Request not allowed", with no code: a credential
    /// the API will not serve.
    NotAllowed,
    /// 403 `oauth_not_allowed_for_organization`: the organization does not
    /// admit OAuth.
    EntitlementDenied,
    /// 403 `oauth_scope_insufficient`: the token lacks `user:profile`.
    ScopeInsufficient,
    /// 403 `verification_required` with a `remediation_url` and no link in the
    /// message.
    VerificationHold,
    /// 403 `verification_required` with the link in the message.
    VerificationRequired,
    /// 403 `account_on_hold`.
    AccountOnHold,
    /// 403 `organization_on_hold`.
    OrganizationOnHold,
    /// 400 `organization_disabled`.
    OrganizationDisabled,
    /// 403 `restricted_regime_endpoint`.
    RestrictedRegimeEndpoint,
    /// 403 `ip_not_in_allowed_range`.
    IpNotInAllowedRange,
    /// 400 "This organization has been disabled." with no code: the older form.
    OrganizationDisabledWithoutCode,
    /// 400 "Identity verification is required to continue." with no code: the
    /// older form.
    VerificationRequiredWithoutCode,
}

/// Scripted error reply for `POST /v1/oauth/token` refresh requests.
///
/// Enqueue replies with
/// [`FakeAnthropic::script_token`](crate::FakeAnthropic::script_token). Tug
/// marks the account errored on [`TokenReply::Refused`], backs off refreshes on
/// [`TokenReply::RateLimited`], and leaves account state unchanged on
/// [`TokenReply::ServerError`].
///
/// ```
/// use tug_testkit::TokenReply;
///
/// let wait = TokenReply::RateLimited { retry_after: Some(120) };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenReply {
    /// HTTP 400 `invalid_grant` that permanently invalidates the current refresh token.
    ///
    /// Every subsequent refresh with that token fails with the same error until
    /// a new sign-in replaces the account's tokens.
    Refused,
    /// HTTP 429 rate-limit response with an optional `retry-after` header.
    RateLimited {
        /// Value of the `retry-after` header in seconds, or `None` to omit it.
        retry_after: Option<u64>,
    },
    /// HTTP 5xx server error response with an empty JSON object body.
    ServerError {
        /// HTTP status code to return.
        status: u16,
    },
}

/// Scripted error reply for `GET /api/oauth/profile` requests.
///
/// Enqueue replies with
/// [`FakeAnthropic::script_profile`](crate::FakeAnthropic::script_profile). Tug
/// treats neither status as invalidating the access token. Only HTTP 401 does,
/// which the fake emits automatically for unknown or revoked tokens.
///
/// ```
/// use tug_testkit::ProfileReply;
///
/// let blip = ProfileReply::ServerError { status: 503 };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileReply {
    /// HTTP 403 `{"error":{"message":"Request not allowed"}}`.
    Forbidden,
    /// HTTP 5xx server error response with an empty JSON object body `{}`.
    ServerError {
        /// HTTP status code to return.
        status: u16,
    },
}

/// The `error.type` of a failure reported inside a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorType {
    /// `overloaded_error`, the in-stream form of a 529.
    Overloaded,
    /// `api_error`, the in-stream form of a 500.
    Api,
    /// `rate_limit_error`.
    RateLimit,
    /// `invalid_request_error`, a fault of the request rather than the provider.
    InvalidRequest,
}

/// Which request a [`Rule`] answers.
#[derive(Clone)]
enum Matcher {
    Any,
    Account(AccountId),
    Model(String),
    Where(Arc<dyn Fn(&RecordedRequest) -> bool + Send + Sync>),
}

impl fmt::Debug for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Matcher::Any => f.write_str("Any"),
            Matcher::Account(id) => f.debug_tuple("Account").field(id).finish(),
            Matcher::Model(model) => f.debug_tuple("Model").field(model).finish(),
            Matcher::Where(_) => f.write_str("Where(..)"),
        }
    }
}

/// Where a [`Rule`]'s reply comes from: given when the rule is scripted, or
/// built from the request it answers.
#[derive(Clone)]
enum Source {
    Given(Reply),
    Built(Arc<dyn Fn(&RecordedRequest) -> Reply + Send + Sync>),
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Given(reply) => f.debug_tuple("Given").field(reply).finish(),
            Source::Built(_) => f.write_str("Built(..)"),
        }
    }
}

/// One-shot rule controlling how [`FakeAnthropic`](crate::FakeAnthropic) answers a matching `POST /v1/messages` request.
///
/// Rules are checked in FIFO order and the first matching rule is consumed.
/// Requests that match no rule receive a default `"ok"` text reply.
///
/// Built-in protocol checks run before any rule is consulted (and consume no
/// rule), in this order:
///
/// 1. An unknown access token returns HTTP 401.
/// 2. A revoked access token returns HTTP 401.
/// 3. A request covered by a spent quota window returns that window's 429 refusal.
/// 4. A thread `continue` whose previous message belongs to another or unknown
///    account returns HTTP 404 `thread_not_found`.
#[derive(Debug, Clone)]
pub struct Rule {
    matcher: Matcher,
    reply: Source,
    hold: Option<Hold>,
    pause: Option<Pause>,
    headers: Vec<(String, String)>,
    cut_after: Option<usize>,
}

/// A wait inside a reply's body: after its first `after` chunks, until the
/// gate opens.
#[derive(Debug, Clone)]
pub(crate) struct Pause {
    pub(crate) after: usize,
    pub(crate) gate: Gate,
}

/// What a rule adds to the reply it scripts: a wait inside its body, and
/// headers beside the reply's own.
#[derive(Debug, Default)]
pub(crate) struct Extras {
    pub(crate) pause: Option<Pause>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) cut_after: Option<usize>,
}

impl Rule {
    /// Answers the next request.
    pub fn next(reply: Reply) -> Rule {
        Rule::new(Matcher::Any, reply)
    }

    /// Answers the next request that carries `account`'s token.
    pub fn for_account(account: &AccountId, reply: Reply) -> Rule {
        Rule::new(Matcher::Account(account.clone()), reply)
    }

    /// Answers the next request whose body names exactly this `model`.
    pub fn for_model(model: &str, reply: Reply) -> Rule {
        Rule::new(Matcher::Model(model.to_owned()), reply)
    }

    fn new(matcher: Matcher, reply: Reply) -> Rule {
        Rule::with_source(matcher, Source::Given(reply))
    }

    fn with_source(matcher: Matcher, reply: Source) -> Rule {
        Rule {
            matcher,
            reply,
            hold: None,
            pause: None,
            headers: Vec::new(),
            cut_after: None,
        }
    }

    /// Sends the first `chunks` chunks of the reply's body, then waits at
    /// `gate` until the test opens it before the rest. A wait after the last
    /// chunk holds the body's end. The headers go out first, as for any
    /// reply.
    ///
    /// ```
    /// use tug_testkit::{Gate, Reply, Rule};
    ///
    /// let first_token = Gate::new();
    /// let slow = Rule::next(Reply::Frames {
    ///     frames: vec![": ping\n\n".to_owned(), "data: {}\n\n".to_owned()],
    ///     content_type: true,
    /// })
    /// .paused_after(1, &first_token);
    /// ```
    #[must_use]
    pub fn paused_after(mut self, chunks: usize, gate: &Gate) -> Rule {
        self.pause = Some(Pause {
            after: chunks,
            gate: gate.clone(),
        });
        self
    }

    /// Sends the first `chunks` chunks of the reply's body and then closes the
    /// connection inside it, with no last chunk: a body that breaks off, an
    /// error body included. The headers go out first, as for any reply.
    ///
    /// ```
    /// use tug_testkit::{Reply, Rule};
    ///
    /// let broken = Rule::next(Reply::Frames { frames: vec![": ping\n\n".to_owned()], content_type: true })
    ///     .cut_after(1);
    /// ```
    #[must_use]
    pub fn cut_after(mut self, chunks: usize) -> Rule {
        self.cut_after = Some(chunks);
        self
    }

    /// Adds a header to the reply, after the reply's own, as an upstream that
    /// sends one more would.
    ///
    /// ```
    /// use tug_testkit::{Reply, Rule};
    ///
    /// let tagged = Rule::next(Reply::Text("ok".to_owned())).with_header("request-id", "req_1");
    /// ```
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Rule {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sends the reply's headers `pause` after the request arrived. The fake
    /// still decides the reply when the request arrives. It replaces a gate
    /// set with [`Rule::held_by`].
    ///
    /// ```
    /// use std::time::Duration;
    /// use tug_testkit::{Reply, Rule};
    ///
    /// let slow = Rule::next(Reply::Text("ok".to_owned())).delayed(Duration::from_secs(2));
    /// ```
    #[must_use]
    pub fn delayed(mut self, pause: Duration) -> Rule {
        self.hold = Some(Hold::Delay(pause));
        self
    }

    /// Holds the reply's headers at `gate` until the test opens it. The fake
    /// still decides the reply when the request arrives. It replaces a delay
    /// set with [`Rule::delayed`].
    ///
    /// ```
    /// use tug_testkit::{Gate, Reply, Rule};
    ///
    /// let gate = Gate::new();
    /// let held = Rule::next(Reply::Text("ok".to_owned())).held_by(&gate);
    /// ```
    #[must_use]
    pub fn held_by(mut self, gate: &Gate) -> Rule {
        self.hold = Some(Hold::Gate(gate.clone()));
        self
    }

    /// Answers the next request for which `test` returns true. The request
    /// passed to `test` already says which account it was sent for.
    ///
    /// `test` runs while the fake holds its own state, so it must not call
    /// the fake: that would wait forever.
    pub fn matching(
        test: impl Fn(&RecordedRequest) -> bool + Send + Sync + 'static,
        reply: Reply,
    ) -> Rule {
        Rule::new(Matcher::Where(Arc::new(test)), reply)
    }

    /// Answers the next request for which `test` returns true with the reply
    /// `build` makes from that request: a reply that depends on what the
    /// request offers, such as a call of a tool that only the request names.
    ///
    /// Both run while the fake holds its own state, so neither may call the
    /// fake.
    ///
    /// ```
    /// use tug_testkit::{Reply, Rule};
    ///
    /// let first_tool = Rule::built_from(
    ///     |request| request.json().is_some_and(|body| body["tools"].is_array()),
    ///     |request| {
    ///         let body = request.json().unwrap_or_default();
    ///         let name = body["tools"][0]["name"].as_str().unwrap_or("none").to_owned();
    ///         Reply::ToolCall { name, input: serde_json::json!({}) }
    ///     },
    /// );
    /// ```
    pub fn built_from(
        test: impl Fn(&RecordedRequest) -> bool + Send + Sync + 'static,
        build: impl Fn(&RecordedRequest) -> Reply + Send + Sync + 'static,
    ) -> Rule {
        Rule::with_source(
            Matcher::Where(Arc::new(test)),
            Source::Built(Arc::new(build)),
        )
    }

    pub(crate) fn matches(&self, request: &RecordedRequest) -> bool {
        match &self.matcher {
            Matcher::Any => true,
            Matcher::Account(id) => request.account.as_ref() == Some(id),
            Matcher::Model(model) => request.model() == Some(model.as_str()),
            Matcher::Where(test) => test(request),
        }
    }

    /// The reply for `request`, which the rule matched, what holds its
    /// headers, and what it adds to them and to its body.
    pub(crate) fn into_parts(self, request: &RecordedRequest) -> (Reply, Option<Hold>, Extras) {
        let extras = Extras {
            pause: self.pause,
            headers: self.headers,
            cut_after: self.cut_after,
        };
        let reply = match self.reply {
            Source::Given(reply) => reply,
            Source::Built(build) => build(request),
        };
        (reply, self.hold, extras)
    }
}
