//! Conversation tracking: maps client requests to conversations, tracks
//! per-bucket account placements, message thread continuity, context size, and
//! recent routed-request load.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::account::Account;
use crate::affinity::{
    AffinityConversation, AffinityPin, AffinityReading, AffinityRoutedBucket, AffinitySnapshot,
    LOAD_WINDOW, MAX_AFFINITY_PINS, MAX_READING_WINDOWS, MAX_ROUTED, MINUTE_MS,
};
use crate::id::{AccountId, ConversationDigest, ConversationKey, MessageId, ModelId, SessionId};
use crate::model::{Bucket, Model};
use crate::pool::Pool;
use crate::quota::weekly_bucket_for;
use crate::rollover::{Observation, forget_account_in_obs};
use crate::settings::{ACTIVE_FOR, KNOWN_FOR, MAX_CONVERSATIONS, MAX_THREADS, SWEEP_EVERY};
use crate::time::Time;

/// The thread field of a request, as the providers crate read it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Thread {
    /// The request names no message thread.
    None,
    /// The request starts a thread, or names one of any shape that is not a
    /// continue.
    Create,
    /// The request continues the thread whose last message it names. A
    /// continue whose message ID is not one is no continue the pool can
    /// trace, and the core passes [`Thread::None`] with no digest for it.
    Continue(MessageId),
}

/// Every conversation the pool remembers, grouped by client session. At most
/// 10,000 are kept before the idlest one with no request in flight is dropped,
/// and none is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversations {
    sessions: HashMap<SessionId, Vec<Conversation>>,
    /// Records in all sessions.
    len: usize,
    /// The last sweep of the expired records.
    swept_at: Time,
    /// The creation number the next record takes.
    born: u64,
    /// Requests routed per account, oldest first, bounded by `LOAD_WINDOW`
    /// (10m) and `MAX_ROUTED` (50,000).
    routed: VecDeque<(Time, AccountId)>,
}

/// Starts empty with the first expiry sweep due immediately.
impl Default for Conversations {
    fn default() -> Conversations {
        Conversations {
            sessions: HashMap::new(),
            len: 0,
            swept_at: Time::from_millis(0),
            born: 0,
            routed: VecDeque::new(),
        }
    }
}

impl Conversations {
    /// How many conversations are remembered. Some may have expired since the
    /// last sweep: [`Conversation::is_expired`] says which.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no conversation is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every conversation with its client session, in no set order: the
    /// session list sorts what it shows.
    pub fn iter(&self) -> impl Iterator<Item = (&SessionId, &Conversation)> {
        self.sessions
            .iter()
            .flat_map(|(session, list)| list.iter().map(move |found| (session, found)))
    }

    /// The conversation `key` names, when it is remembered.
    #[must_use]
    pub fn get(&self, key: &ConversationKey) -> Option<&Conversation> {
        self.sessions
            .get(key.session())?
            .iter()
            .find(|found| found.digest == key.digest())
    }

    /// All non-expired conversations belonging to `session` at `now`.
    pub(crate) fn session_conversations(
        &self,
        session: &SessionId,
        now: Time,
    ) -> Vec<&Conversation> {
        self.sessions
            .get(session)
            .map(|list| list.iter().filter(|c| !c.is_expired(now)).collect())
            .unwrap_or_default()
    }

    /// Finds the digest of the conversation in `session` that produced message
    /// `id`, searching only within `session`.
    ///
    /// If the matching conversation has expired, removes it and returns `None`.
    fn owner(
        &mut self,
        session: &SessionId,
        id: &MessageId,
        now: Time,
    ) -> Option<ConversationDigest> {
        let list = self.sessions.get(session)?;
        let index = list.iter().position(|found| found.threads.contains(id))?;
        let owner = list.get(index)?;
        if owner.is_expired(now) {
            self.remove_at(session, index);
            return None;
        }
        owner.digest
    }

    /// Runs `update` on the conversation for `key`, creating a fresh record if
    /// missing or expired after ensuring room under the conversation cap.
    ///
    /// Expired records are dropped before creating a replacement so stale
    /// placements and thread history are never revived.
    fn ensure(&mut self, key: &ConversationKey, now: Time, update: impl FnOnce(&mut Conversation)) {
        let session = key.session();
        let digest = key.digest();
        let found = self
            .sessions
            .get(session)
            .and_then(|list| list.iter().position(|found| found.digest == digest));
        if let Some(index) = found {
            let live = self
                .sessions
                .get_mut(session)
                .and_then(|list| list.get_mut(index))
                .filter(|record| !record.is_expired(now));
            if let Some(record) = live {
                update(record);
                return;
            }
            self.remove_at(session, index);
        }
        self.make_room(now);
        let mut record = Conversation::new(digest, now, self.born);
        self.born = self.born.saturating_add(1);
        update(&mut record);
        match self.sessions.get_mut(session) {
            Some(list) => list.push(record),
            None => {
                self.sessions.insert(session.clone(), vec![record]);
            }
        }
        self.len += 1;
    }

    /// The record `key` names, unless it has expired, in which case it is
    /// forgotten as it is read.
    fn live_mut(&mut self, key: &ConversationKey, now: Time) -> Option<&mut Conversation> {
        let session = key.session();
        let list = self.sessions.get(session)?;
        let index = list.iter().position(|found| found.digest == key.digest())?;
        if list.get(index)?.is_expired(now) {
            self.remove_at(session, index);
            return None;
        }
        self.sessions.get_mut(session)?.get_mut(index)
    }

    /// The record `key` names, whether or not it has expired.
    fn find_mut(&mut self, key: &ConversationKey) -> Option<&mut Conversation> {
        self.sessions
            .get_mut(key.session())?
            .iter_mut()
            .find(|found| found.digest == key.digest())
    }

    /// Forgets the record at `index` of `session`, and the session with its
    /// last record. The order of the others is kept, as a `Map` keeps its
    /// insertion order when a key is deleted.
    fn remove_at(&mut self, session: &SessionId, index: usize) {
        let Some(list) = self.sessions.get_mut(session) else {
            return;
        };
        if index < list.len() {
            list.remove(index);
            self.len = self.len.saturating_sub(1);
        }
        if list.is_empty() {
            self.sessions.remove(session);
        }
    }

    /// Forgets every expired record.
    fn sweep(&mut self, now: Time) {
        self.swept_at = now;
        self.sessions.retain(|_, list| {
            list.retain(|found| !found.is_expired(now));
            !list.is_empty()
        });
        self.len = self.sessions.values().map(Vec::len).sum();
    }

    /// Sweeps when the last sweep is more than a minute old, so the records
    /// stay bounded without a timer of their own.
    pub(crate) fn sweep_if_due(&mut self, now: Time) {
        if now - self.swept_at > SWEEP_EVERY {
            self.sweep(now);
        }
    }

    /// Evicts expired conversations first, then the least recently seen idle
    /// conversations (breaking ties by oldest creation sequence) until below
    /// [`MAX_CONVERSATIONS`].
    ///
    /// Conversations with in-flight requests are never evicted, so the cap may
    /// be exceeded temporarily under very high concurrency.
    fn make_room(&mut self, now: Time) {
        if self.len < MAX_CONVERSATIONS {
            return;
        }
        self.sweep(now);
        while self.len >= MAX_CONVERSATIONS {
            let idlest = self
                .sessions
                .iter()
                .flat_map(|(session, list)| {
                    list.iter()
                        .enumerate()
                        .map(move |(index, found)| (session, index, found))
                })
                .filter(|(_, _, found)| found.in_flight == 0)
                .min_by_key(|(_, _, found)| (found.last_seen, found.born))
                .map(|(session, index, _)| (session.clone(), index));
            let Some((session, index)) = idlest else {
                return;
            };
            self.remove_at(&session, index);
        }
    }

    /// Records that a request for `key` was routed to `account` for `model` at
    /// `now`, updating the weekly bucket placement and recent load window.
    pub(crate) fn record(
        &mut self,
        key: &ConversationKey,
        account: AccountId,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
        now: Time,
    ) {
        let slot = bucket_slot(weekly_bucket_for(model, bucket_override));
        self.ensure(key, now, |record| {
            record.last_seen = now;
            record.attempts = record.attempts.saturating_add(1);
            if let Some(place) = record.placements.get_mut(slot) {
                *place = Some(Placed { account, at: now });
            }
            if let Some(model) = model
                && record.model.as_ref() != Some(model.id())
            {
                record.model = Some(model.id().clone());
            }
        });
        self.note_routed(account, now);
    }

    /// Records one routed request on `account` for `distribute_sessions =
    /// "load"`.
    pub(crate) fn note_routed(&mut self, account: AccountId, now: Time) {
        self.prune_routed(now);
        if self.routed.len() >= MAX_ROUTED {
            let drop = self.routed.len() - MAX_ROUTED + 1;
            self.routed.drain(..drop);
        }
        self.routed.push_back((now, account));
    }

    fn prune_routed(&mut self, now: Time) {
        let cutoff = now - LOAD_WINDOW;
        while self.routed.front().is_some_and(|(at, _)| *at < cutoff) {
            self.routed.pop_front();
        }
    }

    /// Counts requests routed to `account` within the last `LOAD_WINDOW` (10m).
    #[must_use]
    pub fn recent_requests_for(&self, account: AccountId, now: Time) -> u32 {
        let cutoff = now - LOAD_WINDOW;
        self.routed
            .iter()
            .filter(|(at, id)| *at >= cutoff && *id == account)
            .count() as u32
    }

    /// Counts active conversations currently counting as load on `account`.
    #[must_use]
    pub fn active_count_for(&self, account: AccountId, now: Time) -> u32 {
        let mut count: u32 = 0;
        for list in self.sessions.values() {
            for conv in list {
                if !conv.is_active(now) {
                    continue;
                }
                let counts = conv.placements.iter().flatten().any(|pin| {
                    pin.account == account && (now - pin.at <= ACTIVE_FOR || conv.in_flight > 0)
                });
                if counts {
                    count = count.saturating_add(1);
                }
            }
        }
        count
    }

    /// Returns keys of all live (non-expired) conversations carrying at least
    /// one pin, for snapshotting the drain set on `distribute_sessions` `on ->
    /// off`.
    pub(crate) fn pinned_keys(&self, now: Time) -> Vec<ConversationKey> {
        let mut keys = Vec::new();
        for (session, list) in &self.sessions {
            for conv in list {
                if !conv.is_expired(now) && conv.placements.iter().any(Option::is_some) {
                    keys.push(ConversationKey::new(session.clone(), conv.digest));
                }
            }
        }
        keys
    }

    /// Returns all live `(key, bucket, account)` pins for seeding rollover
    /// observations when `expiry_routing` turns on.
    pub(crate) fn live_pins(&self, now: Time) -> Vec<(ConversationKey, Bucket, AccountId)> {
        const BUCKETS: [Bucket; 3] = [Bucket::Weekly, Bucket::Fable, Bucket::Sonnet];
        let mut pins = Vec::new();
        for (session, list) in &self.sessions {
            for conv in list {
                if conv.is_expired(now) {
                    continue;
                }
                for (i, bucket) in BUCKETS.iter().enumerate() {
                    if let Some(placed) = conv.placements[i] {
                        pins.push((
                            ConversationKey::new(session.clone(), conv.digest),
                            *bucket,
                            placed.account,
                        ));
                    }
                }
            }
        }
        pins
    }

    /// Returns the rollover observation for `(key, bucket)` if live and present.
    pub(crate) fn observation(
        &self,
        key: &ConversationKey,
        bucket: Bucket,
        now: Time,
    ) -> Option<&Observation> {
        let conv = self.get(key).filter(|c| !c.is_expired(now))?;
        conv.refs.get(bucket_slot(bucket))?.as_ref()
    }

    /// Returns a mutable rollover observation for `(key, bucket)` on a live
    /// conversation, creating one on demand when `create` is true.
    pub(crate) fn observation_mut(
        &mut self,
        key: &ConversationKey,
        bucket: Bucket,
        create: bool,
        now: Time,
    ) -> Option<&mut Observation> {
        let conv = self.live_mut(key, now)?;
        let entry = conv.refs.get_mut(bucket_slot(bucket))?;
        if entry.is_none() && create {
            *entry = Some(Observation::default());
        }
        entry.as_mut()
    }

    /// Clears all rollover observations across all conversations.
    pub(crate) fn clear_observations(&mut self) {
        for conv in self.sessions.values_mut().flatten() {
            conv.refs = [None, None, None];
        }
    }

    /// Exports persistable routing affinity.
    #[must_use]
    pub(crate) fn export_affinity(&self, accounts: &[Account], now: Time) -> AffinitySnapshot {
        const BUCKETS: [Bucket; 3] = [Bucket::Weekly, Bucket::Fable, Bucket::Sonnet];
        let mut conversations = Vec::new();
        for (session, list) in &self.sessions {
            for conv in list {
                if conv.is_expired(now) {
                    continue;
                }
                let mut pins = Vec::new();
                for (i, &bucket) in BUCKETS.iter().enumerate() {
                    let Some(placed) = conv.placements[i] else {
                        continue;
                    };
                    if pins.len() >= MAX_AFFINITY_PINS {
                        break;
                    }
                    let Some(acct) = accounts.iter().find(|a| a.id == placed.account) else {
                        continue;
                    };
                    let reading = conv.refs[i]
                        .as_ref()
                        .filter(|r| r.account == Some(placed.account))
                        .map(|r| AffinityReading {
                            windows: r.windows.clone(),
                            handed_back: r.handed_back.clone(),
                            provider: r.provider,
                        });
                    pins.push(AffinityPin {
                        bucket,
                        account: placed.account,
                        provider: acct.provider,
                        at: placed.at,
                        reading,
                    });
                }
                if pins.is_empty() && conv.threads.is_empty() {
                    continue;
                }
                let last_seen = if conv.in_flight > 0 {
                    conv.last_seen.max(now)
                } else {
                    conv.last_seen
                };
                conversations.push(AffinityConversation {
                    session: session.clone(),
                    digest: conv.digest,
                    last_seen,
                    pins,
                    threads: conv.threads.clone(),
                });
            }
        }
        conversations.sort_by_key(|a| std::cmp::Reverse(a.last_seen));
        conversations.truncate(MAX_CONVERSATIONS);
        let routed = self.export_routed(accounts, now);
        AffinitySnapshot {
            version: 1,
            conversations,
            routed,
        }
    }

    fn export_routed(&self, accounts: &[Account], now: Time) -> Vec<AffinityRoutedBucket> {
        let cutoff = now - LOAD_WINDOW;
        let mut buckets: BTreeMap<(AccountId, i64), AffinityRoutedBucket> = BTreeMap::new();
        for &(at, account) in &self.routed {
            if at < cutoff {
                continue;
            }
            let Some(acct) = accounts.iter().find(|a| a.id == account) else {
                continue;
            };
            let minute = at.as_millis().div_euclid(MINUTE_MS);
            buckets
                .entry((account, minute))
                .and_modify(|entry| entry.count = entry.count.saturating_add(1))
                .or_insert(AffinityRoutedBucket {
                    account,
                    provider: acct.provider,
                    minute,
                    count: 1,
                });
        }
        buckets.into_values().collect()
    }

    /// Restores persisted affinity, clamping all future timestamps to `<= now`
    /// and verifying account existence + provider match.
    pub(crate) fn restore_affinity(
        &mut self,
        snapshot: &AffinitySnapshot,
        accounts: &[Account],
        keep_observations: bool,
        now: Time,
    ) {
        if snapshot.version != 1 {
            return;
        }
        let mut rows: Vec<(&AffinityConversation, Time)> = snapshot
            .conversations
            .iter()
            .filter_map(|row| {
                let last_seen = row.last_seen.min(now);
                (now - last_seen <= KNOWN_FOR).then_some((row, last_seen))
            })
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (row, last_seen) in rows {
            if self.len >= MAX_CONVERSATIONS {
                break;
            }
            let key = ConversationKey::new(row.session.clone(), row.digest);
            if self.get(&key).is_some() {
                continue;
            }
            self.restore_one_conversation(row, &key, last_seen, accounts, keep_observations, now);
        }
        self.restore_routed(&snapshot.routed, accounts, now);
    }

    fn restore_one_conversation(
        &mut self,
        row: &AffinityConversation,
        key: &ConversationKey,
        last_seen: Time,
        accounts: &[Account],
        keep_observations: bool,
        now: Time,
    ) {
        let mut placements: [Option<Placed>; 3] = [None; 3];
        let mut refs: [Option<Observation>; 3] = [None, None, None];
        let mut pin_count = 0usize;
        for pin in row.pins.iter().take(MAX_AFFINITY_PINS) {
            if pin.bucket == Bucket::FiveHour {
                continue;
            }
            let idx = bucket_slot(pin.bucket);
            if placements[idx].is_some() {
                continue;
            }
            let matched = accounts
                .iter()
                .any(|a| a.id == pin.account && a.provider == pin.provider);
            if !matched {
                continue;
            }
            placements[idx] = Some(Placed {
                account: pin.account,
                at: pin.at.min(now),
            });
            pin_count += 1;
            if keep_observations
                && let Some(reading) = &pin.reading
                && reading.windows.len() <= MAX_READING_WINDOWS
                && reading
                    .handed_back
                    .as_ref()
                    .is_none_or(|hb| hb.len() <= MAX_READING_WINDOWS)
            {
                refs[idx] = Some(Observation {
                    account: Some(pin.account),
                    windows: reading.windows.clone(),
                    unescaped: None,
                    generation: 0,
                    provider: reading.provider,
                    handed_back: reading.handed_back.clone(),
                });
            }
        }
        let start = row.threads.len().saturating_sub(MAX_THREADS);
        let threads = row.threads[start..].to_vec();
        if pin_count == 0 && threads.is_empty() {
            return;
        }
        let born = self.born;
        self.born = self.born.saturating_add(1);
        let conv = Conversation {
            digest: key.digest(),
            first_seen: last_seen,
            last_seen,
            attempts: 0,
            in_flight: 0,
            model: None,
            placements,
            refs,
            context_tokens: [None; 3],
            threads,
            born,
        };
        self.sessions
            .entry(key.session().clone())
            .or_default()
            .push(conv);
        self.len += 1;
    }

    fn restore_routed(&mut self, raw: &[AffinityRoutedBucket], accounts: &[Account], now: Time) {
        let cutoff = now - LOAD_WINDOW;
        let mut buckets: Vec<(Time, AccountId, u32)> = raw
            .iter()
            .take(MAX_ROUTED)
            .filter_map(|b| {
                if b.minute < 0 || b.count == 0 {
                    return None;
                }
                let end_ms = b
                    .minute
                    .saturating_add(1)
                    .saturating_mul(MINUTE_MS)
                    .saturating_sub(1);
                let at = Time::from_millis(end_ms).min(now);
                if at < cutoff {
                    return None;
                }
                let matched = accounts
                    .iter()
                    .any(|a| a.id == b.account && a.provider == b.provider);
                matched.then_some((at, b.account, b.count))
            })
            .collect();
        buckets.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut room = MAX_ROUTED.saturating_sub(self.routed.len());
        let mut added = Vec::new();
        for (at, account, count) in buckets {
            if room == 0 {
                break;
            }
            let take = usize::try_from(count).unwrap_or(usize::MAX).min(room);
            for _ in 0..take {
                added.push((at, account));
            }
            room -= take;
        }
        if added.is_empty() {
            return;
        }
        let mut combined: Vec<(Time, AccountId)> =
            added.into_iter().chain(self.routed.drain(..)).collect();
        combined.sort_by_key(|(at, _)| *at);
        self.routed = VecDeque::from(combined);
    }

    /// Returns the live (non-expired) placement of `key` for `bucket`, if any.
    pub(crate) fn live_placement(
        &self,
        key: &ConversationKey,
        bucket: Bucket,
        now: Time,
    ) -> Option<AccountId> {
        let found = self.get(key)?;
        if found.is_expired(now) {
            return None;
        }
        found.placement(bucket).map(Placed::account)
    }

    /// Returns all live (non-expired) bucket placements of `key` (`[weekly,
    /// fable, sonnet]`), or all `None` when the conversation is missing or
    /// expired.
    pub(crate) fn live_placements(
        &self,
        key: &ConversationKey,
        now: Time,
    ) -> [Option<AccountId>; 3] {
        let Some(found) = self.get(key).filter(|c| !c.is_expired(now)) else {
            return [None; 3];
        };
        [
            found.placements[0].map(|placed| placed.account()),
            found.placements[1].map(|placed| placed.account()),
            found.placements[2].map(|placed| placed.account()),
        ]
    }

    /// Drops every placement pointing to `account` across all non-expired
    /// conversations and returns how many unique conversations were released.
    /// Leaves threads, pins, and in-flight counts untouched.
    pub(crate) fn release_account(&mut self, account: AccountId, now: Time) -> u32 {
        let mut released: u32 = 0;
        for list in self.sessions.values_mut() {
            for found in list.iter_mut() {
                if found.is_expired(now) {
                    continue;
                }
                let mut touched = false;
                for place in &mut found.placements {
                    if place.is_some_and(|placed| placed.account == account) {
                        *place = None;
                        touched = true;
                    }
                }
                if touched {
                    released = released.saturating_add(1);
                }
            }
        }
        released
    }

    /// Counts non-expired conversations currently placed on `account` in any
    /// bucket.
    #[must_use]
    pub fn placed_on(&self, account: AccountId, now: Time) -> u32 {
        let mut count: u32 = 0;
        for list in self.sessions.values() {
            for found in list {
                if !found.is_expired(now)
                    && found
                        .placements
                        .iter()
                        .any(|p| p.is_some_and(|placed| placed.account == account))
                {
                    count = count.saturating_add(1);
                }
            }
        }
        count
    }

    /// Forgets every placement, rollover hold, and routed-load entry on
    /// `account`, which left the pool.
    pub(crate) fn forget_account(&mut self, account: AccountId) {
        for found in self.sessions.values_mut().flatten() {
            for place in &mut found.placements {
                if place.is_some_and(|placed| placed.account == account) {
                    *place = None;
                }
            }
            for obs in found.refs.iter_mut().flatten() {
                forget_account_in_obs(obs, account);
            }
        }
        self.routed.retain(|(_, id)| *id != account);
    }
}

/// One conversation: the requests of one client session that share an
/// opening message, or the session's requests that name none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    digest: Option<ConversationDigest>,
    first_seen: Time,
    last_seen: Time,
    /// Routed attempts, so a resend counts.
    attempts: u32,
    /// Client requests open now.
    in_flight: u32,
    /// The model of the last routed attempt that named one.
    model: Option<ModelId>,
    /// Where an attempt of each weekly bucket last went, indexed by [`bucket_slot`].
    placements: [Option<Placed>; 3],
    /// Per-bucket rollover observations.
    refs: [Option<Observation>; 3],
    /// Last non-zero input context size (`input + cache_read + cache_creation`)
    /// observed per weekly bucket.
    context_tokens: [Option<u64>; 3],
    /// The thread messages a continue may name, oldest first.
    threads: Vec<MessageId>,
    /// Its place in the order records were created in, the tie-break of the
    /// cap's eviction.
    born: u64,
}

impl Conversation {
    /// A record first seen at `now`, with nothing in it yet.
    fn new(digest: Option<ConversationDigest>, now: Time, born: u64) -> Conversation {
        Conversation {
            digest,
            first_seen: now,
            last_seen: now,
            attempts: 0,
            in_flight: 0,
            model: None,
            placements: [None; 3],
            refs: [None, None, None],
            context_tokens: [None; 3],
            threads: Vec::new(),
            born,
        }
    }

    /// The digest of the conversation's opening message, or `None` for the
    /// requests of the session that name none.
    #[must_use]
    pub fn digest(&self) -> Option<ConversationDigest> {
        self.digest
    }

    /// When the conversation was first seen.
    #[must_use]
    pub fn first_seen(&self) -> Time {
        self.first_seen
    }

    /// When a request of it was last opened, routed or closed.
    #[must_use]
    pub fn last_seen(&self) -> Time {
        self.last_seen
    }

    /// How many attempts were routed for it, resends included.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// How many of its client requests are open now.
    #[must_use]
    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// The model of its last routed attempt that named one.
    #[must_use]
    pub fn model(&self) -> Option<&ModelId> {
        self.model.as_ref()
    }

    /// Where its last attempt that spent the weekly `bucket` went: the
    /// shared one, Fable's or Sonnet's. The 5-hour bucket has no placement.
    #[must_use]
    pub fn placement(&self, bucket: Bucket) -> Option<&Placed> {
        match bucket {
            Bucket::FiveHour | Bucket::Tokens | Bucket::Requests => None,
            Bucket::Weekly | Bucket::Fable | Bucket::Sonnet => {
                self.placements.get(bucket_slot(bucket))?.as_ref()
            }
        }
    }

    /// Last observed non-zero prompt context token count for `bucket`, if any.
    #[must_use]
    pub fn context(&self, bucket: Bucket) -> Option<u64> {
        match bucket {
            Bucket::FiveHour | Bucket::Tokens | Bucket::Requests => None,
            Bucket::Weekly | Bucket::Fable | Bucket::Sonnet => {
                *self.context_tokens.get(bucket_slot(bucket))?
            }
        }
    }

    /// Whether a request of it is open, or one was seen in the last two
    /// minutes.
    #[must_use]
    pub fn is_active(&self, now: Time) -> bool {
        self.in_flight > 0 || now - self.last_seen <= ACTIVE_FOR
    }

    /// Returns whether this conversation has expired: idle past one hour with
    /// no open requests.
    ///
    /// A long-running in-flight request keeps the conversation alive regardless
    /// of how old `last_seen` is.
    #[must_use]
    pub fn is_expired(&self, now: Time) -> bool {
        self.in_flight == 0 && now - self.last_seen > KNOWN_FOR
    }
}

/// Where an attempt of one weekly bucket of a conversation last went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Placed {
    account: AccountId,
    at: Time,
}

impl Placed {
    /// The account.
    #[must_use]
    pub fn account(&self) -> AccountId {
        self.account
    }

    /// When the attempt was routed, or when the conversation's last open
    /// request ended, for the newest placement.
    #[must_use]
    pub fn at(&self) -> Time {
        self.at
    }
}

/// Maps a weekly bucket to its 0..3 index in a conversation's placement array.
fn bucket_slot(bucket: Bucket) -> usize {
    match bucket {
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => 0,
        Bucket::Fable => 1,
        Bucket::Sonnet => 2,
    }
}

/// Opens one client request of `session` at `now`, before its first
/// [`decide`](fn@crate::decide), and returns which conversation it belongs to.
///
/// A continue belongs to the conversation of the session that produced the
/// message it follows, since its body carries only the turn's delta. One
/// that cannot be traced is filed under the session alone, and `digest` is
/// not used for it. Any other request is filed under `digest`. The record is
/// created when it is missing or has expired, after room is made under the
/// cap of 10,000, and the request counts as open on it until
/// [`close`].
///
/// The key it returns is what `close` needs. A key that is dropped leaves
/// the request open on its conversation for good, which then never expires:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # use tug_domain::{Pool, SessionId, Thread, Time, open};
/// fn dropped(pool: &mut Pool, session: &SessionId, now: Time) {
///     open(pool, session, &Thread::None, None, now);
/// }
/// ```
#[must_use = "the request stays open on its conversation until `close` is called with this key"]
pub fn open(
    pool: &mut Pool,
    session: &SessionId,
    thread: &Thread,
    digest: Option<ConversationDigest>,
    now: Time,
) -> ConversationKey {
    let conversations = &mut pool.conversations;
    let digest = match thread {
        Thread::Continue(id) => conversations.owner(session, id, now),
        Thread::None | Thread::Create => digest,
    };
    let key = ConversationKey::new(session.clone(), digest);
    conversations.ensure(&key, now, |record| {
        record.in_flight = record.in_flight.saturating_add(1);
        record.last_seen = now;
    });
    conversations.sweep_if_due(now);
    key
}

/// Notes that the reply to a request of `key` in a thread produced message
/// `message`, after `follows` for a continue, so that a continue naming it
/// finds its conversation.
///
/// It never creates a record: the request that produced the message opened
/// its conversation, so a missing one was already forgotten, and an expired
/// one is forgotten here. The message `follows` names is dropped, since the
/// thread has moved on, and only the newest 32 messages are kept.
pub fn note_message(
    pool: &mut Pool,
    key: &ConversationKey,
    message: MessageId,
    follows: Option<&MessageId>,
    now: Time,
) {
    let Some(record) = pool.conversations.live_mut(key, now) else {
        return;
    };
    let threads = &mut record.threads;
    threads.retain(|kept| Some(kept) != follows && *kept != message);
    threads.push(message);
    let excess = threads.len().saturating_sub(MAX_THREADS);
    threads.drain(..excess);
}

/// Closes one client request of `key` at `now`, however it ended. When it was
/// the last open one, the newest placement is stamped now, so the account that
/// did the work counts as busy for as long as the conversation stays active.
/// The first of equal stamps is taken in the order shared, Fable, Sonnet.
pub fn close(pool: &mut Pool, key: &ConversationKey, now: Time) {
    let Some(record) = pool.conversations.find_mut(key) else {
        return;
    };
    record.in_flight = record.in_flight.saturating_sub(1);
    if record.in_flight == 0 {
        let newest = record.placements.iter_mut().flatten().fold(
            None,
            |newest: Option<&mut Placed>, placed| match newest {
                Some(kept) if kept.at >= placed.at => Some(kept),
                Some(_) | None => Some(placed),
            },
        );
        if let Some(placed) = newest {
            placed.at = now;
        }
    }
    record.last_seen = now;
}

/// Records the last observed prompt context size (`input + cache_read +
/// cache_creation`) for `key` on `bucket`. Zero is ignored so output-only
/// `message_delta` events never clobber a recorded prompt context size.
pub fn note_context(
    pool: &mut Pool,
    key: &ConversationKey,
    bucket: Bucket,
    context: u64,
    now: Time,
) {
    if context == 0 || bucket == Bucket::FiveHour {
        return;
    }
    let Some(record) = pool.conversations.live_mut(key, now) else {
        return;
    };
    if let Some(entry) = record.context_tokens.get_mut(bucket_slot(bucket)) {
        *entry = Some(context);
    }
}
