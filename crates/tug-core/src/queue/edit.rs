//! Edits of the config file serialized on the mutation queue: [`Core::edit`],
//! which updates settings and reloads them, plus the config-file steps of
//! account rename and removal.
//!
//! Each edit reads the file fresh, so a change made on disk since the settings
//! in force were read is kept. The file's lock is never waited for inside the
//! queue: it is tried for a quarter of a second, so a launch or another change
//! never waits long behind a lock another program holds, and the caller is told
//! the lock was held.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tug_config::{
    AccountSort, ClientMode, ConfigFile, ConfigSecret, Edit, EventLogging, Place,
    ReservationConfig, RoutingUrl, StandingRuleConfig, SxMode, ThresholdEdit, ThresholdKey,
    UpstreamProxySetting, UpstreamUrl, WarmupSchedule,
};
use tug_domain::{
    AccountId, AccountName, AdvisorEligibility, Bucket, Command, DistributionMode, ModelPattern,
    Pool, ProfileName, RuleName, SessionAdviceConfig, Thresholds, apply, prepare,
};

use super::command::outcome;
use super::reload::{keep_fault, lost, refuse, settle};
use super::restart::restart_keys;
use super::{Job, Outcome, Reloaded};
use crate::core::Core;
use crate::error::Error;
use crate::save::{NotSaved, Save};
use crate::view::{self, AccountView};

/// How long an edit tries the config file's lock before failing.
const LOCK_TRY: Duration = Duration::from_millis(250);
/// Maximum attempts to re-read and re-apply an edit when the config file
/// changes concurrently on disk.
const MAX_EDIT_ATTEMPTS: usize = 3;
/// The buckets a threshold table may name, in the order of its keys.
const BUCKETS: [Bucket; 6] = [
    Bucket::FiveHour,
    Bucket::Weekly,
    Bucket::Sonnet,
    Bucket::Fable,
    Bucket::Tokens,
    Bucket::Requests,
];

/// A change to a setting or config rule, as `PATCH /v1/settings`, standing
/// rule endpoints, or profile reservation endpoints give it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEdit {
    /// Set the pool's threshold, whole, one entry of its table, or take one
    /// entry out.
    PoolThreshold(ThresholdEdit),
    /// Set an account's priority.
    Priority {
        /// The account.
        account: AccountId,
        /// Where it goes.
        place: Place,
    },
    /// Insert or replace a `[[rules]]` standing rule entry.
    UpsertStandingRule(StandingRuleConfig),
    /// Remove a `[[rules]]` standing rule entry by name.
    RemoveStandingRule(RuleName),
    /// Set or replace `[profiles.<profile>] reserve = { ... }`.
    UpsertProfileReservation {
        /// Profile name.
        profile: ProfileName,
        /// Reservation configuration.
        reservation: ReservationConfig,
    },
    /// Remove `[profiles.<profile>] reserve` (optionally only when matching
    /// `models`).
    RemoveProfileReservation {
        /// Profile name.
        profile: ProfileName,
        /// Optional model filter. Empty clears the profile's reservation.
        models: Vec<ModelPattern>,
    },
    /// Set `pool.prefer_soonest_weekly_reset`.
    PreferSoonestWeeklyReset(bool),
    /// Set `pool.switch_on_session_reset`.
    SwitchOnSessionReset(bool),
    /// Set `pool.advisor_eligibility`.
    AdvisorEligibility(AdvisorEligibility),
    /// Set `pool.distribute_sessions`.
    DistributeSessions(DistributionMode),
    /// Set `pool.persist_session_affinity`.
    PersistSessionAffinity(bool),
    /// Set `pool.quota_probe_seconds` (`0` = off, or `30..=604_800`).
    QuotaProbeSeconds(u32),
    /// Set `pool.probe_disabled_accounts`.
    ProbeDisabledAccounts(bool),
    /// Set `pool.warmup_seconds` (`0` = off, or `60..=86_400`). Clears
    /// `pool.warmup_schedule`.
    WarmupSeconds(u32),
    /// Set or clear `pool.warmup_schedule` (`Some` clears `pool.warmup_seconds`).
    WarmupSchedule(Option<WarmupSchedule>),
    /// Set `pool.auto_redeem_resets`.
    AutoRedeemResets(bool),
    /// Set `pool.session_advice` (`enabled`, `max_context_tokens`, `cooldown_minutes`, `ask`).
    SessionAdvice(SessionAdviceConfig),
    /// Set `accounts.<name>.auto_redeem_reset`.
    AccountAutoRedeemReset {
        /// The account.
        account: AccountId,
        /// Whether automatic dry-pool reset redemption may spend on this account.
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
        account: AccountId,
        /// Its new display order, or `None` to clear the key.
        order: Option<i32>,
    },
    /// Set or clear `accounts.<name>.ends_at`.
    EndsAt {
        /// The account.
        account: AccountId,
        /// Raw ISO 8601 date/time or epoch-ms string, or `None` to clear.
        value: Option<String>,
    },
    /// Set or clear `accounts.<name>.allowed_models`.
    AllowedModels {
        /// The account.
        account: AccountId,
        /// Model patterns this account may serve (empty clears the key).
        models: Vec<ModelPattern>,
    },
    /// Set or clear `accounts.<name>.routing` (`None` clears the key).
    AccountRouting {
        /// The account.
        account: AccountId,
        /// Per-account egress proxy URL, or `None` to clear.
        routing: Option<RoutingUrl>,
    },
    /// Set or clear `accounts.<name>.upstream` (`None` clears the key).
    AccountUpstream {
        /// The account.
        account: AccountId,
        /// Per-account custom upstream URL, or `None` to clear.
        upstream: Option<UpstreamUrl>,
    },
    /// Set `proxy.upstream_proxy` (`InheritEnv` removes the key, `Disabled`
    /// writes `false`, `Url` writes the canonical HTTP proxy URL).
    UpstreamProxy(UpstreamProxySetting),
    /// Set or clear `proxy.no_proxy` (`None` removes the key).
    NoProxy(Option<String>),
    /// Set `sx.mode` (`off`, `429`, `always`).
    SxMode(SxMode),
    /// Set `sx.api_key` (never printed in `Debug` or logs).
    SxApiKey(ConfigSecret),
    /// Remove `sx.api_key` (and leave `[sx]` cleanly absent if empty).
    ClearSxApiKey,
}

/// What an edit did.
#[derive(Debug, Clone, PartialEq)]
pub struct Edited {
    /// The file put in force, as [`Core::reload`] answers it.
    pub reloaded: Reloaded,
    /// The entries of the pool's threshold table that one number for every
    /// bucket took out, so the person who set them hears they are gone.
    pub dropped: Vec<ThresholdKey>,
    /// Each account a priority edit named, as it stands, so the caller can
    /// read the number written.
    pub accounts: Vec<AccountView>,
}

/// Why an edit of a fresh read of the file was not made.
enum NotMade {
    /// The file's own refusal: its check, its lock, a change under the
    /// edit, or the disk.
    Config(tug_config::Error),
    /// The file has gone missing or blank since the settings in force were
    /// read from it, with the reload's reason.
    Lost(String),
}

impl From<tug_config::Error> for NotMade {
    fn from(error: tug_config::Error) -> NotMade {
        NotMade::Config(error)
    }
}

/// An edit of the file: the file as it was read, and as the edit left it.
pub(super) struct Written {
    pub(super) read: ConfigFile,
    pub(super) file: ConfigFile,
}

impl Written {
    /// Whether the edit changed the file's text, and so wrote it.
    fn wrote(&self) -> bool {
        self.file.text() != self.read.text()
    }
}

impl Core {
    /// Applies `edits` to `config.toml` in a single atomic write and puts the
    /// updated file in force.
    ///
    /// Runs on the mutation queue alongside reloads so config edits never race
    /// with reloads or other state changes. Each account ID is resolved to its
    /// current name, the file is read fresh with up to a 250 ms lock wait, and
    /// concurrent on-disk modifications are retried up to three times.
    ///
    /// The written file is then settled just like a reload, emitting
    /// [`Event::RestartNeeded`](crate::Event::RestartNeeded) and
    /// [`Event::Reloaded`](crate::Event::Reloaded). If the file has gone
    /// missing or blank since the active settings were loaded, nothing is
    /// written and `Edited::reloaded` returns [`Reloaded::Refused`]. If the
    /// file fails validation, its full fault is recorded as `config_fault`.
    ///
    /// # Errors
    ///
    /// - [`Error::Domain`] (`UnknownAccount`) when an edit names an unknown
    ///   account.
    /// - [`Error::InvalidRouting`] when a routing or upstream proxy URL points
    ///   at Tug's own listener.
    /// - [`Error::Config`] when the file fails validation, its lock is held,
    ///   it changes concurrently three times, or disk I/O fails (nothing is
    ///   written).
    /// - [`Error::Stopping`] when the core is stopping.
    pub async fn edit(&self, edits: Vec<SettingsEdit>) -> Result<Edited, Error> {
        self.queued(|answer| Job::Edit { edits, answer }).await
    }

    /// Executes a [`Core::edit`] job.
    ///
    /// Refuses without writing when the config file has gone missing or blank
    /// since the settings in force were read, avoiding a silent fallback to
    /// default thresholds and priorities under live sessions.
    pub(crate) async fn edit_settings(&self, edits: Vec<SettingsEdit>) -> Result<Edited, Error> {
        for edit in &edits {
            if let SettingsEdit::AccountRouting {
                routing: Some(url), ..
            } = edit
                && self.is_self_proxy(url)
            {
                return Err(Error::InvalidRouting(format!(
                    "routing URL {} points at Tug's own proxy listener and would loop",
                    url.masked()
                )));
            }
            if let SettingsEdit::UpstreamProxy(UpstreamProxySetting::Url(url)) = edit
                && self.is_self_proxy(url)
            {
                return Err(Error::InvalidRouting(format!(
                    "upstream proxy {} points at Tug's own proxy listener and would loop",
                    url.masked()
                )));
            }
        }
        let (in_force, file_edits, named) = self.with(|state, _, _| {
            let (file_edits, named) = file_edits(&state.pool, &edits)?;
            Ok::<_, Error>((state.file.clone(), file_edits, named))
        })?;
        let path = in_force.path().to_owned();
        let read = move |path: &Path| {
            let read = ConfigFile::read(path)?;
            match lost(&in_force, &read) {
                Some(fault) => Err(NotMade::Lost(fault)),
                None => Ok(read),
            }
        };
        let made = self
            .blocking(move || edit_fresh(&path, &file_edits, read))
            .await
            .ok_or(Error::Stopping)?;
        let written = match made {
            Ok(written) => written,
            Err(NotMade::Config(error)) => return Err(self.not_edited(error)),
            Err(NotMade::Lost(fault)) => {
                let reloaded =
                    self.with(|state, changed, _| refuse(state, changed, fault.clone(), fault));
                return Ok(Edited {
                    reloaded,
                    dropped: Vec::new(),
                    accounts: Vec::new(),
                });
            }
        };
        let dropped = dropped(written.read.config().pool().thresholds(), &edits);
        // Compared before the lock is taken: the comparison logs a key it
        // does not know.
        let restart = restart_keys(&self.inner().started, written.file.config());
        let reloaded = self.settle_file(written.file, restart, false, true).await?;
        let accounts = self.with(|state, _, now| {
            named
                .iter()
                .filter_map(|account| view::account(state, *account, now))
                .collect()
        });
        Ok(Edited {
            reloaded,
            dropped,
            accounts,
        })
    }

    /// Renames an account in four steps: validate, move its `config.toml`
    /// table, persist the rename record, and apply both under one lock hold.
    ///
    /// Moving the config table before saving the record makes the operation
    /// idempotent across crashes: if a crash occurs between the file edit and
    /// the record write, re-running the rename finds no old table left and
    /// completes the record write.
    pub(super) async fn rename(
        &self,
        account: AccountId,
        to: AccountName,
    ) -> Result<Outcome, Error> {
        let command = Command::Rename {
            account,
            name: to.clone(),
        };
        // Step 1: an unknown account and a name another account has are
        // refused.
        let (records, from, path) = self.with(|state, _, _| {
            let records = prepare(&state.pool, &command)?;
            let from = state
                .pool
                .account(account)
                .map(|found| found.name().clone());
            Ok::<_, Error>((records, from, state.file.path().to_owned()))
        })?;
        // A rename to the name the account has writes nothing.
        let Some(from) = from.filter(|_| !records.is_empty()) else {
            return self.with(|state, changed, now| {
                changed.absorb(apply(&mut state.pool, &command, now)?);
                Ok(outcome(state, &command, now))
            });
        };
        // Step 2: a file with no table for the old name is left as it is,
        // and one with a table for the new name refuses the rename.
        let edit = Edit::RenameAccount {
            from: from.clone(),
            to: to.clone(),
        };
        let written = match self.edit_file(path.clone(), vec![edit]).await {
            Err(Error::Config(tug_config::Error::AccountExists { .. })) => {
                return Err(Error::TableLeft);
            }
            written => written?,
        };
        // Step 3.
        if let Err(not) = self
            .save_interactive(|done, gate| Save::Records {
                records,
                done,
                gate: Some(gate),
            })
            .await
        {
            if !written.wrote() {
                return Err(Error::NotSaved(not));
            }
            return Err(self.rename_back(account, path, to, from, not).await);
        }
        // Step 4: the file read in step 2 is put in force in the hold that
        // renames the account, so it never reads the defaults between its
        // two names.
        let restart = restart_keys(&self.inner().started, written.file.config());
        let out = self.with(|state, changed, now| {
            changed.absorb(apply(&mut state.pool, &command, now)?);
            settle(state, changed, now, written.file, restart, false, true)?;
            Ok::<_, Error>(outcome(state, &command, now))
        })?;
        self.sync_egress_from_config(false);
        Ok(out)
    }

    /// Step 3's way back: the table renamed from `to` back to `from`, as the
    /// record of the rename was not saved. The error the caller gets is the
    /// store's, and when the way back fails too it also names the file,
    /// whose table now has the name the account does not.
    async fn rename_back(
        &self,
        account: AccountId,
        path: PathBuf,
        to: AccountName,
        from: AccountName,
        not: NotSaved,
    ) -> Error {
        let back = Edit::RenameAccount { from: to, to: from };
        let Err(error) = self.edit_file(path.clone(), vec![back]).await else {
            return Error::NotSaved(not);
        };
        tracing::error!(
            %account,
            %error,
            "a rename was not saved, and the account's table keeps its new name in the config file"
        );
        let reason = format!(
            "{}; the config file {} keeps the account's table under its new name",
            not.reason,
            path.display()
        );
        Error::NotSaved(NotSaved { reason })
    }

    /// The last step of a removal: `edit` on a fresh read of the file, and
    /// that file in force. Like the credential's removal it is a cleanup: a
    /// failure is logged, the removal stands, and the table left behind is
    /// for a name no account has, which changes nothing until an account
    /// takes that name. It says whether the table stayed in the file.
    pub(super) async fn forget_table(&self, account: AccountId, edit: Edit) -> bool {
        let path = self.with(|state, _, _| state.file.path().to_owned());
        let written = match self.edit_file(path, vec![edit]).await {
            Ok(written) => written,
            Err(error) => {
                tracing::error!(%account, %error, "a removed account's table is still in the config file");
                return true;
            }
        };
        let restart = restart_keys(&self.inner().started, written.file.config());
        let taken = self.settle_file(written.file, restart, true, true).await;
        match taken {
            Ok(Reloaded::InForce { .. }) => {}
            Ok(Reloaded::Refused { fault }) => {
                tracing::warn!(%fault, "the settings file fails its check, and the settings in force stay");
            }
            Err(error) => {
                tracing::error!(%account, %error, "the config file without a removed account's table is not in force");
            }
        }
        false
    }

    /// Makes `edits` on a fresh read of the file at `path`, off the async
    /// threads.
    pub(super) async fn edit_file(
        &self,
        path: PathBuf,
        edits: Vec<Edit>,
    ) -> Result<Written, Error> {
        self.blocking(move || edit_fresh(&path, &edits, ConfigFile::read))
            .await
            .ok_or(Error::Stopping)?
            .map_err(|error| self.not_edited(error))
    }

    /// `error`, which refused an edit of the file, as the caller gets it.
    /// A file that fails its check keeps the fault in full as the server's
    /// `config_fault`, as a refused reload keeps it, so the owner's screens
    /// and the command line, which prints the settings' fault for a
    /// `config_invalid` refusal, show the fault the edit met at once and
    /// not when the file's watcher next looks. Any other refusal leaves the
    /// fault as it was.
    fn not_edited(&self, error: tug_config::Error) -> Error {
        if fails_check(&error) {
            let full = error.full().to_string();
            self.with(|state, changed, _| keep_fault(state, changed, full));
        }
        Error::Config(error)
    }
}

/// Whether `error` says the file fails its check, the refusals the API
/// answers as `config_invalid`. A table left under a rename's new name is
/// none: the file passes its check, and a rename answers it as
/// [`Error::TableLeft`]. A held lock, a change under the edit and the disk
/// are none either.
fn fails_check(error: &tug_config::Error) -> bool {
    use tug_config::Error as Config;
    match error {
        Config::Syntax { .. }
        | Config::UnknownKey { .. }
        | Config::Invalid { .. }
        | Config::Refused { .. }
        | Config::SpacedName { .. }
        | Config::RuleInvalid { .. }
        | Config::NotLoopback { .. }
        | Config::TestingOff { .. }
        | Config::NotText { .. } => true,
        Config::AccountExists { .. }
        | Config::Changed { .. }
        | Config::Lock { .. }
        | Config::LockHeld { .. }
        | Config::Read { .. }
        | Config::Write { .. }
        | Config::NoPath
        | Config::NoStateDir => false,
    }
}

/// Reads the file at `path` with `read_file` and applies `edits`, waiting at
/// most [`LOCK_TRY`] for the file lock.
///
/// Retries up to [`MAX_EDIT_ATTEMPTS`] times when the file changes between
/// read and write, then returns the change error. `read_file` is normally
/// `ConfigFile::read`, or a wrapper that rejects missing/blank files.
fn edit_fresh<E: From<tug_config::Error>>(
    path: &Path,
    edits: &[Edit],
    mut read_file: impl FnMut(&Path) -> Result<ConfigFile, E>,
) -> Result<Written, E> {
    let mut attempts = 1;
    loop {
        let read = read_file(path)?;
        match read.edit_within(edits, LOCK_TRY) {
            Ok(file) => return Ok(Written { read, file }),
            Err(tug_config::Error::Changed { .. }) if attempts < MAX_EDIT_ATTEMPTS => attempts += 1,
            Err(error) => return Err(E::from(error)),
        }
    }
}

fn resolve_account(
    pool: &Pool,
    named: &mut Vec<AccountId>,
    account: AccountId,
) -> Result<AccountName, tug_domain::Error> {
    let found = pool
        .account(account)
        .ok_or(tug_domain::Error::UnknownAccount(account))?;
    if !named.contains(&account) {
        named.push(account);
    }
    Ok(found.name().clone())
}

/// `edits` as the file's: each account's ID as its name, and the accounts
/// the priority edits name, each once, in the order first named.
///
/// # Errors
///
/// `UnknownAccount` for an ID the pool does not have.
fn file_edits(
    pool: &Pool,
    edits: &[SettingsEdit],
) -> Result<(Vec<Edit>, Vec<AccountId>), tug_domain::Error> {
    let mut named = Vec::new();
    let mut file = Vec::with_capacity(edits.len());
    for edit in edits {
        file.push(match edit {
            SettingsEdit::PoolThreshold(threshold) => Edit::PoolThreshold(*threshold),
            SettingsEdit::Priority { account, place } => Edit::Priority {
                account: resolve_account(pool, &mut named, *account)?,
                place: *place,
            },
            SettingsEdit::UpsertStandingRule(rule) => Edit::UpsertStandingRule(rule.clone()),
            SettingsEdit::RemoveStandingRule(name) => Edit::RemoveStandingRule(name.clone()),
            SettingsEdit::UpsertProfileReservation {
                profile,
                reservation,
            } => Edit::UpsertProfileReservation {
                profile: profile.clone(),
                reservation: reservation.clone(),
            },
            SettingsEdit::RemoveProfileReservation { profile, models } => {
                Edit::RemoveProfileReservation {
                    profile: profile.clone(),
                    models: models.clone(),
                }
            }
            SettingsEdit::PreferSoonestWeeklyReset(v) => Edit::PreferSoonestWeeklyReset(*v),
            SettingsEdit::SwitchOnSessionReset(v) => Edit::SwitchOnSessionReset(*v),
            SettingsEdit::AdvisorEligibility(v) => Edit::AdvisorEligibility(*v),
            SettingsEdit::DistributeSessions(v) => Edit::DistributeSessions(*v),
            SettingsEdit::PersistSessionAffinity(v) => Edit::PersistSessionAffinity(*v),
            SettingsEdit::QuotaProbeSeconds(v) => Edit::QuotaProbeSeconds(*v),
            SettingsEdit::ProbeDisabledAccounts(v) => Edit::ProbeDisabledAccounts(*v),
            SettingsEdit::WarmupSeconds(v) => Edit::WarmupSeconds(*v),
            SettingsEdit::WarmupSchedule(v) => Edit::WarmupSchedule(v.clone()),
            SettingsEdit::AutoRedeemResets(v) => Edit::AutoRedeemResets(*v),
            SettingsEdit::SessionAdvice(v) => Edit::SessionAdvice(*v),
            SettingsEdit::AccountAutoRedeemReset { account, enabled } => {
                Edit::AccountAutoRedeemReset {
                    account: resolve_account(pool, &mut named, *account)?,
                    enabled: *enabled,
                }
            }
            SettingsEdit::ClientMode(v) => Edit::ClientMode(*v),
            SettingsEdit::TerminalOnly(v) => Edit::TerminalOnly(*v),
            SettingsEdit::EventLogging(v) => Edit::EventLogging(*v),
            SettingsEdit::SessionTitlesEnabled(v) => Edit::SessionTitlesEnabled(*v),
            SettingsEdit::SessionTitlesWidth(v) => Edit::SessionTitlesWidth(*v),
            SettingsEdit::QuotaBarPercent(v) => Edit::QuotaBarPercent(*v),
            SettingsEdit::QuotaBarStretch(v) => Edit::QuotaBarStretch(*v),
            SettingsEdit::AccountSort(v) => Edit::AccountSort(*v),
            SettingsEdit::DisplayOrder { account, order } => Edit::DisplayOrder {
                account: resolve_account(pool, &mut named, *account)?,
                order: *order,
            },
            SettingsEdit::EndsAt { account, value } => Edit::EndsAt {
                account: resolve_account(pool, &mut named, *account)?,
                value: value.clone(),
            },
            SettingsEdit::AllowedModels { account, models } => Edit::AllowedModels {
                account: resolve_account(pool, &mut named, *account)?,
                models: models.clone(),
            },
            SettingsEdit::AccountRouting { account, routing } => Edit::AccountRouting {
                account: resolve_account(pool, &mut named, *account)?,
                routing: routing.clone(),
            },
            SettingsEdit::AccountUpstream { account, upstream } => Edit::AccountUpstream {
                account: resolve_account(pool, &mut named, *account)?,
                upstream: upstream.clone(),
            },
            SettingsEdit::UpstreamProxy(setting) => Edit::UpstreamProxy(setting.clone()),
            SettingsEdit::NoProxy(no_proxy) => Edit::NoProxy(no_proxy.clone()),
            SettingsEdit::SxMode(mode) => Edit::SxMode(*mode),
            SettingsEdit::SxApiKey(key) => Edit::SxApiKey(key.clone()),
            SettingsEdit::ClearSxApiKey => Edit::ClearSxApiKey,
        });
    }
    Ok((file, named))
}

/// The entries of the pool's table that one number for every bucket took out,
/// given the thresholds the file held as `read`, in the order of the edits and
/// of the table's keys. The table's `default` is never among them: the number
/// takes its place.
fn dropped(read: &Thresholds, edits: &[SettingsEdit]) -> Vec<ThresholdKey> {
    let mut own: Vec<Bucket> = BUCKETS
        .into_iter()
        .filter(|bucket| read.own(*bucket).is_some())
        .collect();
    let mut dropped = Vec::new();
    for edit in edits {
        let SettingsEdit::PoolThreshold(threshold) = edit else {
            continue;
        };
        match threshold {
            ThresholdEdit::Whole(_) => {
                for bucket in own.drain(..) {
                    let key = ThresholdKey::Bucket(bucket);
                    if !dropped.contains(&key) {
                        dropped.push(key);
                    }
                }
            }
            ThresholdEdit::Entry(ThresholdKey::Bucket(bucket), _) => {
                if !own.contains(bucket) {
                    own.push(*bucket);
                }
            }
            ThresholdEdit::Entry(ThresholdKey::Default, _) => {}
            ThresholdEdit::Drop(bucket) => own.retain(|kept| kept != bucket),
        }
    }
    dropped
}

#[cfg(test)]
mod tests;
