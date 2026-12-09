//! Builds accounts and pools for the tests through the crate's public
//! constructors alone, the way the store rebuilds them from what it saved.
//! No constructor exists for tests, so a state a test builds here is one the
//! store could hand to `Pool::new`.

use std::num::NonZeroU32;
use std::time::Duration;

use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AccountThresholds, Admit, AdvisorEligibility,
    Answer, Attempt, Bucket, Changes, CreditsHold, CreditsReason, Current, Decision, Entitlement,
    ErrorCode, ErrorReason, Family, Head, Health, How, Model, ModelId, NewAccount, Next,
    NotRenewed, Outcome, Plan, Pool, Provider, Quota, RateLimit, Ratio, Readings, Reason, Record,
    Reply, Request, Restored, Saved, Seen, Sent, Settings, Stated, Text, Thresholds, Time, Used,
    Verdict, Window, admit, decide, learn, why_not,
};

/// The moment every test starts at.
pub const NOW: Time = Time::from_millis(1_800_000_000_000);
pub const MILLISECOND: Duration = Duration::from_millis(1);
pub const SECOND: Duration = Duration::from_secs(1);
pub const MINUTE: Duration = Duration::from_secs(60);
pub const HOUR: Duration = Duration::from_secs(60 * 60);
pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The moment `length` before `time`.
pub fn before(time: Time, length: Duration) -> Time {
    let millis = i64::try_from(length.as_millis()).unwrap();
    Time::from_millis(time.as_millis() - millis)
}

/// A model of `family`, with an ID of that family.
pub fn model(family: Family) -> Model {
    let id = match family {
        Family::Fable => "claude-fable-5",
        Family::Sonnet => "claude-sonnet-5",
        Family::Opus => "claude-opus-5",
        Family::Haiku => "claude-haiku-5",
        Family::Other => "claude-new-family-1",
    };
    Model::new(ModelId::new(id).unwrap(), family)
}

/// A fresh attempt with default settings.
pub fn fresh() -> Attempt {
    Attempt::new(&Settings::default())
}

/// A window with a reading of `value` at `at` and optional `resets_at`.
pub fn window(value: f64, at: Time, resets_at: Option<Time>) -> Window {
    Window::new(Some(Seen::new(used(value), at)), resets_at)
}

/// Account `number` with its shared weekly window at `share`, resetting
/// `resets_in` from `NOW`.
pub fn weekly(number: u64, share: f64, resets_in: Duration) -> Saving {
    account(number)
        .reading(Bucket::Weekly, share, NOW)
        .resets(Bucket::Weekly, NOW + resets_in)
}

/// Builds a restored account for `provider` with explicit `settings` and
/// `quota`.
pub fn acct_with(n: u64, provider: Provider, settings: AccountSettings, quota: Quota) -> Account {
    let new = NewAccount::new(
        id(n),
        provider,
        AccountName::new(&format!("acct-{n}")).unwrap(),
        settings,
        Plan::default(),
    );
    Account::restore(
        new,
        false,
        Saved::new(quota, Health::Ok, None, None, Vec::new()),
    )
}

/// A pool of `accounts` with `settings`, started at `NOW`.
pub fn pool_of(settings: Settings, accounts: Vec<Account>) -> Pool {
    Pool::new(
        settings,
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW,
    )
    .unwrap()
    .0
}

pub fn ratio(value: f64) -> Ratio {
    Ratio::new(value).unwrap()
}

pub fn id(number: u64) -> AccountId {
    AccountId::from(number)
}

/// An error a refusal of the account put it in.
pub fn error() -> Health {
    let detail = Text::new("This organization has been disabled.").unwrap();
    let code = ErrorCode::Refused(tug_domain::RefusalCode::OrganizationDisabled);
    Health::Error(ErrorReason::new(code, detail, NOW, None))
}

/// An account as the store would restore it, built up one saved fact at a
/// time.
#[derive(Debug, Clone)]
pub struct Saving {
    id: u64,
    priority: i32,
    thresholds: AccountThresholds,
    disabled: bool,
    five_hour: Window,
    weekly: Window,
    fable: Window,
    verdict: Option<Seen<Verdict>>,
    five_hour_stated: Option<bool>,
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
    credits: Vec<CreditsHold>,
}

/// Account `number`, named after it, with nothing saved.
pub fn account(number: u64) -> Saving {
    Saving {
        id: number,
        priority: 0,
        thresholds: AccountThresholds::Inherit,
        disabled: false,
        five_hour: Window::default(),
        weekly: Window::default(),
        fable: Window::default(),
        verdict: None,
        five_hour_stated: None,
        health: Health::Ok,
        entitlement: None,
        billing_until: None,
        credits: Vec::new(),
    }
}

impl Saving {
    /// A lower number is preferred.
    pub fn priority(mut self, priority: i32) -> Saving {
        self.priority = priority;
        self
    }

    pub fn thresholds(mut self, thresholds: AccountThresholds) -> Saving {
        self.thresholds = thresholds;
        self
    }

    pub fn disabled(mut self) -> Saving {
        self.disabled = true;
        self
    }

    /// The `bucket` window read `used`, stated at `at`.
    pub fn reading(mut self, bucket: Bucket, used: f64, at: Time) -> Saving {
        let window = self.window(bucket);
        let reading = Seen::new(Used::new(used).unwrap(), at);
        *window = Window::new(Some(reading), window.resets_at());
        self
    }

    /// The `bucket` window resets at `at`.
    pub fn resets(mut self, bucket: Bucket, at: Time) -> Saving {
        let window = self.window(bucket);
        *window = Window::new(window.reading(), Some(at));
        self
    }

    pub fn verdict(mut self, verdict: Verdict, at: Time) -> Saving {
        self.verdict = Some(Seen::new(verdict, at));
        self
    }

    pub fn five_hour_stated(mut self, stated: Option<bool>) -> Saving {
        self.five_hour_stated = stated;
        self
    }

    pub fn health(mut self, health: Health) -> Saving {
        self.health = health;
        self
    }

    /// A first entitlement denial at `NOW`, cooling down until `until`.
    pub fn entitlement(mut self, until: Time) -> Saving {
        let detail =
            Text::new("OAuth authentication is currently not allowed for this organization.");
        self.entitlement = Some(Entitlement::new(Some(until), detail, NOW, NonZeroU32::MIN));
        self
    }

    pub fn billing_until(mut self, until: Time) -> Saving {
        self.billing_until = Some(until);
        self
    }

    /// A usage-credits hold for `family`, the next in order, held until
    /// `until`.
    pub fn hold(self, family: Family, reason: CreditsReason, until: Time) -> Saving {
        self.hold_for(&model(family), reason, until)
    }

    /// A usage-credits hold for `model`, the next in order, held until
    /// `until`.
    pub fn hold_for(mut self, model: &Model, reason: CreditsReason, until: Time) -> Saving {
        let order = u64::try_from(self.credits.len()).unwrap();
        let detail = Text::new("Usage credits are required for this model.");
        let hold = CreditsHold::new(
            model,
            reason,
            detail,
            NOW,
            NonZeroU32::MIN,
            Some(until),
            order,
        );
        self.credits.push(hold);
        self
    }

    /// The account, through `Account::restore` as the store builds it.
    pub fn build(self) -> Account {
        let name = AccountName::new(&format!("account-{}", self.id)).unwrap();
        let settings = AccountSettings::new(self.priority, self.thresholds);
        let new = NewAccount::new(
            id(self.id),
            Provider::Anthropic,
            name,
            settings,
            Plan::default(),
        );
        let quota = Quota::default()
            .with_five_hour(self.five_hour)
            .with_weekly(self.weekly)
            .with_fable(self.fable)
            .with_verdict(self.verdict)
            .with_five_hour_stated(self.five_hour_stated);
        let saved = Saved::new(
            quota,
            self.health,
            self.entitlement,
            self.billing_until,
            self.credits,
        );
        Account::restore(new, self.disabled, saved)
    }

    fn window(&mut self, bucket: Bucket) -> &mut Window {
        match bucket {
            Bucket::FiveHour => &mut self.five_hour,
            Bucket::Weekly => &mut self.weekly,
            Bucket::Fable => &mut self.fable,
            Bucket::Sonnet | Bucket::Tokens | Bucket::Requests => {
                panic!("bucket {bucket:?} has no Window in this helper")
            }
        }
    }
}

/// Each of `accounts`, built.
pub fn build_all(accounts: Vec<Saving>) -> Vec<Account> {
    accounts.into_iter().map(Saving::build).collect()
}

/// A pool of `accounts` with the default settings, started at `NOW`, and
/// what starting it changed.
pub fn start(accounts: Vec<Account>) -> (Pool, Changes) {
    start_with(Thresholds::default(), accounts, NOW)
}

/// A pool of `accounts` with the default settings, started at `NOW`.
pub fn pool(accounts: Vec<Account>) -> Pool {
    start(accounts).0
}

/// A pool of `accounts` whose thresholds are `thresholds`, started at `NOW`.
pub fn pool_with(thresholds: Thresholds, accounts: Vec<Account>) -> Pool {
    start_with(thresholds, accounts, NOW).0
}

/// A pool of `accounts` whose thresholds are `thresholds`, started at `now`,
/// and what starting it changed.
pub fn start_with(thresholds: Thresholds, accounts: Vec<Account>, now: Time) -> (Pool, Changes) {
    let settings = Settings::default().with_thresholds(thresholds);
    Pool::new(
        settings,
        accounts,
        [Restored::default(); Provider::COUNT],
        now,
    )
    .unwrap()
}

/// Account `number` of `pool`.
pub fn get(pool: &Pool, number: u64) -> &Account {
    pool.account(id(number)).unwrap()
}

/// The record of what keeps `account` out, as the pool writes it.
pub fn rests(account: &Account) -> Record {
    Record::Rests {
        account: account.id(),
        health: account.health().clone(),
        entitlement: account.entitlement().cloned(),
        billing_until: account.billing_until(),
        credits: account.credits().to_vec(),
        model_denials: account.model_denials().to_vec(),
    }
}

/// The default settings with the advisor rule and the two switches given.
pub fn settings(
    advisor: AdvisorEligibility,
    prefer_soonest_weekly_reset: bool,
    switch_on_session_reset: bool,
) -> Settings {
    Settings::default()
        .with_advisor(advisor)
        .with_prefer_soonest_weekly_reset(prefer_soonest_weekly_reset)
        .with_switch_on_session_reset(switch_on_session_reset)
}

/// A pool of `accounts` with `settings`, started at `NOW` with `current` as
/// the current account the store kept, and what starting it changed.
pub fn start_on(settings: Settings, current: Current, accounts: Vec<Account>) -> (Pool, Changes) {
    Pool::new(
        settings,
        accounts,
        [Restored::new(current), Restored::default()],
        NOW,
    )
    .unwrap()
}

/// A pool of `accounts` with `settings`, started at `NOW` with `current` as
/// the current account the store kept.
pub fn pool_on(settings: Settings, current: Current, accounts: Vec<Account>) -> Pool {
    start_on(settings, current, accounts).0
}

/// Account `number` as the current account, placed by the pool.
pub fn auto(number: u64) -> Current {
    Current::Auto(id(number))
}

/// Account `number` as the current account, chosen with `tug switch`.
pub fn chosen(number: u64) -> Current {
    Current::Chosen(id(number))
}

/// The current account of the one provider.
pub fn current(pool: &Pool) -> Current {
    pool.current(Provider::Anthropic)
}

/// A request for a model of `family`, with an advisor of `advisor`.
pub fn request(family: Family, advisor: Option<Family>) -> Request {
    Request {
        provider: Provider::Anthropic,
        model: Some(model(family)),
        advisor: advisor.map(model),
        conversation: None,
        launch: None,
        profile: None,
        role: tug_domain::Role::Main,
        completion: true,
    }
}

/// What `decide` answers at `now` for a request of `family` with `advisor`
/// that has tried nothing.
pub fn ask(
    pool: &mut Pool,
    family: Family,
    advisor: Option<Family>,
    now: Time,
) -> (Decision, Changes) {
    decide(
        pool,
        &request(family, advisor),
        &mut Attempt::new(&Settings::default()),
        now,
    )
}

/// The account that serves, by number, and how; `None` for a wait or a
/// refusal.
pub fn served(decision: &Decision) -> Option<(u64, How)> {
    match &decision.answer {
        Answer::Serve(serve) => Some((u64::from(serve.account), serve.how)),
        Answer::Wait { .. } | Answer::Refuse(_) => None,
    }
}

/// Where a request of `family` with `advisor` that has tried nothing goes
/// at `now`.
pub fn serve(
    pool: &mut Pool,
    family: Family,
    advisor: Option<Family>,
    now: Time,
) -> Option<(u64, How)> {
    served(&ask(pool, family, advisor, now).0)
}

/// What `request` carries when it goes out to `account` at `now`,
/// taken from `admit` as the core takes it. The account must admit it.
pub fn sent(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    account: impl Into<AccountId>,
    now: Time,
) -> Sent {
    let account = account.into();
    match admit(pool, request, attempt, account, now).0 {
        Admit::Go(sent) => sent,
        other @ (Admit::Wait { .. } | Admit::Choose) => {
            panic!("account {account} did not admit the request at {now:?}: {other:?}")
        }
    }
}

/// An attempt of `request` that has spent every resend, built as the core would
/// build one: each account's token could not be renewed. Admission no longer
/// sends such a request back over an entitlement cooldown, since the proxy asks
/// that only while `retryCount < maxRetries`.
pub fn out_of_resends(pool: &mut Pool, request: &Request, now: Time) -> Attempt {
    let mut attempt = Attempt::new(&Settings::default());
    let ids: Vec<AccountId> = pool.accounts().iter().map(Account::id).collect();
    for account in ids {
        let cause = NotRenewed::Held {
            until: None,
            status: None,
        };
        let outcome = Outcome::NotRenewed { account, cause };
        let _ = learn(pool, request, &mut attempt, outcome, now);
    }
    attempt
}

/// The length of one step of the default ramp, after which a second request
/// may go out to an account that has just begun to take traffic.
pub const STEP: Duration = Duration::from_millis(250);

/// What `learn` makes at `now` of `head` from `account`, to `request`
/// sent there through `admit` at the same moment.
pub fn hear(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    account: impl Into<AccountId>,
    head: Head,
    now: Time,
) -> (Next, Changes) {
    let sent = sent(pool, request, attempt, account, now);
    learn(pool, request, attempt, Outcome::Head { sent, head }, now)
}

/// Whether `next` sends the upstream reply to the client. The receipt a
/// relay hands back is the request's own, and only a completion reads it.
pub fn relays(next: &Next) -> bool {
    matches!(next, Next::Relay(_))
}

/// A reading of `value`.
pub fn used(value: f64) -> Used {
    Used::new(value).unwrap()
}

/// A window a reply stated as allowed: `share` used, resetting at `resets`.
pub fn allowed(share: f64, resets: Time) -> Stated {
    Stated {
        used: Some(used(share)),
        resets_at: Some(resets),
        rejected: Some(false),
    }
}

/// A window a reply stated as refused: `share` used, resetting at `resets`.
pub fn rejected(share: f64, resets: Time) -> Stated {
    Stated {
        rejected: Some(true),
        ..allowed(share, resets)
    }
}

/// What a served reply states: the 5-hour window at 0.05 resetting three
/// hours after `NOW`, the weekly window at `weekly` resetting at `resets`,
/// and an allowed verdict, as the fake provider's headers do.
pub fn headroom(weekly: f64, resets: Time) -> Readings {
    Readings {
        five_hour: allowed(0.05, NOW + 3 * HOUR),
        weekly: allowed(weekly, resets),
        fable: Stated::default(),
        verdict: Some(Verdict::Allowed),
        names_five_hour: true,
        ..Readings::default()
    }
}

/// A 200 that states `readings`.
pub fn ok(readings: Readings) -> Head {
    Head::Answered {
        status: 200,
        readings,
    }
}

/// A 429 that states `readings` with `retry_after`.
pub fn limited(readings: Readings, retry_after: Option<i64>) -> Head {
    Head::RateLimited(RateLimit::Limited {
        readings,
        retry_after,
    })
}

/// A per-minute 429: every window allowed, with `retry_after` seconds.
pub fn per_minute(retry_after: i64) -> Head {
    limited(headroom(0.2, NOW + 2 * DAY), Some(retry_after))
}

/// What a 429 for a spent 5-hour window states: the window refused at 1.0
/// until an hour after `NOW`, and the verdict `rejected`.
pub fn five_hour_spent() -> Readings {
    Readings {
        five_hour: rejected(1.0, NOW + HOUR),
        verdict: Some(Verdict::Rejected),
        ..headroom(0.2, NOW + 2 * DAY)
    }
}

/// A 429 for a spent 5-hour window, with `retry_after`.
pub fn five_hour_refused(retry_after: Option<i64>) -> Head {
    limited(five_hour_spent(), retry_after)
}

/// Why account `number` cannot serve `model` with `advisor` at `now`.
pub fn why(
    pool: &Pool,
    number: u64,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> Option<Reason> {
    why_not(pool, get(pool, number), model, advisor, now)
}

/// The resends `attempt` has used. The count is the domain's own, so a test
/// reads it from the attempt's `Debug`.
pub fn resends(attempt: &Attempt) -> u32 {
    let text = format!("{attempt:?}");
    let count = text
        .split("resends: ")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse().ok());
    count.unwrap_or_else(|| panic!("no resend count in {text}"))
}

/// Whether `attempt` may not be sent to account `number` again, read from its
/// `Debug` as [`resends`] is.
pub fn has_tried(attempt: &Attempt, number: u64) -> bool {
    format!("{attempt:?}").contains(&format!("account: AccountId({number}), why:"))
}

/// What the upstream does with one attempt the loop sends.
#[derive(Debug, Clone)]
pub enum Upstream {
    /// The account's token could not be renewed, so nothing was sent.
    CannotRenew(NotRenewed),
    /// The account was sent the request, and this came back.
    Answers(Head),
}

/// How a client request driven through the loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// The reply of this account went to the client.
    Relayed(u64),
    /// The pool answered the client itself.
    Answered(Reply),
    /// The request ended in another way: a cut connection, a relay on the
    /// client's own credential, or a client that left.
    Other(Next),
}

/// One client request driven through the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Each upstream call, by account and time.
    pub calls: Vec<(u64, Time)>,
    /// How it ended.
    pub ending: Ending,
}

/// Drives `request` through the loop of section 4 of the design note from
/// `now`, with `upstream` answering each attempt, and moves `now` across
/// every wait the pool names: `decide`, `admit` until it says go, the
/// upstream call, and `learn`, which says what comes next.
pub fn drive(
    pool: &mut Pool,
    request: &Request,
    now: &mut Time,
    upstream: &mut dyn FnMut(u64, Time) -> Upstream,
) -> Run {
    let mut attempt = Attempt::new(pool.settings());
    let mut calls = Vec::new();
    for _ in 0..1000 {
        let (decision, _) = decide(pool, request, &mut attempt, *now);
        let account = match decision.answer {
            Answer::Serve(serve) => serve.account,
            Answer::Wait { until, .. } => {
                assert!(until > *now, "a wait at {now:?} that ends at {until:?}");
                *now = until;
                continue;
            }
            Answer::Refuse(reply) => {
                let ending = Ending::Answered(reply);
                return Run { calls, ending };
            }
        };
        let number = u64::from(account);
        let head = match upstream(number, *now) {
            Upstream::CannotRenew(cause) => {
                let outcome = Outcome::NotRenewed { account, cause };
                let (next, _) = learn(pool, request, &mut attempt, outcome, *now);
                match next {
                    Next::Choose { .. } => continue,
                    other @ (Next::Relay(_)
                    | Next::Done
                    | Next::Renew { .. }
                    | Next::RelayOnClientCredential
                    | Next::Cut
                    | Next::Answer(_)) => return finish(calls, other, number),
                }
            }
            Upstream::Answers(head) => head,
        };
        let Some(sent) = admitted(pool, request, &mut attempt, account, now) else {
            continue;
        };
        calls.push((number, *now));
        let whole = matches!(head, Head::Answered { status, .. } if (200..300).contains(&status));
        let outcome = Outcome::Head { sent, head };
        let (next, _) = learn(pool, request, &mut attempt, outcome, *now);
        match next {
            Next::Relay(receipt) if whole && request.completion => {
                let done = Outcome::Completed { receipt };
                let _ = learn(pool, request, &mut attempt, done, *now);
                return finish(calls, next, number);
            }
            Next::Choose { after } => *now = *now + after.unwrap_or_default(),
            Next::Renew { .. } => {}
            other @ (Next::Relay(_)
            | Next::Done
            | Next::RelayOnClientCredential
            | Next::Cut
            | Next::Answer(_)) => return finish(calls, other, number),
        }
    }
    panic!("the request never ended: {calls:?}");
}

/// `admit` asked until it says go, with `now` moved across each wait, or
/// `None` when the request has to choose again.
fn admitted(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    account: AccountId,
    now: &mut Time,
) -> Option<Sent> {
    loop {
        match admit(pool, request, attempt, account, *now).0 {
            Admit::Go(sent) => return Some(sent),
            Admit::Wait { until } => *now = until,
            Admit::Choose => return None,
        }
    }
}

/// The run that ended with `next` after a call to account `number`.
fn finish(calls: Vec<(u64, Time)>, next: Next, number: u64) -> Run {
    let ending = match next {
        Next::Relay(_) => Ending::Relayed(number),
        Next::Answer(reply) => Ending::Answered(reply),
        other @ (Next::Done
        | Next::Choose { .. }
        | Next::Renew { .. }
        | Next::RelayOnClientCredential
        | Next::Cut) => Ending::Other(other),
    };
    Run { calls, ending }
}

/// The accounts a run called, in order.
pub fn called(run: &Run) -> Vec<u64> {
    run.calls.iter().map(|(number, _)| *number).collect()
}

/// A small seeded generator for the property tests (splitmix64), so a
/// failing case can be replayed from its seed with no third-party crate
/// (design note, open point 10).
#[derive(Debug, Clone)]
pub struct Seeded(u64);

impl Seeded {
    pub fn new(seed: u64) -> Seeded {
        Seeded(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `bound`, or 0 when `bound` is 0.
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next().checked_rem(bound).unwrap_or(0)
    }

    /// True `percent` times in a hundred.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// One of `items`.
    pub fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        let index = usize::try_from(self.below(items.len() as u64)).unwrap();
        items[index].clone()
    }

    /// A length up to `most`, in whole milliseconds.
    pub fn length(&mut self, most: Duration) -> Duration {
        let millis = u64::try_from(most.as_millis()).unwrap();
        Duration::from_millis(self.below(millis + 1))
    }
}
