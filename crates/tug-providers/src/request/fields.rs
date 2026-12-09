//! Single-pass scanner for top-level request fields (`model`, `stream`,
//! `thread`, `tools`, `output_config`, and `reasoning`).
//!
//! Decodes JSON string escapes when matching keys (so `"\u006dodel"` matches
//! `model`) and walks to the end of the root object to reject duplicate routed
//! keys (`model`, `stream`, `messages`, `tools`, `thread`, `metadata`).

use std::ops::Range;

use crate::bits::BitStack;
use crate::json::{closing_quote, inner_is};
use crate::request::RoutedKey;

/// The root keys the walk reads, with their names.
const ROOT_KEYS: [(&str, RoutedKey); 6] = [
    ("model", RoutedKey::Model),
    ("stream", RoutedKey::Stream),
    ("messages", RoutedKey::Messages),
    ("tools", RoutedKey::Tools),
    ("thread", RoutedKey::Thread),
    ("metadata", RoutedKey::Metadata),
];

/// Value range captured for one top-level field (between quotes for a string,
/// or raw source bytes for a scalar such as `true`). String escapes remain
/// undecoded for the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) value: Range<usize>,
    pub(super) scalar: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct TopLevel {
    pub(super) model: Option<Found>,
    pub(super) stream: Option<Found>,
    /// Where the root's `thread` value starts. `Some(None)` when the key was
    /// read and the body ended before its value.
    pub(super) thread: Option<Option<usize>>,
    /// Where the root's `tools` value starts, the same way.
    pub(super) tools: Option<Option<usize>>,
    /// Start offset of root `output_config` (first occurrence, used for
    /// display-only reasoning effort and never rejected on duplicates).
    pub(super) output_config: Option<usize>,
    /// Start offset of root `reasoning` (first occurrence, used for
    /// display-only Codex `reasoning.effort` and never rejected on duplicates).
    pub(super) reasoning: Option<usize>,
}

/// Scans the root object of `body` for top-level routed fields, returning an
/// error on the first duplicate [`RoutedKey`].
///
/// Walks until the root object closes, skipping string contents to their
/// closing quotes. Fields are recorded only when their values close cleanly,
/// so truncated or non-JSON inputs never fail unexpectedly.
pub(super) fn top_level(body: &[u8]) -> Result<TopLevel, RoutedKey> {
    walk_top_level(body, false)
}

/// Top-level scan for a Codex Responses API request: refuses repeated `model`
/// or `stream`, and records the start of `reasoning` for display effort.
pub(super) fn top_level_codex(body: &[u8]) -> Result<TopLevel, RoutedKey> {
    walk_top_level(body, true)
}

fn walk_top_level(body: &[u8], codex: bool) -> Result<TopLevel, RoutedKey> {
    let mut walk = Walk {
        codex,
        ..Walk::default()
    };
    let mut i = 0;
    while i < body.len() && !walk.root_closed {
        i = walk.step(body, i)?;
    }
    Ok(walk.found)
}

#[derive(Debug, Default)]
struct Walk {
    codex: bool,
    /// One bit for each open container: set for an object.
    is_object: BitStack,
    awaiting_key: bool,
    /// The last key read in the current object, when it is a root key the
    /// walk reads.
    key: Option<RoutedKey>,
    /// Set when the last root key was `output_config` or `reasoning` and its
    /// value has not started yet.
    awaiting_effort_parent: Option<EffortParent>,
    /// The root keys read so far, one bit each in the order of [`ROOT_KEYS`].
    seen: u8,
    /// A scalar value being read: its field and its first byte.
    scalar: Option<(RoutedKey, usize)>,
    root_closed: bool,
    found: TopLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffortParent {
    OutputConfig,
    Reasoning,
}

impl Walk {
    /// Reads the byte at `i`, and a whole string when one starts there, and
    /// says where to read next.
    fn step(&mut self, body: &[u8], i: usize) -> Result<usize, RoutedKey> {
        let b = body.get(i).copied().unwrap_or(b' ');
        if let Some((field, start)) = self.scalar {
            // A scalar ends at the first byte that cannot be part of it, and
            // that byte still counts as structure.
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                return Ok(i + 1);
            }
            self.keep(field, start..i, true);
            self.scalar = None;
        }
        match b {
            b'"' => return self.string(body, i),
            b'{' | b'[' => {
                self.mark_start(i);
                self.is_object.push(b == b'{');
                self.awaiting_key = b == b'{';
                if b == b'{' {
                    self.key = None;
                    self.awaiting_effort_parent = None;
                }
            }
            b'}' | b']' => {
                self.is_object.pop();
                self.key = None;
                self.awaiting_effort_parent = None;
                self.root_closed = self.is_object.len() == 0;
            }
            b':' => self.awaiting_key = false,
            b',' => self.awaiting_key = self.is_object.top() == Some(true),
            b' ' | b'\t' | b'\n' | b'\r' => {}
            _ => {
                self.mark_start(i);
                self.scalar = self.wanted().map(|field| (field, i));
            }
        }
        Ok(i + 1)
    }

    /// Reads the string that opens at `open`, and says where to read next.
    fn string(&mut self, body: &[u8], open: usize) -> Result<usize, RoutedKey> {
        let is_key = self.awaiting_key && self.is_object.top() == Some(true);
        if !is_key {
            self.mark_start(open);
        }
        let value_of = if is_key { None } else { self.wanted() };
        let Some(close) = closing_quote(body, open) else {
            return Ok(body.len());
        };
        let inner = open + 1..close;
        if is_key {
            self.key = None;
            self.awaiting_effort_parent = None;
            if self.at_root() {
                self.read_key(body.get(inner).unwrap_or_default())?;
            }
        } else if let Some(field) = value_of {
            self.keep(field, inner, false);
        }
        Ok(close + 1)
    }

    /// Takes the root key with `inner` bytes, decoded. A second of one that
    /// is routed on ends the walk.
    fn read_key(&mut self, inner: &[u8]) -> Result<(), RoutedKey> {
        let keys = if self.codex {
            &ROOT_KEYS[..2]
        } else {
            &ROOT_KEYS[..]
        };
        let Some((bit, key)) = keys
            .iter()
            .enumerate()
            .find(|(_, (name, _))| inner_is(inner, name))
            .map(|(bit, &(_, key))| (1_u8 << bit, key))
        else {
            if !self.codex && self.found.output_config.is_none() && inner_is(inner, "output_config")
            {
                self.awaiting_effort_parent = Some(EffortParent::OutputConfig);
            } else if self.codex && self.found.reasoning.is_none() && inner_is(inner, "reasoning") {
                self.awaiting_effort_parent = Some(EffortParent::Reasoning);
            }
            return Ok(());
        };
        if self.seen & bit != 0 {
            return Err(key);
        }
        self.seen |= bit;
        self.key = Some(key);
        match key {
            RoutedKey::Thread => self.found.thread = Some(None),
            RoutedKey::Tools => self.found.tools = Some(None),
            RoutedKey::Model
            | RoutedKey::Stream
            | RoutedKey::Messages
            | RoutedKey::Metadata
            | RoutedKey::ToolType
            | RoutedKey::ToolModel
            | RoutedKey::ThreadType
            | RoutedKey::ThreadPreviousMessage => {}
        }
        Ok(())
    }

    fn at_root(&self) -> bool {
        self.is_object.len() == 1 && self.is_object.get(0) == Some(true)
    }

    /// The field whose value is next, when the walk is at the root, just past
    /// the field's key and colon, and the field has no value yet.
    fn wanted(&self) -> Option<RoutedKey> {
        let field = self.key.filter(|_| self.at_root() && !self.awaiting_key)?;
        let pending = match field {
            RoutedKey::Model => self.found.model.is_none(),
            RoutedKey::Stream => self.found.stream.is_none(),
            RoutedKey::Messages
            | RoutedKey::Tools
            | RoutedKey::Thread
            | RoutedKey::Metadata
            | RoutedKey::ToolType
            | RoutedKey::ToolModel
            | RoutedKey::ThreadType
            | RoutedKey::ThreadPreviousMessage => false,
        };
        pending.then_some(field)
    }

    /// Notes `at` as where the `thread`, `tools`, `output_config`, or
    /// `reasoning` value starts, when the value being read is one of those
    /// and has no start yet.
    fn mark_start(&mut self, at: usize) {
        if !self.at_root() || self.awaiting_key {
            return;
        }
        if let Some(parent) = self.awaiting_effort_parent.take() {
            match parent {
                EffortParent::OutputConfig => {
                    if self.found.output_config.is_none() {
                        self.found.output_config = Some(at);
                    }
                }
                EffortParent::Reasoning => {
                    if self.found.reasoning.is_none() {
                        self.found.reasoning = Some(at);
                    }
                }
            }
            return;
        }
        let slot = match self.key {
            Some(RoutedKey::Thread) => &mut self.found.thread,
            Some(RoutedKey::Tools) => &mut self.found.tools,
            Some(_) | None => return,
        };
        if let Some(start @ None) = slot {
            *start = Some(at);
        }
    }

    fn keep(&mut self, field: RoutedKey, value: Range<usize>, scalar: bool) {
        let slot = match field {
            RoutedKey::Model => &mut self.found.model,
            RoutedKey::Stream => &mut self.found.stream,
            RoutedKey::Messages
            | RoutedKey::Tools
            | RoutedKey::Thread
            | RoutedKey::Metadata
            | RoutedKey::ToolType
            | RoutedKey::ToolModel
            | RoutedKey::ThreadType
            | RoutedKey::ThreadPreviousMessage => return,
        };
        slot.get_or_insert(Found { value, scalar });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(body: &str) -> Option<String> {
        let found = top_level(body.as_bytes()).ok()?.model?;
        Some(body.get(found.value)?.to_owned())
    }

    fn streams(body: &str) -> bool {
        top_level(body.as_bytes())
            .ok()
            .and_then(|top| top.stream)
            .is_some_and(|found| found.scalar && body.get(found.value) == Some("true"))
    }

    #[test]
    fn the_top_level_model_is_read_and_a_nested_one_is_not() {
        // "parseRequestModel reads the top-level model" and the two decoy
        // cases.
        assert_eq!(
            model(r#"{"model":"claude-fable-5","max_tokens":1}"#).as_deref(),
            Some("claude-fable-5")
        );
        assert_eq!(
            model(r#"{ "model" : "claude-opus-4-8" }"#).as_deref(),
            Some("claude-opus-4-8")
        );
        assert_eq!(model(r#"{"max_tokens":1}"#), None);
        assert_eq!(model(""), None);
        let decoy = r#"{"messages":[{"role":"user","content":"here is json: {\"model\":\"DECOY\"}"}],"system":[{"type":"text","text":"\"model\": \"ALSO-DECOY\""}],"model":"claude-fable-5"}"#;
        assert_eq!(model(decoy).as_deref(), Some("claude-fable-5"));
        assert_eq!(
            model(r#"{"metadata":{"model":"nested-decoy"},"model":"claude-opus-4-8"}"#).as_deref(),
            Some("claude-opus-4-8")
        );
    }

    #[test]
    fn the_stream_field_counts_only_as_the_literal_true() {
        // "parseRequestStream reads only the top-level stream field".
        assert!(streams(r#"{"model":"m","stream":true}"#));
        assert!(streams(r#"{"model":"m","stream": true ,"input":[]}"#));
        assert!(!streams(r#"{"model":"m","stream":false}"#));
        assert!(!streams(r#"{"model":"m","stream":"true"}"#));
        assert!(!streams(r#"{"model":"m","messages":[{"stream":true}]}"#));
        assert!(!streams(r#"{"model":"m","stream":true"#));
    }

    #[test]
    fn a_scalar_model_and_odd_bodies_parse_correctly() {
        // The finder keeps a scalar's source text, so `"model": null` names the
        // model "null" too.
        assert_eq!(model(r#"{"model": null, "x": 1}"#).as_deref(), Some("null"));
        // The root closes: nothing after it is read.
        assert_eq!(model(r#"{"a":1} {"model":"late"}"#), None);
        // A stray closer at the start ends the walk at once.
        assert_eq!(model(r#"]{"model":"x"}"#), None);
        // The value's escapes are left for the caller to decode.
        let escaped = r#"{"model":"claude-~u006fpus"}"#.replace('~', "\\");
        assert_eq!(
            model(&escaped).as_deref(),
            Some(r"claude-~u006fpus".replace('~', "\\").as_str())
        );
        // A root array has no fields.
        assert_eq!(model(r#"[{"model":"x"}]"#), None);
        // A truncated value names nothing.
        assert_eq!(model(r#"{"model":"claude-op"#), None);
    }

    #[test]
    fn a_repeated_root_key_is_reported_and_a_nested_one_is_not() {
        let repeated = |body: &str| top_level(body.as_bytes()).err();
        assert_eq!(
            repeated(r#"{"model":"a","model":"b"}"#),
            Some(RoutedKey::Model)
        );
        assert_eq!(
            repeated(&r#"{"metadata":{},"~u006detadata":{}}"#.replace('~', "\\")),
            Some(RoutedKey::Metadata)
        );
        assert_eq!(repeated(r#"{"x":{"model":1,"model":2},"model":3}"#), None);
        assert_eq!(repeated(r#"{"x":1,"x":2}"#), None);
        // Past the root's end nothing is read, as before.
        assert_eq!(repeated(r#"{"model":"a"} {"model":"b"}"#), None);
    }

    #[test]
    fn where_the_thread_and_the_tools_start_is_noted() {
        let body = r#"{"tools" : [1], "thread":{"type":"create"}}"#;
        let top = top_level(body.as_bytes()).unwrap();
        assert_eq!(top.tools, Some(body.find('[')));
        assert_eq!(top.thread, Some(body.find("{\"type")));
        let cut = top_level(br#"{"thread":"#).unwrap();
        assert_eq!(cut.thread, Some(None));
        assert_eq!(top_level(br#"{"a":{"thread":1}}"#).unwrap().thread, None);
    }

    #[test]
    fn a_deeply_nested_body_is_walked_without_losing_the_root() {
        let deep = format!(
            r#"{{"a":{}1{},"model":"m","stream":true}}"#,
            "[".repeat(5_000),
            "]".repeat(5_000)
        );
        assert_eq!(model(&deep).as_deref(), Some("m"));
        assert!(streams(&deep));
    }
}
