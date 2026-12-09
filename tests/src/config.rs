//! Typed proxy configuration for scenario runs: upstream, pool accounts, settings, and [`Seed`].
//!
//! Only non-default settings are emitted so Tug exercises its own defaults.
//! Translation to Tug's TOML config and seed file lives in `for_tug`.

mod for_tug;

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tug_testkit::{Account, AccountId};

use crate::bench::Bench;
use crate::error::{Error, invalid};
use crate::seed::Seed;

/// How far ahead the accounts' access tokens expire when a run does not say,
/// in milliseconds: far enough that no run refreshes one by accident.
const TOKEN_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

/// Upstream destination configured for the proxy under test.
#[derive(Clone, Debug)]
pub enum Upstream {
    /// Loopback socket address, typically [`Bench::upstream`].
    Local(SocketAddr),
    /// Unresolvable `.invalid` host used to verify offline rejection.
    Nowhere(InvalidHost),
}

/// Host name under the `.invalid` top-level domain reserved by RFC 2606 and RFC 6761.
///
/// The only non-loopback host allowed in harness configs because it can never resolve.
#[derive(Clone, Debug)]
pub struct InvalidHost(String);

impl InvalidHost {
    /// `name`, when it is a host name under `.invalid`.
    pub fn new(name: &str) -> Result<Self, Error> {
        let label = |label: &str| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        if name
            .strip_suffix(".invalid")
            .is_some_and(|rest| rest.split('.').all(label))
        {
            Ok(Self(name.to_owned()))
        } else {
            Err(invalid(
                "a host that exists nowhere",
                format!("`{name}` is not a host name under `.invalid`"),
            ))
        }
    }
}

/// A quota bucket named in a per-bucket switch threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bucket {
    /// `unified5h`, the 5-hour window.
    FiveHour,
    /// `unified7d`, the weekly window every model shares.
    Weekly,
    /// `unified7dFable`, the Fable weekly window.
    FableWeekly,
    /// `unified7dSonnet`, the Sonnet weekly window.
    SonnetWeekly,
    /// `tokens`, an API key's token limit.
    Tokens,
    /// `requests`, an API key's request limit.
    Requests,
}

impl Bucket {
    const ALL: [Bucket; 6] = [
        Self::FiveHour,
        Self::Weekly,
        Self::FableWeekly,
        Self::SonnetWeekly,
        Self::Tokens,
        Self::Requests,
    ];

    fn from_key(key: &str) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|bucket| bucket.key() == key)
            .ok_or_else(|| invalid("a switch threshold", format!("`{key}` names no bucket")))
    }

    fn key(self) -> &'static str {
        match self {
            Self::FiveHour => "unified5h",
            Self::Weekly => "unified7d",
            Self::FableWeekly => "unified7dFable",
            Self::SonnetWeekly => "unified7dSonnet",
            Self::Tokens => "tokens",
            Self::Requests => "requests",
        }
    }
}

/// The share of a bucket at which the pool moves off an account. Either one
/// share for every bucket, or a table of shares by bucket with an optional
/// default. On an account, a table without a default overrides only the
/// buckets it names.
///
/// Serialized in fixtures as a number or an object keyed by `default` and the
/// bucket names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct Threshold(Shares);

/// What a [`Threshold`] holds: one share, or a table.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shares {
    /// One share for every bucket.
    Uniform(f64),
    /// A share for each bucket named, and for the others `default` when it
    /// is set.
    Table {
        default: Option<f64>,
        buckets: Vec<(Bucket, f64)>,
    },
}

impl Threshold {
    /// The share or the table, for a replay that builds the domain's
    /// thresholds from them.
    pub(crate) fn shares(&self) -> &Shares {
        &self.0
    }

    /// One share for every bucket, written as a bare number.
    pub fn uniform(share: f64) -> Result<Self, Error> {
        Ok(Self(Shares::Uniform(check_share(share)?)))
    }

    /// A table with no entry yet, written as an object.
    pub fn per_bucket() -> Self {
        Self(Shares::Table {
            default: None,
            buckets: Vec::new(),
        })
    }

    /// The table with `default` for the buckets it does not name. A uniform
    /// threshold becomes a table.
    pub fn with_default(self, share: f64) -> Result<Self, Error> {
        let share = check_share(share)?;
        let buckets = self.into_buckets();
        Ok(Self(Shares::Table {
            default: Some(share),
            buckets,
        }))
    }

    /// The table with `share` for `bucket`, in place of any earlier entry. A
    /// uniform threshold becomes a table whose default is its share.
    pub fn with_bucket(self, bucket: Bucket, share: f64) -> Result<Self, Error> {
        let share = check_share(share)?;
        let default = match &self.0 {
            Shares::Uniform(share) => Some(*share),
            Shares::Table { default, .. } => *default,
        };
        let mut buckets = self.into_buckets();
        buckets.retain(|(have, _)| *have != bucket);
        buckets.push((bucket, share));
        // One order for one table, so that two equal tables compare equal.
        buckets.sort_by_key(|(bucket, _)| bucket.key());
        Ok(Self(Shares::Table { default, buckets }))
    }

    fn into_buckets(self) -> Vec<(Bucket, f64)> {
        match self.0 {
            Shares::Uniform(_) => Vec::new(),
            Shares::Table { buckets, .. } => buckets,
        }
    }

    fn to_json(&self) -> Value {
        match &self.0 {
            Shares::Uniform(share) => json!(share),
            Shares::Table { default, buckets } => {
                let mut table = Map::new();
                if let Some(share) = default {
                    table.insert("default".to_owned(), json!(share));
                }
                for (bucket, share) in buckets {
                    table.insert(bucket.key().to_owned(), json!(share));
                }
                Value::Object(table)
            }
        }
    }
}

impl TryFrom<Value> for Threshold {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self, Error> {
        let share = |value: &Value| {
            value
                .as_f64()
                .ok_or_else(|| invalid("a switch threshold", format!("{value} is not a number")))
        };
        match &value {
            Value::Number(_) => Self::uniform(share(&value)?),
            Value::Object(table) => {
                table
                    .iter()
                    .try_fold(Self::per_bucket(), |threshold, (key, value)| {
                        match key.as_str() {
                            "default" => threshold.with_default(share(value)?),
                            bucket => {
                                threshold.with_bucket(Bucket::from_key(bucket)?, share(value)?)
                            }
                        }
                    })
            }
            Value::Null | Value::Bool(_) | Value::String(_) | Value::Array(_) => Err(invalid(
                "a switch threshold",
                format!("{value} is neither a number nor a table"),
            )),
        }
    }
}

impl From<Threshold> for Value {
    fn from(threshold: Threshold) -> Value {
        threshold.to_json()
    }
}

/// A switch threshold must be a number above 0 and at most 1.
fn check_share(share: f64) -> Result<f64, Error> {
    if share.is_finite() && share > 0.0 && share <= 1.0 {
        Ok(share)
    } else {
        Err(invalid(
            "a switch threshold",
            format!("{share} is not above 0 and at most 1"),
        ))
    }
}

/// How requests are paced onto an account that has just become current.
///
/// Serialized in fixtures as `{ "enabled": false }`, or `enabled: true` with
/// the numbers that are set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct StormRamp(Ramping);

/// Whether a [`StormRamp`] paces requests, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ramping {
    /// No pacing.
    Off,
    /// Pacing with these numbers over the defaults.
    Paced(Ramp),
}

impl StormRamp {
    /// Whether it paces, and with which numbers, for a replay that builds the
    /// domain's ramp from them.
    pub(crate) fn ramping(self) -> Ramping {
        self.0
    }

    /// `{ "enabled": false }`: no pacing. A run whose requests overlap and
    /// that is not about storm control sets this.
    pub fn off() -> Self {
        Self(Ramping::Off)
    }

    /// Pacing with the values `ramp` states over the defaults. Every value
    /// must be above 0, and `pollMs` from 5 to 536870911.
    pub fn paced(ramp: Ramp) -> Result<Self, Error> {
        let numbers = [
            ramp.start_conc,
            ramp.step_conc,
            ramp.step_ms,
            ramp.window_ms,
        ];
        if numbers.iter().flatten().any(|&value| value == 0) {
            return Err(invalid("a storm ramp", "every number must be above 0"));
        }
        if ramp
            .poll_ms
            .is_some_and(|poll| !(POLL_MS_MIN..=POLL_MS_MAX).contains(&poll))
        {
            return Err(invalid(
                "a storm ramp",
                format!("pollMs must be from {POLL_MS_MIN} to {POLL_MS_MAX}"),
            ));
        }
        Ok(Self(Ramping::Paced(ramp)))
    }

    fn to_json(self) -> Value {
        match self.0 {
            Ramping::Off => json!({ "enabled": false }),
            Ramping::Paced(ramp) => {
                let mut table = Map::new();
                table.insert("enabled".to_owned(), json!(true));
                let fields = [
                    ("startConc", ramp.start_conc),
                    ("stepConc", ramp.step_conc),
                    ("stepMs", ramp.step_ms),
                    ("windowMs", ramp.window_ms),
                    ("pollMs", ramp.poll_ms),
                ];
                for (key, value) in fields {
                    if let Some(value) = value {
                        table.insert(key.to_owned(), json!(value));
                    }
                }
                Value::Object(table)
            }
        }
    }
}

impl TryFrom<Value> for StormRamp {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self, Error> {
        let refused = |detail: String| invalid("a storm ramp", detail);
        let table = value
            .as_object()
            .ok_or_else(|| refused(format!("{value} is not a table")))?;
        if table.get("enabled") == Some(&Value::Bool(false)) && table.len() == 1 {
            return Ok(Self::off());
        }
        if table.get("enabled") != Some(&Value::Bool(true)) {
            return Err(refused(format!("{value} is neither off nor paced")));
        }
        let mut ramp = Ramp::new();
        for (key, number) in table.iter().filter(|(key, _)| *key != "enabled") {
            let number = number
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .ok_or_else(|| refused(format!("`{key}` is not a whole number")))?;
            ramp = match key.as_str() {
                "startConc" => ramp.start_conc(number),
                "stepConc" => ramp.step_conc(number),
                "stepMs" => ramp.step_ms(number),
                "windowMs" => ramp.window_ms(number),
                "pollMs" => ramp.poll_ms(number),
                other => return Err(refused(format!("`{other}` is not a ramp setting"))),
            };
        }
        Self::paced(ramp)
    }
}

impl From<StormRamp> for Value {
    fn from(ramp: StormRamp) -> Value {
        ramp.to_json()
    }
}

/// Bounds for the fixture `pollMs` field.
const POLL_MS_MIN: u32 = 5;
const POLL_MS_MAX: u32 = 536_870_911;

/// The numbers of a paced storm ramp. A value left unset takes the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ramp {
    start_conc: Option<u32>,
    step_conc: Option<u32>,
    step_ms: Option<u32>,
    window_ms: Option<u32>,
    poll_ms: Option<u32>,
}

impl Ramp {
    /// Every number at its default.
    pub fn new() -> Self {
        Self::default()
    }

    /// `startConc`: requests let through at the moment of a switch.
    #[must_use]
    pub fn start_conc(mut self, requests: u32) -> Self {
        self.start_conc = Some(requests);
        self
    }

    /// `stepConc`: how many more each step lets through.
    #[must_use]
    pub fn step_conc(mut self, requests: u32) -> Self {
        self.step_conc = Some(requests);
        self
    }

    /// `stepMs`: the length of a step.
    #[must_use]
    pub fn step_ms(mut self, ms: u32) -> Self {
        self.step_ms = Some(ms);
        self
    }

    /// `windowMs`: how long after a switch the pacing lasts.
    #[must_use]
    pub fn window_ms(mut self, ms: u32) -> Self {
        self.window_ms = Some(ms);
        self
    }

    /// `pollMs`: how often a waiting request looks again.
    #[must_use]
    pub fn poll_ms(mut self, ms: u32) -> Self {
        self.poll_ms = Some(ms);
        self
    }

    /// `startConc` as set, `None` at its default.
    pub(crate) fn given_start_conc(&self) -> Option<u32> {
        self.start_conc
    }

    /// `stepConc` as set, `None` at its default.
    pub(crate) fn given_step_conc(&self) -> Option<u32> {
        self.step_conc
    }

    /// `stepMs` as set, `None` at its default.
    pub(crate) fn given_step_ms(&self) -> Option<u32> {
        self.step_ms
    }

    /// `windowMs` as set, `None` at its default.
    pub(crate) fn given_window_ms(&self) -> Option<u32> {
        self.window_ms
    }
}

/// Advisor eligibility policy for a scenario run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdvisorEligibility {
    /// `strict`, the default: an account must serve the advisor's model too.
    Strict,
    /// `prefer`: the advisor's model stops narrowing the pool when it would
    /// leave accounts unused.
    Prefer,
}

/// What one account of the pool is set to, beyond its name and tokens.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountSettings {
    priority: Option<u32>,
    threshold: Option<Threshold>,
    token_expires_at: Option<u64>,
}

impl AccountSettings {
    /// Nothing set.
    pub fn new() -> Self {
        Self::default()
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
        self.threshold = Some(threshold);
        self
    }

    /// `expiresAt`: when the account's access token expires, in seconds since
    /// the Unix epoch. Unset, it is a day after the config is written.
    #[must_use]
    pub fn token_expires_at(mut self, unix_secs: u64) -> Self {
        self.token_expires_at = Some(unix_secs);
        self
    }

    /// When the account's access token expires, in milliseconds since the
    /// Unix epoch, for a config written at `now_ms`.
    fn expires_at_ms(&self, now_ms: u64) -> u64 {
        self.token_expires_at
            .map_or(now_ms.saturating_add(TOKEN_LIFETIME_MS), |secs| {
                secs.saturating_mul(1000)
            })
    }
}

/// The pool-wide settings a run may change. One left unset is not written, so
/// the proxy uses its default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[must_use]
pub struct Settings {
    #[serde(
        rename = "switchThreshold",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    threshold: Option<Threshold>,
    #[serde(
        rename = "holdSeconds",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    hold_seconds: Option<u64>,
    #[serde(rename = "stormRamp", default, skip_serializing_if = "Option::is_none")]
    storm_ramp: Option<StormRamp>,
    #[serde(
        rename = "preferSoonestWeeklyReset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    prefer_soonest_weekly_reset: Option<bool>,
    #[serde(
        rename = "switchOnSessionReset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    switch_on_session_reset: Option<bool>,
    #[serde(
        rename = "advisorEligibility",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    advisor_eligibility: Option<AdvisorEligibility>,
    #[serde(
        rename = "messageThreads",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    message_threads: Option<bool>,
}

impl Settings {
    /// Every setting at its default.
    pub fn new() -> Self {
        Self::default()
    }

    /// `switchThreshold` for the pool. Default 0.98.
    pub fn switch_threshold(mut self, threshold: Threshold) -> Self {
        self.threshold = Some(threshold);
        self
    }

    /// `holdSeconds`: how long a request waits when no account can serve it.
    /// Default 0. Read at start only.
    pub fn hold_seconds(mut self, seconds: u64) -> Self {
        self.hold_seconds = Some(seconds);
        self
    }

    /// `stormRamp`. Default on. Read at start only.
    pub fn storm_ramp(mut self, ramp: StormRamp) -> Self {
        self.storm_ramp = Some(ramp);
        self
    }

    /// `preferSoonestWeeklyReset`. Default off.
    pub fn prefer_soonest_weekly_reset(mut self, on: bool) -> Self {
        self.prefer_soonest_weekly_reset = Some(on);
        self
    }

    /// `switchOnSessionReset`. Default on.
    pub fn switch_on_session_reset(mut self, on: bool) -> Self {
        self.switch_on_session_reset = Some(on);
        self
    }

    /// `advisorEligibility`. Default strict.
    pub fn advisor_eligibility(mut self, eligibility: AdvisorEligibility) -> Self {
        self.advisor_eligibility = Some(eligibility);
        self
    }

    /// `messageThreads`: whether the upstream keeps thread state. Tug forwards
    /// every thread `continue`, so `false` is refused when translating to Tug.
    pub fn message_threads(mut self, on: bool) -> Self {
        self.message_threads = Some(on);
        self
    }

    /// `switchThreshold` as set, `None` at its default.
    pub(crate) fn given_threshold(&self) -> Option<&Threshold> {
        self.threshold.as_ref()
    }

    /// `holdSeconds` as set, `None` at its default.
    pub(crate) fn given_hold_seconds(&self) -> Option<u64> {
        self.hold_seconds
    }

    /// `stormRamp` as set, `None` at its default.
    pub(crate) fn given_storm_ramp(&self) -> Option<StormRamp> {
        self.storm_ramp
    }

    /// `preferSoonestWeeklyReset` as set, `None` at its default.
    pub(crate) fn given_prefer_soonest_weekly_reset(&self) -> Option<bool> {
        self.prefer_soonest_weekly_reset
    }

    /// `switchOnSessionReset` as set, `None` at its default.
    pub(crate) fn given_switch_on_session_reset(&self) -> Option<bool> {
        self.switch_on_session_reset
    }

    /// `advisorEligibility` as set, `None` at its default.
    pub(crate) fn given_advisor_eligibility(&self) -> Option<AdvisorEligibility> {
        self.advisor_eligibility
    }
}

/// What a proxy under test starts with.
#[derive(Clone, Debug)]
#[must_use]
pub struct Config {
    upstream: Upstream,
    accounts: Vec<Account>,
    account_settings: Vec<(AccountId, AccountSettings)>,
    settings: Settings,
    seed: Seed,
}

impl Config {
    /// A config that forwards to `bench`, with the bench's accounts as the
    /// pool in the order the bench was started with, and every setting at its
    /// default.
    pub fn new(bench: &Bench) -> Self {
        Self {
            upstream: Upstream::Local(bench.upstream()),
            accounts: bench.accounts().to_vec(),
            account_settings: Vec::new(),
            settings: Settings::new(),
            seed: Seed::new(),
        }
    }

    /// The pool-wide settings, in place of any set before.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Forwards to `upstream` in place of the bench.
    pub fn upstream(mut self, upstream: Upstream) -> Self {
        self.upstream = upstream;
        self
    }

    /// `switchThreshold` for the pool. See [`Settings::switch_threshold`].
    pub fn switch_threshold(mut self, threshold: Threshold) -> Self {
        self.settings = self.settings.switch_threshold(threshold);
        self
    }

    /// `holdSeconds`. See [`Settings::hold_seconds`].
    pub fn hold_seconds(mut self, seconds: u64) -> Self {
        self.settings = self.settings.hold_seconds(seconds);
        self
    }

    /// `stormRamp`. See [`Settings::storm_ramp`].
    pub fn storm_ramp(mut self, ramp: StormRamp) -> Self {
        self.settings = self.settings.storm_ramp(ramp);
        self
    }

    /// `preferSoonestWeeklyReset`. See [`Settings::prefer_soonest_weekly_reset`].
    pub fn prefer_soonest_weekly_reset(mut self, on: bool) -> Self {
        self.settings = self.settings.prefer_soonest_weekly_reset(on);
        self
    }

    /// `switchOnSessionReset`. See [`Settings::switch_on_session_reset`].
    pub fn switch_on_session_reset(mut self, on: bool) -> Self {
        self.settings = self.settings.switch_on_session_reset(on);
        self
    }

    /// `advisorEligibility`. See [`Settings::advisor_eligibility`].
    pub fn advisor_eligibility(mut self, eligibility: AdvisorEligibility) -> Self {
        self.settings = self.settings.advisor_eligibility(eligibility);
        self
    }

    /// `messageThreads`. See [`Settings::message_threads`].
    pub fn message_threads(mut self, on: bool) -> Self {
        self.settings = self.settings.message_threads(on);
        self
    }

    /// `account`'s settings, in place of any set before. Refused for an
    /// account the pool does not have.
    pub fn account(mut self, account: &str, settings: AccountSettings) -> Result<Self, Error> {
        let id = AccountId::new(account);
        if !self.accounts.iter().any(|held| held.id == id) {
            return Err(invalid(
                "account settings",
                format!("the pool has no account `{account}`"),
            ));
        }
        self.account_settings.retain(|(have, _)| *have != id);
        self.account_settings.push((id, settings));
        Ok(self)
    }

    /// The quota readings the proxy starts with. Refused when it names an
    /// account the pool does not have.
    pub fn seed(mut self, seed: Seed) -> Result<Self, Error> {
        if let Some(stranger) = seed
            .accounts()
            .iter()
            .find(|seeded| !self.accounts.iter().any(|a| &a.id == seeded.account()))
        {
            return Err(invalid(
                "a seed",
                format!("the pool has no account `{}`", stranger.account()),
            ));
        }
        self.seed = seed;
        Ok(self)
    }

    fn settings_of(&self, id: &AccountId) -> AccountSettings {
        self.account_settings
            .iter()
            .find(|(have, _)| have == id)
            .map(|(_, settings)| settings.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn config(accounts: &[&str]) -> Config {
        Config {
            upstream: Upstream::Local(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                40_000,
            ))),
            accounts: accounts.iter().map(|id| Account::new(id)).collect(),
            account_settings: Vec::new(),
            settings: Settings::new(),
            seed: Seed::new(),
        }
    }

    #[test]
    fn thresholds_and_ramps_round_trip_as_json() {
        let uniform_to_table = Threshold::uniform(0.98)
            .unwrap()
            .with_bucket(Bucket::FableWeekly, 0.5)
            .unwrap();
        assert_eq!(
            uniform_to_table.to_json(),
            json!({ "default": 0.98, "unified7dFable": 0.5 })
        );
        let parsed: Threshold = serde_json::from_value(uniform_to_table.to_json()).unwrap();
        assert_eq!(parsed, uniform_to_table);
        assert_eq!(StormRamp::off().to_json(), json!({ "enabled": false }));
        let ramp = StormRamp::paced(Ramp::new().step_ms(100).window_ms(2_000).poll_ms(5)).unwrap();
        let parsed_ramp: StormRamp = serde_json::from_value(ramp.to_json()).unwrap();
        assert_eq!(parsed_ramp, ramp);
    }

    #[test]
    fn a_bad_threshold_or_ramp_is_refused() {
        for share in [0.0, -0.5, 1.01, f64::NAN] {
            assert!(Threshold::uniform(share).is_err(), "{share}");
        }
        assert!(StormRamp::paced(Ramp::new().step_ms(0)).is_err());
        assert!(StormRamp::paced(Ramp::new().poll_ms(4)).is_err());
        assert!(StormRamp::paced(Ramp::new().poll_ms(536_870_912)).is_err());
    }

    #[test]
    fn settings_for_an_account_outside_the_pool_are_refused() {
        assert!(config(&["a"]).account("b", AccountSettings::new()).is_err());
        let stranger = Seed::new().with(
            &AccountId::new("b"),
            tug_testkit::Window::Weekly,
            crate::seed::Reading::new(
                tug_testkit::Usage {
                    utilization: 0.1,
                    resets_at: 10,
                },
                1,
            )
            .unwrap(),
        );
        assert!(config(&["a"]).seed(stranger).is_err());
    }
}
