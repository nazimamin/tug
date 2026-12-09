//! Locates the signed-in account's UUID inside `metadata.user_id`.
//!
//! Claude Code embeds the account UUID inside `metadata.user_id`, either as an
//! escaped JSON string (`{\"account_uuid\"...}`) or in the legacy flat format
//! `user_<64hex>_account_<36-byte-uuid>_session_<36-byte-uuid>`. Under account
//! rotation, that UUID would disagree with the injected credential. Finding
//! its byte offset lets the caller splice the new UUID in without copying the
//! rest of the request body.
//!
//! Invariants:
//! - The 36 bytes are matched only when they have valid UUID syntax and end
//!   cleanly at the closing quote or legacy separator, so malformed values can
//!   never corrupt adjacent JSON.
//! - Object keys are compared after decoding JSON string escapes.
//! - Optional JSON whitespace (literal or escaped `\t`, `\n`, `\r`) is allowed
//!   around `:` between `\"account_uuid\"` and `\"<uuid>\"`, and the legacy
//!   flat format is also recognized.

use crate::bits::BitStack;
use crate::json::{closing_quote, inner_is};

/// The escaped key bytes before optional whitespace, `:`, optional whitespace
/// and `\"<uuid>\"` inside the JSON-encoded `user_id` string.
const KEY_PREFIX: &[u8] = br#"\"account_uuid\""#;

/// Parts of the legacy flat `metadata.user_id` format:
/// `user_<64hex>_account_<36-byte-uuid>_session_<36-byte-uuid>`.
const LEGACY_PREFIX: &[u8] = b"user_";
const LEGACY_HASH_LEN: usize = 64;
const LEGACY_ACCOUNT_SEP: &[u8] = b"_account_";
const LEGACY_SESSION_SEP: &[u8] = b"_session_";

/// The length of an account UUID, and of what is overwritten.
pub(crate) const UUID_LEN: usize = 36;

/// Returns the byte offset of the 36-byte UUID inside the root object's
/// `metadata.user_id` string, or `None` when absent.
///
/// Tracks the container stack and the active keys at depths 1 and 2 so an
/// `account_uuid` inside message content or a deeper `metadata` object is
/// never matched. Inside `metadata.user_id`, checks the legacy flat format
/// first, then scans in a single pass for `\"account_uuid\"` with optional
/// JSON whitespace around `:` before `\"<36-byte-uuid>\"`. Only a valid
/// 36-byte hyphenated hex UUID is matched. Any other bytes leave the body
/// untouched. Replacing one 36-byte UUID with another preserves JSON framing.
/// Non-JSON bodies return `None` without error.
pub(crate) fn find(body: &[u8]) -> Option<usize> {
    let mut walk = Walk::default();
    let mut i = 0;
    while i < body.len() {
        match walk.step(body, i) {
            Step::Next(next) => i = next,
            Step::Found(at) => {
                let uuid = body.get(at..at + UUID_LEN)?;
                return crate::identity::is_uuid(uuid).then_some(at);
            }
            Step::End => return None,
        }
    }
    None
}

#[derive(Debug)]
enum Step {
    Next(usize),
    Found(usize),
    End,
}

/// A key the walk cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Metadata,
    UserId,
}

#[derive(Debug, Default)]
struct Walk {
    is_object: BitStack,
    awaiting_key: BitStack,
    /// The last key of the root object, and of the object at depth 2.
    root_key: Option<Key>,
    second_key: Option<Key>,
    /// The key the object at depth 2 sits under in the root.
    second_name: Option<Key>,
}

impl Walk {
    fn step(&mut self, body: &[u8], i: usize) -> Step {
        match body.get(i).copied().unwrap_or(b' ') {
            b'"' => return self.string(body, i),
            b'{' => self.open(true),
            b'[' => self.open(false),
            b'}' | b']' => {
                self.is_object.pop();
                self.awaiting_key.pop();
            }
            // A colon clears the flag of any container, an array's included.
            b':' => self.awaiting_key.set_top(false),
            b',' if self.is_object.top() == Some(true) => self.awaiting_key.set_top(true),
            _ => {}
        }
        Step::Next(i + 1)
    }

    fn open(&mut self, object: bool) {
        self.is_object.push(object);
        self.awaiting_key.push(object);
        match self.is_object.len() {
            1 => self.root_key = None,
            2 => {
                self.second_name = self.root_key;
                self.second_key = None;
            }
            _ => {}
        }
    }

    fn string(&mut self, body: &[u8], open: usize) -> Step {
        let is_object = self.is_object.top() == Some(true);
        if is_object && self.awaiting_key.top() == Some(true) {
            return self.key(body, open);
        }
        let target = is_object
            && self.is_object.len() == 2
            && self.second_name == Some(Key::Metadata)
            && self.second_key == Some(Key::UserId);
        if target {
            return in_target(body, open + 1);
        }
        closing_quote(body, open).map_or(Step::End, |close| Step::Next(close + 1))
    }

    fn key(&mut self, body: &[u8], open: usize) -> Step {
        let Some(close) = closing_quote(body, open) else {
            return Step::End;
        };
        let name = body.get(open + 1..close).unwrap_or_default();
        let key = if inner_is(name, "metadata") {
            Some(Key::Metadata)
        } else if inner_is(name, "user_id") {
            Some(Key::UserId)
        } else {
            None
        };
        match self.is_object.len() {
            1 => self.root_key = key,
            2 => self.second_key = key,
            _ => {}
        }
        Step::Next(close + 1)
    }
}

/// State of the single-pass scanner inside the `metadata.user_id` string.
#[derive(Debug, Clone, Copy)]
enum TargetState {
    /// Matching [`KEY_PREFIX`] (`\"account_uuid\"`), with `matched` bytes
    /// matched so far. `after_slash` is set after an escaped backslash pair
    /// `\\` so an odd run of backslashes before `"` (`\\\"`, `\\\\\\\"`) is
    /// recognized as an inner escaped quote rather than a key delimiter.
    Key {
        matched: usize,
        escaped: bool,
        after_slash: bool,
    },
    /// Matched `\"account_uuid\"`, skipping optional JSON whitespace before `:`.
    BeforeColon,
    /// Saw `\` while skipping whitespace before `:`.
    BeforeColonEscape,
    /// Saw `:`, skipping optional JSON whitespace before `\"`.
    AfterColon,
    /// Saw `\` while skipping whitespace after `:`.
    AfterColonEscape,
}

#[derive(Debug, Clone, Copy)]
enum TargetStep {
    Continue(TargetState),
    CloseString,
    ValueStart,
}

/// Checks for the legacy flat `metadata.user_id` string format
/// `user_<64hex>_account_<36-byte-uuid>_session_<36-byte-uuid>` starting at
/// `from` and ending cleanly at the string's closing quote.
fn find_legacy(body: &[u8], from: usize) -> Option<usize> {
    let rest = body.get(from..)?.strip_prefix(LEGACY_PREFIX)?;
    let (hash, rest) = rest.split_at_checked(LEGACY_HASH_LEN)?;
    if !hash.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let rest = rest.strip_prefix(LEGACY_ACCOUNT_SEP)?;
    let (account, rest) = rest.split_at_checked(UUID_LEN)?;
    if !crate::identity::is_uuid(account) {
        return None;
    }
    let rest = rest.strip_prefix(LEGACY_SESSION_SEP)?;
    let (session, rest) = rest.split_at_checked(UUID_LEN)?;
    if !crate::identity::is_uuid(session) {
        return None;
    }
    (rest.first() == Some(&b'"'))
        .then_some(from + LEGACY_PREFIX.len() + LEGACY_HASH_LEN + LEGACY_ACCOUNT_SEP.len())
}

/// Whether `body` holds a 36-byte UUID starting at `at` that ends at the
/// escaped closing quote `\"` (or at end-of-body if the body was truncated
/// immediately after the UUID).
fn is_escaped_uuid_at(body: &[u8], at: usize) -> bool {
    let Some(uuid) = body.get(at..at + UUID_LEN) else {
        return false;
    };
    if !crate::identity::is_uuid(uuid) {
        return false;
    }
    let after = body.get(at + UUID_LEN..).unwrap_or_default();
    after.is_empty() || after == b"\\" || after.starts_with(br#"\""#)
}

fn step_key(matched: usize, escaped: bool, after_slash: bool, b: u8) -> TargetStep {
    if !escaped && b == b'"' {
        return TargetStep::CloseString;
    }
    if escaped {
        if b == b'\\' {
            return TargetStep::Continue(TargetState::Key {
                matched: 0,
                escaped: false,
                after_slash: true,
            });
        }
        let next = if matched > 0 && KEY_PREFIX.get(matched) == Some(&b) {
            if matched + 1 == KEY_PREFIX.len() {
                TargetState::BeforeColon
            } else {
                TargetState::Key {
                    matched: matched + 1,
                    escaped: false,
                    after_slash: false,
                }
            }
        } else {
            TargetState::Key {
                matched: 0,
                escaped: false,
                after_slash: false,
            }
        };
        return TargetStep::Continue(next);
    }
    let advances = KEY_PREFIX.get(matched) == Some(&b) && !(matched == 0 && after_slash);
    let next = if advances && matched + 1 == KEY_PREFIX.len() {
        TargetState::BeforeColon
    } else if advances {
        TargetState::Key {
            matched: matched + 1,
            escaped: b == b'\\',
            after_slash: false,
        }
    } else if b == b'\\' {
        TargetState::Key {
            matched: usize::from(!after_slash),
            escaped: true,
            after_slash,
        }
    } else {
        TargetState::Key {
            matched: 0,
            escaped: false,
            after_slash: false,
        }
    };
    TargetStep::Continue(next)
}

fn step_target(state: TargetState, b: u8) -> TargetStep {
    const RESET: TargetStep = TargetStep::Continue(TargetState::Key {
        matched: 0,
        escaped: false,
        after_slash: false,
    });
    match (state, b) {
        (
            TargetState::Key {
                matched,
                escaped,
                after_slash,
            },
            _,
        ) => step_key(matched, escaped, after_slash, b),
        (TargetState::BeforeColon | TargetState::AfterColon, b'"') => TargetStep::CloseString,
        (TargetState::BeforeColon, b':') => TargetStep::Continue(TargetState::AfterColon),
        (TargetState::BeforeColon, b' ' | b'\t' | b'\n' | b'\r') => {
            TargetStep::Continue(TargetState::BeforeColon)
        }
        (TargetState::BeforeColon, b'\\') => TargetStep::Continue(TargetState::BeforeColonEscape),
        (TargetState::BeforeColonEscape, b't' | b'n' | b'r') => {
            TargetStep::Continue(TargetState::BeforeColon)
        }
        (TargetState::BeforeColonEscape, b'"') => TargetStep::Continue(TargetState::Key {
            matched: 2,
            escaped: false,
            after_slash: false,
        }),
        (TargetState::AfterColon, b' ' | b'\t' | b'\n' | b'\r') => {
            TargetStep::Continue(TargetState::AfterColon)
        }
        (TargetState::AfterColon, b'\\') => TargetStep::Continue(TargetState::AfterColonEscape),
        (TargetState::AfterColonEscape, b'"') => TargetStep::ValueStart,
        (TargetState::AfterColonEscape, b't' | b'n' | b'r') => {
            TargetStep::Continue(TargetState::AfterColon)
        }
        (TargetState::BeforeColonEscape | TargetState::AfterColonEscape, b'\\') => {
            TargetStep::Continue(TargetState::Key {
                matched: 0,
                escaped: false,
                after_slash: true,
            })
        }
        (
            TargetState::BeforeColon
            | TargetState::BeforeColonEscape
            | TargetState::AfterColon
            | TargetState::AfterColonEscape,
            _,
        ) => RESET,
    }
}

/// Scans the `user_id` string starting at `from` for either the legacy flat
/// format or `\"account_uuid\"` followed by optional JSON whitespace, `:`,
/// optional JSON whitespace, and `\"<uuid>\"`.
///
/// An unescaped quote closes `user_id` and resumes normal outer JSON scanning
/// so later message text cannot be mistaken for `user_id` content.
fn in_target(body: &[u8], from: usize) -> Step {
    if let Some(at) = find_legacy(body, from) {
        return Step::Found(at);
    }
    let mut state = TargetState::Key {
        matched: 0,
        escaped: false,
        after_slash: false,
    };
    for (offset, &b) in body.get(from..).unwrap_or_default().iter().enumerate() {
        match step_target(state, b) {
            TargetStep::Continue(next) => state = next,
            TargetStep::CloseString => return Step::Next(from + offset + 1),
            TargetStep::ValueStart => {
                let at = from + offset + 1;
                if is_escaped_uuid_at(body, at) {
                    return Step::Found(at);
                }
                state = TargetState::Key {
                    matched: 0,
                    escaped: false,
                    after_slash: false,
                };
            }
        }
    }
    Step::End
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "4c39e915-eb47-450d-9bf4-4cbbcd049a08";
    const SESSION: &str = "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b";
    const HASH_64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn found(body: &str) -> Option<&str> {
        let at = find(body.as_bytes())?;
        body.get(at..at + UUID_LEN)
    }

    #[test]
    fn the_uuid_inside_metadata_user_id_is_found_and_nowhere_else() {
        // Escaped JSON inside `metadata.user_id` matches only at the root.
        let inner = format!(r#"{{\"device_id\":\"abc\",\"account_uuid\":\"{OLD}\",\"x\":1}}"#);
        let body = format!(r#"{{"model":"claude","metadata":{{"user_id":"{inner}"}}}}"#);
        assert_eq!(found(&body), Some(OLD));
        let stray = format!(
            r#"{{"messages":[{{"role":"user","content":"here is some json: {{\"account_uuid\":\"{other}\"}}"}}],"metadata":{{"user_id":"{{\"account_uuid\":\"{OLD}\"}}"}}}}"#,
            other = "11111111-2222-3333-4444-555555555555"
        );
        assert_eq!(found(&stray), Some(OLD));
    }

    #[test]
    fn whitespace_around_the_colon_in_user_id_is_found() {
        // Optional literal or escaped JSON whitespace around `:` is accepted.
        for body in [
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\": \"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\" : \"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\"  :   \"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\"\t:\n  \"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\"\r\n : \t \"{OLD}\"}}"}}}}"#),
            format!(
                "{{\"metadata\":{{\"user_id\":\"{{\\\"account_uuid\\\"\t:\n \\\"{OLD}\\\"}}\"}}}}"
            ),
            format!(
                r#"{{"metadata":{{"user_id":"{{\"device_id\":\"d\",\"account_uuid\": null,\"account_uuid\" : \"{OLD}\"}}"}}}}"#
            ),
        ] {
            assert_eq!(found(&body), Some(OLD), "{body}");
        }
    }

    #[test]
    fn legacy_flat_user_id_format_is_found_and_strictly_validated() {
        let valid = format!(
            r#"{{"metadata":{{"user_id":"user_{HASH_64}_account_{OLD}_session_{SESSION}"}}}}"#
        );
        assert_eq!(found(&valid), Some(OLD));

        let upper_hash = HASH_64.to_uppercase();
        let upper_uuid = OLD.to_uppercase();
        let valid_upper = format!(
            r#"{{"metadata":{{"user_id":"user_{upper_hash}_account_{upper_uuid}_session_{SESSION}"}}}}"#
        );
        assert_eq!(found(&valid_upper), Some(upper_uuid.as_str()));

        // Stray legacy strings outside root `metadata.user_id` are never matched.
        let in_message = format!(
            r#"{{"messages":[{{"role":"user","content":"user_{HASH_64}_account_{OLD}_session_{SESSION}"}}]}}"#
        );
        assert_eq!(find(in_message.as_bytes()), None);

        // Malformed or smuggled legacy strings are rejected.
        let short_hash = &HASH_64[..63];
        let bad_hash = format!("g{}", &HASH_64[1..]);
        for bad in [
            format!(
                r#"{{"metadata":{{"user_id":"user_{short_hash}_account_{OLD}_session_{SESSION}"}}}}"#
            ),
            format!(
                r#"{{"metadata":{{"user_id":"user_{bad_hash}_account_{OLD}_session_{SESSION}"}}}}"#
            ),
            format!(r#"{{"metadata":{{"user_id":"user_{HASH_64}_account__session_{SESSION}"}}}}"#),
            format!(
                r#"{{"metadata":{{"user_id":"user_{HASH_64}_account_not-a-uuid_session_{SESSION}"}}}}"#
            ),
            format!(
                r#"{{"metadata":{{"user_id":"user_{HASH_64}_account_{OLD}_session_not-a-uuid"}}}}"#
            ),
            format!(
                r#"{{"metadata":{{"user_id":"user_{HASH_64}_account_{OLD}_session_{SESSION}extra"}}}}"#
            ),
            format!(
                r#"{{"deeper":{{"metadata":{{"user_id":"user_{HASH_64}_account_{OLD}_session_{SESSION}"}}}}}}"#
            ),
        ] {
            assert_eq!(find(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn a_body_without_the_target_names_no_uuid() {
        for body in [
            r#"{"hello":"world"}"#,
            r#"{"metadata":{"other":"{\"account_uuid\":\"x\"}"}}"#,
            r#"{"metadata":{"user_id":7}}"#,
            r#"{"deeper":{"metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\"}"}}}"#,
            r#"{"metadata":{"user_id":"{\"not_account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\"}"}}"#,
            r#"[{"metadata":{"user_id":"{\"account_uuid\":\"4c39e915-eb47-450d-9bf4-4cbbcd049a08\"}"}}]"#,
            "not json",
            "",
        ] {
            assert_eq!(find(body.as_bytes()), None, "{body}");
        }
    }

    #[test]
    fn keys_are_compared_as_the_text_they_spell() {
        // `\d` and `\_` are no JSON escapes, and read as the byte after the
        // backslash.
        let body = format!(r#"{{"meta\data":{{"user\_id":"{{\"account_uuid\":\"{OLD}\"}}"}}}}"#);
        assert_eq!(found(&body), Some(OLD));
        // Literal keys also match directly.
        let body = format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{OLD}\"}}"}}}}"#);
        assert_eq!(found(&body), Some(OLD));
    }

    #[test]
    fn a_value_that_is_not_a_uuid_or_is_cut_short_or_malformed_is_not_found() {
        // Non-UUID, truncated, or improperly quoted values are skipped.
        for body in [
            r#"{"metadata":{"user_id":"{\"account_uuid\":\"abc\"}"}}"#.to_owned(),
            r#"{"metadata":{"user_id":"{\"account_uuid\": \"not-a-uuid-at-all-0000-000000000000\"}"}}"#.to_owned(),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{OLD}extra\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{OLD}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"account_uuid\\\":\"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"foo\\\"account_uuid\":\"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"foo\\\\\"account_uuid\":\"{OLD}\"}}"}}}}"#),
            format!(r#"{{"metadata":{{"user_id":"{{\"foo\\\\\\\"account_uuid\":\"{OLD}\"}}"}}}}"#),
            r#"{"metadata":{"user_id":"{\"account_uuid\": "},"model":"claude-opus-5-5"}"#.to_owned(),
            format!(
                r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{}"#,
                &OLD[..20]
            ),
            format!(
                r#"{{"metadata":{{"user_id":"{{\"account_uuid\":\"{}"#,
                &OLD[..35]
            ),
        ] {
            assert_eq!(find(body.as_bytes()), None, "{body}");
        }
        // An earlier value ending in escaped backslashes still allows a
        // subsequent real `account_uuid` key to match.
        let after_slashes = format!(
            r#"{{"metadata":{{"user_id":"{{\"x\":\"\\\\\",\"account_uuid\":\"{OLD}\"}}"}}}}"#
        );
        assert_eq!(found(&after_slashes), Some(OLD));
    }
}
