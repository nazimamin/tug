//! The digest of a conversation's opening, which narrows a session to one of
//! its conversations.
//!
//! Claude Code sends one session ID for its own turns and every subagent's, and
//! parallel subagents carry byte-identical system prompts and tools, so the
//! first message is what tells them apart. The raw bytes are hashed: Claude
//! Code's `cache_control` markers never sit on the first message, so the digest
//! holds across turns.

use std::ops::Range;

use sha2::{Digest, Sha256};
use tug_domain::ConversationDigest;

use crate::bits::BitStack;
use crate::encode::base64url;
use crate::json::{closing_quote, inner_is};

/// How much of the opening is read: the walk stops this far past the first
/// message's start, so its cost never follows what was pasted into it.
const MAX_CONVERSATION_BYTES: usize = 64 * 1024;

/// How far into the body the walk looks for the opening before it gives up.
const MAX_SCAN_PREFIX_BYTES: usize = 1024 * 1024;

/// The digest's length in base64url characters: 132 bits of the SHA-256.
const DIGEST_CHARS: usize = 22;

/// The digest of the first element of the body's top-level `messages`, or
/// `None` when the body names no conversation.
///
/// It is the SHA-256 of the element's bytes followed by `|` and their count
/// in decimal, in base64url, cut to 22 characters.
pub(super) fn digest(body: &[u8]) -> Option<ConversationDigest> {
    let range = first_message(body)?;
    let mut hash = Sha256::new();
    hash.update(body.get(range.clone())?);
    hash.update(format!("|{}", range.len()).as_bytes());
    let text = base64url(&hash.finalize());
    ConversationDigest::try_from(text.get(..DIGEST_CHARS)?).ok()
}

/// Returns the byte range of element 0 of the root object's `messages` array
/// without building a JSON tree.
///
/// Reads at most 1 MiB before finding the opening message and at most 64 KiB
/// of the message itself. Missing, empty, or truncated arrays return `None`.
/// Duplicate root `messages` keys are rejected earlier by the top-level scan.
pub(super) fn first_message(body: &[u8]) -> Option<Range<usize>> {
    let mut walk = Walk::default();
    let mut i = 0;
    while i < body.len() {
        if let Some(outcome) = walk.bounds(i) {
            return outcome;
        }
        match walk.step(body, i) {
            Step::Next(next) => i = next,
            Step::Done(outcome) => return outcome,
        }
    }
    None
}

#[derive(Debug)]
enum Step {
    Next(usize),
    Done(Option<Range<usize>>),
}

#[derive(Debug, Default)]
struct Walk {
    /// One bit per open container (set for an object). Its length can diverge
    /// from `depth` when a stray closer arrives on an empty stack.
    stack: BitStack,
    depth: i64,
    awaiting_key: bool,
    /// Whether the last key read was `messages`.
    key_is_messages: bool,
    /// The depth inside the message list, once found.
    array_depth: Option<i64>,
    /// The first byte of element 0, once found.
    start: Option<usize>,
}

impl Walk {
    /// Enforces the prefix and element byte bounds before stepping.
    fn bounds(&self, i: usize) -> Option<Option<Range<usize>>> {
        match self.start {
            Some(start) if i - start >= MAX_CONVERSATION_BYTES => {
                Some(Some(start..start + MAX_CONVERSATION_BYTES))
            }
            None if i >= MAX_SCAN_PREFIX_BYTES => Some(None),
            Some(_) | None => None,
        }
    }

    fn step(&mut self, body: &[u8], i: usize) -> Step {
        let b = body.get(i).copied().unwrap_or(b' ');
        let in_list = self.array_depth == Some(self.depth);
        if in_list && self.start.is_none() && !is_ws(b) {
            // `messages: []` holds no conversation.
            if b == b']' {
                return Step::Done(None);
            }
            self.start = Some(i);
        }
        match b {
            b'{' => {
                self.stack.push(true);
                self.depth += 1;
                self.awaiting_key = true;
                self.key_is_messages = false;
            }
            b'[' => {
                self.stack.push(false);
                self.depth += 1;
                self.awaiting_key = false;
                // The value of a `messages` key at the root. One nested in a
                // tool's schema sits deeper.
                if self.array_depth.is_none() && self.depth == 2 && self.key_is_messages {
                    self.array_depth = Some(2);
                }
            }
            b'}' | b']' => return self.close(body, i),
            b':' => self.awaiting_key = false,
            b',' => {
                if self.start.is_some() && in_list {
                    return Step::Done(self.up_to(body, i));
                }
                self.awaiting_key = self.stack.top() == Some(true);
            }
            b'"' => return self.string(body, i),
            _ => {}
        }
        Step::Next(i + 1)
    }

    fn close(&mut self, body: &[u8], i: usize) -> Step {
        self.stack.pop();
        self.depth -= 1;
        self.key_is_messages = false;
        // The `]` of a list that holds element 0 alone ends the element.
        let below_list = self.array_depth.is_some_and(|list| self.depth < list);
        if self.start.is_some() && below_list {
            return Step::Done(self.up_to(body, i));
        }
        if self.depth == 0 {
            return Step::Done(None);
        }
        Step::Next(i + 1)
    }

    /// Skips a JSON string starting at `open` while enforcing the prefix and
    /// element byte bounds.
    fn string(&mut self, body: &[u8], open: usize) -> Step {
        let is_key = self.awaiting_key && self.stack.top() == Some(true);
        let close = closing_quote(body, open);
        let last_read = close
            .unwrap_or(body.len())
            .min(body.len().saturating_sub(1));
        match self.start {
            Some(start) if last_read >= start + MAX_CONVERSATION_BYTES => {
                return Step::Done(Some(start..start + MAX_CONVERSATION_BYTES));
            }
            None if last_read >= MAX_SCAN_PREFIX_BYTES => return Step::Done(None),
            Some(_) | None => {}
        }
        let Some(close) = close else {
            return Step::Done(None);
        };
        if is_key {
            // Decode escapes when comparing keys so `"m\u0065ssages"` matches.
            self.key_is_messages =
                inner_is(body.get(open + 1..close).unwrap_or_default(), "messages");
        } else if self.start.is_some() && self.array_depth == Some(self.depth) {
            // A bare string as element 0 ends at its closing quote.
            return Step::Done(self.up_to(body, close + 1));
        }
        Step::Next(close + 1)
    }

    /// Element 0 up to `to`, with white space before the delimiter left out, so
    /// a pretty-printed opening digests the same on its first turn, when `]`
    /// follows it, and on later turns, when `,` does.
    fn up_to(&self, body: &[u8], mut to: usize) -> Option<Range<usize>> {
        let start = self.start?;
        while to > start && body.get(to - 1).copied().is_some_and(is_ws) {
            to -= 1;
        }
        Some(start..to)
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of(body: &str) -> Option<String> {
        digest(body.as_bytes()).map(|digest| digest.to_string())
    }

    #[test]
    fn the_digest_matches_recorded_fixtures() {
        // Recorded digests from fixtures/anthropic/conversation-digests.json.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../fixtures/anthropic/conversation-digests.json"
        ))
        .unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(cases.len() >= 20);
        // Escaped keys decode before matching, so `{"mess\u0061ges":[1]}`
        // hashes `1`.
        let differs = [(
            "escaped key is not the key",
            digest_of(r#"{"messages":[1]}"#),
        )];
        for case in cases {
            let body = case["body"].as_str().unwrap();
            let name = case["name"].as_str().unwrap();
            let want = differs
                .iter()
                .find(|(differs, _)| *differs == name)
                .map_or_else(
                    || case["digest"].as_str().map(str::to_owned),
                    |(_, want)| want.clone(),
                );
            assert_eq!(digest_of(body), want, "{name}");
        }
    }

    #[test]
    fn a_huge_opening_is_bounded_and_a_late_list_is_not_found() {
        // "a huge opening is bounded" and "a message list that opens past the
        // search bound yields no digest".
        let huge = |tail: &str| {
            let text = format!("{}{tail}", "x".repeat(MAX_CONVERSATION_BYTES));
            digest_of(&format!(
                r#"{{"messages":[{{"role":"user","content":"{text}"}}]}}"#
            ))
        };
        assert!(huge("a").is_some());
        assert_eq!(huge("a"), huge("aa"));
        let late = |pad: usize| {
            digest_of(&format!(
                r#"{{"model":"claude-opus-5","system":"{}","messages":[{{"role":"user","content":"go"}}]}}"#,
                "x".repeat(pad)
            ))
        };
        assert_eq!(late(MAX_SCAN_PREFIX_BYTES), None);
        assert_eq!(
            late(1024),
            digest_of(r#"{"messages":[{"role":"user","content":"go"}]}"#)
        );
        let big = format!(r#"{{"input":"{}"}}"#, "x".repeat(4 * 1024 * 1024));
        assert_eq!(digest_of(&big), None);
    }

    #[test]
    fn every_truncation_of_a_body_reads_without_failing() {
        let body = r#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"a, b] c} d\" e"}]},{"role":"assistant","content":"x"}]}"#;
        let whole = digest(body.as_bytes());
        assert!(whole.is_some());
        for cut in 0..body.len() {
            let _ = first_message(&body.as_bytes()[..cut]);
        }
        // Cut after element 0 has ended, the opening is the same.
        let after_first = body.find(r#",{"role":"assistant""#).unwrap() + 1;
        assert_eq!(digest(&body.as_bytes()[..after_first]), whole);
    }
}
