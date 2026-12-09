//! From the file's text to [`Config`], checked as a whole. Every table's keys
//! are held to the key table first, so a typo is an error that names the
//! nearest known key, and then each value is read with its own check. A
//! threshold, a ramp and an account's name are built by the domain's own
//! constructors, so the domain's rule refuses what it does not allow.

mod rules;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::time::Duration;

use http::Uri;
use toml_edit::{DocumentMut, Item, Table, TableLike, TomlError, Value};
use tug_domain::{
    AccountCaps, AccountName, AccountThresholds, AdaptiveConfig, Bucket, Cap, CapOverrides,
    CodexRedeemPolicy, CompactSettings, DEFAULT_COMPACT_COOLDOWN_SECONDS, DEFAULT_COMPACT_MARGIN,
    DEFAULT_COMPACT_MIN_BODY_BYTES, DistributionMode, ExpiryRoutingSettings, MaxSpend, Overrides,
    Ramp, Ratio, SessionAdviceConfig, Settings, Thresholds, Time,
};

use crate::config::{
    ACCOUNT_SORT_WORDS, ADAPTIVE_SCORING_WORDS, ADVISOR_WORDS, AccountConfig,
    CLIENT_KEY_SCOPE_WORDS, CLIENT_MODE_WORDS, CLIPROXY_API_WORDS, ClientKeyConfig, ClientKeyScope,
    Config, ConfigSecret, ControlConfig, DISTRIBUTE_WORDS, DisplayConfig, EVENT_LOGGING_WORDS,
    LOG_LEVEL_WORDS, MAX_DRAIN_TIMEOUT_SECONDS, MAX_HELD, MAX_SESSION_TITLES_WIDTH, MAX_WEEKLY_USD,
    MIN_SESSION_TITLES_WIDTH, MIN_WEEKLY_USD, PRIORITY, ProxyConfig, SX_MODE_WORDS, SxConfig,
    TestConfig, UsageDimensionConfig, WARMUP_SCHEDULE_MODE_WORDS,
};
use crate::ends_at;
use crate::error::{Error, KeyPath, line_and_column};
use crate::keys::{self, ACCOUNT_ENTRIES, ACCOUNT_MAX_USAGE_ENTRIES, Key, POOL_ENTRIES, TABLE};
use crate::routing::{RoutingUrl, UpstreamProxySetting};
use crate::rules::{
    DEFAULT_DECISION_RETENTION_DAYS, DEFAULT_USAGE_RETENTION_DAYS, MAX_DAYS, MAX_IDLE_SECONDS,
};
use crate::upstream::{
    CreditConfig, CreditWorkspace, DEFAULT_CREDIT_REFRESH_MINUTES, MAX_CREDIT_REFRESH_MINUTES,
    MIN_CREDIT_REFRESH_MINUTES, UpstreamUrl, parse_credit_cycle_day,
};
use crate::warmup::{
    WARMUP_MAX_SECONDS, WARMUP_MIN_SECONDS, WarmupSchedule, WarmupScheduleMode,
    validate_warmup_schedule,
};

/// The text as a document.
///
/// # Errors
///
/// [`Error::Syntax`] when `text` is not TOML.
pub(crate) fn document(text: &str) -> Result<DocumentMut, Error> {
    text.parse::<DocumentMut>()
        .map_err(|error| syntax(text, &error))
}

/// Where the parser stopped, as a line and a column a person can find.
fn syntax(text: &str, error: &TomlError) -> Error {
    let at = error.span().map_or(text.len(), |span| span.start);
    let (line, column) = line_and_column(text, at);
    Error::Syntax {
        line,
        column,
        message: error.message().to_owned(),
    }
}

/// `text` checked and read, with a fault of the check located in `text`, so
/// that its safe form can say where it is.
///
/// # Errors
///
/// [`Error::Syntax`] when `text` is not TOML, and otherwise the first
/// fault the check meets.
pub(crate) fn checked(text: &str) -> Result<Config, Error> {
    config(&document(text)?).map_err(|error| error.located(text))
}

/// The document, checked and read.
///
/// # Errors
///
/// The first fault the check meets, in the order of the sections below.
pub(crate) fn config(doc: &DocumentMut) -> Result<Config, Error> {
    let root = doc.as_table();
    known(root, "", None)?;
    let testing = At::key(&keys::TESTING).flag(root)?.unwrap_or(false);
    let pool_table = section(root, "pool")?;
    let (decision_retention_days, usage_retention_days) = retention(pool_table)?;
    let (quota_probe_seconds, probe_disabled_accounts) = probe_settings(pool_table)?;
    let (warmup_seconds, warmup_schedule) = warmup_settings(pool_table)?;
    let proxy_cfg = proxy(section(root, "proxy")?)?;
    let sx_cfg = sx(section(root, "sx")?)?;
    let control_cfg = control(section(root, "control")?, &proxy_cfg)?;
    Ok(Config {
        pool: pool(pool_table)?,
        max_held: max_held(pool_table)?,
        decision_retention_days,
        usage_retention_days,
        quota_probe_seconds,
        probe_disabled_accounts,
        warmup_seconds,
        warmup_schedule,
        proxy: proxy_cfg,
        sx: sx_cfg,
        control: control_cfg,
        display: display(section(root, "display")?)?,
        accounts: accounts(section(root, "accounts")?)?,
        profiles: rules::profiles(section(root, "profiles")?)?,
        rules: rules::standing_rules(root.get("rules"))?,
        testing: test(section(root, "test")?, testing)?,
        explicit: collect_explicit(root),
    })
}

/// Records every canonical key path explicitly written in the validated TOML
/// document so callers can distinguish [`crate::ValueSource::File`] from
/// [`crate::ValueSource::Default`].
fn collect_explicit(root: &Table) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    walk_explicit(root, "", &mut out);
    out
}

fn walk_explicit(table: &dyn TableLike, prefix: &str, out: &mut BTreeSet<String>) {
    for (key, item) in table.iter() {
        let path = keys::below(prefix, key);
        match item {
            Item::Table(sub) => {
                if !sub.is_empty() {
                    out.insert(path.clone());
                }
                walk_explicit(sub, &path, out);
            }
            Item::Value(Value::InlineTable(sub)) => {
                if !sub.is_empty() {
                    out.insert(path.clone());
                }
                walk_explicit(sub, &path, out);
            }
            Item::ArrayOfTables(arr) => {
                if !arr.is_empty() {
                    out.insert(path);
                }
            }
            Item::Value(_) => {
                out.insert(path);
            }
            Item::None => {}
        }
    }
}

/// The table `name` of the root, with its keys checked, when the file has
/// one.
fn section<'d>(root: &'d Table, name: &str) -> Result<Option<&'d dyn TableLike>, Error> {
    let Some(item) = root.get(name) else {
        return Ok(None);
    };
    let table = as_table(item, &KeyPath::of(name, None))?;
    known(table, name, None)?;
    Ok(Some(table))
}

/// `item` as a table, or the error that says it must be one.
fn as_table<'d>(item: &'d Item, shown: &KeyPath) -> Result<&'d dyn TableLike, Error> {
    item.as_table_like().ok_or_else(|| Error::Invalid {
        key: shown.clone(),
        allowed: TABLE,
        found: Some(describe(item)),
    })
}

/// Refuses a key of `table` that the key table does not list under
/// `section`. `account` names the account when `section` is an account's.
fn known(table: &dyn TableLike, section: &str, account: Option<&str>) -> Result<(), Error> {
    let names = keys::children(section);
    if names == ["*"] {
        return Ok(());
    }
    let shown = KeyPath::of(section, account);
    match table.iter().find(|(key, _)| !names.contains(key)) {
        Some((key, _)) => Err(Error::UnknownKey {
            key: shown.below(key),
            nearest: keys::nearest(key, &names).map(|near| shown.below(near)),
        }),
        None => Ok(()),
    }
}

/// What a value is, for a message: a number as written, otherwise its kind.
/// A string is never repeated.
pub(crate) fn describe(item: &Item) -> String {
    match item {
        Item::None => "nothing".to_owned(),
        Item::Table(_) => "a table".to_owned(),
        Item::ArrayOfTables(_) => "an array of tables".to_owned(),
        Item::Value(value) => match value {
            Value::String(_) => "a string".to_owned(),
            Value::Integer(number) => number.value().to_string(),
            Value::Float(number) => number.value().to_string(),
            Value::Boolean(flag) => flag.value().to_string(),
            Value::Datetime(_) => "a date".to_owned(),
            Value::Array(_) => "an array".to_owned(),
            Value::InlineTable(_) => "a table".to_owned(),
        },
    }
}

/// One key in the file: a row of the key table, and the account whose table
/// it sits in when it is an account's key.
#[derive(Clone, Copy)]
struct At<'a> {
    key: &'static Key,
    account: Option<&'a str>,
}

impl<'a> At<'a> {
    fn key(key: &'static Key) -> At<'a> {
        At { key, account: None }
    }

    fn shown(&self) -> KeyPath {
        KeyPath::of(self.key.path, self.account)
    }

    /// The key's own name, the last part of its path.
    fn name(&self) -> &'static str {
        self.key.path.rsplit('.').next().unwrap_or(self.key.path)
    }

    fn item<'t>(&self, table: &'t dyn TableLike) -> Option<&'t Item> {
        table.get(self.name())
    }

    /// The error for a value of the wrong type or out of range.
    fn wrong(&self, item: &Item) -> Error {
        Error::Invalid {
            key: self.shown(),
            allowed: self.key.allowed,
            found: Some(describe(item)),
        }
    }

    /// The error for a string that is not one of the key's words.
    fn wrong_word(&self) -> Error {
        Error::Invalid {
            key: self.shown(),
            allowed: self.key.allowed,
            found: None,
        }
    }

    fn refused(&self, rule: tug_domain::Error) -> Error {
        Error::Refused {
            key: self.shown(),
            rule,
        }
    }

    fn flag(&self, table: &dyn TableLike) -> Result<Option<bool>, Error> {
        self.item(table)
            .map(|item| item.as_bool().ok_or_else(|| self.wrong(item)))
            .transpose()
    }

    /// A whole number of `T` that is `min` or more.
    fn whole<T>(&self, table: &dyn TableLike, min: T) -> Result<Option<T>, Error>
    where
        T: TryFrom<i64> + PartialOrd,
    {
        let read = |item: &Item| {
            item.as_integer()
                .and_then(|number| T::try_from(number).ok())
                .filter(|number| *number >= min)
                .ok_or_else(|| self.wrong(item))
        };
        self.item(table).map(read).transpose()
    }

    /// A whole number of `T` within `min..=max`.
    fn bounded_whole<T>(&self, table: &dyn TableLike, min: T, max: T) -> Result<Option<T>, Error>
    where
        T: TryFrom<i64> + PartialOrd,
    {
        let read = |item: &Item| {
            item.as_integer()
                .and_then(|number| T::try_from(number).ok())
                .filter(|number| *number >= min && *number <= max)
                .ok_or_else(|| self.wrong(item))
        };
        self.item(table).map(read).transpose()
    }

    /// Whole number of milliseconds from 1 to `i32::MAX` (31-bit timer range).
    fn millis(&self, table: &dyn TableLike) -> Result<Option<Duration>, Error> {
        let millis = self.whole(table, 1_i32)?;
        Ok(millis.map(|millis| Duration::from_millis(millis.unsigned_abs().into())))
    }

    /// A number, whole or not, finite and `>= 0`.
    fn non_negative(&self, table: &dyn TableLike) -> Result<Option<f64>, Error> {
        let read = |item: &Item| {
            number(item)
                .filter(|number| number.is_finite() && *number >= 0.0)
                .ok_or_else(|| self.wrong(item))
        };
        self.item(table).map(read).transpose()
    }

    /// A number, whole or not, finite and within `[0, 1]`.
    fn unit_interval(&self, table: &dyn TableLike) -> Result<Option<f64>, Error> {
        let read = |item: &Item| {
            number(item)
                .filter(|number| number.is_finite() && *number >= 0.0 && *number <= 1.0)
                .ok_or_else(|| self.wrong(item))
        };
        self.item(table).map(read).transpose()
    }

    /// A number, whole or not, finite and above 0.
    fn positive(&self, table: &dyn TableLike) -> Result<Option<f64>, Error> {
        let read = |item: &Item| {
            number(item)
                .filter(|number| number.is_finite() && *number > 0.0)
                .ok_or_else(|| self.wrong(item))
        };
        self.item(table).map(read).transpose()
    }

    /// One of the key's words, as its value.
    fn word<T: Copy>(
        &self,
        table: &dyn TableLike,
        words: &[(&str, T)],
    ) -> Result<Option<T>, Error> {
        let read = |item: &Item| {
            let text = item.as_str().ok_or_else(|| self.wrong(item))?;
            words
                .iter()
                .find(|(word, _)| *word == text)
                .map(|(_, value)| *value)
                .ok_or_else(|| self.wrong_word())
        };
        self.item(table).map(read).transpose()
    }

    /// A string that `parse` reads, or the error that says what the key
    /// takes.
    fn parsed<T>(
        &self,
        table: &dyn TableLike,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Result<Option<T>, Error> {
        let read = |item: &Item| {
            let text = item.as_str().ok_or_else(|| self.wrong(item))?;
            parse(text).ok_or_else(|| self.wrong_word())
        };
        self.item(table).map(read).transpose()
    }

    /// A threshold, as the domain's [`Ratio`] builds it.
    fn ratio(&self, table: &dyn TableLike) -> Result<Option<Ratio>, Error> {
        self.item(table).map(|item| self.ratio_of(item)).transpose()
    }

    fn ratio_of(&self, item: &Item) -> Result<Ratio, Error> {
        let number = number(item).ok_or_else(|| self.wrong(item))?;
        Ratio::new(number).map_err(|rule| self.refused(rule))
    }

    /// A usage cap, as the domain's [`Cap`] builds it (any finite number `>= 0`).
    fn cap(&self, table: &dyn TableLike) -> Result<Option<Cap>, Error> {
        self.item(table).map(|item| self.cap_of(item)).transpose()
    }

    fn cap_of(&self, item: &Item) -> Result<Cap, Error> {
        let number = number(item).ok_or_else(|| self.wrong(item))?;
        Cap::new(number).map_err(|rule| self.refused(rule))
    }
}

/// `item` as a number, whole or not.
fn number(item: &Item) -> Option<f64> {
    // A whole number of any size reads as the nearest `f64`, which every
    // check after this one is exact enough for.
    item.as_float()
        .or_else(|| item.as_integer().map(|number| number as f64))
}

/// A threshold as the file writes it.
enum Threshold {
    /// One number for every bucket.
    One(Ratio),
    /// A table: its `default`, then the 5-hour, weekly, Sonnet, Fable,
    /// API-key `tokens`, and API-key `requests` buckets.
    Table([Option<Ratio>; 7]),
}

/// The threshold at `at`, a number or a table whose entries are `entries`.
fn threshold(
    table: &dyn TableLike,
    at: At,
    entries: [&'static Key; 7],
) -> Result<Option<Threshold>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let Some(inner) = item.as_table_like() else {
        return at.ratio_of(item).map(|ratio| Some(Threshold::One(ratio)));
    };
    known(inner, at.key.path, at.account)?;
    let mut values = [None; 7];
    for (value, key) in values.iter_mut().zip(entries) {
        *value = At { key, ..at }.ratio(inner)?;
    }
    Ok(Some(Threshold::Table(values)))
}

/// The pool's threshold of a bucket that its table does not name: the
/// domain's own default.
fn pool_default() -> Ratio {
    Thresholds::default().for_bucket(Bucket::Weekly)
}

fn pool(table: Option<&dyn TableLike>) -> Result<Settings, Error> {
    let defaults = Settings::default();
    let Some(table) = table else {
        return Ok(defaults);
    };
    let thresholds = match threshold(table, At::key(&keys::POOL_THRESHOLD), POOL_ENTRIES)? {
        None => *defaults.thresholds(),
        Some(Threshold::One(ratio)) => Thresholds::new(ratio, None, None, None, None),
        Some(Threshold::Table([default, five_hour, weekly, sonnet, fable, tokens, requests])) => {
            Thresholds::new(
                default.unwrap_or_else(pool_default),
                five_hour,
                weekly,
                fable,
                sonnet,
            )
            .with_api_thresholds(tokens, requests)
        }
    };
    let hold = At::key(&keys::HOLD_SECONDS).bounded_whole(table, 0_u32, keys::HOLD_MAX)?;
    let mut settings = Settings::new(
        thresholds,
        At::key(&keys::ADVISOR)
            .word(table, &ADVISOR_WORDS)?
            .unwrap_or(defaults.advisor()),
        At::key(&keys::PREFER_SOONEST)
            .flag(table)?
            .unwrap_or(defaults.prefer_soonest_weekly_reset()),
        At::key(&keys::SWITCH_ON_RESET)
            .flag(table)?
            .unwrap_or(defaults.switch_on_session_reset()),
        hold.map_or(defaults.hold(), |seconds| {
            Duration::from_secs(seconds.into())
        }),
        ramp(table, defaults.ramp())?,
    );
    if let Some(secs) =
        At::key(&keys::RESERVATION_IDLE_SECONDS).bounded_whole(table, 1_u32, MAX_IDLE_SECONDS)?
    {
        settings = settings.with_reservation_idle_seconds(secs);
    }
    if let Some(days) = At::key(&keys::RULE_IDLE_DAYS).bounded_whole(table, 1_u32, MAX_DAYS)? {
        settings = settings.with_rule_idle_days(days);
    }
    let compact = compact_before_switch(table)?;
    let distribute = distribute_sessions(table)?;
    let persist = At::key(&keys::PERSIST_SESSION_AFFINITY)
        .flag(table)?
        .unwrap_or(false);
    let adaptive = adaptive_distribution(table)?;
    let expiry = expiry_routing(table)?;
    let auto_redeem = At::key(&keys::AUTO_REDEEM_RESETS)
        .flag(table)?
        .unwrap_or(false);
    let redeem_policy = codex_redeem_policy(table)?;
    let advice = session_advice(table)?;
    settings = settings
        .with_compact_before_switch(compact)
        .with_distribute(distribute)
        .with_persist_session_affinity(persist)
        .with_adaptive(adaptive)
        .with_expiry(expiry)
        .with_auto_redeem_resets(auto_redeem)
        .with_codex_redeem_policy(redeem_policy)
        .with_session_advice(advice);
    Ok(settings)
}

fn codex_redeem_policy(pool: &dyn TableLike) -> Result<CodexRedeemPolicy, Error> {
    let def = CodexRedeemPolicy::default();
    let min_days = At::key(&keys::AUTO_REDEEM_MIN_DAYS_TO_RESET)
        .non_negative(pool)?
        .unwrap_or(def.min_days_to_reset);
    let max_share = At::key(&keys::AUTO_REDEEM_MAX_SHARE)
        .ratio(pool)?
        .map_or(def.max_share, Ratio::value);
    let max_per_day = At::key(&keys::AUTO_REDEEM_MAX_PER_DAY)
        .whole::<u32>(pool, 0)?
        .unwrap_or(def.max_per_day);
    CodexRedeemPolicy::new(min_days, max_share, max_per_day).map_err(|rule| Error::Refused {
        key: KeyPath::of("pool.auto_redeem_resets", None),
        rule,
    })
}

fn session_advice(pool: &dyn TableLike) -> Result<SessionAdviceConfig, Error> {
    let Some(item) = pool.get("session_advice") else {
        return Ok(SessionAdviceConfig::default());
    };
    let table = as_table(item, &KeyPath::of("pool.session_advice", None))?;
    known(table, "pool.session_advice", None)?;
    let def = SessionAdviceConfig::default();
    let enabled = At::key(&keys::SESSION_ADVICE_ENABLED)
        .flag(table)?
        .unwrap_or(def.enabled);
    let max_ctx = At::key(&keys::SESSION_ADVICE_MAX_CONTEXT_TOKENS)
        .whole::<i32>(table, 1)?
        .map_or(def.max_context_tokens, |n| n as u64);
    let cooldown = At::key(&keys::SESSION_ADVICE_COOLDOWN_MINUTES)
        .whole::<i32>(table, 1)?
        .map_or(def.cooldown_minutes, |n| n as u32);
    let ask = At::key(&keys::SESSION_ADVICE_ASK)
        .flag(table)?
        .unwrap_or(def.ask);
    SessionAdviceConfig::new(enabled, max_ctx, cooldown, ask).map_err(|rule| Error::Refused {
        key: KeyPath::of("pool.session_advice", None),
        rule,
    })
}

fn warmup_settings(table: Option<&dyn TableLike>) -> Result<(u32, Option<WarmupSchedule>), Error> {
    let Some(table) = table else {
        return Ok((0, None));
    };
    let at = At::key(&keys::WARMUP_SECONDS);
    let secs = at.whole(table, 0_u32)?.unwrap_or(0);
    if secs != 0
        && !(WARMUP_MIN_SECONDS..=WARMUP_MAX_SECONDS).contains(&secs)
        && let Some(item) = at.item(table)
    {
        return Err(at.wrong(item));
    }
    let sched = warmup_schedule(table)?;
    Ok((secs, sched))
}

fn warmup_schedule(pool: &dyn TableLike) -> Result<Option<WarmupSchedule>, Error> {
    let Some(item) = pool.get("warmup_schedule") else {
        return Ok(None);
    };
    let table = as_table(item, &KeyPath::of("pool.warmup_schedule", None))?;
    known(table, "pool.warmup_schedule", None)?;
    if table.is_empty() {
        return Ok(None);
    }
    let mode = At::key(&keys::WARMUP_SCHEDULE_MODE)
        .word(table, &WARMUP_SCHEDULE_MODE_WORDS)?
        .unwrap_or(WarmupScheduleMode::Reset);
    let reset_time = read_required_str(table, At::key(&keys::WARMUP_SCHEDULE_RESET_TIME))?;
    let timezone = read_required_str(table, At::key(&keys::WARMUP_SCHEDULE_TIMEZONE))?;
    let anchor_reset_at =
        At::key(&keys::WARMUP_SCHEDULE_ANCHOR_RESET_AT).parsed(table, |s| Some(s.to_owned()))?;
    let raw = WarmupSchedule {
        mode,
        reset_time,
        timezone,
        anchor_reset_at,
    };
    validate_warmup_schedule(&raw).map(Some).map_err(|msg| {
        let key = if msg.contains("anchor") {
            &keys::WARMUP_SCHEDULE_ANCHOR_RESET_AT
        } else if msg.contains("timezone") {
            &keys::WARMUP_SCHEDULE_TIMEZONE
        } else {
            &keys::WARMUP_SCHEDULE_RESET_TIME
        };
        At::key(key).wrong_word()
    })
}

fn read_required_str(table: &dyn TableLike, at: At) -> Result<String, Error> {
    match at.item(table) {
        Some(item) => item
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| at.wrong(item)),
        None => Err(at.wrong_word()),
    }
}

fn distribute_sessions(pool: &dyn TableLike) -> Result<DistributionMode, Error> {
    let at = At::key(&keys::DISTRIBUTE_SESSIONS);
    let Some(item) = at.item(pool) else {
        return Ok(DistributionMode::Off);
    };
    if let Some(flag) = item.as_bool() {
        return Ok(if flag {
            DistributionMode::Even
        } else {
            DistributionMode::Off
        });
    }
    let Some(text) = item.as_str() else {
        return Err(at.wrong(item));
    };
    DISTRIBUTE_WORDS
        .iter()
        .find(|(word, _)| *word == text)
        .map(|(_, mode)| *mode)
        .ok_or_else(|| at.wrong_word())
}

fn adaptive_distribution(pool: &dyn TableLike) -> Result<AdaptiveConfig, Error> {
    let Some(item) = pool.get("adaptive_distribution") else {
        return Ok(AdaptiveConfig::default());
    };
    let table = as_table(item, &KeyPath::of("pool.adaptive_distribution", None))?;
    known(table, "pool.adaptive_distribution", None)?;
    let mut cfg = AdaptiveConfig::default();
    read_adaptive_burn(table, &mut cfg)?;
    read_adaptive_conc(table, &mut cfg)?;
    read_adaptive_scoring(table, &mut cfg)?;
    cfg.validate().map_err(|rule| Error::Refused {
        key: KeyPath::of("pool.adaptive_distribution", None),
        rule,
    })?;
    Ok(cfg)
}

fn read_adaptive_burn(table: &dyn TableLike, cfg: &mut AdaptiveConfig) -> Result<(), Error> {
    if let Some(v) = At::key(&keys::ADAPTIVE_MAX_SAMPLE_AGE_MS).whole::<i32>(table, 1)? {
        cfg.max_sample_age_ms = i64::from(v);
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_LOOKAHEAD_MS).whole::<i32>(table, 1)? {
        cfg.lookahead_ms = i64::from(v);
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_BURN_WINDOW_MS).whole::<i32>(table, 1)? {
        cfg.burn_window_ms = i64::from(v);
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_BURN_ALPHA).ratio(table)? {
        cfg.burn_alpha = v.value();
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_MIN_RESERVE).unit_interval(table)? {
        cfg.min_reserve = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_MAX_RESERVE).unit_interval(table)? {
        cfg.max_reserve = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_INITIAL_BURN_RATE).non_negative(table)? {
        cfg.initial_burn_rate = v;
    }
    Ok(())
}

fn read_adaptive_conc(table: &dyn TableLike, cfg: &mut AdaptiveConfig) -> Result<(), Error> {
    if let Some(v) = At::key(&keys::ADAPTIVE_INITIAL_CONC_CAP).positive(table)? {
        cfg.initial_conc_cap = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_MIN_CONC_CAP).positive(table)? {
        cfg.min_conc_cap = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_MAX_CONC_CAP).positive(table)? {
        cfg.max_conc_cap = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_CONC_BACKOFF).ratio(table)? {
        cfg.conc_backoff = v.value();
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_CONC_BACKOFF_TO).ratio(table)? {
        cfg.conc_backoff_to = v.value();
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_CONC_GROWTH).ratio(table)? {
        cfg.conc_growth = v.value();
    }
    Ok(())
}

fn read_adaptive_scoring(table: &dyn TableLike, cfg: &mut AdaptiveConfig) -> Result<(), Error> {
    let boost_at = At::key(&keys::ADAPTIVE_MAX_BURN_BOOST);
    if let Some(item) = boost_at.item(table) {
        let v = number(item)
            .filter(|n| n.is_finite() && *n >= 1.0)
            .ok_or_else(|| boost_at.wrong(item))?;
        cfg.max_burn_boost = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_SCORING).word(table, &ADAPTIVE_SCORING_WORDS)? {
        cfg.scoring = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_PRESSURE_FIVE_HOUR).flag(table)? {
        cfg.pressure_five_hour = v;
    }
    if let Some(v) = At::key(&keys::ADAPTIVE_FIVE_HOUR_SOFT_MARGIN).unit_interval(table)? {
        cfg.five_hour_soft_margin = v;
    }
    Ok(())
}

fn expiry_routing(pool: &dyn TableLike) -> Result<ExpiryRoutingSettings, Error> {
    let Some(item) = pool.get("expiry_routing") else {
        return Ok(ExpiryRoutingSettings::default());
    };
    let table = as_table(item, &KeyPath::of("pool.expiry_routing", None))?;
    known(table, "pool.expiry_routing", None)?;
    let def = ExpiryRoutingSettings::default();
    let enabled = At::key(&keys::EXPIRY_ENABLED)
        .flag(table)?
        .unwrap_or(def.enabled);
    let tolerance = At::key(&keys::EXPIRY_TOLERANCE)
        .non_negative(table)?
        .unwrap_or(def.tolerance);
    let preempt = At::key(&keys::EXPIRY_PREEMPT)
        .flag(table)?
        .unwrap_or(def.preempt);
    let reclaim_hours = At::key(&keys::EXPIRY_RECLAIM_HOURS)
        .non_negative(table)?
        .unwrap_or(def.reclaim_hours);
    let across = At::key(&keys::EXPIRY_RECLAIM_ACROSS_ORGS)
        .flag(table)?
        .unwrap_or(def.reclaim_across_organizations);
    ExpiryRoutingSettings::new(enabled, tolerance, preempt, reclaim_hours, across).map_err(|rule| {
        Error::Refused {
            key: KeyPath::of("pool.expiry_routing", None),
            rule,
        }
    })
}

/// `pool.compact_before_switch`: `false`, `true`, or a table with optional
/// `enabled`, `margin`, `min_body_bytes`, and `cooldown_seconds`.
///
/// Refuses mistyped or out-of-range fields rather than silently defaulting them.
fn compact_before_switch(pool: &dyn TableLike) -> Result<CompactSettings, Error> {
    let at = At::key(&keys::POOL_COMPACT_BEFORE_SWITCH);
    let Some(item) = at.item(pool) else {
        return Ok(CompactSettings::disabled());
    };
    if let Some(flag) = item.as_bool() {
        return Ok(if flag {
            CompactSettings::enabled_defaults()
        } else {
            CompactSettings::disabled()
        });
    }
    let Some(table) = item.as_table_like() else {
        return Err(at.wrong(item));
    };
    known(table, "pool.compact_before_switch", None)?;
    let enabled = At::key(&keys::POOL_COMPACT_ENABLED)
        .flag(table)?
        .unwrap_or(true);
    let margin = compact_margin(table)?.unwrap_or(DEFAULT_COMPACT_MARGIN);
    let min_body_bytes = At::key(&keys::POOL_COMPACT_MIN_BODY_BYTES)
        .whole(table, 1_i32)?
        .map_or(DEFAULT_COMPACT_MIN_BODY_BYTES, |n| n as usize);
    let cooldown_seconds = At::key(&keys::POOL_COMPACT_COOLDOWN_SECONDS)
        .whole(table, 1_i32)?
        .map_or(DEFAULT_COMPACT_COOLDOWN_SECONDS, |n| n as u64);
    CompactSettings::new(enabled, margin, min_body_bytes, cooldown_seconds)
        .map_err(|rule| at.refused(rule))
}

fn compact_margin(table: &dyn TableLike) -> Result<Option<f64>, Error> {
    let at = At::key(&keys::POOL_COMPACT_MARGIN);
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let val = number(item)
        .filter(|n| n.is_finite() && *n > 0.0 && *n < 1.0)
        .ok_or_else(|| at.wrong(item))?;
    Ok(Some(val))
}

fn retention(table: Option<&dyn TableLike>) -> Result<(u32, u32), Error> {
    let Some(table) = table else {
        return Ok((
            DEFAULT_DECISION_RETENTION_DAYS,
            DEFAULT_USAGE_RETENTION_DAYS,
        ));
    };
    let decisions = At::key(&keys::DECISION_RETENTION_DAYS)
        .bounded_whole(table, 1_u32, MAX_DAYS)?
        .unwrap_or(DEFAULT_DECISION_RETENTION_DAYS);
    let usage = At::key(&keys::USAGE_RETENTION_DAYS)
        .bounded_whole(table, 1_u32, MAX_DAYS)?
        .unwrap_or(DEFAULT_USAGE_RETENTION_DAYS);
    Ok((decisions, usage))
}

fn probe_settings(table: Option<&dyn TableLike>) -> Result<(u32, bool), Error> {
    let Some(table) = table else {
        return Ok((keys::DEFAULT_QUOTA_PROBE_SECONDS, false));
    };
    let at = At::key(&keys::QUOTA_PROBE_SECONDS);
    let secs = at
        .whole(table, 0_u32)?
        .unwrap_or(keys::DEFAULT_QUOTA_PROBE_SECONDS);
    if secs != 0
        && !(keys::PROBE_MIN_SECONDS..=keys::PROBE_MAX_SECONDS).contains(&secs)
        && let Some(item) = at.item(table)
    {
        return Err(at.wrong(item));
    }
    let disabled = At::key(&keys::PROBE_DISABLED_ACCOUNTS)
        .flag(table)?
        .unwrap_or(false);
    Ok((secs, disabled))
}

/// `pool.max_held`. It sits in `[pool]` and is not one of the domain's
/// settings: the core sizes its count of held requests by it at start.
fn max_held(table: Option<&dyn TableLike>) -> Result<NonZeroU32, Error> {
    let held = match table {
        Some(table) => At::key(&keys::MAX_HELD).whole(table, 1_u32)?,
        None => None,
    };
    Ok(held.and_then(NonZeroU32::new).unwrap_or(MAX_HELD))
}

/// `pool.storm_ramp`, whose values not given are `defaults`'.
fn ramp(pool: &dyn TableLike, defaults: &Ramp) -> Result<Ramp, Error> {
    let Some(item) = pool.get("storm_ramp") else {
        return Ok(*defaults);
    };
    let table = as_table(item, &KeyPath::of("pool.storm_ramp", None))?;
    known(table, "pool.storm_ramp", None)?;
    let enabled = At::key(&keys::RAMP_ENABLED).flag(table)?;
    let start = At::key(&keys::RAMP_START).positive(table)?;
    let step = At::key(&keys::RAMP_STEP).positive(table)?;
    let every = At::key(&keys::RAMP_STEP_MS).millis(table)?;
    let window = At::key(&keys::RAMP_WINDOW_MS).millis(table)?;
    Ramp::new(
        enabled.unwrap_or(defaults.enabled()),
        start.unwrap_or(defaults.start()),
        step.unwrap_or(defaults.step()),
        every.unwrap_or(defaults.every()),
        window.unwrap_or(defaults.window()),
    )
    .map_err(|rule| Error::Refused {
        key: KeyPath::of("pool.storm_ramp", None),
        rule,
    })
}

fn proxy(table: Option<&dyn TableLike>) -> Result<ProxyConfig, Error> {
    let defaults = ProxyConfig::default();
    let Some(table) = table else {
        return Ok(defaults);
    };
    let port = At::key(&keys::PORT).whole(table, 0_u16)?;
    let host = At::key(&keys::HOST).parsed(table, |text| text.parse::<IpAddr>().ok())?;
    let max_body = At::key(&keys::MAX_BODY).whole(table, 0_u64)?;
    let max_sockets = At::key(&keys::MAX_SOCKETS).whole(table, 1_u32)?;
    Ok(ProxyConfig {
        listen: SocketAddr::new(
            host.unwrap_or(defaults.listen.ip()),
            port.unwrap_or(defaults.listen.port()),
        ),
        // 0 is no limit.
        max_body_bytes: max_body.map_or(defaults.max_body_bytes, NonZeroU64::new),
        max_sockets: max_sockets
            .and_then(NonZeroU32::new)
            .unwrap_or(defaults.max_sockets),
        ..proxy_rest(table, defaults)?
    })
}

/// The `[control]` table (optional TCP control API and static web dashboard
/// listener). Binding a non-loopback address refuses to start unless
/// `proxy.api_key` or `proxy.client_keys` is configured.
fn control(table: Option<&dyn TableLike>, proxy: &ProxyConfig) -> Result<ControlConfig, Error> {
    let defaults = ControlConfig::default();
    let Some(table) = table else {
        return Ok(defaults);
    };
    let enabled = At::key(&keys::CONTROL_ENABLED)
        .flag(table)?
        .unwrap_or(defaults.enabled);
    let host = At::key(&keys::CONTROL_HOST)
        .parsed(table, |text| text.parse::<IpAddr>().ok())?
        .unwrap_or(defaults.listen.ip());
    let port = At::key(&keys::CONTROL_PORT)
        .whole(table, 0_u16)?
        .unwrap_or(defaults.listen.port());
    if enabled && !host.is_loopback() && proxy.api_key.is_none() && proxy.client_keys.is_empty() {
        return Err(Error::NotLoopback {
            key: keys::CONTROL_HOST.path.to_owned(),
        });
    }
    Ok(ControlConfig {
        enabled,
        listen: SocketAddr::new(host, port),
    })
}

/// The keys of `[proxy]` that [`proxy`] does not read itself.
fn proxy_rest(table: &dyn TableLike, defaults: ProxyConfig) -> Result<ProxyConfig, Error> {
    let client_mode = At::key(&keys::CLIENT_MODE).word(table, &CLIENT_MODE_WORDS)?;
    let event_logging = At::key(&keys::EVENT_LOGGING).word(table, &EVENT_LOGGING_WORDS)?;
    let (forward_cookies, strip_overage_headers, strip_org_header, pool_quota_headers) =
        proxy_privacy(table, &defaults)?;
    let titles = session_titles(table)?;
    let upstream = proxy_upstream(table, defaults)?;
    let runtime = proxy_runtime(table, upstream)?;
    Ok(ProxyConfig {
        client_mode: client_mode.unwrap_or(runtime.client_mode),
        terminal_only: At::key(&keys::TERMINAL_ONLY)
            .flag(table)?
            .unwrap_or(runtime.terminal_only),
        http1_only: At::key(&keys::HTTP1_ONLY)
            .flag(table)?
            .unwrap_or(runtime.http1_only),
        event_logging: event_logging.unwrap_or(runtime.event_logging),
        forward_cookies,
        strip_overage_headers,
        strip_org_header,
        pool_quota_headers,
        session_titles: titles.enabled.unwrap_or(runtime.session_titles),
        session_titles_width: titles.width.unwrap_or(runtime.session_titles_width),
        session_titles_projects_dir: titles.projects_dir.or(runtime.session_titles_projects_dir),
        ..runtime
    })
}

/// Generic HTTP headers that may never be configured in
/// `[[proxy.usage_dimensions]]`. Provider-specific headers are additionally
/// filtered inside `tug-core` via `tug_providers::is_reserved_dimension_header`.
const GENERIC_RESERVED_HEADERS: [&str; 8] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "host",
    "connection",
    "content-length",
    "content-type",
    "transfer-encoding",
];

fn proxy_runtime(table: &dyn TableLike, defaults: ProxyConfig) -> Result<ProxyConfig, Error> {
    let drain_timeout = proxy_drain_timeout(table)?;
    let api_key = proxy_non_empty_secret(table, At::key(&keys::PROXY_API_KEY))?;
    let trust_loopback = At::key(&keys::PROXY_TRUST_LOOPBACK)
        .flag(table)?
        .unwrap_or(defaults.trust_loopback);
    let client_keys = proxy_client_keys(table.get("client_keys"))?;
    let usage_dimensions = proxy_usage_dimensions(table.get("usage_dimensions"))?;
    let log_dir = proxy_log_dir(table)?;
    let log_level = At::key(&keys::PROXY_LOG_LEVEL)
        .word(table, &LOG_LEVEL_WORDS)?
        .unwrap_or(defaults.log_level);
    let log_max_body_bytes = At::key(&keys::PROXY_LOG_MAX_BODY_BYTES)
        .whole(table, 0_u64)?
        .unwrap_or(defaults.log_max_body_bytes);
    let log_retention_hours = At::key(&keys::PROXY_LOG_RETENTION_HOURS)
        .whole(table, 0_u64)?
        .unwrap_or(defaults.log_retention_hours);
    let cliproxy_api = At::key(&keys::PROXY_CLIPROXY_API)
        .word(table, &CLIPROXY_API_WORDS)?
        .unwrap_or(defaults.cliproxy_api);
    let upstream_proxy = proxy_upstream_proxy(table)?;
    let no_proxy = proxy_no_proxy(table)?;
    let upstream = upstream_url(table, At::key(&keys::PROXY_UPSTREAM))?;
    let message_threads = At::key(&keys::PROXY_MESSAGE_THREADS)
        .flag(table)?
        .unwrap_or(defaults.message_threads);
    let synthesize_quota_headers = At::key(&keys::PROXY_SYNTHESIZE_QUOTA_HEADERS)
        .flag(table)?
        .unwrap_or(defaults.synthesize_quota_headers);
    Ok(ProxyConfig {
        drain_timeout,
        api_key,
        trust_loopback,
        client_keys,
        usage_dimensions,
        log_dir,
        log_level,
        log_max_body_bytes,
        log_retention_hours,
        cliproxy_api,
        upstream_proxy,
        no_proxy,
        upstream,
        message_threads,
        synthesize_quota_headers,
        ..defaults
    })
}

fn proxy_upstream_proxy(table: &dyn TableLike) -> Result<UpstreamProxySetting, Error> {
    let at = At::key(&keys::PROXY_UPSTREAM_PROXY);
    let Some(item) = at.item(table) else {
        return Ok(UpstreamProxySetting::InheritEnv);
    };
    match item {
        Item::Value(Value::Boolean(b)) if !*b.value() => Ok(UpstreamProxySetting::Disabled),
        Item::Value(Value::String(s)) => {
            if s.value().trim().is_empty() {
                return Ok(UpstreamProxySetting::InheritEnv);
            }
            RoutingUrl::parse_http_proxy(s.value())
                .map(UpstreamProxySetting::Url)
                .map_err(|_| at.wrong_word())
        }
        Item::None | Item::Table(_) | Item::ArrayOfTables(_) | Item::Value(_) => {
            Err(at.wrong(item))
        }
    }
}

fn proxy_no_proxy(table: &dyn TableLike) -> Result<Option<String>, Error> {
    Ok(At::key(&keys::PROXY_NO_PROXY)
        .parsed(table, |raw| {
            (!raw.chars().any(char::is_control)).then(|| {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
        })?
        .flatten())
}

/// The `[sx]` table (`sx.org` residential proxy settings).
fn sx(table: Option<&dyn TableLike>) -> Result<SxConfig, Error> {
    let Some(table) = table else {
        return Ok(SxConfig::default());
    };
    let api_key = proxy_non_empty_secret(table, At::key(&keys::SX_API_KEY))?;
    let mode = At::key(&keys::SX_MODE).word(table, &SX_MODE_WORDS)?;
    Ok(SxConfig { api_key, mode })
}

fn proxy_drain_timeout(table: &dyn TableLike) -> Result<Option<Duration>, Error> {
    let at = At::key(&keys::DRAIN_TIMEOUT_SECONDS);
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let secs = number(item)
        .filter(|n| n.is_finite() && *n >= 0.0 && *n <= MAX_DRAIN_TIMEOUT_SECONDS)
        .ok_or_else(|| at.wrong(item))?;
    if secs == 0.0 {
        Ok(None)
    } else {
        Ok(Some(Duration::from_secs_f64(secs)))
    }
}

fn proxy_non_empty_secret(table: &dyn TableLike, at: At) -> Result<Option<ConfigSecret>, Error> {
    at.parsed(table, |raw| {
        (!raw.trim().is_empty() && !raw.chars().any(char::is_control))
            .then(|| ConfigSecret::new(raw))
    })
}

fn proxy_log_dir(table: &dyn TableLike) -> Result<Option<PathBuf>, Error> {
    At::key(&keys::PROXY_LOG_DIR).parsed(table, |raw| {
        (!raw.trim().is_empty() && !raw.contains('\0')).then(|| PathBuf::from(raw))
    })
}

pub(super) fn tables_from_array<'a>(
    item: &'a Item,
    key: &str,
    allowed: &'static str,
) -> Result<Vec<&'a dyn TableLike>, Error> {
    let mut out = Vec::new();
    match item {
        Item::ArrayOfTables(arr) => {
            for t in arr.iter() {
                out.push(t as &dyn TableLike);
            }
            Ok(out)
        }
        Item::Value(Value::Array(arr)) => {
            for elem in arr.iter() {
                let Some(inline) = elem.as_inline_table() else {
                    return Err(Error::Invalid {
                        key: KeyPath::of(key, None),
                        allowed,
                        found: Some("an array with a non-table entry".to_owned()),
                    });
                };
                out.push(inline as &dyn TableLike);
            }
            Ok(out)
        }
        other @ (Item::None | Item::Value(_) | Item::Table(_)) => Err(Error::Invalid {
            key: KeyPath::of(key, None),
            allowed,
            found: Some(describe(other)),
        }),
    }
}

fn proxy_client_keys(item: Option<&Item>) -> Result<Vec<ClientKeyConfig>, Error> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    let tables = tables_from_array(item, "proxy.client_keys", "an array of client key tables")?;
    let mut out = Vec::with_capacity(tables.len());
    for entry in tables {
        known(entry, "proxy.client_keys", None)?;
        let name_at = At::key(&keys::CLIENT_KEY_NAME);
        let name = name_at
            .parsed(entry, |raw| {
                let trimmed = raw.trim();
                (!trimmed.is_empty()
                    && trimmed.chars().count() <= 64
                    && !trimmed.chars().any(char::is_control))
                .then(|| trimmed.to_owned())
            })?
            .ok_or_else(|| name_at.wrong_word())?;
        let key_at = At::key(&keys::CLIENT_KEY_SECRET);
        let key = proxy_non_empty_secret(entry, key_at)?.ok_or_else(|| key_at.wrong_word())?;
        let scope = At::key(&keys::CLIENT_KEY_SCOPE)
            .word(entry, &CLIENT_KEY_SCOPE_WORDS)?
            .unwrap_or(ClientKeyScope::Full);
        let weekly_usd = client_key_weekly_usd(entry)?;
        out.push(ClientKeyConfig {
            name,
            key,
            scope,
            weekly_usd,
        });
    }
    Ok(out)
}

fn client_key_weekly_usd(entry: &dyn TableLike) -> Result<Option<f64>, Error> {
    let at = At::key(&keys::CLIENT_KEY_WEEKLY_USD);
    let Some(item) = at.item(entry) else {
        return Ok(None);
    };
    let val = number(item)
        .filter(|n| n.is_finite() && *n >= MIN_WEEKLY_USD && *n <= MAX_WEEKLY_USD)
        .ok_or_else(|| at.wrong(item))?;
    Ok(Some(val))
}

fn valid_dimension_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

fn valid_dimension_header(header: &str) -> Option<String> {
    let lower = header.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.len() > 128 {
        return None;
    }
    http::header::HeaderName::from_bytes(lower.as_bytes()).ok()?;
    if GENERIC_RESERVED_HEADERS.contains(&lower.as_str()) {
        return None;
    }
    Some(lower)
}

fn proxy_usage_dimensions(item: Option<&Item>) -> Result<Vec<UsageDimensionConfig>, Error> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    let tables = tables_from_array(
        item,
        "proxy.usage_dimensions",
        "an array of usage dimension tables",
    )?;
    let mut out = Vec::with_capacity(tables.len());
    for entry in tables {
        known(entry, "proxy.usage_dimensions", None)?;
        let name_at = At::key(&keys::USAGE_DIMENSION_NAME);
        let name = name_at
            .parsed(entry, |raw| {
                valid_dimension_name(raw).then(|| raw.to_owned())
            })?
            .ok_or_else(|| name_at.wrong_word())?;
        let header_at = At::key(&keys::USAGE_DIMENSION_HEADER);
        let header = header_at
            .parsed(entry, valid_dimension_header)?
            .ok_or_else(|| header_at.wrong_word())?;
        out.push(UsageDimensionConfig { name, header });
    }
    Ok(out)
}

/// The privacy and quota header switches under `[proxy]`.
fn proxy_privacy(
    table: &dyn TableLike,
    defaults: &ProxyConfig,
) -> Result<(bool, bool, bool, bool), Error> {
    Ok((
        At::key(&keys::FORWARD_COOKIES)
            .flag(table)?
            .unwrap_or(defaults.forward_cookies),
        At::key(&keys::STRIP_OVERAGE_HEADERS)
            .flag(table)?
            .unwrap_or(defaults.strip_overage_headers),
        At::key(&keys::STRIP_ORG_HEADER)
            .flag(table)?
            .unwrap_or(defaults.strip_org_header),
        At::key(&keys::POOL_QUOTA_HEADERS)
            .flag(table)?
            .unwrap_or(defaults.pool_quota_headers),
    ))
}

/// The upstream timeout and queue settings under `[proxy]`.
fn proxy_upstream(table: &dyn TableLike, defaults: ProxyConfig) -> Result<ProxyConfig, Error> {
    Ok(ProxyConfig {
        headers_timeout: At::key(&keys::HEADERS_TIMEOUT)
            .millis(table)?
            .unwrap_or(defaults.headers_timeout),
        body_timeout: At::key(&keys::BODY_TIMEOUT)
            .millis(table)?
            .unwrap_or(defaults.body_timeout),
        max_queue: At::key(&keys::MAX_QUEUE)
            .whole(table, 0_u32)?
            .unwrap_or(defaults.max_queue),
        queue_timeout: At::key(&keys::QUEUE_TIMEOUT)
            .millis(table)?
            .unwrap_or(defaults.queue_timeout),
        ..defaults
    })
}

#[derive(Default)]
struct SessionTitlesParsed {
    enabled: Option<bool>,
    width: Option<u16>,
    projects_dir: Option<PathBuf>,
}

/// The `[proxy.session_titles]` subtable.
fn session_titles(table: &dyn TableLike) -> Result<SessionTitlesParsed, Error> {
    let Some(item) = table.get("session_titles") else {
        return Ok(SessionTitlesParsed::default());
    };
    let titles = as_table(item, &KeyPath::of("proxy.session_titles", None))?;
    known(titles, "proxy.session_titles", None)?;
    let enabled = At::key(&keys::SESSION_TITLES).flag(titles)?;
    let width = At::key(&keys::SESSION_TITLES_WIDTH).bounded_whole(
        titles,
        MIN_SESSION_TITLES_WIDTH,
        MAX_SESSION_TITLES_WIDTH,
    )?;
    let projects_dir = At::key(&keys::SESSION_TITLES_PROJECTS_DIR).parsed(titles, absolute)?;
    Ok(SessionTitlesParsed {
        enabled,
        width,
        projects_dir,
    })
}

/// The `[display]` table.
fn display(table: Option<&dyn TableLike>) -> Result<DisplayConfig, Error> {
    let defaults = DisplayConfig::default();
    let Some(table) = table else {
        return Ok(defaults);
    };
    Ok(DisplayConfig {
        quota_bar_percent: At::key(&keys::QUOTA_BAR_PERCENT)
            .flag(table)?
            .unwrap_or(defaults.quota_bar_percent),
        quota_bar_stretch: At::key(&keys::QUOTA_BAR_STRETCH)
            .flag(table)?
            .unwrap_or(defaults.quota_bar_stretch),
        account_sort: At::key(&keys::ACCOUNT_SORT)
            .word(table, &ACCOUNT_SORT_WORDS)?
            .unwrap_or(defaults.account_sort),
    })
}

fn accounts(table: Option<&dyn TableLike>) -> Result<Vec<AccountConfig>, Error> {
    table.map_or(Ok(Vec::new()), |table| {
        table
            .iter()
            .map(|(name, item)| account(name, item))
            .collect()
    })
}

/// The table `accounts.<name>`. Its name is the account's, so it must be
/// one the domain allows, and exactly as written, with no space trimmed off.
fn account(name: &str, item: &Item) -> Result<AccountConfig, Error> {
    let shown = KeyPath::of("accounts.*", Some(name));
    // The table of an account named before the name's last rules stays
    // readable, so that the account keeps its settings.
    let account = AccountName::on_file(name).map_err(|rule| Error::Refused {
        key: shown.clone(),
        rule,
    })?;
    if account.as_str() != name {
        return Err(Error::SpacedName { key: shown });
    }
    let table = as_table(item, &shown)?;
    known(table, "accounts.*", Some(name))?;
    let at = |key| At {
        key,
        account: Some(name),
    };
    let priority = at(&keys::PRIORITY).whole(table, i32::MIN)?;
    let display_order = at(&keys::DISPLAY_ORDER).whole(table, i32::MIN)?;
    let thresholds = match threshold(table, at(&keys::ACCOUNT_THRESHOLD), ACCOUNT_ENTRIES)? {
        None | Some(Threshold::Table([None, None, None, None, None, None, None])) => {
            AccountThresholds::Inherit
        }
        Some(Threshold::One(ratio)) => AccountThresholds::All(ratio),
        Some(Threshold::Table([default, five_hour, weekly, sonnet, fable, tokens, requests])) => {
            AccountThresholds::Some(
                Overrides::new(default, five_hour, weekly, fable, sonnet)
                    .with_api_thresholds(tokens, requests),
            )
        }
    };
    let models = rules::pattern_list(table, at(&keys::ACCOUNT_MODELS))?.unwrap_or_default();
    let allowed_models =
        rules::pattern_list(table, at(&keys::ACCOUNT_ALLOWED_MODELS))?.unwrap_or_default();
    let ends_at = account_ends_at(table, at(&keys::ACCOUNT_ENDS_AT))?;
    let max_usage = account_max_usage(table, at(&keys::ACCOUNT_MAX_USAGE))?;
    let max_spend = account_max_spend(table, at(&keys::ACCOUNT_MAX_SPEND))?;
    let allow_extra_usage = at(&keys::ACCOUNT_ALLOW_EXTRA_USAGE)
        .flag(table)?
        .unwrap_or(false);
    let prefer_extra_usage = at(&keys::ACCOUNT_PREFER_EXTRA_USAGE)
        .flag(table)?
        .unwrap_or(false);
    let auto_redeem_reset = at(&keys::ACCOUNT_AUTO_REDEEM_RESET)
        .flag(table)?
        .unwrap_or(true);
    let routing = account_routing(table, at(&keys::ACCOUNT_ROUTING))?;
    let upstream = upstream_url(table, at(&keys::ACCOUNT_UPSTREAM))?;
    let model_map = account_model_map(table, at(&keys::ACCOUNT_MODEL_MAP))?;
    let strip_request_fields =
        account_strip_request_fields(table, at(&keys::ACCOUNT_STRIP_REQUEST_FIELDS))?;
    let message_threads = at(&keys::ACCOUNT_MESSAGE_THREADS)
        .flag(table)?
        .unwrap_or(false);
    let credit = account_credit(table, name)?;
    let import_from = account_import_from(table, at(&keys::ACCOUNT_IMPORT_FROM))?;
    Ok(AccountConfig {
        name: account,
        priority: priority.unwrap_or(PRIORITY),
        display_order,
        thresholds,
        models,
        allowed_models,
        ends_at,
        max_usage,
        max_spend,
        allow_extra_usage,
        prefer_extra_usage,
        auto_redeem_reset,
        routing,
        upstream,
        model_map,
        strip_request_fields,
        message_threads,
        credit,
        import_from,
    })
}

fn account_import_from(table: &dyn TableLike, at: At) -> Result<Option<String>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let Some(raw) = item.as_str() else {
        return Err(at.wrong(item));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(at.wrong(item));
    }
    Ok(Some(trimmed.to_owned()))
}

fn upstream_url(table: &dyn TableLike, at: At) -> Result<Option<UpstreamUrl>, Error> {
    Ok(at
        .parsed(table, |raw| {
            if raw.trim().is_empty() {
                Some(None)
            } else {
                UpstreamUrl::parse(raw).ok().map(Some)
            }
        })?
        .flatten())
}

fn account_model_map(table: &dyn TableLike, at: At) -> Result<BTreeMap<String, String>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(BTreeMap::new());
    };
    let map_table = as_table(item, &at.shown())?;
    let mut out = BTreeMap::new();
    for (k, v) in map_table.iter() {
        let Some(target) = v.as_str() else {
            return Err(at.wrong(v));
        };
        if k.trim().is_empty()
            || target.trim().is_empty()
            || k.chars().any(char::is_control)
            || target.chars().any(char::is_control)
        {
            return Err(at.wrong_word());
        }
        out.insert(k.to_owned(), target.to_owned());
    }
    Ok(out)
}

fn account_strip_request_fields(table: &dyn TableLike, at: At) -> Result<Vec<String>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(Vec::new());
    };
    let Some(arr) = item.as_array() else {
        return Err(at.wrong(item));
    };
    let mut out = Vec::with_capacity(arr.len());
    for elem in arr.iter() {
        let Some(raw) = elem.as_str() else {
            return Err(at.wrong(item));
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(at.wrong_word());
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

fn account_credit(
    table: &dyn TableLike,
    account_name: &str,
) -> Result<Option<CreditConfig>, Error> {
    let Some(item) = table.get("credit") else {
        return Ok(None);
    };
    let shown = KeyPath::of("accounts.*.credit", Some(account_name));
    let sub = as_table(item, &shown)?;
    known(sub, "accounts.*.credit", Some(account_name))?;
    let at = |key| At {
        key,
        account: Some(account_name),
    };
    let amount_minor = credit_amount_minor(sub, at(&keys::ACCOUNT_CREDIT_AMOUNT))?;
    let currency = credit_currency(sub, at(&keys::ACCOUNT_CREDIT_CURRENCY))?;
    let (cycle_start, anchor_day) = credit_cycle_start(sub, at(&keys::ACCOUNT_CREDIT_CYCLE_START))?;
    let admin_key = proxy_non_empty_secret(sub, at(&keys::ACCOUNT_CREDIT_ADMIN_KEY))?;
    let refresh_minutes = at(&keys::ACCOUNT_CREDIT_REFRESH_MINUTES)
        .bounded_whole(sub, MIN_CREDIT_REFRESH_MINUTES, MAX_CREDIT_REFRESH_MINUTES)?
        .unwrap_or(DEFAULT_CREDIT_REFRESH_MINUTES);
    let workspace_id =
        at(&keys::ACCOUNT_CREDIT_WORKSPACE_ID).parsed(sub, CreditWorkspace::parse)?;
    Ok(Some(CreditConfig {
        amount_minor,
        currency,
        cycle_start,
        anchor_day,
        admin_key,
        refresh_minutes,
        workspace_id,
    }))
}

fn credit_amount_minor(sub: &dyn TableLike, at: At) -> Result<Option<i64>, Error> {
    let Some(item) = at.item(sub) else {
        return Ok(None);
    };
    let val = number(item)
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| at.wrong(item))?;
    let minor = (val * 100.0).round();
    if !minor.is_finite() || minor < 1.0 || minor > (i64::MAX as f64) {
        return Err(at.wrong(item));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(Some(minor as i64))
}

fn credit_currency(sub: &dyn TableLike, at: At) -> Result<String, Error> {
    Ok(at
        .parsed(sub, |raw| {
            raw.trim()
                .eq_ignore_ascii_case("USD")
                .then(|| "USD".to_owned())
        })?
        .unwrap_or_else(|| "USD".to_owned()))
}

fn credit_cycle_start(sub: &dyn TableLike, at: At) -> Result<(Option<String>, u8), Error> {
    Ok(at
        .parsed(sub, parse_credit_cycle_day)?
        .map_or((None, 1), |(date, day)| (Some(date), day)))
}

fn account_routing(table: &dyn TableLike, at: At) -> Result<Option<RoutingUrl>, Error> {
    Ok(at
        .parsed(table, |raw| RoutingUrl::parse(raw).ok())?
        .flatten())
}

fn account_ends_at(table: &dyn TableLike, at: At) -> Result<Option<Time>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    match item {
        Item::Value(Value::String(s)) => ends_at::parse_ends_at_str(s.value())
            .map(Some)
            .ok_or_else(|| at.wrong_word()),
        Item::Value(Value::Integer(n)) => ends_at::parse_ends_at_millis(*n.value())
            .map(Some)
            .ok_or_else(|| at.wrong(item)),
        Item::Value(Value::Datetime(dt)) => ends_at::parse_ends_at_str(&dt.to_string())
            .map(Some)
            .ok_or_else(|| at.wrong_word()),
        Item::None | Item::Table(_) | Item::ArrayOfTables(_) | Item::Value(_) => {
            Err(at.wrong(item))
        }
    }
}

fn account_max_usage(table: &dyn TableLike, at: At) -> Result<AccountCaps, Error> {
    let Some(item) = at.item(table) else {
        return Ok(AccountCaps::None);
    };
    let Some(inner) = item.as_table_like() else {
        return at.cap_of(item).map(AccountCaps::All);
    };
    known(inner, at.key.path, at.account)?;
    let mut vals = [None; 7];
    for (val, key) in vals.iter_mut().zip(ACCOUNT_MAX_USAGE_ENTRIES) {
        *val = At { key, ..at }.cap(inner)?;
    }
    let [default, five_hour, weekly, sonnet, fable, tokens, requests] = vals;
    let overrides = CapOverrides::new(default, five_hour, weekly, fable, sonnet)
        .with_api_caps(tokens, requests);
    Ok(if overrides.is_empty() {
        AccountCaps::None
    } else {
        AccountCaps::Some(overrides)
    })
}

fn account_max_spend(table: &dyn TableLike, at: At) -> Result<Option<MaxSpend>, Error> {
    let Some(item) = at.item(table) else {
        return Ok(None);
    };
    let num = number(item).ok_or_else(|| at.wrong(item))?;
    MaxSpend::new(num)
        .map(Some)
        .map_err(|rule| at.refused(rule))
}

/// The `[test]` table. With `testing` off, any key in it is refused, so the
/// settings for tests can only be built for a file that asked for them.
fn test(table: Option<&dyn TableLike>, testing: bool) -> Result<Option<TestConfig>, Error> {
    if !testing {
        return match table.and_then(|table| table.iter().next()) {
            Some((key, _)) => Err(Error::TestingOff {
                key: keys::below("test", key),
            }),
            None => Ok(None),
        };
    }
    let Some(table) = table else {
        return Ok(Some(TestConfig::default()));
    };
    Ok(Some(TestConfig {
        upstream: At::key(&keys::TEST_UPSTREAM).parsed(table, origin)?,
        codex_upstream: At::key(&keys::TEST_CODEX_UPSTREAM).parsed(table, origin)?,
        callback_upstream: At::key(&keys::TEST_CALLBACK_UPSTREAM).parsed(table, origin)?,
        sx_api_base: At::key(&keys::TEST_SX_API_BASE).parsed(table, origin)?,
        cost_report_upstream: At::key(&keys::TEST_COST_REPORT_UPSTREAM).parsed(table, origin)?,
        allow_loopback: At::key(&keys::TEST_LOOPBACK).flag(table)?.unwrap_or(false),
        token_endpoint: At::key(&keys::TEST_TOKEN_ENDPOINT).parsed(table, address)?,
        codex_token_endpoint: At::key(&keys::TEST_CODEX_TOKEN_ENDPOINT).parsed(table, address)?,
        seed: At::key(&keys::TEST_SEED).parsed(table, absolute)?,
        keychain_binary: At::key(&keys::TEST_KEYCHAIN_BINARY).parsed(table, absolute)?,
    }))
}

/// An `http://` or `https://` address with a host and no user name, which
/// could otherwise carry a password into a log.
fn address(text: &str) -> Option<Uri> {
    let uri = text.parse::<Uri>().ok()?;
    let scheme = matches!(uri.scheme_str(), Some("http" | "https"));
    let authority = uri.authority()?;
    let host = !authority.host().is_empty() && !authority.as_str().contains('@');
    (scheme && host).then_some(uri)
}

/// An [`address`] that is an origin and no more: its path is `/` at most and
/// it has no query. The upstream connector sends each request's own path to
/// the origin, so a base path written here would be dropped in silence.
fn origin(text: &str) -> Option<Uri> {
    let uri = address(text)?;
    let bare = uri.path_and_query().is_none_or(|rest| rest.as_str() == "/");
    bare.then_some(uri)
}

fn absolute(text: &str) -> Option<PathBuf> {
    if text.chars().any(char::is_control) {
        return None;
    }
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tug_domain::{AdvisorEligibility, Bucket, Overrides};

    use super::*;
    use crate::{ClientMode, EventLogging};

    /// The check's error for `text`, in its full form.
    fn refusal(text: &str) -> String {
        match text.parse::<Config>() {
            Ok(config) => panic!("{text} was read as {config:?}"),
            Err(error) => error.full().to_string(),
        }
    }

    fn ratio(value: f64) -> Ratio {
        Ratio::new(value).unwrap()
    }

    #[test]
    fn text_that_is_not_toml_is_refused_at_its_line_and_column() {
        assert_eq!(
            refusal("[pool]\nhold_seconds = 1\nhold_seconds = 2\n"),
            "the file is not valid TOML at line 3, column 1: duplicate key"
        );
        assert_eq!(
            refusal("[pool]\nhold_seconds = sixty\n"),
            "the file is not valid TOML at line 2, column 16: string values must be quoted, \
             expected literal string"
        );
    }

    /// Account table names often contain email addresses, so `Error::safe`
    /// (and `Display`) redacts them to `accounts.<an account>` with the fault's
    /// line and column, while `Error::full` shows the key as written.
    #[test]
    fn the_safe_form_hides_an_accounts_name_and_says_where_the_fault_is() {
        let cases = [
            (
                "[pool]\nswitch_threshold = 0.9\n\n[accounts.\"ada@example.com\"]\nprioritty = 3\n",
                "unknown key `accounts.<an account>.prioritty`; the nearest known key is \
                 `accounts.<an account>.priority` (line 5, column 1)",
            ),
            (
                "accounts = { \"ada@example.com\" = { priority = \"first\" } }\n",
                "`accounts.<an account>.priority` must be a whole number from -2147483648 to \
                 2147483647, not a string (line 1, column 36)",
            ),
            (
                "[accounts]\n\"ada@example.com\" = 5\n",
                "`accounts.<an account>` must be a table, not 5 (line 2, column 1)",
            ),
        ];
        for (text, safe) in cases {
            let error = text.parse::<Config>().unwrap_err();
            assert_eq!(error.safe().to_string(), safe, "{text}");
            assert_eq!(error.to_string(), safe, "{text}");
            assert!(
                error.full().to_string().contains("\"ada@example.com\""),
                "{text}"
            );
        }
        let outside = "[pool]\nhold_second = 60\n".parse::<Config>().unwrap_err();
        assert_eq!(outside.safe().to_string(), outside.full().to_string());
    }

    #[test]
    fn an_unknown_key_is_refused_with_the_nearest_known_key_of_its_table() {
        assert_eq!(
            refusal("pol = 1\n"),
            "unknown key `pol`; the nearest known key is `pool`"
        );
        assert_eq!(
            refusal("[pool]\nhold_second = 60\n"),
            "unknown key `pool.hold_second`; the nearest known key is `pool.hold_seconds`"
        );
        assert_eq!(
            refusal("[pool.switch_threshold]\nunified7dfable = 0.9\n"),
            "unknown key `pool.switch_threshold.unified7dfable`; the nearest known key is \
             `pool.switch_threshold.unified7d_fable`"
        );
        assert_eq!(
            refusal("[accounts.\"my work\"]\nprio = 1\n"),
            "unknown key `accounts.\"my work\".prio`; the nearest known key is \
             `accounts.\"my work\".priority`"
        );
        assert_eq!(
            refusal("[proxy]\n\"max body\" = 1\n"),
            "unknown key `proxy.\"max body\"`; the nearest known key is `proxy.max_body_bytes`"
        );
        // CamelCase spelling is also rejected and matched to its snake_case key.
        assert_eq!(
            refusal("[pool]\nholdSeconds = 60\n"),
            "unknown key `pool.holdSeconds`; the nearest known key is `pool.hold_seconds`"
        );
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused_with_what_the_key_may_hold() {
        assert_eq!(
            refusal("[pool]\nhold_seconds = \"60\"\n"),
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, \
             not a string"
        );
        assert_eq!(
            refusal("[pool]\nprefer_soonest_weekly_reset = 1\n"),
            "`pool.prefer_soonest_weekly_reset` must be true or false, not 1"
        );
        assert_eq!(
            refusal("[pool]\nswitch_threshold = [0.9]\n"),
            "`pool.switch_threshold` must be a number above 0 and at most 1, or a table of \
             them by bucket, not an array"
        );
        assert_eq!(
            refusal("testing = \"yes\"\n"),
            "`testing` must be true or false, not a string"
        );
        assert_eq!(
            refusal("[proxy]\nport = 2026-11-27\n"),
            "`proxy.port` must be a whole number from 0 to 65535, where 0 lets the system \
             choose, not a date"
        );
    }

    /// `tug claude` exports `hold_seconds + 60s` as `API_TIMEOUT_MS`, which
    /// must fit in a signed 32-bit millisecond timer (max 2,147,423 seconds).
    #[test]
    fn a_hold_longer_than_a_31_bit_timer_holds_is_refused() {
        let hold = |seconds: u64| format!("[pool]\nhold_seconds = {seconds}\n");
        let longest = hold(2_147_423).parse::<Config>().unwrap();
        assert_eq!(
            longest.pool().hold(),
            std::time::Duration::from_secs(2_147_423)
        );
        assert_eq!(
            refusal(&hold(2_147_424)),
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, not \
             2147424"
        );
    }

    #[test]
    fn a_value_out_of_range_is_refused_with_what_the_key_may_hold() {
        assert_eq!(
            refusal("[pool]\nhold_seconds = -1\n"),
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, \
             not -1"
        );
        assert_eq!(
            refusal("[pool]\nhold_seconds = 1.5\n"),
            "`pool.hold_seconds` must be a whole number of seconds from 0 to 2147423, \
             not 1.5"
        );
        assert_eq!(
            refusal("[proxy]\nport = 70000\n"),
            "`proxy.port` must be a whole number from 0 to 65535, where 0 lets the system \
             choose, not 70000"
        );
        assert_eq!(
            refusal("[pool.storm_ramp]\nstart = 0\n"),
            "`pool.storm_ramp.start` must be a number above 0, not 0"
        );
        assert_eq!(
            refusal("[pool.storm_ramp]\nstep = nan\n"),
            "`pool.storm_ramp.step` must be a number above 0, not NaN"
        );
        assert_eq!(
            refusal("[pool.storm_ramp]\nwindow_ms = 2147483648\n"),
            "`pool.storm_ramp.window_ms` must be a whole number of milliseconds from 1 to \
             2147483647, not 2147483648"
        );
        assert_eq!(
            refusal("[proxy]\nupstream_max_sockets = 0\n"),
            "`proxy.upstream_max_sockets` must be a whole number from 1 to 4294967295, not 0"
        );
        assert_eq!(
            refusal("[accounts.work]\npriority = 2147483648\n"),
            "`accounts.work.priority` must be a whole number from -2147483648 to 2147483647, \
             not 2147483648"
        );
    }

    #[test]
    fn a_string_that_is_not_one_of_the_keys_words_is_refused_without_repeating_it() {
        assert_eq!(
            refusal("[pool]\nadvisor_eligibility = \"strickt\"\n"),
            "`pool.advisor_eligibility` must be \"strict\" or \"prefer\""
        );
        assert_eq!(
            refusal("[proxy]\nevent_logging = \"Hide\"\n"),
            "`proxy.event_logging` must be \"hide\", \"block\" or \"show\""
        );
        assert_eq!(
            refusal("[proxy]\ndefault_client_mode = \"base_url\"\n"),
            "`proxy.default_client_mode` must be \"mitm\" or \"base-url\""
        );
        assert_eq!(
            refusal("[proxy]\nhost = \"localhost\"\n"),
            "`proxy.host` must be an IP address such as \"127.0.0.1\", \"::1\" or \"0.0.0.0\""
        );
    }

    #[test]
    fn proxy_host_accepts_any_ip_and_control_host_requires_keys_off_loopback() {
        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "0.0.0.0",
            "::",
            "192.168.1.10",
        ] {
            let config: Config = format!("[proxy]\nhost = \"{host}\"\n").parse().unwrap();
            assert_eq!(
                config.proxy().listen().ip(),
                host.parse::<IpAddr>().unwrap()
            );
        }
        // Non-loopback control.host refuses to start when enabled without any key.
        assert_eq!(
            refusal("[control]\nenabled = true\nhost = \"0.0.0.0\"\n"),
            "`control.host` must be a loopback address such as \"127.0.0.1\" or \"::1\" unless \
             `proxy.api_key` or `proxy.client_keys` is configured"
        );
        // With proxy.api_key configured, non-loopback control.host succeeds.
        let with_key: Config =
            "[proxy]\napi_key = \"tug-op\"\n[control]\nenabled = true\nhost = \"0.0.0.0\"\n"
                .parse()
                .unwrap();
        assert!(with_key.control().enabled());
        assert_eq!(
            with_key.control().listen().ip(),
            "0.0.0.0".parse::<IpAddr>().unwrap()
        );
        // ConfigSecret debug redacts the key.
        assert_eq!(
            format!("{:?}", with_key.proxy().api_key()),
            "Some([redacted])"
        );
    }

    #[test]
    fn a_table_that_is_not_one_is_refused() {
        assert_eq!(refusal("pool = 5\n"), "`pool` must be a table, not 5");
        assert_eq!(
            refusal("[accounts]\nwork = 5\n"),
            "`accounts.work` must be a table, not 5"
        );
        assert_eq!(
            refusal("[[accounts]]\nname = \"work\"\n"),
            "`accounts` must be a table, not an array of tables"
        );
        assert_eq!(
            refusal("[pool]\nstorm_ramp = true\n"),
            "`pool.storm_ramp` must be a table, not true"
        );
        assert_eq!(
            refusal("[proxy]\nsession_titles = true\n"),
            "`proxy.session_titles` must be a table, not true"
        );
    }

    #[test]
    fn a_threshold_out_of_range_is_refused_by_the_domains_rule() {
        // A percentage typed where a ratio belongs would never rotate the
        // account.
        assert_eq!(
            refusal("[pool]\nswitch_threshold = 98\n"),
            "`pool.switch_threshold` is refused: a threshold must be a number above 0 and at \
             most 1"
        );
        assert_eq!(
            refusal("[pool.switch_threshold]\ndefault = 0\n"),
            "`pool.switch_threshold.default` is refused: a threshold must be a number above 0 \
             and at most 1"
        );
        assert_eq!(
            refusal("[accounts.work]\nswitch_threshold = { unified7d_fable = 1.01 }\n"),
            "`accounts.work.switch_threshold.unified7d_fable` is refused: a threshold must be \
             a number above 0 and at most 1"
        );
    }

    #[test]
    fn an_accounts_name_is_refused_by_the_domains_rule_and_with_a_space_at_an_end() {
        assert_eq!(
            refusal("[accounts.\"red\\u001B[31m\"]\npriority = 1\n"),
            "`accounts.\"red\\u001B[31m\"` is refused: an account name must be 1 to 128 \
             characters, not digits alone, with single spaces and no control, format or \
             private-use character"
        );
        assert_eq!(
            refusal("[accounts.\"\"]\n"),
            "`accounts.\"\"` is refused: an account name must be 1 to 128 characters, not \
             digits alone, with single spaces and no control, format or private-use character"
        );
        assert_eq!(
            refusal("[accounts.\" work\"]\n"),
            "`accounts.\" work\"` is refused: an account name has no space at either end"
        );
    }

    #[test]
    fn a_setting_for_tests_is_refused_unless_the_file_sets_testing() {
        assert_eq!(
            refusal("[test]\nupstream = \"http://127.0.0.1:8080\"\n"),
            "`test.upstream` is a setting for tests and is refused unless the file also sets \
             `testing = true`"
        );
        assert_eq!(
            refusal("testing = false\n[test]\nseed = \"/var/tmp/seed.json\"\n"),
            "`test.seed` is a setting for tests and is refused unless the file also sets \
             `testing = true`"
        );
        // An empty table asks for nothing.
        let config: Config = "[test]\n".parse().unwrap();
        assert_eq!(config.testing(), None);
    }

    const ORIGIN: &str = "must be an http:// or https:// origin with no user name, path or \
                          query, such as \"http://127.0.0.1:8080\"";

    #[test]
    fn a_setting_for_tests_must_be_an_address_or_an_absolute_path() {
        let address = "must be an http:// or https:// address with no user name, such as \
                       \"http://127.0.0.1:8080\"";
        for upstream in ["ftp://127.0.0.1", "127.0.0.1:8080", "http://", "/v1"] {
            assert_eq!(
                refusal(&format!(
                    "testing = true\n[test]\nupstream = \"{upstream}\"\n"
                )),
                format!("`test.upstream` {ORIGIN}")
            );
        }
        for endpoint in ["ftp://127.0.0.1", "127.0.0.1:8080", "http://", "/v1"] {
            assert_eq!(
                refusal(&format!(
                    "testing = true\n[test]\ntoken_endpoint = \"{endpoint}\"\n"
                )),
                format!("`test.token_endpoint` {address}")
            );
        }
        // A password in the address never reaches the message.
        assert_eq!(
            refusal("testing = true\n[test]\ntoken_endpoint = \"http://me:secret@127.0.0.1:9\"\n"),
            format!("`test.token_endpoint` {address}")
        );
        assert_eq!(
            refusal("testing = true\n[test]\nseed = \"seed.json\"\n"),
            "`test.seed` must be an absolute path to a seed file"
        );
    }

    /// The connector sends each request's own path to `test.upstream`, so a
    /// base path or a query there would be dropped in silence. The message
    /// says what to write and never repeats what was written.
    #[test]
    fn the_test_upstream_is_an_origin_with_no_path_or_query() {
        for upstream in [
            "http://127.0.0.1:8080/v1",
            "http://127.0.0.1:8080/v1/",
            "https://upstream.example.com/base",
            "http://127.0.0.1:8080/?beta=true",
            "http://127.0.0.1:8080?beta=true",
            "http://127.0.0.1:8080//",
        ] {
            assert_eq!(
                refusal(&format!(
                    "testing = true\n[test]\nupstream = \"{upstream}\"\n"
                )),
                format!("`test.upstream` {ORIGIN}"),
                "{upstream}"
            );
        }
        for (upstream, host) in [
            ("http://127.0.0.1:8080", "127.0.0.1"),
            ("http://127.0.0.1:8080/", "127.0.0.1"),
            ("https://upstream.example.com", "upstream.example.com"),
            ("http://[::1]:9", "[::1]"),
        ] {
            let config: Config = format!("testing = true\n[test]\nupstream = \"{upstream}\"\n")
                .parse()
                .unwrap_or_else(|error| panic!("{upstream}: {error}"));
            let read = config.testing().and_then(TestConfig::upstream);
            assert_eq!(read.and_then(Uri::host), Some(host), "{upstream}");
        }
        // The token endpoint is a whole address, and keeps its path.
        let config: Config =
            "testing = true\n[test]\ntoken_endpoint = \"http://127.0.0.1:9/v1/oauth/token\"\n"
                .parse()
                .unwrap();
        let endpoint = config.testing().and_then(TestConfig::token_endpoint);
        assert_eq!(endpoint.map(Uri::path), Some("/v1/oauth/token"));
    }

    #[test]
    fn an_empty_file_holds_the_defaults() {
        assert_eq!("".parse::<Config>().unwrap(), Config::default());
        assert_eq!(
            "# nothing yet\n\n".parse::<Config>().unwrap(),
            Config::default()
        );
        let config = Config::default();
        assert_eq!(config.pool(), &Settings::default());
        assert_eq!(config.proxy().listen().to_string(), "127.0.0.1:3457");
        assert_eq!(config.accounts(), []);
        assert_eq!(config.testing(), None);
    }

    #[test]
    fn each_section_is_read_into_its_types() {
        let text = "\
testing = true

[pool]
switch_threshold = 0.99
hold_seconds = 3600
prefer_soonest_weekly_reset = true
switch_on_session_reset = false
advisor_eligibility = \"prefer\"
storm_ramp = { start = 2, step_ms = 100 }
max_held = 64

[proxy]
port = 0
host = \"::1\"
default_client_mode = \"base-url\"
http1_only = true
max_body_bytes = 0
event_logging = \"show\"
forward_cookies = true
strip_overage_headers = false
strip_org_header = false
upstream_headers_timeout_ms = 1000
upstream_body_timeout_ms = 2000
upstream_max_sockets = 8
upstream_max_queue = 0
upstream_queue_timeout_ms = 300
session_titles.enabled = false
session_titles.projects_dir = \"/var/tmp/projects\"

[accounts.work]
priority = -1
switch_threshold = 0.8

[test]
upstream = \"http://127.0.0.1:8080\"
allow_loopback = true
token_endpoint = \"http://127.0.0.1:8080/token\"
seed = \"/var/tmp/seed.json\"
keychain_binary = \"/var/tmp/security\"
";
        let config: Config = text.parse().unwrap();
        let ramp = Ramp::new(
            true,
            2.0,
            1.0,
            Duration::from_millis(100),
            Duration::from_secs(30),
        );
        let pool = Settings::new(
            Thresholds::new(ratio(0.99), None, None, None, None),
            AdvisorEligibility::Prefer,
            true,
            false,
            Duration::from_secs(3600),
            ramp.unwrap(),
        );
        let proxy = ProxyConfig {
            listen: "[::1]:0".parse().unwrap(),
            client_mode: ClientMode::BaseUrl,
            terminal_only: false,
            http1_only: true,
            max_body_bytes: None,
            event_logging: EventLogging::Show,
            forward_cookies: true,
            strip_overage_headers: false,
            strip_org_header: false,
            pool_quota_headers: false,
            headers_timeout: Duration::from_secs(1),
            body_timeout: Duration::from_secs(2),
            max_sockets: NonZeroU32::new(8).unwrap(),
            max_queue: 0,
            queue_timeout: Duration::from_millis(300),
            session_titles: false,
            session_titles_width: 18,
            session_titles_projects_dir: Some(PathBuf::from("/var/tmp/projects")),
            ..ProxyConfig::default()
        };
        let work = AccountConfig {
            name: AccountName::new("work").unwrap(),
            priority: -1,
            display_order: None,
            thresholds: AccountThresholds::All(ratio(0.8)),
            models: Vec::new(),
            allowed_models: Vec::new(),
            ends_at: None,
            max_usage: AccountCaps::None,
            max_spend: None,
            allow_extra_usage: false,
            prefer_extra_usage: false,
            auto_redeem_reset: true,
            routing: None,
            upstream: None,
            model_map: BTreeMap::new(),
            strip_request_fields: Vec::new(),
            message_threads: false,
            credit: None,
            import_from: None,
        };
        let test = TestConfig {
            upstream: Some("http://127.0.0.1:8080".parse().unwrap()),
            codex_upstream: None,
            callback_upstream: None,
            sx_api_base: None,
            cost_report_upstream: None,
            allow_loopback: true,
            token_endpoint: Some("http://127.0.0.1:8080/token".parse().unwrap()),
            codex_token_endpoint: None,
            seed: Some(PathBuf::from("/var/tmp/seed.json")),
            keychain_binary: Some(PathBuf::from("/var/tmp/security")),
        };
        assert_eq!(config.pool(), &pool);
        assert_eq!(config.max_held().get(), 64);
        assert_eq!(config.proxy(), &proxy);
        assert_eq!(config.accounts(), [work]);
        assert_eq!(config.testing(), Some(&test));
    }

    #[test]
    fn the_limit_on_held_requests_is_256_unless_the_file_sets_one_of_at_least_1() {
        assert_eq!(Config::default().max_held().get(), 256);
        let config: Config = "[pool]\nhold_seconds = 60\n".parse().unwrap();
        assert_eq!(config.max_held().get(), 256);
        let config: Config = "[pool]\nmax_held = 1\n".parse().unwrap();
        assert_eq!(config.max_held().get(), 1);
        assert_eq!(
            refusal("[pool]\nmax_held = 0\n"),
            "`pool.max_held` must be a whole number from 1 to 4294967295, not 0"
        );
        assert_eq!(
            refusal("[pool]\nmax_held = 4294967296\n"),
            "`pool.max_held` must be a whole number from 1 to 4294967295, not 4294967296"
        );
        assert_eq!(
            refusal("[pool]\nmax_held = \"256\"\n"),
            "`pool.max_held` must be a whole number from 1 to 4294967295, not a string"
        );
    }

    #[test]
    fn a_threshold_table_without_a_default_keeps_the_pools_default_of_0_98() {
        // A table without `default` still falls back to the built-in 0.98 threshold.
        let config: Config = "[pool.switch_threshold]\nunified7d_fable = 0.9\n"
            .parse()
            .unwrap();
        let thresholds = config.pool().thresholds();
        assert_eq!(thresholds.for_bucket(Bucket::Fable), ratio(0.9));
        assert_eq!(thresholds.for_bucket(Bucket::Weekly), ratio(0.98));
        assert_eq!(thresholds.for_bucket(Bucket::FiveHour), ratio(0.98));
    }

    #[test]
    fn a_threshold_table_reads_every_bucket_in_any_of_toml_s_forms() {
        let header = "[pool.switch_threshold]\ndefault = 0.97\nunified5h = 0.9\nunified7d = 0.91\n\
                      unified7d_sonnet = 0.92\nunified7d_fable = 0.93\n";
        let inline = "[pool]\nswitch_threshold = { default = 0.97, unified5h = 0.9, \
                      unified7d = 0.91, unified7d_sonnet = 0.92, unified7d_fable = 0.93 }\n";
        let dotted = "pool.switch_threshold.default = 0.97\npool.switch_threshold.unified5h = 0.9\n\
                      pool.switch_threshold.unified7d = 0.91\n\
                      pool.switch_threshold.unified7d_sonnet = 0.92\n\
                      pool.switch_threshold.unified7d_fable = 0.93\n";
        let expected = Thresholds::new(
            ratio(0.97),
            Some(ratio(0.9)),
            Some(ratio(0.91)),
            Some(ratio(0.93)),
            Some(ratio(0.92)),
        );
        for text in [header, inline, dotted] {
            let config: Config = text.parse().unwrap();
            assert_eq!(config.pool().thresholds(), &expected, "{text}");
        }
    }

    #[test]
    fn an_accounts_threshold_table_overrides_only_what_it_names() {
        let text = "[accounts.work]\nswitch_threshold = { unified7d_fable = 0.8 }\n\
                    [accounts.alt.switch_threshold]\n";
        let config: Config = text.parse().unwrap();
        let fable_only = Overrides::new(None, None, None, Some(ratio(0.8)), None);
        assert_eq!(
            config.accounts()[0].thresholds(),
            AccountThresholds::Some(fable_only)
        );
        // An empty table overrides nothing.
        assert_eq!(
            config.accounts()[1].thresholds(),
            AccountThresholds::Inherit
        );
    }

    #[test]
    fn an_account_without_a_table_has_the_defaults() {
        // The server sets every account's priority from the file on a
        // reload, the accounts the file leaves out included.
        let text = "[accounts.work]\npriority = 2\n\n[accounts.spare]\nswitch_threshold = 0.9\n";
        let config: Config = text.parse().unwrap();
        let alt = config.account(&AccountName::new("alt").unwrap());
        assert_eq!(alt.name().as_str(), "alt");
        assert_eq!(alt.priority(), 0);
        assert_eq!(alt.thresholds(), AccountThresholds::Inherit);
        let work = config.account(&AccountName::new("work").unwrap());
        assert_eq!(work.priority(), 2);
        assert_eq!(work.thresholds(), AccountThresholds::Inherit);
        let spare = config.account(&AccountName::new("spare").unwrap());
        assert_eq!(spare.priority(), 0);
        assert_eq!(spare.thresholds(), AccountThresholds::All(ratio(0.9)));
    }

    #[test]
    fn accounts_are_kept_in_the_files_order() {
        let text = "[accounts.zed]\n[accounts.alt]\n[accounts.work]\n";
        let config: Config = text.parse().unwrap();
        let names: Vec<&str> = config
            .accounts()
            .iter()
            .map(|account| account.name().as_str())
            .collect();
        assert_eq!(names, ["zed", "alt", "work"]);
    }

    #[test]
    fn testing_without_a_test_table_has_every_test_setting_off() {
        let config: Config = "testing = true\n".parse().unwrap();
        assert_eq!(config.testing(), Some(&TestConfig::default()));
        assert_eq!(config.testing().and_then(TestConfig::keychain_binary), None);
    }

    #[test]
    fn proxy_privacy_settings_have_safe_defaults_and_accept_explicit_flags() {
        let defaults = Config::default();
        assert!(!defaults.proxy().forward_cookies());
        assert!(defaults.proxy().strip_overage_headers());
        assert!(defaults.proxy().strip_org_header());

        let config: Config = "\
[proxy]
forward_cookies = true
strip_overage_headers = false
strip_org_header = false
"
        .parse()
        .unwrap();
        assert!(config.proxy().forward_cookies());
        assert!(!config.proxy().strip_overage_headers());
        assert!(!config.proxy().strip_org_header());

        assert_eq!(
            refusal("[proxy]\nforward_cookies = \"yes\"\n"),
            "`proxy.forward_cookies` must be true or false, not a string"
        );
        assert_eq!(
            refusal("[proxy]\nstrip_overage_headers = 1\n"),
            "`proxy.strip_overage_headers` must be true or false, not 1"
        );
        assert_eq!(
            refusal("[proxy]\nstrip_org_header = []\n"),
            "`proxy.strip_org_header` must be true or false, not an array"
        );
    }

    #[test]
    fn session_titles_projects_dir_defaults_to_none_and_requires_a_clean_absolute_path() {
        assert_eq!(
            Config::default().proxy().session_titles_projects_dir(),
            None
        );

        let config: Config = "[proxy.session_titles]\nprojects_dir = \"/var/tmp/my projects\"\n"
            .parse()
            .unwrap();
        assert!(config.proxy().session_titles_enabled());
        assert_eq!(
            config.proxy().session_titles_projects_dir(),
            Some(std::path::Path::new("/var/tmp/my projects"))
        );

        let expected = "`proxy.session_titles.projects_dir` must be an absolute path to Claude \
                        Code's projects folder";
        for bad in [
            "\"\"",
            "\"relative/projects\"",
            "\"/tmp/bad\\npath\"",
            "\"/tmp/bad\\u0000path\"",
            "\"/tmp/bad\\u001Bpath\"",
            "\"/tmp/bad\\u0085path\"",
        ] {
            assert_eq!(
                refusal(&format!("[proxy.session_titles]\nprojects_dir = {bad}\n")),
                expected,
                "{bad}"
            );
        }
        assert_eq!(
            refusal("[proxy.session_titles]\nprojects_dir = 123\n"),
            format!("{expected}, not 123")
        );
    }

    #[test]
    fn test_keychain_binary_requires_testing_true_and_an_absolute_path() {
        let off = "`test.keychain_binary` is a setting for tests and is refused unless the file \
                   also sets `testing = true`";
        assert_eq!(
            refusal("[test]\nkeychain_binary = \"/var/tmp/security\"\n"),
            off
        );
        assert_eq!(
            refusal("testing = false\n[test]\nkeychain_binary = \"/var/tmp/security\"\n"),
            off
        );

        let config: Config = "testing = true\n[test]\nkeychain_binary = \"/var/tmp/security\"\n"
            .parse()
            .unwrap();
        assert_eq!(
            config.testing().and_then(TestConfig::keychain_binary),
            Some(std::path::Path::new("/var/tmp/security"))
        );

        let expected = "`test.keychain_binary` must be an absolute path to a keychain binary";
        for bad in [
            "\"\"",
            "\"security\"",
            "\"./security\"",
            "\"/tmp/sec\\n\"",
            "\"/tmp/sec\\u0000\"",
        ] {
            assert_eq!(
                refusal(&format!(
                    "testing = true\n[test]\nkeychain_binary = {bad}\n"
                )),
                expected,
                "{bad}"
            );
        }
    }

    #[test]
    fn caps_ends_at_extra_usage_and_compact_settings_parse_and_validate() {
        let cfg: Config = "\
[pool]
compact_before_switch = { margin = 0.06, min_body_bytes = 250000, cooldown_seconds = 600 }

[proxy]
pool_quota_headers = true

[accounts.work]
ends_at = \"2026-12-31T00:00:00Z\"
max_usage = { default = 0.9, unified7d_fable = 0.0, unified7d = 1.25 }
max_spend = 25.5
allow_extra_usage = true
prefer_extra_usage = true
"
        .parse()
        .unwrap();
        let compact = cfg.pool().compact_before_switch();
        let work = cfg.account(&AccountName::new("work").unwrap());
        let domain = work.to_domain_settings();
        assert_eq!(
            (
                compact.enabled(),
                compact.margin(),
                compact.min_body_bytes(),
                compact.cooldown_seconds(),
                cfg.proxy().pool_quota_headers(),
                work.ends_at().is_some(),
                work.max_usage().resolve(Bucket::FiveHour).map(Cap::value),
                work.max_usage().resolve(Bucket::Fable).map(Cap::is_zero),
                work.max_usage().resolve(Bucket::Weekly).map(Cap::value),
                work.max_spend().map(MaxSpend::value),
                work.allow_extra_usage(),
                work.prefer_extra_usage(),
            ),
            (
                true,
                0.06,
                250_000,
                600,
                true,
                true,
                Some(0.9),
                Some(true),
                Some(1.25),
                Some(25.5),
                true,
                true
            )
        );
        assert_eq!(
            (
                domain.ends_at(),
                domain.max_usage(),
                domain.max_spend(),
                domain.allow_extra_usage(),
                domain.prefer_extra_usage(),
            ),
            (
                work.ends_at(),
                work.max_usage(),
                work.max_spend(),
                true,
                true
            )
        );

        for bad in [
            "[pool]\ncompact_before_switch = { margin = 0.0 }\n",
            "[pool]\ncompact_before_switch = { margin = 1.0 }\n",
            "[pool]\ncompact_before_switch = { min_body_bytes = 0 }\n",
            "[pool]\ncompact_before_switch = { cooldown_seconds = 0 }\n",
            "[accounts.work]\nends_at = \"tomorrow\"\n",
            "[accounts.work]\nends_at = 0\n",
            "[accounts.work]\nmax_usage = -0.1\n",
            "[accounts.work]\nmax_spend = -1\n",
        ] {
            assert!(bad.parse::<Config>().is_err(), "expected refusal for {bad}");
        }
    }

    #[test]
    fn quota_probe_defaults_to_five_minutes_and_allows_override_or_disable() {
        assert_eq!(Config::default().quota_probe_seconds(), 300);
        assert_eq!("".parse::<Config>().unwrap().quota_probe_seconds(), 300);
        assert_eq!(
            "[pool]\nhold_seconds = 60\n"
                .parse::<Config>()
                .unwrap()
                .quota_probe_seconds(),
            300
        );
        assert_eq!(
            "[pool]\nquota_probe_seconds = 0\n"
                .parse::<Config>()
                .unwrap()
                .quota_probe_seconds(),
            0
        );
        assert_eq!(
            "[pool]\nquota_probe_seconds = 600\n"
                .parse::<Config>()
                .unwrap()
                .quota_probe_seconds(),
            600
        );
        assert!(
            "[pool]\nquota_probe_seconds = 15\n"
                .parse::<Config>()
                .is_err()
        );
    }
}
