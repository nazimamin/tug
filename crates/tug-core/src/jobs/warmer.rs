//! Background and on-demand keep-warm scheduler (`Warmer`).
//!
//! Strictly opt-in (`pool.warmup_seconds = 0` and `pool.warmup_schedule = None`
//! by default).
//!
//! Mechanism: for each eligible idle Anthropic or Codex subscription account
//! whose 5-hour window is not running, Tug registers an ephemeral
//! single-account pinned launch (`/tug-launch/<token>`) in memory and runs a
//! minimal one-shot `claude` or `codex` command sequentially against the local
//! proxy, dropping the ephemeral launch as soon as the process exits.

use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tug_config::{
    ROLLING_NEAR_RESET_TOLERANCE_MS, ROLLING_POST_RESET_BUFFER_MS, ResolvedWarmupSchedule,
    WarmupSchedule, WarmupScheduleMode, resolve_warmup_schedule,
};
use tug_domain::{
    AccountId, AccountName, Health, LaunchId, Provider, RuleId, Text, Time, advance,
    warm_applicable, warm_skip_reason,
};

use crate::core::{Core, State};
use crate::event::{Event, EventId};
use crate::launch::{Launch, LaunchToken};

/// Maximum wait step in the scheduler loop so wall-clock sleep-wake never
/// drifts more than 30 seconds.
const MAX_WAIT_STEP: Duration = Duration::from_secs(30);
/// Grace window for firing a scheduled or deferred warm-up.
const SCHEDULE_TIMER_GRACE: Duration = Duration::from_secs(60);
/// Per-account warm-up subprocess timeout.
pub const WARMUP_TIMEOUT: Duration = Duration::from_secs(120);
/// Model passed to `claude --model`.
const WARMUP_MODEL: &str = "haiku";
/// Prompt passed to `claude -p`.
const WARMUP_PROMPT: &str = "hi";

/// One warm-up invocation handed to [`WarmupRunner`]. Its `Debug` redacts
/// `base_url` because that URL carries the ephemeral launch token.
#[derive(Clone)]
pub struct WarmupSpec {
    /// Target account ID.
    pub account: AccountId,
    /// Account provider (`Anthropic` or `Codex`).
    pub provider: Provider,
    /// `http://<proxy_addr>/tug-launch/<token>` (plus Codex prefix for Codex).
    pub base_url: String,
    /// Optional model argument (`Some("haiku")` for Claude, or `None` to let
    /// Codex pick its default model).
    pub model: Option<&'static str>,
    /// One-shot prompt (`"hi"`).
    pub prompt: &'static str,
    /// Maximum runtime before `SIGKILL`.
    pub timeout: Duration,
}

impl fmt::Debug for WarmupSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WarmupSpec")
            .field("account", &self.account)
            .field("provider", &self.provider)
            .field("base_url", &"[redacted]")
            .field("model", &self.model)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// Injectable async runner for keep-warm invocations so tests verify scheduling,
/// pinning, and cancellation without spawning a real `claude` binary.
pub type WarmupRunner = Arc<
    dyn Fn(
            WarmupSpec,
            CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<i32, String>> + Send>>
        + Send
        + Sync,
>;

/// Current keep-warm mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WarmupMode {
    /// Keep-warm disabled.
    Off,
    /// Periodic interval (`pool.warmup_seconds >= 60`).
    Interval,
    /// Daily target reset time (`pool.warmup_schedule.mode = "reset"`).
    Reset,
    /// Repeating 5-hour rolling cadence (`pool.warmup_schedule.mode = "rolling"`).
    Rolling,
}

/// Per-account keep-warm status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WarmupState {
    /// Eligible, not yet warmed in this run.
    Never,
    /// Warm-up currently running for this account.
    Running,
    /// Last warm-up exited 0.
    Ok,
    /// Last warm-up failed, timed out, or exited non-zero.
    Error,
    /// Not a subscription account metering a 5-hour window.
    NotApplicable,
}

/// Public per-account keep-warm view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountWarmupView {
    /// Account ID.
    pub account: AccountId,
    /// Account name.
    pub name: AccountName,
    /// Current warm-up state.
    pub status: WarmupState,
    /// When the last completed warm-up finished, if any.
    pub last_warmed_at: Option<Time>,
    /// When the current or last warm-up started, if any.
    pub started_at: Option<Time>,
    /// Elapsed milliseconds of the last completed warm-up, if any.
    pub duration_ms: Option<u64>,
    /// Safe error summary of the last failed warm-up, if any.
    pub error: Option<Text>,
}

/// Public snapshot of the keep-warm scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmupStatusView {
    /// Whether periodic or scheduled keep-warm is enabled.
    pub enabled: bool,
    /// Active mode (`Off`, `Interval`, `Reset`, `Rolling`).
    pub mode: WarmupMode,
    /// Configured periodic interval in seconds (`0` when off or scheduled).
    pub interval_seconds: u32,
    /// Configured reset/rolling schedule, if any.
    pub schedule: Option<WarmupSchedule>,
    /// Resolved next warm-up and reset timestamps when a schedule is active.
    pub resolved: Option<ResolvedWarmupSchedule>,
    /// Whether a warm-up sweep is currently running.
    pub running: bool,
    /// Start timestamp of the last (or current) sweep.
    pub last_run_started_at: Option<Time>,
    /// Finish timestamp of the last completed sweep.
    pub last_run_finished_at: Option<Time>,
    /// Timestamp of the next scheduled sweep, if enabled.
    pub next_run_at: Option<Time>,
    /// Per-account warm-up status in pool order.
    pub accounts: Vec<AccountWarmupView>,
}

#[derive(Debug, Clone)]
struct AccountWarmupRecord {
    status: WarmupState,
    started_at: Option<Time>,
    finished_at: Option<Time>,
    duration_ms: Option<u64>,
    error: Option<Text>,
}

/// In-memory warmer state held behind the core state lock.
#[derive(Debug, Default)]
pub(crate) struct WarmerState {
    running: bool,
    last_run_started_at: Option<Time>,
    last_run_finished_at: Option<Time>,
    next_run_at: Option<Time>,
    resolved: Option<ResolvedWarmupSchedule>,
    accounts: HashMap<AccountId, AccountWarmupRecord>,
    deferred: HashMap<AccountId, Time>,
    active_sweep_cancel: Option<CancellationToken>,
}

impl WarmerState {
    pub(crate) fn forget(&mut self, account: AccountId) {
        self.accounts.remove(&account);
        self.deferred.remove(&account);
    }

    pub(crate) fn view(&self, state: &State, now: Time) -> WarmupStatusView {
        let cfg = state.file.config();
        let interval_seconds = cfg.warmup_seconds();
        let schedule = cfg.warmup_schedule().cloned();
        let mode = match &schedule {
            Some(s) if s.mode == WarmupScheduleMode::Rolling => WarmupMode::Rolling,
            Some(_) => WarmupMode::Reset,
            None if interval_seconds > 0 => WarmupMode::Interval,
            None => WarmupMode::Off,
        };
        let resolved = self.resolved.clone().or_else(|| {
            schedule
                .as_ref()
                .and_then(|s| resolve_warmup_schedule(s, now).ok())
        });
        let accounts = state
            .pool
            .accounts()
            .iter()
            .map(|account| {
                let id = account.id();
                let applicable = warm_applicable(account) && state.logins.contains_key(&id);
                let rec = self.accounts.get(&id);
                AccountWarmupView {
                    account: id,
                    name: account.name().clone(),
                    status: if applicable {
                        rec.map_or(WarmupState::Never, |r| r.status)
                    } else {
                        WarmupState::NotApplicable
                    },
                    last_warmed_at: rec.and_then(|r| r.finished_at),
                    started_at: rec.and_then(|r| r.started_at),
                    duration_ms: rec.and_then(|r| r.duration_ms),
                    error: rec.and_then(|r| r.error.clone()),
                }
            })
            .collect();
        WarmupStatusView {
            enabled: mode != WarmupMode::Off,
            mode,
            interval_seconds,
            schedule,
            resolved,
            running: self.running,
            last_run_started_at: self.last_run_started_at,
            last_run_finished_at: self.last_run_finished_at,
            next_run_at: (mode != WarmupMode::Off)
                .then_some(self.next_run_at)
                .flatten(),
            accounts,
        }
    }

    fn record_running(
        &mut self,
        account: AccountId,
        started_at: Time,
    ) -> Option<AccountWarmupRecord> {
        let prev = self.accounts.get(&account).cloned();
        let entry = self
            .accounts
            .entry(account)
            .or_insert_with(|| AccountWarmupRecord {
                status: WarmupState::Running,
                started_at: Some(started_at),
                finished_at: None,
                duration_ms: None,
                error: None,
            });
        entry.status = WarmupState::Running;
        entry.started_at = Some(started_at);
        prev
    }

    fn restore_record(&mut self, account: AccountId, prev: Option<AccountWarmupRecord>) {
        match prev {
            Some(record) => {
                self.accounts.insert(account, record);
            }
            None => {
                self.accounts.remove(&account);
            }
        }
    }

    fn record_done(
        &mut self,
        account: AccountId,
        status: WarmupState,
        started_at: Time,
        finished_at: Time,
        error: Option<Text>,
    ) {
        let duration_ms = u64::try_from((finished_at - started_at).as_millis()).unwrap_or(0);
        self.accounts.insert(
            account,
            AccountWarmupRecord {
                status,
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                duration_ms: Some(duration_ms),
                error,
            },
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveConfig {
    Off,
    Interval(u32),
    Schedule(WarmupSchedule),
}

fn read_config(core: &Core) -> ActiveConfig {
    core.with(|state, _, _| {
        let cfg = state.file.config();
        if let Some(sched) = cfg.warmup_schedule() {
            ActiveConfig::Schedule(sched.clone())
        } else if cfg.warmup_seconds() > 0 {
            ActiveConfig::Interval(cfg.warmup_seconds())
        } else {
            ActiveConfig::Off
        }
    })
}

/// Background keep-warm scheduler task.
pub(super) async fn run(core: Core) {
    let mut prev = ActiveConfig::Off;
    while !core.inner().cancel.is_cancelled() {
        let current = read_config(&core);
        match current {
            ActiveConfig::Off => {
                disable_warmup(&core, prev != ActiveConfig::Off);
                prev = ActiveConfig::Off;
                if !wait_reschedule(&core, &ActiveConfig::Off).await {
                    return;
                }
            }
            ActiveConfig::Interval(secs) => {
                let was_interval = matches!(prev, ActiveConfig::Interval(_));
                prev = ActiveConfig::Interval(secs);
                if !run_interval_step(&core, secs, was_interval).await {
                    return;
                }
            }
            ActiveConfig::Schedule(sched) => {
                prev = ActiveConfig::Schedule(sched.clone());
                if !run_schedule_step(&core, &sched).await {
                    return;
                }
            }
        }
    }
}

fn disable_warmup(core: &Core, was_on: bool) {
    core.with(|state, _, _| {
        state.warmer.next_run_at = None;
        state.warmer.resolved = None;
        state.warmer.deferred.clear();
        if let Some(tok) = state.warmer.active_sweep_cancel.take() {
            tok.cancel();
        }
    });
    if was_on {
        tracing::info!("keep-warm disabled");
    }
}

async fn run_interval_step(core: &Core, secs: u32, was_interval: bool) -> bool {
    let interval = Duration::from_secs(u64::from(secs));
    if !was_interval {
        tracing::info!(interval_seconds = secs, "keep-warm enabled");
        core.warm_cycle(false).await;
    }
    let target = core.with(|state, _, now| {
        let next = now + interval;
        state.warmer.next_run_at = Some(next);
        state.warmer.resolved = None;
        state.warmer.deferred.clear();
        next
    });
    let expected = ActiveConfig::Interval(secs);
    match wait_until_or_change(core, target, &expected).await {
        WaitOutcome::Cancelled => false,
        WaitOutcome::Changed => {
            cancel_active_sweep(core);
            true
        }
        WaitOutcome::Due => {
            core.warm_cycle(false).await;
            true
        }
    }
}

async fn run_schedule_step(core: &Core, sched: &WarmupSchedule) -> bool {
    let resolved = core.with(|state, _, now| {
        let res = resolve_warmup_schedule(sched, now).ok()?;
        state.warmer.resolved = Some(res.clone());
        state.warmer.next_run_at = Some(res.next_warmup_at);
        Some(res)
    });
    let Some(resolved) = resolved else {
        tracing::warn!("keep-warm schedule could not be resolved; waiting for config change");
        return wait_reschedule(core, &ActiveConfig::Schedule(sched.clone())).await;
    };
    let expected = ActiveConfig::Schedule(sched.clone());
    let rolling = sched.mode == WarmupScheduleMode::Rolling;
    loop {
        let earliest_deferred = earliest_deferred_target(core);
        let wake_at = earliest_deferred.map_or(resolved.next_warmup_at, |(_, at)| {
            at.min(resolved.next_warmup_at)
        });
        match wait_until_or_change(core, wake_at, &expected).await {
            WaitOutcome::Cancelled => return false,
            WaitOutcome::Changed => {
                cancel_active_sweep(core);
                return true;
            }
            WaitOutcome::Due => {}
        }
        let now = core.now();
        if let Some((account, run_at)) = earliest_deferred
            && now >= run_at
        {
            fire_deferred_account(core, account, run_at).await;
            continue;
        }
        if now >= resolved.next_warmup_at {
            if now - resolved.next_warmup_at < SCHEDULE_TIMER_GRACE {
                core.warm_cycle(rolling).await;
            } else {
                tracing::info!("keep-warm skipped missed schedule slot");
            }
            return true;
        }
    }
}

fn earliest_deferred_target(core: &Core) -> Option<(AccountId, Time)> {
    core.with(|state, _, _| {
        state
            .warmer
            .deferred
            .iter()
            .min_by_key(|(_, at)| *at)
            .map(|(id, at)| (*id, *at))
    })
}

async fn fire_deferred_account(core: &Core, account: AccountId, run_at: Time) {
    let deadline = run_at + SCHEDULE_TIMER_GRACE;
    let skip = core.with(|state, _, now| {
        state.warmer.deferred.remove(&account);
        if now >= deadline {
            return Some("missed deferral grace window");
        }
        match state.pool.account(account) {
            Some(acct) => warm_skip_reason(&state.pool, acct, now),
            None => Some("account removed"),
        }
    });
    if let Some(reason) = skip {
        tracing::info!(%account, reason, "keep-warm dropped delayed warm-up");
        return;
    }
    core.warm_accounts(vec![account], Some(deadline)).await;
}

fn cancel_active_sweep(core: &Core) {
    core.with(|state, _, _| {
        state.warmer.deferred.clear();
        if let Some(tok) = state.warmer.active_sweep_cancel.take() {
            tok.cancel();
        }
    });
}

enum WaitOutcome {
    Due,
    Changed,
    Cancelled,
}

async fn wait_reschedule(core: &Core, expected: &ActiveConfig) -> bool {
    let inner = core.inner();
    loop {
        tokio::select! {
            biased;
            () = inner.cancel.cancelled() => return false,
            () = inner.warmup_reschedule.notified() => {
                if &read_config(core) != expected {
                    return true;
                }
            }
        }
    }
}

async fn wait_until_or_change(core: &Core, target: Time, expected: &ActiveConfig) -> WaitOutcome {
    let inner = core.inner();
    loop {
        let now = (inner.now)();
        if now >= target {
            return WaitOutcome::Due;
        }
        let step = (target - now).min(MAX_WAIT_STEP);
        tokio::select! {
            biased;
            () = inner.cancel.cancelled() => return WaitOutcome::Cancelled,
            () = inner.warmup_reschedule.notified() => {
                if &read_config(core) != expected {
                    return WaitOutcome::Changed;
                }
            }
            () = tokio::time::sleep(step) => {}
        }
    }
}

impl Core {
    /// Current status of the keep-warm scheduler and every account, paired with
    /// the latest event ID.
    #[must_use]
    pub fn warmup_status(&self) -> (WarmupStatusView, EventId) {
        self.read(|state, now| state.warmer.view(state, now))
    }

    /// Runs one on-demand keep-warm sweep immediately (even when periodic and
    /// scheduled keep-warm are off) and returns the resulting status.
    pub async fn warmup_now(&self) -> WarmupStatusView {
        self.warm_cycle(false).await;
        self.warmup_status().0
    }

    /// Collects eligible Anthropic accounts and warms them sequentially.
    pub(crate) async fn warm_cycle(&self, allow_rolling_defer: bool) {
        let (targets, deferred) = self.collect_warm_targets(allow_rolling_defer);
        self.warm_accounts(targets, None).await;
        if !deferred.is_empty() {
            self.with(|state, _, _| {
                for (account, run_at) in deferred {
                    state.warmer.deferred.entry(account).or_insert(run_at);
                }
            });
        }
    }

    fn collect_warm_targets(
        &self,
        allow_rolling_defer: bool,
    ) -> (Vec<AccountId>, Vec<(AccountId, Time)>) {
        self.with(|state, changed, now| {
            changed.absorb(advance(&mut state.pool, now));
            let mut targets = Vec::new();
            let mut deferred = Vec::new();
            for account in state.pool.accounts() {
                let id = account.id();
                if !state.logins.contains_key(&id) {
                    continue;
                }
                if allow_rolling_defer
                    && is_rolling_near_reset(&state.pool, account, now)
                    && let Some(reset_at) = account.quota().five_hour().resets_at()
                {
                    let run_at = Time::from_millis(
                        reset_at
                            .as_millis()
                            .saturating_add(ROLLING_POST_RESET_BUFFER_MS),
                    );
                    deferred.push((id, run_at));
                    continue;
                }
                if warm_skip_reason(&state.pool, account, now).is_none() {
                    targets.push(id);
                }
            }
            (targets, deferred)
        })
    }

    async fn warm_accounts(&self, targets: Vec<AccountId>, deadline: Option<Time>) {
        let sweep_cancel = self.begin_warm_sweep();
        let Some(sweep_cancel) = sweep_cancel else {
            return;
        };
        let mut warmed: u32 = 0;
        let mut failed: u32 = 0;
        let mut skipped: u32 = 0;
        for account in targets {
            if self.sweep_stopped(&sweep_cancel, deadline) {
                break;
            }
            match self.warm_one(account, &sweep_cancel, deadline).await {
                WarmOutcome::Ok => warmed = warmed.saturating_add(1),
                WarmOutcome::Failed => failed = failed.saturating_add(1),
                WarmOutcome::Skipped => skipped = skipped.saturating_add(1),
            }
        }
        self.finish_warm_sweep(warmed, failed, skipped);
    }

    fn begin_warm_sweep(&self) -> Option<CancellationToken> {
        self.with(|state, _, now| {
            if state.warmer.running {
                return None;
            }
            let cancel = self.inner().cancel.child_token();
            state.warmer.running = true;
            state.warmer.last_run_started_at = Some(now);
            state.warmer.active_sweep_cancel = Some(cancel.clone());
            let interval = state.file.config().warmup_seconds();
            if interval > 0 && state.file.config().warmup_schedule().is_none() {
                state.warmer.next_run_at = Some(now + Duration::from_secs(u64::from(interval)));
            }
            Some(cancel)
        })
    }

    fn finish_warm_sweep(&self, warmed: u32, failed: u32, skipped: u32) {
        self.with(|state, changed, now| {
            state.warmer.running = false;
            state.warmer.last_run_finished_at = Some(now);
            state.warmer.active_sweep_cancel = None;
            changed.event(Event::WarmupFinished {
                warmed,
                failed,
                skipped,
            });
        });
    }

    fn sweep_stopped(&self, sweep_cancel: &CancellationToken, deadline: Option<Time>) -> bool {
        sweep_cancel.is_cancelled() || deadline.is_some_and(|d| self.now() >= d)
    }

    async fn warm_one(
        &self,
        account: AccountId,
        sweep_cancel: &CancellationToken,
        deadline: Option<Time>,
    ) -> WarmOutcome {
        let (provider, started_at, prev) = self.with(|state, _, now| {
            let Some(provider) = state
                .pool
                .account(account)
                .map(tug_domain::Account::provider)
            else {
                return (None, now, None);
            };
            let prev = state.warmer.record_running(account, now);
            (Some(provider), now, prev)
        });
        let Some(provider) = provider else {
            return WarmOutcome::Skipped;
        };
        let token_res = self.ensure_token_for_probe(account, provider, None).await;
        if self.sweep_stopped(sweep_cancel, deadline) {
            self.with(|state, _, _| state.warmer.restore_record(account, prev));
            return WarmOutcome::Skipped;
        }
        if let Err(detail) = token_res {
            let err = detail.or_else(|| Text::new("token refresh failed"));
            self.record_warm_done(account, WarmupState::Error, started_at, err);
            return WarmOutcome::Failed;
        }
        let still_ok = self.with(|state, _, now| {
            let Some(acct) = state.pool.account(account) else {
                return Err(false);
            };
            if matches!(acct.health(), Health::Error(_)) {
                return Err(true);
            }
            if warm_skip_reason(&state.pool, acct, now).is_some() {
                return Err(false);
            }
            Ok(())
        });
        match still_ok {
            Ok(()) => {}
            Err(true) => {
                self.record_warm_done(
                    account,
                    WarmupState::Error,
                    started_at,
                    Text::new("token refresh rejected; re-login required"),
                );
                return WarmOutcome::Failed;
            }
            Err(false) => {
                self.with(|state, _, _| state.warmer.restore_record(account, prev));
                return WarmOutcome::Skipped;
            }
        }
        self.dispatch_warm_subprocess(account, provider, started_at, sweep_cancel)
            .await
    }

    async fn dispatch_warm_subprocess(
        &self,
        account: AccountId,
        provider: Provider,
        started_at: Time,
        sweep_cancel: &CancellationToken,
    ) -> WarmOutcome {
        let Some((guard, token)) = self.open_ephemeral_warmup_launch(account, provider) else {
            self.record_warm_done(
                account,
                WarmupState::Error,
                started_at,
                Text::new("could not mint ephemeral warm-up token"),
            );
            return WarmOutcome::Failed;
        };
        let addr = self.warmup_proxy_addr();
        let spec = WarmupSpec {
            account,
            provider,
            base_url: warmup_base_url(addr, provider, token.as_str()),
            model: match provider {
                Provider::Anthropic => Some(WARMUP_MODEL),
                Provider::Codex => None,
            },
            prompt: WARMUP_PROMPT,
            timeout: WARMUP_TIMEOUT,
        };
        let runner = Arc::clone(&self.inner().warmup_runner);
        let outcome = runner(spec, sweep_cancel.clone()).await;
        drop(guard);
        let binary_name = provider_binary_name(provider);
        match outcome {
            Ok(0) => {
                self.record_warm_done(account, WarmupState::Ok, started_at, None);
                WarmOutcome::Ok
            }
            Ok(code) => {
                self.record_warm_done(
                    account,
                    WarmupState::Error,
                    started_at,
                    Text::new(&format!("{binary_name} exited {code}")),
                );
                WarmOutcome::Failed
            }
            Err(detail) => {
                self.record_warm_done(account, WarmupState::Error, started_at, Text::new(&detail));
                WarmOutcome::Failed
            }
        }
    }

    fn record_warm_done(
        &self,
        account: AccountId,
        status: WarmupState,
        started_at: Time,
        error: Option<Text>,
    ) {
        self.with(|state, _, now| {
            state
                .warmer
                .record_done(account, status, started_at, now, error);
        });
    }

    fn warmup_proxy_addr(&self) -> SocketAddr {
        if let Some(addr) = self.proxy_addr() {
            return addr;
        }
        self.with(|state, _, _| state.file.config().proxy().listen())
    }

    fn open_ephemeral_warmup_launch(
        &self,
        account: AccountId,
        provider: Provider,
    ) -> Option<(EphemeralLaunchGuard, LaunchToken)> {
        let token = LaunchToken::mint().ok()?;
        let hash = token.hash();
        let client = match provider {
            Provider::Anthropic => "claude-code",
            Provider::Codex => "codex",
        };
        let launch_id = self.with(|state, _, now| {
            let lid = LaunchId::from(state.mint(now));
            let rid_raw = format!("r-{}", state.mint(now));
            let rule_id = RuleId::try_from(rid_raw.as_str()).ok()?;
            let launch = Launch {
                id: lid,
                token_hash: hash,
                started_at: now,
                body: (
                    2,
                    json!({
                        "client": client,
                        "cwd": "",
                        "pid": 0,
                        "mode": "base-url",
                    }),
                ),
            };
            state.launches.add(launch);
            state
                .pool
                .insert_ephemeral_launch_pin(lid, rule_id, account, now);
            Some(lid)
        })?;
        Some((
            EphemeralLaunchGuard {
                core: self.clone(),
                launch_id,
            },
            token,
        ))
    }
}

fn provider_binary_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
    }
}

fn warmup_base_url(addr: SocketAddr, provider: Provider, token: &str) -> String {
    match provider {
        Provider::Anthropic => format!("http://{addr}/tug-launch/{token}"),
        Provider::Codex => {
            let prefix = tug_providers::CODEX_PREFIX;
            format!("http://{addr}/tug-launch/{token}{prefix}")
        }
    }
}

enum WarmOutcome {
    Ok,
    Failed,
    Skipped,
}

struct EphemeralLaunchGuard {
    core: Core,
    launch_id: LaunchId,
}

impl Drop for EphemeralLaunchGuard {
    fn drop(&mut self) {
        let launch_id = self.launch_id;
        self.core.with(|state, _, _| {
            state.launches.end(launch_id);
            state.pool.remove_ephemeral_launch_pin(launch_id);
        });
    }
}

fn is_rolling_near_reset(
    pool: &tug_domain::Pool,
    account: &tug_domain::Account,
    now: Time,
) -> bool {
    let Some(reset_at) = account.quota().five_hour().resets_at() else {
        return false;
    };
    let rem = reset_at.as_millis() - now.as_millis();
    if rem <= 0 || rem > ROLLING_NEAR_RESET_TOLERANCE_MS {
        return false;
    }
    matches!(
        warm_skip_reason(pool, account, now),
        Some("5h window already running")
    )
}

/// Default warm-up runner dispatching to the provider's CLI (`claude` or
/// `codex`) against the local proxy's `/tug-launch/<token>` endpoint.
pub(crate) fn default_warmup_runner() -> WarmupRunner {
    Arc::new(|spec, cancel| match spec.provider {
        Provider::Anthropic => Box::pin(run_claude_subprocess(spec, cancel)),
        Provider::Codex => Box::pin(run_codex_subprocess(spec, cancel)),
    })
}

fn claude_warmup_args<'a>(model: Option<&'a str>, prompt: &'a str) -> Vec<&'a str> {
    let mut args = vec!["-p", "--bare", "--no-session-persistence"];
    if let Some(model) = model {
        args.extend(["--model", model]);
    }
    args.extend(["--output-format", "text", prompt]);
    args
}

async fn run_claude_subprocess(spec: WarmupSpec, cancel: CancellationToken) -> Result<i32, String> {
    if cancel.is_cancelled() {
        return Err("warm-up aborted".to_owned());
    }
    let binary = resolve_claude_command();
    let mut cmd = Command::new(&binary);
    cmd.args(claude_warmup_args(spec.model, spec.prompt))
        .env("ANTHROPIC_BASE_URL", &spec.base_url)
        .env("ANTHROPIC_API_KEY", "tug-warm")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    wait_warmup_child(cmd, "claude", spec.timeout, cancel).await
}

async fn run_codex_subprocess(spec: WarmupSpec, cancel: CancellationToken) -> Result<i32, String> {
    if cancel.is_cancelled() {
        return Err("warm-up aborted".to_owned());
    }
    let home = TempCodexWarmupHome::create()?;
    let binary = resolve_codex_command();
    let mut cmd = Command::new(&binary);
    cmd.args([
        "--no-daemon",
        "exec",
        "--ephemeral",
        "--skip-git-repo-check",
        "--ignore-user-config",
        "--ignore-rules",
        "--sandbox",
        "read-only",
        "--color",
        "never",
    ]);
    if let Some(model) = spec.model {
        cmd.args(["--model", model]);
    }
    cmd.arg(spec.prompt)
        .env("CODEX_HOME", home.path())
        .env("OPENAI_BASE_URL", &spec.base_url)
        .env("CHATGPT_BASE_URL", &spec.base_url)
        .env("NO_PROXY", "localhost,127.0.0.1,::1")
        .env("no_proxy", "localhost,127.0.0.1,::1")
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("HTTPS_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("https_proxy")
        .env_remove("http_proxy")
        .env_remove("all_proxy")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let result = wait_warmup_child(cmd, "codex", spec.timeout, cancel).await;
    drop(home);
    result
}

async fn wait_warmup_child(
    mut cmd: Command,
    binary_name: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<i32, String> {
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("could not start {binary_name}: {}", err.kind()))?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            Err("warm-up aborted".to_owned())
        }
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            Err(format!("warm-up timed out after {}s", timeout.as_secs()))
        }
        status = child.wait() => match status {
            Ok(exit) => exit
                .code()
                .ok_or_else(|| format!("{binary_name} terminated by signal")),
            Err(err) => Err(format!("{binary_name} wait failed: {}", err.kind())),
        }
    }
}

/// Private temporary `CODEX_HOME` holding a synthetic ChatGPT-mode `auth.json`
/// so a Codex keep-warm subprocess never touches the user's own config or
/// credentials and is removed on drop.
struct TempCodexWarmupHome {
    dir: PathBuf,
}

impl TempCodexWarmupHome {
    fn create() -> Result<Self, String> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).map_err(|_| "could not generate warm-up nonce".to_owned())?;
        let hex = u64::from_le_bytes(nonce);
        let dir = env::temp_dir().join(format!("tug-warm-codex-{}-{hex:016x}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(&dir)
            .map_err(|err| format!("could not prepare codex warm-up dir: {}", err.kind()))?;
        let guard = Self { dir };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(1_700_000_000);
        let auth_path = guard.dir.join(tug_providers::CODEX_STORED_LOGIN_FILE);
        let payload = tug_providers::codex_warmup_auth_json(now_secs);
        let write_res = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&auth_path)
            .and_then(|mut file| std::io::Write::write_all(&mut file, payload.as_bytes()));
        if let Err(err) = write_res {
            return Err(format!(
                "could not write codex warm-up auth: {}",
                err.kind()
            ));
        }
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempCodexWarmupHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Resolves the `claude` command path. Prefers `"claude"` when found on `PATH`,
/// else `$HOME/.local/bin/claude`, else `"claude"`.
#[must_use]
pub(crate) fn resolve_claude_command() -> PathBuf {
    resolve_command_in(
        "claude",
        env::var_os("PATH").as_deref(),
        env::var_os("HOME").as_deref(),
        |path| path.is_file(),
    )
}

/// Resolves the `codex` command path. Prefers `"codex"` when found on `PATH`,
/// else `$HOME/.local/bin/codex`, else `"codex"`.
#[must_use]
pub(crate) fn resolve_codex_command() -> PathBuf {
    resolve_command_in(
        "codex",
        env::var_os("PATH").as_deref(),
        env::var_os("HOME").as_deref(),
        |path| path.is_file(),
    )
}

fn resolve_command_in(
    binary: &str,
    path_env: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(paths) = path_env {
        for dir in env::split_paths(paths) {
            if !dir.as_os_str().is_empty() && exists(&dir.join(binary)) {
                return PathBuf::from(binary);
            }
        }
    }
    if let Some(home_dir) = home {
        let native = PathBuf::from(home_dir).join(".local/bin").join(binary);
        if exists(&native) {
            return native;
        }
    }
    PathBuf::from(binary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_warmup_args_disable_session_persistence() {
        assert_eq!(
            claude_warmup_args(Some(WARMUP_MODEL), WARMUP_PROMPT),
            [
                "-p",
                "--bare",
                "--no-session-persistence",
                "--model",
                "haiku",
                "--output-format",
                "text",
                "hi",
            ]
        );
        assert_eq!(
            claude_warmup_args(None, WARMUP_PROMPT),
            [
                "-p",
                "--bare",
                "--no-session-persistence",
                "--output-format",
                "text",
                "hi",
            ]
        );
    }
}
