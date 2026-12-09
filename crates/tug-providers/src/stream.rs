//! Incremental reply and SSE stream scanning for usage, message IDs, and
//! in-band stream failures.
//!
//! Callers feed each chunk to [`StreamScanner`] as they relay it without
//! buffering the full body. The scanner holds at most one bounded partial SSE
//! line (or a few bounded top-level JSON fields for non-streaming replies) and
//! inspects the stream head to decide whether an early provider failure should
//! hop to another account.

mod reply;

use std::fmt;
use std::ops::Range;
use std::time::Duration;

use tug_domain::MessageId;

use crate::json::{self, Kind};

/// The most of a stream's head the check holds before letting it through
/// undecided.
pub(crate) const HEAD_BYTES: usize = 256 * 1024;

/// The longest the check holds a stream's head back. A slow first token is not
/// a failure. The wait is the caller's: this crate reads no clock.
pub const HEAD_WAIT: Duration = Duration::from_secs(10);

/// Maximum partial SSE line length buffered while awaiting a newline (1 MiB).
///
/// Bounding partial lines prevents a stream without newlines from growing
/// memory without limit. Measured in bytes.
const MAX_LINE: usize = 1 << 20;

/// An event line starts with this, the space included.
const DATA_PREFIX: &[u8] = b"data: ";

/// A failure a stream reports in an `error` or `response.failed` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamFailure {
    /// `overloaded_error`: Anthropic's 529 reported inside an open stream.
    Overloaded,
    /// `server_is_overloaded`: Responses API's "selected model is at capacity".
    ServerIsOverloaded,
    /// `server_error`: Responses API's own 5xx reported in-band.
    ServerError,
    /// `rate_limit_exceeded`: Responses API's throttle after 200.
    RateLimitExceeded,
    /// `api_error`: Anthropic's 500 inside a stream.
    ApiError,
    /// `timeout_error`: Anthropic's 504 inside a stream.
    Timeout,
    /// `rate_limit_error`: Anthropic's 429 inside a stream.
    RateLimit,
    /// Any other code, which is about the request.
    Other,
}

/// The codes Anthropic and Responses API streams can report, with their
/// meaning.
const FAILURE_CODES: [(&str, StreamFailure); 7] = [
    ("overloaded_error", StreamFailure::Overloaded),
    ("server_is_overloaded", StreamFailure::ServerIsOverloaded),
    ("server_error", StreamFailure::ServerError),
    ("rate_limit_exceeded", StreamFailure::RateLimitExceeded),
    ("api_error", StreamFailure::ApiError),
    ("timeout_error", StreamFailure::Timeout),
    ("rate_limit_error", StreamFailure::RateLimit),
];

/// Anthropic's four stream failure codes.
const ANTHROPIC_FAILURE_CODES: [(&str, StreamFailure); 4] = [
    ("overloaded_error", StreamFailure::Overloaded),
    ("api_error", StreamFailure::ApiError),
    ("timeout_error", StreamFailure::Timeout),
    ("rate_limit_error", StreamFailure::RateLimit),
];

/// Lifecycle events a Responses stream emits before committing any output.
///
/// The head peek stays undecided while only these events arrive.
const SSE_UNCOMMITTED_EVENTS: [&str; 3] = [
    "response.created",
    "response.queued",
    "response.in_progress",
];

impl StreamFailure {
    pub(crate) fn from_code(code: &str, codex: bool) -> StreamFailure {
        let table = if codex {
            &FAILURE_CODES[..]
        } else {
            &ANTHROPIC_FAILURE_CODES[..]
        };
        table
            .iter()
            .find(|(name, _)| *name == code)
            .map_or(StreamFailure::Other, |&(_, failure)| failure)
    }

    /// Whether the failure names the provider rather than the request, so a
    /// stream whose head reports it takes one hop to another account.
    #[must_use]
    pub fn hops(self) -> bool {
        match self {
            StreamFailure::Overloaded
            | StreamFailure::ServerIsOverloaded
            | StreamFailure::ServerError
            | StreamFailure::RateLimitExceeded => true,
            StreamFailure::ApiError
            | StreamFailure::Timeout
            | StreamFailure::RateLimit
            | StreamFailure::Other => false,
        }
    }
}

/// What the head of a stream decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Head {
    /// Relay the stream: its first event is not a failure that hops, or
    /// 256 KiB of it came with no event.
    Relay,
    /// Its first event reports a failure that hops: drop the stream and send
    /// the request once to another account.
    Failed(StreamFailure),
}

/// Billing service tier reported inside a Messages API `usage` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceTier {
    /// Standard on-demand billing tier (`"standard"`).
    Standard,
    /// Batch API discounted tier (`"batch"`).
    Batch,
    /// Priority capacity tier (`"priority"`).
    Priority,
    /// Any unrecognized service tier value.
    Other,
}

/// Serving speed reported inside a Messages API `usage` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Speed {
    /// Standard serving speed (`"standard"`).
    Standard,
    /// Fast serving speed (`"fast"`).
    Fast,
    /// Any unrecognized speed value.
    Other,
}

/// Inference geography reported inside a Messages API `usage` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InferenceGeo {
    /// Global routing (`"global"`).
    Global,
    /// US-only inference routing (`"us"`).
    Us,
    /// Any unrecognized geography value.
    Other,
}

/// Token counts and pricing metadata a reply reported. An absent count reads as 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_creation: Option<u64>,
    cache_creation_5m: Option<u64>,
    cache_creation_1h: Option<u64>,
    web_search_requests: Option<u64>,
    service_tier: Option<ServiceTier>,
    speed: Option<Speed>,
    inference_geo: Option<InferenceGeo>,
}

impl Usage {
    /// Input tokens that were not read from the cache: `input_tokens`.
    #[must_use]
    pub fn input(&self) -> u64 {
        self.input.unwrap_or(0)
    }

    /// Output tokens: `output_tokens`.
    #[must_use]
    pub fn output(&self) -> u64 {
        self.output.unwrap_or(0)
    }

    /// Input tokens read from the cache: `cache_read_input_tokens`.
    #[must_use]
    pub fn cache_read(&self) -> u64 {
        self.cache_read.unwrap_or(0)
    }

    /// Input tokens written to the cache: `cache_creation_input_tokens`.
    #[must_use]
    pub fn cache_creation(&self) -> u64 {
        self.cache_creation.unwrap_or(0)
    }

    /// 5-minute ephemeral cache-write tokens from `usage.cache_creation.ephemeral_5m_input_tokens`.
    #[must_use]
    pub fn cache_creation_5m(&self) -> u64 {
        self.cache_creation_5m.unwrap_or(0)
    }

    /// 1-hour ephemeral cache-write tokens from `usage.cache_creation.ephemeral_1h_input_tokens`.
    #[must_use]
    pub fn cache_creation_1h(&self) -> u64 {
        self.cache_creation_1h.unwrap_or(0)
    }

    /// Web search requests billed in `usage.server_tool_use.web_search_requests`.
    #[must_use]
    pub fn web_search_requests(&self) -> u64 {
        self.web_search_requests.unwrap_or(0)
    }

    /// Reported `usage.service_tier`, if any.
    #[must_use]
    pub fn service_tier(&self) -> Option<ServiceTier> {
        self.service_tier
    }

    /// Reported `usage.speed`, if any.
    #[must_use]
    pub fn speed(&self) -> Option<Speed> {
        self.speed
    }

    /// Reported `usage.inference_geo`, if any.
    #[must_use]
    pub fn inference_geo(&self) -> Option<InferenceGeo> {
        self.inference_geo
    }

    /// Overlays the fields present in the JSON `usage` object onto `self`,
    /// replacing earlier values field by field because `message_delta` counts
    /// are cumulative. Returns `true` if at least one field was present.
    fn overlay(&mut self, bytes: &[u8], usage: &Range<usize>) -> bool {
        let mut named = false;
        for (name, value) in json::members(bytes, usage) {
            named = true;
            match json::text(bytes, &name).as_deref() {
                Some("input_tokens") => self.input = json::whole_number(bytes, &value),
                Some("output_tokens") => self.output = json::whole_number(bytes, &value),
                Some("cache_read_input_tokens") => {
                    self.cache_read = json::whole_number(bytes, &value);
                }
                Some("cache_creation_input_tokens") => {
                    self.cache_creation = json::whole_number(bytes, &value);
                }
                Some("cache_creation") => self.overlay_cache_creation(bytes, &value),
                Some("server_tool_use") => self.overlay_server_tool_use(bytes, &value),
                Some("service_tier") => {
                    self.service_tier = json::text(bytes, &value).map(|s| match s.as_ref() {
                        "standard" => ServiceTier::Standard,
                        "batch" => ServiceTier::Batch,
                        "priority" => ServiceTier::Priority,
                        _ => ServiceTier::Other,
                    });
                }
                Some("speed") => {
                    self.speed = json::text(bytes, &value).map(|s| match s.as_ref() {
                        "standard" => Speed::Standard,
                        "fast" => Speed::Fast,
                        _ => Speed::Other,
                    });
                }
                Some("inference_geo") => {
                    self.inference_geo = json::text(bytes, &value).map(|s| match s.as_ref() {
                        "global" => InferenceGeo::Global,
                        "us" => InferenceGeo::Us,
                        _ => InferenceGeo::Other,
                    });
                }
                Some(_) | None => {}
            }
        }
        named
    }

    fn overlay_cache_creation(&mut self, bytes: &[u8], value: &Range<usize>) {
        if json::kind(bytes, value) != Kind::Object {
            self.cache_creation_5m = None;
            self.cache_creation_1h = None;
            return;
        }
        let mut five_m = None;
        let mut one_h = None;
        for (k, v) in json::members(bytes, value) {
            match json::text(bytes, &k).as_deref() {
                Some("ephemeral_5m_input_tokens") => five_m = json::whole_number(bytes, &v),
                Some("ephemeral_1h_input_tokens") => one_h = json::whole_number(bytes, &v),
                Some(_) | None => {}
            }
        }
        self.cache_creation_5m = five_m;
        self.cache_creation_1h = one_h;
    }

    fn overlay_server_tool_use(&mut self, bytes: &[u8], value: &Range<usize>) {
        if json::kind(bytes, value) != Kind::Object {
            self.web_search_requests = None;
            return;
        }
        self.web_search_requests = json::member(bytes, value, "web_search_requests")
            .and_then(|v| json::whole_number(bytes, &v));
    }

    /// Reads an OpenAI Responses API `usage` object into Anthropic's disjoint
    /// shape: subtracts `min(cached_tokens, input_tokens)` into `cache_read`,
    /// leaves `reasoning_tokens` unadded (subset of `output_tokens`), and
    /// returns `None` when both input and output are 0.
    pub(super) fn from_responses(bytes: &[u8], usage: &Range<usize>) -> Option<Usage> {
        if json::kind(bytes, usage) != Kind::Object {
            return None;
        }
        let mut prompt = 0_u64;
        let mut output = 0_u64;
        let mut cached = 0_u64;
        for (name, value) in json::members(bytes, usage) {
            match json::text(bytes, &name).as_deref() {
                Some("input_tokens") => prompt = positive_count(bytes, &value),
                Some("output_tokens") => output = positive_count(bytes, &value),
                Some("input_tokens_details") if json::kind(bytes, &value) == Kind::Object => {
                    if let Some(c) = json::member(bytes, &value, "cached_tokens") {
                        cached = positive_count(bytes, &c);
                    }
                }
                Some(_) | None => {}
            }
        }
        Self::from_codex_counts(Some(prompt), Some(output), cached)
    }

    /// Builds a disjoint [`Usage`] from OpenAI Responses API token counts,
    /// subtracting `min(cached, input)` into `cache_read` and returning `None`
    /// when both input and output are 0.
    pub(crate) fn from_codex_counts(
        total_input: Option<u64>,
        output: Option<u64>,
        cached: u64,
    ) -> Option<Usage> {
        let prompt = total_input.unwrap_or(0);
        let output = output.unwrap_or(0);
        if prompt == 0 && output == 0 {
            return None;
        }
        let cached = cached.min(prompt);
        Some(Usage {
            input: Some(prompt - cached),
            output: Some(output),
            cache_read: Some(cached),
            ..Usage::default()
        })
    }
}

/// A JSON number as a non-negative truncated integer: non-numbers, negatives,
/// zero, and non-finite values read as 0.
fn positive_count(bytes: &[u8], range: &Range<usize>) -> u64 {
    if json::kind(bytes, range) != Kind::Scalar {
        return 0;
    }
    let Some(raw) = bytes
        .get(range.clone())
        .and_then(|s| std::str::from_utf8(s).ok())
    else {
        return 0;
    };
    let Ok(val) = raw.parse::<f64>() else {
        return 0;
    };
    if val.is_finite() && val > 0.0 {
        val.trunc() as u64
    } else {
        0
    }
}

/// Reads a reply as it passes. Make one with [`StreamScanner::events`] for
/// an event stream or [`StreamScanner::json`] for any other reply, feed it
/// every chunk in order, and call [`StreamScanner::finish`] at the end, also
/// when the reply was cut short: usage reported up to then still counts.
///
/// ```
/// use tug_providers::{Head, StreamScanner};
///
/// let mut scanner = StreamScanner::events();
/// let head = scanner.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5}}}\n\n");
/// assert_eq!(head, Some(Head::Relay));
/// scanner.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n");
/// scanner.finish();
/// let usage = scanner.usage().unwrap();
/// assert_eq!((usage.input(), usage.output()), (5, 9));
/// assert_eq!(scanner.message().map(|id| id.as_str()), Some("msg_1"));
/// ```
///
/// Its `Debug` shows what it has learned and the length of the partial line
/// it holds, never the line, which is reply text.
pub struct StreamScanner {
    shape: Shape,
    facts: Facts,
}

impl fmt::Debug for StreamScanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (shape, partial_line) = match &self.shape {
            Shape::Events(lines) => ("events", lines.carry.len()),
            Shape::Json(_) => ("json", 0),
        };
        f.debug_struct("StreamScanner")
            .field("shape", &shape)
            .field("partial_line", &partial_line)
            .field("head", &self.facts.head)
            .field("usage", &self.usage())
            .field("message", &self.facts.message)
            .field("failure", &self.facts.failure)
            .finish()
    }
}

#[derive(Debug)]
enum Shape {
    Events(Lines),
    Json(reply::Walk),
}

/// Incremental SSE line splitter with bounded partial-line buffering.
#[derive(Debug, Default)]
struct Lines {
    /// The partial line awaiting its newline. Reused, so it grows to the
    /// longest line split across chunks and no further.
    carry: Vec<u8>,
    /// Inside a line already over [`MAX_LINE`].
    dropping: bool,
}

/// Which wire dialect a [`StreamScanner`] parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Dialect {
    #[default]
    Anthropic,
    Codex,
}

/// What the scanner has learned.
#[derive(Debug)]
struct Facts {
    dialect: Dialect,
    head: Option<Head>,
    held: usize,
    usage: Usage,
    usage_seen: bool,
    responses_settled: bool,
    completed: bool,
    message: Option<MessageId>,
    failure: Option<StreamFailure>,
}

impl StreamScanner {
    /// A scanner for an Anthropic event stream.
    #[must_use]
    pub fn events() -> StreamScanner {
        StreamScanner::with(Shape::Events(Lines::default()), Dialect::Anthropic)
    }

    /// A scanner for an Anthropic reply that is not an event stream: a JSON
    /// message, an error, a `count_tokens` answer.
    #[must_use]
    pub fn json() -> StreamScanner {
        StreamScanner::with(
            Shape::Json(reply::Walk::new(Dialect::Anthropic)),
            Dialect::Anthropic,
        )
    }

    /// A scanner for a Codex Responses API event stream.
    #[must_use]
    pub fn codex_events() -> StreamScanner {
        StreamScanner::with(Shape::Events(Lines::default()), Dialect::Codex)
    }

    /// A scanner for a non-streaming Codex Responses API JSON reply.
    #[must_use]
    pub fn codex_json() -> StreamScanner {
        StreamScanner::with(
            Shape::Json(reply::Walk::new(Dialect::Codex)),
            Dialect::Codex,
        )
    }

    fn with(shape: Shape, dialect: Dialect) -> StreamScanner {
        StreamScanner {
            shape,
            facts: Facts {
                dialect,
                head: None,
                held: 0,
                usage: Usage::default(),
                usage_seen: false,
                responses_settled: false,
                completed: false,
                message: None,
                failure: None,
            },
        }
    }

    /// Reads `chunk`. Returns the head's verdict with the chunk that makes it
    /// and `None` before and after: an event stream's first event decides it,
    /// or 256 KiB of the stream with no event do. A JSON reply has no head to
    /// check.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<Head> {
        let lines = match &mut self.shape {
            Shape::Json(walk) => {
                walk.feed(chunk);
                return None;
            }
            Shape::Events(lines) => lines,
        };
        let open = self.facts.head.is_none();
        lines.feed(chunk, &mut self.facts);
        if !open {
            return None;
        }
        self.facts.held += chunk.len();
        if self.facts.head.is_none() && self.facts.held >= HEAD_BYTES {
            self.facts.head = Some(Head::Relay);
        }
        self.facts.head
    }

    /// Reads what is left: a last line with no newline, or the end of a JSON
    /// reply.
    pub fn finish(&mut self) {
        match &mut self.shape {
            Shape::Events(lines) => lines.finish(&mut self.facts),
            Shape::Json(walk) => {
                let read = walk.finish();
                if let Some(usage) = read.usage {
                    self.facts.usage = usage;
                    self.facts.usage_seen = true;
                }
                if read.message.is_some() {
                    self.facts.message = read.message;
                }
            }
        }
    }

    /// The usage the reply reported, once a report named any field: for a
    /// stream, `message_start`'s overlaid by each `message_delta`'s, and for a
    /// JSON reply its `usage`. `None` for a reply that reported none, which is
    /// no observation at all.
    #[must_use]
    pub fn usage(&self) -> Option<Usage> {
        self.facts.usage_seen.then_some(self.facts.usage)
    }

    /// The message the reply is, which a thread `continue` names later:
    /// `message_start`'s `message.id`, or a JSON reply's `id` when its `type`
    /// is `message`.
    #[must_use]
    pub fn message(&self) -> Option<&MessageId> {
        self.facts.message.as_ref()
    }

    /// The first failure the stream reported, wherever it came. A stream that
    /// reports a provider failure delivered nothing, even relayed whole.
    #[must_use]
    pub fn failure(&self) -> Option<StreamFailure> {
        self.facts.failure
    }

    /// The head's verdict, once made.
    #[must_use]
    pub fn head(&self) -> Option<Head> {
        self.facts.head
    }

    /// Returns whether the stream delivered a terminal completion envelope
    /// (`message_stop` for Anthropic SSE, or `response.completed`,
    /// `response.incomplete`, or `response.failed` for Responses SSE).
    ///
    /// When `true`, a client closing the stream immediately afterward counts as
    /// completed rather than aborted (`499`).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.facts.completed
    }
}

impl Lines {
    fn feed(&mut self, chunk: &[u8], facts: &mut Facts) {
        let mut rest = chunk;
        while let Some(at) = memchr::memchr(b'\n', rest) {
            let line = rest.get(..at).unwrap_or_default();
            // A whole line over the bound is skipped, as one that outgrew it
            // while it came is.
            if !self.dropping && self.carry.len() + line.len() <= MAX_LINE {
                if self.carry.is_empty() {
                    facts.line(line);
                } else {
                    self.keep(line);
                    facts.line(&self.carry);
                }
            }
            self.carry.clear();
            self.dropping = false;
            rest = rest.get(at + 1..).unwrap_or_default();
        }
        if self.dropping {
            return;
        }
        if self.carry.len() + rest.len() > MAX_LINE {
            self.carry.clear();
            self.dropping = true;
        } else {
            self.keep(rest);
        }
    }

    /// Adds `bytes` to the partial line, growing it by no more than they
    /// need, so it never holds more than [`MAX_LINE`].
    fn keep(&mut self, bytes: &[u8]) {
        self.carry.reserve_exact(bytes.len());
        self.carry.extend_from_slice(bytes);
    }

    fn finish(&mut self, facts: &mut Facts) {
        let blank = self.carry.iter().all(u8::is_ascii_whitespace);
        if !self.dropping && !blank {
            facts.line(&self.carry);
        }
        self.carry.clear();
        self.dropping = false;
    }
}

impl Facts {
    /// Processes one complete SSE line for usage, message ID, completion, and
    /// head-peek failure status.
    fn line(&mut self, line: &[u8]) {
        let Some(data) = line.strip_prefix(DATA_PREFIX) else {
            return;
        };
        let event = json::root(data);
        let kind = (json::kind(data, &event) == Kind::Object)
            .then(|| json::member(data, &event, "type"))
            .flatten()
            .and_then(|kind| json::text(data, &kind));
        match self.dialect {
            Dialect::Anthropic => self.anthropic_event(data, &event, kind.as_deref()),
            Dialect::Codex => self.codex_event(data, &event, kind.as_deref()),
        }
    }

    fn anthropic_event(&mut self, data: &[u8], event: &Range<usize>, kind: Option<&str>) {
        match kind {
            Some("error") if json::is_valid(data) => self.error(data, event, false),
            Some("message_start") if json::is_valid(data) => self.message_start(data, event),
            Some("message_delta") if json::is_valid(data) => {
                self.usage(data, json::member(data, event, "usage"));
            }
            Some("message_stop") if json::is_valid(data) => {
                self.completed = true;
            }
            Some(_) | None => {}
        }
        // Any line decides the head; only a hopping failure as the first event
        // hops.
        self.head.get_or_insert(Head::Relay);
    }

    fn codex_event(&mut self, data: &[u8], event: &Range<usize>, kind: Option<&str>) {
        let Some(kind) = kind else {
            self.head.get_or_insert(Head::Relay);
            return;
        };
        if SSE_UNCOMMITTED_EVENTS.contains(&kind) && json::is_valid(data) {
            // Lifecycle envelopes leave the stream undecided until the first
            // output delta or failure arrives.
            return;
        }
        match kind {
            "error" if json::is_valid(data) => self.error(data, event, true),
            "response.failed" if json::is_valid(data) => {
                self.completed = true;
                self.error(data, event, true);
                self.responses_usage(data, event);
            }
            "response.completed" | "response.incomplete" if json::is_valid(data) => {
                self.completed = true;
                self.responses_usage(data, event);
            }
            _ => {}
        }
        self.head.get_or_insert(Head::Relay);
    }

    fn error(&mut self, data: &[u8], event: &Range<usize>, codex: bool) {
        let code = if codex {
            codex_failure_code(data, event)
        } else {
            failure_code(data, event)
        };
        let failure = code
            .as_deref()
            .map_or(StreamFailure::Other, |c| StreamFailure::from_code(c, codex));
        if self.head.is_none() {
            self.head = Some(if failure.hops() {
                Head::Failed(failure)
            } else {
                Head::Relay
            });
        }
        self.failure.get_or_insert(failure);
    }

    fn responses_usage(&mut self, data: &[u8], event: &Range<usize>) {
        if self.responses_settled {
            return;
        }
        let Some(response) =
            json::member(data, event, "response").filter(|r| json::kind(data, r) == Kind::Object)
        else {
            return;
        };
        let Some(usage_obj) = json::member(data, &response, "usage") else {
            return;
        };
        if let Some(usage) = Usage::from_responses(data, &usage_obj) {
            self.responses_settled = true;
            self.usage = usage;
            self.usage_seen = true;
        }
    }

    fn message_start(&mut self, data: &[u8], event: &Range<usize>) {
        let Some(message) = json::member(data, event, "message") else {
            return;
        };
        if json::kind(data, &message) != Kind::Object {
            return;
        }
        let id = json::member(data, &message, "id").and_then(|id| json::text(data, &id));
        if let Some(id) = id.and_then(|id| MessageId::try_from(id.as_ref()).ok()) {
            self.message = Some(id);
        }
        self.usage(data, json::member(data, &message, "usage"));
    }

    fn usage(&mut self, data: &[u8], usage: Option<Range<usize>>) {
        if let Some(usage) = usage.filter(|usage| json::kind(data, usage) == Kind::Object) {
            self.usage_seen |= self.usage.overlay(data, &usage);
        }
    }
}

/// The failure code an Anthropic `error` event names in `error.type`.
fn failure_code<'d>(data: &'d [u8], event: &Range<usize>) -> Option<std::borrow::Cow<'d, str>> {
    let error = json::member(data, event, "error")?;
    if json::kind(data, &error) != Kind::Object {
        return None;
    }
    json::text(data, &json::member(data, &error, "type")?)
}

/// The failure code a Responses API `response.failed` or `error` event names:
/// `response.error.code ?? error.code ?? code ?? error.type`.
fn codex_failure_code<'d>(
    data: &'d [u8],
    event: &Range<usize>,
) -> Option<std::borrow::Cow<'d, str>> {
    if let Some(resp) =
        json::member(data, event, "response").filter(|r| json::kind(data, r) == Kind::Object)
        && let Some(err) =
            json::member(data, &resp, "error").filter(|e| json::kind(data, e) == Kind::Object)
        && let Some(code) = json::member(data, &err, "code")
        && let Some(text) = json::text(data, &code)
    {
        return Some(text);
    }
    if let Some(err) =
        json::member(data, event, "error").filter(|e| json::kind(data, e) == Kind::Object)
        && let Some(code) = json::member(data, &err, "code")
        && let Some(text) = json::text(data, &code)
    {
        return Some(text);
    }
    if let Some(code) = json::member(data, event, "code")
        && let Some(text) = json::text(data, &code)
    {
        return Some(text);
    }
    failure_code(data, event)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// The frames of fixtures/anthropic/stream-events.json, each written as
    /// `event: <type>\ndata: <data>\n\n`.
    fn frames(names: &[&str]) -> Vec<u8> {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/stream-events.json"
        ))
        .unwrap();
        let mut events: Vec<&Value> = fixture["standard"].as_array().unwrap().iter().collect();
        events.extend(fixture["extra"]["events"].as_array().unwrap());
        let mut stream = Vec::new();
        for name in names {
            let event = events.iter().find(|event| event["name"] == *name).unwrap();
            let data = event["data"].as_str().unwrap();
            let kind: Value = serde_json::from_str(data).unwrap();
            stream.extend(
                format!(
                    "event: {}\ndata: {data}\n\n",
                    kind["type"].as_str().unwrap()
                )
                .bytes(),
            );
        }
        stream
    }

    fn scan_split(stream: &[u8], at: usize) -> StreamScanner {
        let mut scanner = StreamScanner::events();
        let (first, second) = stream.split_at(at);
        scanner.feed(first);
        scanner.feed(second);
        scanner.finish();
        scanner
    }

    #[test]
    fn a_turn_reads_the_same_whatever_the_chunk_boundary() {
        let stream = frames(&[
            "message_start",
            "text block start",
            "text delta",
            "tool_use block start",
            "tool input delta",
            "block stop",
            "message_delta for a tool call",
            "message_stop",
        ]);
        for at in 0..=stream.len() {
            let scanner = scan_split(&stream, at);
            let usage = scanner.usage().unwrap();
            assert_eq!((usage.input(), usage.output()), (5, 1), "split at {at}");
            assert_eq!(
                scanner.message().map(MessageId::as_str),
                Some("msg_1"),
                "split at {at}"
            );
            assert_eq!(scanner.head(), Some(Head::Relay), "split at {at}");
            assert_eq!(scanner.failure(), None, "split at {at}");
        }
        let mut bytewise = StreamScanner::events();
        for byte in &stream {
            bytewise.feed(std::slice::from_ref(byte));
        }
        bytewise.finish();
        assert_eq!(bytewise.usage(), scan_split(&stream, 0).usage());
    }

    #[test]
    fn an_overload_as_the_first_event_hops_and_after_output_does_not() {
        // "an Anthropic overloaded_error as the first event hops once" and "a
        // failure after output is relayed untouched".
        let overloaded = frames(&["overload inside a stream"]);
        for at in 0..=overloaded.len() {
            let mut scanner = StreamScanner::events();
            let (first, second) = overloaded.split_at(at);
            let verdicts: Vec<Option<Head>> = vec![scanner.feed(first), scanner.feed(second)];
            assert_eq!(
                verdicts.into_iter().flatten().collect::<Vec<_>>(),
                [Head::Failed(StreamFailure::Overloaded)],
                "split at {at}"
            );
        }
        let late = scan_split(
            &frames(&["message_start", "text delta", "overload inside a stream"]),
            7,
        );
        assert_eq!(late.head(), Some(Head::Relay));
        assert_eq!(late.failure(), Some(StreamFailure::Overloaded));
    }

    #[test]
    fn a_request_fault_or_other_failure_is_relayed_and_still_counted() {
        let api = scan_split(&frames(&["other failure inside a stream"]), 3);
        assert_eq!(api.head(), Some(Head::Relay));
        assert_eq!(api.failure(), Some(StreamFailure::ApiError));
        let fault = scan_split(
            br#"data: {"type":"error","error":{"type":"invalid_request_error"}}"#,
            0,
        );
        assert_eq!(fault.head(), Some(Head::Relay));
        assert_eq!(fault.failure(), Some(StreamFailure::Other));
    }

    #[test]
    fn the_code_is_a_string_error_type_and_a_broken_line_reports_nothing() {
        // The code is `error.type`, and must be a string. A Responses API
        // spelling such as `error.code` is Codex's.
        let numeric = scan_split(br#"data: {"type":"error","error":{"type":5}}"#, 0);
        assert_eq!(numeric.head(), Some(Head::Relay));
        assert_eq!(numeric.failure(), Some(StreamFailure::Other));
        let codex = scan_split(
            br#"data: {"type":"error","error":{"code":"overloaded_error","type":"server_error"}}"#,
            0,
        );
        assert_eq!(codex.head(), Some(Head::Relay));
        // A line that is not JSON decides the head whatever its `type`.
        let broken = scan_split(
            br#"data: {"type":"error","error":{"type":"overloaded_error"}"#,
            0,
        );
        assert_eq!(broken.head(), Some(Head::Relay));
        assert_eq!(broken.failure(), None);
    }

    #[test]
    fn the_head_is_let_through_at_the_byte_budget() {
        // "a stream past the byte budget is released untouched": comments and
        // pings before any event.
        let mut scanner = StreamScanner::events();
        let comment = vec![b':'; 64 * 1024];
        for chunk in 0..3 {
            assert_eq!(scanner.feed(&comment), None, "chunk {chunk}");
        }
        assert_eq!(scanner.feed(&comment), Some(Head::Relay));
        assert_eq!(scanner.feed(b"\n"), None);
    }

    #[test]
    fn lines_that_are_not_events_decide_as_the_peek_decides() {
        let comment = scan_split(b": keep-alive\nevent: ping\n", 3);
        assert_eq!(comment.head(), None);
        let garbage = scan_split(b"data: {not json\n", 3);
        assert_eq!(garbage.head(), Some(Head::Relay));
        let ping = scan_split(b"data: {\"type\":\"ping\"}\n", 3);
        assert_eq!(ping.head(), Some(Head::Relay));
        assert_eq!(ping.usage(), None);
    }

    #[test]
    fn usage_supersedes_field_by_field_and_survives_a_cut() {
        let start = br#"data: {"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":4000,"cache_creation_input_tokens":300,"output_tokens":2}}}"#;
        let delta = br#"data: {"type":"message_delta","usage":{"output_tokens":500}}"#;
        let repeat = br#"data: {"type":"message_delta","usage":{"input_tokens":12,"cache_read_input_tokens":4000,"cache_creation_input_tokens":300,"output_tokens":500}}"#;
        for second in [&delta[..], &repeat[..]] {
            let mut scanner = StreamScanner::events();
            scanner.feed(start);
            scanner.feed(b"\n");
            scanner.feed(second);
            scanner.finish();
            let usage = scanner.usage().unwrap();
            assert_eq!(
                (
                    usage.input(),
                    usage.cache_read(),
                    usage.cache_creation(),
                    usage.output()
                ),
                (12, 4000, 300, 500)
            );
        }
        let cut = scan_split(start, start.len() / 2);
        assert_eq!(cut.usage().unwrap().input(), 12);
        let none = scan_split(
            b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n",
            0,
        );
        assert_eq!(none.usage(), None);
    }

    #[test]
    fn a_line_with_no_newline_never_holds_more_than_the_bound() {
        let mut scanner = StreamScanner::events();
        let chunk = vec![b'x'; 300 * 1024];
        for _ in 0..8 {
            scanner.feed(&chunk);
        }
        let Shape::Events(lines) = &scanner.shape else {
            panic!("not an event scanner");
        };
        assert!(
            lines.carry.capacity() <= MAX_LINE,
            "{}",
            lines.carry.capacity()
        );
        scanner.feed(b"\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3}}\n");
        assert_eq!(scanner.usage().unwrap().output(), 3);
    }

    #[test]
    fn the_codes_table_covers_all_provider_codes() {
        assert_eq!(FAILURE_CODES.len(), 7);
        let hops: Vec<&str> = FAILURE_CODES
            .iter()
            .filter(|(_, f)| f.hops())
            .map(|(code, _)| *code)
            .collect();
        assert_eq!(
            hops,
            [
                "overloaded_error",
                "server_is_overloaded",
                "server_error",
                "rate_limit_exceeded",
            ]
        );
        assert!(
            FAILURE_CODES
                .iter()
                .all(|(_, f)| *f != StreamFailure::Other)
        );
        assert_eq!(
            StreamFailure::from_code("invalid_request_error", true),
            StreamFailure::Other
        );
    }

    #[test]
    fn is_complete_tracks_terminal_sse_envelopes_for_both_providers() {
        let mut codex = StreamScanner::codex_events();
        codex.feed(b"data: {\"type\":\"response.created\"}\n\n");
        assert!(!codex.is_complete());
        codex.feed(
            b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":80}}}}\n\n",
        );
        assert!(codex.is_complete());
        let usage = codex.usage().unwrap();
        assert_eq!(
            (usage.input(), usage.output(), usage.cache_read()),
            (20, 10, 80)
        );

        let mut claude = StreamScanner::events();
        claude.feed(b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n");
        assert!(!claude.is_complete());
        claude.feed(b"data: {\"type\":\"message_stop\"}\n\n");
        assert!(claude.is_complete());
    }

    fn scan_codex_split(stream: &[u8], at: usize) -> StreamScanner {
        let mut scanner = StreamScanner::codex_events();
        let (first, second) = stream.split_at(at);
        scanner.feed(first);
        scanner.feed(second);
        scanner.finish();
        scanner
    }

    fn assert_codex_matches(whole: &StreamScanner, split: &StreamScanner, label: &str) {
        assert_eq!(split.head(), whole.head(), "head {label}");
        assert_eq!(split.usage(), whole.usage(), "usage {label}");
        assert_eq!(split.failure(), whole.failure(), "failure {label}");
        assert_eq!(split.is_complete(), whole.is_complete(), "complete {label}");
    }

    #[test]
    fn codex_sse_turn_reads_the_same_at_every_chunk_boundary() {
        let stream = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "event: response.in_progress\n",
            "data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_1\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello 東京 🚀\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":120,\"output_tokens\":35,\"input_tokens_details\":{\"cached_tokens\":40}}}}\n\n",
        )
        .as_bytes();
        let whole = scan_codex_split(stream, 0);
        let usage = whole.usage().unwrap();
        assert_eq!(
            (
                whole.head(),
                whole.is_complete(),
                whole.failure(),
                usage.input(),
                usage.output(),
                usage.cache_read()
            ),
            (Some(Head::Relay), true, None, 80, 35, 40)
        );
        for at in 1..=stream.len() {
            assert_codex_matches(
                &whole,
                &scan_codex_split(stream, at),
                &format!("split {at}"),
            );
        }
        let mut bytewise = StreamScanner::codex_events();
        for byte in stream {
            bytewise.feed(std::slice::from_ref(byte));
        }
        bytewise.finish();
        assert_codex_matches(&whole, &bytewise, "bytewise");
    }

    #[test]
    fn codex_failed_sse_and_json_replies_are_chunk_invariant() {
        let failed = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\"}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"busy\"}}}\n\n",
        )
        .as_bytes();
        for at in 0..=failed.len() {
            let split = scan_codex_split(failed, at);
            assert_eq!(
                split.head(),
                Some(Head::Failed(StreamFailure::RateLimitExceeded)),
                "failed split at {at}"
            );
            assert_eq!(
                split.failure(),
                Some(StreamFailure::RateLimitExceeded),
                "failure code split at {at}"
            );
        }

        let json = br#"{"id":"resp_3","usage":{"input_tokens":50,"output_tokens":12,"input_tokens_details":{"cached_tokens":10}}}"#;
        let mut whole_json = StreamScanner::codex_json();
        whole_json.feed(json);
        whole_json.finish();
        let expected = whole_json.usage().unwrap();
        assert_eq!(
            (expected.input(), expected.output(), expected.cache_read()),
            (40, 12, 10)
        );
        for at in 0..=json.len() {
            let mut split = StreamScanner::codex_json();
            let (a, b) = json.split_at(at);
            split.feed(a);
            split.feed(b);
            split.finish();
            assert_eq!(
                split.usage(),
                whole_json.usage(),
                "codex json split at {at}"
            );
        }
    }
}
