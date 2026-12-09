//! Terminal-safe JSON formatter used by every `--json` command.
//!
//! Emits pretty-printed JSON in which terminal control characters and Unicode
//! line/paragraph separators are escaped as `\uXXXX`. The JSON data is
//! unchanged while terminals see only safe printable ASCII. Protocol `Text`
//! fields already strip control characters, and escaping here protects raw
//! string fields such as file paths and locally constructed JSON objects.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::ser::{Formatter, PrettyFormatter, Serializer};
use tug_protocol::Text;

/// `value` as pretty JSON, each character a terminal acts on escaped.
///
/// # Errors
///
/// When `value` cannot be written as JSON.
pub(crate) fn to_string(value: &impl Serialize) -> Result<String, serde_json::Error> {
    let mut written = Vec::new();
    let mut serializer = Serializer::with_formatter(&mut written, Escaping::default());
    value.serialize(&mut serializer)?;
    // Every escape is ASCII, and every other byte is the serializer's own
    // UTF-8.
    String::from_utf8(written).map_err(|_| serde::ser::Error::custom("not UTF-8"))
}

/// Whether `c` is written as an escape: whatever a `Text` never holds, and
/// the line and paragraph separators, which some terminals take as line
/// breaks.
fn escaped(c: char) -> bool {
    Text::removes(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

/// `serde_json`'s pretty printer, which escapes only the controls below
/// U+0020, with [`escaped`] characters written as escapes as well.
#[derive(Default)]
struct Escaping(PrettyFormatter<'static>);

impl Formatter for Escaping {
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (at, c) in fragment.char_indices().filter(|(_, c)| escaped(*c)) {
            writer.write_all(&fragment.as_bytes()[start..at])?;
            let mut units = [0; 2];
            for unit in c.encode_utf16(&mut units) {
                write!(writer, "\\u{unit:04x}")?;
            }
            start = at + c.len_utf8();
        }
        writer.write_all(&fragment.as_bytes()[start..])
    }

    fn begin_array<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_array(writer)
    }

    fn end_array<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array(writer)
    }

    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(writer, first)
    }

    fn end_array_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_array_value(writer)
    }

    fn begin_object<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object(writer)
    }

    fn end_object<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object(writer)
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(writer, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.begin_object_value(writer)
    }

    fn end_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.0.end_object_value(writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_a_terminal_acts_on_is_an_escape_and_the_value_is_the_same() {
        let value = serde_json::json!({
            "path": "a\u{202e}b\u{9b}c\u{200b}d\u{e000}e\u{2028}f\u{1b}[2Jg\u{fffe}",
            "kept": "na\u{ef}ve, \u{65e5}\u{672c}, \u{1f600}, tab\there",
            "list": ["\u{2066}x\u{2069}"],
        });
        let text = to_string(&value).unwrap();
        let path = "\"path\": \"a\\u202eb\\u009bc\\u200bd\\ue000e\\u2028f\\u001b[2Jg\\ufffe\"";
        assert!(text.contains(path), "{text}");
        let kept = "\"kept\": \"na\u{ef}ve, \u{65e5}\u{672c}, \u{1f600}, tab\\there\"";
        assert!(text.contains(kept), "{text}");
        assert!(text.contains("\"\\u2066x\\u2069\""), "{text}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            value
        );
        // The layout is `serde_json`'s pretty one.
        let plain = serde_json::json!({"a": [1, {"b": null}], "c": "d"});
        assert_eq!(
            to_string(&plain).unwrap(),
            serde_json::to_string_pretty(&plain).unwrap()
        );
    }
}
