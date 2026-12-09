//! Which family a model belongs to, read from its ID.

use tug_domain::{Family, Model, ModelId};

/// Family keywords in precedence order (ASCII case-insensitive). If a model ID
/// matches more than one keyword, the first entry wins.
const FAMILIES: [(&str, Family); 4] = [
    ("fable", Family::Fable),
    ("sonnet", Family::Sonnet),
    ("opus", Family::Opus),
    ("haiku", Family::Haiku),
];

/// Sample models used by pool views for the two weekly-bucket families: Opus
/// (representing the shared weekly bucket) and Fable (its own bucket).
const SAMPLES: [(Family, &str); 2] = [
    (Family::Opus, "claude-opus-5"),
    (Family::Fable, "claude-fable-5"),
];

/// Representative model of each Claude family (`Fable`, `Opus`, `Sonnet`,
/// `Haiku`) for blocked-family checks (`find_family_block`) in `tug status`.
const FAMILY_SAMPLES: [(Family, &str); 4] = [
    (Family::Fable, "claude-fable-5"),
    (Family::Opus, "claude-opus-5"),
    (Family::Sonnet, "claude-sonnet-5"),
    (Family::Haiku, "claude-haiku-4-5"),
];

/// A model of each family a view of the pool shows, Opus and Fable, by
/// which it asks where the next request of that family would go.
#[must_use]
pub fn sample_models() -> Vec<Model> {
    SAMPLES
        .into_iter()
        .filter_map(|(family, id)| Some(Model::new(ModelId::new(id)?, family)))
        .collect()
}

/// Representative model of every known family (`Fable`, `Opus`, `Sonnet`,
/// `Haiku`), used to test whether a `model.never` pattern blocks a whole
/// family without naming provider model IDs in `tug-domain`.
#[must_use]
pub fn family_sample_models() -> Vec<Model> {
    FAMILY_SAMPLES
        .into_iter()
        .filter_map(|(family, id)| Some(Model::new(ModelId::new(id)?, family)))
        .collect()
}

/// All canonical Claude models known to this crate (from the pricing table),
/// used to seed `Pool` for reservation overlap checks.
#[must_use]
pub fn known_models() -> Vec<Model> {
    crate::pricing::canonical_model_keys()
        .filter_map(model)
        .collect()
}

/// Canonical Claude model IDs known to this crate, for `Pool::seed_known_models`.
#[must_use]
pub fn known_model_ids() -> Vec<ModelId> {
    crate::pricing::canonical_model_keys()
        .filter_map(ModelId::new)
        .collect()
}

/// The model `raw` names, with its family, or `None` when nothing of it is left
/// once cleaned. The family is read from `raw` as sent, and the ID is cleaned
/// and cut to 128 characters by [`ModelId`].
#[must_use]
pub fn model(raw: &str) -> Option<Model> {
    let id = ModelId::new(raw)?;
    Some(Model::new(id, family(raw)))
}

/// The family of the model `raw` names: the first family word it contains,
/// or [`Family::Other`].
fn family(raw: &str) -> Family {
    FAMILIES
        .iter()
        .find(|(word, _)| contains_ignoring_case(raw.as_bytes(), word.as_bytes()))
        .map_or(Family::Other, |&(_, family)| family)
}

fn contains_ignoring_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_family_word_is_found_in_any_case_and_the_first_wins() {
        for (raw, want) in [
            ("claude-fable-5", Family::Fable),
            ("claude-FABLE-5", Family::Fable),
            ("claude-sonnet-5", Family::Sonnet),
            ("claude-opus-5-5", Family::Opus),
            ("claude-haiku-4-5", Family::Haiku),
            ("opus-fable", Family::Fable),
            ("sonnet-opus", Family::Sonnet),
            ("claude-x", Family::Other),
            ("gpt-6", Family::Other),
        ] {
            assert_eq!(family(raw), want, "{raw}");
        }
        assert_eq!(FAMILIES.len(), 4);
    }

    #[test]
    fn a_model_keeps_its_id_cleaned_and_nothing_is_no_model() {
        let opus = model("claude-opus-5-5").unwrap();
        assert_eq!(opus.id().as_str(), "claude-opus-5-5");
        assert_eq!(opus.family(), Family::Opus);
        assert_eq!(
            model("claude-\u{1b}[2Jopus").unwrap().id().as_str(),
            "claude- opus"
        );
        assert!(model("").is_none());
        assert!(model(" \u{7} ").is_none());
    }
}
