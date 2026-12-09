//! Lenient ECMA-262 whitespace trimming and numeric prefix parsing
//! (`parseFloat`, `parseInt(_, 10)`, `trim`, and `\s`) for HTTP headers and
//! error payloads.

/// Whether `c` is white space to JavaScript: its `WhiteSpace` and
/// `LineTerminator` (ECMA-262, sections 12.2 and 12.3). It is what `trim`
/// removes, what `parseFloat` and `parseInt` skip, and what `\s` matches.
pub(crate) fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `text.trim()`.
pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `parseFloat(text)`, or `None` where it gives `NaN`: the longest start of
/// `text`, after white space, that is a decimal literal or `Infinity` with an
/// optional sign. `1e400` and `Infinity` give an infinity, as in JavaScript.
pub(crate) fn parse_float(text: &str) -> Option<f64> {
    let text = text.trim_start_matches(is_space);
    let negative = text.starts_with('-');
    let signed = usize::from(text.starts_with(['+', '-']));
    let unsigned = text.get(signed..)?;
    if unsigned.starts_with("Infinity") {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let length = decimal_length(unsigned.as_bytes())?;
    text.get(..signed + length)?.parse().ok()
}

/// `parseInt(text, 10)`, or `None` where it gives `NaN`: the digits at the
/// start of `text`, after white space and an optional sign, as a number. A
/// figure too large for a double is an infinity, as in JavaScript.
pub(crate) fn parse_int(text: &str) -> Option<f64> {
    let text = text.trim_start_matches(is_space);
    let signed = usize::from(text.starts_with(['+', '-']));
    let digits = digits(text.as_bytes(), signed);
    if digits == 0 {
        return None;
    }
    let figure: f64 = text.get(signed..signed + digits)?.parse().ok()?;
    Some(if text.starts_with('-') {
        -figure
    } else {
        figure
    })
}

/// The length of the longest decimal literal at the start of `bytes`:
/// digits with an optional fraction, or a fraction alone, then an optional
/// exponent that is kept only when it has digits.
fn decimal_length(bytes: &[u8]) -> Option<usize> {
    let whole = digits(bytes, 0);
    let mut end = whole;
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits(bytes, end + 1);
        if whole + fraction == 0 {
            return None;
        }
        end += 1 + fraction;
    } else if whole == 0 {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(bytes, end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    Some(end)
}

/// How many ASCII digits start at `from`.
fn digits(bytes: &[u8], from: usize) -> usize {
    bytes
        .get(from..)
        .unwrap_or_default()
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_float_takes_the_longest_decimal_start_as_javascript_does() {
        // Verified against ECMA-262 `parseFloat(text)` semantics.
        for (text, want) in [
            ("0.75", Some(0.75)),
            ("  0.5abc", Some(0.5)),
            ("\u{a0}1", Some(1.0)),
            ("1.", Some(1.0)),
            (".5", Some(0.5)),
            ("-.5", Some(-0.5)),
            ("1.e5", Some(100_000.0)),
            ("1e", Some(1.0)),
            ("1e+", Some(1.0)),
            ("2E-1x", Some(0.2)),
            ("+3", Some(3.0)),
            ("0x10", Some(0.0)),
            ("1,5", Some(1.0)),
        ] {
            assert_eq!(parse_float(text), want, "{text:?}");
        }
        for text in [
            "", " ", ".", "-", "e5", ".e5", "abc", "inf", "NaN", "\u{85}1",
        ] {
            assert_eq!(parse_float(text), None, "{text:?}");
        }
        assert_eq!(parse_float("Infinityx"), Some(f64::INFINITY));
        assert_eq!(parse_float("-Infinity"), Some(f64::NEG_INFINITY));
        assert_eq!(parse_float("1e400"), Some(f64::INFINITY));
    }

    #[test]
    fn parse_int_takes_the_leading_digits_and_nothing_after() {
        for (text, want) in [
            ("1800000000", Some(1_800_000_000.0)),
            ("  -12x", Some(-12.0)),
            ("1.7e9", Some(1.0)),
            ("+30", Some(30.0)),
            ("0x10", Some(0.0)),
            ("30, 60", Some(30.0)),
        ] {
            assert_eq!(parse_int(text), want, "{text:?}");
        }
        for text in ["", "-", "x1", "Infinity", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            assert_eq!(parse_int(text), None, "{text:?}");
        }
        assert_eq!(parse_int(&"9".repeat(400)), Some(f64::INFINITY));
    }

    #[test]
    fn trim_removes_what_javascript_calls_white_space() {
        assert_eq!(trim("\u{feff}\u{a0} FALSE \t"), "FALSE");
        assert_eq!(trim("\u{85}x"), "\u{85}x");
    }
}
