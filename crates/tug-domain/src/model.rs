//! Core request vocabulary: providers, authentication kinds, models, families,
//! quota buckets, and cursor keys.

use std::fmt;

use crate::id::ModelId;

/// Upstream provider serving an account.
///
/// Pool state and routing walks are partitioned by provider, so accounts from
/// one provider never compete with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// Anthropic, for Claude accounts.
    Anthropic,
    /// OpenAI Codex, for ChatGPT and Codex accounts.
    Codex,
}

impl Provider {
    /// Total number of supported providers.
    ///
    /// The pool maintains one [`Standing`](crate::Standing) per provider.
    pub const COUNT: usize = 2;

    /// All providers in the fixed order expected by [`Pool::new`](crate::Pool::new).
    pub const ALL: [Provider; Provider::COUNT] = [Provider::Anthropic, Provider::Codex];

    /// Returns the provider's canonical lowercase identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Codex => "codex",
        }
    }

    /// Returns the zero-based index of this provider in [`Provider::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Provider::Anthropic => 0,
            Provider::Codex => 1,
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How an account authenticates to its provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AuthKind {
    /// OAuth subscription account.
    #[default]
    OAuth,
    /// Metered API-key account.
    ApiKey,
}

impl AuthKind {
    /// Canonical lowercase identifier stored in SQLite and exposed over the API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            AuthKind::OAuth => "oauth",
            AuthKind::ApiKey => "api_key",
        }
    }

    /// Whether this account is a subscription login.
    #[must_use]
    pub const fn is_subscription(self) -> bool {
        matches!(self, AuthKind::OAuth)
    }
}

impl fmt::Display for AuthKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Broad model family used to determine which weekly quota bucket governs a
/// request.
///
/// Provider-specific model IDs are classified into families outside the domain
/// crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    /// Fable family, metered in its own weekly bucket and the shared weekly bucket.
    Fable,
    /// Sonnet family, metered in its own weekly bucket when reported and the shared weekly bucket.
    Sonnet,
    /// Opus family, governed by the shared weekly bucket.
    Opus,
    /// Haiku family, governed by the shared weekly bucket.
    Haiku,
    /// Any other model family, governed by the shared weekly bucket.
    Other,
}

impl Family {
    /// Returns the weekly quota bucket that governs this family.
    ///
    /// Fable and Sonnet map to their dedicated buckets. All other families map
    /// to [`Bucket::Weekly`].
    #[must_use]
    pub fn weekly_bucket(self) -> Bucket {
        match self {
            Family::Fable => Bucket::Fable,
            Family::Sonnet => Bucket::Sonnet,
            Family::Opus | Family::Haiku | Family::Other => Bucket::Weekly,
        }
    }

    /// Returns the lowercase family key used in per-family scoped weekly readings.
    #[must_use]
    pub(crate) fn scoped_name(self) -> Option<&'static str> {
        match self {
            Family::Fable => Some("fable"),
            Family::Sonnet => Some("sonnet"),
            Family::Opus => Some("opus"),
            Family::Haiku => Some("haiku"),
            Family::Other => None,
        }
    }
}

/// A model a request names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Model {
    id: ModelId,
    family: Family,
}

impl Model {
    /// The model `id`, of `family`.
    #[must_use]
    pub fn new(id: ModelId, family: Family) -> Model {
        Model { id, family }
    }

    /// The model's ID.
    #[must_use]
    pub fn id(&self) -> &ModelId {
        &self.id
    }

    /// The model's family.
    #[must_use]
    pub fn family(&self) -> Family {
        self.family
    }
}

/// A tracked quota or rate-limit bucket on an account.
///
/// Corresponds to the `unified5h`, `unified7d`, `unified7d_fable`,
/// `unified7d_sonnet`, `tokens`, and `requests` dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bucket {
    /// Shared 5-hour rolling quota window that gates every subscription request.
    FiveHour,
    /// Shared 7-day quota window.
    Weekly,
    /// Dedicated 7-day quota window for the Fable family.
    Fable,
    /// Dedicated 7-day quota window for the Sonnet family.
    Sonnet,
    /// Per-minute token rate-limit bucket for API-key accounts.
    Tokens,
    /// Per-minute request rate-limit bucket for API-key accounts.
    Requests,
}

/// Lookup key for the pool's per-bucket sticky routing cursors.
///
/// Combines the weekly bucket of the request's model with the advisor model's
/// weekly bucket when the two differ. Models that share a weekly bucket share
/// a cursor, while distinct model buckets and advisor combinations keep
/// independent cursors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorKey {
    own: Option<Bucket>,
    advisor: Option<Bucket>,
}

impl CursorKey {
    /// Total number of cursor slots (4 primary buckets by 4 advisor buckets).
    pub const COUNT: usize = 16;

    /// Computes the cursor key for a request targeting `model` and optional
    /// `advisor`.
    ///
    /// When `advisor` maps to the same weekly bucket as `model`, the advisor
    /// slot is left empty.
    #[must_use]
    pub fn of(model: Option<&Model>, advisor: Option<&Model>) -> CursorKey {
        let own = model.map(|m| m.family().weekly_bucket());
        let advisor = advisor
            .map(|m| m.family().weekly_bucket())
            .filter(|bucket| Some(*bucket) != own);
        CursorKey { own, advisor }
    }

    /// Returns a dense slot index strictly below [`CursorKey::COUNT`].
    #[must_use]
    pub fn index(self) -> usize {
        bucket_slot(self.own) * 4 + bucket_slot(self.advisor)
    }

    /// Returns the representative model family for this cursor's primary bucket.
    ///
    /// Returns [`Family::Fable`] and [`Family::Sonnet`] for their dedicated
    /// buckets, [`Family::Opus`] for the shared weekly bucket, and `None` when
    /// the key has no model. The advisor bucket does not affect this result.
    #[must_use]
    pub fn family(self) -> Option<Family> {
        match self.own {
            // `CursorKey::of` only populates weekly buckets.
            None | Some(Bucket::FiveHour | Bucket::Tokens | Bucket::Requests) => None,
            Some(Bucket::Weekly) => Some(Family::Opus),
            Some(Bucket::Fable) => Some(Family::Fable),
            Some(Bucket::Sonnet) => Some(Family::Sonnet),
        }
    }
}

/// Maps one half of a [`CursorKey`] to its 0..4 slot index.
fn bucket_slot(bucket: Option<Bucket>) -> usize {
    match bucket {
        None | Some(Bucket::FiveHour | Bucket::Tokens | Bucket::Requests) => 0,
        Some(Bucket::Weekly) => 1,
        Some(Bucket::Fable) => 2,
        Some(Bucket::Sonnet) => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(family: Family) -> Model {
        Model::new(ModelId::new("m").unwrap(), family)
    }

    #[test]
    fn each_cursor_key_has_its_own_index() {
        let families = [Family::Fable, Family::Sonnet, Family::Opus];
        let mut sides = vec![None];
        sides.extend(families.map(|f| Some(model(f))));
        let mut seen = std::collections::HashMap::new();
        for own in &sides {
            for advisor in &sides {
                let key = CursorKey::of(own.as_ref(), advisor.as_ref());
                assert!(key.index() < CursorKey::COUNT);
                if let Some(other) = seen.insert(key.index(), key) {
                    assert_eq!(other, key, "two keys share index {}", key.index());
                }
            }
        }
        // An advisor of the model's own bucket adds nothing to the key, so
        // the 16 pairs give 13 keys.
        assert_eq!(seen.len(), 13);
    }

    /// Whatever its advisor, a key names the family of its own model's
    /// weekly bucket, with Opus for the shared one, and no family for a
    /// request that named no model.
    #[test]
    fn a_cursor_key_names_the_family_of_its_requests() {
        let families = [
            (Family::Opus, Family::Opus),
            (Family::Haiku, Family::Opus),
            (Family::Other, Family::Opus),
            (Family::Fable, Family::Fable),
            (Family::Sonnet, Family::Sonnet),
        ];
        let advisors = [None, Some(Family::Opus), Some(Family::Fable)];
        for (own, named) in families {
            for advisor in advisors {
                let key = CursorKey::of(Some(&model(own)), advisor.map(model).as_ref());
                assert_eq!(key.family(), Some(named), "{own:?} with {advisor:?}");
            }
        }
        for advisor in advisors {
            let key = CursorKey::of(None, advisor.map(model).as_ref());
            assert_eq!(key.family(), None, "{advisor:?}");
        }
    }
}
