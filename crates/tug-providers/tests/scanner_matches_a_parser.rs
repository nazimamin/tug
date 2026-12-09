//! The request scanner against a JSON parser: on thousands of generated
//! bodies that are valid JSON, `read_request` reports the model, the stream
//! flag, the advisor, the thread and the digest that `serde_json` sees, and
//! the body sent up is still that JSON. That is the guarantee the doc comment
//! of `read_request` states, and this is its proof.
//!
//! The bodies write keys and string values with escapes, put white space in
//! every place JSON allows it, nest objects that hold the routed keys' names,
//! and quote those names inside strings. A share of them names a routed key
//! twice, and must be refused with that key.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tug_domain::{Family, MessageId};
use tug_providers::{
    AccessToken, AccountUuid, Error, OutgoingBody, RoutedKey, Thread, WirePolicy, prepare,
    read_request,
};

/// How many bodies are generated.
const BODIES: usize = 4_000;

/// The models a body may name, with the family each is of.
const MODELS: [(&str, Family); 7] = [
    ("claude-fable-5", Family::Fable),
    ("claude-opus-5-5", Family::Opus),
    ("claude-haiku-4-5", Family::Haiku),
    ("claude-sonnet-5", Family::Sonnet),
    ("claude-x-1", Family::Other),
    ("gpt-6", Family::Other),
    ("", Family::Other),
];

const OLD_UUID: &str = "4c39e915-eb47-450d-9bf4-4cbbcd049a08";
const NEW_UUID: &str = "11111111-2222-3333-4444-555555555555";

/// Text that names the routed keys inside a string.
const DECOYS: [&str; 6] = [
    r#"here is json: {"model":"claude-haiku-4-5","stream":true}"#,
    r#""tools":[{"type":"advisor_20260301","model":"claude-haiku-4-5"}]"#,
    r#"{"thread":{"type":"continue","previous_message_id":"msg_x"}}"#,
    r#""messages":[{"role":"user"}] and "metadata" and \u0061dvisor"#,
    "continue",
    "advisor",
];

/// SplitMix64: a seeded generator, so every run makes the same bodies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// True one time in `n`.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// A body being written, with what the generator knows of it.
struct Writer<'r> {
    rng: &'r mut Rng,
    out: Vec<u8>,
}

impl Writer<'_> {
    /// White space where JSON allows it: none, or up to three of its four
    /// characters.
    fn ws(&mut self) {
        if self.rng.one_in(2) {
            return;
        }
        for _ in 0..=self.rng.below(3) {
            let c = *self.rng.pick(b" \t\n\r");
            self.out.push(c);
        }
    }

    /// `text` as a JSON string, each character escaped now and then: by its
    /// short escape where it has one, or as `\uXXXX` in either case.
    /// Quotes, backslashes and control characters are always escaped.
    fn string(&mut self, text: &str, escapes: bool) {
        self.out.push(b'"');
        for c in text.chars() {
            if c == '"' || c == '\\' || c < ' ' || (escapes && self.rng.one_in(4)) {
                self.escape(c);
            } else {
                let mut utf8 = [0; 4];
                self.out
                    .extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
            }
        }
        self.out.push(b'"');
    }

    fn escape(&mut self, c: char) {
        let short = match c {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\n' => Some("\\n"),
            '\t' => Some("\\t"),
            '/' => Some("\\/"),
            _ => None,
        };
        if let Some(short) = short.filter(|_| self.rng.one_in(2)) {
            self.out.extend_from_slice(short.as_bytes());
            return;
        }
        let mut units = [0; 2];
        for unit in c.encode_utf16(&mut units) {
            let hex = if self.rng.one_in(2) {
                format!("\\u{unit:04x}")
            } else {
                format!("\\u{unit:04X}")
            };
            self.out.extend_from_slice(hex.as_bytes());
        }
    }

    fn raw(&mut self, bytes: &str) {
        self.out.extend_from_slice(bytes.as_bytes());
    }

    /// An object of `members`, each a key and a writer of its value, in the
    /// order given.
    fn object(&mut self, members: Vec<(&str, Member)>) {
        self.out.push(b'{');
        self.ws();
        for (index, (key, value)) in members.into_iter().enumerate() {
            if index > 0 {
                self.out.push(b',');
                self.ws();
            }
            self.string(key, true);
            self.ws();
            self.out.push(b':');
            self.ws();
            self.member(value);
            self.ws();
        }
        self.out.push(b'}');
    }

    /// An array of `elements`, and the bytes the first was written as.
    fn array(&mut self, elements: Vec<Member>) -> Option<Vec<u8>> {
        let mut first = None;
        self.out.push(b'[');
        self.ws();
        for (index, element) in elements.into_iter().enumerate() {
            if index > 0 {
                self.out.push(b',');
                self.ws();
            }
            let start = self.out.len();
            self.member(element);
            if index == 0 {
                first = Some(self.out[start..].to_vec());
            }
            self.ws();
        }
        self.out.push(b']');
        first
    }

    fn member(&mut self, member: Member) {
        match member {
            Member::Text(text) => self.string(&text, true),
            Member::Raw(raw) => self.raw(&raw),
            Member::Object(members) => {
                let members = members
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.clone()))
                    .collect();
                self.object(members);
            }
            Member::Array(elements) => {
                self.array(elements);
            }
        }
    }
}

/// A value to write.
#[derive(Clone, Debug)]
enum Member {
    Text(String),
    Raw(String),
    Object(Vec<(String, Member)>),
    Array(Vec<Member>),
}

fn text(value: &str) -> Member {
    Member::Text(value.to_owned())
}

fn object(members: &[(&str, Member)]) -> Member {
    Member::Object(
        members
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

/// What the generator chose for one body.
struct Body {
    bytes: Vec<u8>,
    /// The first message's bytes, as written.
    opening: Option<Vec<u8>>,
    /// Whether the account UUID sits in `metadata.user_id` as Claude Code
    /// writes it, where it is spliced.
    spliced: bool,
    /// The routed key the body names twice, if any.
    repeated: Option<RoutedKey>,
}

fn model_value(rng: &mut Rng) -> Member {
    match rng.below(12) {
        0 => Member::Raw("null".to_owned()),
        1 => Member::Raw("true".to_owned()),
        2 => object(&[("model", text("claude-fable-5"))]),
        3 => Member::Array(vec![text("claude-fable-5")]),
        _ => text(rng.pick(&MODELS).0),
    }
}

fn tool(rng: &mut Rng) -> Member {
    let model = text(rng.pick(&MODELS).0);
    match rng.below(5) {
        0 => object(&[
            ("name", text("Bash")),
            (
                "input_schema",
                object(&[
                    ("type", text("object")),
                    (
                        "properties",
                        object(&[
                            ("model", object(&[("type", text("string"))])),
                            ("thread", object(&[("type", text("advisor_x"))])),
                        ]),
                    ),
                ]),
            ),
        ]),
        1 => object(&[("type", text("custom")), ("model", model)]),
        2 => object(&[
            ("model", model),
            ("name", text("advisor")),
            ("type", text("advisor_20260301")),
        ]),
        3 => object(&[
            ("type", text("advisor_x")),
            ("model", Member::Raw("7".to_owned())),
        ]),
        _ => object(&[
            ("type", text("advisor_20260301")),
            ("name", text("advisor")),
            ("model", model),
        ]),
    }
}

fn thread_value(rng: &mut Rng) -> Member {
    let previous = match rng.below(5) {
        0 => text(""),
        1 => Member::Raw("7".to_owned()),
        2 => text(&"m".repeat(129)),
        _ => text(&format!("msg_{}", rng.below(1000))),
    };
    match rng.below(9) {
        0 => Member::Raw("null".to_owned()),
        1 => text("continue"),
        2 => Member::Array(vec![]),
        3 => object(&[("type", text("create"))]),
        4 => object(&[("previous_message_id", previous)]),
        _ => object(&[
            ("type", text("continue")),
            ("previous_message_id", previous),
        ]),
    }
}

fn message(rng: &mut Rng) -> Member {
    let role = text(if rng.one_in(2) { "user" } else { "assistant" });
    let content = if rng.one_in(2) {
        text(rng.pick(&DECOYS))
    } else {
        Member::Array(vec![object(&[
            ("type", text("text")),
            ("text", text(rng.pick(&DECOYS))),
        ])])
    };
    object(&[("role", role), ("content", content)])
}

fn metadata(rng: &mut Rng) -> (Member, bool) {
    let (user_id, spliced) = match rng.below(4) {
        0 => (
            format!(r#"{{"account_uuid":"{OLD_UUID}","session_id":"s"}}"#),
            true,
        ),
        1 => (r#"{"account_uuid":"abc"}"#.to_owned(), false),
        2 => (r#"{"account_uuid":""}"#.to_owned(), false),
        _ => ("user_123".to_owned(), false),
    };
    // Claude Code writes the inner JSON with escaped quotes and nothing else
    // escaped; a value written with other escapes is not spliced.
    let value = Member::Raw(serde_json::to_string(&user_id).unwrap());
    (
        object(&[("user_id", value), ("model", text("claude-haiku-4-5"))]),
        spliced,
    )
}

/// A decoy member: an object deeper down that holds every routed key.
fn decoy(rng: &mut Rng) -> Member {
    object(&[
        ("model", text("claude-haiku-4-5")),
        ("stream", Member::Raw("true".to_owned())),
        ("tools", Member::Array(vec![tool(rng)])),
        ("thread", thread_value(rng)),
        ("messages", Member::Array(vec![message(rng)])),
        ("metadata", object(&[("user_id", text("x"))])),
    ])
}

fn generate(rng: &mut Rng) -> Body {
    let mut members: Vec<(&str, Member)> = Vec::new();
    let (opening, spliced) = routed_members(rng, &mut members);
    for name in ["system", "x", "max_tokens"] {
        if rng.one_in(2) {
            let value = match name {
                "system" => text(rng.pick(&DECOYS)),
                "x" => decoy(rng),
                _ => Member::Raw("32000".to_owned()),
            };
            members.push((name, value));
        }
    }
    let repeated = repeat(rng, &mut members);
    for at in (1..members.len()).rev() {
        members.swap(at, rng.below(at + 1));
    }
    let mut writer = Writer {
        rng,
        out: Vec::new(),
    };
    writer.ws();
    writer.object(members);
    writer.ws();
    Body {
        bytes: writer.out,
        opening,
        spliced,
        repeated,
    }
}

/// Some of the six routed keys, each once, with the bytes of the first
/// message and whether the account UUID is where it is spliced.
fn routed_members(rng: &mut Rng, members: &mut Vec<(&str, Member)>) -> (Option<Vec<u8>>, bool) {
    let (mut opening, mut spliced) = (None, false);
    if !rng.one_in(6) {
        members.push(("model", model_value(rng)));
    }
    if !rng.one_in(4) {
        let value = *rng.pick(&["true", "false", "null", "1", "\"true\""]);
        members.push(("stream", Member::Raw(value.to_owned())));
    }
    if !rng.one_in(5) {
        let messages: Vec<Member> = (0..rng.below(4)).map(|_| message(rng)).collect();
        let mut list = Writer {
            rng: &mut *rng,
            out: Vec::new(),
        };
        opening = list.array(messages);
        let list = String::from_utf8(list.out).unwrap();
        members.push(("messages", Member::Raw(list)));
    }
    if !rng.one_in(3) {
        let tools: Vec<Member> = (0..rng.below(4)).map(|_| tool(rng)).collect();
        members.push(("tools", Member::Array(tools)));
    }
    if rng.one_in(2) {
        members.push(("thread", thread_value(rng)));
    }
    if rng.one_in(2) {
        let (value, splices) = metadata(rng);
        spliced = splices;
        members.push(("metadata", value));
    }
    (opening, spliced)
}

/// Names one routed key twice in one body of six, and says which.
fn repeat(rng: &mut Rng, members: &mut Vec<(&str, Member)>) -> Option<RoutedKey> {
    if !rng.one_in(6) {
        return None;
    }
    let (key, value, named) = match rng.below(8) {
        0 => ("model", text("claude-fable-5"), RoutedKey::Model),
        1 => ("stream", Member::Raw("true".to_owned()), RoutedKey::Stream),
        2 => ("messages", Member::Array(vec![]), RoutedKey::Messages),
        3 => ("tools", Member::Array(vec![]), RoutedKey::Tools),
        4 => (
            "thread",
            object(&[("type", text("create"))]),
            RoutedKey::Thread,
        ),
        5 => ("metadata", object(&[]), RoutedKey::Metadata),
        6 => {
            let tool = Member::Raw(
                r#"{"type":"advisor_20260301","model":"claude-haiku-4-5","model":"claude-fable-5"}"#
                    .to_owned(),
            );
            members.retain(|(name, _)| *name != "tools");
            members.push(("tools", Member::Array(vec![tool])));
            return Some(RoutedKey::ToolModel);
        }
        _ => {
            let thread = Member::Raw(
                r#"{"type":"create","type":"continue","previous_message_id":"msg_1"}"#.to_owned(),
            );
            members.retain(|(name, _)| *name != "thread");
            members.push(("thread", thread));
            return Some(RoutedKey::ThreadType);
        }
    };
    if !members.iter().any(|(name, _)| *name == key) {
        members.push((key, value.clone()));
    }
    members.push((key, value));
    Some(named)
}

/// The family `id` is of, from the table the bodies are made from.
fn family(id: &str) -> Family {
    MODELS
        .iter()
        .find(|(name, _)| *name == id)
        .map_or(Family::Other, |&(_, family)| family)
}

/// The model a parser sees in `value`, as an ID and its family: a string as it
/// decodes, and `null` or `true` as written.
fn model_of(value: Option<&Value>) -> Option<(String, Family)> {
    let id = match value? {
        Value::String(id) => id.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) | Value::Number(_) | Value::Array(_) | Value::Object(_) => return None,
    };
    (!id.is_empty()).then(|| {
        let family = family(&id);
        (id, family)
    })
}

/// The advisor a parser sees: the first tool whose `type` starts with
/// `advisor` in any ASCII case and whose `model` is a string that is not
/// empty.
fn advisor_of(root: &Value) -> Option<(String, Family)> {
    root.get("tools")?.as_array()?.iter().find_map(|tool| {
        let kind = tool.get("type")?.as_str()?;
        let advisor = kind
            .get(..7)
            .is_some_and(|start| start.eq_ignore_ascii_case("advisor"));
        let model = tool
            .get("model")?
            .as_str()
            .filter(|model| !model.is_empty())?;
        advisor.then(|| (model.to_owned(), family(model)))
    })
}

/// Reference [`Thread`] extraction from a parsed JSON root value.
fn thread_of(root: &Value) -> Thread {
    match root.get("thread") {
        None | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => {
            Thread::None
        }
        Some(Value::Array(_)) => Thread::Create,
        Some(thread @ Value::Object(_)) => {
            let continues = thread.get("type").and_then(Value::as_str) == Some("continue");
            match thread.get("previous_message_id").and_then(Value::as_str) {
                Some(previous) if continues && !previous.is_empty() => {
                    Thread::Continue(MessageId::try_from(previous).ok())
                }
                Some(_) | None => Thread::Create,
            }
        }
    }
}

/// The conversation digest of `opening`: the SHA-256 of its bytes, `|` and
/// their count, in base64url, cut to 22 characters.
fn digest_of(opening: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut hash = Sha256::new();
    hash.update(opening);
    hash.update(format!("|{}", opening.len()).as_bytes());
    let bytes = hash.finalize();
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let group = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for at in 0..=chunk.len() {
            text.push(char::from(
                ALPHABET[((group >> (18 - 6 * at)) & 63) as usize],
            ));
        }
    }
    text[..22].to_owned()
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-claude-code-session-id",
        HeaderValue::from_static("0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b"),
    );
    headers
}

/// The body `prepare` sends for `bytes` on the account `NEW_UUID`.
fn sent(bytes: &[u8]) -> Vec<u8> {
    let outgoing = OutgoingBody::new("/v1/x", &HeaderMap::new(), Bytes::copy_from_slice(bytes));
    let account = AccountUuid::try_from(NEW_UUID).unwrap();
    let token = AccessToken::new("token").unwrap();
    prepare(
        &Method::POST,
        &HeaderMap::new(),
        &outgoing,
        &token,
        Some(&account),
        WirePolicy::default(),
    )
    .into_parts()
    .1
    .into_chunks()
    .flat_map(|chunk| chunk.to_vec())
    .collect()
}

/// Reads `body` and compares each fact with what `serde_json` sees in it,
/// and the body sent up with the body. Says which facts were present, so
/// the caller can tell that each was compared on some bodies.
fn compare(index: usize, body: &Body) -> [bool; 5] {
    let shown = String::from_utf8_lossy(&body.bytes);
    let root: Value = serde_json::from_slice(&body.bytes)
        .unwrap_or_else(|error| panic!("body {index} is not JSON ({error}): {shown}"));
    let read = read_request(&headers(), &body.bytes);
    if let Some(key) = body.repeated {
        assert_eq!(read, Err(Error::RepeatedKey(key)), "body {index}: {shown}");
        return [false; 5];
    }
    let facts = read.unwrap_or_else(|error| panic!("body {index} refused ({error}): {shown}"));
    let model = |model: Option<&tug_domain::Model>| {
        model.map(|model| (model.id().as_str().to_owned(), model.family()))
    };
    let what = |fact: &str| format!("{fact} of {index}: {shown}");
    assert_eq!(
        model(facts.model()),
        model_of(root.get("model")),
        "{}",
        what("model")
    );
    let streams = root.get("stream") == Some(&Value::Bool(true));
    assert_eq!(facts.streams(), streams, "{}", what("stream"));
    assert_eq!(
        model(facts.advisor()),
        advisor_of(&root),
        "{}",
        what("advisor")
    );
    let thread = thread_of(&root);
    assert_eq!(facts.thread(), &thread, "{}", what("thread"));
    let continues = matches!(thread, Thread::Continue(_));
    let opening = body.opening.as_deref().filter(|_| !continues);
    let digest = facts.digest().map(|digest| digest.to_string());
    assert_eq!(digest, opening.map(digest_of), "{}", what("digest"));
    compare_sent(index, body);
    [
        facts.model().is_some(),
        facts.streams(),
        facts.advisor().is_some(),
        matches!(facts.thread(), Thread::Continue(Some(_))),
        body.spliced,
    ]
}

/// The body sent up is the client's JSON, with the account's UUID in place
/// of the client's where Claude Code writes one.
fn compare_sent(index: usize, body: &Body) {
    let up = sent(&body.bytes);
    let shown = String::from_utf8_lossy(&body.bytes);
    let up_root: Value = serde_json::from_slice(&up)
        .unwrap_or_else(|error| panic!("sent {index} is not JSON ({error}): {shown}"));
    if body.spliced {
        let user_id = up_root["metadata"]["user_id"].as_str().unwrap();
        let user_id: Value = serde_json::from_str(user_id).unwrap();
        assert_eq!(user_id["account_uuid"], NEW_UUID, "{index}: {shown}");
    } else {
        assert_eq!(up, body.bytes, "{index}: {shown}");
    }
}

#[test]
fn the_scanner_reads_what_a_json_parser_reads() {
    let mut rng = Rng(0x7f4a_7c15_2026_1127);
    let mut seen = [0_usize; 5];
    for index in 0..BODIES {
        let body = generate(&mut rng);
        for (present, seen) in compare(index, &body).into_iter().zip(&mut seen) {
            *seen += usize::from(present);
        }
    }
    // Each fact was read on a good share of the bodies, so the comparison
    // was not empty for any of them.
    assert!(seen.iter().all(|&count| count > BODIES / 20), "{seen:?}");
}

/// Codex model names exercised against `serde_json`.
const CODEX_MODELS: [&str; 6] = [
    "gpt-5.4",
    "gpt-5.3-codex",
    "gpt-5.2-codex",
    "o3-mini",
    "custom-codex-model",
    "",
];

/// Effort values exercised inside `reasoning.effort` (including whitespace,
/// control characters, and empty strings).
const CODEX_EFFORTS: [&str; 7] = [
    "low",
    "medium",
    "high",
    "xhigh",
    "  high  ",
    "x\u{1b}[31mhigh",
    "   ",
];

struct CodexBody {
    bytes: Vec<u8>,
    repeated: Option<RoutedKey>,
}

fn codex_json_string(rng: &mut Rng, text: &str) -> String {
    let mut writer = Writer {
        rng,
        out: Vec::new(),
    };
    writer.string(text, true);
    String::from_utf8(writer.out).unwrap()
}

fn shuffle_pairs<T>(rng: &mut Rng, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        let j = rng.below(i + 1);
        items.swap(i, j);
    }
}

fn generate_codex(rng: &mut Rng) -> CodexBody {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut repeated = None;
    let mut has_model = false;
    let mut has_stream = false;

    if rng.one_in(5) {
        pairs.push((
            "input".to_owned(),
            r#"[{"role":"user","content":"{\"model\":\"decoy\",\"stream\":true,\"reasoning\":{\"effort\":\"decoy\"}}"}]"#.to_owned(),
        ));
    }
    if !rng.one_in(6) {
        let picked = CODEX_MODELS[rng.below(CODEX_MODELS.len())];
        pairs.push(("model".to_owned(), codex_json_string(rng, picked)));
        has_model = true;
    }
    if !rng.one_in(5) {
        let val = match rng.below(4) {
            0 => "true".to_owned(),
            1 => "false".to_owned(),
            2 => "\"true\"".to_owned(),
            _ => "1".to_owned(),
        };
        pairs.push(("stream".to_owned(), val));
        has_stream = true;
    }
    if !rng.one_in(4) {
        pairs.push(("reasoning".to_owned(), codex_reasoning_value(rng)));
    }
    if rng.one_in(3) {
        pairs.push((
            "nested".to_owned(),
            r#"{"model":"nested-decoy","stream":true,"reasoning":{"effort":"nested"}}"#.to_owned(),
        ));
    }
    // Inject a duplicate routed top-level key (`model` or `stream`) on ~10% of bodies.
    if rng.one_in(10) && (has_model || has_stream) {
        let dup_model = has_model && (!has_stream || rng.one_in(2));
        if dup_model {
            pairs.push(("model".to_owned(), codex_json_string(rng, "gpt-5.4")));
            repeated = Some(RoutedKey::Model);
        } else {
            pairs.push(("stream".to_owned(), "false".to_owned()));
            repeated = Some(RoutedKey::Stream);
        }
    }
    shuffle_pairs(rng, &mut pairs);
    CodexBody {
        bytes: write_codex_object(rng, &pairs),
        repeated,
    }
}

fn write_codex_object(rng: &mut Rng, pairs: &[(String, String)]) -> Vec<u8> {
    let mut writer = Writer {
        rng,
        out: Vec::new(),
    };
    writer.ws();
    writer.raw("{");
    for (idx, (key, val)) in pairs.iter().enumerate() {
        if idx > 0 {
            writer.raw(",");
        }
        writer.ws();
        writer.string(key, true);
        writer.ws();
        writer.raw(":");
        writer.ws();
        writer.raw(val);
        writer.ws();
    }
    writer.raw("}");
    writer.ws();
    writer.out
}

fn codex_reasoning_value(rng: &mut Rng) -> String {
    match rng.below(6) {
        0 => "null".to_owned(),
        1 => "\"high\"".to_owned(),
        2 => r#"{"nested":{"effort":"decoy"},"summary":"auto"}"#.to_owned(),
        3 => r#"{"effort":42}"#.to_owned(),
        _ => {
            let effort = CODEX_EFFORTS[rng.below(CODEX_EFFORTS.len())];
            let key = codex_json_string(rng, "effort");
            let val = codex_json_string(rng, effort);
            format!("{{\"nested\":{{\"effort\":\"decoy\"}},{key}:{val}}}")
        }
    }
}

fn codex_effort_of(root: &Value) -> Option<String> {
    let raw = root
        .get("reasoning")?
        .as_object()?
        .get("effort")?
        .as_str()?;
    let capped: String = raw
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take(128)
        .collect();
    let trimmed = capped.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    tug_domain::Text::new(trimmed).map(|t| t.as_str().to_owned())
}

fn compare_codex(index: usize, body: &CodexBody, accept_sse: bool) -> [bool; 4] {
    let shown = String::from_utf8_lossy(&body.bytes);
    let root: Value = serde_json::from_slice(&body.bytes)
        .unwrap_or_else(|error| panic!("codex body {index} is not JSON ({error}): {shown}"));
    let mut hdrs = HeaderMap::new();
    hdrs.insert("session-id", HeaderValue::from_static("codex-diff-sess"));
    if accept_sse {
        hdrs.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
    }
    let codex = tug_providers::provider(tug_domain::Provider::Codex);
    let read = codex.read_request(&hdrs, &body.bytes);
    if let Some(key) = body.repeated {
        assert_eq!(
            read,
            Err(Error::RepeatedKey(key)),
            "codex body {index}: {shown}"
        );
        return [false, false, false, true];
    }
    let facts = read.unwrap_or_else(|e| panic!("codex body {index} refused ({e}): {shown}"));
    let expected_model = root
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    assert_eq!(
        facts.model().map(|m| m.id().as_str().to_owned()),
        expected_model,
        "codex model mismatch on {index}: {shown}"
    );
    let expected_stream = accept_sse || root.get("stream") == Some(&Value::Bool(true));
    assert_eq!(
        facts.streams(),
        expected_stream,
        "codex stream mismatch on {index}: {shown}"
    );
    assert_eq!(
        facts.effort().map(|t| t.as_str().to_owned()),
        codex_effort_of(&root),
        "codex effort mismatch on {index}: {shown}"
    );
    [
        facts.model().is_some(),
        facts.streams(),
        facts.effort().is_some(),
        false,
    ]
}

#[test]
fn codex_scanner_reads_what_a_json_parser_reads() {
    const CODEX_BODIES: usize = 2_000;
    let mut rng = Rng(0x517c_c1b7_2722_0a95);
    let mut seen = [0_usize; 4];
    for index in 0..CODEX_BODIES {
        let body = generate_codex(&mut rng);
        let accept_sse = rng.one_in(5);
        for (present, count) in compare_codex(index, &body, accept_sse)
            .into_iter()
            .zip(&mut seen)
        {
            *count += usize::from(present);
        }
    }
    assert!(
        seen.iter().all(|&count| count > CODEX_BODIES / 20),
        "codex differential generator under-covered facts: {seen:?}"
    );
}
