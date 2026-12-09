//! One rule model for pins, reservations, model holds, launch rules, profiles,
//! and standing routes.

pub(crate) mod overlap;
mod pattern;
pub(crate) mod resolve;

use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::id::{AccountId, LaunchId, ModelId, ProfileName, RuleId, RuleName, SessionId};
use crate::model::{Bucket, Model, Provider};
use crate::time::Time;

pub use pattern::{ModelPattern, find_family_block};
pub(crate) use resolve::{ActiveConstraints, Constraints, OnlyConstraint, resolve};

/// Cap on runtime-observed model IDs retained for reservation overlap checks.
const MAX_KNOWN_MODELS: usize = 256;

/// What a rule applies to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RuleScope {
    /// One client session, keyed by its session ID.
    Session(SessionId),
    /// One `tug claude` or `tug env` launch.
    Launch(LaunchId),
    /// Every session started with a named profile from `[profiles.<name>]`.
    Profile(ProfileName),
    /// Every request matching `when`, from `[[rules]]` in `config.toml`.
    Standing(RuleName),
}

/// Who holds a reservation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RuleHolder {
    /// One client session.
    Session(SessionId),
    /// One launch.
    Launch(LaunchId),
    /// Every session started with one named profile.
    Profile(ProfileName),
}

impl fmt::Display for RuleHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuleHolder::Session(id) => write!(f, "session {id}"),
            RuleHolder::Launch(id) => write!(f, "launch {id}"),
            RuleHolder::Profile(name) => write!(f, "profile {name}"),
        }
    }
}

/// Which requests a rule covers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct When {
    /// Optional provider filter. Required on a standing rule carrying
    /// [`ModelChoice::Only`].
    pub provider: Option<Provider>,
    /// Model patterns this rule covers. Empty means every model.
    pub models: Vec<ModelPattern>,
}

impl When {
    /// Whether this filter covers a request on `provider` with `model`.
    #[must_use]
    pub fn matches(&self, provider: Provider, model: Option<&Model>) -> bool {
        if self.provider.is_some_and(|p| p != provider) {
            return false;
        }
        if self.models.is_empty() || self.models.iter().any(ModelPattern::matches_all) {
            return true;
        }
        let Some(model) = model else {
            return false;
        };
        let id = model.id().as_str();
        self.models.iter().any(|pat| pat.matches(id))
    }

    /// Whether this filter covers either `model` or `advisor` on `provider`
    /// (used for `model.never` checks).
    #[must_use]
    pub(crate) fn matches_either(
        &self,
        provider: Provider,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> bool {
        if self.provider.is_some_and(|p| p != provider) {
            return false;
        }
        if self.models.is_empty() || self.models.iter().any(ModelPattern::matches_all) {
            return true;
        }
        let hits = |m: Option<&Model>| {
            m.is_some_and(|m| self.models.iter().any(|p| p.matches(m.id().as_str())))
        };
        hits(model) || hits(advisor)
    }

    /// Whether `self.models` narrows to specific models rather than all models.
    #[must_use]
    pub fn is_model_specific(&self) -> bool {
        !self.models.is_empty() && !self.models.iter().all(ModelPattern::matches_all)
    }
}

/// Where requests covered by a rule may run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountChoice {
    /// Try these accounts first in order, then continue to less specific rules
    /// and the pool (soft pin).
    Prefer(Vec<AccountId>),
    /// Allow only these accounts and no others (hard pin or standing route).
    Only(Vec<AccountId>),
}

impl AccountChoice {
    /// The account IDs listed by this choice.
    #[must_use]
    pub fn accounts(&self) -> &[AccountId] {
        match self {
            AccountChoice::Prefer(list) | AccountChoice::Only(list) => list,
        }
    }
}

/// Which models requests covered by a rule may use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelChoice {
    /// Main-task requests must match one of these patterns. Subagents are exempt.
    Only(Vec<ModelPattern>),
    /// Requests in every role, and advisor models, matching any pattern are refused.
    Never(Vec<ModelPattern>),
}

/// How strictly a reservation keeps other holders off the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReserveOthers {
    /// Exclusive reservation (default): outsiders never use the account.
    #[default]
    Never,
    /// Overflow reservation: outsiders use the account only when no other
    /// account is available to them.
    Overflow,
}

/// A reservation claim on one account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reservation {
    /// The reserved account.
    pub account: AccountId,
    /// Models narrowed within the rule's `when.models`. Empty inherits
    /// `when.models` (and if both are empty, reserves the whole account).
    pub models: Vec<ModelPattern>,
    /// Exclusive (`Never`) or `Overflow`.
    pub others: ReserveOthers,
    /// When true, outlives session exit, idle timeout, and 7-day cleanup until
    /// explicitly cleared.
    pub permanent: bool,
}

/// What happens when none of a rule's named accounts is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnUnavailable {
    /// Refuse the request immediately.
    Fail,
    /// Fall back to the rest of the pool (refused on hard pins).
    Pool,
    /// Hold until the soonest reset among the rule's accounts or a blocking
    /// rule's end time, capped by `hold_seconds`.
    Wait,
}

/// When a rule ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RuleEnd {
    /// Stays until explicitly cleared (or 7-day idle cleanup unless permanent).
    #[default]
    Cleared,
    /// Ends at this wall-clock moment (`--for`).
    At(Time),
    /// Ends when its session or launch client exits (`--until exit` or default
    /// for launches and non-permanent reservations).
    SessionEnd,
}

/// Why a rule or reservation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleEndReason {
    /// Removed by an operator command (`tug unpin`, `tug unreserve`, `tug rules rm`).
    Removed,
    /// Its `--for` deadline passed.
    Expired,
    /// Released after idle timeout (2h reservation idle or 7d rule idle).
    Idle,
    /// Its session or launch client process exited.
    SessionEnded,
    /// Preempted on config reload by a profile reservation.
    PreemptedByConfig,
    /// Its sole reserved account was removed from the pool.
    AccountRemoved,
}

/// Color badge for a standing rule in `tug tui` and status views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleColor {
    /// Red marker.
    Red,
    /// Green marker.
    Green,
    /// Yellow marker.
    Yellow,
    /// Blue marker.
    Blue,
    /// Magenta marker.
    Magenta,
    /// Cyan marker.
    Cyan,
}

impl RuleColor {
    /// All six valid route colors, in standard order.
    pub const ALL: [RuleColor; 6] = [
        RuleColor::Red,
        RuleColor::Green,
        RuleColor::Yellow,
        RuleColor::Blue,
        RuleColor::Magenta,
        RuleColor::Cyan,
    ];

    /// Canonical lowercase color name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            RuleColor::Red => "red",
            RuleColor::Green => "green",
            RuleColor::Yellow => "yellow",
            RuleColor::Blue => "blue",
            RuleColor::Magenta => "magenta",
            RuleColor::Cyan => "cyan",
        }
    }

    /// Parses one of the six color names (case-sensitive lowercase).
    #[must_use]
    pub fn parse(raw: &str) -> Option<RuleColor> {
        RuleColor::ALL
            .into_iter()
            .find(|color| color.as_str() == raw)
    }
}

impl fmt::Display for RuleColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One routing rule combining pins, reservations, model holds, launch rules,
/// profiles, and standing routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Stable ID of the rule.
    pub id: RuleId,
    /// Scope and owner of the rule.
    pub scope: RuleScope,
    /// Which provider and models the rule covers.
    pub when: When,
    /// Optional account preference or restriction.
    pub accounts: Option<AccountChoice>,
    /// Optional model hold (`only`) or blocklist (`never`).
    pub model: Option<ModelChoice>,
    /// Optional reservation claim (forbidden on standing rules).
    pub reserve: Option<Reservation>,
    /// Optional weekly bucket override (standing rules only).
    pub bucket: Option<Bucket>,
    /// Optional display color for standing route markers in `tug tui`.
    pub color: Option<RuleColor>,
    /// Optional unavailable policy.
    pub on_unavailable: Option<OnUnavailable>,
    /// When the rule ends.
    pub ends: RuleEnd,
    /// When the rule was created (used for pre-cordon pin checks and tie-breaks).
    pub created_at: Time,
    /// Last activity time of the rule's holder (for 2h/7d idle cleanup).
    pub last_seen_at: Time,
    /// Monotonic insertion order assigned by `Pool` for deterministic tie-breaks.
    pub order: u64,
}

impl Rule {
    /// The holder if this rule is scoped to a session, launch, or profile.
    #[must_use]
    pub fn holder(&self) -> Option<RuleHolder> {
        match &self.scope {
            RuleScope::Session(id) => Some(RuleHolder::Session(id.clone())),
            RuleScope::Launch(id) => Some(RuleHolder::Launch(*id)),
            RuleScope::Profile(name) => Some(RuleHolder::Profile(name.clone())),
            RuleScope::Standing(_) => None,
        }
    }

    /// Whether this rule's timed deadline has passed at `now`.
    #[must_use]
    pub fn is_expired(&self, now: Time) -> bool {
        matches!(self.ends, RuleEnd::At(at) if now >= at)
    }

    /// Whether this rule carries a permanent reservation.
    #[must_use]
    pub fn is_permanent_reservation(&self) -> bool {
        self.reserve.as_ref().is_some_and(|r| r.permanent)
    }

    /// The model patterns covered by this rule's reservation: `reserve.models`
    /// when non-empty, otherwise `when.models`. Empty means the whole account.
    #[must_use]
    pub fn reservation_models(&self) -> &[ModelPattern] {
        match &self.reserve {
            Some(r) if !r.models.is_empty() => &r.models,
            Some(_) | None => &self.when.models,
        }
    }

    /// Whether this rule has no remaining effect (for example after an idle
    /// reservation release stripped `reserve` from a reservation-only rule).
    #[must_use]
    pub fn has_effect(&self) -> bool {
        self.accounts.is_some()
            || self.model.is_some()
            || self.reserve.is_some()
            || self.bucket.is_some()
    }

    /// Whether a new session rule replaces `self`: same session, same
    /// combination of active effect kinds, and same `when.models`.
    pub(crate) fn replaces_session_rule(&self, other: &Rule) -> bool {
        if self.scope != other.scope || !matches!(self.scope, RuleScope::Session(_)) {
            return false;
        }
        let same_effects = self.accounts.is_some() == other.accounts.is_some()
            && self.model.is_some() == other.model.is_some()
            && self.reserve.is_some() == other.reserve.is_some();
        same_effects && same_patterns(&self.when.models, &other.when.models)
    }
}

/// Config-sourced rules (standing `[[rules]]` and `[profiles.*]`) supplied at
/// startup or on reload.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigRules {
    /// Standing rules in config file order.
    pub standing: Vec<Rule>,
    /// Named profile rules from `[profiles.<name>]`.
    pub profiles: Vec<Rule>,
}

/// Read-only view of one currently active reservation (`GET /v1/reservations`
/// and `tug status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveReservation {
    /// Rule ID holding the reservation.
    pub rule: RuleId,
    /// Reserved account.
    pub account: AccountId,
    /// Holder of the reservation.
    pub holder: RuleHolder,
    /// Reserved model patterns (empty means whole account).
    pub models: Vec<ModelPattern>,
    /// Exclusive or overflow.
    pub others: ReserveOthers,
    /// Whether the reservation is permanent.
    pub permanent: bool,
    /// When the rule ends.
    pub ends: RuleEnd,
    /// Last activity time of the holder.
    pub last_seen_at: Time,
}

/// Indexed rule storage owned by [`Pool`](crate::Pool).
///
/// Rules are partitioned by scope so `decide` inspects only the standing list,
/// the matching session/launch/profile bucket, and active reservations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rules {
    pub(crate) standing: Vec<Rule>,
    pub(crate) profiles: HashMap<ProfileName, Rule>,
    pub(crate) profile_order: Vec<ProfileName>,
    pub(crate) profile_launches: HashMap<ProfileName, Vec<LaunchId>>,
    pub(crate) profile_idle_released: HashSet<ProfileName>,
    pub(crate) profile_last_seen: HashMap<ProfileName, Time>,
    pub(crate) launches: HashMap<LaunchId, Rule>,
    /// Internal short-lived launch pins (e.g. keep-warm), hidden from public
    /// rule listings and never persisted to disk.
    pub(crate) ephemeral_launches: HashMap<LaunchId, Rule>,
    pub(crate) sessions: HashMap<SessionId, Vec<Rule>>,
    /// All rule IDs with `reserve.is_some`, sorted oldest-first by
    /// `(created_at, order)` so an unseen model matching two reservations goes
    /// to the older one.
    pub(crate) reservations: Vec<RuleId>,
    /// Known and observed model IDs used for reservation overlap checks.
    pub(crate) known_models: Vec<ModelId>,
    pub(crate) next_order: u64,
}

impl Rules {
    /// Whether no standing, profile, launch, or session rule exists.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.standing.is_empty()
            && self.profiles.is_empty()
            && self.launches.is_empty()
            && self.ephemeral_launches.is_empty()
            && self.sessions.is_empty()
    }

    /// Standing rules in config order.
    #[must_use]
    pub fn standing(&self) -> &[Rule] {
        &self.standing
    }

    /// Whether at least one standing rule is configured.
    pub(crate) fn has_standing(&self) -> bool {
        !self.standing.is_empty()
    }

    /// Profile rule by name.
    #[must_use]
    pub fn profile(&self, name: &ProfileName) -> Option<&Rule> {
        self.profiles.get(name)
    }

    /// All profile rules in config order.
    pub fn profiles(&self) -> impl Iterator<Item = &Rule> {
        self.profile_order
            .iter()
            .filter_map(|name| self.profiles.get(name))
    }

    /// Launch rule by launch ID (including internal ephemeral launch pins).
    #[must_use]
    pub fn launch(&self, id: LaunchId) -> Option<&Rule> {
        self.launches
            .get(&id)
            .or_else(|| self.ephemeral_launches.get(&id))
    }

    /// Session rules for `session`.
    #[must_use]
    pub fn session(&self, session: &SessionId) -> &[Rule] {
        self.sessions.get(session).map_or(&[], Vec::as_slice)
    }

    /// Looks up any rule (saved, launch, profile, or standing) by its ID.
    #[must_use]
    pub fn get(&self, id: &RuleId) -> Option<&Rule> {
        self.all().find(|rule| rule.id == *id)
    }

    /// Iterates every rule across sessions, launches, profiles, and standing.
    pub fn all(&self) -> impl Iterator<Item = &Rule> {
        let sessions = self.sessions.values().flat_map(|list| list.iter());
        let launches = self.launches.values();
        let profiles = self.profiles();
        let standing = self.standing.iter();
        sessions.chain(launches).chain(profiles).chain(standing)
    }

    /// All known and observed model IDs used for overlap checks.
    #[must_use]
    pub fn known_models(&self) -> &[ModelId] {
        &self.known_models
    }

    /// Seeds model IDs from the providers crate's model table.
    pub(crate) fn seed_known_models(&mut self, models: impl IntoIterator<Item = ModelId>) {
        for model in models {
            self.observe_model(&model);
        }
    }

    /// Records a model ID observed in traffic (bounded at [`MAX_KNOWN_MODELS`]).
    pub(crate) fn observe_model(&mut self, model: &ModelId) {
        if self.known_models.len() >= MAX_KNOWN_MODELS {
            return;
        }
        if !self.known_models.contains(model) {
            self.known_models.push(model.clone());
        }
    }

    /// Whether a profile's reservation is currently in force.
    ///
    /// Permanent profile reservations are always active. Non-permanent ones are
    /// active while at least one launch of that profile is running and the
    /// reservation has not been released for idle.
    #[must_use]
    pub(crate) fn is_profile_reservation_active(&self, name: &ProfileName, rule: &Rule) -> bool {
        let Some(res) = &rule.reserve else {
            return false;
        };
        if res.permanent {
            return true;
        }
        if self.profile_idle_released.contains(name) {
            return false;
        }
        self.profile_launches
            .get(name)
            .is_some_and(|launches| !launches.is_empty())
    }

    /// Whether `rule`'s reservation is active at `now`.
    #[must_use]
    pub(crate) fn is_reservation_active(&self, rule: &Rule, now: Time) -> bool {
        if rule.reserve.is_none() || rule.is_expired(now) {
            return false;
        }
        match &rule.scope {
            RuleScope::Profile(name) => self.is_profile_reservation_active(name, rule),
            RuleScope::Session(_) | RuleScope::Launch(_) => true,
            RuleScope::Standing(_) => false,
        }
    }

    /// Active reservations at `now`, oldest first.
    #[must_use]
    pub fn active_reservations(&self, now: Time) -> Vec<ActiveReservation> {
        self.reservations
            .iter()
            .filter_map(|id| self.get(id))
            .filter(|rule| self.is_reservation_active(rule, now))
            .filter_map(|rule| {
                let res = rule.reserve.as_ref()?;
                let holder = rule.holder()?;
                let last_seen_at = match &rule.scope {
                    RuleScope::Profile(name) => self
                        .profile_last_seen
                        .get(name)
                        .copied()
                        .unwrap_or(rule.last_seen_at),
                    RuleScope::Session(_) | RuleScope::Launch(_) | RuleScope::Standing(_) => {
                        rule.last_seen_at
                    }
                };
                Some(ActiveReservation {
                    rule: rule.id.clone(),
                    account: res.account,
                    holder,
                    models: rule.reservation_models().to_vec(),
                    others: res.others,
                    permanent: res.permanent,
                    ends: rule.ends,
                    last_seen_at,
                })
            })
            .collect()
    }

    /// Assigns the next monotonic rule order.
    pub(crate) fn alloc_order(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order = order.saturating_add(1);
        order
    }

    /// Inserts a saved session or launch rule, replacing an existing session
    /// rule occupying the exact same slot. Returns any replaced rule.
    pub(crate) fn insert_saved(&mut self, mut rule: Rule) -> Option<Rule> {
        if rule.order == 0 {
            rule.order = self.alloc_order();
        } else {
            self.next_order = self.next_order.max(rule.order.saturating_add(1));
        }
        let replaced = match &rule.scope {
            RuleScope::Session(session) => {
                let list = self.sessions.entry(session.clone()).or_default();
                let pos = list.iter().position(|old| rule.replaces_session_rule(old));
                let old = pos.map(|i| list.remove(i));
                list.push(rule);
                old
            }
            RuleScope::Launch(launch) => self.launches.insert(*launch, rule),
            RuleScope::Profile(_) | RuleScope::Standing(_) => None,
        };
        self.rebuild_reservation_index();
        replaced
    }

    /// Removes a saved session or launch rule by ID, returning it when found.
    pub(crate) fn remove_saved(&mut self, id: &RuleId) -> Option<Rule> {
        if let Some(launch) = self
            .launches
            .iter()
            .find_map(|(k, v)| (v.id == *id).then_some(*k))
        {
            let removed = self.launches.remove(&launch);
            self.rebuild_reservation_index();
            return removed;
        }
        let mut target: Option<(SessionId, usize)> = None;
        for (session, list) in &self.sessions {
            if let Some(idx) = list.iter().position(|r| r.id == *id) {
                target = Some((session.clone(), idx));
                break;
            }
        }
        let (session, idx) = target?;
        let removed = self.sessions.get_mut(&session).map(|list| list.remove(idx));
        if self.sessions.get(&session).is_some_and(Vec::is_empty) {
            self.sessions.remove(&session);
        }
        self.rebuild_reservation_index();
        removed
    }

    /// Updates a saved session or launch rule in place by its own ID without
    /// running `replaces_session_rule` (so mutating one rule never evicts an
    /// unrelated sibling rule in the same session).
    pub(crate) fn update_saved_in_place(&mut self, mut rule: Rule) {
        if rule.order == 0 {
            rule.order = self.alloc_order();
        } else {
            self.next_order = self.next_order.max(rule.order.saturating_add(1));
        }
        match &rule.scope {
            RuleScope::Session(session) => {
                let list = self.sessions.entry(session.clone()).or_default();
                if let Some(existing) = list.iter_mut().find(|r| r.id == rule.id) {
                    *existing = rule;
                } else {
                    list.push(rule);
                }
            }
            RuleScope::Launch(launch) => {
                self.launches.insert(*launch, rule);
            }
            RuleScope::Profile(_) | RuleScope::Standing(_) => {}
        }
        self.rebuild_reservation_index();
    }

    /// Replaces standing rules and profiles from config reload, preserving
    /// `created_at`, `last_seen_at`, and `order` on unchanged rules and
    /// clearing `profile_idle_released` when a profile's reservation changes.
    pub(crate) fn replace_config(&mut self, config: ConfigRules) {
        self.replace_standing(config.standing);
        self.replace_profiles(config.profiles);
        self.rebuild_reservation_index();
    }

    fn replace_standing(&mut self, mut standing: Vec<Rule>) {
        let old_standing = std::mem::take(&mut self.standing);
        for rule in &mut standing {
            if let Some(prev) = old_standing.iter().find(|old| same_config_rule(old, rule)) {
                preserve_rule_meta(rule, prev);
            } else if rule.order == 0 {
                rule.order = self.alloc_order();
            }
        }
        self.standing = standing;
    }

    fn replace_profiles(&mut self, profiles: Vec<Rule>) {
        let old_profiles = std::mem::take(&mut self.profiles);
        self.profile_order.clear();
        for mut rule in profiles {
            let RuleScope::Profile(name) = &rule.scope else {
                continue;
            };
            let name = name.clone();
            match old_profiles.get(&name) {
                Some(prev) if same_config_rule(prev, &rule) => preserve_rule_meta(&mut rule, prev),
                Some(prev) => {
                    if prev.reserve != rule.reserve || prev.when != rule.when {
                        self.profile_idle_released.remove(&name);
                    }
                    self.ensure_order(&mut rule);
                }
                None => {
                    self.profile_idle_released.remove(&name);
                    self.ensure_order(&mut rule);
                }
            }
            if !self.profiles.contains_key(&name) {
                self.profile_order.push(name.clone());
            }
            self.profiles.insert(name, rule);
        }
        self.profile_idle_released
            .retain(|name| self.profiles.contains_key(name));
    }

    fn ensure_order(&mut self, rule: &mut Rule) {
        if rule.order == 0 {
            rule.order = self.alloc_order();
        }
    }

    /// Notes that a launch started on `profile` at `now`.
    pub(crate) fn note_launch_started(
        &mut self,
        launch: LaunchId,
        profile: &ProfileName,
        now: Time,
    ) {
        let list = self.profile_launches.entry(profile.clone()).or_default();
        let was_empty = list.is_empty();
        if !list.contains(&launch) {
            list.push(launch);
        }
        if was_empty {
            // A fresh launch of a profile begins its non-permanent reservation
            // anew.
            self.profile_idle_released.remove(profile);
            self.profile_last_seen.insert(profile.clone(), now);
        }
    }

    /// Removes `launch` from any profile launch lists and returns any
    /// non-permanent profile reservations that just became inactive.
    pub(crate) fn detach_profile_launch(&mut self, launch: LaunchId) -> Vec<(RuleId, AccountId)> {
        let mut released_profiles = Vec::new();
        for (name, list) in &mut self.profile_launches {
            let had = list.contains(&launch);
            list.retain(|id| *id != launch);
            if had
                && list.is_empty()
                && !self.profile_idle_released.contains(name)
                && let Some(rule) = self.profiles.get(name)
                && let Some(res) = rule.reserve.as_ref().filter(|r| !r.permanent)
            {
                released_profiles.push((rule.id.clone(), res.account));
            }
        }
        self.profile_launches.retain(|_, list| !list.is_empty());
        released_profiles
    }

    /// Records that `launch` ended, drops its launch rule, and updates profile
    /// launch counts.
    ///
    /// Returns any removed launch rule along with any non-permanent profile
    /// reservations that just became inactive.
    pub(crate) fn note_launch_ended(
        &mut self,
        launch: LaunchId,
    ) -> (Option<Rule>, Vec<(RuleId, AccountId)>) {
        let released_profiles = self.detach_profile_launch(launch);
        let removed = self.launches.remove(&launch);
        self.rebuild_reservation_index();
        (removed, released_profiles)
    }

    /// Updates `last_seen_at` on the active holder's rules when traffic arrives.
    /// Returns saved session/launch rules whose persisted `last_seen_at` advanced
    /// by at least 60 seconds so active rules do not expire as idle on restart.
    pub(crate) fn touch_holder(
        &mut self,
        session: Option<&SessionId>,
        launch: Option<LaunchId>,
        profile: Option<&ProfileName>,
        now: Time,
    ) -> Vec<Rule> {
        const BUCKET_MS: i64 = 60_000;
        let bucket = now.as_millis().div_euclid(BUCKET_MS);
        let mut dirty = Vec::new();
        if let Some(session) = session
            && let Some(list) = self.sessions.get_mut(session)
        {
            for rule in list {
                let prev = rule.last_seen_at;
                if now > prev {
                    rule.last_seen_at = now;
                    if bucket > prev.as_millis().div_euclid(BUCKET_MS) {
                        dirty.push(rule.clone());
                    }
                }
            }
        }
        if let Some(launch) = launch
            && let Some(rule) = self.launches.get_mut(&launch)
        {
            let prev = rule.last_seen_at;
            if now > prev {
                rule.last_seen_at = now;
                if bucket > prev.as_millis().div_euclid(BUCKET_MS) {
                    dirty.push(rule.clone());
                }
            }
        }
        if let Some(profile) = profile {
            self.profile_last_seen.insert(profile.clone(), now);
            if let Some(rule) = self.profiles.get_mut(profile) {
                rule.last_seen_at = now;
            }
        }
        dirty
    }

    /// Rebuilds the oldest-first active reservation index.
    pub(crate) fn rebuild_reservation_index(&mut self) {
        let mut entries: Vec<(Time, u64, RuleId)> = self
            .all()
            .filter(|rule| rule.reserve.is_some())
            .map(|rule| (rule.created_at, rule.order, rule.id.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.reservations = entries.into_iter().map(|(_, _, id)| id).collect();
    }
}

fn preserve_rule_meta(rule: &mut Rule, prev: &Rule) {
    rule.created_at = prev.created_at;
    rule.last_seen_at = prev.last_seen_at;
    rule.order = prev.order;
}

/// Whether two config-sourced rules (standing or profile) carry the exact same
/// semantic definition, ignoring reload timestamps and internal order.
pub(crate) fn same_config_rule(a: &Rule, b: &Rule) -> bool {
    a.id == b.id
        && a.scope == b.scope
        && a.when == b.when
        && a.accounts == b.accounts
        && a.model == b.model
        && a.reserve == b.reserve
        && a.bucket == b.bucket
        && a.color == b.color
        && a.on_unavailable == b.on_unavailable
        && a.ends == b.ends
}

/// Whether two model-pattern lists match the same set of patterns (ignoring
/// ASCII case, order, and duplicates).
pub(crate) fn same_patterns(a: &[ModelPattern], b: &[ModelPattern]) -> bool {
    a.iter().all(|pa| {
        b.iter()
            .any(|pb| pa.as_str().eq_ignore_ascii_case(pb.as_str()))
    }) && b.iter().all(|pb| {
        a.iter()
            .any(|pa| pa.as_str().eq_ignore_ascii_case(pb.as_str()))
    })
}
