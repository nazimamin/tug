//! Sequences for the property tests: a pool started from random saved state,
//! then hundreds of steps of requests, outcomes of every class, operator
//! commands and moves of the clock, with up to five requests open at once,
//! each of which may be abandoned at any point. A model of the core drives
//! each request through the loop of section 4 of the design note, a model of
//! the store keeps every record the pool emits, and a model of the config
//! file owns each account's priority and thresholds. Every step is checked
//! against the properties, and the states each step reached are counted.

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::time::Duration;

use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, Admit, Answer, Attempt, AuthKind, Changes,
    Command, ConversationDigest, ConversationKey, CreditsHold, CreditsKey, CreditsReason, Current,
    Decision, Entitlement, Event, Head, Health, How, MessageId, Model, ModelDenial, ModelId,
    NewAccount, Next, Outcome, Plan, Pool, Provider, Quota, RateLimit, Reason, Receipt, Record,
    Reload, Reply, Request, Restored, Rule, RuleId, Saved, Sent, SessionId, Settings, Thread, Time,
    WaitKind, admit, advance, apply, close, decide, eligibility, has_detour, learn, next_for,
    note_message, open, prepare, release, why_not,
};

use crate::support::{DAY, HOUR, MINUTE, NOW, Seeded, has_tried, id};
use crate::values::{
    plus, random_account_settings, random_head, random_model, random_not_renewed, random_plan,
    random_saved, random_settings,
};

const P: Provider = Provider::Anthropic;
/// How many requests may be open at once.
const SLOTS: usize = 5;
/// How long after a recheck the next may go out.
const RECHECK_EVERY: Duration = Duration::from_secs(60);

/// A property a step broke: which, at which step, and how.
#[derive(Debug, Clone)]
pub struct Fault {
    pub property: &'static str,
    pub step: usize,
    pub detail: String,
}

/// How often each state the properties are about was reached.
pub type Reach = BTreeMap<&'static str, u64>;

/// What one sequence found.
#[derive(Debug)]
pub struct Found {
    pub faults: Vec<Fault>,
    pub reach: Reach,
    /// Every answer of the domain, in order, when the sequence was traced.
    pub trace: Vec<String>,
    pub pool: Pool,
}

/// Runs the sequence of `seed` for `steps` steps, drawing values at the
/// edges when `extreme`, and every request then ends as the core ends one.
pub fn run(seed: u64, steps: usize, extreme: bool, traced: bool) -> Found {
    let mut rng = Seeded::new(seed.wrapping_mul(0x005E_ED0F_5EED) ^ 0x7465_7374);
    let mut sequence = Sequence::start(&mut rng, extreme, traced);
    for step in 0..steps {
        sequence.step = step;
        let mut own = Seeded::new(rng.next());
        sequence.op(&mut rng, &mut own);
        sequence.after_each_step();
    }
    sequence.step = steps;
    sequence.drain();
    sequence.compare_with_the_store();
    Found {
        faults: sequence.faults,
        reach: sequence.reach,
        trace: sequence.trace.unwrap_or_default(),
        pool: sequence.pool,
    }
}

/// Where one open request is in the loop.
#[derive(Debug)]
enum Stage {
    /// Call `decide`, not before the moment given.
    Decide { not_before: Option<Time> },
    /// `decide` said to wait.
    Waiting { until: Time, kind: WaitKind },
    /// `decide` chose the account: the token, then `admit`.
    Chosen { account: AccountId },
    /// `admit` said to wait.
    AdmitWait { account: AccountId, until: Time },
    /// The request is out with its slot.
    Out { sent: Sent },
    /// A whole 2xx is on its way to the client.
    Relayed { receipt: Receipt },
}

/// One open request.
#[derive(Debug)]
struct Open {
    request: Request,
    attempt: Attempt,
    stage: Stage,
}

/// One account as the store keeps it.
#[derive(Debug, Clone)]
struct Row {
    id: AccountId,
    provider: Provider,
    auth_kind: AuthKind,
    name: AccountName,
    plan: Plan,
    disabled: bool,
    cordoned_at: Option<Time>,
    quota: Quota,
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
    credits: Vec<CreditsHold>,
    model_denials: Vec<ModelDenial>,
}

/// The store, as the records the pool emitted leave it.
#[derive(Debug, Clone)]
pub struct Store {
    rows: Vec<Row>,
    current: [Current; Provider::COUNT],
    rules: BTreeMap<RuleId, Rule>,
}

impl Store {
    /// Builds a shadow store initialized from `accounts` and `current`.
    pub fn new(accounts: &[Account], current: [Current; Provider::COUNT]) -> Store {
        Store {
            rows: accounts.iter().map(Store::row_of).collect(),
            current,
            rules: BTreeMap::new(),
        }
    }

    /// Saved rules currently tracked in the shadow store.
    pub fn rules(&self) -> &BTreeMap<RuleId, Rule> {
        &self.rules
    }

    /// The row the store keeps of `account`, as the pool hands it over.
    fn row_of(account: &Account) -> Row {
        Row {
            id: account.id(),
            provider: account.provider(),
            auth_kind: account.auth_kind(),
            name: account.name().clone(),
            plan: account.plan().clone(),
            disabled: account.disabled(),
            cordoned_at: account.cordoned_at(),
            quota: account.quota().clone(),
            health: account.health().clone(),
            entitlement: account.entitlement().cloned(),
            billing_until: account.billing_until(),
            credits: account.credits().to_vec(),
            model_denials: account.model_denials().to_vec(),
        }
    }

    fn row(&mut self, account: AccountId) -> Result<&mut Row, String> {
        self.rows
            .iter_mut()
            .find(|row| row.id == account)
            .ok_or_else(|| format!("a record for account {account}, which the store has not"))
    }

    /// Writes `record`, or says why a store could not.
    pub fn write(&mut self, record: &Record) -> Result<(), String> {
        match record {
            Record::Added(new) => return self.add(new),
            Record::Removed(account) => {
                self.row(*account)?;
                self.rows.retain(|row| row.id != *account);
            }
            Record::Renamed { account, name } => self.row(*account)?.name = name.clone(),
            Record::Disabled { account, disabled } => self.row(*account)?.disabled = *disabled,
            Record::Cordoned { account, since } => self.row(*account)?.cordoned_at = *since,
            Record::Plan { account, plan } => self.row(*account)?.plan = plan.clone(),
            Record::SubscriptionLost { account, .. } => {
                self.row(*account)?;
            }
            Record::Quota { account, quota } => self.row(*account)?.quota = quota.clone(),
            Record::Rests {
                account,
                health,
                entitlement,
                billing_until,
                credits,
                model_denials,
            } => {
                let row = self.row(*account)?;
                row.health = health.clone();
                row.entitlement = entitlement.clone();
                row.billing_until = *billing_until;
                row.credits = credits.clone();
                row.model_denials = model_denials.clone();
            }
            Record::Current { provider, current } => self.current[provider.index()] = *current,
            Record::RuleSaved(rule) => {
                self.rules.insert(rule.id.clone(), rule.clone());
            }
            Record::RuleRemoved { id, .. } => {
                self.rules.remove(id);
            }
        }
        Ok(())
    }

    fn add(&mut self, new: &NewAccount) -> Result<(), String> {
        if self.rows.iter().any(|row| row.id == new.id()) {
            return Err(format!("account {} added twice", new.id()));
        }
        self.rows.push(Row {
            id: new.id(),
            provider: new.provider(),
            auth_kind: new.auth_kind(),
            name: new.name().clone(),
            plan: new.plan().clone(),
            disabled: false,
            cordoned_at: None,
            quota: Quota::default(),
            health: Health::Ok,
            entitlement: None,
            billing_until: None,
            credits: Vec::new(),
            model_denials: Vec::new(),
        });
        Ok(())
    }

    fn restore_accounts(&self, own: impl Fn(&AccountName) -> AccountSettings) -> Vec<Account> {
        self.rows
            .iter()
            .map(|row| {
                let new = NewAccount::new(
                    row.id,
                    row.provider,
                    row.name.clone(),
                    own(&row.name),
                    row.plan.clone(),
                )
                .with_auth_kind(row.auth_kind);
                let saved = Saved::new(
                    row.quota.clone(),
                    row.health.clone(),
                    row.entitlement.clone(),
                    row.billing_until,
                    row.credits.iter().map(rebuilt_hold).collect(),
                )
                .with_cordoned_at(row.cordoned_at)
                .with_model_denials(row.model_denials.clone());
                Account::restore(new, row.disabled, saved)
            })
            .collect()
    }

    fn restored(&self) -> [Restored; Provider::COUNT] {
        std::array::from_fn(|i| Restored::new(self.current[i]))
    }

    /// The pool a restart builds from what is kept, with each account's
    /// settings from `own`, through `Pool::new`.
    pub fn rebuild(
        &self,
        settings: Settings,
        own: impl Fn(&AccountName) -> AccountSettings,
        now: Time,
    ) -> Pool {
        Pool::new(settings, self.restore_accounts(own), self.restored(), now)
            .unwrap()
            .0
    }

    /// Like [`Store::rebuild`], restoring saved rules and `known_models` via
    /// `Pool::new_with_rules`.
    pub fn rebuild_with_rules(
        &self,
        settings: Settings,
        own: impl Fn(&AccountName) -> AccountSettings,
        known_models: Vec<ModelId>,
        now: Time,
    ) -> Pool {
        let saved_rules: Vec<Rule> = self.rules.values().cloned().collect();
        Pool::new_with_rules(
            settings,
            self.restore_accounts(own),
            self.restored(),
            saved_rules,
            Default::default(),
            known_models,
            now,
        )
        .unwrap()
        .0
    }
}

/// A hold as the store rebuilds it from its row.
fn rebuilt_hold(hold: &CreditsHold) -> CreditsHold {
    let model = Model::new(hold.model().clone(), hold.key().family());
    let count = NonZeroU32::new(hold.count()).unwrap();
    CreditsHold::new(
        &model,
        hold.reason(),
        hold.detail().cloned(),
        hold.since(),
        count,
        hold.until(),
        hold.order(),
    )
}

/// The config file's accounts: each one's priority and thresholds, by name.
/// An account it does not list has the defaults.
#[derive(Debug, Clone, Default)]
struct File(HashMap<AccountName, AccountSettings>);

impl File {
    fn of(&self, name: &AccountName) -> AccountSettings {
        self.0.get(name).cloned().unwrap_or_default()
    }
}

/// One sequence in progress.
struct Sequence {
    extreme: bool,
    pool: Pool,
    now: Time,
    step: usize,
    slots: Vec<Option<Open>>,
    next_account: u64,
    /// Slots given out and not yet given back, by account.
    open_go: HashMap<AccountId, u32>,
    /// Requests open on each conversation.
    open_keys: HashMap<ConversationKey, u32>,
    messages: Vec<MessageId>,
    store: Store,
    file: File,
    last_recheck: Option<Time>,
    faults: Vec<Fault>,
    reach: Reach,
    trace: Option<Vec<String>>,
}

impl Sequence {
    /// A pool of one to six accounts from random saved state, started at a
    /// moment that `extreme` may put near an end of time.
    fn start(rng: &mut Seeded, extreme: bool, traced: bool) -> Sequence {
        let starts = [
            NOW,
            NOW,
            Time::from_millis(0),
            plus(Time::from_millis(i64::MAX), -2 * 86_400_000),
        ];
        let now = if extreme { rng.pick(&starts) } else { NOW };
        let count = 1 + rng.below(6);
        let settings = random_settings(rng, extreme);
        let mut file = File::default();
        let mut order = 0;
        let mut accounts = Vec::new();
        for number in 1..=count {
            let name = AccountName::new(&format!("acct-{number}")).unwrap();
            let own = random_account_settings(rng);
            file.0.insert(name.clone(), own.clone());
            let new = NewAccount::new(id(number), P, name, own, Plan::default());
            let saved = random_saved(rng, now, extreme, &mut order);
            accounts.push(Account::restore(new, rng.chance(8), saved));
        }
        let restored = match rng.below(6) {
            0 => Current::Auto(id(1 + rng.below(count))),
            1 => Current::Chosen(id(1 + rng.below(count))),
            2 => Current::Auto(id(99)),
            _ => Current::None,
        };
        let store = Store::new(&accounts, [restored, Current::None]);
        let (pool, changes) = Pool::new(
            settings,
            accounts,
            [Restored::new(restored), Restored::default()],
            now,
        )
        .unwrap();
        let mut sequence = Sequence {
            extreme,
            pool,
            now,
            step: 0,
            slots: (0..SLOTS).map(|_| None).collect(),
            next_account: count + 1,
            open_go: HashMap::new(),
            open_keys: HashMap::new(),
            messages: Vec::new(),
            store,
            file,
            last_recheck: None,
            faults: Vec::new(),
            reach: Reach::new(),
            trace: traced.then(Vec::new),
        };
        sequence.absorb(restored, &changes);
        sequence
    }

    fn fault(&mut self, property: &'static str, detail: String) {
        if self
            .faults
            .iter()
            .filter(|f| f.property == property)
            .count()
            < 3
        {
            let step = self.step;
            self.faults.push(Fault {
                property,
                step,
                detail,
            });
        }
    }

    fn count(&mut self, state: &'static str) {
        *self.reach.entry(state).or_default() += 1;
    }

    fn note(&mut self, what: impl FnOnce() -> String) {
        if let Some(trace) = &mut self.trace {
            trace.push(what());
        }
    }

    /// Whether the clock is so near the end of time that a moment after it
    /// saturates to it.
    fn at_the_end_of_time(&self) -> bool {
        self.now.as_millis() > i64::MAX - 86_400_000
    }

    /// One step.
    fn op(&mut self, rng: &mut Seeded, own: &mut Seeded) {
        let slot = usize::try_from(rng.below(SLOTS as u64)).unwrap();
        match rng.below(100) {
            0..=64 => self.request_step(slot, own),
            65..=68 => self.abandon(slot),
            69..=78 => self.command(own),
            79..=94 => self.tick(own),
            _ => self.bare_advance(own),
        }
    }

    /// The clock moves on.
    fn tick(&mut self, rng: &mut Seeded) {
        let mut steps: Vec<i64> = vec![
            0,
            0,
            1,
            1,
            10,
            250,
            250,
            1000,
            2000,
            5000,
            15_000,
            30_000,
            60_000,
            60_000,
            61_000,
            300_000,
            1_800_000,
            3_600_000,
            18_000_000,
            86_400_000,
            691_200_000,
        ];
        if self.extreme {
            steps.extend([i64::MAX, i64::MAX / 4, 1 << 40]);
        }
        self.now = plus(self.now, rng.pick(&steps));
    }

    /// Saves the records of `changes`, and checks that a `Record::Current`
    /// comes exactly when the current account changed from `before`.
    fn absorb(&mut self, before: Current, changes: &Changes) {
        let after = self.pool.current(P);
        let emitted: Vec<Current> = changes
            .records
            .iter()
            .filter_map(|record| match record {
                Record::Current { current, .. } => Some(*current),
                Record::Added(_)
                | Record::Removed(_)
                | Record::Renamed { .. }
                | Record::Disabled { .. }
                | Record::Cordoned { .. }
                | Record::Plan { .. }
                | Record::SubscriptionLost { .. }
                | Record::Quota { .. }
                | Record::Rests { .. }
                | Record::RuleSaved(_)
                | Record::RuleRemoved { .. } => None,
            })
            .collect();
        let consistent = match emitted.last() {
            Some(last) => emitted.len() == 1 && *last == after && before != after,
            None => before == after,
        };
        if !consistent {
            let detail = format!("{before:?} -> {after:?}, records {emitted:?}");
            self.fault("rebuild", detail);
        }
        self.keep(&changes.records);
    }

    fn keep(&mut self, records: &[Record]) {
        for record in records {
            if let Err(why) = self.store.write(record) {
                self.fault("rebuild", why);
            }
        }
    }

    /// A new request in `slot`, opened on a conversation more often than
    /// not.
    fn open(&mut self, rng: &mut Seeded) -> Open {
        let model = random_model(rng);
        let advisor = rng.chance(25).then(|| random_model(rng)).flatten();
        let mut request = Request {
            provider: P,
            model,
            advisor,
            conversation: None,
            launch: None,
            profile: None,
            role: tug_domain::Role::Main,
            completion: rng.chance(85),
        };
        if rng.chance(60) {
            request.conversation = Some(self.open_conversation(rng));
        }
        Open {
            request,
            attempt: Attempt::new(self.pool.settings()),
            stage: Stage::Decide { not_before: None },
        }
    }

    fn open_conversation(&mut self, rng: &mut Seeded) -> ConversationKey {
        let session = SessionId::try_from(format!("s{}", rng.below(3)).as_str()).unwrap();
        let thread = match rng.below(6) {
            0 => Thread::Create,
            1 if !self.messages.is_empty() => Thread::Continue(rng.pick(&self.messages)),
            2 => Thread::Continue(MessageId::try_from("msg-unknown").unwrap()),
            _ => Thread::None,
        };
        let digest = rng.chance(60).then(|| {
            let digest = format!("{:022}", rng.below(3));
            ConversationDigest::try_from(digest.as_str()).unwrap()
        });
        let key = open(&mut self.pool, &session, &thread, digest, self.now);
        *self.open_keys.entry(key.clone()).or_insert(0) += 1;
        key
    }

    /// A request has ended, however it ended.
    fn finish(&mut self, open: Open) {
        if let Some(key) = &open.request.conversation {
            close(&mut self.pool, key, self.now);
            match self.open_keys.get_mut(key) {
                Some(open) if *open > 0 => *open -= 1,
                Some(_) | None => self.fault("slots", format!("{key:?} closed twice")),
            }
        }
    }

    /// Whether a request told to wait until `until` is woken now: the
    /// clock is past it, or moves to it, or `early` lets a change to the
    /// pool wake it first.
    fn wake(&mut self, rng: &mut Seeded, until: Time, early: bool) -> Option<bool> {
        if self.now >= until {
            return Some(false);
        }
        if rng.chance(50) {
            self.now = until;
            return Some(false);
        }
        (early && rng.chance(40)).then_some(true)
    }

    fn request_step(&mut self, slot: usize, rng: &mut Seeded) {
        let Some(open) = self.slots[slot].take() else {
            self.slots[slot] = Some(self.open(rng));
            return;
        };
        self.slots[slot] = self.go_on(open, rng);
    }

    /// The next step of `open`, which is `None` once the request has ended.
    fn go_on(&mut self, mut open: Open, rng: &mut Seeded) -> Option<Open> {
        match std::mem::replace(&mut open.stage, Stage::Decide { not_before: None }) {
            Stage::Decide { not_before } => match not_before {
                Some(at) if self.wake(rng, at, false).is_none() => {
                    open.stage = Stage::Decide { not_before };
                    Some(open)
                }
                Some(_) | None => self.decide(open, None),
            },
            Stage::Waiting { until, kind } => {
                let early = kind == WaitKind::Hold;
                match self.wake(rng, until, early) {
                    Some(early) => self.decide(open, Some(early)),
                    None => {
                        open.stage = Stage::Waiting { until, kind };
                        Some(open)
                    }
                }
            }
            Stage::Chosen { account } => self.token(open, account, rng),
            Stage::AdmitWait { account, until } => match self.wake(rng, until, true) {
                Some(_) => self.admit(open, account),
                None => {
                    open.stage = Stage::AdmitWait { account, until };
                    Some(open)
                }
            },
            Stage::Out { sent } => self.head(open, sent, rng),
            Stage::Relayed { receipt } => self.complete(open, receipt),
        }
    }

    /// The token step: now and then the account's token cannot be renewed.
    fn token(&mut self, open: Open, account: AccountId, rng: &mut Seeded) -> Option<Open> {
        if rng.chance(8) {
            let cause = random_not_renewed(rng, self.now);
            let outcome = Outcome::NotRenewed { account, cause };
            return self.learn(open, outcome, false, rng);
        }
        self.admit(open, account)
    }

    /// `decide`, and every property of its answer. `woken` says whether the
    /// request waited, and whether a change woke it before its time.
    fn decide(&mut self, mut open: Open, woken: Option<bool>) -> Option<Open> {
        self.count_before_decide(woken);
        let before = self.pool.current(P);
        let (decision, changes) =
            decide(&mut self.pool, &open.request, &mut open.attempt, self.now);
        self.note(|| format!("decide {decision:?} {changes:?}"));
        self.absorb(before, &changes);
        self.check_decision(&open, &decision, &changes, before);
        match decision.answer {
            Answer::Serve(serve) => {
                open.stage = Stage::Chosen {
                    account: serve.account,
                };
                Some(open)
            }
            Answer::Wait { until, kind } => {
                self.count(match kind {
                    WaitKind::Hold => "a hold",
                    WaitKind::Inline => "an inline wait",
                });
                self.check_ahead("a wait of decide", until);
                open.stage = Stage::Waiting { until, kind };
                Some(open)
            }
            Answer::Refuse(reply) => {
                self.answered(&reply);
                self.finish(open);
                None
            }
        }
    }

    fn count_before_decide(&mut self, woken: Option<bool>) {
        match woken {
            Some(true) => self.count("a request woken before its wait ended"),
            Some(false) => self.count("a request woken from a wait"),
            None => {}
        }
        let now = self.now;
        let resting = self.pool.accounts().iter().any(
            |account| matches!(account.health(), Health::Resting { until, .. } if *until > now),
        );
        if resting {
            self.count("a choice beside a live rest");
        }
    }

    /// A wait must end ahead of the moment it was given, or a request told
    /// to wait would ask again at once, for ever.
    fn check_ahead(&mut self, what: &str, until: Time) {
        if until <= self.now && !self.at_the_end_of_time() {
            let detail = format!("{what} at {:?} ends at {until:?}", self.now);
            self.fault("waits", detail);
        }
    }

    fn answered(&mut self, reply: &Reply) {
        // The sentence is built for every answer, so none can panic.
        let _ = reply.to_string();
        self.count(match reply {
            Reply::Exhausted(_) => "the pool's 429",
            Reply::Billing => "the pool's 402",
            Reply::ModelUnsupported { .. } => "a model-unsupported 400",
            Reply::Refused { .. } => "the pool's 502",
            Reply::KeptCreditsRefusal => "a kept usage-credits refusal",
            Reply::Unrenewed { .. } => "the pool's 503",
            Reply::RateLimited { .. } => "a 429 with retry-after",
            Reply::BareRateLimit { .. } => "a bare 429",
            Reply::UpstreamFailed => "an upstream failure",
            Reply::ModelBlocked { .. } => "a blocked model",
            Reply::ModelHeld { .. } => "a model hold",
            Reply::Reserved { .. } => "an exclusive reservation",
            Reply::RuleUnavailable { .. } => "an unavailable rule",
            Reply::PinnedAccountGone { .. } => "a removed pinned account",
            Reply::PinnedWrongProvider { .. } => "a wrong-provider pinned account",
            Reply::PinnedAccountError { .. } => "an errored pinned account",
        });
    }

    fn check_decision(
        &mut self,
        open: &Open,
        decision: &Decision,
        changes: &Changes,
        before: Current,
    ) {
        let served = match &decision.answer {
            Answer::Serve(serve) => Some(*serve),
            Answer::Wait { .. } | Answer::Refuse(_) => None,
        };
        self.check_names(decision, served.map(|serve| serve.account));
        let recheck_sent = changes
            .events
            .iter()
            .any(|event| matches!(event, Event::RecheckSent { .. }));
        if recheck_sent {
            self.last_recheck = Some(self.now);
        }
        let Some(serve) = served else {
            let throttled = self
                .last_recheck
                .is_some_and(|at| self.now < at + RECHECK_EVERY);
            if throttled {
                self.count("no account while the recheck is throttled");
            }
            return;
        };
        self.count_how(serve.how, changes);
        self.check_moves(serve.how, before);
        self.check_served(open, serve.account, serve.how);
    }

    /// A decision names accounts of the pool alone: the one it serves, and
    /// every other account of the provider once.
    fn check_names(&mut self, decision: &Decision, served: Option<AccountId>) {
        let mut expected: Vec<AccountId> = self
            .pool
            .accounts()
            .iter()
            .filter(|account| account.provider() == P)
            .map(Account::id)
            .filter(|account| Some(*account) != served)
            .collect();
        let mut named: Vec<AccountId> = decision.passed_over.iter().map(|p| p.account).collect();
        expected.sort();
        named.sort();
        let gone = served.is_some_and(|account| self.pool.account(account).is_none());
        if gone || expected != named {
            let detail = format!("served {served:?}, passed over {named:?}, pool {expected:?}");
            self.fault("removed", detail);
        }
    }

    fn count_how(&mut self, how: How, changes: &Changes) {
        self.count(match how {
            How::Current => "served on the current account",
            How::Moved => "served on a move",
            How::Diverted => "a diversion",
            How::Recheck => "a recheck",
            How::Detour => "a detour",
            How::SameAccount => "a bare 429's resend on its account",
            How::CreditsRecheck => "a usage-credits recheck",
            How::Pinned => "served on a pinned account",
            How::Reserved => "served on a reserved account",
            How::Overflow => "served on an overflow account",
            How::CordonedKeep => "kept on a cordoned account",
            How::ExtraUsage => "served via extra-usage fallback",
            How::Distributed => "served by session distribution",
            How::Draining => "kept on draining session pin",
            How::Untagged => "served by untagged round-robin",
            How::Reclaimed => "reclaimed to expiring account",
            How::Rollover => "moved off rolled-over weekly window",
        });
        let announced = changes
            .events
            .iter()
            .any(|event| matches!(event, Event::Diverted { .. }));
        if how == How::Diverted && !announced {
            self.count("a diversion read from the memory");
        }
    }

    /// A detour, a bare 429's resend and a usage-credits recheck never move
    /// the pool.
    fn check_moves(&mut self, how: How, before: Current) {
        let stays = matches!(how, How::Detour | How::SameAccount | How::CreditsRecheck);
        let after = self.pool.current(P);
        if stays && before != after {
            self.fault(
                "pool moves",
                format!("{how:?} moved {before:?} to {after:?}"),
            );
        }
    }

    /// The account served was free to serve, by how it was reached.
    fn check_served(&mut self, open: &Open, account: AccountId, how: How) {
        let Some(found) = self.pool.account(account) else {
            return;
        };
        let now = self.now;
        let model = open.request.model.as_ref();
        let blocked = why_not(&self.pool, found, model, None, now);
        let refused = plan_refuses(found, model, how, now);
        let resting = at_rest(found, how, blocked, now);
        if let Some(why) = refused {
            self.fault("plan refuses", why);
        }
        if let Some(why) = resting {
            self.fault("at rest", why);
        }
        let directed = matches!(how, How::Detour | How::SameAccount);
        if !directed && has_tried(&open.attempt, u64::from(account)) {
            self.fault("not tried", format!("{how:?} on {account}, which it tried"));
        }
    }

    /// `admit`, which moves nothing and hands out a slot on the account it
    /// was asked for.
    fn admit(&mut self, mut open: Open, account: AccountId) -> Option<Open> {
        let before = self.pool.current(P);
        let (admitted, changes) = admit(
            &mut self.pool,
            &open.request,
            &mut open.attempt,
            account,
            self.now,
        );
        self.note(|| format!("admit {admitted:?} {changes:?}"));
        self.absorb(before, &changes);
        self.check_still(before, "admit");
        match admitted {
            Admit::Go(sent) => {
                if sent.account() != account || self.pool.account(account).is_none() {
                    self.fault("removed", format!("a slot on {account}: {sent:?}"));
                }
                *self.open_go.entry(account).or_insert(0) += 1;
                open.stage = Stage::Out { sent };
            }
            Admit::Wait { until } => {
                self.check_ahead("a wait of admit", until);
                open.stage = Stage::AdmitWait { account, until };
            }
            Admit::Choose => open.stage = Stage::Decide { not_before: None },
        }
        Some(open)
    }

    fn check_still(&mut self, before: Current, call: &str) {
        let after = self.pool.current(P);
        if before != after {
            self.fault(
                "pool moves",
                format!("{call} moved {before:?} to {after:?}"),
            );
        }
    }

    /// A slot is given back.
    fn give_back(&mut self, sent: &Sent) {
        if let Some(open) = self.open_go.get_mut(&sent.account()) {
            *open = open.saturating_sub(1);
        }
    }

    /// The head of the request's call comes back.
    fn head(&mut self, open: Open, sent: Sent, rng: &mut Seeded) -> Option<Open> {
        let head = random_head(rng, self.now, &open.request, self.extreme);
        self.count_head(&head);
        let whole = matches!(head, Head::Answered { status, .. } if (200..300).contains(&status));
        self.give_back(&sent);
        self.learn(open, Outcome::Head { sent, head }, whole, rng)
    }

    fn count_head(&mut self, head: &Head) {
        if let Head::RateLimited(RateLimit::Bare { .. }) = head {
            self.count("a bare 429");
        }
    }

    /// `learn`, which moves nothing, and what the request does next.
    fn learn(
        &mut self,
        mut open: Open,
        outcome: Outcome,
        whole: bool,
        rng: &mut Seeded,
    ) -> Option<Open> {
        let before = self.pool.current(P);
        let (next, changes) = learn(
            &mut self.pool,
            &open.request,
            &mut open.attempt,
            outcome,
            self.now,
        );
        self.note(|| format!("learn {next:?} {changes:?}"));
        self.absorb(before, &changes);
        self.check_still(before, "learn");
        self.follow(open, next, whole, rng)
    }

    fn follow(
        &mut self,
        mut open: Open,
        next: Next,
        whole: bool,
        rng: &mut Seeded,
    ) -> Option<Open> {
        match next {
            Next::Relay(receipt) => self.relay(open, receipt, whole, rng),
            Next::Choose { after } => {
                if after == Some(Duration::from_secs(2)) {
                    self.count("a bare 429's resend");
                }
                open.stage = Stage::Decide {
                    not_before: after.map(|after| self.now + after),
                };
                Some(open)
            }
            Next::Renew { account } => self.renew(open, account, rng),
            Next::Answer(reply) => {
                self.answered(&reply);
                self.finish(open);
                None
            }
            Next::Done | Next::RelayOnClientCredential | Next::Cut => {
                self.finish(open);
                None
            }
        }
    }

    /// A forced renewal after a 401, which now and then fails.
    fn renew(&mut self, mut open: Open, account: AccountId, rng: &mut Seeded) -> Option<Open> {
        if self.pool.account(account).is_none() {
            self.fault(
                "removed",
                format!("Renew names account {account}, which left"),
            );
        }
        if rng.chance(25) {
            self.count("a forced renewal that failed");
            let cause = random_not_renewed(rng, self.now);
            open.stage = Stage::Decide { not_before: None };
            return self.learn(open, Outcome::NotRenewed { account, cause }, false, rng);
        }
        open.stage = Stage::Decide { not_before: None };
        Some(open)
    }

    /// The reply goes to the client; a thread notes its message, and a whole
    /// 2xx completion is reported most of the time.
    fn relay(
        &mut self,
        mut open: Open,
        receipt: Receipt,
        whole: bool,
        rng: &mut Seeded,
    ) -> Option<Open> {
        if let (Some(key), true) = (&open.request.conversation, rng.chance(40)) {
            let message =
                MessageId::try_from(format!("msg-{}", self.messages.len()).as_str()).unwrap();
            let follows =
                (rng.chance(50) && !self.messages.is_empty()).then(|| rng.pick(&self.messages));
            note_message(
                &mut self.pool,
                key,
                message.clone(),
                follows.as_ref(),
                self.now,
            );
            self.messages.push(message);
        }
        if whole && open.request.completion && rng.chance(80) {
            open.stage = Stage::Relayed { receipt };
            return Some(open);
        }
        self.finish(open);
        None
    }

    fn complete(&mut self, mut open: Open, receipt: Receipt) -> Option<Open> {
        let before = self.pool.current(P);
        let outcome = Outcome::Completed { receipt };
        let (next, changes) = learn(
            &mut self.pool,
            &open.request,
            &mut open.attempt,
            outcome,
            self.now,
        );
        self.note(|| format!("complete {next:?} {changes:?}"));
        self.absorb(before, &changes);
        self.check_still(before, "a completion");
        if next != Next::Done {
            self.fault("pool moves", format!("a completion said {next:?}"));
        }
        self.count("a completion");
        self.finish(open);
        None
    }

    /// The client of `slot` goes away: a request out gives its slot back
    /// with `release`, which never moves the pool, and any other just ends.
    fn abandon(&mut self, slot: usize) {
        let Some(mut open) = self.slots[slot].take() else {
            return;
        };
        if let Stage::Out { sent } =
            std::mem::replace(&mut open.stage, Stage::Decide { not_before: None })
        {
            self.count("a client that left with its request out");
            self.give_back(&sent);
            let before = self.pool.current(P);
            release(&mut self.pool, sent);
            self.check_still(before, "a release");
        } else {
            self.count("a client that left at another stage");
        }
        self.finish(open);
    }

    /// One of the operator's commands, or a reload of the config file.
    fn command(&mut self, rng: &mut Seeded) {
        let ids: Vec<AccountId> = self.pool.accounts().iter().map(Account::id).collect();
        let some = |rng: &mut Seeded| {
            if ids.is_empty() || rng.chance(4) {
                id(999)
            } else {
                rng.pick(&ids)
            }
        };
        let command = match rng.below(100) {
            0..=14 => Command::Switch { account: some(rng) },
            15..=27 => Command::Enable { account: some(rng) },
            28..=39 => Command::Disable { account: some(rng) },
            40..=47 => Command::Rename {
                account: some(rng),
                name: AccountName::new(&format!("name-{}", rng.below(4))).unwrap(),
            },
            48..=56 => Command::Remove { account: some(rng) },
            57..=69 => self.reload(rng),
            70..=84 => self.add(rng, &ids),
            _ => Command::SignedIn {
                account: some(rng),
                plan: random_plan(rng),
            },
        };
        self.run_command(&command);
    }

    /// The file is edited, an entry changed or dropped here and there, and
    /// read again.
    fn reload(&mut self, rng: &mut Seeded) -> Command {
        let names: Vec<AccountName> = self
            .pool
            .accounts()
            .iter()
            .map(|a| a.name().clone())
            .collect();
        for name in names {
            match rng.below(100) {
                0..=29 => {
                    self.file.0.insert(name, random_account_settings(rng));
                }
                30..=44 => {
                    self.file.0.remove(&name);
                }
                _ => {}
            }
        }
        let settings = random_settings(rng, self.extreme);
        let file = &self.file;
        Command::Reload(Reload::new(&self.pool, settings, |name| file.of(name)))
    }

    /// A new account, with the config file's settings for its name. Now and
    /// then it takes an ID or a name the pool has.
    fn add(&mut self, rng: &mut Seeded, ids: &[AccountId]) -> Command {
        let number = if rng.chance(5) && !ids.is_empty() {
            u64::from(rng.pick(ids))
        } else {
            self.next_account
        };
        self.next_account += 1;
        let name = if rng.chance(5) {
            AccountName::new("acct-1").unwrap()
        } else {
            AccountName::new(&format!("acct-{number}")).unwrap()
        };
        let own = random_account_settings(rng);
        if !self
            .pool
            .accounts()
            .iter()
            .any(|account| *account.name() == name)
        {
            self.file.0.insert(name.clone(), own);
        }
        let new = NewAccount::new(
            id(number),
            P,
            name.clone(),
            self.file.of(&name),
            Plan::default(),
        );
        Command::Add(new)
    }

    /// `prepare`, the acknowledged records saved, then `apply`: a command
    /// either changes the pool after its records, or is refused by both and
    /// changes nothing.
    fn run_command(&mut self, command: &Command) {
        let copy = self.pool.clone();
        match prepare(&self.pool, command) {
            Err(refused) => {
                let applied = apply(&mut self.pool, command, self.now);
                if applied.is_ok() || self.pool != copy {
                    let detail =
                        format!("{command:?} refused by prepare ({refused}), not by apply");
                    self.fault("commands", detail);
                }
            }
            Ok(acknowledged) => {
                self.keep(&acknowledged);
                let before = self.pool.current(P);
                match apply(&mut self.pool, command, self.now) {
                    Ok(changes) => {
                        self.note(|| format!("apply {command:?} {changes:?}"));
                        self.after_command(command, &copy);
                        self.absorb(before, &changes);
                    }
                    Err(error) => {
                        self.fault("commands", format!("{command:?} refused by apply: {error}"))
                    }
                }
                self.compare_with_the_store();
            }
        }
    }

    /// What a command that went through changes outside the pool, as the core
    /// edits the config file: a renamed account keeps its entry under its new
    /// name, and a removed one loses its entry and takes its slots with it.
    fn after_command(&mut self, command: &Command, before: &Pool) {
        let name_before =
            |account: &AccountId| before.account(*account).map(|found| found.name().clone());
        match command {
            Command::Rename { account, name } => {
                self.count("a rename");
                let moved = name_before(account).and_then(|old| self.file.0.remove(&old));
                self.file.0.remove(name);
                if let Some(settings) = moved {
                    self.file.0.insert(name.clone(), settings);
                }
            }
            Command::Remove { account } => {
                if let Some(old) = name_before(account) {
                    self.file.0.remove(&old);
                }
                if self.open_go.remove(account).is_some_and(|open| open > 0) {
                    self.count("a removal with a request out");
                }
            }
            Command::Reload(_) => self.count("a reload"),
            Command::Switch { .. }
            | Command::Enable { .. }
            | Command::Disable { .. }
            | Command::Cordon { .. }
            | Command::Uncordon { .. }
            | Command::Release { .. }
            | Command::Add(_)
            | Command::SignedIn { .. }
            | Command::CredentialReplaced { .. }
            | Command::AddRule(_)
            | Command::RemoveRule { .. }
            | Command::Unpin { .. }
            | Command::Unreserve { .. }
            | Command::ClearModelHold { .. }
            | Command::LaunchStarted { .. }
            | Command::LaunchEnded { .. }
            | Command::SessionEnded { .. } => {}
        }
    }

    /// `advance` alone, as the idle tick runs it, and then the views, as the
    /// status reply reads them.
    fn bare_advance(&mut self, rng: &mut Seeded) {
        let before = self.pool.current(P);
        let changes = advance(&mut self.pool, self.now);
        self.note(|| format!("advance {changes:?}"));
        self.absorb(before, &changes);
        self.check_still(before, "advance");
        let again = advance(&mut self.pool, self.now);
        if again != Changes::default() {
            self.fault(
                "advance",
                format!("a second advance at the same time: {again:?}"),
            );
        }
        self.check_monotone(rng);
        self.check_views(rng);
        self.check_next_for(rng);
    }

    /// `advance` to one moment and then a later one leaves the accounts and
    /// the standings as `advance` to the later one alone does.
    fn check_monotone(&mut self, rng: &mut Seeded) {
        let early = self.now + rng.length(2 * HOUR);
        let late = early + rng.length(2 * HOUR);
        let mut stepped = self.pool.clone();
        let _ = advance(&mut stepped, early);
        let _ = advance(&mut stepped, late);
        let mut once = self.pool.clone();
        let _ = advance(&mut once, late);
        let same = stepped.accounts() == once.accounts() && stepped.standing(P) == once.standing(P);
        if !same {
            self.fault(
                "advance",
                format!("advance to {early:?} then {late:?} differs from {late:?} alone"),
            );
        }
    }

    fn random_request(rng: &mut Seeded) -> Request {
        Request {
            provider: P,
            model: random_model(rng),
            advisor: rng.chance(25).then(|| random_model(rng)).flatten(),
            conversation: None,
            launch: None,
            profile: None,
            role: tug_domain::Role::Main,
            completion: true,
        }
    }

    /// The views read the pool and change nothing.
    fn check_views(&mut self, rng: &mut Seeded) {
        let request = Sequence::random_request(rng);
        let fresh = Attempt::new(self.pool.settings());
        let copy = self.pool.clone();
        let _ = next_for(&self.pool, &request, self.now);
        for account in self.pool.accounts() {
            let _ = eligibility(&self.pool, account, self.now);
            let _ = why_not(
                &self.pool,
                account,
                request.model.as_ref(),
                request.advisor.as_ref(),
                self.now,
            );
            let _ = has_detour(&self.pool, &request, &fresh, account.id(), self.now);
        }
        if self.pool != copy {
            self.fault("views", "a view changed the pool".to_owned());
        }
    }

    /// The view of where a first attempt goes names the account `decide`
    /// then serves, and nobody when it serves nobody, whenever no recheck is
    /// involved.
    fn check_next_for(&mut self, rng: &mut Seeded) {
        let request = Sequence::random_request(rng);
        let preview = next_for(&self.pool, &request, self.now);
        let mut copy = self.pool.clone();
        let mut fresh = Attempt::new(copy.settings());
        let (decision, _) = decide(&mut copy, &request, &mut fresh, self.now);
        let found = match decision.answer {
            Answer::Serve(serve) => match serve.how {
                How::Recheck | How::CreditsRecheck => return,
                How::Current
                | How::Moved
                | How::Diverted
                | How::Detour
                | How::SameAccount
                | How::Pinned
                | How::Reserved
                | How::Overflow
                | How::CordonedKeep
                | How::ExtraUsage
                | How::Distributed
                | How::Draining
                | How::Untagged
                | How::Reclaimed
                | How::Rollover => Some(serve.account),
            },
            Answer::Wait { .. } | Answer::Refuse(_) => None,
        };
        self.count("a view compared with decide");
        if preview != found {
            self.fault(
                "next for",
                format!("next_for {preview:?}, decide {:?}", decision.answer),
            );
        }
    }

    /// After each step: every slot and every open conversation is counted
    /// where the pool counts it, the current account is one of the pool's,
    /// and no account holds more than 32 usage-credits holds.
    fn after_each_step(&mut self) {
        let mut wrong = Vec::new();
        for account in self.pool.accounts() {
            let open = self.open_go.get(&account.id()).copied().unwrap_or(0);
            if account.pace().waiting() != open {
                wrong.push(format!(
                    "{} waits on {} with {open} out",
                    account.id(),
                    account.pace().waiting()
                ));
            }
        }
        for (session, conversation) in self.pool.conversations().iter() {
            let key = ConversationKey::new(session.clone(), conversation.digest());
            let open = self.open_keys.get(&key).copied().unwrap_or(0);
            if conversation.in_flight() != open {
                wrong.push(format!(
                    "{key:?} in flight {} with {open} open",
                    conversation.in_flight()
                ));
            }
        }
        for (key, open) in &self.open_keys {
            if *open > 0 && self.pool.conversations().get(key).is_none() {
                wrong.push(format!("{key:?} forgotten with {open} open"));
            }
        }
        for detail in wrong {
            self.fault("slots", detail);
        }
        self.check_pool_shape();
    }

    fn check_pool_shape(&mut self) {
        let current = self.pool.current(P);
        let named = match current {
            Current::None => None,
            Current::Auto(account) | Current::Chosen(account) => Some(account),
        };
        if named.is_some_and(|account| self.pool.account(account).is_none()) {
            self.fault(
                "removed",
                format!("the current account {current:?} left the pool"),
            );
        }
        if self
            .pool
            .accounts()
            .iter()
            .any(|account| account.credits().len() > 32)
        {
            self.fault("rebuild", "an account holds more than 32 holds".to_owned());
        }
    }

    /// Every request ends, as the core ends one when its client leaves, and
    /// then nothing is left out or open.
    fn drain(&mut self) {
        for slot in 0..SLOTS {
            self.abandon(slot);
        }
        let waiting: Vec<_> = self
            .pool
            .accounts()
            .iter()
            .filter(|account| account.pace().waiting() != 0)
            .map(|account| account.id())
            .collect();
        let in_flight = self
            .pool
            .conversations()
            .iter()
            .filter(|(_, conversation)| conversation.in_flight() != 0)
            .count();
        if !waiting.is_empty() || in_flight != 0 {
            let detail =
                format!("left waiting on {waiting:?}, {in_flight} conversations in flight");
            self.fault("slots", detail);
        }
    }

    /// The pool a restart builds from the store's records and the config
    /// file equals the live one, in everything the store keeps and the file
    /// owns.
    fn compare_with_the_store(&mut self) {
        let now = self.now;
        let mut live = self.pool.clone();
        let _ = advance(&mut live, now);
        let file = &self.file;
        let rebuilt = self
            .store
            .rebuild(*self.pool.settings(), |name| file.of(name), now);
        self.count("a restart compared");
        for difference in compare_pools(&live, &rebuilt, now, false) {
            self.fault("rebuild", difference);
        }
    }
}

/// Where `rebuilt` differs from `live` in what the store keeps and the file
/// owns. A restart cuts a usage-credits hold to one hold of its reason from the
/// start restores one: a hold whose reason changed from a day's to an hour's
/// keeps the day in a live pool and comes back as the hour.
///
/// When `strict_current` is `false`, `Current::None` (or a removed current
/// account) is allowed to re-rank on restart; when `true`, every provider's
/// current selection must match verbatim.
pub fn compare_pools(live: &Pool, rebuilt: &Pool, now: Time, strict_current: bool) -> Vec<String> {
    let ids = |pool: &Pool| pool.accounts().iter().map(Account::id).collect::<Vec<_>>();
    if ids(live) != ids(rebuilt) {
        return vec![format!(
            "accounts {:?} came back as {:?}",
            ids(live),
            ids(rebuilt)
        )];
    }
    let mut found = Vec::new();
    for (a, b) in live.accounts().iter().zip(rebuilt.accounts()) {
        let kept = (
            a.provider(),
            a.auth_kind(),
            a.name(),
            a.priority(),
            a.thresholds(),
            a.disabled(),
            a.cordoned_at(),
            a.plan(),
            a.quota(),
            a.health(),
            a.entitlement(),
            a.billing_until(),
        );
        let back = (
            b.provider(),
            b.auth_kind(),
            b.name(),
            b.priority(),
            b.thresholds(),
            b.disabled(),
            b.cordoned_at(),
            b.plan(),
            b.quota(),
            b.health(),
            b.entitlement(),
            b.billing_until(),
        );
        if kept != back {
            found.push(format!(
                "account {}: live {kept:?}, rebuilt {back:?}",
                a.id()
            ));
        }
        let holds = |account: &Account, cut: bool| {
            account
                .credits()
                .iter()
                .map(|hold| held(hold, cut, now))
                .collect::<Vec<_>>()
        };
        if holds(a, true) != holds(b, false) {
            found.push(format!(
                "account {} holds: live {:?}, rebuilt {:?}",
                a.id(),
                holds(a, true),
                holds(b, false)
            ));
        }
    }
    for provider in Provider::ALL {
        let current = live.current(provider);
        let names_one = match current {
            Current::None => false,
            Current::Auto(account) | Current::Chosen(account) => live.account(account).is_some(),
        };
        if (strict_current || names_one) && current != rebuilt.current(provider) {
            found.push(format!(
                "{provider:?} current {current:?} came back as {:?}",
                rebuilt.current(provider)
            ));
        }
    }
    compare_rules(live, rebuilt, &mut found);
    found
}

fn compare_rules(live: &Pool, rebuilt: &Pool, diffs: &mut Vec<String>) {
    let mut live_rules: Vec<_> = live.rules().all().cloned().collect();
    let mut rebuilt_rules: Vec<_> = rebuilt.rules().all().cloned().collect();
    live_rules.sort_by(|a, b| a.id.cmp(&b.id));
    rebuilt_rules.sort_by(|a, b| a.id.cmp(&b.id));
    if live_rules.len() != rebuilt_rules.len() {
        diffs.push(format!(
            "rules count mismatch: {} live vs {} rebuilt",
            live_rules.len(),
            rebuilt_rules.len()
        ));
        return;
    }
    for (mut a, mut b) in live_rules.into_iter().zip(rebuilt_rules) {
        let live_seen = a.last_seen_at;
        let rebuilt_seen = b.last_seen_at;
        // `touch_holder` persists `last_seen_at` once per 60 s bucket, so
        // live and rebuilt timestamps must stay within the same 60 s bucket.
        let live_bucket = live_seen.as_millis().div_euclid(60_000);
        let rebuilt_bucket = rebuilt_seen.as_millis().div_euclid(60_000);
        if live_seen < rebuilt_seen || live_bucket != rebuilt_bucket {
            diffs.push(format!(
                "rule {} last_seen_at drifted across 60s bucket: live {live_seen:?}, rebuilt {rebuilt_seen:?}",
                a.id
            ));
        }
        a.last_seen_at = Time::from_millis(0);
        b.last_seen_at = Time::from_millis(0);
        if a != b {
            diffs.push(format!("rule {} mismatch: {a:?} != {b:?}", a.id));
        }
    }
}

/// What a hold keeps, with its end cut as a restart cuts it when `cut`.
fn held(
    hold: &CreditsHold,
    cut: bool,
    now: Time,
) -> (
    CreditsKey,
    String,
    CreditsReason,
    Time,
    u32,
    Option<Time>,
    u64,
) {
    let longest = match hold.reason() {
        CreditsReason::NotInPlan => now + DAY,
        CreditsReason::AllowanceSpent => now + HOUR,
    };
    let until = if cut {
        hold.until().map(|until| until.min(longest))
    } else {
        hold.until()
    };
    (
        hold.key().clone(),
        format!("{}|{:?}", hold.model(), hold.detail()),
        hold.reason(),
        hold.since(),
        hold.count(),
        until,
        hold.order(),
    )
}

/// Why serving `account` with `how` breaks "no account is chosen for a
/// model its plan refuses": a choice that is no usage-credits recheck and
/// no directed resend never lands on an account holding the model's family.
fn plan_refuses(account: &Account, model: Option<&Model>, how: How, now: Time) -> Option<String> {
    let model = model?;
    let checked = match how {
        How::Current
        | How::Moved
        | How::Diverted
        | How::Recheck
        | How::Overflow
        | How::ExtraUsage
        | How::Distributed
        | How::Draining
        | How::Untagged
        | How::Reclaimed
        | How::Rollover => true,
        How::Detour
        | How::SameAccount
        | How::CreditsRecheck
        | How::Pinned
        | How::Reserved
        | How::CordonedKeep => false,
    };
    let key = CreditsKey::for_model(model);
    let holds = account
        .credits()
        .iter()
        .any(|hold| *hold.key() == key && hold.until().is_some_and(|until| until > now));
    (checked && holds).then(|| format!("{how:?} on {} holds {key:?}", account.id()))
}

/// Why serving `account` with `how` breaks "an account at rest is never chosen
/// before its rest ends". The current account and a diversion can serve the
/// model. A move can too, but for the last-resort pass, which serves an account
/// blocked by a reading or the verdict once a reset it waited for has passed:
/// Tug's behavior carried over. The recheck goes only to an account that is
/// enabled, not in error, in no cooldown, and past its rest's floor.
fn at_rest(account: &Account, how: How, blocked: Option<Reason>, now: Time) -> Option<String> {
    let fine = match how {
        How::Current
        | How::Diverted
        | How::Overflow
        | How::Reserved
        | How::Distributed
        | How::Draining
        | How::Untagged
        | How::Reclaimed
        | How::Rollover => blocked.is_none(),
        How::Moved => blocked.is_none_or(|reason| revived(account, reason, now)),
        How::Recheck => rechecked(account, now),
        How::Detour
        | How::SameAccount
        | How::CreditsRecheck
        | How::Pinned
        | How::CordonedKeep
        | How::ExtraUsage => true,
    };
    (!fine).then(|| {
        format!(
            "{how:?} on {} blocked by {blocked:?}: {:?}",
            account.id(),
            account.health()
        )
    })
}

/// Whether the last-resort pass may have served `account` while `reason` blocks
/// it: a block a reading or the verdict sets, and a 5-hour or weekly reset with
/// no reading that has passed.
fn revived(account: &Account, reason: Reason, now: Time) -> bool {
    let quota = account.quota();
    let clock = quota.five_hour().resets_at().or(quota.weekly().resets_at());
    matches!(
        reason,
        Reason::Quota | Reason::UpstreamRejected | Reason::AdvisorQuota
    ) && matches!(account.health(), Health::Ok)
        && clock.is_some_and(|at| at <= now)
}

/// Whether `account` may take the recheck request at `now` (rule R2).
fn rechecked(account: &Account, now: Time) -> bool {
    let ahead = |until: Option<Time>| until.is_some_and(|until| until > now);
    let floor = match account.health() {
        Health::Ok => true,
        Health::Resting { until, since } => *until <= now || now - *since >= MINUTE,
        Health::Error(_) => false,
    };
    let cooling =
        ahead(account.billing_until()) || ahead(account.entitlement().and_then(Entitlement::until));
    !account.disabled() && floor && !cooling
}
