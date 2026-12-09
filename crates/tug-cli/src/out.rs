//! A line of output, built from parts whose text is safe by their type.

use std::fmt::{self, Display, Write as _};
use std::net::SocketAddr;

use tug_protocol::{Text, Timestamp};

const ESC: &str = "\x1b[";
const RESET: &str = "\x1b[0m";

/// One line a command writes, without its line break. It is built from four
/// kinds of part and no other: the command's own words, a [`Text`] from a
/// reply or from the command's surroundings, a value the command formats
/// itself, and a style around any of them. So text from outside reaches a
/// terminal only as a `Text`, which lost its control characters and escape
/// sequences where it was made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Line {
    parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Word(&'static str),
    Text(Text),
    Shown(String),
    Styled(Style, Line),
}

/// A color or a weight around a part. Color is a help and never the only
/// sign: every colored thing also has its word or its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Style {
    Bold,
    Dim,
    Gray,
    Green,
    Yellow,
    Red,
    Cyan,
    /// A color of 24 bits, for the cells of a bar.
    Rgb(u8, u8, u8),
}

/// A value a command formats itself: a number, a moment, an address, or one
/// of the formats of `crate::format`. A string is none of these, so `shown`
/// cannot carry text from outside past the cleaning a [`Text`] gets.
pub(crate) trait Shown: Display {}

impl Shown for u32 {}
impl Shown for u64 {}
impl Shown for i32 {}
impl Shown for i64 {}
impl Shown for usize {}
impl Shown for SocketAddr {}
impl Shown for Timestamp {}

impl Line {
    /// An empty line.
    pub(crate) fn new() -> Line {
        Line::default()
    }

    /// The line `word` alone.
    pub(crate) fn of(word: &'static str) -> Line {
        Line::new().word(word)
    }

    /// The command's own words.
    pub(crate) fn word(mut self, word: &'static str) -> Line {
        self.parts.push(Part::Word(word));
        self
    }

    /// Text from a reply, or from the command's surroundings made into a
    /// [`Text`] first.
    pub(crate) fn text(mut self, text: &Text) -> Line {
        self.parts.push(Part::Text(text.clone()));
        self
    }

    /// A value the command formats itself.
    pub(crate) fn shown(mut self, value: impl Shown) -> Line {
        self.parts.push(Part::Shown(value.to_string()));
        self
    }

    /// `inner` in `style`.
    pub(crate) fn styled(mut self, style: Style, inner: Line) -> Line {
        self.parts.push(Part::Styled(style, inner));
        self
    }

    /// The parts of `other` after these.
    pub(crate) fn then(mut self, other: Line) -> Line {
        self.parts.extend(other.parts);
        self
    }

    /// `lines` one after another, with `between` between each two.
    pub(crate) fn join(lines: impl IntoIterator<Item = Line>, between: &'static str) -> Line {
        lines
            .into_iter()
            .enumerate()
            .fold(Line::new(), |joined, (index, line)| {
                let joined = if index == 0 {
                    joined
                } else {
                    joined.word(between)
                };
                joined.then(line)
            })
    }

    /// The line as text, with the escape sequences of its styles when
    /// `color` is on.
    pub(crate) fn render(&self, color: bool) -> String {
        let mut out = String::new();
        self.write(&mut out, color);
        out
    }

    fn write(&self, out: &mut String, color: bool) {
        for part in &self.parts {
            match part {
                Part::Word(word) => out.push_str(word),
                Part::Text(text) => out.push_str(text.as_str()),
                Part::Shown(shown) => out.push_str(shown),
                Part::Styled(style, inner) if color => {
                    out.push_str(ESC);
                    style.write_code(out);
                    out.push('m');
                    inner.write(out, color);
                    out.push_str(RESET);
                }
                Part::Styled(_, inner) => inner.write(out, color),
            }
        }
    }
}

impl Style {
    /// The style's SGR parameters.
    fn write_code(self, out: &mut String) {
        let code = match self {
            Style::Bold => "1",
            Style::Dim => "2",
            Style::Gray => "90",
            Style::Green => "32",
            Style::Yellow => "33",
            Style::Red => "31",
            Style::Cyan => "36",
            Style::Rgb(red, green, blue) => {
                // Writing to a `String` cannot fail.
                let _ = write!(out, "38;2;{red};{green};{blue}");
                return;
            }
        };
        out.push_str(code);
    }
}

/// `Line::of(word)` in `style`, the most common styled part.
pub(crate) fn styled(style: Style, word: &'static str) -> Line {
    Line::new().styled(style, Line::of(word))
}

/// A label padded with spaces to a width pads its labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Padded(pub(crate) &'static str, pub(crate) usize);

impl Display for Padded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:<width$}", self.0, width = self.1)
    }
}

impl Shown for Padded {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_renders_its_parts_and_its_styles_only_with_color() {
        let line = Line::of("Active")
            .word(" ")
            .styled(Style::Cyan, Line::new().text(&Text::new("work\u{1b}[2J")))
            .word(" ")
            .shown(42_u32)
            .word(" ")
            .styled(Style::Rgb(35, 209, 96), Line::of("█"));
        assert_eq!(line.render(false), "Active work 42 █");
        assert_eq!(
            line.render(true),
            "Active \x1b[36mwork\x1b[0m 42 \x1b[38;2;35;209;96m█\x1b[0m"
        );
        let joined = Line::join([Line::of("a"), Line::of("b"), Line::of("c")], ", ");
        assert_eq!(joined.render(false), "a, b, c");
        assert_eq!(
            Line::new().shown(Padded("Plan", 8)).render(false),
            "Plan    "
        );
    }
}
