//! Background and on-demand zero-spend quota prober (`Prober`).
//!
//! Reads Anthropic's usage and profile endpoints for Anthropic accounts, and
//! Codex's usage endpoint for Codex accounts. Spends zero inference quota.
//!
//! Runs immediately at startup when [`crate::Start::probe_on_start`] is set,
//! on non-edit config reloads (both explicit `tug reload` and external
//! `config.toml` edits), on an `off -> on` transition of
//! `pool.quota_probe_seconds`, periodically when `pool.quota_probe_seconds > 0`,
//! and on demand via [`Core::probe_now`].

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use http::StatusCode;
use tokio::task::JoinSet;
use tug_domain::{
    Account, AccountId, AccountName, NotRenewed, ProbedQuota, Provider, Text, Time,
    note_probed_quota, note_profile,
};
use tug_providers::{
    AccessToken, BACKEND_BALANCE_MAX_TIMEOUT, BACKEND_QUOTA_RESPONSE_LIMIT, BACKEND_QUOTA_TIMEOUT,
    BackendQuota, Cause, CodexUsageReply, PROBE_TIMEOUT, UsageReply, backend_quota_plan,
    codex_usage_request, has_backend_quota, merge_backend_balance, read_codex_usage_reply,
    read_usage_reply, usage_request,
};

use crate::core::{Core, State};
use crate::event::{Event, EventId};
use crate::login::{Check, Forced, Login, Renewal, check, forced};
use crate::net::{CallError, Chunks, Lane, Origin};
use crate::sign_in::Read;

/// How often an account's OAuth profile is rechecked once its plan is known.
const PROFILE_RECHECK: Duration = Duration::from_secs(60 * 60);

/// Maximum wait step in the scheduler loop so wall-clock sleep-wake never
/// drifts more than 30 seconds.
const MAX_WAIT_STEP: Duration = Duration::from_secs(30);

/// Default per-account probe backoff after an HTTP 429 without `Retry-After`.
const DEFAULT_429_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// Upper bound on per-account probe backoff after an HTTP 429 so a malformed
/// or extreme `Retry-After` never stalls automatic probing indefinitely.
const MAX_PROBE_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// Probe status of one account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProbeState {
    /// Eligible, not yet probed in this run.
    Never,
    /// Probe currently in flight.
    Running,
    /// Last probe succeeded.
    Ok,
    /// Last probe failed with an HTTP, auth, or network error.
    Error,
    /// Last probe timed out (`PROBE_TIMEOUT`).
    Timeout,
    /// Account lacks what the probe needs (for example missing credentials or
    /// Codex account ID).
    NotApplicable,
}

/// Public per-account probe status view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountProbeView {
    /// Account ID.
    pub account: AccountId,
    /// Account name.
    pub name: AccountName,
    /// Current probe state.
    pub status: ProbeState,
    /// When the last completed probe finished, if any.
    pub last_probed_at: Option<Time>,
    /// When the current or last probe started, if any.
    pub started_at: Option<Time>,
    /// Elapsed milliseconds of the last completed probe, if any.
    pub duration_ms: Option<u64>,
    /// Safe error summary of the last failed probe, if any.
    pub error: Option<Text>,
}

/// Public snapshot of the quota prober.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeStatusView {
    /// Whether periodic probing is enabled (`interval_seconds > 0`).
    pub enabled: bool,
    /// Configured periodic interval in seconds (`0` when disabled).
    pub interval_seconds: u32,
    /// Whether a probe cycle is currently running.
    pub running: bool,
    /// Start timestamp of the last (or current) cycle.
    pub last_run_started_at: Option<Time>,
    /// Finish timestamp of the last completed cycle.
    pub last_run_finished_at: Option<Time>,
    /// Scheduled timestamp of the next periodic cycle, if enabled.
    pub next_run_at: Option<Time>,
    /// Per-account probe status in pool order.
    pub accounts: Vec<AccountProbeView>,
}

#[derive(Debug, Clone)]
struct AccountProbeRecord {
    status: ProbeState,
    started_at: Option<Time>,
    finished_at: Option<Time>,
    duration_ms: Option<u64>,
    error: Option<Text>,
}

/// In-memory prober tracking kept behind the pool state lock.
#[derive(Debug, Default)]
pub(crate) struct ProberState {
    running: bool,
    last_run_started_at: Option<Time>,
    last_run_finished_at: Option<Time>,
    next_run_at: Option<Time>,
    accounts: HashMap<AccountId, AccountProbeRecord>,
    profile_read_at: HashMap<AccountId, Time>,
    backoff_until: HashMap<AccountId, Time>,
}

impl ProberState {
    pub(crate) fn forget(&mut self, account: AccountId) {
        self.accounts.remove(&account);
        self.profile_read_at.remove(&account);
        self.backoff_until.remove(&account);
    }

    fn is_backed_off(&self, account: AccountId, now: Time) -> bool {
        self.backoff_until
            .get(&account)
            .is_some_and(|&until| until > now)
    }

    fn set_backoff(&mut self, account: AccountId, until: Time) {
        self.backoff_until.insert(account, until);
    }

    fn clear_backoff(&mut self, account: AccountId) {
        self.backoff_until.remove(&account);
    }

    pub(crate) fn view(&self, state: &State) -> ProbeStatusView {
        let interval_seconds = state.file.config().quota_probe_seconds();
        let accounts = state
            .pool
            .accounts()
            .iter()
            .map(|account| {
                let id = account.id();
                let applicable =
                    probe_applicable(account, state.logins.get(&id), state.is_long_lived(id));
                let rec = self.accounts.get(&id);
                AccountProbeView {
                    account: id,
                    name: account.name().clone(),
                    status: if applicable {
                        rec.map_or(ProbeState::Never, |r| r.status)
                    } else {
                        ProbeState::NotApplicable
                    },
                    last_probed_at: rec.and_then(|r| r.finished_at),
                    started_at: rec.and_then(|r| r.started_at),
                    duration_ms: rec.and_then(|r| r.duration_ms),
                    error: rec.and_then(|r| r.error.clone()),
                }
            })
            .collect();
        ProbeStatusView {
            enabled: interval_seconds > 0,
            interval_seconds,
            running: self.running,
            last_run_started_at: self.last_run_started_at,
            last_run_finished_at: self.last_run_finished_at,
            next_run_at: (interval_seconds > 0).then_some(self.next_run_at).flatten(),
            accounts,
        }
    }

    fn record_running(&mut self, account: AccountId, started_at: Time) {
        let entry = self
            .accounts
            .entry(account)
            .or_insert_with(|| AccountProbeRecord {
                status: ProbeState::Running,
                started_at: Some(started_at),
                finished_at: None,
                duration_ms: None,
                error: None,
            });
        entry.status = ProbeState::Running;
        entry.started_at = Some(started_at);
    }

    fn record_done(
        &mut self,
        account: AccountId,
        status: ProbeState,
        started_at: Time,
        finished_at: Time,
        error: Option<Text>,
    ) {
        let duration_ms = u64::try_from((finished_at - started_at).as_millis()).unwrap_or(0);
        self.accounts.insert(
            account,
            AccountProbeRecord {
                status,
                started_at: Some(started_at),
                finished_at: Some(finished_at),
                duration_ms: Some(duration_ms),
                error,
            },
        );
    }
}

/// Whether `account` has an upstream usage endpoint this prober can read.
///
/// Custom-upstream accounts never hit Anthropic or Codex usage endpoints. They
/// are applicable only when their upstream matches a known third-party quota
/// backend. Long-lived inference-only OAuth tokens lack `user:profile` and are
/// skipped.
fn probe_applicable(account: &Account, login: Option<&Login>, long_lived: bool) -> bool {
    let Some(login) = login else {
        return false;
    };
    if let Some(upstream) = account.upstream() {
        return has_backend_quota(upstream.url().as_str());
    }
    if !account.is_subscription() || long_lived {
        return false;
    }
    match account.provider() {
        Provider::Anthropic => true,
        Provider::Codex => login.credential().identity().codex_account_id().is_some(),
    }
}

/// Whether `account` should be probed in a cycle.
///
/// Disabled accounts are skipped unless `pool.probe_disabled_accounts` is
/// true. Accounts with dead refresh tokens are always skipped.
fn probeable(
    account: &Account,
    login: Option<&Login>,
    long_lived: bool,
    probe_disabled: bool,
) -> bool {
    if !probe_applicable(account, login, long_lived) {
        return false;
    }
    if account.disabled() && !probe_disabled {
        return false;
    }
    login.is_some_and(|l| !l.is_dead())
}

/// Background periodic and startup/reload prober task (extended to also honor
/// immediate startup and non-edit reload triggers even when
/// `pool.quota_probe_seconds == 0`).
pub(super) async fn run(core: Core) {
    // When periodic probing is already enabled at startup but `probe_on_start`
    // is false (passive starts such as `TUG_NO_STARTUP_PROBE=1` or library
    // test setups), treat periodic probing as already on so startup schedules
    // the first interval without firing an immediate cycle.
    let initial_interval = core.with(|state, _, _| state.file.config().quota_probe_seconds());
    let mut was_on = initial_interval > 0 && !core.inner().probe_due.load(Ordering::Acquire);
    while !core.inner().cancel.is_cancelled() {
        let interval_secs = core.with(|state, _, _| state.file.config().quota_probe_seconds());
        let forced = core.inner().probe_due.swap(false, Ordering::AcqRel);
        if interval_secs == 0 {
            was_on = disable_probe(&core, was_on);
            if forced {
                core.probe_cycle_background().await;
                continue;
            }
            if !wait_reschedule(&core).await {
                return;
            }
            continue;
        }
        if !run_enabled_step(&core, interval_secs, &mut was_on, forced).await {
            return;
        }
    }
}

fn disable_probe(core: &Core, was_on: bool) -> bool {
    if was_on {
        core.with(|state, _, _| state.probe.next_run_at = None);
        tracing::info!("quota probe disabled");
    }
    false
}

async fn run_enabled_step(
    core: &Core,
    interval_secs: u32,
    was_on: &mut bool,
    forced: bool,
) -> bool {
    let interval = Duration::from_secs(u64::from(interval_secs));
    if !*was_on {
        tracing::info!(interval_seconds = interval_secs, "quota probe enabled");
        *was_on = true;
        core.probe_cycle_background().await;
    } else if forced {
        core.probe_cycle_background().await;
    }
    let target = core.with(|state, _, now| {
        let next = now + interval;
        state.probe.next_run_at = Some(next);
        next
    });
    match wait_until_or_reschedule(core, target).await {
        WaitOutcome::Cancelled => false,
        WaitOutcome::Rescheduled => true,
        WaitOutcome::Due => {
            core.probe_cycle_background().await;
            true
        }
    }
}

enum WaitOutcome {
    Due,
    Rescheduled,
    Cancelled,
}

async fn wait_reschedule(core: &Core) -> bool {
    let inner = core.inner();
    tokio::select! {
        biased;
        () = inner.cancel.cancelled() => false,
        () = inner.probe_reschedule.notified() => true,
    }
}

async fn wait_until_or_reschedule(core: &Core, target: Time) -> WaitOutcome {
    let inner = core.inner();
    loop {
        let now = (inner.now)();
        if now >= target {
            return WaitOutcome::Due;
        }
        let remaining = target - now;
        let step = remaining.min(MAX_WAIT_STEP);
        tokio::select! {
            biased;
            () = inner.cancel.cancelled() => return WaitOutcome::Cancelled,
            () = inner.probe_reschedule.notified() => return WaitOutcome::Rescheduled,
            () = tokio::time::sleep(step) => {}
        }
    }
}

#[derive(Debug, Clone)]
struct ProbeTarget {
    account: AccountId,
    provider: Provider,
    codex_account_id: Option<String>,
    backend_upstream: Option<String>,
}

enum ProbeCallResult {
    Ok(Box<ProbedQuota>),
    Refused {
        status: StatusCode,
        detail: Option<Text>,
        retry_after: Option<Duration>,
    },
    Error {
        status: ProbeState,
        detail: Option<Text>,
    },
}

enum TokenCheckStep {
    Ready(AccessToken),
    Failed(Option<Text>),
    Wait {
        ended: tokio::sync::watch::Receiver<bool>,
        start: Option<Renewal>,
    },
}

impl Core {
    /// Current status of the quota prober and every account, paired with the
    /// latest event ID.
    #[must_use]
    pub fn probe_status(&self) -> (ProbeStatusView, EventId) {
        self.read(|state, _| state.probe.view(state))
    }

    /// Schedules one immediate background zero-spend probe cycle (even when
    /// `pool.quota_probe_seconds` is 0). Coalesces with any cycle already
    /// pending and skips empty pools.
    pub(crate) fn request_probe(&self) {
        self.inner().probe_due.store(true, Ordering::Release);
        self.inner().probe_reschedule.notify_one();
    }

    /// Runs one on-demand zero-spend probe cycle (even when periodic probing is
    /// disabled or an account is in automatic 429 backoff) and returns the
    /// resulting status.
    pub async fn probe_now(&self) -> ProbeStatusView {
        self.run_probe_cycle(false, false).await;
        self.probe_status().0
    }

    /// Runs one automatic background probe cycle, skipping empty pools and
    /// accounts currently honoring a 429 `Retry-After` backoff so startup,
    /// reload, or periodic cycles emit no empty `ProbeFinished` event.
    async fn probe_cycle_background(&self) {
        self.run_probe_cycle(true, true).await;
    }

    /// Runs one probe cycle across all eligible accounts concurrently.
    /// Overlapping cycles are skipped.
    async fn run_probe_cycle(&self, skip_if_empty: bool, respect_backoff: bool) {
        let targets = self.begin_probe_cycle(skip_if_empty, respect_backoff);
        let Some(targets) = targets else {
            return;
        };
        let mut set = JoinSet::new();
        for target in targets {
            let core = self.clone();
            set.spawn(async move { core.probe_one(target).await });
        }
        let mut ok: u32 = 0;
        let mut failed: u32 = 0;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(true) => ok = ok.saturating_add(1),
                Ok(false) | Err(_) => failed = failed.saturating_add(1),
            }
        }
        self.with(|state, changed, now| {
            state.probe.running = false;
            state.probe.last_run_finished_at = Some(now);
            changed.event(Event::ProbeFinished { ok, failed });
        });
    }

    fn begin_probe_cycle(
        &self,
        skip_if_empty: bool,
        respect_backoff: bool,
    ) -> Option<Vec<ProbeTarget>> {
        self.with(|state, _, now| {
            if state.probe.running {
                return None;
            }
            let interval_secs = state.file.config().quota_probe_seconds();
            let probe_disabled = state.file.config().probe_disabled_accounts();
            let targets: Vec<ProbeTarget> = state
                .pool
                .accounts()
                .iter()
                .filter_map(|account| {
                    let id = account.id();
                    let login = state.logins.get(&id);
                    if !probeable(account, login, state.is_long_lived(id), probe_disabled) {
                        return None;
                    }
                    if respect_backoff && state.probe.is_backed_off(id, now) {
                        return None;
                    }
                    let codex_account_id = login
                        .and_then(|l| l.credential().identity().codex_account_id())
                        .map(|u| u.as_str().to_owned());
                    let backend_upstream = account
                        .upstream()
                        .map(|u| u.url().as_str().to_owned())
                        .filter(|u| has_backend_quota(u));
                    Some(ProbeTarget {
                        account: id,
                        provider: account.provider(),
                        codex_account_id,
                        backend_upstream,
                    })
                })
                .collect();
            if skip_if_empty && targets.is_empty() {
                return None;
            }
            state.probe.running = true;
            state.probe.last_run_started_at = Some(now);
            state.probe.next_run_at =
                (interval_secs > 0).then(|| now + Duration::from_secs(u64::from(interval_secs)));
            Some(targets)
        })
    }

    async fn probe_one(&self, target: ProbeTarget) -> bool {
        let started_at = self.with(|state, _, now| {
            state.probe.record_running(target.account, now);
            now
        });
        if let Some(upstream) = target.backend_upstream.as_deref() {
            return self
                .probe_backend_account(target.account, upstream, started_at)
                .await;
        }
        self.probe_subscription_account(target, started_at).await
    }

    async fn probe_subscription_account(&self, target: ProbeTarget, started_at: Time) -> bool {
        let access = match self
            .ensure_token_for_probe(target.account, target.provider, None)
            .await
        {
            Ok(token) => token,
            Err(error) => {
                self.finish_probe_account(target.account, ProbeState::Error, started_at, error);
                return false;
            }
        };
        let (result, active_token) = self.fetch_usage_with_retry(&target, access).await;
        match result {
            ProbeCallResult::Ok(probed) => {
                self.with(|state, _, _| state.probe.clear_backoff(target.account));
                self.apply_probe_success(target.account, *probed);
                if target.provider == Provider::Anthropic {
                    self.recheck_profile_if_due(target.account, &active_token, false)
                        .await;
                }
                self.finish_probe_account(target.account, ProbeState::Ok, started_at, None);
                true
            }
            ProbeCallResult::Refused {
                status,
                detail,
                retry_after,
            } => {
                if status == StatusCode::TOO_MANY_REQUESTS {
                    self.note_probe_rate_limit(target.account, retry_after);
                } else if target.provider == Provider::Anthropic {
                    self.recheck_profile_if_due(target.account, &active_token, true)
                        .await;
                }
                let error = detail.or_else(|| Text::new(&format!("HTTP {}", status.as_u16())));
                self.finish_probe_account(target.account, ProbeState::Error, started_at, error);
                false
            }
            ProbeCallResult::Error { status, detail } => {
                self.finish_probe_account(target.account, status, started_at, detail);
                false
            }
        }
    }

    async fn probe_backend_account(
        &self,
        account: AccountId,
        upstream: &str,
        started_at: Time,
    ) -> bool {
        let cred = self.with(|state, _, _| {
            state
                .logins
                .get(&account)
                .map(|l| l.credential().access().clone())
        });
        let Some(token) = cred else {
            self.finish_probe_account(
                account,
                ProbeState::Error,
                started_at,
                Text::new("no credential on file"),
            );
            return false;
        };
        let Some(plan) = backend_quota_plan(upstream, token.expose()) else {
            self.finish_probe_account(
                account,
                ProbeState::Error,
                started_at,
                Text::new("unsupported backend quota URL"),
            );
            return false;
        };
        match self.fetch_backend_quota(account, &plan).await {
            Ok(reading) => {
                self.with(|state, _, _| {
                    let still_same = state
                        .pool
                        .account(account)
                        .and_then(Account::upstream)
                        .is_some_and(|u| u.url().as_str() == upstream);
                    if still_same {
                        state.backend_quotas.insert(account, reading);
                    }
                });
                self.finish_probe_account(account, ProbeState::Ok, started_at, None);
                true
            }
            Err((status, detail)) => {
                self.finish_probe_account(account, status, started_at, detail);
                false
            }
        }
    }

    async fn fetch_backend_quota(
        &self,
        account: AccountId,
        plan: &tug_providers::BackendQuotaPlan,
    ) -> Result<BackendQuota, (ProbeState, Option<Text>)> {
        let inner = self.inner();
        let origin = Origin::try_from(plan.primary_uri())
            .map_err(|_| (ProbeState::Error, Text::new("invalid backend quota URL")))?;
        let mut req = http::Request::new(Chunks::default());
        *req.method_mut() = http::Method::GET;
        *req.uri_mut() = plan.primary_uri().clone();
        *req.headers_mut() = plan.headers().clone();
        let reply = inner
            .net
            .call_raw(
                Lane::Account(account),
                &origin,
                req,
                BACKEND_QUOTA_TIMEOUT,
                BACKEND_QUOTA_RESPONSE_LIMIT,
                &inner.cancel,
            )
            .await
            .map_err(|err| {
                let cause = err.cause();
                if cause == Cause::TimedOut {
                    (ProbeState::Timeout, Text::new("probe timed out"))
                } else {
                    (
                        ProbeState::Error,
                        Text::new(&format!("probe could not reach upstream: {cause}")),
                    )
                }
            })?;
        if !reply.status().is_success() {
            return Err((
                ProbeState::Error,
                Text::new(&format!("HTTP {}", reply.status().as_u16())),
            ));
        }
        let now_ms = (inner.now)().as_millis();
        let primary = plan.parse_primary(reply.body(), now_ms);
        let balance = self.fetch_backend_balance(account, plan).await;
        merge_backend_balance(primary, balance, now_ms)
            .ok_or_else(|| (ProbeState::Error, Text::new("unrecognized response")))
    }

    async fn fetch_backend_balance(
        &self,
        account: AccountId,
        plan: &tug_providers::BackendQuotaPlan,
    ) -> Option<tug_providers::BackendBalance> {
        let bal_uri = plan.balance_uri()?;
        let origin = Origin::try_from(bal_uri).ok()?;
        let mut req = http::Request::new(Chunks::default());
        *req.method_mut() = http::Method::GET;
        *req.uri_mut() = bal_uri.clone();
        *req.headers_mut() = plan.headers().clone();
        let reply = self
            .inner()
            .net
            .call_raw(
                Lane::Account(account),
                &origin,
                req,
                BACKEND_BALANCE_MAX_TIMEOUT,
                BACKEND_QUOTA_RESPONSE_LIMIT,
                &self.inner().cancel,
            )
            .await
            .ok()?;
        if !reply.status().is_success() {
            return None;
        }
        plan.parse_balance(reply.body())
    }

    fn note_probe_rate_limit(&self, account: AccountId, retry_after: Option<Duration>) {
        let wait = retry_after
            .unwrap_or(DEFAULT_429_BACKOFF)
            .min(MAX_PROBE_BACKOFF);
        if wait.is_zero() {
            return;
        }
        self.with(|state, _, now| {
            state.probe.set_backoff(account, now + wait);
        });
    }

    async fn fetch_usage_with_retry(
        &self,
        target: &ProbeTarget,
        access: AccessToken,
    ) -> (ProbeCallResult, AccessToken) {
        let first = self.fetch_usage_once(target, &access).await;
        if !matches!(
            first,
            ProbeCallResult::Refused {
                status: StatusCode::UNAUTHORIZED,
                ..
            }
        ) {
            return (first, access);
        }
        let refreshed = match self
            .ensure_token_for_probe(target.account, target.provider, Some(&access))
            .await
        {
            Ok(token) => token,
            Err(detail) => {
                return (
                    ProbeCallResult::Error {
                        status: ProbeState::Error,
                        detail,
                    },
                    access,
                );
            }
        };
        let second = self.fetch_usage_once(target, &refreshed).await;
        (second, refreshed)
    }

    async fn fetch_usage_once(
        &self,
        target: &ProbeTarget,
        access: &AccessToken,
    ) -> ProbeCallResult {
        let inner = self.inner();
        let request = match target.provider {
            Provider::Anthropic => usage_request(access, &inner.usage_url),
            Provider::Codex => {
                let Some(codex_id) = target.codex_account_id.as_deref() else {
                    return ProbeCallResult::Error {
                        status: ProbeState::Error,
                        detail: Text::new("missing codex account ID"),
                    };
                };
                let Some(req) = codex_usage_request(access, codex_id, &inner.codex_usage_url)
                else {
                    return ProbeCallResult::Error {
                        status: ProbeState::Error,
                        detail: Text::new("invalid codex account ID"),
                    };
                };
                req
            }
        };
        let call = tokio::select! {
            biased;
            () = inner.cancel.cancelled() => {
                return ProbeCallResult::Error {
                    status: ProbeState::Error,
                    detail: Text::new("server stopping"),
                };
            }
            res = inner.net.call(Lane::Account(target.account), request, PROBE_TIMEOUT) => res,
        };
        let reply = match call {
            Ok(reply) => reply,
            Err(err) => return call_error_to_probe(&err),
        };
        parse_probe_reply(target.provider, &reply, (inner.now)())
    }

    fn apply_probe_success(&self, account: AccountId, probed: ProbedQuota) {
        self.with(|state, changed, now| {
            let outcome = note_probed_quota(&mut state.pool, account, &probed, now);
            changed.absorb(outcome.changes);
            state.observe_weekly(changed, account, &outcome.observations, now);
        });
    }

    /// Rechecks the Anthropic OAuth profile endpoint.
    ///
    /// Runs every cycle while tier, max, and pro fields are all unknown, after
    /// a refused usage read (`after_refusal = true`), or at most once per
    /// [`PROFILE_RECHECK`] (1 hour).
    async fn recheck_profile_if_due(
        &self,
        account: AccountId,
        access: &AccessToken,
        after_refusal: bool,
    ) {
        let due = self.with(|state, _, now| {
            let Some(found) = state.pool.account(account) else {
                return false;
            };
            if state.is_long_lived(account) {
                return false;
            }
            let plan = found.plan();
            let missing_tier = plan.rate_limit_tier().is_none()
                && plan.seat_tier().is_none()
                && plan.max().is_none()
                && plan.pro().is_none();
            let elapsed = state
                .probe
                .profile_read_at
                .get(&account)
                .is_none_or(|&at| now - at >= PROFILE_RECHECK);
            if !missing_tier && !after_refusal && !elapsed {
                return false;
            }
            state.probe.profile_read_at.insert(account, now);
            true
        });
        if !due {
            return;
        }
        let read = tokio::select! {
            biased;
            () = self.inner().cancel.cancelled() => return,
            read = self.read_profile_within(Lane::Account(account), access, PROBE_TIMEOUT) => read,
        };
        let Read::Profile(profile) = read else {
            return;
        };
        self.with(|state, changed, now| {
            changed.absorb(note_profile(&mut state.pool, account, profile.plan(), now));
            state.sync_account_metadata(account);
        });
    }

    fn finish_probe_account(
        &self,
        account: AccountId,
        status: ProbeState,
        started_at: Time,
        error: Option<Text>,
    ) {
        self.with(|state, _, now| {
            state
                .probe
                .record_done(account, status, started_at, now, error);
        });
    }

    pub(crate) async fn ensure_token_for_probe(
        &self,
        account: AccountId,
        provider: Provider,
        force: Option<&AccessToken>,
    ) -> Result<AccessToken, Option<Text>> {
        let mut waited = false;
        loop {
            let step = self.with(|state, _, now| {
                check_token_step(state, account, provider, force, now, waited)
            });
            match step {
                TokenCheckStep::Ready(token) => return Ok(token),
                TokenCheckStep::Failed(detail) => return Err(detail),
                TokenCheckStep::Wait { mut ended, start } => {
                    if let Some(renewal) = start {
                        self.renew(renewal);
                    }
                    tokio::select! {
                        biased;
                        () = self.inner().cancel.cancelled() => {
                            return Err(Text::new("server stopping"));
                        }
                        _ = ended.wait_for(|done| *done) => {}
                    }
                    waited = true;
                }
            }
        }
    }
}

fn check_token_step(
    state: &mut State,
    account: AccountId,
    provider: Provider,
    force: Option<&AccessToken>,
    now: Time,
    waited: bool,
) -> TokenCheckStep {
    match force {
        None => match check(state.logins.get(&account), now, waited) {
            Check::Ready => ready_token(state, account),
            Check::Failed(cause) => TokenCheckStep::Failed(not_renewed_text(&cause)),
            Check::Wait(ended) => TokenCheckStep::Wait { ended, start: None },
            Check::Renew => begin_renewal(state, account, provider, false),
        },
        Some(carried) => match forced(state.logins.get(&account), carried, now, waited) {
            Forced::Done => ready_token(state, account),
            Forced::Failed(cause) => TokenCheckStep::Failed(not_renewed_text(&cause)),
            Forced::Wait(ended) => TokenCheckStep::Wait { ended, start: None },
            Forced::Renew => begin_renewal(state, account, provider, true),
        },
    }
}

fn ready_token(state: &State, account: AccountId) -> TokenCheckStep {
    match state.logins.get(&account) {
        Some(login) => TokenCheckStep::Ready(login.credential().access().clone()),
        None => TokenCheckStep::Failed(Text::new("no credential on file")),
    }
}

fn begin_renewal(
    state: &mut State,
    account: AccountId,
    provider: Provider,
    forced: bool,
) -> TokenCheckStep {
    match state.logins.get_mut(&account).and_then(|login| {
        if forced {
            login.begin_forced(account, provider)
        } else {
            login.begin(account, provider)
        }
    }) {
        Some((renewal, ended)) => TokenCheckStep::Wait {
            ended,
            start: Some(renewal),
        },
        None => TokenCheckStep::Failed(Text::new("no refresh token")),
    }
}

fn parse_probe_reply(
    provider: Provider,
    reply: &http::Response<bytes::Bytes>,
    now: Time,
) -> ProbeCallResult {
    match provider {
        Provider::Anthropic => {
            match read_usage_reply(reply.status(), reply.headers(), reply.body(), now) {
                UsageReply::Ok(probe) => {
                    ProbeCallResult::Ok(Box::new(ProbedQuota::Anthropic(*probe)))
                }
                UsageReply::Refused {
                    status,
                    detail,
                    retry_after,
                } => ProbeCallResult::Refused {
                    status,
                    detail,
                    retry_after,
                },
            }
        }
        Provider::Codex => {
            match read_codex_usage_reply(reply.status(), reply.headers(), reply.body(), now) {
                CodexUsageReply::Ok(probe) => {
                    ProbeCallResult::Ok(Box::new(ProbedQuota::Codex(probe)))
                }
                CodexUsageReply::Refused {
                    status,
                    detail,
                    retry_after,
                } => ProbeCallResult::Refused {
                    status,
                    detail,
                    retry_after,
                },
            }
        }
    }
}

fn call_error_to_probe(error: &CallError) -> ProbeCallResult {
    let cause = error.cause();
    if cause == Cause::TimedOut {
        ProbeCallResult::Error {
            status: ProbeState::Timeout,
            detail: Text::new("probe timed out"),
        }
    } else {
        ProbeCallResult::Error {
            status: ProbeState::Error,
            detail: Text::new(&format!("probe could not reach upstream: {cause}")),
        }
    }
}

fn not_renewed_text(cause: &NotRenewed) -> Option<Text> {
    match cause {
        NotRenewed::GrantRefused { detail } => Some(detail.clone()),
        NotRenewed::OnHold { .. } => Text::new("account is on hold"),
        NotRenewed::Held {
            status: Some(status),
            ..
        } => Text::new(&format!("token refresh held (HTTP {status})")),
        NotRenewed::Held { status: None, .. } => Text::new("token refresh held"),
        NotRenewed::RoutingFailed => Text::new("account routing proxy unreachable"),
    }
}

#[cfg(test)]
mod tests;
