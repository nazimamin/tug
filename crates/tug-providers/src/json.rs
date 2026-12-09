//! Byte-range JSON reader for stream events, usage payloads, request fields,
//! and tool-block repair.
//!
//! Works directly on byte slices without allocating a DOM tree, allocating
//! only when decoding a string that contains escape sequences. String equality
//! against a known literal decodes on the fly with zero allocations.
//!
//! [`is_valid`] checks whether bytes form a single valid JSON value. All other
//! helpers expect validated input and remain bounds-safe on any bytes.

use std::borrow::Cow;
use std::ops::Range;

use serde::de::IgnoredAny;

/// Returns `true` when `bytes` contains one valid JSON value with optional
/// surrounding whitespace.
///
/// Uses `serde_json` with arbitrary nesting depth. Lone surrogate escapes and
/// non-UTF-8 bytes inside strings are accepted and decoded lossily as U+FFFD
/// when read. Only container nesting deeper than one level allocates.
pub(crate) fn is_valid(bytes: &[u8]) -> bool {
    serde_json::from_slice::<IgnoredAny>(bytes).is_ok()
}

/// The range of the one value in validated `bytes`, white space trimmed.
pub(crate) fn root(bytes: &[u8]) -> Range<usize> {
    let start = skip_ws(bytes, 0);
    start..value_end(bytes, start)
}

/// What a value is, by its first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Object,
    Array,
    String,
    /// A number, `true`, `false` or `null`.
    Scalar,
}

pub(crate) fn kind(bytes: &[u8], value: &Range<usize>) -> Kind {
    match bytes.get(value.start) {
        Some(b'{') => Kind::Object,
        Some(b'[') => Kind::Array,
        Some(b'"') => Kind::String,
        _ => Kind::Scalar,
    }
}

/// The members of the object at `object`, as the ranges of each key (with its
/// quotes) and of its value, in the order they are written.
pub(crate) fn members<'b>(bytes: &'b [u8], object: &Range<usize>) -> Members<'b> {
    Members {
        b: bytes,
        i: object.start + 1,
        end: object.end,
    }
}

/// Returns the value range of the last member named `key` (last-key-wins
/// semantics for duplicate object keys).
pub(crate) fn member(bytes: &[u8], object: &Range<usize>, key: &str) -> Option<Range<usize>> {
    if kind(bytes, object) != Kind::Object {
        return None;
    }
    members(bytes, object)
        .filter(|(name, _)| is_text(bytes, name, key))
        .last()
        .map(|(_, value)| value)
}

/// The elements of the array at `array`.
pub(crate) fn elements<'b>(bytes: &'b [u8], array: &Range<usize>) -> Elements<'b> {
    Elements {
        b: bytes,
        i: array.start + 1,
        end: array.end,
    }
}

/// Decodes the JSON string at `value`, or returns `None` if it is not a
/// string. Invalid UTF-8 bytes are replaced with U+FFFD.
pub(crate) fn text<'b>(bytes: &'b [u8], value: &Range<usize>) -> Option<Cow<'b, str>> {
    Some(decoded(inner(bytes, value)?))
}

/// The bytes between the quotes of the string at `value`, or `None` when the
/// value is not a string.
pub(crate) fn inner<'b>(bytes: &'b [u8], value: &Range<usize>) -> Option<&'b [u8]> {
    if kind(bytes, value) != Kind::String || value.end < value.start + 2 {
        return None;
    }
    bytes.get(value.start + 1..value.end - 1)
}

/// The text of a string's `inner` bytes, escapes decoded, as [`text`] gives
/// it. A string with no escape is borrowed.
pub(crate) fn decoded(inner: &[u8]) -> Cow<'_, str> {
    if !inner.contains(&b'\\') {
        return String::from_utf8_lossy(inner);
    }
    Cow::Owned(unescape(inner))
}

/// Whether the value at `value` is the string `want`.
pub(crate) fn is_text(bytes: &[u8], value: &Range<usize>, want: &str) -> bool {
    inner(bytes, value).is_some_and(|inner| inner_is(inner, want))
}

/// Whether a string's `inner` bytes, decoded, are `want`, with nothing
/// allocated. Bytes with no backslash are compared as they are, which is
/// exact against an ASCII `want`: a byte that is not UTF-8 decodes to
/// U+FFFD, which no ASCII text holds.
pub(crate) fn inner_is(inner: &[u8], want: &str) -> bool {
    if want.is_ascii() && !inner.contains(&b'\\') {
        return inner == want.as_bytes();
    }
    chars(inner).eq(want.chars())
}

/// The characters of a string's `inner` bytes, one at a time: escapes
/// decoded and bytes that are not UTF-8 read as U+FFFD, the text [`decoded`]
/// makes.
pub(crate) fn chars(inner: &[u8]) -> Chars<'_> {
    Chars {
        rest: inner,
        valid: "".chars(),
        replacement: false,
    }
}

/// The iterator of [`chars`].
#[derive(Debug, Clone)]
pub(crate) struct Chars<'b> {
    /// The bytes not yet decoded.
    rest: &'b [u8],
    /// The UTF-8 run being read.
    valid: std::str::Chars<'b>,
    /// Whether a U+FFFD follows the run, for bytes that were not UTF-8.
    replacement: bool,
}

impl Iterator for Chars<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        loop {
            if let Some(c) = self.valid.next() {
                return Some(c);
            }
            if std::mem::take(&mut self.replacement) {
                return Some('\u{fffd}');
            }
            if self.rest.first() == Some(&b'\\') {
                let (decoded, used) = escape(self.rest, 1);
                self.rest = self.rest.get(1 + used..).unwrap_or_default();
                return Some(decoded);
            }
            // The run up to the next escape, read as `from_utf8_lossy` reads
            // it. An escape's own bytes start a character, so a broken
            // sequence never runs on into one, and decoding run by run
            // decodes the whole as `unescape` does.
            let end = memchr::memchr(b'\\', self.rest).unwrap_or(self.rest.len());
            let chunk = self.rest.get(..end)?.utf8_chunks().next()?;
            let read = chunk.valid().len() + chunk.invalid().len();
            self.valid = chunk.valid().chars();
            self.replacement = !chunk.invalid().is_empty();
            self.rest = self.rest.get(read..).unwrap_or_default();
        }
    }
}

/// The value at `value` as a whole number of zero or more, or `None` for
/// anything else.
pub(crate) fn whole_number(bytes: &[u8], value: &Range<usize>) -> Option<u64> {
    let digits = bytes.get(value.clone())?;
    let text = std::str::from_utf8(digits).ok()?;
    if let Ok(whole) = text.parse::<u64>() {
        return Some(whole);
    }
    // Accept whole numbers written in float or exponent form (such as `12.0` or `1e3`).
    let number = text.parse::<f64>().ok()?;
    let whole = number.is_finite() && number >= 0.0 && number.fract() == 0.0;
    // A whole f64 below 2^64 converts exactly; the cast saturates above.
    whole.then_some(number as u64)
}

pub(crate) fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes
        .get(i)
        .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
    {
        i += 1;
    }
    i
}

/// The end of the value that starts at `start`, in validated bytes.
pub(crate) fn value_end(bytes: &[u8], start: usize) -> usize {
    match bytes.get(start) {
        Some(b'"') => string_end(bytes, start),
        Some(b'{' | b'[') => container_end(bytes, start),
        _ => {
            let rest = bytes.get(start..).unwrap_or_default();
            let length = rest
                .iter()
                .position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                .unwrap_or(rest.len());
            start + length
        }
    }
}

/// The end of the string whose opening quote is at `start`: one past its
/// closing quote, or the end of the bytes.
pub(crate) fn string_end(bytes: &[u8], start: usize) -> usize {
    closing_quote(bytes, start).map_or(bytes.len(), |close| close + 1)
}

/// The index of the quote that closes the string opened at `open`, past any
/// escaped quote, or `None` when the bytes end first. The bytes in between
/// are skipped, not walked one by one, which is what keeps the scanners of a
/// megabyte body fast: most of a body is the text of its messages.
pub(crate) fn closing_quote(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    loop {
        let rest = bytes.get(i..)?;
        let at = memchr::memchr2(b'"', b'\\', rest)?;
        if rest.get(at) == Some(&b'"') {
            return Some(i + at);
        }
        i += at + 2;
    }
}

fn container_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0_usize;
    let mut i = start;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'"' => {
                i = string_end(bytes, i);
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

#[derive(Debug)]
pub(crate) struct Members<'b> {
    b: &'b [u8],
    i: usize,
    end: usize,
}

impl Iterator for Members<'_> {
    type Item = (Range<usize>, Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        let key_start = skip_ws(self.b, self.i);
        if key_start >= self.end || self.b.get(key_start) != Some(&b'"') {
            return None;
        }
        let key_end = string_end(self.b, key_start);
        let colon = skip_ws(self.b, key_end);
        let value_start = skip_ws(self.b, colon + 1);
        let end = value_end(self.b, value_start).min(self.end);
        self.i = skip_ws(self.b, end) + 1;
        Some((key_start..key_end, value_start..end))
    }
}

#[derive(Debug)]
pub(crate) struct Elements<'b> {
    b: &'b [u8],
    i: usize,
    end: usize,
}

impl Iterator for Elements<'_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Self::Item> {
        let start = skip_ws(self.b, self.i);
        if start >= self.end || matches!(self.b.get(start), None | Some(b']')) {
            return None;
        }
        let end = value_end(self.b, start).min(self.end);
        self.i = skip_ws(self.b, end) + 1;
        Some(start..end)
    }
}

/// A JSON string's inner bytes with its escapes decoded. A `\u` escape that is
/// half of a surrogate pair with no other half becomes U+FFFD.
fn unescape(inner: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(inner.len());
    let mut i = 0;
    while let Some(&b) = inner.get(i) {
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let (decoded, used) = escape(inner, i + 1);
        let mut utf8 = [0; 4];
        out.extend_from_slice(decoded.encode_utf8(&mut utf8).as_bytes());
        i += 1 + used;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The character the escape after a backslash at `at` stands for, and how
/// many bytes it used.
fn escape(inner: &[u8], at: usize) -> (char, usize) {
    let simple = match inner.get(at) {
        Some(b'b') => '\u{8}',
        Some(b'f') => '\u{c}',
        Some(b'n') => '\n',
        Some(b'r') => '\r',
        Some(b't') => '\t',
        Some(b'u') => return unicode(inner, at + 1),
        Some(&other) => char::from(other),
        None => return ('\\', 0),
    };
    (simple, 1)
}

fn unicode(inner: &[u8], at: usize) -> (char, usize) {
    let Some(high) = hex4(inner, at) else {
        return ('\u{fffd}', 1);
    };
    if (0xD800..0xDC00).contains(&high)
        && inner.get(at + 4..at + 6) == Some(b"\\u")
        && let Some(low) = hex4(inner, at + 6).filter(|low| (0xDC00..0xE000).contains(low))
    {
        let code = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
        return (char::from_u32(code).unwrap_or('\u{fffd}'), 11);
    }
    (char::from_u32(high).unwrap_or('\u{fffd}'), 5)
}

fn hex4(bytes: &[u8], at: usize) -> Option<u32> {
    let digits = std::str::from_utf8(bytes.get(at..at + 4)?).ok()?;
    u32::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with each `~` made a backslash, so a test can write a JSON
    /// escape such as `~u00e9` without the escape being read on the way in.
    fn esc(text: &str) -> String {
        text.replace('~', "\\")
    }

    #[test]
    fn the_grammar_is_the_one_json_parse_accepts() {
        for good in [
            esc(r#"{"a":[1,-0.5e+3,true,false,null,"x~"~u00e9~n"],"b":{}}"#),
            " [ ] ".to_owned(),
            "0".to_owned(),
            esc(r#""~ud800""#),
        ] {
            assert!(is_valid(good.as_bytes()), "{good}");
        }
        for bad in [
            "",
            "{",
            r#"{"a":1,}"#,
            "[1,]",
            "01",
            "-",
            "1.",
            "1e",
            r#""\x""#,
            "\"tab\there\"",
            "{} {}",
            "nul",
            "'a'",
        ] {
            assert!(!is_valid(bad.as_bytes()), "{bad}");
        }
        // Arbitrary nesting depth is supported without hitting a fixed stack limit.
        let nested = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        assert!(is_valid(nested(100_000).as_bytes()));
        assert!(!is_valid(&nested(1_000).as_bytes()[1..]));
        // Non-UTF-8 bytes inside strings are accepted and decoded lossily to U+FFFD.
        assert!(is_valid(b"\"\xff\xfe\""));
    }

    #[test]
    fn a_string_compares_decoded_with_nothing_allocated() {
        let cases = [
            ("model", "model", true),
            ("~u006dodel", "model", true),
            ("m~u006Fdel", "model", true),
            ("mode", "model", false),
            ("models", "model", false),
            ("model~", "model", false),
            ("~ud83d~ude00", "\u{1f600}", true),
            ("a~ud800b", "a\u{fffd}b", true),
            ("~n~t~/~~", "\n\t/\\", true),
            ("\u{e9}t\u{e9}", "\u{e9}t\u{e9}", true),
        ];
        for (raw, want, same) in cases {
            let raw = esc(raw);
            assert_eq!(
                inner_is(raw.as_bytes(), want),
                same,
                "{raw} against {want:?}"
            );
            assert_eq!(
                chars(raw.as_bytes()).collect::<String>(),
                decoded(raw.as_bytes()),
                "{raw}"
            );
        }
        // Invalid UTF-8 runs decode to U+FFFD, matching `from_utf8_lossy`.
        for raw in [
            &b"a\xffb"[..],
            b"\xe2\x82\\u00ac",
            b"\xf0\x9f",
            b"\\u0041\xc3",
            b"\xff\xfe\\n\xc3\xa9",
        ] {
            assert_eq!(chars(raw).collect::<String>(), decoded(raw), "{raw:?}");
        }
    }

    #[test]
    fn members_elements_and_text_read_a_value_as_ranges() {
        let owned = esc(r#" {"a" : [1, "two", {"x":3}] , "b":"t~u00e9~"st", "a": 7} "#);
        let bytes = owned.as_bytes();
        let object = root(bytes);
        assert_eq!(kind(bytes, &object), Kind::Object);
        let names: Vec<_> = members(bytes, &object)
            .map(|(name, _)| text(bytes, &name).unwrap().into_owned())
            .collect();
        assert_eq!(names, ["a", "b", "a"]);
        let first = members(bytes, &object).next().unwrap().1;
        assert_eq!(elements(bytes, &first).count(), 3);
        assert_eq!(
            whole_number(bytes, &member(bytes, &object, "a").unwrap()),
            Some(7)
        );
        let b = member(bytes, &object, "b").unwrap();
        assert_eq!(text(bytes, &b).unwrap(), "té\"st");
        assert!(member(bytes, &object, "c").is_none());
    }

    #[test]
    fn a_surrogate_pair_decodes_and_a_lone_half_does_not_panic() {
        let pair = esc(r#""~ud83d~ude00""#);
        let pair = pair.as_bytes();
        assert_eq!(text(pair, &root(pair)).unwrap(), "\u{1f600}");
        let lone = esc(r#""a~ud800b""#);
        let lone = lone.as_bytes();
        assert_eq!(text(lone, &root(lone)).unwrap(), "a\u{fffd}b");
    }

    #[test]
    fn whole_numbers_are_read_as_javascript_reads_them() {
        for (number, want) in [("12", Some(12)), ("12.0", Some(12)), ("1e3", Some(1000))] {
            assert_eq!(whole_number(number.as_bytes(), &(0..number.len())), want);
        }
        for number in ["-1", "1.5", "\"3\"", "null"] {
            assert_eq!(whole_number(number.as_bytes(), &(0..number.len())), None);
        }
    }
}
