//! What a call changed: records for the store, events for the stream, and
//! which waiting requests may now run.

use crate::account::{
    Account, CreditsHold, CreditsKey, Entitlement, ErrorCode, Health, ModelDenial, NewAccount,
    Plan, SubscriptionLost,
};
use crate::fallback::FallbackTier;
use crate::id::{AccountId, AccountName, ModelId, RuleId, Text};
use crate::model::{Bucket, CursorKey, Family, Provider};
use crate::pool::Current;
use crate::quota::Quota;
use crate::rules::{Rule, RuleEndReason};
use crate::time::Time;

/// Whether a change may let waiting requests run again, separated by scope so
/// a Fable-only recovery wakes Fable waiters without waking shared waiters.
///
/// Invariant: [`Self::shared`] implies [`Self::fable`], because Fable requests
/// are also gated by shared buckets and account-wide state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Unblocked {
    shared: bool,
    fable: bool,
}

impl Unblocked {
    /// No waiting request was unblocked.
    pub const NONE: Unblocked = Unblocked {
        shared: false,
        fable: false,
    };

    /// Only Fable capacity was unblocked.
    pub const FABLE: Unblocked = Unblocked {
        shared: false,
        fable: true,
    };

    /// Shared capacity was unblocked, which also unblocks Fable waiters.
    pub const SHARED: Unblocked = Unblocked {
        shared: true,
        fable: true,
    };

    /// Whether shared capacity (5-hour, shared weekly, cooldown, rest, health,
    /// non-Fable credits hold, or pool configuration) may now serve requests.
    #[must_use]
    pub fn shared(self) -> bool {
        self.shared
    }

    /// Whether Fable capacity may now serve requests.
    #[must_use]
    pub fn fable(self) -> bool {
        self.fable
    }

    /// Whether any waiting request may now get further.
    #[must_use]
    pub fn any(self) -> bool {
        self.shared || self.fable
    }

    /// Merges `other` into `self`.
    pub fn merge(&mut self, other: Unblocked) {
        self.shared |= other.shared;
        self.fable |= other.fable;
    }

    /// Marks shared capacity as unblocked, which also unblocks Fable requests
    /// since Fable is gated by shared 5-hour and weekly buckets too.
    pub fn mark_shared(&mut self) {
        self.shared = true;
        self.fable = true;
    }

    /// Marks only Fable capacity as unblocked.
    pub fn mark_fable(&mut self) {
        self.fable = true;
    }

    /// Marks the scope unblocked when a usage-credits hold for `key` ends:
    /// Fable-only for a Fable hold, shared for any other family or model.
    pub(crate) fn mark_credits(&mut self, key: &CreditsKey) {
        match key.family() {
            Family::Fable => self.mark_fable(),
            Family::Sonnet | Family::Opus | Family::Haiku | Family::Other => self.mark_shared(),
        }
    }
}

/// Everything one call changed, in the order it changed it. The core saves
/// the records, sends the events, and wakes waiting requests when `unblocked`
/// says capacity opened. Neither records nor events hold a secret or message
/// text beyond a provider's cleaned detail, and an empty `Changes` allocates
/// nothing.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Changes {
    /// Records of change, for the store.
    pub records: Vec<Record>,
    /// Events, for the stream and the log.
    pub events: Vec<Event>,
    /// Whether waiting requests may now be able to run.
    pub unblocked: Unblocked,
}

impl Changes {
    /// Adds what `later` changed after what is here.
    pub(crate) fn append(&mut self, mut later: Changes) {
        self.records.append(&mut later.records);
        self.events.append(&mut later.events);
        self.unblocked.merge(later.unblocked);
    }
}

/// A record of change. Each carries the whole of what it names, so the store
/// keeps one row of each kind for each account and needs no rule of its own.
///
/// What [`prepare`](fn@crate::prepare) returns is acknowledged: the core
/// saves it and waits for the disk before [`apply`](fn@crate::apply) makes
/// the change, so an operator's command is never lost to a crash. What every
/// other function returns is batched: losing it to a crash costs a change
/// the pool learns again from traffic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// An account joined the pool.
    Added(NewAccount),
    /// An account left the pool.
    Removed(AccountId),
    /// An account took a new name.
    Renamed {
        /// The account.
        account: AccountId,
        /// Its name now.
        name: AccountName,
    },
    /// The operator took an account out of rotation, or put it back.
    Disabled {
        /// The account.
        account: AccountId,
        /// Whether it is out of rotation now.
        disabled: bool,
    },
    /// The operator cordoned or uncordoned an account.
    Cordoned {
        /// The account.
        account: AccountId,
        /// When it was cordoned, or `None` when uncordoned.
        since: Option<Time>,
    },
    /// A saved rule (session or launch rule) was created or updated.
    RuleSaved(Rule),
    /// A saved rule was removed or ended.
    RuleRemoved {
        /// The rule ID.
        id: RuleId,
        /// When it ended.
        ended_at: Time,
        /// Why it ended.
        reason: RuleEndReason,
    },
    /// A new sign-in reported an account's plan.
    Plan {
        /// The account.
        account: AccountId,
        /// Its plan now.
        plan: Plan,
    },
    /// An account's quota changed: a reply's readings, or a window, a stale
    /// reading or a verdict cleared.
    Quota {
        /// The account.
        account: AccountId,
        /// Its quota now.
        quota: Quota,
    },
    /// One of the things that keep an account out changed.
    Rests {
        /// The account.
        account: AccountId,
        /// Whether it is resting or in error.
        health: Health,
        /// Its record of entitlement denials.
        entitlement: Option<Entitlement>,
        /// When its billing cooldown ends.
        billing_until: Option<Time>,
        /// Its usage-credits holds.
        credits: Vec<CreditsHold>,
        /// Its Codex model-unsupported denials.
        model_denials: Vec<ModelDenial>,
    },
    /// A provider's current account, or the `switch` choice on it, changed.
    Current {
        /// The provider.
        provider: Provider,
        /// Its current account now.
        current: Current,
    },
    /// An account's plan-lapse notice changed.
    SubscriptionLost {
        /// The account.
        account: AccountId,
        /// The active notice, or `None` when cleared.
        lost: Option<SubscriptionLost>,
    },
}

impl Record {
    /// The record of `account`'s quota as it is now.
    pub(crate) fn quota_of(account: &Account) -> Record {
        Record::Quota {
            account: account.id,
            quota: account.quota.clone(),
        }
    }

    /// The record of what keeps `account` out, as it is now.
    pub(crate) fn rests_of(account: &Account) -> Record {
        Record::Rests {
            account: account.id,
            health: account.health.clone(),
            entitlement: account.entitlement.clone(),
            billing_until: account.billing_until,
            credits: account.credits.clone(),
            model_denials: account.model_denials.clone(),
        }
    }
}

/// Something that happened in the pool, for the stream and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `advance` cleared a window at its reset.
    WindowReset {
        /// The account.
        account: AccountId,
        /// The window.
        bucket: Bucket,
    },
    /// `advance` cleared a spent reading that nothing had confirmed for 30
    /// minutes.
    ReadingStale {
        /// The account.
        account: AccountId,
        /// The bucket of the reading.
        bucket: Bucket,
    },
    /// `advance` cleared the provider's verdict 30 minutes after it was
    /// stated.
    VerdictStale {
        /// The account.
        account: AccountId,
    },
    /// A 429 refused a shared window, and the account rests.
    Resting {
        /// The account.
        account: AccountId,
        /// When the rest ends.
        until: Time,
    },
    /// A quota rest ended.
    RestEnded {
        /// The account.
        account: AccountId,
        /// What ended it.
        how: RestEndedHow,
    },
    /// A per-minute limit paused the account, or extended its pause.
    ///
    /// Requests wait during admission while routing still offers the account.
    Paused {
        /// The account.
        account: AccountId,
        /// When the pause ends.
        until: Time,
    },
    /// The provider denied the organization's sign-ins, and the account cools
    /// down.
    EntitlementDenied {
        /// The account.
        account: AccountId,
        /// When the cooldown ends.
        until: Time,
        /// How many denials came in a row.
        count: u32,
    },
    /// A completion sent after the last entitlement denial was served, so the
    /// record of denials is gone.
    EntitlementCleared {
        /// The account.
        account: AccountId,
    },
    /// A Codex 400 refused a model on this account's ChatGPT plan, and the
    /// account cools down for that model.
    ModelDenied {
        /// The account.
        account: AccountId,
        /// The refused model.
        model: ModelId,
        /// When the cooldown ends.
        until: Time,
        /// How many denials came in a row for this model.
        count: u32,
    },
    /// A 2xx completion for a model cleared its Codex model denial.
    ModelDenialCleared {
        /// The account.
        account: AccountId,
        /// The model back in rotation.
        model: ModelId,
    },
    /// A Codex plan change cleared every learned model denial on the account.
    ModelDenialsCleared {
        /// The account.
        account: AccountId,
    },
    /// The provider refused the account's billing.
    BillingRefused {
        /// The account.
        account: AccountId,
        /// When the cooldown ends.
        until: Time,
    },
    /// The provider rejected an API-key account's credential (401), and the
    /// account entered an escalating cooldown.
    CredentialRejected {
        /// The account.
        account: AccountId,
        /// When the cooldown ends.
        until: Time,
        /// Consecutive 401 rejections in this run.
        count: u32,
    },
    /// The account's per-account routing proxy could not be reached, and the
    /// account entered a 30-second cooldown.
    RoutingFailed {
        /// The account.
        account: AccountId,
        /// When the cooldown ends.
        until: Time,
    },
    /// The account's plan wants usage credits for a family, which is held
    /// off it.
    CreditsHeld {
        /// The account.
        account: AccountId,
        /// What the hold is keyed by.
        key: CreditsKey,
        /// When the hold ends.
        until: Time,
    },
    /// An account went into error, and only a command or a new sign-in
    /// brings it back.
    Errored {
        /// The account.
        account: AccountId,
        /// Why.
        code: ErrorCode,
    },
    /// A usage-credits hold ended.
    CreditsHoldEnded {
        /// The account.
        account: AccountId,
        /// What the hold was keyed by.
        key: CreditsKey,
        /// Whether its record went with it. A hold that lapses keeps its
        /// record, so the next request for the family rechecks it.
        removed: bool,
    },
    /// A provider's current account changed.
    Moved {
        /// The provider.
        provider: Provider,
        /// The account it was on, when it had one.
        from: Option<AccountId>,
        /// The account it is on now.
        to: AccountId,
        /// Why it moved.
        why: MoveWhy,
    },
    /// A move ended the `switch` choice of this account.
    ChoiceReleased {
        /// The account that had been chosen.
        account: AccountId,
    },
    /// Requests of one kind were sent around the current account, which can
    /// serve other requests, to an account other than the one they last went
    /// to.
    Diverted {
        /// The kind of request.
        key: CursorKey,
        /// Where they go now.
        to: AccountId,
        /// The current account they go around.
        around: AccountId,
    },
    /// The recheck request was handed out: one request sent to an account
    /// that reads as unable to serve, so that its reply refreshes what the
    /// pool knows.
    RecheckSent {
        /// The account.
        account: AccountId,
        /// Whether the account is resting after a refused 429.
        resting: bool,
    },
    /// No account could serve a request together with its advisor's model,
    /// so it was routed on its own model.
    RoutedWithoutAdvisor {
        /// The advisor's model.
        model: ModelId,
        /// Whether an account was found on the request's own model.
        served: bool,
    },
    /// What the pool remembers of the last advisor that left out accounts
    /// changed (see [`Standing::narrowing`](crate::Standing::narrowing)).
    NarrowingChanged {
        /// The provider.
        provider: Provider,
    },
    /// An account left its error: the operator enabled it, or it was signed
    /// in again.
    Recovered {
        /// The account.
        account: AccountId,
    },
    /// An account joined the pool.
    Added {
        /// The account.
        account: AccountId,
    },
    /// An account left the pool.
    Removed {
        /// The account.
        account: AccountId,
    },
    /// An account took a new name.
    Renamed {
        /// The account.
        account: AccountId,
    },
    /// The operator put an account back into rotation.
    Enabled {
        /// The account.
        account: AccountId,
    },
    /// The operator took an account out of rotation.
    Disabled {
        /// The account.
        account: AccountId,
    },
    /// A reload of the config file changed an account's priority.
    PriorityChanged {
        /// The account.
        account: AccountId,
    },
    /// The operator chose the current account with `tug switch`.
    Switched {
        /// The account chosen.
        account: AccountId,
    },
    /// A reload met a new value for a setting that takes effect only at a
    /// restart, and kept the old one.
    RestartNeeded {
        /// The setting.
        setting: RestartSetting,
    },
    /// The operator cordoned an account against new work and new pins.
    Cordoned {
        /// The account.
        account: AccountId,
    },
    /// The operator lifted a cordon on an account.
    Uncordoned {
        /// The account.
        account: AccountId,
    },
    /// The operator released existing conversation placements on an account.
    Released {
        /// The account.
        account: AccountId,
        /// Number of unique conversations released.
        conversations: u32,
    },
    /// A session or launch rule was added.
    RuleAdded {
        /// The rule ID.
        id: RuleId,
    },
    /// A saved rule was updated in place (for example replacing a session rule
    /// or stripping an idle reservation while keeping its pin).
    RuleUpdated {
        /// The rule ID.
        id: RuleId,
    },
    /// A saved rule ended or was removed.
    RuleEnded {
        /// The rule ID.
        id: RuleId,
        /// Why it ended.
        reason: RuleEndReason,
    },
    /// A reservation was released (leaving any pin in the same rule intact).
    ReservationReleased {
        /// The rule ID that held the reservation.
        id: RuleId,
        /// The reserved account.
        account: AccountId,
        /// Why it was released.
        reason: RuleEndReason,
    },
    /// A profile recheck no longer showed the account's Max or Pro plan.
    SubscriptionLost {
        /// The account.
        account: AccountId,
        /// The plan that disappeared (e.g. `"Max"` or `"Pro"`).
        plan: Text,
    },
    /// A profile recheck showed the account's Max or Pro plan again.
    SubscriptionRestored {
        /// The account.
        account: AccountId,
        /// The restored plan name.
        plan: Text,
    },
    /// A quota probe observed paid extra-usage billing enabled on an account.
    SpendEnabled {
        /// The account.
        account: AccountId,
    },
    /// A quota probe observed an account transition from 0 to > 0 paid overage
    /// spend.
    SpendStarted {
        /// The account.
        account: AccountId,
    },
    /// A quota probe confirmed a previously spent family weekly bucket is
    /// available again.
    FamilyQuotaConfirmed {
        /// The account.
        account: AccountId,
        /// The family bucket (`Bucket::Fable` or `Bucket::Sonnet`).
        bucket: Bucket,
    },
    /// A model scope entered or stepped up to a fallback tier past the normal
    /// switch threshold.
    ExtraUsageEntered {
        /// The serving account.
        account: AccountId,
        /// Whether it is serving free headroom past threshold or paid overage.
        tier: FallbackTier,
        /// True when entered by a single-request detour hop rather than a move.
        hop: bool,
        /// The request model, if scoped.
        model: Option<ModelId>,
    },
    /// A model scope left extra-usage fallback after normal headroom returned.
    ExtraUsageLeft {
        /// The account leaving fallback.
        account: AccountId,
        /// The tier that ended.
        tier: FallbackTier,
        /// The request model, if scoped.
        model: Option<ModelId>,
    },
}

/// A setting a reload does not apply: it takes effect at the next start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestartSetting {
    /// How long a request may wait for an account to come free.
    Hold,
    /// Storm control.
    Ramp,
    /// Adaptive distribution parameters (`pool.adaptive_distribution`).
    Adaptive,
}

/// Why a provider's current account changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoveWhy {
    /// The pool started on the account that ranks best.
    Start,
    /// The current account could not serve, or the first weekly reading of
    /// the current account made the pool rank again.
    Rotation,
    /// An account with a lower priority number could serve.
    Priority,
    /// An account of the same priority whose weekly window resets more than
    /// a minute sooner could serve.
    SoonerReset,
    /// An account's 5-hour window reset, and its weekly window resets sooner
    /// than the current account's.
    FiveHourReset,
    /// The recheck request went to the account.
    Recheck,
    /// No account could serve, and this one's reset time had passed.
    Revived,
    /// The operator chose the account with `tug switch`.
    Switch,
}

/// What ended a quota rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestEndedHow {
    /// Its time ran out.
    Expired,
    /// The account answered with something other than a 429, which is proof the
    /// rest no longer binds.
    Replied,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;

    fn model(id: &str, family: Family) -> Model {
        Model::new(ModelId::new(id).unwrap(), family)
    }

    #[test]
    fn unblocked_scopes_and_merge_follow_the_containment_rule() {
        let empty = Unblocked::default();
        let mut fable_only = Unblocked::default();
        fable_only.mark_fable();
        let mut shared = Unblocked::default();
        shared.mark_shared();

        let mut merged = Unblocked::default();
        merged.merge(fable_only);
        let after_fable = merged;
        merged.merge(shared);
        let after_shared = merged;
        merged.merge(empty);

        assert_eq!(
            (
                (empty.any(), empty.shared(), empty.fable()),
                (fable_only.any(), fable_only.shared(), fable_only.fable()),
                (shared.any(), shared.shared(), shared.fable()),
                (after_fable, after_shared, merged),
            ),
            (
                (false, false, false),
                (true, false, true),
                (true, true, true),
                (Unblocked::FABLE, Unblocked::SHARED, Unblocked::SHARED),
            )
        );
    }

    #[test]
    fn mark_credits_separates_fable_from_shared_families() {
        let fable_key = CreditsKey::for_model(&model("claude-fable-5", Family::Fable));
        let mut fable = Unblocked::default();
        fable.mark_credits(&fable_key);
        assert_eq!(fable, Unblocked::FABLE);

        for (id, family) in [
            ("claude-opus-5", Family::Opus),
            ("claude-sonnet-5", Family::Sonnet),
            ("claude-haiku-5", Family::Haiku),
            ("claude-custom-1", Family::Other),
        ] {
            let key = CreditsKey::for_model(&model(id, family));
            let mut got = Unblocked::default();
            got.mark_credits(&key);
            assert_eq!(got, Unblocked::SHARED, "{family:?}");
        }
    }
}
