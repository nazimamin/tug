//! Model glob patterns: whole-ID, case-insensitive, `*`-only wildcard matching.

use std::fmt;

use crate::error::Error;
use crate::id::{is_other, utf16_len};
use crate::model::{Family, Model};

/// Maximum length of a model pattern in UTF-16 code units.
const PATTERN_MAX: usize = 128;

/// A validated glob pattern matched whole-string against model IDs without
/// regard to ASCII case.
///
/// Only `*` is special (matching zero or more characters). Every other
/// character matches literally.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelPattern(Box<str>);

impl ModelPattern {
    /// Validates `raw` as a glob pattern (trimmed, 1 to 128 chars, no control,
    /// format, private-use, or whitespace characters).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidModelPattern`] when `raw` is empty, longer than 128
    /// characters, or holds whitespace or a disallowed Unicode character.
    pub fn new(raw: &str) -> Result<ModelPattern, Error> {
        let trimmed = raw.trim();
        let bad = trimmed.is_empty()
            || utf16_len(trimmed) > PATTERN_MAX
            || trimmed.chars().any(|c| c.is_whitespace() || is_other(c));
        if bad {
            return Err(Error::InvalidModelPattern);
        }
        Ok(ModelPattern(trimmed.into()))
    }

    /// Turns a CLI word into a stored glob pattern: a bare word with no `*`
    /// becomes `*<word>*`, while a word that already carries `*` is kept as
    /// written.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidModelPattern`] when the resulting pattern is invalid.
    pub fn from_cli_word(raw: &str) -> Result<ModelPattern, Error> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('*') {
            return ModelPattern::new(trimmed);
        }
        ModelPattern::new(&format!("*{trimmed}*"))
    }

    /// The raw pattern string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this pattern matches every model (`*`, `**`, ...).
    #[must_use]
    pub fn matches_all(&self) -> bool {
        self.0.bytes().all(|b| b == b'*')
    }

    /// Whether `model` matches this pattern whole-string, ASCII
    /// case-insensitively. Zero heap allocation.
    #[must_use]
    pub fn matches(&self, model: &str) -> bool {
        glob_matches(self.0.as_bytes(), model.as_bytes())
    }

    /// Display-level overlap heuristic that strips `*` from both patterns and
    /// checks case-insensitive substring inclusion in either direction.
    ///
    /// Used to mark a standing route as shadowed by a `never` blocklist on
    /// status screens.
    #[must_use]
    pub fn overlaps_display(&self, other: &ModelPattern) -> bool {
        let a = strip_stars(&self.0);
        let b = strip_stars(&other.0);
        if a.is_empty() || b.is_empty() {
            return true;
        }
        a.contains(&b) || b.contains(&a)
    }

    /// Whether this pattern blocks `family` for status-screen display, checking
    /// the family name and every known `sample` belonging to `family`.
    #[must_use]
    pub fn blocks_family(&self, family: Family, samples: &[Model]) -> bool {
        let Some(tag) = family_tag(family) else {
            return false;
        };
        if self.matches(tag) {
            return true;
        }
        let lower = strip_stars(&self.0);
        if !lower.is_empty() && lower == tag {
            return true;
        }
        samples
            .iter()
            .any(|sample| sample.family() == family && self.matches(sample.id().as_str()))
    }
}

impl TryFrom<&str> for ModelPattern {
    type Error = Error;

    fn try_from(raw: &str) -> Result<ModelPattern, Error> {
        ModelPattern::new(raw)
    }
}

impl fmt::Display for ModelPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Returns the first pattern in `patterns` that blocks `family` for display.
#[must_use]
pub fn find_family_block<'a>(
    patterns: &'a [ModelPattern],
    family: Family,
    samples: &[Model],
) -> Option<&'a ModelPattern> {
    patterns
        .iter()
        .find(|pat| pat.blocks_family(family, samples))
}

/// Iterative two-pointer wildcard match (`*` matches 0+ bytes, ASCII
/// case-insensitive). Runs in O(n) typical time with zero heap allocations.
fn glob_matches(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if pat.get(p) == Some(&b'*') {
            p += 1;
            star = Some((p, t));
        } else if pat
            .get(p)
            .is_some_and(|pb| pb.eq_ignore_ascii_case(&text[t]))
        {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            let next_t = st + 1;
            star = Some((sp, next_t));
            p = sp;
            t = next_t;
        } else {
            return false;
        }
    }
    while pat.get(p) == Some(&b'*') {
        p += 1;
    }
    p == pat.len()
}

fn strip_stars(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '*')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn family_tag(family: Family) -> Option<&'static str> {
    match family {
        Family::Fable => Some("fable"),
        Family::Sonnet => Some("sonnet"),
        Family::Opus => Some("opus"),
        Family::Haiku => Some("haiku"),
        Family::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_whole_id_case_insensitively_with_star_only() {
        let p = ModelPattern::new("*fable*").unwrap();
        assert!(p.matches("claude-fable-5-1"));
        assert!(p.matches("CLAUDE-FABLE-5"));
        assert!(!p.matches("claude-opus-5-5"));

        // Dots, brackets, pluses, and question marks are literal.
        let lit = ModelPattern::new("claude-opus-5.5[1m]?+").unwrap();
        assert!(lit.matches("claude-opus-5.5[1m]?+"));
        assert!(!lit.matches("claude-opus-5X5[1m]?+"));

        let exact = ModelPattern::new("claude-opus-5").unwrap();
        assert!(exact.matches("claude-opus-5"));
        assert!(!exact.matches("claude-opus-5-5"));
    }

    #[test]
    fn cli_bare_word_expands_to_contains_glob() {
        assert_eq!(
            ModelPattern::from_cli_word("fable").unwrap().as_str(),
            "*fable*"
        );
        assert_eq!(
            ModelPattern::from_cli_word("claude-fable-*")
                .unwrap()
                .as_str(),
            "claude-fable-*"
        );
        assert!(ModelPattern::new("").is_err());
        assert!(ModelPattern::new("bad pattern").is_err());
        assert!(ModelPattern::new("bad\x1b[31m").is_err());
    }

    #[test]
    fn family_block_and_display_overlap() {
        let blocked = [ModelPattern::new("*fable*").unwrap()];
        let sample_fable = Model::new(
            crate::id::ModelId::new("claude-fable-5").unwrap(),
            Family::Fable,
        );
        let sample_opus = Model::new(
            crate::id::ModelId::new("claude-opus-5").unwrap(),
            Family::Opus,
        );
        let samples = [sample_fable, sample_opus];
        assert_eq!(
            find_family_block(&blocked, Family::Fable, &samples),
            Some(&blocked[0])
        );
        assert_eq!(find_family_block(&blocked, Family::Opus, &samples), None);

        let route = ModelPattern::new("claude-fable-*").unwrap();
        assert!(route.overlaps_display(&blocked[0]));
        let other = ModelPattern::new("*opus*").unwrap();
        assert!(!route.overlaps_display(&other));
    }
}
