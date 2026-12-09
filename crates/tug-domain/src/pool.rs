//! The pool: the accounts in config order, and what the pool remembers for
//! each provider.

use std::collections::{HashSet, VecDeque};

use crate::account::Account;
use crate::adaptive::{ConcurrencyLearner, DistributionMode};
use crate::advance::advance;
use crate::advice::MAX_ADVICE_COOLDOWNS;
use crate::affinity::AffinitySnapshot;
use crate::band::governing_window;
use crate::burn::BurnRateLearner;
use crate::changes::{Changes, Event, MoveWhy, Record};
use crate::compact::SwitchWindow;
use crate::conversation::Conversations;
use crate::decide::rank::pick_best;
use crate::error::Error;
use crate::fallback::{FallbackEpisode, FallbackTier};
use crate::id::{AccountId, ConversationKey, LaunchId, ModelId, RuleId, SessionId, Text};
use crate::model::{Bucket, CursorKey, Model, Provider};
use crate::quota::{governing_weekly_for, threshold, weekly_bucket_for};
use crate::reason::reason;
use crate::request::{Attempt, Request};
use crate::rollover::{
    Observation, ObservedGeneration, first_sight_on, jumped, release_held, rest_on,
};
use crate::rules::{ConfigRules, Rule, RuleScope, Rules};
use crate::settings::Settings;
use crate::time::Time;
use crate::view::next_for;

/// Every account and what the pool remembers about them. The core keeps one
/// behind a plain mutex and changes it only through this crate's functions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub(crate) settings: Settings,
    /// In config order, which breaks every tie.
    pub(crate) accounts: Vec<Account>,
    pub(crate) standings: [Standing; Provider::COUNT],
    /// The conversations seen, for thread tracing and the session list. Saved
    /// optionally when `pool.persist_session_affinity` is enabled.
    pub(crate) conversations: Conversations,
    /// Active routing rules: standing rules, profiles, launch rules, and saved
    /// session rules.
    pub(crate) rules: Rules,
    /// Monotonic sequence number ordering usage-credits holds so the oldest
    /// hold is rechecked first.
    pub(crate) order: u64,
    /// EWMA burn-rate learner used by forecasts and adaptive distribution.
    pub(crate) burn_rates: BurnRateLearner,
    /// AIMD concurrency-cap learner used by adaptive distribution.
    pub(crate) concurrency: ConcurrencyLearner,
    /// Conversations keeping their pre-flip affinity while
    /// `distribute_sessions` drains from on -> off.
    pub(crate) draining: HashSet<ConversationKey>,
    /// Round-robin cursor for requests without a conversation key when
    /// `distribute_sessions` is on.
    pub(crate) untagged_cursor: u64,
    /// Monotonic generation stamp for rollover observations.
    pub(crate) obs_gen: u64,
    /// Per-provider rollover observation for the global current account.
    pub(crate) current_obs: [Option<Observation>; Provider::COUNT],
    /// Session move-advice cooldowns armed on manual pin or decline, bounded at
    /// 1,000.
    pub(crate) advice_cooldowns: VecDeque<(SessionId, Time)>,
}

impl Pool {
    /// Rebuilds the pool from config-ordered `accounts` and persisted provider
    /// standings at `now`.
    ///
    /// Continues the usage-credits hold sequence counter past all restored
    /// holds, clamps any restored hold extending past its maximum duration from
    /// `now`, and runs [`advance`] so expired state is cleared before startup
    /// selection.
    ///
    /// Restores each provider's current account (including any manual `tug
    /// switch` mark) if it still belongs to that provider. Otherwise selects
    /// the highest-ranked available account by priority and reset schedule,
    /// falling back to the provider's first configured account if none can
    /// serve. Starts a storm-control ramp on the selected starting account when
    /// ramping is enabled.
    ///
    /// Returns [`Changes`] containing any `advance` updates, [`Record::Rests`]
    /// for clamped holds, [`Event::Moved`] for ranked starts, and
    /// [`Record::Current`] whenever a provider's current account differs from
    /// `standings`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DuplicateAccount`] if two accounts share an ID, or
    /// [`Error::NameTaken`] if two accounts share a name.
    pub fn new(
        settings: Settings,
        accounts: Vec<Account>,
        standings: [Restored; Provider::COUNT],
        now: Time,
    ) -> Result<(Pool, Changes), Error> {
        Pool::new_with_rules(
            settings,
            accounts,
            standings,
            Vec::new(),
            ConfigRules::default(),
            Vec::new(),
            now,
        )
    }

    /// Rebuilds the pool with saved session/launch rules, config standing and
    /// profile rules, and the providers crate's known model table.
    ///
    /// # Errors
    ///
    /// [`Error::DuplicateAccount`] when two accounts have one ID, and
    /// [`Error::NameTaken`] when two have one name.
    pub fn new_with_rules(
        settings: Settings,
        mut accounts: Vec<Account>,
        standings: [Restored; Provider::COUNT],
        saved_rules: Vec<Rule>,
        config_rules: ConfigRules,
        known_models: Vec<ModelId>,
        now: Time,
    ) -> Result<(Pool, Changes), Error> {
        check_distinct(&accounts)?;
        let order = accounts
            .iter()
            .flat_map(|account| &account.credits)
            .map(|hold| hold.order)
            .max()
            .map_or(0, |last| last.saturating_add(1));
        let cut: Vec<AccountId> = accounts
            .iter_mut()
            .filter_map(|account| cut_holds(account, now).then_some(account.id))
            .collect();
        let kept = std::array::from_fn(|index| {
            Standing::start(kept_current(standings[index].current, index, &accounts))
        });
        let mut rules = Rules::default();
        rules.seed_known_models(known_models);
        rules.replace_config(config_rules);
        for rule in saved_rules {
            let _ = rules.insert_saved(rule);
        }
        let adaptive = *settings.adaptive();
        let mut pool = Pool {
            settings,
            accounts,
            standings: kept,
            conversations: Conversations::default(),
            rules,
            order,
            burn_rates: BurnRateLearner::new(adaptive.burn_rate_config()),
            concurrency: ConcurrencyLearner::new(adaptive),
            draining: HashSet::new(),
            untagged_cursor: 0,
            obs_gen: 0,
            current_obs: Default::default(),
            advice_cooldowns: VecDeque::new(),
        };
        let mut changes = Changes::default();
        // Config has the last word over saved rules at startup as well as on
        // reload.
        for (id, reason) in crate::rules::overlap::preempted_by_profiles(&pool, now) {
            if let Some(removed) = pool.rules.remove_saved(&id) {
                if let Some(res) = removed.reserve {
                    changes.events.push(Event::ReservationReleased {
                        id: id.clone(),
                        account: res.account,
                        reason,
                    });
                }
                changes.records.push(Record::RuleRemoved {
                    id: id.clone(),
                    ended_at: now,
                    reason,
                });
                changes.events.push(Event::RuleEnded { id, reason });
            }
        }
        let advanced = advance(&mut pool, now);
        changes.records.extend(advanced.records);
        changes.events.extend(advanced.events);
        changes.unblocked.merge(advanced.unblocked);
        for id in cut {
            let written = changes
                .records
                .iter()
                .any(|record| matches!(record, Record::Rests { account, .. } if *account == id));
            if let (false, Some(account)) = (written, pool.account(id)) {
                changes.records.push(Record::rests_of(account));
            }
        }
        for provider in Provider::ALL {
            let restored = standings[provider.index()].current;
            pool.start_on(provider, restored, now, &mut changes);
            if let Some(id) = pool.standing(provider).current.account() {
                pool.first_sight_current(provider, id);
            }
        }
        Ok((pool, changes))
    }

    /// The active routing rules of the pool.
    #[must_use]
    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// Seeds additional known model IDs from the providers crate for
    /// reservation overlap checks.
    pub fn seed_known_models(&mut self, models: impl IntoIterator<Item = ModelId>) {
        self.rules.seed_known_models(models);
    }

    /// Every account, in config order.
    #[must_use]
    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    /// The account `id`, when the pool has it.
    #[must_use]
    pub fn account(&self, id: AccountId) -> Option<&Account> {
        self.accounts.iter().find(|account| account.id == id)
    }

    /// The current account of `provider`.
    #[must_use]
    pub fn current(&self, provider: Provider) -> Current {
        self.standing(provider).current
    }

    /// What the pool remembers for `provider`.
    #[must_use]
    pub fn standing(&self, provider: Provider) -> &Standing {
        &self.standings[provider.index()]
    }

    /// The pool's settings.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The conversations the pool remembers, for the session list.
    #[must_use]
    pub fn conversations(&self) -> &Conversations {
        &self.conversations
    }

    /// EWMA burn-rate learner.
    #[must_use]
    pub fn burn_rates(&self) -> &BurnRateLearner {
        &self.burn_rates
    }

    /// Mutable access to the EWMA burn-rate learner for restoring persisted
    /// slots or feeding quota observations.
    pub fn burn_rates_mut(&mut self) -> &mut BurnRateLearner {
        &mut self.burn_rates
    }

    /// AIMD concurrency-cap learner.
    #[must_use]
    pub fn concurrency(&self) -> &ConcurrencyLearner {
        &self.concurrency
    }

    /// Mutable access to the AIMD concurrency-cap learner for restoring
    /// persisted caps.
    pub fn concurrency_mut(&mut self) -> &mut ConcurrencyLearner {
        &mut self.concurrency
    }

    /// Installs an internal short-lived launch pin (for keep-warm) targeting
    /// only `account` with `OnUnavailable::Fail`. Never persisted or listed in
    /// public rule queries.
    pub fn insert_ephemeral_launch_pin(
        &mut self,
        launch: LaunchId,
        rule_id: RuleId,
        account: AccountId,
        now: Time,
    ) {
        let rule = Rule {
            id: rule_id,
            scope: RuleScope::Launch(launch),
            when: crate::rules::When::default(),
            accounts: Some(crate::rules::AccountChoice::Only(vec![account])),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: Some(crate::rules::OnUnavailable::Fail),
            color: None,
            ends: crate::rules::RuleEnd::SessionEnd,
            created_at: now,
            last_seen_at: now,
            order: 0,
        };
        self.rules.ephemeral_launches.insert(launch, rule);
    }

    /// Removes an internal short-lived launch pin installed by
    /// [`Pool::insert_ephemeral_launch_pin`].
    pub fn remove_ephemeral_launch_pin(&mut self, launch: LaunchId) {
        self.rules.ephemeral_launches.remove(&launch);
    }

    /// Active session distribution mode.
    #[must_use]
    pub fn distribution_mode(&self) -> DistributionMode {
        self.settings.distribute()
    }

    /// Arms a session move-advice cooldown for `session` at `now` (called when
    /// a user declines move advice or pins the session).
    ///
    /// Returns `false` when `pool.session_advice.enabled` is false (no cooldown
    /// is recorded). Evicts expired entries first, then oldest entries above
    /// [`MAX_ADVICE_COOLDOWNS`] (1,000).
    pub fn note_advice_cooldown(&mut self, session: &SessionId, now: Time) -> bool {
        let cfg = self.settings.session_advice();
        if !cfg.enabled {
            return false;
        }
        let duration = std::time::Duration::from_secs(u64::from(cfg.cooldown_minutes) * 60);
        let until = now + duration;
        self.advice_cooldowns
            .retain(|(id, exp)| *exp > now && id != session);
        while self.advice_cooldowns.len() >= MAX_ADVICE_COOLDOWNS {
            self.advice_cooldowns.pop_front();
        }
        self.advice_cooldowns.push_back((session.clone(), until));
        true
    }

    /// Active advice cooldown deadline for `session` at `now`, if still in the
    /// future.
    #[must_use]
    pub fn advice_cooldown_until(&self, session: &SessionId, now: Time) -> Option<Time> {
        self.advice_cooldowns
            .iter()
            .rev()
            .find(|(id, exp)| id == session && *exp > now)
            .map(|(_, exp)| *exp)
    }

    /// Number of conversations currently draining pre-flip affinity after
    /// `distribute_sessions` turned off.
    #[must_use]
    pub fn draining_count(&self, now: Time) -> usize {
        self.draining
            .iter()
            .filter(|key| {
                self.conversations
                    .live_placements(key, now)
                    .iter()
                    .any(Option::is_some)
            })
            .count()
    }

    /// Whether `key` is actively draining pre-flip affinity at `now`.
    #[must_use]
    pub fn is_draining_conversation(&self, key: &ConversationKey, now: Time) -> bool {
        self.draining.contains(key)
            && self
                .conversations
                .live_placements(key, now)
                .iter()
                .any(Option::is_some)
    }

    /// Updates an account's organization identity used for same-organization
    /// reclaim checks.
    pub fn set_account_org(
        &mut self,
        id: AccountId,
        org_uuid: Option<Text>,
        org_name: Option<Text>,
    ) {
        if let Some(account) = self.account_mut(id) {
            account.set_org(org_uuid, org_name);
        }
    }

    /// Updates an account's numeric subscription tier weight supplied by the
    /// providers crate (used by adaptive distribution scoring).
    pub fn set_account_plan_weight(&mut self, id: AccountId, weight: Option<u32>) {
        if let Some(account) = self.account_mut(id) {
            account.set_plan_weight(weight);
        }
    }

    /// Load adaptive scoring sees on `account`: active sessions plus requests
    /// waiting for their head.
    #[must_use]
    pub fn adaptive_load(&self, account: &Account, now: Time) -> u32 {
        self.conversations
            .active_count_for(account.id, now)
            .saturating_add(account.pace.waiting)
    }

    /// Exports conversation affinity pins, rollover readings, and load-window
    /// counts for persistence.
    #[must_use]
    pub fn export_affinity(&self, now: Time) -> AffinitySnapshot {
        self.conversations.export_affinity(&self.accounts, now)
    }

    /// Restores persisted conversation affinity state into the pool. Drops
    /// rollover observations when `expiry_routing.enabled &&
    /// expiry_routing.preempt` is false.
    pub fn restore_affinity(&mut self, snapshot: &AffinitySnapshot, now: Time) {
        let keep_obs = self.settings.expiry().enabled && self.settings.expiry().preempt;
        self.conversations
            .restore_affinity(snapshot, &self.accounts, keep_obs, now);
    }

    /// Observation generation stamps captured before a selection walk.
    #[must_use]
    pub fn observed_generation(
        &self,
        provider: Provider,
        key: Option<&ConversationKey>,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
        now: Time,
    ) -> Option<ObservedGeneration> {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return None;
        }
        let current = self.current_obs[provider.index()]
            .as_ref()
            .map(|o| o.generation);
        let bucket = key.map(|_| weekly_bucket_for(model, bucket_override));
        let pin = match (key, bucket) {
            (Some(k), Some(b)) => self
                .conversations
                .observation(k, b, now)
                .map(|o| o.generation),
            _ => None,
        };
        Some(ObservedGeneration {
            current,
            pin,
            bucket,
        })
    }

    /// Confirms that `account_id` served a `< 400` reply under `carried`,
    /// settling held rollover escapes.
    pub fn confirm_stay(
        &mut self,
        account_id: AccountId,
        carried: ObservedGeneration,
        key: Option<&ConversationKey>,
        provider: Provider,
        now: Time,
    ) {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == account_id) else {
            return;
        };
        if let Some(obs) = self.current_obs[provider.index()].as_mut() {
            release_held(obs, account, carried.current, provider);
        }
        if let (Some(k), Some(bucket)) = (key, carried.bucket)
            && let Some(obs) = self.conversations.observation_mut(k, bucket, false, now)
        {
            release_held(obs, account, carried.pin, provider);
        }
    }

    /// Records traffic resting on `provider`'s current account before a walk.
    pub(crate) fn rest_on_current(
        &mut self,
        provider: Provider,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
        attempt: &Attempt,
    ) {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return;
        }
        let Some(cur_id) = self.standings[provider.index()].current.account() else {
            return;
        };
        if attempt.tried(cur_id).is_some() || attempt.is_rolled_off(cur_id) {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == cur_id) else {
            return;
        };
        let obs = self.current_obs[provider.index()].get_or_insert_with(Observation::default);
        rest_on(
            obs,
            account,
            model,
            bucket_override,
            Some(provider),
            &self.accounts,
            &mut self.obs_gen,
        );
    }

    /// Records traffic resting on a conversation's bucket pin before a walk,
    /// creating the rollover observation on demand.
    pub(crate) fn rest_on_pin(
        &mut self,
        provider: Provider,
        key: &ConversationKey,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
        attempt: &Attempt,
        now: Time,
    ) {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return;
        }
        let bucket = weekly_bucket_for(model, bucket_override);
        let Some(pin_id) = self.conversations.live_placement(key, bucket, now) else {
            return;
        };
        if attempt.tried(pin_id).is_some() || attempt.is_rolled_off(pin_id) {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == pin_id) else {
            return;
        };
        let Some(obs) = self.conversations.observation_mut(key, bucket, true, now) else {
            return;
        };
        rest_on(
            obs,
            account,
            model,
            bucket_override,
            Some(provider),
            &self.accounts,
            &mut self.obs_gen,
        );
    }

    /// Non-destructive first-sight write on `provider`'s current account.
    pub(crate) fn first_sight_current(&mut self, provider: Provider, account_id: AccountId) {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == account_id) else {
            return;
        };
        let obs = self.current_obs[provider.index()].get_or_insert_with(Observation::default);
        first_sight_on(
            obs,
            account,
            Some(provider),
            &self.accounts,
            &mut self.obs_gen,
        );
    }

    /// Non-destructive first-sight write on a conversation's bucket pin.
    pub(crate) fn first_sight_pin(
        &mut self,
        provider: Provider,
        key: &ConversationKey,
        bucket: Bucket,
        account_id: AccountId,
        now: Time,
    ) {
        if !self.settings.expiry().enabled || !self.settings.expiry().preempt {
            return;
        }
        let Some(account) = self.accounts.iter().find(|a| a.id == account_id) else {
            return;
        };
        let Some(obs) = self.conversations.observation_mut(key, bucket, true, now) else {
            return;
        };
        first_sight_on(
            obs,
            account,
            Some(provider),
            &self.accounts,
            &mut self.obs_gen,
        );
    }

    /// Whether `account`'s governing weekly window rolled over since traffic
    /// last rested on it as the global current account.
    pub(crate) fn current_rolled_over(
        &self,
        account: &Account,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
    ) -> bool {
        let Some(obs) = self.current_obs[account.provider.index()].as_ref() else {
            return false;
        };
        if obs.account != Some(account.id) {
            return false;
        }
        jumped(
            &obs.windows,
            &governing_window(account, model, bucket_override),
        )
    }

    /// Whether `account`'s governing weekly window rolled over since traffic
    /// last rested on this conversation's pin.
    pub(crate) fn pin_rolled_over(
        &self,
        key: &ConversationKey,
        account: &Account,
        model: Option<&Model>,
        bucket_override: Option<Bucket>,
        now: Time,
    ) -> bool {
        let bucket = weekly_bucket_for(model, bucket_override);
        let Some(obs) = self.conversations.observation(key, bucket, now) else {
            return false;
        };
        if obs.account != Some(account.id) {
            return false;
        }
        jumped(
            &obs.windows,
            &governing_window(account, model, bucket_override),
        )
    }

    /// Applies an `expiry_routing` watch transition.
    pub(crate) fn sync_expiry_observations(&mut self, was_watching: bool, now: Time) {
        let now_watching = self.settings.expiry().enabled && self.settings.expiry().preempt;
        if !now_watching {
            self.current_obs = Default::default();
            self.conversations.clear_observations();
            return;
        }
        if was_watching {
            return;
        }
        for provider in Provider::ALL {
            if let Some(id) = self.standings[provider.index()].current.account() {
                self.first_sight_current(provider, id);
            }
        }
        let pins = self.conversations.live_pins(now);
        for (key, bucket, id) in pins {
            if let Some(provider) = self.account(id).map(|a| a.provider) {
                self.first_sight_pin(provider, &key, bucket, id, now);
            }
        }
    }

    /// Drops forgotten or released conversations from the draining set.
    pub(crate) fn prune_draining(&mut self, now: Time) {
        let conversations = &self.conversations;
        self.draining.retain(|key| {
            conversations
                .live_placements(key, now)
                .iter()
                .any(Option::is_some)
        });
    }

    /// The account `id`, to change it.
    pub(crate) fn account_mut(&mut self, id: AccountId) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|account| account.id == id)
    }

    /// The next `order` of a usage-credits hold, so that holds armed later are
    /// rechecked later.
    pub(crate) fn next_order(&mut self) -> u64 {
        let order = self.order;
        self.order = order.saturating_add(1);
        order
    }

    /// Initializes `provider`'s starting current account and startup ramp from
    /// its persisted `restored` selection.
    fn start_on(
        &mut self,
        provider: Provider,
        restored: Current,
        now: Time,
        changes: &mut Changes,
    ) {
        let kept = self.standing(provider).current;
        let (current, ramp) = match kept {
            Current::Auto(id) | Current::Chosen(id) => (kept, Some(id)),
            Current::None => match self.best_at_start(provider, now) {
                Some(id) => {
                    self.start_ranked(provider, id, changes);
                    (Current::Auto(id), Some(id))
                }
                // Fall back to the provider's first configured account with no
                // startup ramp when no account is currently available.
                None => (self.first_of(provider), None),
            },
        };
        self.standings[provider.index()].current = current;
        let enabled = self.settings.ramp().enabled();
        if let Some(account) = ramp.filter(|_| enabled).and_then(|id| self.account_mut(id)) {
            account.pace.ramp_from = Some(now);
        }
        if current != restored {
            changes.records.push(Record::Current { provider, current });
        }
    }

    /// Selects the highest-ranked available, unreserved account for `provider`
    /// at startup.
    fn best_at_start(&self, provider: Provider, now: Time) -> Option<AccountId> {
        let candidates = self.accounts.iter().filter(|account| {
            account.provider == provider
                && reason(self, account, None, None, now).is_none()
                && !self.permanently_reserved_whole(account.id, now)
        });
        pick_best(self, candidates, None, None, now).map(|account| account.id)
    }

    /// Whether `account` is currently billing on paid extra-usage fallback.
    #[must_use]
    pub fn on_extra_usage(&self, account: AccountId) -> bool {
        crate::fallback::on_extra_usage(self, account)
    }

    /// The fallback tier (`Free` or `Paid`) for `account` with no model at
    /// `now`.
    #[must_use]
    pub fn fallback_tier(&self, account: AccountId, now: Time) -> Option<FallbackTier> {
        let acct = self.account(account)?;
        crate::fallback::fallback_tier(self, acct, None, None, now)
    }

    /// Sweeps stale fallback episodes and unstrands parked cursors across all
    /// providers.
    pub fn sweep_fallback(&mut self, now: Time) -> Changes {
        let mut changes = Changes::default();
        crate::fallback::sweep_fallback(self, now, &mut changes);
        for provider in Provider::ALL {
            crate::fallback::unstrand_cursor(self, provider, now, &mut changes);
        }
        changes
    }

    /// Whether `request` is governed by an active hard pin (`Session`,
    /// `Launch`, or `Profile` `Only`) at `now`.
    #[must_use]
    pub fn is_hard_pinned(&self, request: &Request, now: Time) -> bool {
        match crate::rules::resolve::resolve(self, request, now) {
            crate::rules::resolve::Constraints::Active(active) => active.is_hard_pinned(),
            crate::rules::resolve::Constraints::ModelBlocked { .. }
            | crate::rules::resolve::Constraints::ModelHeld { .. } => false,
        }
    }

    /// The subscription account that currently holds `conversation` and would
    /// serve the next unpinned request for `model` on `provider`, for
    /// `compact_before_switch`.
    #[must_use]
    pub fn conversation_host(
        &self,
        conversation: &ConversationKey,
        model: Option<&Model>,
        advisor: Option<&Model>,
        provider: Provider,
        now: Time,
    ) -> Option<&Account> {
        let bucket_override =
            crate::rules::resolve::standing_bucket_override(self, provider, model, now);
        let bucket = weekly_bucket_for(model, bucket_override);
        let id = self
            .conversations
            .live_placement(conversation, bucket, now)?;
        let account = self.account(id)?;
        if account.provider != provider
            || !account.is_subscription()
            || account.has_custom_upstream()
        {
            return None;
        }
        if reason(self, account, model, advisor, now).is_some() {
            return None;
        }
        // Session distribution / draining walk keeps the pin unless outranked
        // by priority.
        if self.settings.distribute().is_on() || self.draining.contains(conversation) {
            let outranked = self.accounts.iter().any(|other| {
                other.provider == provider
                    && other.priority < account.priority
                    && reason(self, other, model, advisor, now).is_none()
            });
            return (!outranked).then_some(account);
        }
        let mut preview = Request::new(provider);
        preview.model = model.cloned();
        preview.advisor = advisor.cloned();
        (next_for(self, &preview, now) == Some(id)).then_some(account)
    }

    /// Whether another untried eligible account in `provider` would dial a
    /// different upstream host than `current`, so a host-scoped transport
    /// failure (`ENOTFOUND`, `EHOSTUNREACH`, `ENETUNREACH`, `ENETDOWN`) should
    /// fail over rather than tear down the client socket.
    #[must_use]
    pub fn has_other_host_available(
        &self,
        current: AccountId,
        provider: Provider,
        default_host: &str,
        model: Option<&Model>,
        tried: &[AccountId],
        now: Time,
    ) -> bool {
        let Some(this_acct) = self.account(current) else {
            return false;
        };
        let this_host = this_acct.effective_upstream_host(default_host);
        self.accounts.iter().any(|other| {
            other.id != current
                && other.provider == provider
                && !tried.contains(&other.id)
                && !other
                    .effective_upstream_host(default_host)
                    .eq_ignore_ascii_case(this_host)
                && reason(self, other, model, None, now).is_none()
        })
    }

    /// The two switch windows (shared 5-hour and governing weekly) gating
    /// `model` on `account`.
    #[must_use]
    pub fn switch_windows(
        &self,
        account: &Account,
        model: Option<&Model>,
        now: Time,
    ) -> [SwitchWindow; 2] {
        let thresholds = self.settings.thresholds();
        let bucket_override =
            crate::rules::resolve::standing_bucket_override(self, account.provider, model, now);
        let weekly = weekly_bucket_for(model, bucket_override);
        [
            SwitchWindow {
                bucket: Bucket::FiveHour,
                utilization: account.quota.five_hour.used().map(|u| u.value()),
                threshold: threshold(thresholds, account, Bucket::FiveHour).value(),
            },
            SwitchWindow {
                bucket: weekly,
                utilization: governing_weekly_for(&account.quota, model, bucket_override)
                    .map(|u| u.value()),
                threshold: threshold(thresholds, account, weekly).value(),
            },
        ]
    }

    /// Whether `account` carries an active whole-account exclusive reservation
    /// at `now`, so cold startup does not place the fleet cursor onto it.
    fn permanently_reserved_whole(&self, account: AccountId, now: Time) -> bool {
        self.rules.reservations.iter().any(|id| {
            self.rules.get(id).is_some_and(|rule| {
                self.rules.is_reservation_active(rule, now)
                    && rule.reserve.as_ref().is_some_and(|r| {
                        r.account == account
                            && r.others == crate::rules::ReserveOthers::Never
                            && (rule.reservation_models().is_empty()
                                || rule
                                    .reservation_models()
                                    .iter()
                                    .any(crate::rules::ModelPattern::matches_all))
                    })
            })
        })
    }

    /// The pool starts on `id` by rank. Its weekly reset may have been cleared
    /// by `advance`, so whether it awaits one is read again.
    fn start_ranked(&mut self, provider: Provider, id: AccountId, changes: &mut Changes) {
        if let Some(account) = self.account_mut(id) {
            account.awaiting_weekly =
                account.is_subscription() && account.quota.weekly.resets_at.is_none();
        }
        changes.events.push(Event::Moved {
            provider,
            from: None,
            to: id,
            why: MoveWhy::Start,
        });
    }

    /// `provider`'s first account in config order, or none.
    fn first_of(&self, provider: Provider) -> Current {
        self.accounts
            .iter()
            .find(|account| account.provider == provider)
            .map_or(Current::None, |account| Current::Auto(account.id))
    }
}

/// What the pool remembers for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub(crate) current: Current,
    pub(crate) served: [Option<AccountId>; CursorKey::COUNT],
    /// The moment the next recheck request may go out.
    pub(crate) recheck_after: Time,
    pub(crate) narrowing: Option<Narrowing>,
    /// Active extra-usage fallback episodes per model-level scope. In memory
    /// only.
    pub(crate) episodes: Vec<(CursorKey, Vec<FallbackEpisode>)>,
}

impl Standing {
    /// A standing as a start leaves it: only `current` survives a restart. The
    /// diversion memory is empty and the first recheck may go out at once.
    fn start(current: Current) -> Standing {
        Standing {
            current,
            served: [None; CursorKey::COUNT],
            recheck_after: Time::from_millis(0),
            narrowing: None,
            episodes: Vec::new(),
        }
    }

    /// The current account.
    #[must_use]
    pub fn current(&self) -> Current {
        self.current
    }

    /// The account that last served a request with `key`. It decides whether a
    /// pick counts as a move.
    #[must_use]
    pub fn served(&self, key: CursorKey) -> Option<AccountId> {
        self.served[key.index()]
    }

    /// The last time an advisor's model left out accounts that could serve the
    /// request.
    #[must_use]
    pub fn narrowing(&self) -> Option<&Narrowing> {
        self.narrowing.as_ref()
    }
}

/// A provider's current account selection.
///
/// Tracks whether the selection came from automatic ranking or an explicit
/// `tug switch` command, ensuring a manual mark cannot outlive a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Current {
    /// The provider has no account, or its current account was removed.
    None,
    /// The account the rankings chose.
    Auto(AccountId),
    /// The account `tug switch` chose. The choice holds against the
    /// automatic rankings until the pool moves off it.
    Chosen(AccountId),
}

impl Current {
    /// The account it names, chosen or not.
    pub(crate) fn account(self) -> Option<AccountId> {
        match self {
            Current::None => None,
            Current::Auto(id) | Current::Chosen(id) => Some(id),
        }
    }
}

/// When an advisor's model last left out accounts that could serve the request,
/// for the status reply.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Narrowing {
    pub(crate) model: ModelId,
    pub(crate) eligible: u32,
    pub(crate) of: u32,
    pub(crate) at: Time,
}

impl Narrowing {
    /// The advisor's model.
    #[must_use]
    pub fn model(&self) -> &ModelId {
        &self.model
    }

    /// How many accounts could serve the request and its advisor.
    #[must_use]
    pub fn eligible(&self) -> u32 {
        self.eligible
    }

    /// How many accounts could serve the request.
    #[must_use]
    pub fn of(&self) -> u32 {
        self.of
    }

    /// When it was seen.
    #[must_use]
    pub fn at(&self) -> Time {
        self.at
    }
}

/// What the store kept for one provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Restored {
    current: Current,
}

impl Restored {
    /// A provider whose current account was `current`.
    #[must_use]
    pub fn new(current: Current) -> Restored {
        Restored { current }
    }
}

/// Nothing kept: no current account.
impl Default for Restored {
    fn default() -> Restored {
        Restored::new(Current::None)
    }
}

/// Refuses two accounts with one ID or one name.
fn check_distinct(accounts: &[Account]) -> Result<(), Error> {
    for (index, account) in accounts.iter().enumerate() {
        for earlier in accounts.iter().take(index) {
            if earlier.id == account.id {
                return Err(Error::DuplicateAccount(account.id));
            }
            if earlier.name == account.name {
                return Err(Error::NameTaken);
            }
        }
    }
    Ok(())
}

/// `restored` when it names an account of the provider at `index`, else
/// `Current::None`, which `Pool::new` then fills by rank.
fn kept_current(restored: Current, index: usize, accounts: &[Account]) -> Current {
    let Some(id) = restored.account() else {
        return Current::None;
    };
    let known = accounts
        .iter()
        .any(|account| account.id == id && account.provider.index() == index);
    if known { restored } else { Current::None }
}

/// Clamps each restored usage-credits hold on `account` so it ends no later
/// than a fresh hold of its reason armed at `now`, returning whether any hold
/// was shortened.
fn cut_holds(account: &mut Account, now: Time) -> bool {
    let mut cut = false;
    for hold in &mut account.credits {
        let longest = now + hold.reason().hold();
        if let Some(until) = hold.until
            && until > longest
        {
            hold.until = Some(longest);
            cut = true;
        }
    }
    cut
}
