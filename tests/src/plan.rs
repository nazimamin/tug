//! Declarative scenario plans shared by live proxy runs and pure-domain replay.
//!
//! Every timestamp in a [`Plan`] is stored as a relative offset in seconds from
//! the part's start (`base`). Calling [`Part::script`] resolves those offsets
//! against the actual start timestamp of a live run.
//!
//! A plan contains one [`Part`] per fresh start of the bench and proxy,
//! allowing separate startup settings (such as `holdSeconds`) or clean pools.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tug_testkit::{Account, AccountId, Quota, Refusal, Reply, Rule, TokenReply, Usage, Window};

use crate::bench::Bench;
use crate::config::{AccountSettings, Config, Settings, Threshold};
use crate::error::{Error, invalid};
use crate::script::{FakeCall, Request, Script, Step};
use crate::seed::{Reading, Seed};

/// A minute, in seconds.
pub const MINUTE: i64 = 60;
/// An hour, in seconds.
pub const HOUR: i64 = 60 * MINUTE;
/// A day, in seconds.
pub const DAY: i64 = 24 * HOUR;

/// The name of a scripted run, which is also its file name under
/// `fixtures/runs/`: 1 to 64 of `a-z0-9-`, so it cannot lead out of that
/// folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RunName(String);

impl RunName {
    /// `name`, when it is 1 to 64 of `a-z0-9-`.
    pub fn new(name: &str) -> Result<Self, Error> {
        let plain = (1..=64).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if plain {
            Ok(Self(name.to_owned()))
        } else {
            Err(invalid(
                "a run name",
                format!("`{name}` is not 1 to 64 of a-z0-9-"),
            ))
        }
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RunName {
    type Error = Error;

    fn try_from(name: String) -> Result<Self, Error> {
        Self::new(&name)
    }
}

impl From<RunName> for String {
    fn from(name: RunName) -> String {
        name.0
    }
}

/// A scripted run: its name, the title it proves, and its parts in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    run: RunName,
    title: String,
    parts: Vec<Part>,
}

impl Plan {
    /// A run named `run` with no part yet.
    pub fn new(run: &str, title: &str) -> Result<Self, Error> {
        Ok(Self {
            run: RunName::new(run)?,
            title: title.to_owned(),
            parts: Vec::new(),
        })
    }

    /// The run with `part` after the others. Refused when an action names an
    /// account the part does not have.
    pub fn part(mut self, part: Part) -> Result<Self, Error> {
        part.check()?;
        self.parts.push(part);
        Ok(self)
    }

    /// The run's name.
    pub fn run(&self) -> &RunName {
        &self.run
    }

    /// What the run proves.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Each start of the bench and the proxy, in order.
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Checks a plan read from a file as [`Plan::part`] checks one built here.
    pub(crate) fn check(&self) -> Result<(), Error> {
        self.parts.iter().try_for_each(Part::check)
    }
}

/// One start of the bench and the proxy, and the steps played through them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    label: String,
    accounts: Vec<AccountPlan>,
    #[serde(default)]
    settings: Settings,
    actions: Vec<Action>,
}

impl Part {
    /// A part named `label` whose pool is `accounts`, in config order, with
    /// every setting at its default and no action yet.
    pub fn new(label: &str, accounts: Vec<AccountPlan>) -> Self {
        Self {
            label: label.to_owned(),
            accounts,
            settings: Settings::new(),
            actions: Vec::new(),
        }
    }

    /// The part with these pool-wide settings.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// The part with `actions` after those it has.
    #[must_use]
    pub fn then(mut self, actions: impl IntoIterator<Item = Action>) -> Self {
        self.actions.extend(actions);
        self
    }

    /// The part's name.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The pool, in config order.
    pub fn accounts(&self) -> &[AccountPlan] {
        &self.accounts
    }

    /// The pool-wide settings.
    pub fn pool_settings(&self) -> &Settings {
        &self.settings
    }

    /// The steps, in order.
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    /// The accounts the bench starts with, each reporting its starting quota
    /// as of `base`.
    pub fn bench_accounts(&self, base: u64) -> Vec<Account> {
        self.accounts
            .iter()
            .map(|plan| {
                let mut account = Account::new(&plan.id);
                account.quota = plan.quota.at(base);
                account
            })
            .collect()
    }

    /// What the proxy starts with, forwarding to `bench`, as of `base`.
    pub fn config(&self, bench: &Bench, base: u64) -> Result<Config, Error> {
        let mut config = Config::new(bench).settings(self.settings.clone());
        for account in &self.accounts {
            config = config.account(&account.id, account.settings(base))?;
        }
        config.seed(self.seed(base)?)
    }

    /// The quota readings the proxy starts with, as of `base`.
    pub fn seed(&self, base: u64) -> Result<Seed, Error> {
        let mut seed = Seed::new();
        for account in &self.accounts {
            let id = AccountId::new(account.id.as_str());
            for reading in &account.seed {
                let usage = Usage {
                    utilization: reading.utilization,
                    resets_at: at(base, reading.resets_in),
                };
                let read = Reading::new(usage, at(base, reading.seen_in))?;
                seed = seed.with(&id, reading.window.into(), read);
            }
        }
        Ok(seed)
    }

    /// The steps of a run that starts at `base`.
    pub fn script(&self, base: u64) -> Script {
        self.actions
            .iter()
            .map(|action| action.step(base))
            .collect()
    }

    fn check(&self) -> Result<(), Error> {
        let known = |id: &&str| self.accounts.iter().any(|account| account.id == *id);
        match self
            .actions
            .iter()
            .filter_map(Action::account)
            .find(|id| !known(id))
        {
            Some(id) => Err(invalid(
                "a plan",
                format!("part `{}` names no account `{id}`", self.label),
            )),
            None => Ok(()),
        }
    }
}

/// One account of a part: its settings, the quota the fake starts with, and
/// the readings the proxy starts with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountPlan {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch_threshold: Option<Threshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_expires_in: Option<i64>,
    #[serde(default)]
    quota: QuotaPlan,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    seed: Vec<SeedReading>,
}

impl AccountPlan {
    /// An account the fake states no window for, and the proxy knows nothing
    /// about: a cold start.
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            priority: None,
            switch_threshold: None,
            token_expires_in: None,
            quota: QuotaPlan::new(),
            seed: Vec::new(),
        }
    }

    /// An account whose fake reports `quota`, and which the proxy starts
    /// knowing as if a reply had stated the same windows a minute before the
    /// start.
    pub fn known(id: &str, quota: QuotaPlan) -> Self {
        let seed = quota
            .windows()
            .map(|(window, plan)| SeedReading {
                window,
                utilization: plan.utilization,
                resets_in: plan.resets_in,
                seen_in: -MINUTE,
            })
            .collect();
        Self {
            quota,
            seed,
            ..Self::new(id)
        }
    }

    /// The account with one more reading the proxy starts with, in place of
    /// one for the same window.
    #[must_use]
    pub fn seeded(mut self, reading: SeedReading) -> Self {
        self.seed.retain(|have| have.window != reading.window);
        self.seed.push(reading);
        self
    }

    /// The account whose fake reports `quota` from the start, the proxy's
    /// readings left as they are.
    #[must_use]
    pub fn reporting(mut self, quota: QuotaPlan) -> Self {
        self.quota = quota;
        self
    }

    /// `priority`: a lower number is preferred.
    #[must_use]
    pub fn priority(mut self, priority: u32) -> Self {
        self.priority = Some(priority);
        self
    }

    /// `switchThreshold` for this account alone.
    #[must_use]
    pub fn switch_threshold(mut self, threshold: Threshold) -> Self {
        self.switch_threshold = Some(threshold);
        self
    }

    /// The access token expires this many seconds after the start.
    #[must_use]
    pub fn token_expires_in(mut self, seconds: i64) -> Self {
        self.token_expires_in = Some(seconds);
        self
    }

    /// The account's ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The quota the fake reports from the start.
    pub fn quota(&self) -> &QuotaPlan {
        &self.quota
    }

    /// The readings the proxy starts with.
    pub fn seed_readings(&self) -> &[SeedReading] {
        &self.seed
    }

    /// `priority` as set, `None` at its default.
    pub(crate) fn given_priority(&self) -> Option<u32> {
        self.priority
    }

    /// `switchThreshold` for this account alone, `None` when it has none.
    pub(crate) fn given_threshold(&self) -> Option<&Threshold> {
        self.switch_threshold.as_ref()
    }

    /// When the access token expires, in seconds after the start, `None` at
    /// the harness's default of a day after the config is written.
    pub(crate) fn given_token_expiry(&self) -> Option<i64> {
        self.token_expires_in
    }

    fn settings(&self, base: u64) -> AccountSettings {
        let mut settings = AccountSettings::new();
        if let Some(priority) = self.priority {
            settings = settings.priority(priority);
        }
        if let Some(threshold) = &self.switch_threshold {
            settings = settings.switch_threshold(threshold.clone());
        }
        if let Some(expires_in) = self.token_expires_in {
            settings = settings.token_expires_at(at(base, expires_in));
        }
        settings
    }
}

/// A quota window, by the name the fake's [`Window`] has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowName {
    /// The 5-hour window.
    FiveHour,
    /// The weekly window every model shares.
    Weekly,
    /// The Fable weekly window.
    FableWeekly,
}

impl From<WindowName> for Window {
    fn from(name: WindowName) -> Window {
        match name {
            WindowName::FiveHour => Window::FiveHour,
            WindowName::Weekly => Window::Weekly,
            WindowName::FableWeekly => Window::FableWeekly,
        }
    }
}

/// One window of a quota: the share used, and when it resets.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlan {
    utilization: f64,
    resets_in: i64,
}

impl WindowPlan {
    /// The share used.
    pub fn utilization(&self) -> f64 {
        self.utilization
    }

    /// When the window resets, in seconds after the start.
    pub fn resets_in(&self) -> i64 {
        self.resets_in
    }

    fn usage(self, base: u64) -> Usage {
        Usage {
            utilization: self.utilization,
            resets_at: at(base, self.resets_in),
        }
    }
}

/// The quota an account reports. A window left out is not stated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    five_hour: Option<WindowPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    weekly: Option<WindowPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fable_weekly: Option<WindowPlan>,
}

impl QuotaPlan {
    /// No window stated.
    pub fn new() -> Self {
        Self::default()
    }

    /// The 5-hour window at `utilization`, resetting `resets_in` seconds after
    /// the start.
    #[must_use]
    pub fn five_hour(mut self, utilization: f64, resets_in: i64) -> Self {
        self.five_hour = Some(WindowPlan {
            utilization,
            resets_in,
        });
        self
    }

    /// The weekly window.
    #[must_use]
    pub fn weekly(mut self, utilization: f64, resets_in: i64) -> Self {
        self.weekly = Some(WindowPlan {
            utilization,
            resets_in,
        });
        self
    }

    /// The Fable weekly window.
    #[must_use]
    pub fn fable_weekly(mut self, utilization: f64, resets_in: i64) -> Self {
        self.fable_weekly = Some(WindowPlan {
            utilization,
            resets_in,
        });
        self
    }

    /// Each window stated, with its name.
    pub fn windows(&self) -> impl Iterator<Item = (WindowName, WindowPlan)> {
        [
            (WindowName::FiveHour, self.five_hour),
            (WindowName::Weekly, self.weekly),
            (WindowName::FableWeekly, self.fable_weekly),
        ]
        .into_iter()
        .filter_map(|(name, window)| Some((name, window?)))
    }

    fn at(&self, base: u64) -> Quota {
        Quota {
            five_hour: self.five_hour.map(|window| window.usage(base)),
            weekly: self.weekly.map(|window| window.usage(base)),
            fable_weekly: self.fable_weekly.map(|window| window.usage(base)),
        }
    }
}

/// One reading the proxy starts with: a window as a reply stated it,
/// `seen_in` seconds after the start, which is below zero for a reading taken
/// before it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeedReading {
    window: WindowName,
    utilization: f64,
    resets_in: i64,
    seen_in: i64,
}

impl SeedReading {
    /// `window` at `utilization`, resetting `resets_in` seconds after the
    /// start and read `seen_in` seconds after it.
    pub fn new(window: WindowName, utilization: f64, resets_in: i64, seen_in: i64) -> Self {
        Self {
            window,
            utilization,
            resets_in,
            seen_in,
        }
    }

    /// The window read.
    pub fn window(&self) -> WindowName {
        self.window
    }

    /// The share used.
    pub fn utilization(&self) -> f64 {
        self.utilization
    }

    /// When the window resets, in seconds after the start.
    pub fn resets_in(&self) -> i64 {
        self.resets_in
    }

    /// When the window was read, in seconds after the start.
    pub fn seen_in(&self) -> i64 {
        self.seen_in
    }
}

/// Which request a scripted reply answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// The next request, on any account.
    Next,
    /// The next request on this account.
    Account(String),
}

/// A reply the fake is told to give, with its reset as an offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyPlan {
    /// A 200 with a short text.
    Text,
    /// A 429 that says `window` is spent, as [`Reply::WindowSpent`].
    WindowSpent {
        /// The window that is spent.
        window: WindowName,
        /// The `retry-after` header, in seconds.
        retry_after: u64,
        /// When the window resets, in seconds after the start.
        resets_in: i64,
    },
    /// A 429 for the per-minute limit, as [`Reply::RateLimited`].
    RateLimited {
        /// The `retry-after` header, in seconds.
        retry_after: u64,
    },
    /// A 403 "Request not allowed", as [`Refusal::NotAllowed`].
    NotAllowed,
}

impl ReplyPlan {
    fn at(self, base: u64) -> Reply {
        match self {
            Self::Text => Reply::Text("ok".to_owned()),
            Self::WindowSpent {
                window,
                retry_after,
                resets_in,
            } => Reply::WindowSpent {
                window: window.into(),
                retry_after,
                resets_at: at(base, resets_in),
            },
            Self::RateLimited { retry_after } => Reply::RateLimited { retry_after },
            Self::NotAllowed => Reply::Refused(Refusal::NotAllowed),
        }
    }
}

/// Declarative step within a [`Part`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Sends a single client request and waits for its full response.
    Send(Request),
    /// Sends a batch of concurrent client requests at once.
    SendAtOnce(Vec<Request>),
    /// Updates the fake upstream's reported quota for `account`.
    SetQuota {
        /// Account name whose quota is updated.
        account: String,
        /// Replacement quota windows reported on subsequent replies.
        quota: QuotaPlan,
    },
    /// Scripts the fake's next reply for matching requests.
    Answer {
        /// Request selector matched by this scripted rule.
        to: Target,
        /// Planned response payload to emit.
        reply: ReplyPlan,
        /// Optional header delay in milliseconds before responding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u64>,
    },
    /// Revokes `account`'s active access token until it refreshes.
    RevokeAccessToken {
        /// Account name whose access token is revoked.
        account: String,
    },
    /// Causes `account`'s next token refresh to fail with `invalid_grant`.
    RefuseRefresh {
        /// Account name whose refresh token will be refused.
        account: String,
    },
    /// Sleeps until `at` seconds after the part's start timestamp.
    WaitUntil {
        /// Target offset in seconds from the part's start.
        at: i64,
    },
    /// Fails the run if the clock has already reached `at` seconds after start.
    NoLaterThan {
        /// Deadline offset in seconds from the part's start.
        at: i64,
    },
    /// Gracefully stops and restarts the proxy on its existing state directory.
    Restart,
    /// Records the proxy's currently active account as a table row.
    ReadCurrentAccount,
}

impl Action {
    /// The account the action names, if any.
    fn account(&self) -> Option<&str> {
        match self {
            Self::SetQuota { account, .. }
            | Self::RevokeAccessToken { account }
            | Self::RefuseRefresh { account } => Some(account),
            Self::Answer {
                to: Target::Account(account),
                ..
            } => Some(account),
            Self::Answer {
                to: Target::Next, ..
            }
            | Self::Send(_)
            | Self::SendAtOnce(_)
            | Self::WaitUntil { .. }
            | Self::NoLaterThan { .. }
            | Self::Restart
            | Self::ReadCurrentAccount => None,
        }
    }

    fn step(&self, base: u64) -> Step {
        match self {
            Self::Send(request) => Step::Send(request.clone()),
            Self::SendAtOnce(requests) => Step::SendAtOnce(requests.clone()),
            Self::SetQuota { account, quota } => Step::SetQuota {
                account: AccountId::new(account.as_str()),
                quota: quota.at(base),
            },
            Self::Answer {
                to,
                reply,
                delay_ms,
            } => Step::Script(rule(to, reply.at(base), *delay_ms)),
            Self::RevokeAccessToken { account } => {
                let id = AccountId::new(account.as_str());
                Step::OnFake(FakeCall::new("revoke an access token", move |fake| {
                    fake.revoke_access_token(&id)
                }))
            }
            Self::RefuseRefresh { account } => {
                let id = AccountId::new(account.as_str());
                Step::OnFake(FakeCall::new("refuse a refresh", move |fake| {
                    fake.script_token(&id, TokenReply::Refused)
                }))
            }
            Self::WaitUntil { at: offset } => Step::WaitUntil {
                unix_secs: at(base, *offset),
            },
            Self::NoLaterThan { at: offset } => Step::NoLaterThan {
                unix_secs: at(base, *offset),
            },
            Self::Restart => Step::Restart,
            Self::ReadCurrentAccount => Step::ReadCurrentAccount,
        }
    }
}

fn rule(to: &Target, reply: Reply, delay_ms: Option<u64>) -> Rule {
    let rule = match to {
        Target::Next => Rule::next(reply),
        Target::Account(account) => Rule::for_account(&AccountId::new(account.as_str()), reply),
    };
    match delay_ms {
        Some(ms) => rule.delayed(Duration::from_millis(ms)),
        None => rule,
    }
}

/// `base` moved by `offset` seconds.
fn at(base: u64, offset: i64) -> u64 {
    base.saturating_add_signed(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        let quota = QuotaPlan::new()
            .five_hour(0.05, 3 * HOUR)
            .weekly(0.2, 2 * DAY);
        let part = Part::new("only", vec![AccountPlan::known("a", quota).priority(1)])
            .settings(Settings::new().hold_seconds(10))
            .then([
                Action::SetQuota {
                    account: "a".to_owned(),
                    quota: QuotaPlan::new().five_hour(0.99, 3),
                },
                Action::Answer {
                    to: Target::Account("a".to_owned()),
                    reply: ReplyPlan::WindowSpent {
                        window: WindowName::FiveHour,
                        retry_after: 4,
                        resets_in: 6,
                    },
                    delay_ms: Some(400),
                },
                Action::WaitUntil { at: 4 },
                Action::Send(Request::new("s", "claude-opus-5")),
            ]);
        Plan::new("run-00-test", "a test")
            .unwrap()
            .part(part)
            .unwrap()
    }

    #[test]
    fn a_plan_is_read_back_as_the_same_value() {
        let plan = plan();
        let text = serde_json::to_string_pretty(&plan).unwrap();
        let read: Plan = serde_json::from_str(&text).unwrap();
        assert_eq!(read, plan);
        assert!(text.contains("\"holdSeconds\": 10"), "{text}");
    }

    #[test]
    fn every_time_of_a_plan_moves_with_its_start() {
        let plan = plan();
        let part = &plan.parts()[0];
        let base = 1_800_000_000;
        let quota = part.bench_accounts(base)[0].quota;
        assert_eq!(quota.five_hour.unwrap().resets_at, base + 3 * 3600);
        let seed = part.seed(base).unwrap();
        let (window, reading) = seed.accounts()[0].readings()[0];
        assert_eq!(window, Window::FiveHour);
        assert_eq!(reading.seen_at(), base - 60);
        let steps = part.script(base);
        assert!(matches!(steps[2], Step::WaitUntil { unix_secs } if unix_secs == base + 4));
        assert!(matches!(
            &steps[0],
            Step::SetQuota { quota, .. } if quota.five_hour.unwrap().resets_at == base + 3
        ));
    }

    #[test]
    fn an_action_on_an_account_outside_the_part_is_refused() {
        let part =
            Part::new("only", vec![AccountPlan::new("a")]).then([Action::RevokeAccessToken {
                account: "b".to_owned(),
            }]);
        assert!(Plan::new("run-00-test", "t").unwrap().part(part).is_err());
    }
}
