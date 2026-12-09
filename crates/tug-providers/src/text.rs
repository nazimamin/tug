//! Text from outside cut shorter than the domain's [`Text`] keeps it.

use tug_domain::Text;

/// Sanitizes `raw` via [`Text::new`] and truncates it to at most `max` UTF-16
/// code units, returning `None` when nothing remains.
pub(crate) fn safe_line(raw: &str, max: usize) -> Option<Text> {
    let cleaned = Text::new(raw)?;
    let mut units = 0;
    let end = cleaned
        .as_str()
        .char_indices()
        .find_map(|(index, c)| {
            units += c.len_utf16();
            (units > max).then_some(index)
        })
        .unwrap_or(cleaned.as_str().len());
    match cleaned.as_str().get(..end) {
        Some(cut) if end < cleaned.as_str().len() => Text::new(cut),
        Some(_) | None => Some(cleaned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_cleaned_then_cut() {
        assert_eq!(safe_line("ab\u{1b}[31mcd", 80).unwrap().as_str(), "ab cd");
        assert_eq!(safe_line(&"x".repeat(150), 80).unwrap().as_str().len(), 80);
        assert_eq!(safe_line("\u{7}", 80), None);
    }
}
