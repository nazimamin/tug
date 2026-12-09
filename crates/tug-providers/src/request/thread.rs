//! The message thread a request takes part in.
//!
//! Claude Code keeps a conversation on Anthropic's servers once a thread
//! exists: the first request carries `"thread": {"type": "create"}` and the
//! whole history, and later ones carry `"thread": {"type": "continue",
//! "previous_message_id": "msg_..."}` and only the new part.

use tug_domain::MessageId;

use crate::json::{self, Kind};
use crate::request::RoutedKey;

/// A body without this cannot be a continue unless its thread is written with
/// an escape.
const CONTINUE_MARKER: &[u8] = b"\"continue\"";

/// What starts an escape that could spell a letter of the marker.
const UNICODE_ESCAPE: &[u8] = b"\\u";

/// The thread field of a request.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Thread {
    /// The body names no thread.
    None,
    /// A create, or a thread of any shape that is not a continue: an object
    /// or an array.
    Create,
    /// A continue of the message it names. `None` when the name is not a
    /// message ID, so it can be traced to no conversation.
    Continue(Option<MessageId>),
}

/// Extracts the [`Thread`] state from `body` given `start`, the byte offset of
/// the root `thread` value from the top-level scan (`None` when absent,
/// `Some(None)` when the body ended before the value).
///
/// Fast path: when neither `"continue"` nor a `\u` escape appears in `thread`,
/// an object or array value classifies directly as [`Thread::Create`] without
/// validating the whole body. Otherwise the full body is validated without
/// building a tree, and invalid JSON yields [`Thread::None`].
///
/// Non-object, non-array values (strings, numbers, booleans, `null`) and
/// mentions of `"thread"` inside nested objects yield [`Thread::None`].
/// Escaped keys and values inside `thread` are decoded before matching.
///
/// # Errors
///
/// Returns [`RoutedKey::ThreadType`] or [`RoutedKey::ThreadPreviousMessage`]
/// when a validated `thread` object repeats `type` or `previous_message_id`.
pub(super) fn thread(body: &[u8], start: Option<Option<usize>>) -> Result<Thread, RoutedKey> {
    let Some(start) = start else {
        return Ok(Thread::None);
    };
    let Some(start) = start else {
        // The body ended before the value: a create, unless it could be a
        // continue, which a body cut short is not.
        return Ok(if super::contains(body, CONTINUE_MARKER) {
            Thread::None
        } else {
            Thread::Create
        });
    };
    let value = start..json::value_end(body, start);
    let escaped = body
        .get(value.clone())
        .is_some_and(|thread| super::contains(thread, UNICODE_ESCAPE));
    if !super::contains(body, CONTINUE_MARKER) && !escaped {
        return Ok(match json::kind(body, &value) {
            Kind::Object | Kind::Array => Thread::Create,
            Kind::String | Kind::Scalar => Thread::None,
        });
    }
    if !json::is_valid(body) {
        return Ok(Thread::None);
    }
    match json::kind(body, &value) {
        Kind::Object => continue_of(body, &value),
        // Treat an array thread value as a create (no `type` field).
        Kind::Array => Ok(Thread::Create),
        // Non-object scalars (`null`, `false`, numbers, strings) carry no thread.
        Kind::String | Kind::Scalar => Ok(Thread::None),
    }
}

fn continue_of(body: &[u8], thread: &std::ops::Range<usize>) -> Result<Thread, RoutedKey> {
    let (mut kind, mut previous) = (None, None);
    for (name, value) in json::members(body, thread) {
        let (slot, key) = if json::is_text(body, &name, "type") {
            (&mut kind, RoutedKey::ThreadType)
        } else if json::is_text(body, &name, "previous_message_id") {
            (&mut previous, RoutedKey::ThreadPreviousMessage)
        } else {
            continue;
        };
        if slot.replace(value).is_some() {
            return Err(key);
        }
    }
    let is_continue = kind.is_some_and(|kind| json::is_text(body, &kind, "continue"));
    let previous = previous.and_then(|value| json::text(body, &value));
    Ok(match (is_continue, previous) {
        // An empty `previous_message_id` cannot continue a thread, so treat as create.
        (true, Some(previous)) if !previous.is_empty() => {
            Thread::Continue(MessageId::try_from(previous.as_ref()).ok())
        }
        (true | false, Some(_) | None) => Thread::Create,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::fields::top_level;

    fn read(body: &str) -> Thread {
        let top = top_level(body.as_bytes()).unwrap();
        thread(body.as_bytes(), top.thread).unwrap()
    }

    fn continues(id: &str) -> Thread {
        Thread::Continue(MessageId::try_from(id).ok())
    }

    #[test]
    fn the_thread_is_parsed_correctly() {
        // "requestThread names the message a continue follows".
        assert_eq!(read(r#"{"messages":[]}"#), Thread::None);
        assert_eq!(read(r#"{"thread":{"type":"create"}}"#), Thread::Create);
        assert_eq!(
            read(r#"{"thread":{"type":"continue","previous_message_id":"msg_1"}}"#),
            continues("msg_1")
        );
        assert_eq!(
            read(
                r#"{"thread":{"type":"create"},"messages":[{"role":"user","content":"continue"}]}"#
            ),
            Thread::Create
        );
        assert_eq!(read(r#"{"thread":{"type":"continue"}}"#), Thread::Create);
        assert_eq!(read(r#"{"thread":"continue""#), Thread::None);
        assert_eq!(read(r#"{"thread":"#), Thread::Create);
        assert_eq!(read(""), Thread::None);
    }

    #[test]
    fn shapes_and_spellings_follow_json_parse() {
        // Escapes are decoded, as JSON.parse decodes them.
        assert_eq!(
            read(&r#"{"x":"continue","thread":{"ty~u0070e":"cont~u0069nue","previous_message_id":"msg_~u0033"}}"#.replace('~', "\\")),
            continues("msg_3")
        );
        // Escaped `"continue"` still triggers continue detection.
        assert_eq!(
            read(
                &r#"{"thread":{"type":"cont~u0069nue","previous_message_id":"msg_1"}}"#
                    .replace('~', "\\")
            ),
            continues("msg_1")
        );
        assert_eq!(read(r#"{"thread":[],"x":"continue"}"#), Thread::Create);
        assert_eq!(read(r#"{"thread":null,"x":"continue"}"#), Thread::None);
        assert_eq!(read(r#"{"thread":"continue"}"#), Thread::None);
        assert_eq!(read(r#"["thread","continue"]"#), Thread::None);
        let empty = r#"{"thread":{"type":"continue","previous_message_id":""}}"#;
        assert_eq!(read(empty), Thread::Create);
        let long = format!(
            r#"{{"thread":{{"type":"continue","previous_message_id":"{}"}}}}"#,
            "m".repeat(129)
        );
        assert_eq!(read(&long), Thread::Continue(None));
        let id_not_string = r#"{"thread":{"type":"continue","previous_message_id":7}}"#;
        assert_eq!(read(id_not_string), Thread::Create);
    }

    #[test]
    fn a_body_that_only_mentions_a_thread_names_none() {
        // Nested `"thread"` keys or scalar root `thread` values do not start a thread.
        for body in [
            r#"{"tools":[{"input_schema":{"properties":{"thread":{"type":"string"}}}}]}"#,
            r#"{"thread":"x"}"#,
            r#"{"thread":7,"messages":[]}"#,
            r#"{"metadata":{"thread":{"type":"create"}}}"#,
        ] {
            assert_eq!(read(body), Thread::None, "{body}");
        }
    }
}
