//! Initial quota state seeded into a proxy before a scenario run starts.
//!
//! Seeding skips the cold-start probe walk across unknown accounts and lets
//! scenarios start from aged states such as a 31-minute-old spent Fable
//! reading. Serialized into `tug::serve::Seed` for empty state directories.

use tug_testkit::{Account, AccountId, Usage, Window};

use crate::error::{Error, invalid};

/// One window as a proxy last read it: the reading and when it was read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    usage: Usage,
    seen_at: u64,
}

impl Reading {
    /// The window at `usage`, read at `seen_at`, in seconds since the Unix
    /// epoch. A utilization that is negative or not a number is refused. It may
    /// pass 1.0: a spent Fable window reads 1.01.
    pub fn new(usage: Usage, seen_at: u64) -> Result<Self, Error> {
        if usage.utilization.is_finite() && usage.utilization >= 0.0 {
            Ok(Self { usage, seen_at })
        } else {
            Err(invalid(
                "a seeded reading",
                format!("utilization {} is not a share", usage.utilization),
            ))
        }
    }

    /// The share used and when the window resets.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// When the window was read, in seconds since the Unix epoch.
    pub fn seen_at(&self) -> u64 {
        self.seen_at
    }
}

/// The readings of one account.
#[derive(Clone, Debug, PartialEq)]
pub struct SeededAccount {
    account: AccountId,
    readings: Vec<(Window, Reading)>,
}

impl SeededAccount {
    /// The account the readings belong to.
    pub fn account(&self) -> &AccountId {
        &self.account
    }

    /// Each window with its reading, one reading for each window.
    pub fn readings(&self) -> &[(Window, Reading)] {
        &self.readings
    }

    fn reading(&self, window: Window) -> Option<Reading> {
        self.readings
            .iter()
            .find(|(have, _)| *have == window)
            .map(|(_, reading)| *reading)
    }
}

/// Quota readings for some accounts of a pool. An account with no reading
/// starts unknown, as it would without a seed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seed {
    accounts: Vec<SeededAccount>,
}

impl Seed {
    /// A seed with no readings.
    pub fn new() -> Self {
        Self::default()
    }

    /// The seed with `account`'s `window` read as `reading`, in place of any
    /// earlier reading of that window.
    #[must_use]
    pub fn with(mut self, account: &AccountId, window: Window, reading: Reading) -> Self {
        if let Some(held) = self.accounts.iter_mut().find(|a| &a.account == account) {
            held.readings.retain(|(have, _)| *have != window);
            held.readings.push((window, reading));
        } else {
            self.accounts.push(SeededAccount {
                account: account.clone(),
                readings: vec![(window, reading)],
            });
        }
        self
    }

    /// The seeded accounts, in the order they were first named.
    pub fn accounts(&self) -> &[SeededAccount] {
        &self.accounts
    }

    /// Whether the seed holds no reading.
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// Tug's seed for the pool `accounts`, in their order: the IDs 1, 2, 3
    /// and on, the harness's names for the accounts, their made-up tokens and
    /// expiry, and this seed's readings with the time each was seen. The
    /// harness counts in seconds and the seed file in milliseconds
    /// (`crates/tug/src/serve/seed.rs`).
    /// Refused when a reading belongs to an account outside `accounts`, which
    /// the seed would otherwise drop.
    pub(crate) fn tug(&self, accounts: &[Login<'_>]) -> Result<tug::serve::Seed, Error> {
        let pooled = |id: &AccountId| accounts.iter().any(|login| &login.account.id == id);
        if let Some(stranger) = self.accounts.iter().find(|seeded| !pooled(&seeded.account)) {
            return Err(invalid(
                "a seed",
                format!("the pool has no account `{}`", stranger.account),
            ));
        }
        Ok(tug::serve::Seed {
            version: tug::serve::Seed::VERSION,
            accounts: (1..)
                .zip(accounts)
                .map(|(id, login)| self.tug_account(id, login))
                .collect(),
        })
    }

    fn tug_account(&self, id: u64, login: &Login<'_>) -> tug::serve::SeedAccount {
        let account = login.account;
        let seeded = self
            .accounts
            .iter()
            .find(|seeded| seeded.account == account.id);
        let reading = |window| seeded.and_then(|seeded| seeded.reading(window));
        tug::serve::SeedAccount {
            id,
            name: account.id.as_str().to_owned(),
            provider: None,
            codex_account_id: None,
            codex_plan_type: None,
            access_token: account.access_token.clone(),
            refresh_token: Some(account.refresh_token.clone()),
            expires_at: signed(login.expires_at_ms),
            five_hour: reading(Window::FiveHour).map(tug_reading),
            weekly: reading(Window::Weekly).map(tug_reading),
            fable: reading(Window::FableWeekly).map(tug_reading),
        }
    }
}

/// One account of a pool as Tug's seed hands it over: the account the bench
/// knows, whose tokens the seed carries, and when its access token expires.
pub(crate) struct Login<'a> {
    pub(crate) account: &'a Account,
    /// In milliseconds since the Unix epoch.
    pub(crate) expires_at_ms: u64,
}

/// A reading as Tug's seed holds it: every time in milliseconds.
fn tug_reading(reading: Reading) -> tug::serve::SeedReading {
    tug::serve::SeedReading {
        used: reading.usage.utilization,
        resets_at: Some(signed(millis(reading.usage.resets_at))),
        seen_at: signed(millis(reading.seen_at)),
    }
}

/// Milliseconds as the seed file's signed field holds them. No moment the
/// harness writes comes near the end of an `i64`.
fn signed(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

fn millis(seconds: u64) -> u64 {
    seconds.saturating_mul(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(utilization: f64, resets_at: u64) -> Usage {
        Usage {
            utilization,
            resets_at,
        }
    }

    #[test]
    fn a_later_reading_of_a_window_replaces_the_earlier_one() {
        let a = AccountId::new("a");
        let first = Reading::new(usage(0.2, 10), 1).unwrap();
        let second = Reading::new(usage(0.5, 20), 2).unwrap();
        let seed = Seed::new()
            .with(&a, Window::FiveHour, first)
            .with(&a, Window::FiveHour, second);
        assert_eq!(seed.accounts()[0].readings(), [(Window::FiveHour, second)]);
    }

    #[test]
    fn a_reading_of_an_account_outside_tugs_pool_is_refused() {
        let a = Account::new("a");
        let pool = [Login {
            account: &a,
            expires_at_ms: 1_000,
        }];
        let reading = Reading::new(usage(0.2, 10), 1).unwrap();
        let held = Seed::new().with(&a.id, Window::Weekly, reading);
        let stranger = held
            .clone()
            .with(&AccountId::new("b"), Window::Weekly, reading);

        assert!(held.tug(&pool).is_ok());
        let outcome = stranger.tug(&pool);
        assert!(matches!(outcome, Err(Error::Invalid { .. })), "{outcome:?}");
    }

    #[test]
    fn a_reading_that_is_not_a_share_is_refused() {
        for utilization in [-0.1, f64::NAN, f64::INFINITY] {
            assert!(Reading::new(usage(utilization, 10), 1).is_err());
        }
    }
}
