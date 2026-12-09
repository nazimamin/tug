//! Translation of typed scenario settings into Tug's TOML config and JSON seed.
//!
//! Output TOML is validated with `tug-config` before returning so invalid
//! values fail immediately instead of during server startup. Two fixture
//! fields have no `tug-config` key:
//!
//! - `messageThreads`: Tug always forwards thread `continue` requests, so
//!   `false` is rejected.
//! - `stormRamp.pollMs`: ignored because Tug's admission control computes exact
//!   retry times.

use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, value};

use super::{
    AccountSettings, AdvisorEligibility, Bucket, Config, InvalidHost, Ramping, Settings, Shares,
    StormRamp, Threshold, Upstream,
};
use crate::error::{Error, invalid};
use crate::guard;
use crate::seed::Login;

/// The path of the fake's token endpoint (`crates/tug-testkit/src/state.rs`),
/// which the bench's recorder names a refresh. Tug sends a refresh to the
/// whole address `test.token_endpoint` names, so the path goes with it.
const TOKEN_PATH: &str = "/v1/oauth/token";

impl Config {
    /// Tug's config file, as TOML: `testing = true`, the pool's settings and
    /// each account's priority and threshold by their Tug keys,
    /// `proxy.port = 0`, and the `[test]` table: the bench as the upstream
    /// and as the token endpoint, leave to reach this machine, and `seed`
    /// when one is given.
    /// Refused for a setting Tug has no key for (see the module comment), an
    /// upstream off this machine or on the owner's port, and a value
    /// `tug-config` refuses.
    pub fn tug_toml(&self, seed: Option<&Path>) -> Result<String, Error> {
        self.refuse_what_tug_has_no_key_for()?;
        let mut doc = DocumentMut::new();
        doc["testing"] = value(true);
        doc["pool"] = Item::Table(pool(&self.settings)?);
        let mut proxy = Table::new();
        proxy["port"] = value(0_i64);
        doc["proxy"] = Item::Table(proxy);
        if let Some(accounts) = self.tug_accounts()? {
            doc["accounts"] = Item::Table(accounts);
        }
        doc["test"] = Item::Table(self.test_table(seed)?);
        let text = doc.to_string();
        text.parse::<tug_config::Config>()
            .map_err(|error| invalid("Tug's config", error.to_string()))?;
        Ok(text)
    }

    /// Tug's seed for this pool, written at `now_ms`: the accounts in the
    /// order the bench was started with, each with its tokens and their
    /// expiry, and the readings this config's [`Seed`](crate::Seed) holds. A
    /// token whose expiry the run does not set ends a day after `now_ms`.
    pub fn tug_seed(&self, now_ms: u64) -> Result<tug::serve::Seed, Error> {
        let logins: Vec<Login<'_>> = self
            .accounts
            .iter()
            .map(|account| Login {
                account,
                expires_at_ms: self.settings_of(&account.id).expires_at_ms(now_ms),
            })
            .collect();
        self.seed.tug(&logins)
    }

    fn refuse_what_tug_has_no_key_for(&self) -> Result<(), Error> {
        let refused = |detail: String| Err(invalid("a setting for Tug", detail));
        if self.settings.message_threads == Some(false) {
            return refused(
                "`messageThreads: false` refuses a thread `continue`, and Tug forwards every one"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// `[accounts.<name>]` for each account with a priority or a threshold
    /// of its own, or `None` when none has.
    fn tug_accounts(&self) -> Result<Option<Table>, Error> {
        let mut accounts = Table::new();
        accounts.set_implicit(true);
        for (id, settings) in &self.account_settings {
            if let Some(table) = account(settings)? {
                accounts[id.as_str()] = Item::Table(table);
            }
        }
        Ok((!accounts.is_empty()).then_some(accounts))
    }

    /// The `[test]` table. With an upstream that exists nowhere, the token
    /// endpoint is there too, so that a refresh can never fall back to the
    /// provider's own endpoint.
    fn test_table(&self, seed: Option<&Path>) -> Result<Table, Error> {
        let origin = match &self.upstream {
            Upstream::Local(addr) => {
                guard::refuse_address(*addr, "the upstream")?;
                format!("http://{addr}")
            }
            Upstream::Nowhere(InvalidHost(host)) => format!("http://{host}"),
        };
        let mut test = Table::new();
        test["upstream"] = value(origin.as_str());
        test["allow_loopback"] = value(true);
        test["token_endpoint"] = value(format!("{origin}{TOKEN_PATH}"));
        if let Some(path) = seed {
            let path = path
                .to_str()
                .ok_or_else(|| invalid("the seed's path", "it is not UTF-8"))?;
            test["seed"] = value(path);
        }
        Ok(test)
    }
}

/// `[pool]` for Tug in scenario runs. Always writes `quota_probe_seconds = 0`
/// so the server stays passive unless a run turns periodic probing on.
fn pool(settings: &Settings) -> Result<Table, Error> {
    let advisor = settings
        .advisor_eligibility
        .map(|eligibility| match eligibility {
            AdvisorEligibility::Strict => value("strict"),
            AdvisorEligibility::Prefer => value("prefer"),
        });
    let entries = [
        (
            "switch_threshold",
            settings.threshold.as_ref().map(threshold).transpose()?,
        ),
        ("hold_seconds", settings.hold_seconds.map(whole)),
        (
            "prefer_soonest_weekly_reset",
            settings.prefer_soonest_weekly_reset.map(value),
        ),
        (
            "switch_on_session_reset",
            settings.switch_on_session_reset.map(value),
        ),
        ("advisor_eligibility", advisor),
        ("quota_probe_seconds", Some(value(0_i64))),
        ("storm_ramp", settings.storm_ramp.map(storm_ramp)),
    ];
    let mut pool = Table::new();
    for (key, item) in entries {
        if let Some(item) = item {
            pool[key] = item;
        }
    }
    Ok(pool)
}

/// One account's table, or `None` when it sets nothing Tug's config holds.
/// Its token's expiry goes into the seed.
fn account(settings: &AccountSettings) -> Result<Option<Table>, Error> {
    let mut table = Table::new();
    table.set_implicit(true);
    if let Some(priority) = settings.priority {
        table["priority"] = value(i64::from(priority));
    }
    if let Some(given) = &settings.threshold {
        table["switch_threshold"] = threshold(given)?;
    }
    Ok((!table.is_empty()).then_some(table))
}

/// A threshold as one number, or as a table by Tug's bucket names.
fn threshold(threshold: &Threshold) -> Result<Item, Error> {
    match threshold.shares() {
        Shares::Uniform(share) => Ok(value(*share)),
        Shares::Table { default, buckets } => {
            let mut table = Table::new();
            if let Some(share) = default {
                table["default"] = value(*share);
            }
            for (bucket, share) in buckets {
                table[bucket_key(*bucket)?] = value(*share);
            }
            Ok(Item::Table(table))
        }
    }
}

/// A bucket's key in Tug's threshold table (`crates/tug-config/src/lib.rs`).
/// Every account in the twelve routing scenarios is a subscription login, so
/// API-key rate buckets are refused here.
fn bucket_key(bucket: Bucket) -> Result<&'static str, Error> {
    match bucket {
        Bucket::FiveHour => Ok("unified5h"),
        Bucket::Weekly => Ok("unified7d"),
        Bucket::SonnetWeekly => Ok("unified7d_sonnet"),
        Bucket::FableWeekly => Ok("unified7d_fable"),
        Bucket::Tokens | Bucket::Requests => Err(invalid(
            "a setting for Tug",
            format!(
                "`{}` is an API key's bucket, and Tug's thresholds have none",
                bucket.key()
            ),
        )),
    }
}

/// `[pool.storm_ramp]`: off, or on with the numbers the run sets.
fn storm_ramp(ramp: StormRamp) -> Item {
    let mut table = Table::new();
    match ramp.ramping() {
        Ramping::Off => table["enabled"] = value(false),
        Ramping::Paced(paced) => {
            table["enabled"] = value(true);
            let numbers = [
                ("start", paced.start_conc),
                ("step", paced.step_conc),
                ("step_ms", paced.step_ms),
                ("window_ms", paced.window_ms),
            ];
            for (key, number) in numbers {
                if let Some(number) = number {
                    table[key] = value(i64::from(number));
                }
            }
        }
    }
    Item::Table(table)
}

/// A whole number as TOML holds it. One past what TOML holds is past every
/// limit of Tug's too, which the check in [`Config::tug_toml`] refuses.
fn whole(number: u64) -> Item {
    value(i64::try_from(number).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use std::path::PathBuf;

    use serde_json::json;
    use tug_domain::{AccountName, Time, Used};
    use tug_testkit::Account;

    use super::*;
    use crate::bench::Bench;
    use crate::config::Ramp;
    use crate::plan::{AccountPlan, Part, WindowName};
    use crate::replay::{account_settings, pool_settings};
    use crate::runs;

    /// Each part's start, in Unix seconds. Any moment would do.
    const BASE: u64 = 1_800_000_000;
    /// When the seed is written: the start, in milliseconds.
    const NOW_MS: u64 = BASE * 1000;
    /// The expiry of a token a plan says nothing of: a day after the seed is
    /// written.
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    /// The seed path the config names. The config is only read here, so the
    /// file is never written.
    fn seed_path() -> PathBuf {
        std::env::temp_dir().join("tug-harness-seed.json")
    }

    /// `part`'s config against a bench of its own.
    async fn config_of(part: &Part) -> (Bench, Config) {
        let bench = Bench::start(part.bench_accounts(BASE)).await.unwrap();
        let config = part.config(&bench, BASE).unwrap();
        (bench, config)
    }

    /// What Tug reads from the config the harness writes for it.
    fn read_by_tug(config: &Config) -> tug_config::Config {
        let text = config.tug_toml(Some(&seed_path())).unwrap();
        text.parse()
            .unwrap_or_else(|error| panic!("{text}\n{error}"))
    }

    /// Asserts that Tug reads `part`'s pool and account settings from its
    /// config as the replay maps them, so Tug's domain starts from the same
    /// values the pure domain replay uses.
    fn assert_read_as_replayed(part: &Part, read: &tug_config::Config) {
        let pool = pool_settings(part.pool_settings()).unwrap();
        assert_eq!(read.pool(), &pool, "part {}", part.label());
        for plan in part.accounts() {
            let own = read.account(&AccountName::new(plan.id()).unwrap());
            let replayed = account_settings(plan).unwrap();
            assert_eq!(
                (own.priority(), own.thresholds()),
                (replayed.priority(), replayed.thresholds()),
                "part {} account {}",
                part.label(),
                plan.id()
            );
        }
    }

    /// A part that sets every setting Tug has a key for, each away from its
    /// default, and the two it is given no key for.
    fn every_setting() -> Part {
        let pool_threshold = Threshold::per_bucket()
            .with_default(0.95)
            .and_then(|t| t.with_bucket(Bucket::FiveHour, 0.97))
            .and_then(|t| t.with_bucket(Bucket::Weekly, 0.9))
            .and_then(|t| t.with_bucket(Bucket::SonnetWeekly, 0.85))
            .and_then(|t| t.with_bucket(Bucket::FableWeekly, 0.8))
            .unwrap();
        let ramp = Ramp::new()
            .start_conc(2)
            .step_conc(3)
            .step_ms(400)
            .window_ms(5_000)
            .poll_ms(5);
        let settings = Settings::new()
            .switch_threshold(pool_threshold)
            .hold_seconds(600)
            .storm_ramp(StormRamp::paced(ramp).unwrap())
            .prefer_soonest_weekly_reset(true)
            .switch_on_session_reset(false)
            .advisor_eligibility(AdvisorEligibility::Prefer)
            .message_threads(true);
        let fable_only = Threshold::per_bucket()
            .with_bucket(Bucket::FableWeekly, 0.6)
            .unwrap();
        let with_default = Threshold::per_bucket()
            .with_default(0.7)
            .and_then(|t| t.with_bucket(Bucket::FiveHour, 0.75))
            .unwrap();
        let accounts = vec![
            AccountPlan::new("a")
                .priority(2)
                .switch_threshold(Threshold::uniform(0.5).unwrap()),
            AccountPlan::new("b")
                .priority(0)
                .switch_threshold(fable_only),
            AccountPlan::new("c").switch_threshold(with_default),
            AccountPlan::new("d"),
        ];
        Part::new("every-setting", accounts).settings(settings)
    }

    #[tokio::test]
    async fn every_setting_tug_has_a_key_for_is_read_back_as_the_replay_maps_it() {
        let part = every_setting();
        let (bench, config) = config_of(&part).await;

        let read = read_by_tug(&config);

        assert_read_as_replayed(&part, &read);
        // Each value differs from Tug's default, so none of the above holds
        // by a key left unwritten.
        let default = tug_domain::Settings::default();
        let pool = read.pool();
        assert_ne!(pool.thresholds(), default.thresholds());
        assert_ne!(pool.hold(), default.hold());
        assert_ne!(pool.ramp(), default.ramp());
        assert_ne!(pool.advisor(), default.advisor());
        assert_ne!(
            pool.prefer_soonest_weekly_reset(),
            default.prefer_soonest_weekly_reset()
        );
        assert_ne!(
            pool.switch_on_session_reset(),
            default.switch_on_session_reset()
        );
        let names = ["a", "b", "c"].map(|name| AccountName::new(name).unwrap());
        assert!(
            names
                .iter()
                .all(|name| read.account(name).thresholds() != Default::default())
        );
        assert_eq!(read.account(&names[0]).priority(), 2);

        // The proxy on a port of the system's choice, on this machine, and
        // the bench as both the upstream and the token endpoint.
        assert_eq!(read.proxy().listen().port(), 0);
        assert!(read.proxy().listen().ip().is_loopback());
        let testing = read.testing().unwrap();
        let bench_addr = bench.upstream().to_string();
        assert_eq!(
            testing
                .upstream()
                .map(|uri| (uri.scheme_str(), uri.authority().map(|a| a.as_str()))),
            Some((Some("http"), Some(bench_addr.as_str())))
        );
        assert_eq!(
            testing.token_endpoint().map(ToString::to_string),
            Some(format!("http://{bench_addr}/v1/oauth/token"))
        );
        assert!(testing.allow_loopback());
        assert_eq!(testing.seed(), Some(seed_path().as_path()));
    }

    #[tokio::test]
    async fn the_settings_of_each_of_the_twelve_runs_are_read_back_as_the_replay_maps_them() {
        for plan in runs::all().unwrap() {
            for part in plan.parts() {
                let (_bench, config) = config_of(part).await;
                let read = read_by_tug(&config);
                assert_read_as_replayed(part, &read);
            }
        }
    }

    #[tokio::test]
    async fn a_setting_tug_has_no_key_for_or_a_value_it_refuses_is_refused() {
        let bench = Bench::start(vec![Account::new("a")]).await.unwrap();
        let base = || Config::new(&bench);
        let on_account = |settings: AccountSettings| base().account("a", settings).unwrap();
        let api_key = |bucket| Threshold::per_bucket().with_bucket(bucket, 0.5).unwrap();
        let invalid = [
            ("threads refused", base().message_threads(false)),
            (
                "an API key's bucket",
                base().switch_threshold(api_key(Bucket::Tokens)),
            ),
            (
                "an API key's bucket on an account",
                on_account(AccountSettings::new().switch_threshold(api_key(Bucket::Requests))),
            ),
            (
                "a hold past Tug's limit",
                base().hold_seconds(u64::from(u32::MAX) + 1),
            ),
        ];
        for (what, config) in invalid {
            let outcome = config.tug_toml(None);
            assert!(
                matches!(outcome, Err(Error::Invalid { .. })),
                "{what}: {outcome:?}"
            );
        }
        let hold = base().hold_seconds(u64::from(u32::MAX) + 1).tug_toml(None);
        assert!(
            hold.as_ref()
                .is_err_and(|error| error.to_string().contains("pool.hold_seconds")),
            "{hold:?}"
        );

        let owner = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, guard::OWNER_PORT));
        let outcome = base().upstream(Upstream::Local(owner)).tug_toml(None);
        assert!(
            matches!(outcome, Err(Error::OwnerPort { .. })),
            "{outcome:?}"
        );
        let elsewhere = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 8080));
        let outcome = base().upstream(Upstream::Local(elsewhere)).tug_toml(None);
        assert!(
            matches!(outcome, Err(Error::NotLoopback { .. })),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn an_upstream_that_exists_nowhere_takes_the_token_endpoint_with_it() {
        let bench = Bench::start(vec![Account::new("a")]).await.unwrap();
        let host = "tug-harness-upstream.invalid";
        let nowhere = Upstream::Nowhere(InvalidHost::new(host).unwrap());
        let config = Config::new(&bench).upstream(nowhere);

        let read: tug_config::Config = config.tug_toml(None).unwrap().parse().unwrap();

        let testing = read.testing().unwrap();
        assert_eq!(testing.upstream().and_then(|uri| uri.host()), Some(host));
        assert_eq!(
            testing.token_endpoint().map(ToString::to_string),
            Some(format!("http://{host}/v1/oauth/token"))
        );
        assert_eq!(testing.seed(), None);
    }

    /// `seed` as the file `tug serve` reads, read back as its reader reads
    /// it (`crates/tug/src/serve/seed.rs`): the version first, then the whole
    /// into `tug`'s own type, which refuses a field it does not know, then
    /// each account through the constructors `check` builds it with. That
    /// reader and `check` are private to `tug`, so this repeats their steps.
    fn read_as_tug_does(seed: &tug::serve::Seed) -> tug::serve::Seed {
        let bytes = serde_json::to_vec_pretty(seed).unwrap();
        let version: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(version["version"], tug::serve::Seed::VERSION);
        let read: tug::serve::Seed = serde_json::from_slice(&bytes).unwrap();
        for account in &read.accounts {
            AccountName::new(&account.name).unwrap();
            tug_core::Credential::from_stored(
                &account.access_token,
                account.refresh_token.as_deref(),
                Time::from_millis(account.expires_at),
                1,
                &json!({}),
            )
            .unwrap();
            for reading in [account.five_hour, account.weekly, account.fable]
                .into_iter()
                .flatten()
            {
                Used::new(reading.used).unwrap();
            }
        }
        read
    }

    /// `part`'s seed for Tug, written at the start and read as Tug reads it.
    async fn seed_of(part: &Part) -> tug::serve::Seed {
        let (_bench, config) = config_of(part).await;
        read_as_tug_does(&config.tug_seed(NOW_MS).unwrap())
    }

    /// `seconds` after the start, in milliseconds.
    fn at(seconds: i64) -> i64 {
        (i64::try_from(BASE).unwrap() + seconds) * 1000
    }

    /// The reading `plan` starts `window` with, as Tug's seed holds it.
    fn planned(plan: &AccountPlan, window: WindowName) -> Option<tug::serve::SeedReading> {
        let reading = plan
            .seed_readings()
            .iter()
            .find(|reading| reading.window() == window)?;
        Some(tug::serve::SeedReading {
            used: reading.utilization(),
            resets_at: Some(at(reading.resets_in())),
            seen_at: at(reading.seen_in()),
        })
    }

    #[tokio::test]
    async fn the_seed_of_each_of_the_twelve_runs_holds_its_pool_in_order_with_tokens_and_readings()
    {
        for run in runs::all().unwrap() {
            for part in run.parts() {
                let seed = seed_of(part).await;
                let bench = part.bench_accounts(BASE);
                assert_eq!(seed.accounts.len(), part.accounts().len());
                let accounts = seed.accounts.iter().zip(part.accounts()).zip(&bench);
                for (place, ((seeded, plan), account)) in (1..).zip(accounts) {
                    let label = format!("{} {} {}", run.run().as_str(), part.label(), plan.id());
                    assert_eq!(
                        (seeded.id, seeded.name.as_str()),
                        (place, plan.id()),
                        "{label}"
                    );
                    // Compared without printing them, made up as they are.
                    assert!(seeded.access_token == account.access_token, "{label}");
                    let refresh = seeded.refresh_token.as_deref();
                    assert!(refresh == Some(account.refresh_token.as_str()), "{label}");
                    let expires_at = plan.given_token_expiry().map_or(at(0) + DAY_MS, at);
                    assert_eq!(seeded.expires_at, expires_at, "{label}");
                    assert_eq!(
                        (seeded.five_hour, seeded.weekly, seeded.fable),
                        (
                            planned(plan, WindowName::FiveHour),
                            planned(plan, WindowName::Weekly),
                            planned(plan, WindowName::FableWeekly)
                        ),
                        "{label}"
                    );
                }
            }
        }
    }

    /// Seeds that carry token expiry and stale readings.
    #[tokio::test]
    async fn the_seed_gives_run_8_a_token_near_its_end_and_run_12_a_reading_31_minutes_old() {
        // Run 8, part 1: `a`'s token expires within five minutes so it refreshes
        // before the first request, while `b`'s does not.
        let run_8 = runs::run_08_token_refresh().unwrap();
        let seed = seed_of(&run_8.parts()[0]).await;
        let left = |place: usize| seed.accounts[place].expires_at - at(0);
        assert!((1..5 * 60 * 1000).contains(&left(0)), "{}", left(0));
        assert_eq!(left(1), DAY_MS);

        // Run 12: `a`'s spent Fable reading was seen a minute before the
        // start in part 1, and 31 minutes before it in parts 2 and 3, past
        // the 30-minute staleness cutoff.
        let run_12 = runs::run_12_stale_fable_reading().unwrap();
        for (part, minutes) in run_12.parts().iter().zip([1, 31, 31]) {
            let seed = seed_of(part).await;
            let fable = seed.accounts[0].fable.unwrap();
            assert_eq!(fable.used, 1.01, "{}", part.label());
            assert_eq!(
                at(0) - fable.seen_at,
                minutes * 60 * 1000,
                "{}",
                part.label()
            );
            assert_eq!(seed.accounts[1].fable, None, "{}", part.label());
        }
    }
}
