//! The changes a command makes to the file, each as a function from the
//! file's text to the new text. They work on the document as `toml_edit`
//! parsed it, so every comment, blank line and key outside the edited value
//! stays as it was, byte for byte. A value that is replaced keeps the spacing
//! around it and the comment after it. The line endings and byte-order mark,
//! which `toml_edit` does not keep, are put back, and an edit that changes no
//! value returns the text as it was.

mod rules;

use std::num::NonZeroU32;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Key, Table, TableLike, Value};
use tug_domain::{
    AccountName, AdvisorEligibility, Bucket, DistributionMode, ModelPattern, ProfileName, Ratio,
    RuleName, SessionAdviceConfig,
};

use crate::config::{AccountConfig, AccountSort, ClientMode, Config, ConfigSecret, EventLogging};
use crate::error::{Error, KeyPath};
use crate::keys::{self, TABLE};
use crate::read;
use crate::routing::{RoutingUrl, SxMode, UpstreamProxySetting};
use crate::rules::{ReservationConfig, StandingRuleConfig};
use crate::upstream::UpstreamUrl;
use crate::warmup::WarmupSchedule;

/// One change to the config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Set `pool.switch_threshold`, whole or one entry of its table.
    PoolThreshold(ThresholdEdit),
    /// Set `pool.hold_seconds`.
    HoldSeconds(u32),
    /// Set `pool.max_held`.
    MaxHeld(NonZeroU32),
    /// Set `accounts.<name>.priority`.
    ///
    /// Sets either an explicit number or a relative `--first` / `--last` value
    /// computed from the text being edited. Callers read the resulting number
    /// from the returned [`ConfigFile`](crate::ConfigFile).
    Priority {
        /// The account.
        account: AccountName,
        /// Where it goes.
        place: Place,
    },
    /// Rename the table `accounts.<from>` to `accounts.<to>`. A file with no
    /// table for `from` is left as it is, whatever it has for `to`, so a
    /// rename that a crash cut short can be made again.
    RenameAccount {
        /// The table's name now.
        from: AccountName,
        /// Its new name.
        to: AccountName,
    },
    /// Remove the table `accounts.<name>`, if the file has one.
    RemoveAccount(AccountName),
    /// Insert or replace `reserve` inside `[profiles.<profile>]`
    /// (`tug reserve --profile`).
    UpsertProfileReservation {
        /// The profile name.
        profile: ProfileName,
        /// The reservation to store.
        reservation: ReservationConfig,
    },
    /// Remove `reserve` from `[profiles.<profile>]` (`tug unreserve --profile`),
    /// optionally filtering by model patterns.
    RemoveProfileReservation {
        /// The profile name.
        profile: ProfileName,
        /// Model patterns to match. An empty list removes any reservation on
        /// the profile.
        models: Vec<ModelPattern>,
    },
    /// Insert or replace a standing `[[rules]]` entry by name (`tug rules add`).
    UpsertStandingRule(StandingRuleConfig),
    /// Remove a standing `[[rules]]` entry by name (`tug rules rm`).
    RemoveStandingRule(RuleName),
    /// Set `pool.prefer_soonest_weekly_reset`.
    PreferSoonestWeeklyReset(bool),
    /// Set `pool.switch_on_session_reset`.
    SwitchOnSessionReset(bool),
    /// Set `pool.advisor_eligibility`.
    AdvisorEligibility(AdvisorEligibility),
    /// Set `pool.quota_probe_seconds` (`0` = off, or `30..=604800`).
    QuotaProbeSeconds(u32),
    /// Set `pool.probe_disabled_accounts`.
    ProbeDisabledAccounts(bool),
    /// Set `pool.distribute_sessions`.
    DistributeSessions(DistributionMode),
    /// Set `pool.persist_session_affinity`.
    PersistSessionAffinity(bool),
    /// Set `pool.warmup_seconds` (`0` = off, or `60..=604800`) and clear any
    /// `pool.warmup_schedule`.
    WarmupSeconds(u32),
    /// Set or clear `pool.warmup_schedule` and set `pool.warmup_seconds = 0`
    /// when setting a schedule.
    WarmupSchedule(Option<WarmupSchedule>),
    /// Set `pool.auto_redeem_resets`.
    AutoRedeemResets(bool),
    /// Set `pool.session_advice` table.
    SessionAdvice(SessionAdviceConfig),
    /// Set `accounts.<name>.auto_redeem_reset`.
    AccountAutoRedeemReset {
        /// The account.
        account: AccountName,
        /// Whether automatic reset redemption may spend this account's resets.
        enabled: bool,
    },
    /// Set `proxy.default_client_mode`.
    ClientMode(ClientMode),
    /// Set `proxy.terminal_only`.
    TerminalOnly(bool),
    /// Set `proxy.event_logging`.
    EventLogging(EventLogging),
    /// Set `proxy.session_titles.enabled`.
    SessionTitlesEnabled(bool),
    /// Set `proxy.session_titles.width`.
    SessionTitlesWidth(u16),
    /// Set `display.quota_bar_percent`.
    QuotaBarPercent(bool),
    /// Set `display.quota_bar_stretch`.
    QuotaBarStretch(bool),
    /// Set `display.account_sort`.
    AccountSort(AccountSort),
    /// Set or clear `accounts.<name>.display_order`.
    DisplayOrder {
        /// The account.
        account: AccountName,
        /// Its new display order, or `None` to remove the key.
        order: Option<i32>,
    },
    /// Set or clear `accounts.<name>.ends_at`.
    EndsAt {
        /// The account.
        account: AccountName,
        /// Raw ISO 8601 date/date-time or epoch-ms string, or `None` to clear.
        value: Option<String>,
    },
    /// Set or clear `accounts.<name>.allowed_models`. An empty list removes the
    /// key so the account may serve every model.
    AllowedModels {
        /// The account.
        account: AccountName,
        /// Model patterns this account may serve (empty clears the key).
        models: Vec<ModelPattern>,
    },
    /// Set or clear `accounts.<name>.routing` (`tug accounts routing`, MCP
    /// `set_account_routing`).
    AccountRouting {
        /// The account.
        account: AccountName,
        /// Canonical parsed proxy URL, or `None` to clear.
        routing: Option<RoutingUrl>,
    },
    /// Set or clear `accounts.<name>.upstream` (`tug login --backend`).
    AccountUpstream {
        /// The account.
        account: AccountName,
        /// Canonical parsed upstream base URL, or `None` to clear.
        upstream: Option<UpstreamUrl>,
    },
    /// Set, disable (`false`), or clear (`InheritEnv`) `proxy.upstream_proxy`.
    UpstreamProxy(UpstreamProxySetting),
    /// Set or clear `proxy.no_proxy`.
    NoProxy(Option<String>),
    /// Set `sx.mode` (`"off"`, `"429"`, or `"always"`).
    SxMode(SxMode),
    /// Set `sx.api_key` (redacted in `Debug`).
    SxApiKey(ConfigSecret),
    /// Remove `sx.api_key` (and `sx.mode` if off).
    ClearSxApiKey,
}

/// Where [`Edit::Priority`] places an account (lower values are preferred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Place {
    /// Set this exact priority.
    At(i32),
    /// One below the lowest priority in the file, or `-1` when none is below `0`
    /// (unlisted accounts default to priority `0`).
    First,
    /// One above the highest priority in the file, or `1` when none is above `0`
    /// (unlisted accounts default to priority `0`).
    Last,
}

impl Place {
    /// Resolves this placement to a concrete priority against `config`.
    ///
    /// Counts every account listed in the file (including `account`), seeded
    /// with `0` to represent unlisted accounts.
    fn priority(self, account: &AccountName, config: &Config) -> Result<i32, Error> {
        let priorities = config.accounts().iter().map(AccountConfig::priority);
        let number = match self {
            Place::At(priority) => return Ok(priority),
            Place::First => i64::from(priorities.fold(0, i32::min)) - 1,
            Place::Last => i64::from(priorities.fold(0, i32::max)) + 1,
        };
        i32::try_from(number).map_err(|_| Error::Invalid {
            key: KeyPath::of(keys::PRIORITY.path, Some(account.as_str())),
            allowed: keys::PRIORITY.allowed,
            found: Some(number.to_string()),
        })
    }
}

/// A change to `pool.switch_threshold`.
///
/// CLI commands edit only the pool threshold. Per-account thresholds are
/// edited directly in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThresholdEdit {
    /// Set one threshold for every bucket, replacing any per-bucket table.
    Whole(Ratio),
    /// Set one entry of the threshold table.
    ///
    /// If the current value is a single number, it becomes the table's
    /// `default` unless the edited entry is `default` itself.
    Entry(ThresholdKey, Ratio),
    /// Remove one bucket override so that bucket falls back to `default`.
    ///
    /// A table left with only `default` collapses back to a single number. A
    /// table left with no entries is removed so the built-in default applies.
    /// `default` itself cannot be dropped because it is the fallback.
    Drop(Bucket),
}

/// An entry of a threshold table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThresholdKey {
    /// `default`, for every bucket the table does not name.
    Default,
    /// The entry of one bucket.
    Bucket(Bucket),
}

impl ThresholdKey {
    /// The entry's key in the file.
    pub(crate) fn name(self) -> &'static str {
        match self {
            ThresholdKey::Default => "default",
            ThresholdKey::Bucket(Bucket::FiveHour) => "unified5h",
            ThresholdKey::Bucket(Bucket::Weekly) => "unified7d",
            ThresholdKey::Bucket(Bucket::Sonnet) => "unified7d_sonnet",
            ThresholdKey::Bucket(Bucket::Fable) => "unified7d_fable",
            ThresholdKey::Bucket(Bucket::Tokens) => "tokens",
            ThresholdKey::Bucket(Bucket::Requests) => "requests",
        }
    }
}

impl Edit {
    /// The file's text with this change made, and nothing else changed. The
    /// text keeps its line endings and its byte-order mark, and a change
    /// that sets no value to a new one returns the text byte for byte.
    /// # Errors
    /// The check's error when `text` does not pass it: a command never
    /// writes into a file it could not read back. [`Error::AccountExists`]
    /// when the file has a table for both a rename's old name and its new
    /// one. [`Error::Invalid`] when the file already holds the lowest
    /// priority there is and the edit puts an account first, or the highest
    /// and the edit puts it last. The check's error when the result would
    /// not pass it.
    pub fn apply(&self, text: &str) -> Result<String, Error> {
        self.apply_checked(text).map(|(text, _)| text)
    }

    /// The new text and the config it reads as.
    pub(crate) fn apply_checked(&self, text: &str) -> Result<(String, Config), Error> {
        let layout = Layout::of(text);
        let mut doc = read::document(layout.body)?;
        let config = read::config(&doc).map_err(|error| error.located(layout.body))?;
        let before = doc.to_string();
        self.change(&mut doc, &config)
            .map_err(|error| error.located(layout.body))?;
        let after = doc.to_string();
        if after == before {
            return Ok((text.to_owned(), config));
        }
        let edited = layout.restore(&after);
        let config = edited.parse::<Config>()?;
        Ok((edited, config))
    }

    /// Makes the change in `doc`, which reads as `config`.
    fn change(&self, doc: &mut DocumentMut, config: &Config) -> Result<(), Error> {
        let root = Spot {
            table: doc.as_table_mut(),
            inline: false,
        };
        let pool = || KeyPath::of("pool", None);
        let proxy = || KeyPath::of("proxy", None);
        let display = || KeyPath::of("display", None);
        let sx = || KeyPath::of("sx", None);
        match self {
            Edit::PoolThreshold(edit) => set_threshold(root.child("pool", &pool())?, *edit),
            Edit::HoldSeconds(seconds) => root
                .child("pool", &pool())?
                .put("hold_seconds", Value::from(i64::from(*seconds))),
            Edit::MaxHeld(held) => root
                .child("pool", &pool())?
                .put("max_held", Value::from(i64::from(held.get()))),
            Edit::Priority { account, place } => {
                let priority = place.priority(account, config)?;
                root.account(account)?
                    .put("priority", Value::from(i64::from(priority)));
            }
            Edit::RenameAccount { from, to } => {
                rename(root.table, from, to)?;
                rules::rename_in_rules_and_profiles(root.table, from, to);
            }
            Edit::RemoveAccount(account) => remove_section_key(root, "accounts", account.as_str()),
            Edit::UpsertProfileReservation {
                profile,
                reservation,
            } => rules::upsert_profile_reservation(root, profile, reservation)?,
            Edit::RemoveProfileReservation { profile, models } => {
                rules::remove_profile_reservation(root.table, profile, models);
            }
            Edit::UpsertStandingRule(rule) => rules::upsert_standing_rule(root.table, rule),
            Edit::RemoveStandingRule(name) => rules::remove_standing_rule(root.table, name),
            Edit::PreferSoonestWeeklyReset(v) => root
                .child("pool", &pool())?
                .put("prefer_soonest_weekly_reset", Value::from(*v)),
            Edit::SwitchOnSessionReset(v) => root
                .child("pool", &pool())?
                .put("switch_on_session_reset", Value::from(*v)),
            Edit::AdvisorEligibility(mode) => root
                .child("pool", &pool())?
                .put("advisor_eligibility", Value::from(advisor_word(*mode))),
            Edit::QuotaProbeSeconds(secs) => root
                .child("pool", &pool())?
                .put("quota_probe_seconds", Value::from(i64::from(*secs))),
            Edit::ProbeDisabledAccounts(v) => root
                .child("pool", &pool())?
                .put("probe_disabled_accounts", Value::from(*v)),
            Edit::DistributeSessions(mode) => root
                .child("pool", &pool())?
                .put("distribute_sessions", Value::from(mode.as_str())),
            Edit::PersistSessionAffinity(v) => root
                .child("pool", &pool())?
                .put("persist_session_affinity", Value::from(*v)),
            Edit::WarmupSeconds(secs) => {
                let mut pool_spot = root.child("pool", &pool())?;
                pool_spot.put("warmup_seconds", Value::from(i64::from(*secs)));
                pool_spot.remove("warmup_schedule");
            }
            Edit::WarmupSchedule(sched) => edit_warmup_schedule(root, sched.as_ref())?,
            Edit::AutoRedeemResets(v) => root
                .child("pool", &pool())?
                .put("auto_redeem_resets", Value::from(*v)),
            Edit::SessionAdvice(cfg) => edit_session_advice(root, cfg)?,
            Edit::AccountAutoRedeemReset { account, enabled } => root
                .account(account)?
                .put("auto_redeem_reset", Value::from(*enabled)),
            Edit::ClientMode(mode) => root
                .child("proxy", &proxy())?
                .put("default_client_mode", Value::from(mode.as_str())),
            Edit::TerminalOnly(v) => root
                .child("proxy", &proxy())?
                .put("terminal_only", Value::from(*v)),
            Edit::EventLogging(mode) => root
                .child("proxy", &proxy())?
                .put("event_logging", Value::from(mode.as_str())),
            Edit::SessionTitlesEnabled(v) => root
                .child("proxy", &proxy())?
                .child("session_titles", &KeyPath::of("proxy.session_titles", None))?
                .put("enabled", Value::from(*v)),
            Edit::SessionTitlesWidth(cols) => root
                .child("proxy", &proxy())?
                .child("session_titles", &KeyPath::of("proxy.session_titles", None))?
                .put("width", Value::from(i64::from(*cols))),
            Edit::QuotaBarPercent(v) => root
                .child("display", &display())?
                .put("quota_bar_percent", Value::from(*v)),
            Edit::QuotaBarStretch(v) => root
                .child("display", &display())?
                .put("quota_bar_stretch", Value::from(*v)),
            Edit::AccountSort(sort) => root
                .child("display", &display())?
                .put("account_sort", Value::from(sort.as_str())),
            Edit::DisplayOrder { account, order } => root.set_or_remove_account_key(
                account,
                "display_order",
                order.map(|n| Value::from(i64::from(n))),
            )?,
            Edit::EndsAt { account, value } => edit_ends_at(root, account, value.as_deref())?,
            Edit::AllowedModels { account, models } => root.set_or_remove_account_key(
                account,
                "allowed_models",
                allowed_models_value(models),
            )?,
            Edit::AccountRouting { account, routing } => root.set_or_remove_account_key(
                account,
                "routing",
                routing.as_ref().map(|u| Value::from(u.to_canonical_url())),
            )?,
            Edit::AccountUpstream { account, upstream } => root.set_or_remove_account_key(
                account,
                "upstream",
                upstream.as_ref().map(|u| Value::from(u.as_str())),
            )?,
            Edit::UpstreamProxy(setting) => edit_upstream_proxy(root, setting)?,
            Edit::NoProxy(value) => edit_no_proxy(root, value.as_deref())?,
            Edit::SxMode(mode) => root
                .child("sx", &sx())?
                .put("mode", Value::from(mode.as_str())),
            Edit::SxApiKey(key) => root
                .child("sx", &sx())?
                .put("api_key", Value::from(key.as_str())),
            Edit::ClearSxApiKey => remove_section_key(root, "sx", "api_key"),
        }
        Ok(())
    }
}

fn advisor_word(mode: AdvisorEligibility) -> &'static str {
    match mode {
        AdvisorEligibility::Strict => "strict",
        AdvisorEligibility::Prefer => "prefer",
    }
}

fn remove_section_key(root: Spot<'_>, section: &str, key: &str) {
    if let Some(mut table) = root.existing(section) {
        table.remove(key);
    }
}

fn edit_warmup_schedule(root: Spot<'_>, sched: Option<&WarmupSchedule>) -> Result<(), Error> {
    let mut pool_spot = root.child("pool", &KeyPath::of("pool", None))?;
    match sched {
        Some(s) => {
            pool_spot.put("warmup_seconds", Value::from(0_i64));
            let mut sub = InlineTable::new();
            sub.insert("mode", Value::from(s.mode.as_str()));
            sub.insert("reset_time", Value::from(s.reset_time.as_str()));
            sub.insert("timezone", Value::from(s.timezone.as_str()));
            if let Some(anchor) = &s.anchor_reset_at {
                sub.insert("anchor_reset_at", Value::from(anchor.as_str()));
            }
            sub.fmt();
            pool_spot.put("warmup_schedule", Value::InlineTable(sub));
        }
        None => pool_spot.remove("warmup_schedule"),
    }
    Ok(())
}

fn edit_session_advice(root: Spot<'_>, cfg: &SessionAdviceConfig) -> Result<(), Error> {
    let mut sub = root
        .child("pool", &KeyPath::of("pool", None))?
        .child("session_advice", &KeyPath::of("pool.session_advice", None))?;
    sub.put("enabled", Value::from(cfg.enabled));
    sub.put(
        "max_context_tokens",
        Value::from(cfg.max_context_tokens as i64),
    );
    sub.put(
        "cooldown_minutes",
        Value::from(i64::from(cfg.cooldown_minutes)),
    );
    sub.put("ask", Value::from(cfg.ask));
    Ok(())
}

fn edit_ends_at(root: Spot<'_>, account: &AccountName, value: Option<&str>) -> Result<(), Error> {
    let val = match value {
        Some(raw) => {
            let trimmed = raw.trim();
            if crate::ends_at::parse_ends_at_str(trimmed).is_none() {
                return Err(Error::Invalid {
                    key: KeyPath::of(keys::ACCOUNT_ENDS_AT.path, Some(account.as_str())),
                    allowed: keys::ACCOUNT_ENDS_AT.allowed,
                    found: None,
                });
            }
            Some(Value::from(trimmed))
        }
        None => None,
    };
    root.set_or_remove_account_key(account, "ends_at", val)
}

fn allowed_models_value(models: &[ModelPattern]) -> Option<Value> {
    if models.is_empty() {
        return None;
    }
    let mut arr = Array::new();
    for pat in models {
        arr.push(pat.as_str());
    }
    Some(Value::Array(arr))
}

fn edit_upstream_proxy(root: Spot<'_>, setting: &UpstreamProxySetting) -> Result<(), Error> {
    let proxy = KeyPath::of("proxy", None);
    match setting {
        UpstreamProxySetting::InheritEnv => remove_section_key(root, "proxy", "upstream_proxy"),
        UpstreamProxySetting::Disabled => {
            root.child("proxy", &proxy)?
                .put("upstream_proxy", Value::from(false));
        }
        UpstreamProxySetting::Url(url) => {
            root.child("proxy", &proxy)?
                .put("upstream_proxy", Value::from(url.to_canonical_url()));
        }
    }
    Ok(())
}

fn edit_no_proxy(root: Spot<'_>, value: Option<&str>) -> Result<(), Error> {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(list) => root
            .child("proxy", &KeyPath::of("proxy", None))?
            .put("no_proxy", Value::from(list)),
        None => remove_section_key(root, "proxy", "no_proxy"),
    }
    Ok(())
}

/// The byte-order mark a UTF-8 file may start with.
const MARK: char = '\u{feff}';

/// What `toml_edit` does not keep of a file's layout: it drops a byte-order
/// mark, ends every line with LF, and ends the last line too. An edit puts
/// back what the file had.
struct Layout<'t> {
    /// The text after the byte-order mark.
    body: &'t str,
    mark: bool,
    /// Whether the lines end with CRLF. A file with both endings is written
    /// with its first line's, which keeps the rule simple.
    crlf: bool,
    /// Whether the last line has no line break.
    open_end: bool,
}

impl<'t> Layout<'t> {
    fn of(text: &'t str) -> Layout<'t> {
        let (mark, body) = match text.strip_prefix(MARK) {
            Some(body) => (true, body),
            None => (false, text),
        };
        Layout {
            body,
            mark,
            crlf: body
                .split_once('\n')
                .is_some_and(|(first, _)| first.ends_with('\r')),
            open_end: !body.is_empty() && !body.ends_with('\n'),
        }
    }

    /// `rendered`, as `toml_edit` wrote it, in the file's layout.
    fn restore(&self, rendered: &str) -> String {
        // `toml_edit` keeps a CRLF only inside a multi-line string.
        let mut text = rendered.replace("\r\n", "\n");
        if self.open_end && text.ends_with('\n') {
            text.pop();
        }
        if self.crlf {
            text = text.replace('\n', "\r\n");
        }
        if self.mark {
            text.insert(0, MARK);
        }
        text
    }
}

/// A table of the file, and whether it is written inline, `{ ... }`.
struct Spot<'t> {
    table: &'t mut dyn TableLike,
    inline: bool,
}

impl<'t> Spot<'t> {
    /// The table `key`, made when the file has none. A new table is
    /// implicit, so it has a header only once it holds a value, and it is
    /// dotted or inline when its parent is, so it is written the way its
    /// neighbors are.
    fn child(self, key: &str, shown: &KeyPath) -> Result<Spot<'t>, Error> {
        let Spot { table, inline } = self;
        if !table.contains_key(key) {
            let mut place = Spot { table, inline };
            if inline {
                place.insert(key, Value::InlineTable(InlineTable::new()));
            } else {
                let mut new = Table::new();
                new.set_implicit(true);
                new.set_dotted(place.table.is_dotted());
                place.table.insert(key, Item::Table(new));
            }
            return place.child(key, shown);
        }
        let item = table.get_mut(key).ok_or_else(|| not_table(shown, None))?;
        Spot::of(item).ok_or_else(|| not_table(shown, None))
    }

    /// `item` as a place, when it is a table.
    fn of(item: &'t mut Item) -> Option<Spot<'t>> {
        let inline = item.is_inline_table();
        let table = item.as_table_like_mut()?;
        Some(Spot { table, inline })
    }

    /// The table `accounts.<account>`, made when the file has none.
    fn account(self, account: &AccountName) -> Result<Spot<'t>, Error> {
        let shown = KeyPath::of("accounts.*", Some(account.as_str()));
        self.child("accounts", &KeyPath::of("accounts", None))?
            .child(account.as_str(), &shown)
    }

    /// Sets `key` under `accounts.<account>` when `value` is `Some`, or removes
    /// `key` from an existing account table without creating one when `None`.
    fn set_or_remove_account_key(
        self,
        account: &AccountName,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), Error> {
        match value {
            Some(v) => self.account(account)?.put(key, v),
            None => {
                if let Some(mut acc) = self
                    .existing("accounts")
                    .and_then(|accounts| accounts.existing(account.as_str()))
                {
                    acc.remove(key);
                }
            }
        }
        Ok(())
    }

    /// The table `key`, when the file has one.
    fn existing(self, key: &str) -> Option<Spot<'t>> {
        Spot::of(self.table.get_mut(key)?)
    }

    /// Sets `key` to `value`. A value already there is replaced in place and
    /// keeps its spacing and the comment after it.
    fn put(&mut self, key: &str, value: Value) {
        match self.table.get_mut(key) {
            Some(Item::Value(old)) => replace(old, value),
            Some(item @ (Item::None | Item::Table(_) | Item::ArrayOfTables(_))) => {
                *item = Item::Value(value);
                // A table's key was spaced for a header; it is spaced now as
                // the key of a value.
                if let Some(mut written) = self.table.key_mut(key) {
                    written.fmt();
                }
            }
            None => self.insert(key, value),
        }
    }

    /// Adds `key` at the end. An inline table keeps the space before its
    /// `}` after its last value, so that space moves to the new last value.
    fn insert(&mut self, key: &str, mut value: Value) {
        if self.inline {
            let last = self.table.iter_mut().last();
            if let Some(space) = last.and_then(|(_, item)| take_space(item)) {
                value.decor_mut().set_suffix(space);
            }
        }
        self.table.insert(key, Item::Value(value));
    }

    /// Removes `key`. When it was the last value of an inline table, the
    /// space before the `}` moves to the value that is last now.
    fn remove(&mut self, key: &str) {
        let last = self
            .table
            .iter()
            .last()
            .is_some_and(|(name, _)| name == key);
        let space = self.table.remove(key).as_mut().and_then(take_space);
        if let Some(space) = space.filter(|_| self.inline && last) {
            let last = self.table.iter_mut().last();
            if let Some(value) = last.and_then(|(_, item)| item.as_value_mut()) {
                value.decor_mut().set_suffix(space);
            }
        }
    }
}

/// The space after `item`'s value, which it gives up, when that is all that
/// follows it. A value whose suffix is a comment keeps it.
fn take_space(item: &mut Item) -> Option<String> {
    let value = item.as_value_mut()?;
    let space = value.decor().suffix()?.as_str()?.to_owned();
    if !space.trim().is_empty() {
        return None;
    }
    value.decor_mut().set_suffix("");
    Some(space)
}

/// The error for a place that must be a table. The check before an edit
/// refuses such a file, so an edit meets this only if that check changes.
fn not_table(shown: &KeyPath, item: Option<&Item>) -> Error {
    Error::Invalid {
        key: shown.clone(),
        allowed: TABLE,
        found: item.map(read::describe),
    }
}

/// Puts `value` in place of `old`, with `old`'s spacing and comment. A
/// value equal to `old` leaves `old` as it is written (`0x10`, `9.5e-1`,
/// single-quoted string), so an edit that changes no value changes no text.
fn replace(old: &mut Value, mut value: Value) {
    if same_scalar(old, &value) {
        return;
    }
    *value.decor_mut() = old.decor().clone();
    *old = value;
}

fn same_scalar(a: &Value, b: &Value) -> bool {
    let integers = a.as_integer().zip(b.as_integer());
    let floats = a.as_float().zip(b.as_float());
    let bools = a.as_bool().zip(b.as_bool());
    let strings = a.as_str().zip(b.as_str());
    integers.is_some_and(|(a, b)| a == b)
        || floats.is_some_and(|(a, b)| a == b)
        || bools.is_some_and(|(a, b)| a == b)
        || strings.is_some_and(|(a, b)| a == b)
}

fn ratio(ratio: Ratio) -> Value {
    Value::from(ratio.value())
}

/// An inline table of `entries`, spaced as `toml_edit` spaces a new one.
fn inline<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let mut table = InlineTable::new();
    for (key, value) in entries {
        table.insert(key, value);
    }
    table.fmt();
    Value::InlineTable(table)
}

/// The pool's `switch_threshold`, in `place`.
fn set_threshold(mut place: Spot, edit: ThresholdEdit) {
    match edit {
        ThresholdEdit::Whole(new) => place.put("switch_threshold", ratio(new)),
        ThresholdEdit::Entry(ThresholdKey::Default, new) => set_entry(place, "default", new, true),
        ThresholdEdit::Entry(entry @ ThresholdKey::Bucket(_), new) => {
            set_entry(place, entry.name(), new, false);
        }
        ThresholdEdit::Drop(bucket) => drop_entry(place, ThresholdKey::Bucket(bucket).name()),
    }
}

/// The entry `name` of `place`'s threshold. `default` says the entry is the
/// table's default, which a plain number already is.
fn set_entry(mut place: Spot, name: &str, new: Ratio, default: bool) {
    let Some(item) = place.table.get_mut("switch_threshold") else {
        let value = if default {
            ratio(new)
        } else {
            inline([(name, ratio(new))])
        };
        place.insert("switch_threshold", value);
        return;
    };
    if item.is_table_like() {
        if let Some(mut entries) = Spot::of(item) {
            entries.put(name, ratio(new));
        }
        return;
    }
    if let Item::Value(old) = item {
        let value = if default {
            ratio(new)
        } else {
            inline([("default", old.clone()), (name, ratio(new))])
        };
        replace(old, value);
    }
}

/// What remains of a threshold table after removing one bucket entry.
enum RemainingThreshold {
    /// Other bucket entries remain, so keep the table.
    Table,
    /// Only `default` remains, so collapse the table back to a single number.
    Default(Value),
    /// No entries remain, so remove the key and fall back to the built-in default.
    Nothing,
}

/// Removes `name` from the threshold table in `place`, collapsing or dropping
/// the table when no bucket overrides remain.
fn drop_entry(mut place: Spot, name: &str) {
    let remaining = {
        let Some(mut entries) = place.table.get_mut("switch_threshold").and_then(Spot::of) else {
            return;
        };
        if !entries.table.contains_key(name) {
            return;
        }
        entries.remove(name);
        let mut keys = entries.table.iter().map(|(key, _)| key);
        match (keys.next(), keys.next()) {
            (None, _) => RemainingThreshold::Nothing,
            (Some("default"), None) => match entries.table.get("default") {
                Some(Item::Value(default)) => RemainingThreshold::Default(default.clone()),
                Some(_) | None => RemainingThreshold::Table,
            },
            (Some(_), _) => RemainingThreshold::Table,
        }
    };
    match remaining {
        RemainingThreshold::Table => {}
        RemainingThreshold::Default(mut default) => {
            default.decor_mut().clear();
            place.put("switch_threshold", default);
        }
        RemainingThreshold::Nothing => place.remove("switch_threshold"),
    }
}

/// Renames the account's table where it stands. The tables after it are
/// taken out and put back in their order, each with its own key's spacing,
/// because a table keeps its keys in order and has no rename of its own.
fn rename(root: &mut dyn TableLike, from: &AccountName, to: &AccountName) -> Result<(), Error> {
    if from == to {
        return Ok(());
    }
    let accounts = root.get_mut("accounts");
    let has = |name: &AccountName| {
        accounts
            .as_deref()
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.contains_key(name.as_str()))
    };
    // A rename whose old table is gone has been made already, by a run that
    // a crash cut short, so it is made again as nothing.
    if !has(from) {
        return Ok(());
    }
    if has(to) {
        return Err(Error::AccountExists {
            from: KeyPath::of("accounts.*", Some(from.as_str())),
            to: KeyPath::of("accounts.*", Some(to.as_str())),
        });
    }
    match accounts {
        Some(Item::Table(table)) => rename_in_table(table, from.as_str(), to.as_str()),
        Some(Item::Value(Value::InlineTable(table))) => {
            rename_in_inline(table, from.as_str(), to.as_str());
        }
        Some(Item::None | Item::Value(_) | Item::ArrayOfTables(_)) | None => {}
    }
    Ok(())
}

/// `key` with its text changed to `name` and its spacing kept.
fn renamed(key: &Key, name: &str) -> Key {
    Key::new(name)
        .with_leaf_decor(key.leaf_decor().clone())
        .with_dotted_decor(key.dotted_decor().clone())
}

fn rename_in_table(table: &mut Table, from: &str, to: &str) {
    let names: Vec<String> = table.iter().map(|(name, _)| name.to_owned()).collect();
    let Some(start) = names.iter().position(|name| name == from) else {
        return;
    };
    let moved: Vec<(Key, Item)> = names
        .iter()
        .skip(start)
        .filter_map(|name| table.remove_entry(name))
        .collect();
    for (key, item) in moved {
        let key = if key.get() == from {
            renamed(&key, to)
        } else {
            key
        };
        table.insert_formatted(&key, item);
    }
}

fn rename_in_inline(table: &mut InlineTable, from: &str, to: &str) {
    let names: Vec<String> = table.iter().map(|(name, _)| name.to_owned()).collect();
    let Some(start) = names.iter().position(|name| name == from) else {
        return;
    };
    let moved: Vec<(Key, Value)> = names
        .iter()
        .skip(start)
        .filter_map(|name| table.remove_entry(name))
        .collect();
    for (key, value) in moved {
        let key = if key.get() == from {
            renamed(&key, to)
        } else {
            key
        };
        table.insert_formatted(&key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(name: &str) -> AccountName {
        AccountName::new(name).unwrap()
    }

    fn ratio(value: f64) -> Ratio {
        Ratio::new(value).unwrap()
    }

    /// `edits` made in turn on `text`.
    fn edited(text: &str, edits: &[Edit]) -> String {
        edits.iter().fold(text.to_owned(), |text, edit| {
            edit.apply(&text)
                .unwrap_or_else(|error| panic!("{edit:?} on {text}: {error}"))
        })
    }

    #[test]
    fn edits_leave_every_comment_blank_line_and_key_outside_the_edited_value_as_it_was() {
        let text = "\
# Tug's settings.     A comment with odd spacing.

testing=false   # tests stay off


[pool]   # the pool
switch_threshold   =   0.95     # rotate early
  hold_seconds=0
storm_ramp = { enabled = true,start = 1 }   # inline, odd spacing

# Accounts, by name.
[accounts.work]  # the main one
priority   = 1    # first

\t# a comment indented with a tab
[accounts.\"my alt\"]
switch_threshold = {unified7d_fable=0.8,   default = 0.9}

[proxy]
port = 4000
";
        let edits = [
            Edit::PoolThreshold(ThresholdEdit::Entry(
                ThresholdKey::Bucket(Bucket::Fable),
                ratio(0.9),
            )),
            Edit::HoldSeconds(3600),
            Edit::Priority {
                account: name("work"),
                place: Place::At(2),
            },
            Edit::RenameAccount {
                from: name("work"),
                to: name("main"),
            },
            Edit::Priority {
                account: name("spare"),
                place: Place::At(3),
            },
        ];
        let expected = "\
# Tug's settings.     A comment with odd spacing.

testing=false   # tests stay off


[pool]   # the pool
switch_threshold   =   { default = 0.95, unified7d_fable = 0.9 }     # rotate early
  hold_seconds=3600
storm_ramp = { enabled = true,start = 1 }   # inline, odd spacing

# Accounts, by name.
[accounts.main]  # the main one
priority   = 2    # first

\t# a comment indented with a tab
[accounts.\"my alt\"]
switch_threshold = {unified7d_fable=0.8,   default = 0.9}

[accounts.spare]
priority = 3

[proxy]
port = 4000
";
        assert_eq!(edited(text, &edits), expected);
    }

    #[test]
    fn a_multi_line_array_outside_the_edit_is_left_as_it_was() {
        // No key holds an array, so the check refuses this file. The edit
        // itself is made on the document, as `apply` makes it after the check,
        // to show that it keeps the array's layout.
        let text = "\
[pool]
hold_seconds = 0 # none

[profiles.main]
accounts = [
    \"work\",   # first
  \"alt\" ,
]

[accounts.work]
priority = 1
";
        let mut doc = read::document(text).unwrap();
        let config = Config::default();
        Edit::HoldSeconds(60).change(&mut doc, &config).unwrap();
        Edit::Priority {
            account: name("work"),
            place: Place::At(5),
        }
        .change(&mut doc, &config)
        .unwrap();
        let expected = "\
[pool]
hold_seconds = 60 # none

[profiles.main]
accounts = [
    \"work\",   # first
  \"alt\" ,
]

[accounts.work]
priority = 5
";
        assert_eq!(doc.to_string(), expected);
    }

    #[test]
    fn a_whole_threshold_replaces_a_table_of_them() {
        let text = "\
[pool]
hold_seconds = 60

# Thresholds by bucket.
[pool.switch_threshold]
default = 0.98
unified7d_fable = 0.9

[proxy]
port = 1
";
        let expected = "\
[pool]
hold_seconds = 60
switch_threshold = 0.95

[proxy]
port = 1
";
        let edit = Edit::PoolThreshold(ThresholdEdit::Whole(ratio(0.95)));
        assert_eq!(edited(text, &[edit]), expected);
    }

    #[test]
    fn a_threshold_entry_turns_a_number_into_a_table_with_that_number_as_its_default() {
        let fable = |value| ThresholdEdit::Entry(ThresholdKey::Bucket(Bucket::Fable), ratio(value));
        let default = |value| ThresholdEdit::Entry(ThresholdKey::Default, ratio(value));
        let cases = [
            (
                "[pool]\nswitch_threshold = 0.95 # high\n",
                fable(0.9),
                "[pool]\nswitch_threshold = { default = 0.95, unified7d_fable = 0.9 } # high\n",
            ),
            (
                "[pool]\nswitch_threshold = 0.95 # high\n",
                default(0.9),
                "[pool]\nswitch_threshold = 0.9 # high\n",
            ),
            (
                "[pool]\nhold_seconds = 1\n",
                fable(0.9),
                "[pool]\nhold_seconds = 1\nswitch_threshold = { unified7d_fable = 0.9 }\n",
            ),
            (
                "[pool]\nhold_seconds = 1\n",
                default(0.9),
                "[pool]\nhold_seconds = 1\nswitch_threshold = 0.9\n",
            ),
            (
                "[pool.switch_threshold]\ndefault = 0.98 # the rest\nunified5h = 0.9\n",
                fable(0.8),
                "[pool.switch_threshold]\ndefault = 0.98 # the rest\nunified5h = 0.9\n\
                 unified7d_fable = 0.8\n",
            ),
            (
                "[pool.switch_threshold]\ndefault = 0.98 # the rest\nunified5h = 0.9\n",
                default(0.97),
                "[pool.switch_threshold]\ndefault = 0.97 # the rest\nunified5h = 0.9\n",
            ),
        ];
        for (text, edit, expected) in cases {
            assert_eq!(
                edited(text, &[Edit::PoolThreshold(edit)]),
                expected,
                "{edit:?}"
            );
        }
    }

    #[test]
    fn the_limit_on_held_requests_is_set_in_the_pool_table_and_read_back() {
        let held = |count| Edit::MaxHeld(NonZeroU32::new(count).unwrap());
        let text = "[pool]\nhold_seconds = 60 # an hour\n\n[proxy]\nport = 1\n";
        let once = edited(text, &[held(64)]);
        assert_eq!(
            once,
            "[pool]\nhold_seconds = 60 # an hour\nmax_held = 64\n\n[proxy]\nport = 1\n"
        );
        assert_eq!(once.parse::<Config>().unwrap().max_held().get(), 64);
        assert_eq!(
            edited(&once, &[held(8)]),
            "[pool]\nhold_seconds = 60 # an hour\nmax_held = 8\n\n[proxy]\nport = 1\n"
        );
        assert_eq!(edited(&once, &[held(64)]), once);
        assert_eq!(edited("", &[held(1)]), "[pool]\nmax_held = 1\n");
    }

    #[test]
    fn a_setting_in_a_file_without_its_table_makes_the_table_at_the_end() {
        assert_eq!(
            edited("", &[Edit::HoldSeconds(60)]),
            "[pool]\nhold_seconds = 60\n"
        );
        let priority = Edit::Priority {
            account: name("my work"),
            place: Place::At(1),
        };
        assert_eq!(
            edited("[proxy]\nport = 1\n", &[priority]),
            "[proxy]\nport = 1\n\n[accounts.\"my work\"]\npriority = 1\n"
        );
    }

    #[test]
    fn an_inline_table_keeps_the_space_before_its_closing_brace() {
        let fable = Edit::PoolThreshold(ThresholdEdit::Entry(
            ThresholdKey::Bucket(Bucket::Fable),
            ratio(0.9),
        ));
        assert_eq!(
            edited(
                "[pool]\nswitch_threshold = { default = 0.98 }\n",
                std::slice::from_ref(&fable)
            ),
            "[pool]\nswitch_threshold = { default = 0.98, unified7d_fable = 0.9 }\n"
        );
        assert_eq!(
            edited("[pool]\nswitch_threshold = {default = 0.98}\n", &[fable]),
            "[pool]\nswitch_threshold = {default = 0.98, unified7d_fable = 0.9}\n"
        );
        assert_eq!(
            edited(
                "accounts = { work = {}, alt = { priority = 2 } }\n",
                &[Edit::RemoveAccount(name("alt"))]
            ),
            "accounts = { work = {} }\n"
        );
    }

    #[test]
    fn a_new_accounts_table_is_written_as_its_neighbors_are() {
        let alt = Edit::Priority {
            account: name("alt"),
            place: Place::At(2),
        };
        let dotted = "accounts.work.priority = 1 # first\n\n[proxy]\nport = 1\n";
        assert_eq!(
            edited(dotted, std::slice::from_ref(&alt)),
            "accounts.work.priority = 1 # first\naccounts.alt.priority = 2\n\n[proxy]\nport = 1\n"
        );
        let inline = "accounts = { work = { priority = 1 } }\n";
        assert_eq!(
            edited(inline, &[alt]),
            "accounts = { work = { priority = 1 }, alt = { priority = 2 } }\n"
        );
    }

    #[test]
    fn a_rename_renames_the_table_and_every_table_inside_it_where_they_stand() {
        let text = "\
# Main.
[accounts.work] # mine
priority = 1

[accounts.work.switch_threshold]
unified7d_fable = 0.8

[accounts.alt]
priority = 2
";
        let rename = Edit::RenameAccount {
            from: name("work"),
            to: name("my main"),
        };
        let expected = "\
# Main.
[accounts.\"my main\"] # mine
priority = 1

[accounts.\"my main\".switch_threshold]
unified7d_fable = 0.8

[accounts.alt]
priority = 2
";
        assert_eq!(edited(text, &[rename]), expected);
    }

    #[test]
    fn a_rename_keeps_the_order_of_dotted_and_inline_accounts() {
        let rename = Edit::RenameAccount {
            from: name("work"),
            to: name("main"),
        };
        let dotted = "accounts.work.priority = 1 # one\n# two\naccounts.alt.priority = 2\n";
        assert_eq!(
            edited(dotted, std::slice::from_ref(&rename)),
            "accounts.main.priority = 1 # one\n# two\naccounts.alt.priority = 2\n"
        );
        let inline = "accounts = {  work = { priority = 1 },alt = { priority = 2 } }\n";
        assert_eq!(
            edited(inline, &[rename]),
            "accounts = {  main = { priority = 1 },alt = { priority = 2 } }\n"
        );
    }

    #[test]
    fn a_rename_onto_a_name_the_file_has_is_refused() {
        let text = "[accounts.work]\npriority = 1\n\n[accounts.alt]\npriority = 2\n";
        let rename = Edit::RenameAccount {
            from: name("work"),
            to: name("alt"),
        };
        let error = rename.apply(text).unwrap_err();
        assert_eq!(
            error.full().to_string(),
            "cannot rename `accounts.work` to `accounts.alt`: the file already has `accounts.alt`"
        );
        assert_eq!(
            error.safe().to_string(),
            "cannot rename `accounts.<an account>` to `accounts.<an account>`: the file already \
             has `accounts.<an account>` (line 4, column 11)"
        );
    }

    /// A rename that a crash cut short, after the file's table took the new
    /// name and before the record was saved, is made again from the start. The
    /// file then has no table for the old name and one for the new, and the
    /// rename finds nothing to do. A file with no table for either name, or no
    /// accounts at all, changes by no byte either.
    #[test]
    fn a_rename_with_no_table_for_the_old_name_changes_nothing() {
        let rename = Edit::RenameAccount {
            from: name("work"),
            to: name("main"),
        };
        let texts = [
            "[accounts.main] # renamed already\npriority = 2\n",
            "accounts = { main = { priority = 2 } }\n",
            "accounts.main.priority = 2\n",
            "[accounts.alt]\npriority = 2\n",
            "[pool]\nhold_seconds = 0\n",
            "",
        ];
        for text in texts {
            assert_eq!(rename.apply(text).unwrap(), text, "{text}");
        }
    }

    /// Relative placements compute one below the minimum (including 0 for
    /// unlisted accounts) or one above the maximum across the current text.
    #[test]
    fn a_priority_goes_one_below_the_lowest_or_one_above_the_highest() {
        let text = "\
[accounts.\"a (Acme)\"]
priority = 0

[accounts.\"a (Beta)\"]
priority = 3

[accounts.solo] # the one that moves
priority = 7 # was last
";
        let solo = |place| Edit::Priority {
            account: name("solo"),
            place,
        };
        let at = |number: &str| text.replace("priority = 7", &format!("priority = {number}"));
        let first = edited(text, &[solo(Place::First)]);
        assert_eq!(first, at("-1"));
        let last = edited(&first, &[solo(Place::Last)]);
        assert_eq!(last, at("4"));
        assert_eq!(edited(&last, &[solo(Place::At(2))]), at("2"));
        assert_eq!(edited(&last, &[solo(Place::At(0))]), at("0"));
        assert_eq!(
            edited(text, &[solo(Place::First), solo(Place::First)]),
            at("-2")
        );

        // An account the file does not list has priority 0, and so does one
        // whose table sets none: so first is never above -1 and last never
        // below 1.
        let new = |place| Edit::Priority {
            account: name("new"),
            place,
        };
        let below = "[accounts.a]\npriority = -3\n\n[accounts.b]\nswitch_threshold = 0.9\n";
        let above = "[accounts.a]\npriority = 5\n";
        let cases = [
            (below, Place::First, -4),
            (below, Place::Last, 1),
            (above, Place::First, -1),
            (above, Place::Last, 6),
            ("", Place::First, -1),
            ("", Place::Last, 1),
        ];
        for (text, place, number) in cases {
            let added = if text.is_empty() {
                format!("[accounts.new]\npriority = {number}\n")
            } else {
                format!("{text}\n[accounts.new]\npriority = {number}\n")
            };
            assert_eq!(edited(text, &[new(place)]), added, "{place:?} on {text}");
        }
    }

    /// When the file already holds the lowest or the highest priority there
    /// is, no number is left below or above it. The edit is refused with the
    /// key and the number it would have written, and nothing changes.
    #[test]
    fn a_priority_with_no_number_left_below_or_above_is_refused() {
        let cases = [
            (
                "[accounts.a]\npriority = -2147483648\n",
                Place::First,
                "-2147483649",
            ),
            (
                "[accounts.a]\npriority = 2147483647\n",
                Place::Last,
                "2147483648",
            ),
        ];
        for (text, place, number) in cases {
            let edit = Edit::Priority {
                account: name("b"),
                place,
            };
            assert_eq!(
                edit.apply(text).unwrap_err().full().to_string(),
                format!(
                    "`accounts.b.priority` must be a whole number from -2147483648 to \
                     2147483647, not {number}"
                )
            );
        }
    }

    /// Dropping the last bucket override collapses a `{ default = ... }` table
    /// back to a single scalar, or removes the key entirely if no default was set.
    #[test]
    fn dropping_a_buckets_threshold_leaves_a_number_when_only_the_default_is_left() {
        let weekly = Edit::PoolThreshold(ThresholdEdit::Drop(Bucket::Weekly));
        let cases = [
            (
                "[pool]\nswitch_threshold = { default = 0.98, unified7d = 0.9 } # by bucket\n\
                 hold_seconds = 0\n",
                "[pool]\nswitch_threshold = 0.98 # by bucket\nhold_seconds = 0\n",
            ),
            (
                "[pool]\nhold_seconds = 0\n\n# Thresholds by bucket.\n[pool.switch_threshold]\n\
                 default = 0.98 # the rest\nunified7d = 0.9\n\n[proxy]\nport = 1\n",
                "[pool]\nhold_seconds = 0\nswitch_threshold = 0.98\n\n[proxy]\nport = 1\n",
            ),
            (
                "pool.switch_threshold.default = 0.98\npool.switch_threshold.unified7d = 0.9\n",
                "pool.switch_threshold = 0.98\n",
            ),
            (
                "[pool]\nswitch_threshold = { unified7d = 0.9, default = 9.8e-1 }\n",
                "[pool]\nswitch_threshold = 9.8e-1\n",
            ),
            (
                "[pool]\nswitch_threshold = { default = 0.98, unified7d = 0.9, unified5h = 0.8 }\n",
                "[pool]\nswitch_threshold = { default = 0.98, unified5h = 0.8 }\n",
            ),
            (
                "[pool]\nswitch_threshold = { unified7d = 0.9, unified7d_fable = 0.8 }\n",
                "[pool]\nswitch_threshold = { unified7d_fable = 0.8 }\n",
            ),
            (
                "[pool]\nhold_seconds = 0\nswitch_threshold = { unified7d = 0.9 }\n",
                "[pool]\nhold_seconds = 0\n",
            ),
        ];
        for (text, expected) in cases {
            let dropped = edited(text, std::slice::from_ref(&weekly));
            assert_eq!(dropped, expected, "{text}");
            let pool = *dropped.parse::<Config>().unwrap().pool().thresholds();
            assert_eq!(pool.own(Bucket::Weekly), None, "{text}");
        }
        // An entry the file does not have, a number and no threshold at all
        // leave the text as it is, byte for byte.
        let nothing = [
            "[pool]\nswitch_threshold = { default = 0.98, unified5h = 0.9 }\n",
            "[pool]\nswitch_threshold = 0.95 # one number\n",
            "[pool]\nhold_seconds = 0\n",
            "",
        ];
        for text in nothing {
            assert_eq!(edited(text, std::slice::from_ref(&weekly)), text);
        }
    }

    #[test]
    fn removing_an_account_removes_its_table_with_the_comments_above_it() {
        let text = "\
[pool]
hold_seconds = 0

# The work account.
[accounts.work]
priority = 1

[accounts.work.switch_threshold]
default = 0.9

# The spare one.
[accounts.alt]
priority = 2
";
        let expected = "\
[pool]
hold_seconds = 0

# The spare one.
[accounts.alt]
priority = 2
";
        assert_eq!(edited(text, &[Edit::RemoveAccount(name("work"))]), expected);
        assert_eq!(
            edited(expected, &[Edit::RemoveAccount(name("work"))]),
            expected
        );
    }

    /// Edge-case file layouts: CRLF line endings, a UTF-8 BOM, no trailing
    /// newline, and mixed line endings.
    const CRLF: &str =
        "# c\r\n[pool]\r\nhold_seconds = 0 # none\r\n\r\n[accounts.work]\r\npriority = 1\r\n";
    const WITH_MARK: &str = "\u{feff}# c\n[pool]\nhold_seconds = 0\n";
    const OPEN_END: &str = "[pool]\nhold_seconds = 0";
    const MIXED_CRLF_FIRST: &str = "# c\r\n[pool]\nhold_seconds = 0\r\n";
    const MIXED_LF_FIRST: &str = "# c\n[pool]\r\nhold_seconds = 0\r\n";

    #[test]
    fn an_edit_keeps_the_files_line_endings_and_byte_order_mark() {
        let spare = Edit::Priority {
            account: name("spare"),
            place: Place::At(3),
        };
        let hold = Edit::HoldSeconds(60);
        let cases = [
            (
                CRLF,
                &hold,
                "# c\r\n[pool]\r\nhold_seconds = 60 # none\r\n\r\n[accounts.work]\r\npriority = 1\r\n",
            ),
            (
                CRLF,
                &spare,
                "# c\r\n[pool]\r\nhold_seconds = 0 # none\r\n\r\n[accounts.work]\r\npriority = 1\r\n\
                 \r\n[accounts.spare]\r\npriority = 3\r\n",
            ),
            (WITH_MARK, &hold, "\u{feff}# c\n[pool]\nhold_seconds = 60\n"),
            (OPEN_END, &hold, "[pool]\nhold_seconds = 60"),
            (
                OPEN_END,
                &spare,
                "[pool]\nhold_seconds = 0\n\n[accounts.spare]\npriority = 3",
            ),
            ("[pool]", &hold, "[pool]\nhold_seconds = 60"),
            (
                "\u{feff}[pool]\r\nhold_seconds = 0",
                &hold,
                "\u{feff}[pool]\r\nhold_seconds = 60",
            ),
            // A file with both endings is written with its first line's.
            (
                MIXED_CRLF_FIRST,
                &hold,
                "# c\r\n[pool]\r\nhold_seconds = 60\r\n",
            ),
            (MIXED_LF_FIRST, &hold, "# c\n[pool]\nhold_seconds = 60\n"),
        ];
        for (text, edit, expected) in cases {
            assert_eq!(
                edited(text, std::slice::from_ref(edit)),
                expected,
                "{text:?}"
            );
        }
    }

    #[test]
    fn an_edit_that_changes_no_value_returns_the_text_byte_for_byte() {
        let nothing = [
            Edit::RemoveAccount(name("nobody")),
            Edit::RenameAccount {
                from: name("nobody"),
                to: name("somebody"),
            },
            Edit::HoldSeconds(0),
        ];
        for text in [CRLF, WITH_MARK, OPEN_END, MIXED_CRLF_FIRST, MIXED_LF_FIRST] {
            for edit in &nothing {
                assert_eq!(edited(text, std::slice::from_ref(edit)), text, "{edit:?}");
            }
        }
        // A value set to what it already is, written another way, is kept
        // as it is written.
        let spelled = "[pool]\nhold_seconds = 0x10 # hex\nswitch_threshold = 9.5e-1\n\
                       [accounts.a]\npriority = +1_000\n";
        let same = [
            Edit::HoldSeconds(16),
            Edit::PoolThreshold(ThresholdEdit::Whole(ratio(0.95))),
            Edit::Priority {
                account: name("a"),
                place: Place::At(1000),
            },
        ];
        for edit in same {
            assert_eq!(
                edited(spelled, std::slice::from_ref(&edit)),
                spelled,
                "{edit:?}"
            );
        }
    }

    #[test]
    fn an_edit_of_a_file_that_fails_its_check_is_refused_with_the_checks_error() {
        let error = Edit::HoldSeconds(60)
            .apply("[pool]\nhold_second = 1\n")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unknown key `pool.hold_second`; the nearest known key is `pool.hold_seconds`"
        );
    }

    #[test]
    fn each_threshold_key_names_an_entry_of_the_table() {
        let keys = [
            ThresholdKey::Default,
            ThresholdKey::Bucket(Bucket::FiveHour),
            ThresholdKey::Bucket(Bucket::Weekly),
            ThresholdKey::Bucket(Bucket::Sonnet),
            ThresholdKey::Bucket(Bucket::Fable),
            ThresholdKey::Bucket(Bucket::Tokens),
            ThresholdKey::Bucket(Bucket::Requests),
        ];
        let names: Vec<&str> = keys.iter().map(|key| key.name()).collect();
        assert_eq!(names, keys::children("pool.switch_threshold"));
        assert_eq!(names, keys::children("accounts.*.switch_threshold"));
    }

    #[test]
    fn display_proxy_pool_and_display_order_edits_preserve_comments() {
        let before = "# Top\n[display]\naccount_sort = \"arranged\" # keep\n";
        let after = edited(
            before,
            &[
                Edit::QuotaBarPercent(true),
                Edit::QuotaBarStretch(false),
                Edit::AccountSort(AccountSort::FableReset),
                Edit::TerminalOnly(true),
                Edit::SessionTitlesWidth(24),
                Edit::DisplayOrder {
                    account: name("work"),
                    order: Some(2),
                },
            ],
        );
        assert!(after.contains("# Top") && after.contains("# keep"));
        let cfg: Config = after.parse().unwrap();
        assert_eq!(
            (
                cfg.display().quota_bar_percent(),
                cfg.display().quota_bar_stretch(),
                cfg.display().account_sort(),
                cfg.proxy().terminal_only(),
                cfg.proxy().session_titles_width(),
                cfg.account(&name("work")).display_order(),
            ),
            (true, false, AccountSort::FableReset, true, 24, Some(2))
        );
        let cleared = Edit::DisplayOrder {
            account: name("work"),
            order: None,
        }
        .apply(&after)
        .unwrap();
        assert_eq!(
            cleared
                .parse::<Config>()
                .unwrap()
                .account(&name("work"))
                .display_order(),
            None
        );
        assert_eq!(cfg.source("display.account_sort"), crate::ValueSource::File);
        assert_eq!(cfg.source("pool.hold_seconds"), crate::ValueSource::Default);
    }

    #[test]
    fn ends_at_edit_sets_updates_rejects_bad_and_clears_keeping_comments() {
        let initial = "# Top\n[accounts.work]\npriority = 1 # keep\n";
        let with_ends = Edit::EndsAt {
            account: name("work"),
            value: Some("2026-12-31T00:00:00Z".to_owned()),
        }
        .apply(initial)
        .unwrap();
        assert!(with_ends.contains("# Top") && with_ends.contains("# keep"));
        assert!(
            with_ends
                .parse::<Config>()
                .unwrap()
                .account(&name("work"))
                .ends_at()
                .is_some()
        );
        assert!(
            Edit::EndsAt {
                account: name("work"),
                value: Some("not-a-date".to_owned()),
            }
            .apply(&with_ends)
            .is_err()
        );
        let cleared = Edit::EndsAt {
            account: name("work"),
            value: None,
        }
        .apply(&with_ends)
        .unwrap();
        assert_eq!(
            cleared
                .parse::<Config>()
                .unwrap()
                .account(&name("work"))
                .ends_at(),
            None
        );
    }

    #[test]
    fn distribute_and_persist_affinity_edits_preserve_comments() {
        let initial = "# Top\n[pool]\n# keep\nhold_seconds = 0\n";
        let edited = edited(
            initial,
            &[
                Edit::DistributeSessions(DistributionMode::Adaptive),
                Edit::PersistSessionAffinity(true),
            ],
        );
        assert!(edited.contains("# Top") && edited.contains("# keep"));
        let parsed: Config = edited.parse().unwrap();
        assert_eq!(parsed.pool().distribute(), DistributionMode::Adaptive);
        assert!(parsed.pool().persist_session_affinity());
    }

    #[test]
    fn allowed_models_edit_sets_and_clears_preserving_comments() {
        let initial = "# Account settings\n[accounts.fable-api]\n# last resort\npriority = 100\n";
        let fable = ModelPattern::new("*fable*").unwrap();
        let set = Edit::AllowedModels {
            account: name("fable-api"),
            models: vec![fable.clone()],
        }
        .apply(initial)
        .unwrap();
        assert!(set.contains("# Account settings") && set.contains("# last resort"));
        assert!(set.contains("allowed_models = [\"*fable*\"]"));
        let parsed: Config = set.parse().unwrap();
        assert_eq!(
            parsed.account(&name("fable-api")).allowed_models(),
            &[fable]
        );

        let cleared = Edit::AllowedModels {
            account: name("fable-api"),
            models: Vec::new(),
        }
        .apply(&set)
        .unwrap();
        assert!(!cleared.contains("allowed_models"));
        assert!(
            cleared
                .parse::<Config>()
                .unwrap()
                .account(&name("fable-api"))
                .allowed_models()
                .is_empty()
        );
    }
}
