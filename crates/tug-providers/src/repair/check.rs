//! Single-pass validation check for whether a body with tool blocks needs
//! repair.
//!
//! Because almost every request with tool blocks is already properly paired, a
//! `serde_json` visitor validates the JSON while holding each message's tool
//! IDs as borrowed slices in a fixed-size stack array and comparing adjacent
//! messages in place. This builds no DOM tree and allocates only `serde_json`'s
//! container stack.

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Maximum tool blocks of each kind per message compared in place on the stack.
///
/// Messages exceeding this limit fall back to the full repair pass.
const CHECKED_IDS: usize = 32;

/// What the check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Check {
    /// The body goes up as it came: it is not JSON, has no message list, is a
    /// thread `continue`, or every tool block in it is paired.
    Leave,
    /// The repair's own pass decides: something is unpaired, or the check
    /// could not tell.
    Look,
}

/// Checks whether `body` (known to contain a tool-block marker) may need
/// repair.
///
/// Returning [`Check::Leave`] means the body is invalid JSON, lacks a
/// `messages` array, is a thread `continue`, or has every `tool_use` matched
/// by a `tool_result` in the immediately following message with no empty
/// content arrays. Keys, `type` values, and IDs decode escapes using
/// last-key-wins semantics.
///
/// Returns [`Check::Look`] whenever something is unpaired or cannot be verified
/// in one pass (more than [`CHECKED_IDS`] tool blocks of one kind in a message,
/// an escaped tool ID, non-UTF-8 string bytes, a lone surrogate, or an
/// out-of-range JSON number).
pub(super) fn check(body: &[u8]) -> Check {
    // A root that is not an object has no message list, whether or not it
    // is JSON.
    if body.get(crate::json::skip_ws(body, 0)) != Some(&b'{') {
        return Check::Leave;
    }
    let mut reader = serde_json::Deserializer::from_slice(body);
    let read = reader
        .deserialize_map(Root)
        .and_then(|read| reader.end().map(|()| read));
    match read {
        Ok(Body {
            list: Some(List::Unpaired),
            continues: false,
        }) => Check::Look,
        Ok(Body { .. }) => Check::Leave,
        Err(_) if crate::json::is_valid(body) => Check::Look,
        Err(_) => Check::Leave,
    }
}

/// The root object: its last `messages` and its last `thread`.
#[derive(Debug, Default)]
struct Body {
    list: Option<List>,
    continues: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    /// Every tool block is paired and no content is an empty list.
    Paired,
    /// Something is unpaired, or the check could not tell.
    Unpaired,
    /// `messages` is not an array, so there is nothing to repair.
    NotAnArray,
}

/// A key the check reads, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Messages,
    Thread,
    Content,
    Type,
    Id,
    ToolUseId,
    Other,
}

impl<'de> de::Deserialize<'de> for Key {
    /// Decodes keys via `deserialize_str` so unescaped control characters are
    /// rejected as invalid JSON.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Key, D::Error> {
        deserializer.deserialize_str(KeyName)
    }
}

#[derive(Debug)]
struct KeyName;

impl Visitor<'_> for KeyName {
    type Value = Key;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a key")
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<Key, E> {
        Ok(match name {
            "messages" => Key::Messages,
            "thread" => Key::Thread,
            "content" => Key::Content,
            "type" => Key::Type,
            "id" => Key::Id,
            "tool_use_id" => Key::ToolUseId,
            _ => Key::Other,
        })
    }
}

/// The visits of a value that is neither a string nor a container, each
/// giving `$value`. `serde_json` calls no other for such a value.
macro_rules! scalars_give {
    ($value:expr) => {
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($value)
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($value)
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($value)
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($value)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok($value)
        }
    };
}

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

#[derive(Debug)]
struct Root;

impl<'de> Visitor<'de> for Root {
    type Value = Body;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a request body")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Body, A::Error> {
        let mut body = Body::default();
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Messages => body.list = Some(map.next_value_seed(Messages)?),
                Key::Thread => body.continues = map.next_value_seed(Thread)?,
                Key::Content | Key::Type | Key::Id | Key::ToolUseId | Key::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(body)
    }
}

/// The `thread` value: whether it is an object whose last `type` is the
/// string `continue`.
#[derive(Debug)]
struct Thread;

impl<'de> DeserializeSeed<'de> for Thread {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Thread {
    type Value = bool;

    scalars_give!(false);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a thread")
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<bool, E> {
        Ok(false)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<bool, A::Error> {
        drain_seq(seq).map(|()| false)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let mut continues = false;
        while let Some(key) = map.next_key::<Key>()? {
            if key == Key::Type {
                continues = map.next_value_seed(ReadText)? == Word::Continue;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(continues)
    }
}

/// The message list: whether every tool block in it is paired.
#[derive(Debug)]
struct Messages;

impl<'de> DeserializeSeed<'de> for Messages {
    type Value = List;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<List, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Messages {
    type Value = List;

    scalars_give!(List::NotAnArray);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a message list")
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<List, E> {
        Ok(List::NotAnArray)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<List, A::Error> {
        drain_map(map).map(|()| List::NotAnArray)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<List, A::Error> {
        // The calls of the message before, which this one's results must be.
        let mut calls = Ids::default();
        let (mut uses, mut results) = (Ids::default(), Ids::default());
        loop {
            let message = Message {
                uses: &mut uses,
                results: &mut results,
            };
            match seq.next_element_seed(message)? {
                None => break,
                Some(Read::Held) if calls.same_as(&results) => {
                    std::mem::swap(&mut calls, &mut uses);
                }
                Some(Read::Held | Read::Unsure) => {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    return Ok(List::Unpaired);
                }
            }
        }
        let paired = calls.same_as(&Ids::default());
        Ok(if paired { List::Paired } else { List::Unpaired })
    }
}

/// What reading one message gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// Its IDs are in the seed's two lists.
    Held,
    /// Its content is an empty list, which the repair drops, or the check
    /// cannot hold its IDs.
    Unsure,
}

/// One message, whose `tool_use` and `tool_result` IDs it writes to `uses` and
/// `results`. A message that is not an object, or whose last `content` is not a
/// list, holds none.
#[derive(Debug)]
struct Message<'a, 'de> {
    uses: &'a mut Ids<'de>,
    results: &'a mut Ids<'de>,
}

impl<'de> DeserializeSeed<'de> for Message<'_, 'de> {
    type Value = Read;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Read, D::Error> {
        self.uses.clear();
        self.results.clear();
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Message<'_, 'de> {
    type Value = Read;

    scalars_give!(Read::Held);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a message")
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Read, E> {
        Ok(Read::Held)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Read, A::Error> {
        drain_seq(seq).map(|()| Read::Held)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Read, A::Error> {
        let mut read = Read::Held;
        while let Some(key) = map.next_key::<Key>()? {
            if key == Key::Content {
                // Last `content` field wins when repeated.
                self.uses.clear();
                self.results.clear();
                let content = Content {
                    uses: &mut *self.uses,
                    results: &mut *self.results,
                };
                read = map.next_value_seed(content)?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(read)
    }
}

/// A message's `content`, whose tool IDs it writes when it is a list of
/// blocks.
#[derive(Debug)]
struct Content<'a, 'de> {
    uses: &'a mut Ids<'de>,
    results: &'a mut Ids<'de>,
}

impl<'de> DeserializeSeed<'de> for Content<'_, 'de> {
    type Value = Read;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Read, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Content<'_, 'de> {
    type Value = Read;

    scalars_give!(Read::Held);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a message's content")
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Read, E> {
        Ok(Read::Held)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Read, A::Error> {
        drain_map(map).map(|()| Read::Held)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Read, A::Error> {
        let mut read = Read::Unsure;
        let mut held = true;
        while let Some(block) = seq.next_element_seed(Block)? {
            read = Read::Held;
            held &= match block {
                Tool::Use(id) => self.uses.push(id),
                Tool::Result(id) => self.results.push(id),
                Tool::Other => true,
                Tool::Unreadable => false,
            };
        }
        Ok(if held { read } else { Read::Unsure })
    }
}

/// A content block, as the repair sorts it.
#[derive(Debug, Clone, Copy)]
enum Tool<'de> {
    /// A `tool_use` with a string `id`.
    Use(&'de str),
    /// A `tool_result` with a string `tool_use_id`.
    Result(&'de str),
    /// Any other block, which is always kept.
    Other,
    /// A tool block whose ID has an escape: `serde_json` decodes it into a
    /// buffer it reuses, so it cannot be held.
    Unreadable,
}

#[derive(Debug)]
struct Block;

impl<'de> DeserializeSeed<'de> for Block {
    type Value = Tool<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Tool<'de>, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Block {
    type Value = Tool<'de>;

    scalars_give!(Tool::Other);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a content block")
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<Tool<'de>, E> {
        Ok(Tool::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Tool<'de>, A::Error> {
        drain_seq(seq).map(|()| Tool::Other)
    }

    /// Keeps the last `type`, `id`, and `tool_use_id` values in the object.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tool<'de>, A::Error> {
        let (mut kind, mut id, mut use_id) = (Text::Other, Text::Other, Text::Other);
        while let Some(key) = map.next_key::<Key>()? {
            match key {
                Key::Type => kind = map.next_value_seed(ReadText)?,
                Key::Id => id = map.next_value_seed(ReadText)?,
                Key::ToolUseId => use_id = map.next_value_seed(ReadText)?,
                Key::Messages | Key::Thread | Key::Content | Key::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let held = |text: Text<'de>, tool: fn(&'de str) -> Tool<'de>| match text {
            Text::Held(id) => tool(id),
            Text::Decoded(_) => Tool::Unreadable,
            Text::Other => Tool::Other,
        };
        Ok(if kind == Word::ToolUse {
            held(id, Tool::Use)
        } else if kind == Word::ToolResult {
            held(use_id, Tool::Result)
        } else {
            Tool::Other
        })
    }
}

/// A value the check compares as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Text<'de> {
    /// A string with no escape, as a slice of the body.
    Held(&'de str),
    /// A string with an escape, which the check compares with the known
    /// words alone. It holds whether it was one of them.
    Decoded(Word),
    /// Any value that is not a string.
    Other,
}

/// The words the check compares a `type` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    ToolUse,
    ToolResult,
    Continue,
    None,
}

impl Word {
    fn of(text: &str) -> Word {
        match text {
            "tool_use" => Word::ToolUse,
            "tool_result" => Word::ToolResult,
            "continue" => Word::Continue,
            _ => Word::None,
        }
    }
}

impl PartialEq<Word> for Text<'_> {
    fn eq(&self, word: &Word) -> bool {
        match *self {
            Text::Held(text) => Word::of(text) == *word,
            Text::Decoded(decoded) => decoded == *word,
            Text::Other => false,
        }
    }
}

/// The seed and visitor that read a value as [`Text`].
#[derive(Debug)]
struct ReadText;

impl<'de> DeserializeSeed<'de> for ReadText {
    type Value = Text<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Text<'de>, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ReadText {
    type Value = Text<'de>;

    scalars_give!(Text::Other);

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a string")
    }

    fn visit_borrowed_str<E: de::Error>(self, text: &'de str) -> Result<Text<'de>, E> {
        Ok(Text::Held(text))
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Text<'de>, E> {
        Ok(Text::Decoded(Word::of(text)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Text<'de>, A::Error> {
        drain_seq(seq).map(|()| Text::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Text<'de>, A::Error> {
        drain_map(map).map(|()| Text::Other)
    }
}

/// Up to [`CHECKED_IDS`] tool IDs of one kind in one message.
#[derive(Debug, Default)]
struct Ids<'de> {
    ids: [&'de str; CHECKED_IDS],
    len: usize,
}

impl<'de> Ids<'de> {
    /// Adds `id`, or says `false` when the list is full.
    fn push(&mut self, id: &'de str) -> bool {
        let Some(slot) = self.ids.get_mut(self.len) else {
            return false;
        };
        *slot = id;
        self.len += 1;
        true
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn iter(&self) -> impl Iterator<Item = &&'de str> {
        self.ids.iter().take(self.len)
    }

    /// Whether the two hold the same IDs, each read as a set.
    fn same_as(&self, other: &Ids<'_>) -> bool {
        let within = |a: &Ids<'_>, b: &Ids<'_>| a.iter().all(|id| b.iter().any(|have| have == id));
        within(self, other) && within(other, self)
    }
}
