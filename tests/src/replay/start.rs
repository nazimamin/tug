//! Initial pool construction and in-memory persistence store for domain replay.
//!
//! Translates a scenario [`Part`] into `tug-domain` settings, accounts, and
//! seeded quota readings, and applies emitted [`Record`]s so restarts rebuild
//! identical state.

use std::collections::HashMap;
use std::time::Duration;

use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AccountThresholds, AdvisorEligibility,
    CreditsHold, Current, Entitlement, Family, Health, Model, ModelId, NewAccount, Overrides, Plan,
    Pool, Provider, Quota, Ramp, Ratio, Record, Restored, Saved, Seen, Settings, Thresholds, Time,
    Used, Window,
};

use crate::config::{self, Bucket, Ramping, Shares, StormRamp, Threshold};
use crate::error::{Error, invalid};
use crate::plan::{AccountPlan, Part, SeedReading, WindowName};

/// Default threshold for a bucket that no table names.
const DEFAULT_SHARE: f64 = 0.98;

/// Known model-to-family mapping for the twelve scripted scenarios.
///
/// Kept intentionally minimal so an unrecognized model fails replay explicitly
/// rather than guessing a family.
const FAMILIES: [(&str, Family); 2] = [
    ("claude-opus-5", Family::Opus),
    ("claude-fable-5", Family::Fable),
];

/// `id` as the domain's model, with its family from [`FAMILIES`].
pub(crate) fn model(id: &str) -> Result<Model, Error> {
    let family = FAMILIES
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, family)| *family)
        .ok_or_else(|| {
            invalid(
                "a model",
                format!("`{id}` has no family in the replay's table"),
            )
        })?;
    let id =
        ModelId::new(id).ok_or_else(|| invalid("a model", format!("`{id}` is no model ID")))?;
    Ok(Model::new(id, family))
}

/// The moment `seconds` after `t0`, which is before it for a negative count.
pub(crate) fn at(t0: Time, seconds: i64) -> Time {
    Time::from_millis(t0.as_millis().saturating_add(seconds.saturating_mul(1000)))
}

/// Maps a `tug_domain::Error` into [`Error::Invalid`] tagged with `what`.
fn map_domain_error(what: &'static str) -> impl FnOnce(tug_domain::Error) -> Error {
    move |error| invalid(what, error.to_string())
}

/// What a part starts from: the pool's settings, and each account as the
/// config names it, in config order. An account's ID is its place in that
/// order, from 1, and its name is the plan's ID for it.
#[derive(Debug)]
pub(crate) struct Start {
    settings: Settings,
    accounts: Vec<NewAccount>,
}

impl Start {
    /// The start of `part`.
    pub(crate) fn of(part: &Part) -> Result<Start, Error> {
        let accounts = part
            .accounts()
            .iter()
            .enumerate()
            .map(|(index, plan)| new_account(index, plan))
            .collect::<Result<_, _>>()?;
        Ok(Start {
            settings: settings(part.pool_settings())?,
            accounts,
        })
    }

    /// The account named `name`.
    pub(crate) fn id(&self, name: &str) -> Option<AccountId> {
        self.accounts
            .iter()
            .find(|account| account.name().as_str() == name)
            .map(NewAccount::id)
    }

    /// The name of the account `id`.
    pub(crate) fn name(&self, id: AccountId) -> Result<&str, Error> {
        self.accounts
            .iter()
            .find(|account| account.id() == id)
            .map(|account| account.name().as_str())
            .ok_or_else(|| Error::Script {
                detail: format!("the domain named an account {id} the part does not have"),
            })
    }
}

/// The account at `index` of the config, as `tug-config` would hand it over.
fn new_account(index: usize, plan: &AccountPlan) -> Result<NewAccount, Error> {
    let number = u64::try_from(index).map_or(u64::MAX, |index| index.saturating_add(1));
    let name = AccountName::new(plan.id()).map_err(map_domain_error("an account name"))?;
    Ok(NewAccount::new(
        AccountId::from(number),
        Provider::Anthropic,
        name,
        account_settings(plan)?,
        Plan::default(),
    ))
}

/// An account's own priority and thresholds from the scenario config.
pub(crate) fn account_settings(plan: &AccountPlan) -> Result<AccountSettings, Error> {
    let priority = i32::try_from(plan.given_priority().unwrap_or(0))
        .map_err(|_| invalid("a priority", "it does not fit an i32"))?;
    Ok(AccountSettings::new(
        priority,
        account_thresholds(plan.given_threshold())?,
    ))
}

/// The pool's settings from the scenario config. `messageThreads` has no
/// counterpart because Tug forwards every thread `continue`, and
/// `stormRamp.pollMs` has none because `admit` names the moment to ask again.
pub(crate) fn settings(given: &config::Settings) -> Result<Settings, Error> {
    let advisor = match given.given_advisor_eligibility() {
        None | Some(config::AdvisorEligibility::Strict) => AdvisorEligibility::Strict,
        Some(config::AdvisorEligibility::Prefer) => AdvisorEligibility::Prefer,
    };
    Ok(Settings::new(
        pool_thresholds(given.given_threshold())?,
        advisor,
        given.given_prefer_soonest_weekly_reset().unwrap_or(false),
        given.given_switch_on_session_reset().unwrap_or(true),
        Duration::from_secs(given.given_hold_seconds().unwrap_or(0)),
        ramp(given.given_storm_ramp())?,
    ))
}

fn ratio(share: f64) -> Result<Ratio, Error> {
    Ratio::new(share).map_err(map_domain_error("a switch threshold"))
}

/// Looks up `bucket`'s threshold share, rejecting API-key-only buckets.
fn bucket_threshold(buckets: &[(Bucket, f64)], bucket: Bucket) -> Result<Option<Ratio>, Error> {
    if let Some((api, _)) = buckets
        .iter()
        .find(|(have, _)| matches!(have, Bucket::Tokens | Bucket::Requests))
    {
        return Err(invalid(
            "a switch threshold",
            format!("{api:?} is an API key's bucket, and the replay has no API key"),
        ));
    }
    buckets
        .iter()
        .find(|(have, _)| *have == bucket)
        .map(|(_, share)| ratio(*share))
        .transpose()
}

/// Extracts all four subscription bucket thresholds in domain order.
fn all_bucket_thresholds(buckets: &[(Bucket, f64)]) -> Result<[Option<Ratio>; 4], Error> {
    Ok([
        bucket_threshold(buckets, Bucket::FiveHour)?,
        bucket_threshold(buckets, Bucket::Weekly)?,
        bucket_threshold(buckets, Bucket::FableWeekly)?,
        bucket_threshold(buckets, Bucket::SonnetWeekly)?,
    ])
}

/// Converts a pool-level [`Threshold`] into `tug_domain::Thresholds`.
fn pool_thresholds(given: Option<&Threshold>) -> Result<Thresholds, Error> {
    let Some(given) = given else {
        return Ok(Thresholds::default());
    };
    match given.shares() {
        Shares::Uniform(share) => Ok(Thresholds::new(ratio(*share)?, None, None, None, None)),
        Shares::Table { default, buckets } => {
            let [five_hour, weekly, fable, sonnet] = all_bucket_thresholds(buckets)?;
            let default = ratio(default.unwrap_or(DEFAULT_SHARE))?;
            Ok(Thresholds::new(default, five_hour, weekly, fable, sonnet))
        }
    }
}

/// Converts a per-account [`Threshold`] into `tug_domain::AccountThresholds`.
fn account_thresholds(given: Option<&Threshold>) -> Result<AccountThresholds, Error> {
    let Some(given) = given else {
        return Ok(AccountThresholds::Inherit);
    };
    match given.shares() {
        Shares::Uniform(share) => Ok(AccountThresholds::All(ratio(*share)?)),
        Shares::Table { default, buckets } => {
            let [five_hour, weekly, fable, sonnet] = all_bucket_thresholds(buckets)?;
            let default = default.map(ratio).transpose()?;
            let table = Overrides::new(default, five_hour, weekly, fable, sonnet);
            Ok(AccountThresholds::Some(table))
        }
    }
}

/// Converts a scenario [`StormRamp`] into `tug_domain::Ramp`.
fn ramp(given: Option<StormRamp>) -> Result<Ramp, Error> {
    let default = Ramp::default();
    let built = match given.map(StormRamp::ramping) {
        None => return Ok(default),
        Some(Ramping::Off) => Ramp::new(
            false,
            default.start(),
            default.step(),
            default.every(),
            default.window(),
        ),
        Some(Ramping::Paced(paced)) => {
            let count = |given: Option<u32>, default: f64| given.map_or(default, f64::from);
            let length = |given: Option<u32>, default: Duration| {
                given.map_or(default, |ms| Duration::from_millis(u64::from(ms)))
            };
            Ramp::new(
                true,
                count(paced.given_start_conc(), default.start()),
                count(paced.given_step_conc(), default.step()),
                length(paced.given_step_ms(), default.every()),
                length(paced.given_window_ms(), default.window()),
            )
        }
    };
    built.map_err(map_domain_error("a storm ramp"))
}

/// Persisted state kept for one account in the replay store.
#[derive(Debug, Clone, Default)]
struct AccountSnapshot {
    quota: Quota,
    health: Health,
    entitlement: Option<Entitlement>,
    billing_until: Option<Time>,
    credits: Vec<CreditsHold>,
}

/// In-memory persistence model updated from emitted [`Record`]s during replay.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    kept: HashMap<AccountId, AccountSnapshot>,
    current: Current,
}

impl Store {
    /// Initializes a replay store from `part`'s seeded quota readings and no active account.
    pub(crate) fn seeded(part: &Part, start: &Start, t0: Time) -> Result<Store, Error> {
        let mut kept = HashMap::new();
        for (plan, account) in part.accounts().iter().zip(&start.accounts) {
            let quota = seeded_quota(plan.seed_readings(), t0)?;
            kept.insert(
                account.id(),
                AccountSnapshot {
                    quota,
                    ..AccountSnapshot::default()
                },
            );
        }
        Ok(Store {
            kept,
            current: Current::None,
        })
    }

    /// Applies `records` in order. A record of an operator's command is
    /// refused: no step of a replay gives one, so one would be a finding.
    pub(crate) fn apply(&mut self, records: &[Record]) -> Result<(), Error> {
        records.iter().try_for_each(|record| self.apply_one(record))
    }

    fn apply_one(&mut self, record: &Record) -> Result<(), Error> {
        match record {
            Record::Quota { account, quota } => self.kept(*account)?.quota = quota.clone(),
            Record::Rests {
                account,
                health,
                entitlement,
                billing_until,
                credits,
                model_denials: _,
            } => {
                let kept = self.kept(*account)?;
                kept.health = health.clone();
                kept.entitlement = entitlement.clone();
                kept.billing_until = *billing_until;
                kept.credits = credits.clone();
            }
            Record::Current { current, .. } => self.current = *current,
            Record::Added(_)
            | Record::Removed(_)
            | Record::Renamed { .. }
            | Record::Disabled { .. }
            | Record::Cordoned { .. }
            | Record::RuleSaved(_)
            | Record::RuleRemoved { .. }
            | Record::Plan { .. }
            | Record::SubscriptionLost { .. } => {
                return Err(Error::Script {
                    detail: format!(
                        "the pool emitted {record:?}, a record no replay step asks for"
                    ),
                });
            }
        }
        Ok(())
    }

    fn kept(&mut self, account: AccountId) -> Result<&mut AccountSnapshot, Error> {
        self.kept.get_mut(&account).ok_or_else(|| Error::Script {
            detail: format!("the pool emitted a record for an account {account} it does not have"),
        })
    }

    /// Rebuilds a [`Pool`] at `now` from persisted snapshots and applies startup records.
    pub(crate) fn open(&mut self, start: &Start, now: Time) -> Result<Pool, Error> {
        let accounts = start
            .accounts
            .iter()
            .map(|new| {
                let kept = self.kept.get(&new.id()).cloned().unwrap_or_default();
                let saved = Saved::new(
                    kept.quota,
                    kept.health,
                    kept.entitlement,
                    kept.billing_until,
                    kept.credits,
                );
                Account::restore(new.clone(), false, saved)
            })
            .collect();
        let restored = [Restored::new(self.current), Restored::default()];
        let (pool, changes) = Pool::new(start.settings, accounts, restored, now)
            .map_err(map_domain_error("the pool a part starts with"))?;
        self.apply(&changes.records)?;
        Ok(pool)
    }
}

/// Converts seeded readings into a `tug_domain::Quota` with window-stated flags.
fn seeded_quota(seed: &[SeedReading], t0: Time) -> Result<Quota, Error> {
    let window = |name: WindowName| -> Result<Window, Error> {
        let Some(reading) = seed.iter().find(|reading| reading.window() == name) else {
            return Ok(Window::default());
        };
        let used =
            Used::new(reading.utilization()).map_err(map_domain_error("a seeded reading"))?;
        let seen = Seen::new(used, at(t0, reading.seen_in()));
        Ok(Window::new(Some(seen), Some(at(t0, reading.resets_in()))))
    };
    let named = |name: WindowName| seed.iter().any(|reading| reading.window() == name);
    let (five_hour, weekly) = (named(WindowName::FiveHour), named(WindowName::Weekly));
    let stated = five_hour || weekly;
    Ok(Quota::default()
        .with_five_hour(window(WindowName::FiveHour)?)
        .with_weekly(window(WindowName::Weekly)?)
        .with_fable(window(WindowName::FableWeekly)?)
        .with_five_hour_stated(stated.then_some(five_hour))
        .with_weekly_stated(stated.then_some(weekly)))
}
