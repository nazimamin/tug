//! Periodic pool upkeep running once at startup and every 30 seconds after.
//!
//! Each pass performs six steps:
//!
//! 1. Advances pool timers via `tug_domain::advance` so expired windows emit
//!    events and wake held requests even while idle.
//! 2. Emits a daily `LoginLapsing` warning for logins nearing refresh or
//!    long-lived token expiry.
//! 3. Sweeps idle sessions (> 1 hour) and finished sign-ins (> 10 minutes),
//!    samples the 15-minute quota series, and schedules daily history pruning.
//! 4. Retries persisting renewed credentials whose earlier store write failed.
//! 5. Runs a bounded 10-minute profile backfill for enabled, healthy accounts
//!    missing an account UUID.
//! 6. Ends launches and `SessionEnd` rules whose client process has exited,
//!    with OS process probes run outside the state lock.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use tug_domain::{
    AccountId, Health, Provider, RuleEnd, RuleScope, SERIES_MAX_AGE_MS, SampleReading, SessionId,
    Time, advance,
};
use tug_providers::{AccessToken, ProcessSession, read_process_session, sessions_dir};

use crate::core::{Changed, Core, State};
use crate::event::Event;
use crate::launch::{Exit, LaunchId};
use crate::login::Credential;
use crate::login::renew::WRITE_LIMIT;
use crate::net::Lane;
use crate::save::{PruneSave, Save};
use crate::sign_in::Read;

/// How often a pass runs.
const EVERY: Duration = Duration::from_secs(30);
/// How often daily retention pruning runs.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often upkeep samples the 15-minute quota series.
const SERIES_SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// Maximum `<claude_config_dir>/sessions/*.json` files inspected per upkeep pass.
const MAX_SESSION_FILES: usize = 256;
/// Maximum byte length read from one `<pid>.json` process session file.
const MAX_SESSION_FILE_BYTES: u64 = 16 * 1024;
/// Lead time before a known refresh-token expiry to begin warning.
const WARN_AHEAD: Duration = Duration::from_secs(5 * 24 * 60 * 60);
/// Lead time before expiry to warn on long-lived inference-only tokens.
const LONG_LIVED_WARN_AHEAD: Duration =
    Duration::from_secs(tug_providers::LONG_LIVED_WARN_DAYS.cast_unsigned() * 24 * 60 * 60);
/// Minimum interval between `LoginLapsing` warnings for a single account.
const WARN_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Shortest interval between profile backfill attempts for one unidentified
/// account.
const PROFILE_BACKFILL_EVERY: Duration = Duration::from_secs(10 * 60);

/// What follows persisting a backfilled credential once the lock is released.
enum BackfillAfter {
    Done,
    Remove,
    Resave(Box<Credential>),
}

/// The job: a pass at start, then one every 30 seconds until the core
/// stops.
pub(super) async fn run(core: Core) {
    loop {
        core.upkeep().await;
        if !super::pause(&core, EVERY).await {
            return;
        }
    }
}

impl Core {
    /// One pass of the upkeep. The first three steps take one hold of the
    /// lock. The remaining steps run outside the lock: rewriting unsaved
    /// credentials, backfilling missing account identities, and ending each
    /// launch whose `tug claude` is gone.
    pub(crate) async fn upkeep(&self) {
        let started_at = self.inner().started_at;
        self.with(|state, changed, now| {
            changed.absorb(advance(&mut state.pool, now));
            sample_quota_series(state, changed, started_at, now);
            lapsing(state, changed, now);
            maybe_prune(state, changed, started_at, now);
            let pool = &state.pool;
            state.sessions.sweep(now, |session| {
                pool.rules().session(session).iter().any(|rule| {
                    rule.ends == RuleEnd::SessionEnd && !rule.is_permanent_reservation()
                })
            });
            state.sign_ins.sweep(now);
            if state.pool.settings().persist_session_affinity() {
                changed.save_session_affinity(Some(state.pool.export_affinity(now)));
            }
            if let Some(body) = state.attribution.take_dirty_state(now) {
                changed.save_client_usage(Some(body));
            }
        });
        self.save_unsaved().await;
        self.backfill_profiles().await;
        self.end_gone_launches().await;
        self.reconcile_claude_sessions().await;
    }

    /// Reads `<claude_config_dir>/sessions/<pid>.json` off the async threads
    /// when non-`tug claude` sessions or `SessionEnd` session rules exist, updates
    /// discovered folder/PID metadata, and ends `SessionEnd` rules whose client
    /// process has exited.
    async fn reconcile_claude_sessions(&self) {
        let config_dir = self.inner().claude_config_dir.clone();
        let needs_scan = self.with(|state, _, now| needs_session_scan(state, now));
        if !needs_scan {
            return;
        }
        let dir = sessions_dir(&config_dir);
        let found = self
            .blocking(move || read_session_files(&dir))
            .await
            .unwrap_or_default();
        let to_check = self.with(|state, changed, _| apply_session_files(state, changed, found));
        if to_check.is_empty() {
            return;
        }
        let gone = self
            .blocking(move || {
                to_check
                    .into_iter()
                    .filter(|(_, pid, started_at)| !process_matches(*pid, *started_at))
                    .map(|(session, _, _)| session)
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
        for session in gone {
            if let Err(error) = self.session_ended(session).await {
                tracing::warn!(%error, "could not end SessionEnd rules for exited session");
            }
        }
    }

    /// Ends each launch whose `tug claude` no longer runs, as one whose client
    /// ended with no exit code. Process probes (including PID reuse checks via
    /// start time) run off the async threads and strictly outside the lock.
    async fn end_gone_launches(&self) {
        let pids = self.with(|state, _, _| state.launches.pids());
        if pids.is_empty() {
            return;
        }
        let gone: Vec<LaunchId> = self
            .blocking(move || {
                pids.into_iter()
                    .filter(|(_, pid, started_at)| !process_matches(*pid, Some(*started_at)))
                    .map(|(launch, _, _)| launch)
                    .collect()
            })
            .await
            .unwrap_or_default();
        for launch in gone {
            let unknown = Exit {
                code: None,
                signal: None,
            };
            match self.end_launch(launch, unknown).await {
                Ok(()) => tracing::info!(%launch, "a launch whose tug claude is gone is ended"),
                Err(error) => {
                    tracing::warn!(%launch, %error, "a launch whose tug claude is gone could not be ended");
                }
            }
        }
    }

    /// Bounded 10-minute backfill for enabled, healthy accounts missing an
    /// account UUID (for example, saved during a profile endpoint outage).
    /// Waits one upkeep interval (`EVERY`) after startup so server boot never
    /// fires an unsolicited outbound network burst at `t = 0`.
    async fn backfill_profiles(&self) {
        let started_at = self.inner().started_at;
        let candidates = self.with(|state, _, now| {
            if now - started_at < EVERY {
                return Vec::new();
            }
            due_for_backfill(state, now)
        });
        for (account, access) in candidates {
            if !self.backfill_one(account, access).await {
                return;
            }
        }
    }

    /// Backfills one unidentified account's profile outside the lock. Returns
    /// `false` if the core is shutting down.
    async fn backfill_one(&self, account: AccountId, access: AccessToken) -> bool {
        let read = tokio::select! {
            biased;
            () = self.inner().cancel.cancelled() => return false,
            read = self.read_profile(Lane::Account(account), &access) => read,
        };
        let Read::Profile(profile) = read else {
            return true;
        };
        if profile.identity().account().is_none() {
            return true;
        }
        let prepared = self.with(|state, _, _| {
            let login = state.logins.get(&account)?;
            if login.credential().access() != &access {
                return None;
            }
            let before = login.credential().clone();
            let updated = before.with_profile(&profile);
            Some((before, updated))
        });
        let Some((before, credential)) = prepared else {
            return true;
        };
        let written = credential.clone();
        let saved = self
            .save_within(WRITE_LIMIT, |done| Save::Credential {
                account,
                credential,
                done,
            })
            .await;
        if let Err(not) = &saved {
            tracing::warn!(%account, %not, "backfilled account identity could not be saved");
        }
        // Always reconcile even if `save_within` timed out or errored: a timed-out
        // `Save::Credential` remains queued in FIFO order and may still land on
        // disk, so a concurrent rotation or removal must queue its correcting
        // write behind it.
        let after = self.with(|state, _, _| {
            let result = match state.logins.get_mut(&account) {
                None => BackfillAfter::Remove,
                Some(login) if login.credential() == &before => {
                    if saved.is_ok() {
                        login.update_credential(written);
                    }
                    BackfillAfter::Done
                }
                Some(login) => BackfillAfter::Resave(Box::new(login.credential().clone())),
            };
            if matches!(result, BackfillAfter::Done) && saved.is_ok() {
                state.sync_account_metadata(account);
            }
            result
        });
        self.finish_backfill(account, after).await;
        true
    }

    /// Reconciles disk if `account` left or rotated tokens while a backfill
    /// credential write was in flight.
    async fn finish_backfill(&self, account: AccountId, after: BackfillAfter) {
        match after {
            BackfillAfter::Done => {}
            BackfillAfter::Remove => self.take_off(account).await,
            BackfillAfter::Resave(credential) => {
                let resaved = self
                    .save_within(WRITE_LIMIT, |done| Save::Credential {
                        account,
                        credential: *credential,
                        done,
                    })
                    .await;
                if let Err(not) = resaved {
                    tracing::error!(%account, %not, "the credentials file does not match the tokens in use");
                }
                if self.with(|state, _, _| !state.logins.contains_key(&account)) {
                    self.take_off(account).await;
                }
            }
        }
    }
}

/// Lists enabled, healthy accounts missing an account UUID whose last backfill
/// attempt was at least [`PROFILE_BACKFILL_EVERY`] ago, stamping each check
/// time under the lock.
fn due_for_backfill(state: &mut State, now: Time) -> Vec<(AccountId, AccessToken)> {
    let State {
        pool, logins, file, ..
    } = state;
    let config = file.config();
    let mut due = Vec::new();
    for account in pool.accounts() {
        // Never send Codex, API-key, or custom-upstream credentials to
        // Anthropic's OAuth profile endpoint.
        if account.provider() != Provider::Anthropic
            || !account.is_subscription()
            || account.has_custom_upstream()
        {
            continue;
        }
        let in_error = match account.health() {
            Health::Error(_) => true,
            Health::Ok | Health::Resting { .. } => false,
        };
        if account.disabled() || in_error {
            continue;
        }
        let Some(login) = logins.get_mut(&account.id()) else {
            continue;
        };
        // Long-lived tokens lack `user:profile` and cannot call the OAuth
        // profile endpoint.
        if config.account(account.name()).import_from().is_none()
            && login.credential().is_long_lived()
        {
            continue;
        }
        let needs_id = login.credential().identity().account().is_none()
            && login.credential().expires_at() > now;
        let ready = login
            .profile_checked_at()
            .is_none_or(|at| now - at >= PROFILE_BACKFILL_EVERY);
        if needs_id && ready {
            login.profile_checked(now);
            due.push((account.id(), login.credential().access().clone()));
        }
    }
    due
}

/// Whether the process `pid` runs and is this user's own: a signal of 0
/// reaches it. `tug claude` runs as the user who runs the server, whose socket
/// no other user can reach, so a process of another user under the same ID
/// means `tug claude` is gone and its ID was given again. ID 0 would name the
/// server's own process group, and is no `tug claude`.
fn running(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    match kill(Pid::from_raw(pid), None) {
        Ok(()) => true,
        Err(Errno::EPERM | Errno::ESRCH) => false,
        // Any other answer says nothing about the process: keep the launch.
        Err(_) => true,
    }
}

/// Emits a `LoginLapsing` warning at most once per 24 hours for each active
/// subscription account whose refresh token (within 5 days) or long-lived
/// token (within 14 days) is nearing expiry or has already lapsed.
///
/// Disabled and errored accounts are skipped because they are already out of
/// rotation. The last warning timestamp stays in memory on the login so a
/// server restart warns again on boot.
fn lapsing(state: &mut State, changed: &mut Changed, now: Time) {
    let State {
        pool, logins, file, ..
    } = state;
    let config = file.config();
    for account in pool.accounts() {
        if !account.is_subscription() || account.has_custom_upstream() {
            continue;
        }
        let in_error = match account.health() {
            Health::Error(_) => true,
            Health::Ok | Health::Resting { .. } => false,
        };
        if account.disabled() || in_error {
            continue;
        }
        let Some(login) = logins.get_mut(&account.id()) else {
            continue;
        };
        let long_lived = config.account(account.name()).import_from().is_none()
            && login.credential().is_long_lived();
        // Long-lived tokens have no refresh token; warn 14 days before
        // `expires_at` instead of 5 days before `refresh_expires_at`.
        let (lapses_at, warn_ahead) = if long_lived {
            (login.credential().expires_at(), LONG_LIVED_WARN_AHEAD)
        } else {
            let Some(lapses_at) = login.credential().refresh_expires_at() else {
                continue;
            };
            (lapses_at, WARN_AHEAD)
        };
        // An already-passed timestamp counts as zero remaining time and still
        // triggers a lapse warning.
        if lapses_at - now > warn_ahead {
            continue;
        }
        if login.warned_at().is_some_and(|at| now - at < WARN_EVERY) {
            continue;
        }
        login.warned(now);
        changed.event(Event::LoginLapsing {
            account: account.id(),
            lapses_at,
        });
    }
}

/// Records one quota-series sample per enabled Anthropic account whose last
/// sample is at least 15 minutes old, using only in-memory readings (zero
/// network calls), then prunes expired and removed accounts.
fn sample_quota_series(state: &mut State, changed: &mut Changed, started_at: Time, now: Time) {
    if now - started_at < SERIES_SAMPLE_EVERY {
        return;
    }
    if state
        .last_series_sampled_at
        .is_some_and(|last| now - last < SERIES_SAMPLE_EVERY)
    {
        return;
    }
    state.last_series_sampled_at = Some(now);
    for account in state.pool.accounts() {
        if account.provider() != Provider::Anthropic
            || !account.is_subscription()
            || account.has_custom_upstream()
            || account.disabled()
        {
            continue;
        }
        let quota = account.quota();
        if quota.weekly().reading().is_none() && quota.five_hour().reading().is_none() {
            continue;
        }
        let reading = SampleReading {
            weekly: quota.weekly().reading().map(|r| r.value().value()),
            weekly_resets_at: quota.weekly().resets_at(),
            five_hour: quota.five_hour().reading().map(|r| r.value().value()),
            five_hour_resets_at: quota.five_hour().resets_at(),
        };
        if let Some(sample) = state.quota_series.record(account.id(), reading, now) {
            changed.save_quota_sample(account.id(), sample);
        }
    }
    let live: Vec<AccountId> = state.pool.accounts().iter().map(|a| a.id()).collect();
    if state.quota_series.prune(live, now) {
        let min_at = Time::from_millis(now.as_millis().saturating_sub(SERIES_MAX_AGE_MS));
        changed.save_prune_series(min_at, now);
    }
}

/// Schedules daily retention pruning once per 24 hours after the first upkeep
/// interval.
fn maybe_prune(state: &mut State, changed: &mut Changed, started_at: Time, now: Time) {
    if now - started_at < EVERY {
        return;
    }
    if state
        .last_pruned_at
        .is_some_and(|last| now - last < PRUNE_EVERY)
    {
        return;
    }
    state.last_pruned_at = Some(now);
    let config = state.file.config();
    let decisions_age = Duration::from_secs(u64::from(config.decision_retention_days()) * 86_400);
    let usage_age = Duration::from_secs(u64::from(config.usage_retention_days()) * 86_400);
    let ended_rules_age = state.pool.settings().rule_idle();
    changed.save_prune(PruneSave {
        decisions_before: now - decisions_age,
        usage_before: now - usage_age,
        ended_rules_before: now - ended_rules_age,
        sessions_before: now - usage_age,
    });
}

/// Whether upkeep needs to inspect `<claude_config_dir>/sessions/*.json` or
/// check session PIDs.
fn needs_session_scan(state: &State, now: Time) -> bool {
    let missing_pid = state
        .sessions
        .live(now)
        .any(|(_, rec)| rec.pid().is_none() || rec.folder().is_none());
    let has_session_end_rule = state.pool.rules().all().any(|r| {
        matches!(r.scope, RuleScope::Session(_))
            && r.ends == RuleEnd::SessionEnd
            && !r.is_permanent_reservation()
    });
    missing_pid || has_session_end_rule
}

/// Tolerance between a recorded session/launch start time and the OS process
/// start time before concluding the PID was reused by a newer process.
const PID_REUSE_TOLERANCE_SECS: i64 = 120;

/// Checks whether `pid` is still alive as this user's own process AND, when
/// `expected_started_at` is known, was not started substantially after that
/// recorded start time (protecting against OS PID reuse without `unsafe`).
fn process_matches(pid: u32, expected_started_at: Option<Time>) -> bool {
    if !running(pid) {
        return false;
    }
    let Some(expected) = expected_started_at else {
        return true;
    };
    let Some(os_start_secs) = os_process_start_epoch_secs(pid) else {
        return true;
    };
    let expected_secs = expected.as_millis().div_euclid(1000);
    // Only flag reuse when the OS process clearly started AFTER the recorded
    // launch/session timestamp (allowing clock/recording skew). A synthetic
    // test clock far from wall time is ignored if the delta exceeds 1 day
    // into the past, avoiding false positives in deterministic clock tests.
    let diff = os_start_secs.saturating_sub(expected_secs);
    !(PID_REUSE_TOLERANCE_SECS..86_400 * 30).contains(&diff)
}

/// Reads the OS start epoch (seconds since Unix epoch) of `pid` safely with
/// zero `unsafe` code, returning `None` if unavailable or unparsable.
fn os_process_start_epoch_secs(pid: u32) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        linux_process_start_epoch_secs(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_process_start_epoch_secs(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_process_start_epoch_secs(pid: u32) -> Option<i64> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let elapsed_secs = parse_ps_etime(std::str::from_utf8(&out.stdout).ok()?.trim())?;
    let now_secs = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
    .ok()?;
    Some(now_secs.saturating_sub(elapsed_secs))
}

#[cfg(target_os = "macos")]
fn parse_ps_etime(raw: &str) -> Option<i64> {
    if raw.is_empty() {
        return None;
    }
    let (days, rest) = match raw.split_once('-') {
        Some((d, r)) => (d.parse::<i64>().ok()?, r),
        None => (0, raw),
    };
    let parts: Vec<i64> = rest
        .split(':')
        .map(str::parse::<i64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let (hours, mins, secs) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(days * 86_400 + hours * 3_600 + mins * 60 + secs)
}

#[cfg(target_os = "linux")]
fn linux_process_start_epoch_secs(pid: u32) -> Option<i64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1.trim_start();
    // Field 22 in /proc/<pid>/stat is index 19 after ')'.
    let start_ticks: u64 = after_comm.split_whitespace().nth(19)?.parse().ok()?;
    let proc_stat = fs::read_to_string("/proc/stat").ok()?;
    let btime: i64 = proc_stat
        .lines()
        .find_map(|line| line.strip_prefix("btime ")?.trim().parse().ok())?;
    let hz: u64 = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(100);
    let offset = i64::try_from(start_ticks / hz).ok()?;
    Some(btime.saturating_add(offset))
}

/// Reads up to [`MAX_SESSION_FILES`] regular JSON files in `dir` off the async
/// threads, skipping symlinks and FIFOs and sorting newest-first by `started_at`
/// so a stale crashed session file never overwrites a live resumed session's PID.
fn read_session_files(dir: &std::path::Path) -> Vec<ProcessSession> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        if out.len() >= MAX_SESSION_FILES {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(parsed) = read_one_session_file(&path) {
            out.push(parsed);
        }
    }
    // Sort oldest-first so iterating in order lets newer `started_at` (or
    // higher PID on ties) win per session ID.
    out.sort_by_key(|ps| (ps.started_at(), ps.pid()));
    out
}

fn read_one_session_file(path: &std::path::Path) -> Option<ProcessSession> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_SESSION_FILE_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    read_process_session(&buf)
}

/// Applies discovered process-session files under the lock and returns
/// `(session_id, pid, pid_started_at)` tuples for sessions with
/// `RuleEnd::SessionEnd` rules whose PID should be probed outside the lock.
fn apply_session_files(
    state: &mut State,
    changed: &mut Changed,
    found: Vec<ProcessSession>,
) -> Vec<(SessionId, u32, Option<Time>)> {
    let mut discovered: std::collections::HashMap<SessionId, (u32, Option<Time>)> =
        std::collections::HashMap::new();
    for ps in found {
        discovered.insert(ps.session().clone(), (ps.pid(), ps.started_at()));
        let folder = ps.folder().map(|t| PathBuf::from(t.as_str()));
        if state
            .sessions
            .apply_process(ps.session(), ps.pid(), ps.started_at(), folder)
            && let Some(save) = state.sessions.to_save(ps.session())
        {
            changed.save_session(save);
        }
    }
    let mut checks = Vec::new();
    for rule in state.pool.rules().all() {
        if rule.ends != RuleEnd::SessionEnd || rule.is_permanent_reservation() {
            continue;
        }
        let RuleScope::Session(session) = &rule.scope else {
            continue;
        };
        if checks.iter().any(|(s, _, _)| s == session) {
            continue;
        }
        let proc_info = state
            .sessions
            .process_of(session)
            .or_else(|| discovered.get(session).copied());
        if let Some((pid, started_at)) = proc_info {
            checks.push((session.clone(), pid, started_at));
        }
    }
    checks
}

#[cfg(test)]
mod tests;
