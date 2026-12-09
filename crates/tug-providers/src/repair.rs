//! The repair of tool blocks a client left without their pair.
//!
//! Anthropic refuses, with a 400 that no resend cures, a request where a
//! `tool_use` is not answered by a `tool_result` in the very next message, or a
//! `tool_result` has no `tool_use` in the message right before it. A client
//! that compacts a conversation or loses a tool call midway can leave either,
//! and the session is then stuck. The repair removes the unpaired blocks and
//! never adds one.
//!
//! This is the one place the crate reads a whole request body: a body with tool
//! blocks is validated whole, and its message list is read as byte ranges. It
//! writes the bytes before and after the message list unchanged, leaves
//! untouched messages as they arrived, and rewrites only the `content` array of
//! each modified message.

mod check;

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use self::check::Check;
use crate::json::{self, Kind};

/// Only a body whose target holds this is a messages request: `/v1/messages`
/// and `/v1/messages/count_tokens`.
const MESSAGES_PATH: &str = "/v1/messages";

/// A body with neither marker has no tool block and is not read.
const TOOL_USE_MARKER: &[u8] = b"\"tool_use\"";
const TOOL_RESULT_MARKER: &[u8] = b"\"tool_result\"";

/// How many passes the repair makes at most. Each pass only removes, so it ends
/// long before this.
const MAX_PASSES: usize = 1_000;

/// The body with its unpaired tool blocks removed, or `None` to send it as it
/// came: when the target is not a messages path, the content type names no
/// JSON, the body has no tool block, is not JSON, has no message list, is a
/// thread `continue`, or has nothing unpaired.
///
/// A `continue` carries only its turn's delta, which after a tool call opens
/// with a `tool_result` whose `tool_use` is in the thread upstream. Read as a
/// whole conversation that looks unpaired, and stripping it left a body that
/// Anthropic refused on every continue.
pub(crate) fn repair(target: &str, content_type: Option<&[u8]>, body: &[u8]) -> Option<Vec<u8>> {
    // ASCII case-insensitive substring check for `"json"`.
    let json_type = content_type.is_none_or(|kind| {
        kind.is_empty()
            || kind
                .windows(4)
                .any(|word| word.eq_ignore_ascii_case(b"json"))
    });
    if body.is_empty() || !target.contains(MESSAGES_PATH) || !json_type {
        return None;
    }
    let marked = crate::request::contains(body, TOOL_USE_MARKER)
        || crate::request::contains(body, TOOL_RESULT_MARKER);
    if !marked || check::check(body) == Check::Leave {
        return None;
    }
    // The body is valid JSON, and something in it may be unpaired, or the
    // check could not read it: read it whole. The list and the thread are
    // read again here because the check gives up on a string `serde_json`
    // will not read as text, such as one with bytes that are not UTF-8.
    let root = json::root(body);
    let list = json::member(body, &root, "messages")
        .filter(|list| json::kind(body, list) == Kind::Array)?;
    let is_continue = json::member(body, &root, "thread")
        .filter(|thread| json::kind(body, thread) == Kind::Object)
        .and_then(|thread| json::member(body, &thread, "type"))
        .is_some_and(|kind| json::is_text(body, &kind, "continue"));
    if is_continue {
        return None;
    }
    let mut messages: Vec<Message<'_>> = json::elements(body, &list)
        .map(|message| Message::read(body, message))
        .collect();
    let mut changed = false;
    for _ in 0..MAX_PASSES {
        if !prune_once(&mut messages) {
            break;
        }
        changed = true;
    }
    changed.then(|| write(body, &list, &messages))
}

/// One message of the list, as ranges of the body.
#[derive(Debug)]
struct Message<'b> {
    raw: Range<usize>,
    role: Role<'b>,
    content: Content<'b>,
}

#[derive(Debug)]
enum Content<'b> {
    /// A `content` array. `edited` once its blocks differ from the bytes.
    Blocks {
        span: Range<usize>,
        blocks: Vec<Block<'b>>,
        edited: bool,
    },
    /// A `content` string.
    Text(Range<usize>),
    /// No content, or one of another kind. Never emptied or merged.
    Other,
}

#[derive(Debug, Clone)]
struct Block<'b> {
    raw: BlockBytes,
    kind: BlockKind<'b>,
}

#[derive(Debug, Clone)]
enum BlockBytes {
    /// A block as it came.
    Raw(Range<usize>),
    /// A string content turned into a text block by a merge: the range of
    /// the string, quotes included.
    Text(Range<usize>),
}

#[derive(Debug, Clone)]
enum BlockKind<'b> {
    ToolUse(Cow<'b, str>),
    ToolResult(Cow<'b, str>),
    Other,
}

/// A message's role as far as merging can tell two apart: `prev.role &&
/// prev.role === msg.role`.
#[derive(Debug)]
enum Role<'b> {
    Text(Cow<'b, str>),
    True,
    Number(f64),
    /// Absent, falsy, or an object or array, which equals nothing.
    Unequal,
}

impl<'b> Message<'b> {
    fn read(body: &'b [u8], raw: Range<usize>) -> Message<'b> {
        if json::kind(body, &raw) != Kind::Object {
            return Message {
                raw,
                role: Role::Unequal,
                content: Content::Other,
            };
        }
        let role =
            json::member(body, &raw, "role").map_or(Role::Unequal, |role| Role::read(body, &role));
        let content = match json::member(body, &raw, "content") {
            Some(span) if json::kind(body, &span) == Kind::Array => Content::Blocks {
                blocks: json::elements(body, &span)
                    .map(|block| Block::read(body, block))
                    .collect(),
                span,
                edited: false,
            },
            Some(span) if json::kind(body, &span) == Kind::String => Content::Text(span),
            Some(_) | None => Content::Other,
        };
        Message { raw, role, content }
    }

    /// The tool IDs of the blocks of `kind` in this message.
    fn ids(&self, want_use: bool) -> HashSet<&str> {
        let Content::Blocks { blocks, .. } = &self.content else {
            return HashSet::new();
        };
        blocks
            .iter()
            .filter_map(|block| match (&block.kind, want_use) {
                (BlockKind::ToolUse(id), true) | (BlockKind::ToolResult(id), false) => {
                    Some(id.as_ref())
                }
                (BlockKind::ToolUse(_) | BlockKind::ToolResult(_) | BlockKind::Other, _) => None,
            })
            .collect()
    }

    fn is_empty_list(&self) -> bool {
        matches!(&self.content, Content::Blocks { blocks, .. } if blocks.is_empty())
    }

    /// Whether the content reads as blocks: a list, or a string, which becomes
    /// one text block.
    fn has_blocks(&self) -> bool {
        match &self.content {
            Content::Blocks { .. } | Content::Text(_) => true,
            Content::Other => false,
        }
    }

    /// Appends `next`'s blocks to this message's, its content becoming a list
    /// written anew. Both have blocks, as [`Message::has_blocks`] says.
    fn absorb(&mut self, next: Message<'b>) {
        let content = std::mem::replace(&mut self.content, Content::Other);
        let (span, mut blocks) = match content {
            Content::Blocks { span, blocks, .. } => (span, blocks),
            Content::Text(span) => (span.clone(), vec![Block::text(span)]),
            Content::Other => return,
        };
        match next.content {
            Content::Blocks { blocks: more, .. } => blocks.extend(more),
            Content::Text(text) => blocks.push(Block::text(text)),
            Content::Other => {}
        }
        self.content = Content::Blocks {
            span,
            blocks,
            edited: true,
        };
    }
}

impl<'b> Block<'b> {
    /// A string content as one text block, `{ type: 'text', text: content }`.
    fn text(span: Range<usize>) -> Block<'b> {
        Block {
            raw: BlockBytes::Text(span),
            kind: BlockKind::Other,
        }
    }

    fn read(body: &'b [u8], raw: Range<usize>) -> Block<'b> {
        let kind = if json::kind(body, &raw) == Kind::Object {
            BlockKind::read(body, &raw)
        } else {
            BlockKind::Other
        };
        Block {
            raw: BlockBytes::Raw(raw),
            kind,
        }
    }
}

impl<'b> BlockKind<'b> {
    /// A `tool_use` with a string `id`, a `tool_result` with a string
    /// `tool_use_id`, or another block, which is always kept.
    fn read(body: &'b [u8], block: &Range<usize>) -> BlockKind<'b> {
        let id = |key: &str| json::member(body, block, key).and_then(|id| json::text(body, &id));
        match json::member(body, block, "type")
            .and_then(|kind| json::text(body, &kind))
            .as_deref()
        {
            Some("tool_use") => id("id").map_or(BlockKind::Other, BlockKind::ToolUse),
            Some("tool_result") => {
                id("tool_use_id").map_or(BlockKind::Other, BlockKind::ToolResult)
            }
            Some(_) | None => BlockKind::Other,
        }
    }
}

impl<'b> Role<'b> {
    fn read(body: &'b [u8], role: &Range<usize>) -> Role<'b> {
        match json::kind(body, role) {
            Kind::String => json::text(body, role).map_or(Role::Unequal, Role::Text),
            Kind::Scalar => {
                let raw = body.get(role.clone()).unwrap_or_default();
                if raw == b"true" {
                    return Role::True;
                }
                let number = std::str::from_utf8(raw)
                    .ok()
                    .and_then(|text| text.parse::<f64>().ok());
                number.map_or(Role::Unequal, Role::Number)
            }
            Kind::Object | Kind::Array => Role::Unequal,
        }
    }

    fn same(&self, other: &Role<'_>) -> bool {
        match (self, other) {
            (Role::Text(a), Role::Text(b)) => !a.is_empty() && a == b,
            (Role::True, Role::True) => true,
            (Role::Number(a), Role::Number(b)) => *a != 0.0 && a == b,
            (Role::Text(_) | Role::True | Role::Number(_) | Role::Unequal, _) => false,
        }
    }
}

/// One pass: strip the unpaired blocks of each message in order, each judged
/// against its neighbours as they stand at that moment, drop the messages left
/// with an empty list, and merge same-role neighbours when a message was
/// dropped. Whether the pass changed anything.
fn prune_once(messages: &mut Vec<Message<'_>>) -> bool {
    let mut changed = false;
    for i in 0..messages.len() {
        let (before, rest) = messages.split_at_mut(i);
        let Some((message, after)) = rest.split_first_mut() else {
            continue;
        };
        let answered = after
            .first()
            .map(|next| next.ids(false))
            .unwrap_or_default();
        let grounded = before
            .last()
            .map(|previous| previous.ids(true))
            .unwrap_or_default();
        if let Content::Blocks { blocks, edited, .. } = &mut message.content {
            let count = blocks.len();
            blocks.retain(|block| match &block.kind {
                BlockKind::ToolUse(id) => answered.contains(id.as_ref()),
                BlockKind::ToolResult(id) => grounded.contains(id.as_ref()),
                BlockKind::Other => true,
            });
            if blocks.len() != count {
                *edited = true;
                changed = true;
            }
        }
    }
    let count = messages.len();
    messages.retain(|message| !message.is_empty_list());
    if messages.len() != count {
        coalesce(messages);
        changed = true;
    }
    changed
}

/// Merges each message into the one before it when both have the same role and
/// both contents read as blocks.
///
/// One pass, moving each message once and extending the target message in
/// place so a long run of same-role messages merges in linear time.
fn coalesce(messages: &mut Vec<Message<'_>>) {
    let mut kept: Vec<Message<'_>> = Vec::with_capacity(messages.len());
    for message in messages.drain(..) {
        if let Some(previous) = kept.last_mut()
            && previous.role.same(&message.role)
            && previous.has_blocks()
            && message.has_blocks()
        {
            previous.absorb(message);
        } else {
            kept.push(message);
        }
    }
    *messages = kept;
}

/// The body with its message list written from `messages`.
fn write(body: &[u8], list: &Range<usize>, messages: &[Message<'_>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    out.extend_from_slice(body.get(..list.start).unwrap_or_default());
    out.push(b'[');
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_message(&mut out, body, message);
    }
    out.push(b']');
    out.extend_from_slice(body.get(list.end..).unwrap_or_default());
    out
}

fn write_message(out: &mut Vec<u8>, body: &[u8], message: &Message<'_>) {
    let Content::Blocks {
        span,
        blocks,
        edited: true,
    } = &message.content
    else {
        out.extend_from_slice(body.get(message.raw.clone()).unwrap_or_default());
        return;
    };
    out.extend_from_slice(body.get(message.raw.start..span.start).unwrap_or_default());
    out.push(b'[');
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        match &block.raw {
            BlockBytes::Raw(range) => {
                out.extend_from_slice(body.get(range.clone()).unwrap_or_default())
            }
            // `{ type: 'text', text: content }`.
            BlockBytes::Text(range) => {
                out.extend_from_slice(br#"{"type":"text","text":"#);
                out.extend_from_slice(body.get(range.clone()).unwrap_or_default());
                out.push(b'}');
            }
        }
    }
    out.push(b']');
    out.extend_from_slice(body.get(span.end..message.raw.end).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const JSON_TYPE: Option<&[u8]> = Some(b"application/json");

    fn run(body: &str) -> Option<Value> {
        repair("/v1/messages", JSON_TYPE, body.as_bytes())
            .map(|out| serde_json::from_slice(&out).unwrap())
    }

    #[test]
    fn each_fixture_case_gives_the_expected_json() {
        // Expected outputs from fixtures/anthropic/tool-pair-repair.json.
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/tool-pair-repair.json"
        ))
        .unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 15);
        for case in cases {
            let body = case["body"].as_str().unwrap();
            let target = case["url"].as_str().unwrap();
            let kind = case["content_type"].as_str().map(str::as_bytes);
            let got = repair(target, kind, body.as_bytes());
            match case["out"].as_str() {
                None => assert!(got.is_none(), "{} changed the body", case["name"]),
                Some(want) => {
                    let got: Value = serde_json::from_slice(&got.unwrap()).unwrap();
                    let want: Value = serde_json::from_str(want).unwrap();
                    assert_eq!(got, want, "{}", case["name"]);
                }
            }
        }
    }

    #[test]
    fn each_fixture_case_goes_up_byte_for_byte_as_it_did_before_the_one_pass_merge() {
        // tool-pair-repair-sent.json holds the bytes the repair sent for
        // each case before same-role messages were merged in one pass.
        let cases: Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/tool-pair-repair.json"
        ))
        .unwrap();
        let sent: Value = serde_json::from_str(include_str!(
            "../../../fixtures/anthropic/tool-pair-repair-sent.json"
        ))
        .unwrap();
        let (cases, sent) = (
            cases["cases"].as_array().unwrap(),
            sent["cases"].as_array().unwrap(),
        );
        assert_eq!(cases.len(), sent.len());
        for (case, sent) in cases.iter().zip(sent) {
            assert_eq!(case["name"], sent["name"]);
            let kind = case["content_type"].as_str().map(str::as_bytes);
            let got = repair(
                case["url"].as_str().unwrap(),
                kind,
                case["body"].as_str().unwrap().as_bytes(),
            );
            let got = got.map(|bytes| String::from_utf8(bytes).unwrap());
            assert_eq!(got.as_deref(), sent["sent"].as_str(), "{}", case["name"]);
        }
    }

    /// One message the repair empties, then same-role messages up to `size`
    /// bytes, which all merge into one.
    fn same_role(size: usize) -> String {
        let mut body = String::from(
            r#"{"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"x"}]}"#,
        );
        while body.len() < size {
            body.push_str(r#",{"role":"user","content":"a"}"#);
        }
        body.push_str("]}");
        body
    }

    /// How long `repair` takes on `body`, which it must change.
    fn repaired_in(body: &str) -> std::time::Duration {
        let started = std::time::Instant::now();
        assert!(repair("/v1/messages", JSON_TYPE, body.as_bytes()).is_some());
        started.elapsed()
    }

    #[test]
    fn a_long_run_of_same_role_messages_merges_in_one_pass() {
        // Linear-time regression check: a release build repairs 2 MB in about
        // 16 ms; the bound here allows for an unoptimized build on a busy
        // machine, and the ratio of two sizes verifies linear scaling.
        let body = same_role(2 * 1024 * 1024);
        let out = repair("/v1/messages", JSON_TYPE, body.as_bytes()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        let messages = out["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        let blocks = messages[0]["content"].as_array().unwrap();
        assert_eq!(
            blocks.len(),
            body.matches(r#"{"role":"user","content":"a"}"#).count()
        );
        assert!(blocks.iter().all(|block| block["text"] == "a"));
        let small = same_role(256 * 1024);
        let (small, large) = (repaired_in(&small), repaired_in(&body));
        let bound = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(3)
        } else {
            std::time::Duration::from_millis(250)
        };
        assert!(large < bound, "2 MB took {large:?}");
        assert!(
            large < small * 24,
            "2 MB took {large:?}, 256 KB took {small:?}: eight times the bytes"
        );
    }

    /// Claude Code's shape: an assistant turn with a text and a tool call,
    /// then a user turn with its result, repeated up to `size` bytes.
    fn paired(size: usize) -> String {
        let mut body = String::from(
            r#"{"model":"claude-opus-5-5","stream":true,"messages":[{"role":"user","content":"start"}"#,
        );
        let mut n = 0;
        while body.len() < size {
            body.push_str(&format!(
                r#",{{"role":"assistant","content":[{{"type":"text","text":"step {n}"}},{{"type":"tool_use","id":"toolu_{n}","name":"Bash","input":{{"command":"ls -la /tmp/some/dir"}}}}]}},{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_{n}","content":"total 0\ndrwxr-xr-x  2 u  g  64 Nov 27 10:00 .\n"}}]}}"#
            ));
            n += 1;
        }
        body.push_str("]}");
        body
    }

    /// The best of `runs` timings of `f`.
    fn best(runs: usize, mut f: impl FnMut()) -> std::time::Duration {
        (0..runs)
            .map(|_| {
                let started = std::time::Instant::now();
                f();
                started.elapsed()
            })
            .min()
            .unwrap()
    }

    #[test]
    fn a_paired_body_costs_a_fraction_of_one_the_repair_rewrites() {
        // Every body with tool blocks is checked, and nearly all need no
        // repair. The check once read every message and block into lists
        // and built two hash sets for each message, which is what a repair
        // needs too, so a paired body cost what a repaired one did: 13,947
        // allocations and 7.35 ms for 1 MB in a release build, against 0.8 ms
        // to validate the same bytes. It now reads IDs in the pass that
        // validates, into arrays on the stack. No test here can count
        // allocations, since a counting allocator needs `unsafe`; the time
        // follows them, and comparing two bodies in one build holds in an
        // unoptimized build as in a release one.
        let body = paired(1024 * 1024);
        let unpaired = format!(
            r#"{},{{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_orphan","name":"Bash","input":{{}}}}]}}]}}"#,
            &body[..body.len() - 2]
        );
        let check = best(5, || {
            assert!(repair("/v1/messages", JSON_TYPE, body.as_bytes()).is_none());
        });
        let rewrite = best(3, || {
            assert!(repair("/v1/messages", JSON_TYPE, unpaired.as_bytes()).is_some());
        });
        assert!(
            check * 2 < rewrite,
            "checking took {check:?}, rewriting {rewrite:?}"
        );
    }

    #[test]
    fn the_bytes_around_a_repaired_message_are_kept_as_sent() {
        let body = "{\"model\": \"claude\",\n \"messages\": [{\"role\":\"user\",\"content\":\"go\"}, {\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"},{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"a\",\"input\":{\"z\":1,\"a\":2}}]}],\n \"tools\": [{\"name\":\"a\",\"input_schema\":{\"z\":1,\"a\":2}}]}";
        let out =
            String::from_utf8(repair("/v1/messages", JSON_TYPE, body.as_bytes()).unwrap()).unwrap();
        assert!(out.starts_with(
            "{\"model\": \"claude\",\n \"messages\": [{\"role\":\"user\",\"content\":\"go\"},"
        ));
        assert!(
            out.ends_with("],\n \"tools\": [{\"name\":\"a\",\"input_schema\":{\"z\":1,\"a\":2}}]}")
        );
        assert!(out.contains(r#"{"role":"assistant","content":[{"type":"text","text":"ok"}]}"#));
    }

    #[test]
    fn a_merge_turns_a_string_content_into_a_text_block() {
        let out = run(r#"{"messages":[{"role":"user","content":"a"},{"role":"assistant","content":[{"type":"tool_use","id":"x","name":"n","input":{}}]},{"role":"user","content":"b"}]}"#).unwrap();
        let want: Value = serde_json::from_str(r#"{"messages":[{"role":"user","content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}]}"#).unwrap();
        assert_eq!(out, want);
    }

    #[test]
    fn bodies_it_must_not_touch_are_left_alone() {
        let orphan = r#"{"model":"x","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"toolu_z","name":"a","input":{}}]}]}"#;
        assert!(repair("/v1/complete", JSON_TYPE, orphan.as_bytes()).is_none());
        assert!(repair("/v1/messages", Some(b"text/plain"), orphan.as_bytes()).is_none());
        assert!(repair("/v1/messages", None, orphan.as_bytes()).is_some());
        assert!(repair("/v1/messages", JSON_TYPE, b"not json at all \"tool_use\"").is_none());
        assert!(repair("/v1/messages", JSON_TYPE, b"").is_none());
        let truncated = &orphan[..orphan.len() - 1];
        assert!(repair("/v1/messages", JSON_TYPE, truncated.as_bytes()).is_none());
    }

    #[test]
    fn the_check_refuses_what_json_parse_refuses_and_leaves_a_continue_it_cannot_read() {
        // A raw control character in a key is invalid JSON and must not be
        // accepted when skipping string bytes.
        let control = b"{\"messages\":[{\"role\":\"user\",\"c\x08ntent\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_9\"}]}]}";
        assert!(repair("/v1/messages", JSON_TYPE, control).is_none());
        // Non-UTF-8 bytes inside a thread `continue` still leave the continue
        // untouched.
        let continued = b"{\"messages\":[{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_x\xe5y\",\"content\":\"done\"}]}],\"thread\":{\"type\":\"continue\",\"previous_message_id\":\"msg_01abc\"}}";
        assert!(repair("/v1/messages", JSON_TYPE, continued).is_none());
        // The same orphan in a non-continue body is repaired with lossy UTF-8
        // ID comparison.
        let orphaned = b"{\"messages\":[{\"role\":\"user\",\"content\":\"go\"},{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_x\xe5y\",\"content\":\"done\"}]}]}";
        let out: Value =
            serde_json::from_slice(&repair("/v1/messages", JSON_TYPE, orphaned).unwrap()).unwrap();
        assert_eq!(out["messages"].as_array().unwrap().len(), 1);
    }
}
