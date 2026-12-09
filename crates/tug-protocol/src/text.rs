//! Sanitized display text ([`Text`]) and redacted credentials ([`Secret`]).

use std::fmt;
use std::str::Chars;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Maximum retained length of a [`Text`] value, measured in UTF-16 code units
/// for parity with browser and JavaScript string lengths.
const MAX_TEXT_UTF16_UNITS: usize = 1_000;
const ESC: char = '\u{1b}';
/// Unicode format (Cf) and private-use (Co) ranges that carry no visible glyph
/// or can reorder terminal output. Kept aligned with `tug_domain::Text`.
const FORMAT_AND_PRIVATE_USE: [(u32, u32); 24] = [
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
    (0xE000, 0xF8FF),
    (0xF0000, 0xFFFFD),
    (0x100000, 0x10FFFD),
];

/// Single-line display text sanitized for terminal output.
///
/// Values are cleaned on construction and on JSON deserialization so untrusted
/// strings cannot forge lines or inject terminal control sequences:
///
/// - CSI escape sequences and control, format, private-use, or noncharacter
///   code points are replaced with spaces.
/// - Consecutive whitespace collapses to a single ASCII space and outer
///   whitespace is trimmed.
/// - Output is truncated to at most 1,000 UTF-16 code units without splitting
///   a scalar value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Text(String);

impl Text {
    /// Sanitizes `raw` into safe single-line display text.
    ///
    /// The resulting value may be empty if `raw` contained only whitespace or
    /// disallowed characters.
    #[must_use]
    pub fn new(raw: &str) -> Text {
        Text(truncate_utf16(sanitize(raw), MAX_TEXT_UTF16_UNITS))
    }

    /// Returns the sanitized string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` if no characters remain after sanitization.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Reports whether [`Text::new`] strips `c` as a control, format,
    /// private-use, or noncharacter code point.
    ///
    /// Consumers formatting structured output (such as JSON) can use this
    /// predicate to escape the same code points consistently.
    #[must_use]
    pub fn removes(c: char) -> bool {
        is_disallowed_char(c)
    }
}

impl From<&str> for Text {
    fn from(raw: &str) -> Text {
        Text::new(raw)
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for Text {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// Deserializes a JSON string and sanitizes it immediately.
impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Text, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Text::new(&raw))
    }
}

/// Replaces CSI escape sequences and disallowed characters with spaces,
/// collapses runs of whitespace, and trims leading and trailing spaces.
fn sanitize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut gap = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        let blank = if c == ESC {
            skip_csi(&mut chars);
            true
        } else {
            c.is_whitespace() || is_disallowed_char(c)
        };
        if blank {
            gap = true;
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

/// Advances `chars` past a CSI sequence (`\x1b\[[0-?]*[ -/]*[@-~]`) when one
/// immediately follows `ESC`. Leaves `chars` unchanged otherwise.
fn skip_csi(chars: &mut Chars<'_>) {
    let mut ahead = chars.clone();
    if ahead.next() != Some('[') {
        return;
    }
    let mut next = ahead.next();
    while next.is_some_and(|c| ('\u{30}'..='\u{3f}').contains(&c)) {
        next = ahead.next();
    }
    while next.is_some_and(|c| ('\u{20}'..='\u{2f}').contains(&c)) {
        next = ahead.next();
    }
    if next.is_some_and(|c| ('\u{40}'..='\u{7e}').contains(&c)) {
        *chars = ahead;
    }
}

fn is_disallowed_char(c: char) -> bool {
    let code = u32::from(c);
    let noncharacter = (0xFDD0..=0xFDEF).contains(&code) || code & 0xFFFE == 0xFFFE;
    c.is_control()
        || noncharacter
        || FORMAT_AND_PRIVATE_USE
            .iter()
            .any(|&(low, high)| (low..=high).contains(&code))
}

/// Truncates `text` to at most `max_units` UTF-16 code units without splitting
/// a Unicode scalar value.
fn truncate_utf16(mut text: String, max_units: usize) -> String {
    let mut units = 0;
    let end = text.char_indices().find_map(|(index, c)| {
        units += c.len_utf16();
        (units > max_units).then_some(index)
    });
    if let Some(end) = end {
        text.truncate(end);
        let trimmed = text.trim_end().len();
        text.truncate(trimmed);
    }
    text
}

/// Sensitive string carried on the wire, such as a credential, API key, proxy
/// URL with password, or one-time launch token.
///
/// `Debug` prints `[redacted]`, `Display` is intentionally unimplemented, and
/// [`Secret::expose`] is the explicit accessor for reading the raw value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps `text` as a redacted secret.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Secret {
        Secret(text.into())
    }

    /// Returns the raw secret text for the single boundary that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_the_wire_loses_its_control_characters_and_escape_sequences() {
        let cases = [
            ("plain", "plain"),
            ("  two\n\nlines \t", "two lines"),
            ("red\u{1b}[31mtext\u{1b}[0m", "red text"),
            ("\u{1b}]0;title\u{7}bell", "]0;title bell"),
            ("bidi\u{202e}reversed\u{2066}", "bidi reversed"),
            ("zero\u{200b}width", "zero width"),
            ("private\u{e000}use\u{fffe}", "private use"),
            ("\u{1b}", ""),
            ("", ""),
        ];
        for (raw, safe) in cases {
            assert_eq!(Text::new(raw).as_str(), safe, "{raw:?}");
        }
        let json = serde_json::to_string("a\u{1b}[2Jb\r\nc").unwrap();
        let read: Text = serde_json::from_str(&json).unwrap();
        assert_eq!(read.as_str(), "a b c");
    }

    #[test]
    fn text_is_cut_to_1000_utf16_units_without_splitting_a_character() {
        let long = "a".repeat(1_010);
        assert_eq!(Text::new(&long).as_str().len(), 1_000);
        // A character of two UTF-16 units that would end past the cut goes.
        let wide = format!("{}\u{1f600}", "a".repeat(999));
        assert_eq!(Text::new(&wide).as_str(), "a".repeat(999));
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(bound).unwrap()).unwrap()
        }
    }

    fn adversarial_string(rng: &mut Lcg, max_tokens: usize) -> String {
        const PIECES: &[&str] = &[
            "a",
            "hello",
            " ",
            "   ",
            "\t",
            "\n",
            "\r\n",
            "\u{3000}",
            "\u{0}",
            "\u{7}",
            "\u{1b}",
            "\u{1b}[31m",
            "\u{1b}[?25l",
            "\u{1b}[1;2;3;4m",
            "\u{1b}[broken",
            "\u{1b}]0;title\u{7}",
            "\u{85}",
            "\u{9b}31m",
            "\u{200b}",
            "\u{202e}",
            "\u{2066}",
            "\u{feff}",
            "\u{e000}",
            "\u{fdd0}",
            "\u{fffe}",
            "東京",
            "\u{1f600}",
        ];
        let count = rng.below(max_tokens);
        let mut out = String::new();
        for _ in 0..count {
            out.push_str(PIECES[rng.below(PIECES.len())]);
        }
        out
    }

    fn assert_text_invariants(raw: &str) {
        let clean = Text::new(raw);
        let s = clean.as_str();
        assert!(
            s.encode_utf16().count() <= MAX_TEXT_UTF16_UNITS,
            "exceeded UTF-16 bound for {raw:?}"
        );
        assert!(
            !s.chars().any(Text::removes),
            "disallowed char survived in {s:?} from {raw:?}"
        );
        assert!(!s.contains(ESC), "ESC survived in {s:?} from {raw:?}");
        assert!(
            s.trim() == s && !s.contains("  "),
            "whitespace not normalized in {s:?} from {raw:?}"
        );
        assert!(
            s.chars().all(|c| !c.is_whitespace() || c == ' '),
            "non-ASCII whitespace survived in {s:?} from {raw:?}"
        );
        assert_eq!(Text::new(s), clean, "Text::new not idempotent for {raw:?}");
        let json = serde_json::to_string(&clean).unwrap();
        let round_tripped: Text = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped, clean, "JSON round-trip drifted for {raw:?}");
    }

    #[test]
    fn text_sanitizer_invariants_and_idempotence_hold_under_fuzzing() {
        let mut rng = Lcg(0x1337_cafe_babe_4242);
        for i in 0..3_000 {
            let max_tokens = if i % 20 == 0 { 1_100 } else { 40 };
            let raw = adversarial_string(&mut rng, max_tokens);
            assert_text_invariants(&raw);
        }
    }
}
