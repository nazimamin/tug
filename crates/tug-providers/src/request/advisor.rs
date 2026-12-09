//! Scans root `tools[]` for Claude Code's advisor tool model.
//!
//! Claude Code keeps the executor in the top-level `model` field and declares
//! the advisor's model inside `tools` (`{"type": "advisor_20260301", "name":
//! "advisor", "model": "..."}`). Because the advisor runs on the same account
//! and spends that model's quota bucket, routing inspects it too.
//!
//! Keys, `type`, and `model` are decoded before matching so escaped spellings
//! such as `"\u0061dvisor_20260301"` are recognized. Any tool object that
//! repeats `type` or `model` returns an error.

use std::ops::Range;

use crate::bits::BitStack;
use crate::json::{self, closing_quote, inner_is};
use crate::request::RoutedKey;

/// A body without these bytes, and with no escape inside its `tools`, declares
/// no advisor, and is not walked.
const MARKER: &[u8] = b"advisor";

/// What starts an escape that could spell a letter of the marker.
const UNICODE_ESCAPE: &[u8] = b"\\u";

/// A tool is the advisor when its `type` starts with this, in any case.
const TYPE_PREFIX: &str = "advisor";

/// Returns the inner byte range of the first advisor tool's `model` string, or
/// `None` when no advisor tool is declared. Callers decode any JSON escapes.
///
/// `tools` is the byte offset of the root `tools` value from the top-level
/// scan. Only direct `type` and `model` string fields of objects inside root
/// `tools[]` are considered, ignoring nested schemas and message text. Each
/// tool object is evaluated when it closes regardless of field order, and the
/// first matching advisor wins. Malformed or non-JSON bodies scan safely
/// without panicking.
///
/// # Errors
///
/// Returns [`RoutedKey::ToolType`] or [`RoutedKey::ToolModel`] when a tool
/// object repeats `type` or `model`.
pub(super) fn advisor_model(
    body: &[u8],
    tools: Option<Option<usize>>,
) -> Result<Option<Range<usize>>, RoutedKey> {
    if !super::contains(body, MARKER) && !escape_in_tools(body, tools) {
        return Ok(None);
    }
    let mut walk = Walk::default();
    let mut i = 0;
    while i < body.len() {
        match walk.step(body, i)? {
            Step::Next(next) => i = next,
            Step::Done(found) => return Ok(found),
        }
    }
    Ok(None)
}

/// Whether the root's `tools` value holds a `\u` escape, which could spell
/// the marker where its bytes do not.
fn escape_in_tools(body: &[u8], tools: Option<Option<usize>>) -> bool {
    let Some(Some(start)) = tools else {
        return false;
    };
    let end = json::value_end(body, start);
    body.get(start..end)
        .is_some_and(|tools| super::contains(tools, UNICODE_ESCAPE))
}

#[derive(Debug)]
enum Step {
    Next(usize),
    Done(Option<Range<usize>>),
}

/// A key the walk cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Tools,
    Type,
    Model,
}

#[derive(Debug, Default)]
struct Walk {
    /// One bit for each open container: set for an object.
    is_object: BitStack,
    /// One bit for each open container: set while an object waits for a key.
    awaiting_key: BitStack,
    /// The last key of the root object, and of the tool element at depth 3.
    /// Deeper keys never decide anything.
    root_key: Option<Key>,
    element_key: Option<Key>,
    /// The keys the tool element being read has named: one bit each for
    /// `type` and `model`.
    element_seen: u8,
    tool_type: Option<Range<usize>>,
    tool_model: Option<Range<usize>>,
}

impl Walk {
    fn step(&mut self, body: &[u8], i: usize) -> Result<Step, RoutedKey> {
        match body.get(i).copied().unwrap_or(b' ') {
            b'"' => return self.string(body, i),
            b'{' => self.open(true),
            b'[' => self.open(false),
            b'}' => {
                if let Some(model) = self.advisor_closing(body) {
                    return Ok(Step::Done(Some(model)));
                }
                return Ok(self.close(i));
            }
            b']' => return Ok(self.close(i)),
            b':' => self.set_awaiting(false),
            b',' => self.set_awaiting(true),
            _ => {}
        }
        Ok(Step::Next(i + 1))
    }

    fn open(&mut self, object: bool) {
        self.is_object.push(object);
        self.awaiting_key.push(object);
        match self.is_object.len() {
            1 => self.root_key = None,
            3 => self.element_key = None,
            _ => {}
        }
        if object && self.in_tool_element() {
            self.tool_type = None;
            self.tool_model = None;
            self.element_seen = 0;
        }
    }

    /// The advisor's model when the object closing now is an advisor tool: a
    /// tool element is judged as it closes.
    fn advisor_closing(&self, body: &[u8]) -> Option<Range<usize>> {
        if !self.in_tool_element() {
            return None;
        }
        let is_advisor = self
            .tool_type
            .clone()
            .and_then(|range| body.get(range))
            .is_some_and(|text| {
                let mut chars = json::chars(text);
                TYPE_PREFIX
                    .chars()
                    .all(|want| chars.next().is_some_and(|c| c.eq_ignore_ascii_case(&want)))
            });
        let model = self.tool_model.clone().filter(|range| !range.is_empty())?;
        is_advisor.then_some(model)
    }

    /// Closes a container. The root closing ends the walk.
    fn close(&mut self, i: usize) -> Step {
        self.is_object.pop();
        self.awaiting_key.pop();
        if self.is_object.len() == 0 {
            return Step::Done(None);
        }
        Step::Next(i + 1)
    }

    fn set_awaiting(&mut self, awaiting: bool) {
        if self.is_object.top() == Some(true) {
            self.awaiting_key.set_top(awaiting);
        }
    }

    fn string(&mut self, body: &[u8], open: usize) -> Result<Step, RoutedKey> {
        let top_is_object = self.is_object.top() == Some(true);
        let is_key = top_is_object && self.awaiting_key.top() == Some(true);
        let reads = !is_key && self.in_tool_element();
        let Some(close) = closing_quote(body, open) else {
            return Ok(Step::Done(None));
        };
        let inner = open + 1..close;
        if is_key {
            self.set_key(body.get(inner.clone()).unwrap_or_default())?;
        } else if reads {
            match self.element_key {
                Some(Key::Type) => self.tool_type = Some(inner),
                Some(Key::Model) => self.tool_model = Some(inner),
                Some(Key::Tools) | None => {}
            }
        }
        Ok(Step::Next(close + 1))
    }

    /// Takes the key with `inner` bytes, decoded. In a tool element, a second
    /// `type` or `model` ends the walk.
    fn set_key(&mut self, inner: &[u8]) -> Result<(), RoutedKey> {
        let key = [
            ("tools", Key::Tools),
            ("type", Key::Type),
            ("model", Key::Model),
        ]
        .into_iter()
        .find(|(name, _)| inner_is(inner, name))
        .map(|(_, key)| key);
        match self.is_object.len() {
            1 => self.root_key = key,
            3 => {
                self.element_key = key;
                if self.in_tool_element() {
                    self.note_element_key(key)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn note_element_key(&mut self, key: Option<Key>) -> Result<(), RoutedKey> {
        let (bit, repeated) = match key {
            Some(Key::Type) => (1, RoutedKey::ToolType),
            Some(Key::Model) => (2, RoutedKey::ToolModel),
            Some(Key::Tools) | None => return Ok(()),
        };
        if self.element_seen & bit != 0 {
            return Err(repeated);
        }
        self.element_seen |= bit;
        Ok(())
    }

    /// The stack is exactly: the root object with `tools` as its last key, an
    /// array, and an object.
    fn in_tool_element(&self) -> bool {
        self.is_object.len() == 3
            && self.is_object.get(0) == Some(true)
            && self.root_key == Some(Key::Tools)
            && self.is_object.get(1) == Some(false)
            && self.is_object.get(2) == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advisor(body: &str) -> Option<String> {
        let range = advisor_model(body.as_bytes(), None).ok()??;
        Some(body.get(range)?.to_owned())
    }

    const ADVISOR_BODY: &str = r#"{"model":"claude-opus-4-8","max_tokens":4096,"tools":[{"name":"Bash","description":"run advisor commands","input_schema":{"type":"object","properties":{"model":{"type":"string"}}}},{"type":"advisor_20260301","name":"advisor","model":"claude-fable-5"}],"messages":[{"role":"user","content":"say {\"model\":\"claude-haiku-4-5\"} and \"type\":\"advisor_x\""}]}"#;

    #[test]
    fn the_advisor_model_is_read_from_the_root_tools() {
        // The body is `advisorBody` as JSON.stringify writes it.
        assert_eq!(advisor(ADVISOR_BODY).as_deref(), Some("claude-fable-5"));
        let reordered = r#"{"model":"claude-opus-4-8","tools":[{"model":"claude-fable-5","name":"advisor","type":"advisor_20260301"}]}"#;
        assert_eq!(advisor(reordered).as_deref(), Some("claude-fable-5"));
        // Type matching is case-insensitive once the body contains the marker.
        let upper = r#"{"tools":[{"type":"ADVISOR_x","name":"advisor","model":"m"}]}"#;
        assert_eq!(advisor(upper).as_deref(), Some("m"));
        assert_eq!(
            advisor(r#"{"tools":[{"type":"ADVISOR_x","model":"m"}]}"#),
            None
        );
    }

    #[test]
    fn requests_without_an_advisor_and_decoys_name_none() {
        for body in [
            r#"{"model":"claude-opus-4-8","tools":[{"name":"Bash"}]}"#,
            r#"{"model":"claude-opus-4-8"}"#,
            "",
            "not json {",
            r#"{"model":"claude-opus-4-8","tools":[{"name":"x","input_schema":{"type":"advisor_fake","properties":{"model":{"const":"claude-haiku-4-5"}}}}],"messages":[{"role":"user","content":"{\"tools\":[{\"type\":\"advisor_20260301\",\"model\":\"claude-haiku-4-5\"}]}"}]}"#,
            r#"{"model":"claude-opus-4-8","metadata":{"tools":[{"type":"advisor_20260301","model":"claude-haiku-4-5"}]}}"#,
            r#"{"tools":[{"type":"advisor_x","model":""}]}"#,
            r#"{"tools":[{"type":"advisor_x","model":"m""#,
        ] {
            assert_eq!(advisor(body), None, "{body}");
        }
    }
}
