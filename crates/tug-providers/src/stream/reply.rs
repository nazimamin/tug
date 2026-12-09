//! Incremental JSON reader for non-streaming replies.
//!
//! Walks chunks as they pass and buffers only the root object's `type`, `id`,
//! `object`, and `usage` fields (each size-bounded), parsing them once the
//! root object closes. Duplicate top-level keys follow last-key-wins
//! semantics. It validates root framing and trailing bytes without building a
//! full DOM tree.

use tug_domain::MessageId;

use super::{Dialect, Usage};
use crate::json::{self, Kind};

/// The longest key and the longest `type`, `id`, or `object` kept, quotes included.
const TEXT_MAX: usize = 256;
/// The longest `usage` object kept. Anthropic's is a few hundred bytes.
const USAGE_MAX: usize = 8 * 1024;

/// What a whole reply said.
#[derive(Debug, Default)]
pub(super) struct Read {
    pub(super) usage: Option<Usage>,
    pub(super) message: Option<MessageId>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Field {
    #[default]
    Other,
    Type,
    Id,
    Object,
    Usage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Capture {
    #[default]
    Nothing,
    Key,
    Text,
    Usage,
}

#[derive(Debug, Default)]
pub(super) struct Walk {
    dialect: Dialect,
    depth: usize,
    in_string: bool,
    escaped: bool,
    started: bool,
    closed: bool,
    broken: bool,
    /// At the root, whether the next string is a key.
    awaiting_key: bool,
    /// The key of the root's value being read.
    field: Field,
    capture: Capture,
    /// The bytes of what is being captured, and whether it outgrew its bound.
    buffer: Vec<u8>,
    overflow: bool,
    kind: Option<Vec<u8>>,
    id: Option<Vec<u8>>,
    object: Option<Vec<u8>>,
    usage: Option<Vec<u8>>,
}

impl Walk {
    pub(super) fn new(dialect: Dialect) -> Walk {
        Walk {
            dialect,
            ..Walk::default()
        }
    }
    pub(super) fn feed(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if self.broken {
                return;
            }
            self.byte(b);
        }
    }

    fn byte(&mut self, b: u8) {
        if self.closed {
            // Only white space may follow the root.
            self.broken = !b.is_ascii_whitespace();
            return;
        }
        if self.capture == Capture::Usage {
            self.keep(b, USAGE_MAX);
        }
        if self.in_string {
            self.string_byte(b);
            return;
        }
        match b {
            b'"' => self.open_string(),
            b'{' | b'[' => self.open(b),
            b'}' | b']' => self.close(),
            b':' if self.depth == 1 => {
                self.awaiting_key = false;
                // A repeated key's value replaces the earlier one.
                match self.field {
                    Field::Type => self.kind = None,
                    Field::Id => self.id = None,
                    Field::Object => self.object = None,
                    Field::Usage => self.usage = None,
                    Field::Other => {}
                }
            }
            b',' if self.depth == 1 => {
                self.awaiting_key = true;
                self.field = Field::Other;
            }
            _ if b.is_ascii_whitespace() || self.depth > 0 => {}
            _ => self.broken = true,
        }
    }

    fn open_string(&mut self) {
        self.in_string = true;
        if self.depth != 1 {
            return;
        }
        let capture = match (self.awaiting_key, self.field) {
            (true, _) => Capture::Key,
            (false, Field::Type | Field::Id | Field::Object) => Capture::Text,
            (false, Field::Usage | Field::Other) => return,
        };
        self.start(capture, b'"');
    }

    fn string_byte(&mut self, b: u8) {
        if matches!(self.capture, Capture::Key | Capture::Text) {
            self.keep(b, TEXT_MAX);
        }
        if self.escaped {
            self.escaped = false;
        } else if b == b'\\' {
            self.escaped = true;
        } else if b == b'"' {
            self.in_string = false;
            self.end_string();
        }
    }

    fn end_string(&mut self) {
        // A string inside the usage object stays in its capture.
        if matches!(self.capture, Capture::Nothing | Capture::Usage) {
            return;
        }
        let text = (!self.overflow).then(|| std::mem::take(&mut self.buffer));
        match self.capture {
            Capture::Key => {
                let bytes = text.unwrap_or_default();
                self.field = match json::text(&bytes, &(0..bytes.len())).as_deref() {
                    Some("type") => Field::Type,
                    Some("id") => Field::Id,
                    Some("object") => Field::Object,
                    Some("usage") => Field::Usage,
                    Some(_) | None => Field::Other,
                };
            }
            Capture::Text if self.field == Field::Type => self.kind = text,
            Capture::Text if self.field == Field::Object => self.object = text,
            Capture::Text => self.id = text,
            Capture::Nothing | Capture::Usage => {}
        }
        self.capture = Capture::Nothing;
    }

    fn open(&mut self, b: u8) {
        if self.depth == 0 {
            self.broken = self.started || b != b'{';
            self.started = true;
        }
        if self.depth == 1 && b == b'{' && !self.awaiting_key && self.field == Field::Usage {
            self.start(Capture::Usage, b);
        }
        self.depth += 1;
        if self.depth == 1 {
            self.awaiting_key = true;
        }
    }

    fn close(&mut self) {
        let Some(depth) = self.depth.checked_sub(1) else {
            self.broken = true;
            return;
        };
        self.depth = depth;
        if self.capture == Capture::Usage && depth == 1 {
            self.usage = (!self.overflow).then(|| std::mem::take(&mut self.buffer));
            self.capture = Capture::Nothing;
        }
        self.closed = depth == 0;
    }

    fn start(&mut self, capture: Capture, first: u8) {
        self.capture = capture;
        self.buffer.clear();
        self.overflow = false;
        self.buffer.push(first);
    }

    fn keep(&mut self, b: u8, max: usize) {
        if self.buffer.len() < max {
            self.buffer.push(b);
        } else {
            self.overflow = true;
        }
    }

    /// Finalizes the scan once the response ends. Returns empty facts if the
    /// root JSON object never closed or was malformed.
    pub(super) fn finish(&mut self) -> Read {
        if !self.closed || self.broken || self.in_string {
            return Read::default();
        }
        let text = |bytes: &Option<Vec<u8>>| {
            let bytes = bytes.as_deref()?;
            json::is_valid(bytes)
                .then(|| json::text(bytes, &(0..bytes.len())))?
                .map(|text| text.into_owned())
        };
        let is_message = text(&self.kind).as_deref() == Some("message");
        let message = text(&self.id)
            .filter(|_| is_message)
            .and_then(|id| MessageId::try_from(id.as_str()).ok());
        let is_response_object = text(&self.object).as_deref() == Some("response");
        let dialect = self.dialect;
        let usage = self
            .usage
            .as_deref()
            .filter(|bytes| json::is_valid(bytes))
            .and_then(|bytes| {
                let object = json::root(bytes);
                if json::kind(bytes, &object) != Kind::Object {
                    return None;
                }
                let responses_shape = dialect == Dialect::Codex
                    && (is_response_object || has_non_null_input_details(bytes, &object));
                if responses_shape {
                    // Once identified as a Responses body, never fall back to
                    // raw Anthropic field overlay if the normalizer returns None.
                    Usage::from_responses(bytes, &object)
                } else {
                    let mut usage = Usage::default();
                    usage.overlay(bytes, &object);
                    Some(usage)
                }
            });
        Read { usage, message }
    }
}

fn has_non_null_input_details(bytes: &[u8], usage: &std::ops::Range<usize>) -> bool {
    json::member(bytes, usage, "input_tokens_details")
        .is_some_and(|val| bytes.get(val) != Some(b"null".as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(reply: &[u8], at: usize) -> Read {
        let mut walk = Walk::default();
        let (first, second) = reply.split_at(at.min(reply.len()));
        walk.feed(first);
        walk.feed(second);
        walk.finish()
    }

    const MESSAGE: &[u8] = br#"{"id":"msg_9","type":"message","role":"assistant","content":[{"type":"text","text":"a \"usage\": {\"input_tokens\": 1}"}],"usage":{"input_tokens":12,"cache_read_input_tokens":40,"output_tokens":7}}"#;

    #[test]
    fn a_message_reply_gives_its_id_and_usage_whatever_the_split() {
        for at in 0..=MESSAGE.len() {
            let read = read(MESSAGE, at);
            let usage = read.usage.unwrap();
            assert_eq!(
                (usage.input(), usage.cache_read(), usage.output()),
                (12, 40, 7),
                "split at {at}"
            );
            assert_eq!(
                read.message.map(|id| id.to_string()).as_deref(),
                Some("msg_9"),
                "split at {at}"
            );
        }
    }

    #[test]
    fn an_error_a_truncated_reply_and_other_shapes_say_less() {
        let error = read(
            br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            5,
        );
        assert!(error.usage.is_none() && error.message.is_none());
        let truncated = read(&MESSAGE[..MESSAGE.len() - 1], 10);
        assert!(truncated.usage.is_none() && truncated.message.is_none());
        let counted = read(br#"{"input_tokens":3}"#, 0);
        assert!(counted.usage.is_none());
        let trailing = read(&[MESSAGE, b" x"].concat(), 0);
        assert!(trailing.usage.is_none());
        let array = read(br#"[{"usage":{"input_tokens":1}}]"#, 0);
        assert!(array.usage.is_none());
        let not_message = read(br#"{"type":"other","id":"msg_1","usage":{}}"#, 0);
        assert!(not_message.message.is_none());
        assert_eq!(not_message.usage, Some(Usage::default()));
        let repeated = read(
            br#"{"usage":{"input_tokens":1},"usage":{"input_tokens":2}}"#,
            0,
        );
        assert_eq!(repeated.usage.unwrap().input(), 2);
    }
}
