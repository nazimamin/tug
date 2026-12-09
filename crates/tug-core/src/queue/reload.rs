//! Settings-file reload (`tug reload` and file watcher) plus the shared settle
//! path also used after [`edit`](super::edit) writes `config.toml`.

use tug_config::ConfigFile;
use tug_domain::{Command, Reload, Time, apply, prepare_at};

use super::Job;
use super::restart::{DOMAIN_REPORTS, restart_keys};
use crate::core::{Changed, Core, State};
use crate::error::Error;
use crate::event::Event;
use crate::rules_config;

/// What a reload of the settings file did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reloaded {
    /// The file passed its check, and its settings are in force but for
    /// these keys: each takes effect at a restart, and its value in the file
    /// differs from the one the server started with.
    InForce {
        /// The keys, in the order of `tug-config`'s table, such as
        /// `pool.hold_seconds`.
        restart: Vec<&'static str>,
    },
    /// The file fails its check, so the settings in force stay.
    Refused {
        /// The check's error in its safe form, for a log line and a problem's
        /// detail: it names a key and what the key may hold, writes an
        /// account's table as `accounts.<an account>` with the line and the
        /// column of the fault, and never repeats a string value from the file.
        /// The server's state keeps the full form for the owner's own screens.
        fault: String,
    },
}

impl Core {
    /// Reads the settings file again, as `tug reload` asks, and puts its
    /// settings in force. The watcher of the file does the same when the file
    /// changes.
    ///
    /// A file that fails its check, or cannot be read, leaves the settings
    /// in force, keeps the error as the server's `config_fault`, and sends
    /// `ReloadRefused`. So does a file that has gone missing or been emptied
    /// since the settings in force were read from it, which would otherwise
    /// read as the defaults. A server that started with no file, or an empty
    /// one, still treats a missing or empty file as the defaults. Otherwise
    /// each restart-only setting differing from startup emits `RestartNeeded`,
    /// live settings take effect immediately, the fault clears, and `Reloaded`
    /// is emitted.
    ///
    /// # Errors
    ///
    /// [`Error::Stopping`] when the core is stopping, and [`Error::Domain`]
    /// when the pool refuses the settings, which nothing in a checked file
    /// can make it do.
    pub async fn reload(&self) -> Result<Reloaded, Error> {
        let reloaded = self.queued(|answer| Job::Reload { answer }).await?;
        if matches!(reloaded, Reloaded::InForce { .. }) {
            let _ = self.sync_import_from_now().await;
        }
        Ok(reloaded)
    }

    /// The reload the watcher asks for, when the file's stamp has changed
    /// and then held still for one look.
    pub(crate) async fn reload_watched(&self) -> Result<(), Error> {
        self.queued(|answer| Job::Watched { answer }).await
    }

    /// Step 1 of a reload: the file read again, off the async threads, then
    /// the rest with the lock. With `quiet`, as the watcher asks, a file that
    /// holds the settings in force, with no fault kept, changes nothing and
    /// sends nothing.
    pub(super) async fn read_settings(&self, quiet: bool) -> Result<Reloaded, Error> {
        let path = self.with(|state, _, _| state.file.path().to_owned());
        let read = self
            .blocking(move || ConfigFile::read(&path))
            .await
            .ok_or(Error::Stopping)?;
        // Compared before the lock is taken: the comparison logs a key it
        // does not know.
        let started = &self.inner().started;
        let read = read.map(|newer| {
            let restart = restart_keys(started, newer.config());
            (newer, restart)
        });
        let reloaded = match read {
            Err(error) => {
                let (full, safe) = (error.full().to_string(), error.safe().to_string());
                self.with(|state, changed, _| refuse(state, changed, full, safe))
            }
            Ok((newer, restart)) => self.settle_file(newer, restart, quiet, false).await?,
        };
        match &reloaded {
            Reloaded::Refused { fault } => {
                tracing::warn!(%fault, "the settings file fails its check, and the settings in force stay");
            }
            Reloaded::InForce { restart } if !restart.is_empty() => {
                tracing::info!(
                    ?restart,
                    "settings that take effect at the next start differ from those in force"
                );
            }
            Reloaded::InForce { .. } => {}
        }
        Ok(reloaded)
    }

    /// Persists any saved hard pins preempted by `newer`'s profile
    /// reservations via [`SaveGate`](crate::save::SaveGate) before putting
    /// `newer` into force.
    ///
    /// `from_edit` is true when Tug itself just wrote `newer` (after already
    /// checking [`lost`] on the pre-edit read), so removing the final rule,
    /// profile, or account table from a config file does not trip the external
    /// empty-file guard.
    pub(super) async fn settle_file(
        &self,
        newer: ConfigFile,
        restart: Vec<&'static str>,
        quiet: bool,
        from_edit: bool,
    ) -> Result<Reloaded, Error> {
        let (records, noop) = self.with(|state, _, now| {
            if !from_edit && lost(&state.file, &newer).is_some() {
                return Ok::<_, Error>((Vec::new(), true));
            }
            if quiet && newer == state.file && state.config_fault.is_none() {
                return Ok::<_, Error>((Vec::new(), true));
            }
            let reload = build_reload(state, newer.config(), now);
            Ok((
                prepare_at(&state.pool, &Command::Reload(reload), now)?,
                false,
            ))
        })?;
        self.save_records_gated(records).await?;
        let (reloaded, evict_upstreams, wake_credit) = self.with(|state, changed, now| {
            let old_config = state.file.config().clone();
            let reloaded = settle(state, changed, now, newer, restart, quiet, from_edit)?;
            if !matches!(reloaded, Reloaded::InForce { .. }) {
                return Ok::<_, Error>((reloaded, Vec::new(), false));
            }
            let (evict, wake) = sync_upstream_and_credit_reload(state, &old_config);
            Ok((reloaded, evict, wake))
        })?;
        if matches!(reloaded, Reloaded::InForce { .. }) {
            for account in evict_upstreams {
                self.inner().net.evict_lane(account);
            }
            if wake_credit {
                self.inner().credit_wake.notify_one();
            }
            self.sync_egress_from_config(false);
            self.spawn_apply_sx_from_config();
            self.inner().import_sync_wake.notify_one();
            if !from_edit && !noop {
                self.request_probe();
            } else {
                self.inner().probe_reschedule.notify_one();
            }
            self.inner().warmup_reschedule.notify_one();
            if !from_edit && !noop && self.callback_has_token() {
                let bg = self.clone();
                self.inner().tasks.spawn(async move {
                    let _ = bg.callback_sync("reload").await;
                });
            }
        }
        Ok(reloaded)
    }
}

/// A file read again that passed its check, with the lock: refused when it
/// has gone missing or been emptied since the settings in force were read
/// from it (unless `from_edit` is true), left alone when it is quiet and holds
/// the settings in force, and taken otherwise.
pub(super) fn settle(
    state: &mut State,
    changed: &mut Changed,
    now: Time,
    newer: ConfigFile,
    restart: Vec<&'static str>,
    quiet: bool,
    from_edit: bool,
) -> Result<Reloaded, Error> {
    if !from_edit && let Some(fault) = lost(&state.file, &newer) {
        return Ok(refuse(state, changed, fault.clone(), fault));
    }
    if quiet && newer == state.file && state.config_fault.is_none() {
        return Ok(Reloaded::InForce { restart });
    }
    take_settings(state, changed, now, newer, restart)
}

/// Why `newer` is no settings file to take, when the settings in force came
/// from a file and `newer` reads as the defaults only because that file is
/// gone or blank. `ConfigFile::read` takes a missing file, and one with no
/// text, for the defaults, which is right at a start. Later it is an editor
/// caught between deleting the file and writing it again, or between
/// emptying it and filling it, or one who deleted the file and has not yet
/// written it again: the defaults would put every threshold, the hold and
/// each account's priority back under running sessions. A server that
/// started with no file, or with a blank one, keeps taking those as the
/// defaults they were.
pub(super) fn lost(in_force: &ConfigFile, newer: &ConfigFile) -> Option<String> {
    let path = newer.path().display();
    if in_force.exists() && !newer.exists() {
        return Some(format!("the config file {path} is missing"));
    }
    let blank = |file: &ConfigFile| file.text().trim().is_empty();
    if newer.exists() && blank(newer) && !blank(in_force) {
        return Some(format!("the config file {path} is empty"));
    }
    None
}

/// Builds a domain [`Reload`] snapshot from `config` for all current pool
/// accounts, including resolved standing and profile rules.
fn build_reload(state: &State, config: &tug_config::Config, now: Time) -> Reload {
    let config_rules = rules_config::from_config(config, state.pool.accounts(), now);
    Reload::new(&state.pool, *config.pool(), |name| {
        config.account(name).to_domain_settings()
    })
    .with_rules(config_rules)
}

/// Applies `newer` under the state lock, emitting `RestartNeeded` for keys the
/// domain does not report itself, reloading pool settings and account rules,
/// and updating the active file snapshot.
fn take_settings(
    state: &mut State,
    changed: &mut Changed,
    now: Time,
    newer: ConfigFile,
    restart: Vec<&'static str>,
) -> Result<Reloaded, Error> {
    for key in restart.iter().filter(|key| !DOMAIN_REPORTS.contains(key)) {
        changed.event(Event::RestartNeeded { key });
    }
    let config = newer.config();
    rules_config::log_deprecations(config);
    let was_persisting = state.pool.settings().persist_session_affinity();
    let reload = build_reload(state, config, now);
    changed.absorb(apply(&mut state.pool, &Command::Reload(reload), now)?);
    let now_persisting = state.pool.settings().persist_session_affinity();
    if was_persisting && !now_persisting {
        changed.save_session_affinity(None);
    } else if !was_persisting && now_persisting {
        changed.save_session_affinity(Some(state.pool.export_affinity(now)));
    }
    state.file = newer;
    state.config_fault = None;
    state.restart_needed.clone_from(&restart);
    changed.event(Event::Reloaded);
    Ok(Reloaded::InForce { restart })
}

/// Reconciles per-account custom `upstream`, `message_threads`, and `credit`
/// changes across a reload.
fn sync_upstream_and_credit_reload(
    state: &mut State,
    old: &tug_config::Config,
) -> (Vec<tug_domain::AccountId>, bool) {
    let new = state.file.config();
    let fleet_threads_changed = old.proxy().message_threads() != new.proxy().message_threads();
    if fleet_threads_changed {
        state.thread_refusal_logged.clear();
    }
    let mut evict = Vec::new();
    let mut wake_credit = false;
    let accounts: Vec<(tug_domain::AccountId, tug_domain::AccountName)> = state
        .pool
        .accounts()
        .iter()
        .map(|a| (a.id(), a.name().clone()))
        .collect();
    for (id, name) in accounts {
        let prev = old.account(&name);
        let curr = new.account(&name);
        if prev.upstream() != curr.upstream() {
            evict.push(id);
            state.backend_quotas.remove(&id);
            state.thread_refusal_logged.remove(&id);
            state.credits.clear_admin(id);
        }
        if prev.message_threads() != curr.message_threads() {
            state.thread_refusal_logged.remove(&id);
        }
        if prev.credit() != curr.credit() {
            state.credits.clear_admin(id);
            if curr.credit().and_then(|c| c.admin_key()).is_some() {
                wake_credit = true;
            }
        }
    }
    (evict, wake_credit)
}

/// A file that fails its check, cannot be read, or is gone: the settings in
/// force stay, the fault's `full` form is kept for the server's state, and
/// its `safe` form is what the caller gets.
pub(super) fn refuse(
    state: &mut State,
    changed: &mut Changed,
    full: String,
    safe: String,
) -> Reloaded {
    keep_fault(state, changed, full);
    Reloaded::Refused { fault: safe }
}

/// The settings in force stay, and `full`, the fault the file met in its
/// full form, is kept as the server's `config_fault` for the owner's own
/// screens, with `ReloadRefused` sent.
pub(super) fn keep_fault(state: &mut State, changed: &mut Changed, full: String) {
    state.config_fault = Some(full);
    changed.event(Event::ReloadRefused);
}
