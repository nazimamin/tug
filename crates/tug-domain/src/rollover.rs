//! Weekly rollover preemption observations and held-roll chains.
//!
//! Tracks observed weekly reset timestamps on sticky choices (a provider's
//! global cursor or a conversation bucket pin) so expiry routing can preempt
//! traffic when a weekly window rolls forward and restore held readings if
//! traffic fails back.

use std::collections::BTreeMap;

use crate::account::Account;
use crate::band::GoverningWindow;
use crate::id::AccountId;
use crate::model::{Bucket, Model, Provider};
use crate::time::Time;

/// Minimum forward jump in a weekly reset timestamp (1 hour) to count as a
/// genuine rollover rather than header/probe timestamp precision jitter.
pub const ROLLOVER_MIN_JUMP_MS: i64 = 3_600_000;

/// Kind of held rollover escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldKind {
    /// Escaped by a forward move stamped with `generation`.
    Preemption {
        /// Observation generation of the move that escaped this roll.
        generation: u64,
    },
    /// Displaced while handing back an earlier roll. Carries no generation.
    HandBack,
}

/// A rollover reading held for an account traffic left after its window rolled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloverHold {
    /// Whether this hold came from a forward preemption or a hand-back.
    pub kind: HoldKind,
    /// Account whose pre-roll reading is held.
    pub account: AccountId,
    /// Window key -> reset timestamp as observed before the roll.
    pub windows: BTreeMap<String, Time>,
    /// Provider fleet whose reading this preserves.
    pub provider: Option<Provider>,
    /// Older escapes still outstanding behind this one.
    pub prev: Option<Box<RolloverHold>>,
}

/// Rollover observation state for one sticky choice (a provider's global cursor
/// or one conversation bucket pin).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Observation {
    /// Account the reading was taken on, or `None` before one is named.
    pub account: Option<AccountId>,
    /// Last non-rolled reset timestamp per window key on `account`.
    pub windows: BTreeMap<String, Time>,
    /// Chain of escaped rolls held in case traffic fails back.
    pub unescaped: Option<Box<RolloverHold>>,
    /// Monotonic generation stamp scoping [`Pool::confirm_stay`](crate::Pool::confirm_stay)
    /// confirmations.
    pub generation: u64,
    /// Provider fleet whose reading this is.
    pub provider: Option<Provider>,
    /// Account's windows as they stood when a hold handed this reading back,
    /// preventing the same roll from being re-held.
    pub handed_back: Option<BTreeMap<String, Time>>,
}

/// Generation stamps captured before a selection walk and carried onto the
/// upstream reply confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ObservedGeneration {
    /// Global cursor observation generation before the walk.
    pub current: Option<u64>,
    /// Conversation bucket pin observation generation before the walk.
    pub pin: Option<u64>,
    /// Weekly bucket key of the pin observation.
    pub bucket: Option<Bucket>,
}

/// All weekly window reset timestamps currently reported by `account`.
#[must_use]
pub fn account_windows(account: &Account) -> BTreeMap<String, Time> {
    let mut map = BTreeMap::new();
    let q = &account.quota;
    if let Some(r) = q.weekly.resets_at {
        map.insert("unified7d".to_owned(), r);
    }
    if let Some(r) = q.fable.resets_at {
        map.insert("unified7dFable".to_owned(), r);
    }
    if let Some(r) = q.sonnet.resets_at {
        map.insert("unified7dSonnet".to_owned(), r);
    }
    for scoped in &q.scoped_weekly {
        if let Some(r) = scoped.resets_at() {
            map.insert(format!("scoped:{}", scoped.family().as_str()), r);
        }
    }
    map
}

/// Whether `win` has jumped forward more than [`ROLLOVER_MIN_JUMP_MS`] past the
/// timestamp stored in `reading`.
#[must_use]
pub fn jumped(reading: &BTreeMap<String, Time>, win: &GoverningWindow) -> bool {
    let Some(reset_at) = win.reset_at else {
        return false;
    };
    let Some(&seen) = reading.get(&win.window) else {
        return false;
    };
    reset_at.as_millis() - seen.as_millis() > ROLLOVER_MIN_JUMP_MS
}

/// Whether ANY window currently reported by `account` jumped past `reading`.
#[must_use]
pub fn any_jumped(reading: &BTreeMap<String, Time>, account: &Account) -> bool {
    for (window, reset_at) in account_windows(account) {
        if let Some(&seen) = reading.get(&window)
            && reset_at.as_millis() - seen.as_millis() > ROLLOVER_MIN_JUMP_MS
        {
            return true;
        }
    }
    false
}

/// Whether `account` has a new roll beyond what `obs.handed_back` already
/// recorded.
fn new_roll(obs: &Observation, account: &Account) -> bool {
    let Some(handed) = &obs.handed_back else {
        return any_jumped(&obs.windows, account);
    };
    for (window, reset_at) in account_windows(account) {
        let Some(&seen) = obs.windows.get(&window) else {
            continue;
        };
        if reset_at.as_millis() - seen.as_millis() <= ROLLOVER_MIN_JUMP_MS {
            continue;
        }
        let known_before = handed
            .get(&window)
            .is_some_and(|prev| reset_at.as_millis() - prev.as_millis() <= ROLLOVER_MIN_JUMP_MS);
        if !known_before {
            return true;
        }
    }
    false
}

/// Finds the newest hold in `held` matching `predicate`.
pub(crate) fn find_held(
    mut held: Option<&RolloverHold>,
    predicate: impl Fn(&RolloverHold) -> bool,
) -> Option<&RolloverHold> {
    while let Some(node) = held {
        if predicate(node) {
            return Some(node);
        }
        held = node.prev.as_deref();
    }
    None
}

/// Drops any hold for `account` from the chain.
pub(crate) fn drop_held(
    held: Option<Box<RolloverHold>>,
    account: AccountId,
) -> Option<Box<RolloverHold>> {
    let mut node = held?;
    let rest = drop_held(node.prev.take(), account);
    if node.account == account {
        rest
    } else {
        node.prev = rest;
        Some(node)
    }
}

/// Drops any hold targeting a removed account.
pub(crate) fn forget_account_in_obs(obs: &mut Observation, removed: AccountId) {
    obs.unescaped = drop_held(obs.unescaped.take(), removed);
    if obs.account == Some(removed) {
        obs.account = None;
        obs.windows.clear();
        obs.handed_back = None;
    }
}

fn move_obs(
    obs: &mut Observation,
    account: AccountId,
    selecting_provider: Option<Provider>,
    next_gen: &mut u64,
) {
    obs.account = Some(account);
    *next_gen = next_gen.saturating_add(1);
    obs.generation = *next_gen;
    obs.handed_back = None;
    obs.provider = selecting_provider;
}

/// Records traffic arriving to find a sticky choice resting on `account`.
pub(crate) fn rest_on(
    obs: &mut Observation,
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    selecting_provider: Option<Provider>,
    accounts: &[Account],
    next_gen: &mut u64,
) {
    if obs.account != Some(account.id) {
        rest_on_moved(obs, account, selecting_provider, accounts, next_gen);
        return;
    }
    let win = crate::band::governing_window(account, model, bucket_override);
    // Nothing to record when the governing window has no reset timestamp.
    let Some(reset_at) = win.reset_at else {
        return;
    };
    if jumped(&obs.windows, &win) {
        return;
    }
    obs.windows.insert(win.window, reset_at);
    for (window, reset) in account_windows(account) {
        obs.windows.entry(window).or_insert(reset);
    }
}

fn rest_on_moved(
    obs: &mut Observation,
    account: &Account,
    selecting_provider: Option<Provider>,
    accounts: &[Account],
    next_gen: &mut u64,
) {
    if obs.account.is_none()
        && let Some(back) =
            find_held(obs.unescaped.as_deref(), |h| h.account == account.id).cloned()
    {
        move_obs(obs, account.id, selecting_provider, next_gen);
        obs.windows = back.windows;
        obs.handed_back = Some(account_windows(account));
        obs.unescaped = drop_held(obs.unescaped.take(), account.id);
        return;
    }
    let owed = obs
        .account
        .and_then(|prev_id| accounts.iter().find(|a| a.id == prev_id))
        .filter(|leaving| new_roll(obs, leaving))
        .map(|leaving| {
            (
                leaving.id,
                obs.windows.clone(),
                obs.provider.or(selecting_provider),
            )
        });
    move_obs(obs, account.id, selecting_provider, next_gen);
    if let Some((prev_id, windows, provider)) = owed {
        let prev = drop_held(obs.unescaped.take(), prev_id);
        obs.unescaped = Some(Box::new(RolloverHold {
            kind: HoldKind::Preemption {
                generation: obs.generation,
            },
            account: prev_id,
            windows,
            provider,
            prev,
        }));
    }
    obs.windows = account_windows(account);
}

/// Non-destructive first-sight write on an aim: restores any held roll owed to
/// `account`, refuses to discard an unescaped roll on the leaving account,
/// otherwise seeds `obs.windows` on `account`.
pub(crate) fn first_sight_on(
    obs: &mut Observation,
    account: &Account,
    selecting_provider: Option<Provider>,
    accounts: &[Account],
    next_gen: &mut u64,
) {
    if obs.account != Some(account.id) {
        if let Some(owed) =
            find_held(obs.unescaped.as_deref(), |h| h.account == account.id).cloned()
        {
            hand_back_owed(obs, account, owed, selecting_provider, accounts, next_gen);
            return;
        }
        if let Some(prev_id) = obs.account
            && let Some(leaving) = accounts.iter().find(|a| a.id == prev_id)
            && any_jumped(&obs.windows, leaving)
        {
            return;
        }
    } else if obs.account.is_some() {
        return;
    }
    move_obs(obs, account.id, selecting_provider, next_gen);
    obs.windows = account_windows(account);
}

fn hand_back_owed(
    obs: &mut Observation,
    account: &Account,
    owed: RolloverHold,
    selecting_provider: Option<Provider>,
    accounts: &[Account],
    next_gen: &mut u64,
) {
    let displaced = obs
        .account
        .and_then(|prev_id| accounts.iter().find(|a| a.id == prev_id))
        .filter(|leaving| new_roll(obs, leaving))
        .map(|leaving| {
            (
                leaving.id,
                obs.windows.clone(),
                obs.provider.or(owed.provider).or(selecting_provider),
            )
        });
    move_obs(obs, account.id, selecting_provider, next_gen);
    obs.windows = owed.windows;
    obs.handed_back = Some(account_windows(account));
    if obs.provider.is_none() {
        obs.provider = owed.provider;
    }
    obs.unescaped = drop_held(obs.unescaped.take(), account.id);
    if let Some((prev_id, windows, provider)) = displaced {
        let prev = drop_held(obs.unescaped.take(), prev_id);
        obs.unescaped = Some(Box::new(RolloverHold {
            kind: HoldKind::HandBack,
            account: prev_id,
            windows,
            provider,
            prev,
        }));
    }
}

/// Settles held rollover escapes on evidence that `account` served a `< 400`
/// reply under `carried_gen`.
pub(crate) fn release_held(
    obs: &mut Observation,
    account: &Account,
    carried_gen: Option<u64>,
    provider: Provider,
) {
    let Some(carried) = carried_gen else {
        return;
    };
    if obs.account != Some(account.id) || obs.generation != carried {
        return;
    }
    let owed = find_held(obs.unescaped.as_deref(), |h| match h.kind {
        HoldKind::Preemption { generation } => generation == carried,
        HoldKind::HandBack => false,
    })
    .map(|h| (h.account, h.provider));
    let own = find_held(obs.unescaped.as_deref(), |h| {
        h.account == account.id && h.provider == Some(provider)
    })
    .map(|h| h.account);
    if let Some(own_id) = own {
        obs.unescaped = drop_held(obs.unescaped.take(), own_id);
    }
    let Some((owed_id, owed_provider)) = owed else {
        return;
    };
    let same_subscription_fleet = account.provider == owed_provider.unwrap_or(account.provider);
    let settled_by_any = owed_provider.is_some() && !same_subscription_fleet;
    if owed_provider != Some(provider) && !settled_by_any {
        return;
    }
    obs.unescaped = drop_held(obs.unescaped.take(), owed_id);
}
