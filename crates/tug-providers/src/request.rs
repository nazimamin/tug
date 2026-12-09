//! Request inspection for Anthropic and Codex API calls.
//!
//! Extracts session ID, caller correlation ID, role (main vs. subagent), model,
//! advisor model, reasoning effort, streaming flag, message thread state, and
//! conversation digest from request headers and raw bytes without building a
//! full JSON tree.

mod advisor;
mod conversation;
mod decode;
mod effort;
mod fields;
mod thread;

use std::fmt;

use http::HeaderMap;
use http::header::HeaderName;
use tug_domain::{ConversationDigest, ConversationKey, Model, SessionId, Text};

use crate::json;

pub use thread::Thread;

/// Claude Code's session header.
const SESSION_HEADER: HeaderName = HeaderName::from_static("x-claude-code-session-id");
/// Codex CLI's session header, used when Claude Code's is absent.
const CODEX_SESSION_HEADER: HeaderName = HeaderName::from_static("session-id");
/// The header a subagent's request carries and the main task's does not.
const AGENT_HEADER: HeaderName = HeaderName::from_static("x-claude-code-agent-id");
/// The caller's own request ID.
const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");
/// The longest caller ID.
const CALLER_ID_MAX: usize = 128;

/// Who in a Claude Code session sent a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// The session's main task: no `x-claude-code-agent-id` header.
    Main,
    /// A subagent: the request carries `x-claude-code-agent-id`.
    Subagent,
}

impl Role {
    /// Converts to the domain crate's [`tug_domain::Role`].
    #[must_use]
    pub fn to_domain(self) -> tug_domain::Role {
        match self {
            Role::Main => tug_domain::Role::Main,
            Role::Subagent => tug_domain::Role::Subagent,
        }
    }
}

impl From<Role> for tug_domain::Role {
    fn from(role: Role) -> tug_domain::Role {
        role.to_domain()
    }
}

/// A JSON key inspected for routing.
///
/// Any request body that repeats one of these keys within the same object is
/// refused because upstream parser precedence is ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoutedKey {
    /// The root's `model`, which picks the model's bucket.
    Model,
    /// The root's `stream`, which says how the reply is relayed.
    Stream,
    /// The root's `messages`, whose first element names the conversation.
    Messages,
    /// The root's `tools`, where the advisor's model is.
    Tools,
    /// The root's `thread`, which a continue is routed by.
    Thread,
    /// The root's `metadata`, where the account's UUID is spliced in.
    Metadata,
    /// `type` within one element of `tools`, which says it is the advisor.
    ToolType,
    /// `model` within one element of `tools`, the advisor's model.
    ToolModel,
    /// `type` within `thread`, which says it is a continue.
    ThreadType,
    /// `previous_message_id` within `thread`, the message a continue follows.
    ThreadPreviousMessage,
}

impl RoutedKey {
    /// The key as a path in the body, such as `model` or `tools[].type`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RoutedKey::Model => "model",
            RoutedKey::Stream => "stream",
            RoutedKey::Messages => "messages",
            RoutedKey::Tools => "tools",
            RoutedKey::Thread => "thread",
            RoutedKey::Metadata => "metadata",
            RoutedKey::ToolType => "tools[].type",
            RoutedKey::ToolModel => "tools[].model",
            RoutedKey::ThreadType => "thread.type",
            RoutedKey::ThreadPreviousMessage => "thread.previous_message_id",
        }
    }
}

impl fmt::Display for RoutedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The caller's own request ID, echoed on every reply so it can match them: 1
/// to 128 letters, digits, dots, underscores, colons or hyphens. It is for
/// correlation only, never an identity or a routing input.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallerId(Box<str>);

impl CallerId {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for CallerId {
    type Error = crate::Error;

    /// # Errors
    ///
    /// [`Error::InvalidId`](crate::Error::InvalidId) when `raw` is not 1 to
    /// 128 letters, digits, dots, underscores, colons or hyphens.
    fn try_from(raw: &str) -> Result<CallerId, crate::Error> {
        let shaped = raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
        if !shaped || raw.is_empty() || raw.len() > CALLER_ID_MAX {
            return Err(crate::Error::InvalidId);
        }
        Ok(CallerId(raw.into()))
    }
}

impl fmt::Display for CallerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a request says about itself. Read once for a client request, and the
/// same for every account it is sent to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFacts {
    session: Option<SessionId>,
    caller: Option<CallerId>,
    role: Role,
    model: Option<Model>,
    advisor: Option<Model>,
    effort: Option<Text>,
    streams: bool,
    thread: Thread,
    digest: Option<ConversationDigest>,
}

impl RequestFacts {
    /// Builds [`RequestFacts`] for a Codex WebSocket handshake or
    /// `response.create` frame.
    pub(crate) fn codex_ws(
        session: Option<SessionId>,
        caller: Option<CallerId>,
        role: Role,
        model: Option<Model>,
        effort: Option<Text>,
    ) -> RequestFacts {
        RequestFacts {
            session,
            caller,
            role,
            model,
            advisor: None,
            effort,
            streams: true,
            thread: Thread::None,
            digest: None,
        }
    }

    /// The client's session, when it sent a well-formed session ID. A malformed
    /// one counts as none and is not refused.
    #[must_use]
    pub fn session(&self) -> Option<&SessionId> {
        self.session.as_ref()
    }

    /// The caller's correlation request ID when present and well-formed.
    /// Otherwise the proxy generates a fresh UUID.
    #[must_use]
    pub fn caller(&self) -> Option<&CallerId> {
        self.caller.as_ref()
    }

    /// Who sent the request.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role
    }

    /// The model the body names in its top-level `model`.
    #[must_use]
    pub fn model(&self) -> Option<&Model> {
        self.model.as_ref()
    }

    /// The model of the advisor tool the body declares.
    #[must_use]
    pub fn advisor(&self) -> Option<&Model> {
        self.advisor.as_ref()
    }

    /// The reasoning effort declared in `output_config.effort`, cleaned and
    /// capped to 128 characters. Read for display and usage history only.
    #[must_use]
    pub fn effort(&self) -> Option<&Text> {
        self.effort.as_ref()
    }

    /// Whether the body's top-level `stream` is the literal `true`. The relay
    /// reads it for a reply that names no content type.
    #[must_use]
    pub fn streams(&self) -> bool {
        self.streams
    }

    /// The message thread the request takes part in.
    #[must_use]
    pub fn thread(&self) -> &Thread {
        &self.thread
    }

    /// The digest of the conversation's opening. It is read only when the
    /// request has a session and is not a thread continue: a continue carries
    /// only its turn's delta, so its first message is not the opening.
    #[must_use]
    pub fn digest(&self) -> Option<ConversationDigest> {
        self.digest
    }

    /// The key the request is filed under: its session, narrowed by the digest
    /// when there is one. For a continue the core narrows it instead by the
    /// conversation that produced the message the continue names.
    #[must_use]
    pub fn conversation(&self) -> Option<ConversationKey> {
        let session = self.session.clone()?;
        Some(ConversationKey::new(session, self.digest))
    }
}

/// Extracts routing and correlation facts from an Anthropic request's
/// `headers` and `body`.
///
/// Scans the body directly without building a JSON DOM tree. Walks root keys
/// (`model`, `stream`, `messages`, `tools`, `thread`, `metadata`,
/// `output_config`), scans `tools` for an advisor tool only when `advisor` or
/// a Unicode escape appears, hashes the opening message within bounded prefix
/// and element limits, and validates the body whole only when a thread
/// `continue` is possible.
///
/// For any valid JSON body without duplicate [`RoutedKey`] entries, reported
/// fields match a conforming JSON parser: escape sequences in keys and string
/// values are decoded before comparison. A non-string scalar `model` (number,
/// boolean, or `null`) is read as its source text. The advisor is the first
/// object in root `tools` whose `type` starts with `advisor` (ASCII
/// case-insensitive) and whose `model` is a non-empty string. The conversation
/// digest hashes the first element of root `messages` when a session is
/// present and the request is not a thread `continue`.
///
/// Non-JSON or truncated bodies never panic and return whatever fields closed
/// cleanly. Nesting up to 256 levels allocates nothing on the heap, and deeper
/// nesting spills one bit per level.
///
/// # Errors
///
/// Returns [`Error::RepeatedKey`](crate::Error::RepeatedKey) when the body
/// names a [`RoutedKey`] twice (after decoding escapes):
/// - root `model`, `stream`, `messages`, `tools`, `thread`, or `metadata`
/// - `type` or `model` inside a `tools` element (up to the first advisor when
///   advisor scanning runs)
/// - `type` or `previous_message_id` inside a validated `thread` object that
///   could be a `continue`
///
/// Because upstream duplicate-key precedence is ambiguous, the proxy rejects
/// these requests with `400`.
pub fn read_request(headers: &HeaderMap, body: &[u8]) -> Result<RequestFacts, crate::Error> {
    let session = session(headers);
    let body = decode::body(headers, body);
    let body = body.as_ref();
    let top = fields::top_level(body).map_err(crate::Error::RepeatedKey)?;
    let decoded =
        |range: std::ops::Range<usize>| json::decoded(body.get(range).unwrap_or_default());
    let model = top
        .model
        .and_then(|found| crate::model::model(&decoded(found.value)));
    let streams = top
        .stream
        .is_some_and(|found| found.scalar && body.get(found.value) == Some(b"true".as_slice()));
    let advisor = advisor::advisor_model(body, top.tools)
        .map_err(crate::Error::RepeatedKey)?
        .and_then(|range| crate::model::model(&decoded(range)));
    let effort = effort::read_effort(body, top.output_config);
    let thread = thread::thread(body, top.thread).map_err(crate::Error::RepeatedKey)?;
    let digest = match thread {
        Thread::Continue(_) => None,
        Thread::None | Thread::Create => session.as_ref().and_then(|_| conversation::digest(body)),
    };
    Ok(RequestFacts {
        session,
        caller: read_caller(headers),
        role: read_role(headers),
        model,
        advisor,
        effort,
        streams,
        thread,
        digest,
    })
}

/// What a Codex Responses API request says about itself: `session-id` (or
/// `x-claude-code-session-id`), `x-request-id`, top-level `model`, `stream`,
/// and `reasoning.effort`.
///
/// Decompresses `content-encoding: zstd`/`gzip`/`deflate` payloads (bounded)
/// before scanning, and treats `Accept: text/event-stream` as asking for a
/// stream so headerless SSE replies from `chatgpt.com` are always scanned as
/// events. Codex bodies are not scanned for Anthropic advisor tools, message
/// threads, or conversation digests.
///
/// # Errors
///
/// [`Error::RepeatedKey`](crate::Error::RepeatedKey) when the body names
/// top-level `model` or `stream` twice.
pub fn read_codex_request(headers: &HeaderMap, body: &[u8]) -> Result<RequestFacts, crate::Error> {
    let session = session(headers);
    let body = decode::body(headers, body);
    let body = body.as_ref();
    let top = fields::top_level_codex(body).map_err(crate::Error::RepeatedKey)?;
    let decoded =
        |range: std::ops::Range<usize>| json::decoded(body.get(range).unwrap_or_default());
    let model = top
        .model
        .and_then(|found| crate::model::model(&decoded(found.value)));
    let body_streams = top
        .stream
        .is_some_and(|found| found.scalar && body.get(found.value) == Some(b"true".as_slice()));
    let streams = body_streams || accepts_event_stream(headers);
    let effort = effort::read_effort(body, top.reasoning);
    Ok(RequestFacts {
        session,
        caller: read_caller(headers),
        role: read_role(headers),
        model,
        advisor: None,
        effort,
        streams,
        thread: Thread::None,
        digest: None,
    })
}

fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers.get_all(http::header::ACCEPT).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|s| s.to_ascii_lowercase().contains("text/event-stream"))
    })
}

/// The caller's own request ID, from the headers alone, for a reply the proxy
/// writes before it reads the body: a refusal of the target, the browser guard,
/// a body over the limit. It is the one [`read_request`] reports. A value that
/// is malformed, too long or sent twice is none, and the proxy makes one up.
#[must_use]
pub fn read_caller(headers: &HeaderMap) -> Option<CallerId> {
    single(headers, &REQUEST_ID_HEADER).and_then(|raw| CallerId::try_from(raw).ok())
}

/// Who sent a request with `headers`, from the headers alone: a subagent
/// when they hold `x-claude-code-agent-id`, else the main task. It is the
/// role [`read_request`] reports, for a caller that does not read the body,
/// such as the proxy's capture line.
#[must_use]
pub fn read_role(headers: &HeaderMap) -> Role {
    let has_agent = headers
        .get_all(AGENT_HEADER)
        .iter()
        .any(|v| v.to_str().is_ok_and(|s| !s.trim().is_empty()));
    if has_agent {
        Role::Subagent
    } else {
        Role::Main
    }
}

/// The session ID, from Claude Code's `x-claude-code-session-id` header, else
/// Codex CLI's `session-id` when the Claude Code header is absent. A malformed
/// value counts as no session.
fn session(headers: &HeaderMap) -> Option<SessionId> {
    let name = if headers.contains_key(&SESSION_HEADER) {
        &SESSION_HEADER
    } else {
        &CODEX_SESSION_HEADER
    };
    single(headers, name).and_then(|raw| SessionId::try_from(raw).ok())
}

/// Returns the single UTF-8 value of `name`, or `None` when absent or repeated
/// (duplicate headers cannot form a valid single ID).
fn single<'h>(headers: &'h HeaderMap, name: &HeaderName) -> Option<&'h str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

/// Whether `needle` occurs in `haystack`.
pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use tug_domain::{Family, MessageId};

    use super::*;

    const UUID: &str = "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(name, value) in pairs {
            map.append(name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn session_of(pairs: &[(&'static str, &str)]) -> Option<String> {
        session(&headers(pairs)).map(|session| session.to_string())
    }

    #[test]
    fn the_session_header_is_parsed_strictly() {
        // "clientSessionId: shape". `x-claude-code-session-id` wins over
        // `session-id` even when malformed.
        const CLAUDE: &str = "x-claude-code-session-id";
        let (long, too_long) = ("x".repeat(128), "x".repeat(129));
        type Pairs<'a> = &'a [(&'static str, &'a str)];
        let cases: [(Pairs<'_>, Option<&str>); 11] = [
            (&[(CLAUDE, UUID)], Some(UUID)),
            (&[(CLAUDE, "sess_1.a-b")], Some("sess_1.a-b")),
            (&[(CLAUDE, &long)], Some(&long)),
            (&[(CLAUDE, &too_long)], None),
            (&[(CLAUDE, "")], None),
            (&[(CLAUDE, "a/b")], None),
            (&[(CLAUDE, "a"), (CLAUDE, "b")], None),
            (&[], None),
            (&[("session-id", UUID)], Some(UUID)),
            (
                &[(CLAUDE, "claude-s"), ("session-id", "codex-s")],
                Some("claude-s"),
            ),
            (&[(CLAUDE, "bad/id"), ("session-id", UUID)], None),
        ];
        for (pairs, want) in cases {
            assert_eq!(session_of(pairs).as_deref(), want, "{pairs:?}");
        }
    }

    #[test]
    fn the_caller_id_is_kept_only_as_one_plain_token() {
        // A valid ID is echoed; invalid, oversized or duplicated ones are
        // replaced.
        let caller = |pairs: &[(&'static str, &str)]| {
            read_request(&headers(pairs), b"")
                .unwrap()
                .caller()
                .map(|id| id.to_string())
        };
        assert_eq!(
            caller(&[("x-request-id", "req-1.a_b:c")]).as_deref(),
            Some("req-1.a_b:c")
        );
        assert_eq!(caller(&[("x-request-id", &"r".repeat(129))]), None);
        assert_eq!(caller(&[("x-request-id", "has space")]), None);
        assert_eq!(
            caller(&[("x-request-id", "a"), ("x-request-id", "b")]),
            None
        );
        assert_eq!(caller(&[]), None);
    }

    #[test]
    fn the_caller_id_is_read_from_the_headers_alone_as_read_request_reads_it() {
        // A refusal before reading the body echoes the same caller ID as
        // `read_request`, rejecting malformed or duplicated values.
        let cases: [&[(&'static str, &str)]; 5] = [
            &[("x-request-id", "req-1.a_b:c")],
            &[("x-request-id", "has space")],
            &[("x-request-id", "a"), ("x-request-id", "b")],
            &[("x-request-id", "")],
            &[],
        ];
        for pairs in cases {
            let map = headers(pairs);
            let alone = read_caller(&map);
            let with_body = read_request(&map, b"not json at all").unwrap().caller;
            assert_eq!(alone, with_body, "{pairs:?}");
        }
        assert_eq!(
            read_caller(&headers(&[("x-request-id", "req-1.a_b:c")]))
                .unwrap()
                .as_str(),
            "req-1.a_b:c"
        );
    }

    /// The role is told by the headers alone, so [`read_role`] gives the
    /// one [`read_request`] reports, whatever the body.
    #[test]
    fn a_subagent_is_told_by_its_agent_header() {
        let main = headers(&[("x-claude-code-session-id", UUID)]);
        let agent = headers(&[
            ("x-claude-code-session-id", UUID),
            ("x-claude-code-agent-id", "a1"),
        ]);
        for (map, role) in [(main, Role::Main), (agent, Role::Subagent)] {
            assert_eq!(read_request(&map, b"{}").unwrap().role(), role);
            assert_eq!(read_role(&map), role);
            let repeated = br#"{"model":"a","model":"b"}"#;
            assert!(read_request(&map, repeated).is_err());
            assert_eq!(read_role(&map), role, "a body read_request refuses");
        }
    }

    #[test]
    fn a_claude_code_body_yields_every_fact() {
        let body = br#"{"model":"claude-opus-5-5","max_tokens":32000,"stream":true,
            "tools":[{"name":"Bash"},{"type":"advisor_20260301","name":"advisor","model":"claude-fable-5"}],
            "messages":[{"role":"user","content":"go"}],"thread":{"type":"create"}}"#;
        let facts = read_request(&headers(&[("x-claude-code-session-id", UUID)]), body).unwrap();
        assert_eq!(
            facts.model().map(|m| (m.id().as_str(), m.family())),
            Some(("claude-opus-5-5", Family::Opus))
        );
        assert_eq!(facts.advisor().map(Model::family), Some(Family::Fable));
        assert!(facts.streams());
        assert_eq!(facts.thread(), &Thread::Create);
        let key = facts.conversation().unwrap();
        assert_eq!(key.session().as_str(), UUID);
        assert_eq!(
            key.digest(),
            conversation::digest(br#"{"messages":[{"role":"user","content":"go"}]}"#)
        );
    }

    #[test]
    fn a_continue_and_a_request_with_no_session_are_not_digested() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":"delta"}],"thread":{"type":"continue","previous_message_id":"msg_1"}}"#;
        let with_session =
            read_request(&headers(&[("x-claude-code-session-id", UUID)]), body).unwrap();
        assert_eq!(with_session.digest(), None);
        assert!(matches!(with_session.thread(), Thread::Continue(Some(_))));
        let create = br#"{"model":"m","messages":[{"role":"user","content":"go"}]}"#;
        let no_session = read_request(&HeaderMap::new(), create).unwrap();
        assert_eq!(no_session.digest(), None);
        assert_eq!(no_session.conversation(), None);
    }

    #[test]
    fn hostile_and_truncated_bodies_read_without_failing() {
        let body = br#"{"model":"claude-\u001b[2Jopus","stream":true,"tools":[{"type":"advisor","model":"x"}],"messages":[{"role":"user","content":"a\"b"}],"thread":{"type":"continue","previous_message_id":"m"}}"#;
        let headers = headers(&[("x-claude-code-session-id", UUID)]);
        for cut in 0..=body.len() {
            let Ok(facts) = read_request(&headers, &body[..cut]) else {
                continue;
            };
            if let Some(model) = facts.model() {
                assert!(!model.id().as_str().contains('\u{1b}'));
            }
        }
        for junk in [
            &b"\xff\xfe{{{{"[..],
            b"]]]]",
            b"\"\\",
            b"{\"model\":\"\xff\"}",
            b"[[[[[[[[\"advisor\"",
        ] {
            let _ = read_request(&headers, junk);
        }
    }

    /// `text` with each `~` made a backslash, so a test can write a JSON
    /// escape such as `~u006d` without the escape being read on the way in.
    fn esc(text: &str) -> String {
        text.replace('~', "\\")
    }

    fn read(body: &str) -> Result<RequestFacts, crate::Error> {
        read_request(
            &headers(&[("x-claude-code-session-id", UUID)]),
            body.as_bytes(),
        )
    }

    #[test]
    fn a_value_written_with_escapes_is_the_string_it_spells() {
        // String escapes in values are decoded so `claude-\u0066able-5` routes
        // to the Fable family just as upstream parses it.
        let facts = read(&esc(
            r#"{"model":"claude-~u0066able-5","tools":[{"type":"~u0061dvisor_20260301","name":"x","model":"claude-~u0066able-5"}],"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
        let fable = |model: Option<&Model>| model.map(|m| (m.id().as_str().to_owned(), m.family()));
        let want = Some(("claude-fable-5".to_owned(), Family::Fable));
        assert_eq!(fable(facts.model()), want);
        assert_eq!(fable(facts.advisor()), want);
    }

    #[test]
    fn a_key_written_with_escapes_is_the_key_it_spells() {
        // Escaped keys decode before matching so `\u006dodel` matches `model`.
        let facts = read(&esc(
            r#"{"~u006dodel":"claude-fable-5","~u0073tream":true,"max_tokens":1,"messages":[{"role":"user","content":"hi"}],"t~u0068read":{"type":"cont~u0069nue","previous_message_id":"msg_~u0031"}}"#,
        ))
        .unwrap();
        assert_eq!(facts.model().map(Model::family), Some(Family::Fable));
        assert!(facts.streams());
        assert_eq!(
            facts.thread(),
            &Thread::Continue(MessageId::try_from("msg_1").ok())
        );
        let tools = read(&esc(
            r#"{"model":"claude-haiku-4-5","~u0074ools":[{"ty~u0070e":"advisor_1","mod~u0065l":"claude-fable-5"}]}"#,
        ))
        .unwrap();
        assert_eq!(tools.advisor().map(Model::family), Some(Family::Fable));
        let digest = read(&esc(
            r#"{"model":"m","m~u0065ssages":[{"role":"user","content":"go"}]}"#,
        ))
        .unwrap()
        .digest();
        assert_eq!(
            digest,
            conversation::digest(br#"{"messages":[{"role":"user","content":"go"}]}"#)
        );
    }

    #[test]
    fn a_body_that_names_a_routed_key_twice_is_refused() {
        // Duplicate routed keys are refused because upstream duplicate-key
        // precedence cannot be relied on.
        let cases = [
            (
                r#"{"model":"claude-haiku-4-5","model":"claude-fable-5"}"#,
                RoutedKey::Model,
            ),
            (
                r#"{"model":"claude-haiku-4-5","~u006dodel":"claude-fable-5"}"#,
                RoutedKey::Model,
            ),
            (
                r#"{"stream":false,"model":"m","stream":true}"#,
                RoutedKey::Stream,
            ),
            (
                r#"{"messages":[{"role":"user","content":"a"}],"messages":[]}"#,
                RoutedKey::Messages,
            ),
            (
                r#"{"tools":[],"tools":[{"type":"advisor_1","model":"claude-fable-5"}]}"#,
                RoutedKey::Tools,
            ),
            (
                r#"{"thread":{"type":"create"},"thread":{"type":"create"}}"#,
                RoutedKey::Thread,
            ),
            (
                r#"{"metadata":{},"metadata":{"user_id":"x"}}"#,
                RoutedKey::Metadata,
            ),
            (
                r#"{"tools":[{"type":"advisor_1","type":"custom","model":"claude-fable-5"}]}"#,
                RoutedKey::ToolType,
            ),
            (
                r#"{"tools":[{"type":"advisor_1","model":"claude-haiku-4-5","model":"claude-fable-5"}]}"#,
                RoutedKey::ToolModel,
            ),
            (
                r#"{"thread":{"type":"continue","type":"create","previous_message_id":"msg_1"}}"#,
                RoutedKey::ThreadType,
            ),
            (
                r#"{"thread":{"type":"continue","previous_message_id":"msg_1","previous_message_~u0069d":"msg_2"}}"#,
                RoutedKey::ThreadPreviousMessage,
            ),
        ];
        for (body, key) in cases {
            let body = esc(body);
            assert_eq!(read(&body), Err(crate::Error::RepeatedKey(key)), "{body}");
        }
        // The same names deeper, in text, or in another tool are no repeat.
        for body in [
            r#"{"model":"m","metadata":{"model":"x"},"messages":[{"role":"user","content":"{\"model\":\"y\"}"}]}"#,
            r#"{"model":"m","tools":[{"type":"a","model":"x"},{"type":"b","model":"y"}]}"#,
            r#"{"model":"m","tools":[{"type":"a","input_schema":{"type":"object","type":"x"}}]}"#,
        ] {
            assert!(read(body).is_ok(), "{body}");
        }
    }

    #[test]
    fn contains_finds_a_needle_anywhere() {
        assert!(contains(b"a \"thread\" b", b"\"thread\""));
        assert!(!contains(b"\"threa", b"\"thread\""));
        assert!(contains(b"xxadvisor", b"advisor"));
        assert!(contains(b"", b""));
    }

    #[test]
    fn output_config_effort_is_scanned_without_decoy_bleed() {
        let with_effort = read(
            r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":"{\"output_config\":{\"effort\":\"decoy\"}}"}],"output_config":{"nested":{"effort":"wrong"},"effort":"max"}}"#,
        )
        .unwrap();
        assert_eq!(with_effort.effort().map(Text::as_str), Some("max"));

        let escaped = read(&esc(
            r#"{"model":"claude-opus-5-5","output~u005fconfig":{"eff~u006frt":"h~u0069gh"}}"#,
        ))
        .unwrap();
        assert_eq!(escaped.effort().map(Text::as_str), Some("high"));

        let non_string =
            read(r#"{"model":"m","output_config":{"effort":{"nested":"x"}}}"#).unwrap();
        assert_eq!(non_string.effort(), None);

        let absent = read(r#"{"model":"m","messages":[]}"#).unwrap();
        assert_eq!(absent.effort(), None);
        assert_eq!(Role::Main.to_domain(), tug_domain::Role::Main);
        assert_eq!(Role::Subagent.to_domain(), tug_domain::Role::Subagent);

        // Blank agent-id header stays Role::Main; non-empty marks Subagent.
        let mut blank_headers = HeaderMap::new();
        blank_headers.insert("x-claude-code-agent-id", HeaderValue::from_static("   "));
        let blank = read_request(&blank_headers, b"{}").unwrap();
        assert_eq!(blank.role(), Role::Main);
        let mut agent_headers = HeaderMap::new();
        agent_headers.insert("x-claude-code-agent-id", HeaderValue::from_static("a-1"));
        let sub = read_request(&agent_headers, b"{}").unwrap();
        assert_eq!(sub.role(), Role::Subagent);

        // Large escaped effort string decodes lazily bounded to EFFORT_MAX (128 chars).
        let huge = format!(
            "{{\"model\":\"m\",\"output_config\":{{\"effort\":\"{}\"}}}}",
            "\\u0061".repeat(5_000)
        );
        let parsed = read(&huge).unwrap();
        assert_eq!(parsed.effort().map(|e| e.as_str().len()), Some(128));
    }

    #[test]
    fn codex_request_decodes_zstd_body_and_honors_event_stream_accept() {
        let payload = br#"{"model":"gpt-6.2-sol","stream":true,"reasoning":{"effort":"medium"}}"#;
        // Single raw-block zstd frame (len = 69 = 0x45; block hdr = (69 << 3) | 1 = 553 = 0x000229).
        let mut zstd_frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, 69, 0x29, 0x02, 0x00];
        zstd_frame.extend_from_slice(payload);

        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", HeaderValue::from_static("zstd"));
        headers.insert("session-id", HeaderValue::from_static("sess-codex-1"));
        let facts = read_codex_request(&headers, &zstd_frame).unwrap();
        assert_eq!(facts.model().map(|m| m.id().as_str()), Some("gpt-6.2-sol"));
        assert_eq!(facts.effort().map(Text::as_str), Some("medium"));
        assert!(facts.streams());
        assert_eq!(facts.session().map(SessionId::as_str), Some("sess-codex-1"));

        // Accept: text/event-stream still marks stream=true even if body cannot be decoded.
        let mut accept_only = HeaderMap::new();
        accept_only.insert("accept", HeaderValue::from_static("text/event-stream"));
        let facts = read_codex_request(&accept_only, b"not-json").unwrap();
        assert!(facts.streams());
        assert_eq!(facts.model(), None);
    }
}
