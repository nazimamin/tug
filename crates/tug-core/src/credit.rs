//! Prepaid API credit tracking (`accounts.<name>.credit`) and Admin API
//! cost-report background monitor.
//!
//! Purely informational: credit readings never gate rotation or arm cooldowns.
//! Only applies to direct Anthropic API-key accounts with no custom `upstream`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use http::{Method, Request};
use serde_json::{Map, Value, json};
use tug_config::{ConfigSecret, CreditConfig, CreditWorkspace};
use tug_domain::{Account, AccountId, AuthKind, Provider, Text, Time};
use tug_providers::{
    COST_REPORT_MAX_PAGES, COST_REPORT_RESPONSE_LIMIT, CostReportError, CostReportErrorKind,
    CostReportWorkspace, Identity, MAX_CREDIT_BACKOFF_MS, MAX_UNPRICED_MODELS,
    OTHER_UNPRICED_MODELS, Usage, cost_report_headers, cost_report_uri, cycle_bounds,
    parse_cost_report_page, price_usage_cents, scrub_admin_secret,
};

use crate::core::Core;
use crate::net::{Chunks, Lane, Origin};

/// Schema version of the JSON body persisted in `credit_ledgers`.
pub(crate) const CREDIT_LEDGER_VERSION: u32 = 1;
/// Tick interval of the Admin API cost-report monitor.
const CREDIT_TICK: Duration = Duration::from_secs(60);
/// Per-page HTTP timeout for the Admin API cost report (15 seconds).
const CREDIT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Source of a prepaid API credit reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CreditSource {
    /// Authoritative organization spend from Anthropic's Admin API cost report.
    Admin,
    /// Local estimate from replies served through this proxy only.
    Local,
}

impl CreditSource {
    /// Wire word (`"admin"` or `"local"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            CreditSource::Admin => "admin",
            CreditSource::Local => "local",
        }
    }
}

/// One model that could not be priced locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditUnpricedModel {
    /// Model ID (or `"(other models)"` after [`MAX_UNPRICED_MODELS`]).
    pub model: String,
    /// Count of unpriced replies on this model in the current cycle.
    pub replies: u64,
    /// Pricing table reason (e.g. `"no price for this model"`).
    pub reason: String,
}

/// Summary of unpriced replies making a local credit estimate incomplete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditIncomplete {
    /// Total unpriced replies in the current cycle.
    pub replies: u64,
    /// Breakdown by model name (bounded to [`MAX_UNPRICED_MODELS`] + 1).
    pub models: Vec<CreditUnpricedModel>,
}

/// Most recent Admin API cost-report error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditErrorView {
    /// Error category (`"credential"`, `"http"`, `"network"`, `"parse"`).
    pub kind: String,
    /// HTTP status when one was received.
    pub status: Option<u16>,
    /// Safe scrubbed error text (never contains the admin key).
    pub message: String,
    /// When the error occurred.
    pub at: Time,
}

/// Public snapshot of one account's prepaid API credit. Never carries
/// `admin_key`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreditView {
    /// `"admin"` or `"local"`.
    pub source: CreditSource,
    /// True when `source == CreditSource::Local`.
    pub estimate: bool,
    /// True when `source == CreditSource::Local` (remaining is an upper bound).
    pub upper_bound: bool,
    /// Currency code (`"USD"`).
    pub currency: String,
    /// Minor-unit exponent (`2`).
    pub exponent: u8,
    /// Optional monthly credit allowance in minor units (US cents). `None` in
    /// pay-as-you-go spend mode.
    pub amount_minor: Option<i64>,
    /// Spent cents in the current cycle, or `None` before the first admin read.
    pub spent_minor: Option<i64>,
    /// Remaining cents (clamped at 0), or `None` in pay-as-you-go mode or before
    /// the first admin read.
    pub remaining_minor: Option<i64>,
    /// Cents spent past `amount_minor` (0 when within allowance), or `None`.
    pub exceeded_minor: Option<i64>,
    /// `spent_minor / amount_minor` fraction, or `None` in pay-as-you-go mode.
    pub used_fraction: Option<f64>,
    /// Workspace scope when Admin reporting is filtered (`"default"`, `"auto"`,
    /// or `wrkspc_...`), or `None` for org-wide reporting.
    pub workspace_id: Option<String>,
    /// Inclusive UTC start of the current monthly cycle.
    pub cycle_start: Time,
    /// Exclusive UTC end of the current monthly cycle.
    pub cycle_end: Time,
    /// Timestamp of the reading (admin read time or `now` for local).
    pub as_of: Option<Time>,
    /// When the local ledger began tracking this cycle (`None` in admin mode).
    pub tracked_since: Option<Time>,
    /// Timestamp of the last reply booked locally (`None` in admin mode).
    pub last_reply_at: Option<Time>,
    /// Number of replies booked locally in this cycle (`None` in admin mode).
    pub replies: Option<u64>,
    /// Scheduled time of the next Admin API refresh (`None` in local mode).
    pub next_refresh_at: Option<Time>,
    /// Present when one or more local replies could not be priced.
    pub incomplete: Option<CreditIncomplete>,
    /// Present when the last Admin API read failed.
    pub error: Option<CreditErrorView>,
}

#[derive(Debug, Clone)]
struct UnpricedEntry {
    replies: u64,
    reason: String,
}

/// Persisted local credit ledger for one billing cycle.
#[derive(Debug, Clone)]
struct CreditLedger {
    cycle_start: i64,
    cycle_end: i64,
    since: i64,
    spent_minor: f64,
    replies: u64,
    unpriced_replies: u64,
    unpriced: BTreeMap<String, UnpricedEntry>,
    last_at: Option<i64>,
}

impl CreditLedger {
    fn from_value(value: &Value) -> Option<CreditLedger> {
        let obj = value.as_object()?;
        let cycle_start = obj.get("cycle_start")?.as_i64()?;
        let cycle_end = obj.get("cycle_end")?.as_i64()?;
        let since = obj.get("since")?.as_i64()?;
        let spent_minor = obj.get("spent_minor")?.as_f64()?;
        let replies = obj.get("replies")?.as_u64()?;
        let unpriced_replies = obj.get("unpriced_replies")?.as_u64()?;
        let last_at = match obj.get("last_at") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64()?),
        };
        let unpriced = parse_unpriced_map(obj.get("unpriced"));
        Some(CreditLedger {
            cycle_start,
            cycle_end,
            since,
            spent_minor,
            replies,
            unpriced_replies,
            unpriced,
            last_at,
        })
    }

    fn to_value(&self) -> Value {
        let mut unpriced = Map::new();
        for (k, v) in &self.unpriced {
            unpriced.insert(
                k.clone(),
                json!({
                    "replies": v.replies,
                    "reason": v.reason,
                }),
            );
        }
        json!({
            "cycle_start": self.cycle_start,
            "cycle_end": self.cycle_end,
            "since": self.since,
            "spent_minor": self.spent_minor,
            "replies": self.replies,
            "unpriced_replies": self.unpriced_replies,
            "unpriced": unpriced,
            "last_at": self.last_at,
        })
    }
}

fn parse_unpriced_map(raw: Option<&Value>) -> BTreeMap<String, UnpricedEntry> {
    let mut unpriced = BTreeMap::new();
    let Some(map) = raw.and_then(Value::as_object) else {
        return unpriced;
    };
    for (k, v) in map {
        let Some(entry) = v.as_object() else {
            continue;
        };
        if let (Some(replies), Some(reason)) = (
            entry.get("replies").and_then(Value::as_u64),
            entry.get("reason").and_then(Value::as_str),
        ) {
            unpriced.insert(
                k.clone(),
                UnpricedEntry {
                    replies,
                    reason: reason.to_owned(),
                },
            );
        }
    }
    unpriced
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedWorkspace {
    Organization,
    AwaitingAuto,
    DefaultWorkspace,
    Id(String),
}

impl ResolvedWorkspace {
    fn resolve(cfg: &CreditConfig, identity: Option<&Identity>) -> ResolvedWorkspace {
        match cfg.workspace_id() {
            None => ResolvedWorkspace::Organization,
            Some(CreditWorkspace::Default) => ResolvedWorkspace::DefaultWorkspace,
            Some(CreditWorkspace::Id(id)) => ResolvedWorkspace::Id(id.clone()),
            Some(CreditWorkspace::Auto) => identity
                .and_then(Identity::workspace_id)
                .map_or(ResolvedWorkspace::AwaitingAuto, |ws| {
                    ResolvedWorkspace::Id(ws.as_str().to_owned())
                }),
        }
    }

    fn label(&self) -> Option<String> {
        match self {
            ResolvedWorkspace::Organization => None,
            ResolvedWorkspace::AwaitingAuto => Some("auto".to_owned()),
            ResolvedWorkspace::DefaultWorkspace => Some("default".to_owned()),
            ResolvedWorkspace::Id(id) => Some(id.clone()),
        }
    }

    fn filter(&self) -> Option<CostReportWorkspace<'_>> {
        match self {
            ResolvedWorkspace::DefaultWorkspace => Some(CostReportWorkspace::DefaultWorkspace),
            ResolvedWorkspace::Id(id) => Some(CostReportWorkspace::Id(id.as_str())),
            ResolvedWorkspace::Organization | ResolvedWorkspace::AwaitingAuto => None,
        }
    }
}

#[derive(Debug, Clone)]
struct AdminReading {
    spent_minor: f64,
    at: i64,
    cycle_start: i64,
    workspace_key: Option<String>,
}

#[derive(Debug, Clone)]
struct AdminError {
    kind: String,
    status: Option<u16>,
    message: String,
    at: i64,
}

#[derive(Debug, Clone)]
struct AdminCreditState {
    cycle_start: i64,
    workspace_key: Option<String>,
    reading: Option<AdminReading>,
    error: Option<AdminError>,
    failures: u32,
    next_at: Option<i64>,
}

#[derive(Debug, Default, Clone)]
struct AccountCreditState {
    local: Option<CreditLedger>,
    admin: Option<AdminCreditState>,
}

/// Whether `account` is eligible for prepaid API credit tracking: direct
/// Anthropic API-key accounts with no custom `upstream` only.
#[must_use]
pub(crate) fn credit_eligible(account: &Account) -> bool {
    account.auth_kind() == AuthKind::ApiKey
        && account.provider() == Provider::Anthropic
        && !account.has_custom_upstream()
}

/// In-memory credit ledgers and Admin API report state for all accounts,
/// held behind `Core`'s `State` lock.
#[derive(Debug, Default)]
pub(crate) struct CreditBook {
    accounts: HashMap<AccountId, AccountCreditState>,
}

impl CreditBook {
    /// Restores persisted local ledgers from `state.db`. Malformed rows are
    /// skipped.
    pub(crate) fn restore(&mut self, rows: Vec<(AccountId, u32, Value)>) {
        for (id, version, value) in rows {
            if version != CREDIT_LEDGER_VERSION {
                continue;
            }
            let Some(mut ledger) = CreditLedger::from_value(&value) else {
                continue;
            };
            if !ledger.spent_minor.is_finite()
                || ledger.spent_minor < 0.0
                || ledger.cycle_end <= ledger.cycle_start
            {
                continue;
            }
            ledger.unpriced = sanitize_unpriced_map(ledger.unpriced);
            self.accounts.entry(id).or_default().local = Some(ledger);
        }
    }

    /// Removes all credit state for a deleted account.
    pub(crate) fn forget(&mut self, account: AccountId) {
        self.accounts.remove(&account);
    }

    /// Clears the in-memory admin reading when an account's `admin_key` or
    /// `credit` setting changed or was removed on reload.
    pub(crate) fn clear_admin(&mut self, account: AccountId) {
        if let Some(entry) = self.accounts.get_mut(&account) {
            entry.admin = None;
        }
    }

    /// Books one served reply against `account`'s local ledger and returns the
    /// JSON body to persist.
    pub(crate) fn record_usage(
        &mut self,
        account: AccountId,
        cfg: &CreditConfig,
        model: Option<&str>,
        usage: &Usage,
        now_ms: i64,
    ) -> Option<(u32, Value)> {
        let entry = self.accounts.entry(account).or_default();
        roll_cycle(entry, cfg.anchor_day(), now_ms);
        let ledger = entry.local.as_mut()?;
        ledger.replies = ledger.replies.saturating_add(1);
        ledger.last_at = Some(now_ms);
        let model_name = model.unwrap_or("");
        match price_usage_cents(model_name, usage) {
            Ok(cents) => {
                ledger.spent_minor += cents;
            }
            Err(reason) => {
                ledger.unpriced_replies = ledger.unpriced_replies.saturating_add(1);
                record_unpriced(ledger, model_name, reason);
            }
        }
        Some((CREDIT_LEDGER_VERSION, ledger.to_value()))
    }

    /// Stores the outcome of one Admin API cost-report read. Returns
    /// `(had_error, next_wait_mins)`.
    pub(crate) fn apply_report(
        &mut self,
        account: AccountId,
        cfg: &CreditConfig,
        workspace_key: Option<String>,
        result: Result<f64, CostReportError>,
        cycle_start: i64,
        now_ms: i64,
    ) -> (bool, Option<i64>) {
        let entry = self.accounts.entry(account).or_default();
        let prev = entry.admin.take();
        let had_error = prev.as_ref().is_some_and(|p| p.error.is_some());
        let refresh_ms = cfg.refresh_ms();
        match result {
            Ok(spent_minor) => {
                entry.admin = Some(AdminCreditState {
                    cycle_start,
                    workspace_key: workspace_key.clone(),
                    reading: Some(AdminReading {
                        spent_minor,
                        at: now_ms,
                        cycle_start,
                        workspace_key,
                    }),
                    error: None,
                    failures: 0,
                    next_at: Some(now_ms.saturating_add(refresh_ms)),
                });
                (had_error, None)
            }
            Err(err) => {
                let failures = prev.as_ref().map_or(0, |p| p.failures).saturating_add(1);
                let shift = failures.saturating_sub(1).min(20);
                let wait_ms = refresh_ms
                    .saturating_mul(1_i64 << shift)
                    .min(MAX_CREDIT_BACKOFF_MS);
                let scrubbed =
                    scrub_admin_secret(&err.message, cfg.admin_key().map(ConfigSecret::as_str));
                let safe_msg = safe_clip(&scrubbed, 200);
                let next_at = now_ms.saturating_add(wait_ms);
                entry.admin = Some(AdminCreditState {
                    cycle_start,
                    workspace_key,
                    reading: prev.and_then(|p| p.reading),
                    error: Some(AdminError {
                        kind: err.kind.as_str().to_owned(),
                        status: err.status,
                        message: safe_msg,
                        at: now_ms,
                    }),
                    failures,
                    next_at: Some(next_at),
                });
                (had_error, Some((wait_ms + 30_000) / 60_000))
            }
        }
    }

    /// Whether `account`'s Admin API cost report is due at `now_ms`.
    fn is_due(
        &self,
        account: AccountId,
        cfg: &CreditConfig,
        workspace: &ResolvedWorkspace,
        now_ms: i64,
    ) -> bool {
        if cfg.admin_key().is_none() || *workspace == ResolvedWorkspace::AwaitingAuto {
            return false;
        }
        let Some(admin) = self.accounts.get(&account).and_then(|s| s.admin.as_ref()) else {
            return true;
        };
        let (start, _) = cycle_bounds(cfg.anchor_day(), now_ms);
        if admin.cycle_start != start || admin.workspace_key != workspace.label() {
            return true;
        }
        admin.next_at.is_none_or(|next| now_ms >= next)
    }

    /// Computes the public [`CreditView`] for `account` at `now_ms`.
    #[must_use]
    pub(crate) fn view(
        &self,
        account: AccountId,
        cfg: &CreditConfig,
        identity: Option<&Identity>,
        now_ms: i64,
    ) -> CreditView {
        let (start, end) = cycle_bounds(cfg.anchor_day(), now_ms);
        let state = self.accounts.get(&account);
        let workspace = ResolvedWorkspace::resolve(cfg, identity);
        if cfg.admin_key().is_some() {
            build_admin_view(
                cfg,
                state.and_then(|s| s.admin.as_ref()),
                &workspace,
                start,
                end,
            )
        } else {
            build_local_view(
                cfg,
                state.and_then(|s| s.local.as_ref()),
                &workspace,
                start,
                end,
                now_ms,
            )
        }
    }
}

fn build_admin_view(
    cfg: &CreditConfig,
    admin: Option<&AdminCreditState>,
    workspace: &ResolvedWorkspace,
    start: i64,
    end: i64,
) -> CreditView {
    let want_ws = workspace.label();
    let reading = admin
        .and_then(|a| a.reading.as_ref())
        .filter(|r| r.cycle_start == start && r.workspace_key == want_ws);
    let spent_minor = reading.map(|r| round_cents(r.spent_minor));
    let as_of = reading.map(|r| Time::from_millis(r.at));
    let error = admin
        .and_then(|a| a.error.as_ref())
        .map(|e| CreditErrorView {
            kind: e.kind.clone(),
            status: e.status,
            message: e.message.clone(),
            at: Time::from_millis(e.at),
        });
    let next_refresh_at = admin.and_then(|a| a.next_at).map(Time::from_millis);
    finalize_view(
        cfg,
        CreditSource::Admin,
        spent_minor,
        want_ws,
        start,
        end,
        as_of,
        None,
        None,
        None,
        next_refresh_at,
        None,
        error,
    )
}

fn build_local_view(
    cfg: &CreditConfig,
    local: Option<&CreditLedger>,
    workspace: &ResolvedWorkspace,
    start: i64,
    end: i64,
    now_ms: i64,
) -> CreditView {
    let ledger = local.filter(|l| l.cycle_start == start);
    let spent_minor = Some(round_cents(ledger.map_or(0.0, |l| l.spent_minor)));
    let tracked_since = Some(Time::from_millis(ledger.map_or(now_ms, |l| l.since)));
    let last_reply_at = ledger.and_then(|l| l.last_at).map(Time::from_millis);
    let replies = Some(ledger.map_or(0, |l| l.replies));
    let incomplete = ledger
        .filter(|l| l.unpriced_replies > 0)
        .map(|l| CreditIncomplete {
            replies: l.unpriced_replies,
            models: l
                .unpriced
                .iter()
                .map(|(model, entry)| CreditUnpricedModel {
                    model: model.clone(),
                    replies: entry.replies,
                    reason: entry.reason.clone(),
                })
                .collect(),
        });
    finalize_view(
        cfg,
        CreditSource::Local,
        spent_minor,
        workspace.label(),
        start,
        end,
        Some(Time::from_millis(now_ms)),
        tracked_since,
        last_reply_at,
        replies,
        None,
        incomplete,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_view(
    cfg: &CreditConfig,
    source: CreditSource,
    spent_minor: Option<i64>,
    workspace_id: Option<String>,
    start: i64,
    end: i64,
    as_of: Option<Time>,
    tracked_since: Option<Time>,
    last_reply_at: Option<Time>,
    replies: Option<u64>,
    next_refresh_at: Option<Time>,
    incomplete: Option<CreditIncomplete>,
    error: Option<CreditErrorView>,
) -> CreditView {
    let amount = cfg.amount_minor();
    let remaining_minor = amount
        .zip(spent_minor)
        .map(|(amt, s)| amt.saturating_sub(s).max(0));
    let exceeded_minor = amount
        .zip(spent_minor)
        .map(|(amt, s)| s.saturating_sub(amt).max(0));
    let used_fraction = amount
        .zip(spent_minor)
        .map(|(amt, s)| (s as f64) / (amt as f64));
    let is_local = source == CreditSource::Local;
    CreditView {
        source,
        estimate: is_local,
        upper_bound: is_local && amount.is_some(),
        currency: cfg.currency().to_owned(),
        exponent: 2,
        amount_minor: amount,
        spent_minor,
        remaining_minor,
        exceeded_minor,
        used_fraction,
        workspace_id,
        cycle_start: Time::from_millis(start),
        cycle_end: Time::from_millis(end),
        as_of,
        tracked_since,
        last_reply_at,
        replies,
        next_refresh_at,
        incomplete,
        error,
    }
}

fn round_cents(value: f64) -> i64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let rounded = value.round();
    if rounded >= (i64::MAX as f64) {
        return i64::MAX;
    }
    #[allow(clippy::cast_possible_truncation)]
    (rounded as i64)
}

fn roll_cycle(state: &mut AccountCreditState, anchor_day: u8, now_ms: i64) {
    let (start, end) = cycle_bounds(anchor_day, now_ms);
    if let Some(prev) = &state.local
        && prev.cycle_start == start
        && prev.cycle_end == end
    {
        return;
    }
    let since = state
        .local
        .as_ref()
        .filter(|prev| prev.cycle_end == start)
        .map_or(now_ms, |_| start);
    state.local = Some(CreditLedger {
        cycle_start: start,
        cycle_end: end,
        since,
        spent_minor: 0.0,
        replies: 0,
        unpriced_replies: 0,
        unpriced: BTreeMap::new(),
        last_at: None,
    });
}

fn record_unpriced(ledger: &mut CreditLedger, model: &str, reason: &str) {
    let clean = safe_clip(model, 64);
    let mut key = if clean.is_empty() {
        "(no model)".to_owned()
    } else {
        clean
    };
    if !ledger.unpriced.contains_key(&key) && ledger.unpriced.len() >= MAX_UNPRICED_MODELS {
        key = OTHER_UNPRICED_MODELS.to_owned();
    }
    let entry = ledger.unpriced.entry(key).or_insert_with(|| UnpricedEntry {
        replies: 0,
        reason: reason.to_owned(),
    });
    entry.replies = entry.replies.saturating_add(1);
}

fn sanitize_unpriced_map(raw: BTreeMap<String, UnpricedEntry>) -> BTreeMap<String, UnpricedEntry> {
    raw.into_iter()
        .take(MAX_UNPRICED_MODELS + 1)
        .map(|(k, v)| {
            (
                safe_clip(&k, 64),
                UnpricedEntry {
                    replies: v.replies,
                    reason: safe_clip(&v.reason, 80),
                },
            )
        })
        .collect()
}

fn safe_clip(raw: &str, max: usize) -> String {
    let Some(text) = Text::new(raw) else {
        return String::new();
    };
    let s = text.as_str();
    let mut units = 0_usize;
    let end = s
        .char_indices()
        .find_map(|(idx, ch)| {
            units += ch.len_utf16();
            (units > max).then_some(idx)
        })
        .unwrap_or(s.len());
    s[..end].to_owned()
}

/// Spawns the background Admin API cost-report monitor on `core`'s task tracker.
pub(crate) fn spawn_monitor(core: Core) {
    let tasks = core.inner().tasks.clone();
    let cancel = core.inner().cancel.clone();
    let wake = std::sync::Arc::clone(&core.inner().credit_wake);
    tasks.spawn(async move {
        let mut interval = tokio::time::interval(CREDIT_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = interval.tick() => {}
                () = wake.notified() => {}
            }
            poll_due_accounts(&core).await;
        }
    });
}

struct DueAccount {
    id: AccountId,
    cfg: CreditConfig,
    workspace: ResolvedWorkspace,
    base_origin: Option<String>,
}

/// Polls every due account with `credit.admin_key` (including disabled
/// accounts).
pub(crate) async fn poll_due_accounts(core: &Core) {
    let due = collect_due(core);
    if due.is_empty() {
        return;
    }
    let mut set = tokio::task::JoinSet::new();
    for item in due {
        let c = core.clone();
        set.spawn(async move { poll_one(&c, item).await });
    }
    while set.join_next().await.is_some() {}
}

fn collect_due(core: &Core) -> Vec<DueAccount> {
    core.with(|state, _, now| {
        let now_ms = now.as_millis();
        let base_origin = state
            .file
            .config()
            .testing()
            .and_then(|t| t.cost_report_upstream().or_else(|| t.upstream()))
            .map(ToString::to_string);
        let mut out = Vec::new();
        let candidates: Vec<(AccountId, CreditConfig, ResolvedWorkspace)> = state
            .pool
            .accounts()
            .iter()
            .filter(|acct| credit_eligible(acct))
            .filter_map(|acct| {
                let cfg = state.file.config().account(acct.name()).credit()?.clone();
                cfg.admin_key()?;
                let id = acct.id();
                let identity = state.logins.get(&id).map(|l| l.credential().identity());
                let workspace = ResolvedWorkspace::resolve(&cfg, identity);
                Some((id, cfg, workspace))
            })
            .collect();
        for (id, cfg, workspace) in candidates {
            if !state.credit_in_flight.contains(&id)
                && state.credits.is_due(id, &cfg, &workspace, now_ms)
            {
                state.credit_in_flight.insert(id);
                out.push(DueAccount {
                    id,
                    cfg,
                    workspace,
                    base_origin: base_origin.clone(),
                });
            }
        }
        out
    })
}

async fn poll_one(core: &Core, item: DueAccount) {
    let started_ms = core.now().as_millis();
    let (start_ms, end_ms) = cycle_bounds(item.cfg.anchor_day(), started_ms);
    let admin_key = item.cfg.admin_key().map(ConfigSecret::as_str).unwrap_or("");
    let result = fetch_org_spend(
        core,
        item.id,
        admin_key,
        item.base_origin.as_deref(),
        start_ms,
        end_ms,
        &item.workspace,
    )
    .await;

    let ok = result.is_ok();
    let err_msg = result.as_ref().err().map(|e| e.message.clone());
    let workspace_key = item.workspace.label();
    let applied = core.with(|state, _, now| {
        state.credit_in_flight.remove(&item.id);
        // Verify the account still exists with the same admin_key & workspace scope after await.
        let current_cfg = state
            .pool
            .account(item.id)
            .filter(|a| credit_eligible(a))
            .and_then(|a| state.file.config().account(a.name()).credit().cloned());
        let live_cfg = current_cfg?;
        if live_cfg.admin_key() != item.cfg.admin_key()
            || live_cfg.workspace_id() != item.cfg.workspace_id()
        {
            return None;
        }
        Some(state.credits.apply_report(
            item.id,
            &live_cfg,
            workspace_key,
            result,
            start_ms,
            now.as_millis(),
        ))
    });
    let Some((had_error, wait_mins)) = applied else {
        return;
    };

    if !ok && !had_error {
        tracing::warn!(
            account = %item.id,
            wait_mins = wait_mins.unwrap_or(0),
            detail = err_msg.as_deref().unwrap_or("unknown error"),
            "credit cost report failed"
        );
    } else if ok && had_error {
        tracing::info!(account = %item.id, "credit cost report read again");
    }
}

async fn fetch_org_spend(
    core: &Core,
    account: AccountId,
    admin_key: &str,
    base_origin: Option<&str>,
    start_ms: i64,
    end_ms: i64,
    workspace: &ResolvedWorkspace,
) -> Result<f64, CostReportError> {
    let Some(headers) = cost_report_headers(admin_key) else {
        return Err(CostReportError::new(
            CostReportErrorKind::Parse,
            None,
            "invalid admin key header",
            Some(admin_key),
        ));
    };
    let ws_filter = workspace.filter();
    let mut spent_minor = 0.0_f64;
    let mut page: Option<String> = None;
    let mut seen = HashSet::new();
    for _ in 0..COST_REPORT_MAX_PAGES {
        let Some(uri) =
            cost_report_uri(base_origin, start_ms, page.as_deref(), ws_filter.is_some())
        else {
            return Err(CostReportError::new(
                CostReportErrorKind::Parse,
                None,
                "invalid cost report URL",
                Some(admin_key),
            ));
        };
        let Ok(origin) = Origin::try_from(&uri) else {
            return Err(CostReportError::new(
                CostReportErrorKind::Parse,
                None,
                "invalid cost report origin",
                Some(admin_key),
            ));
        };
        let mut req = Request::new(Chunks::default());
        *req.method_mut() = Method::GET;
        *req.uri_mut() = uri;
        *req.headers_mut() = headers.clone();
        let reply = core
            .net()
            .call_raw(
                Lane::Account(account),
                &origin,
                req,
                CREDIT_FETCH_TIMEOUT,
                COST_REPORT_RESPONSE_LIMIT,
                &core.inner().cancel,
            )
            .await
            .map_err(|err| {
                CostReportError::new(
                    CostReportErrorKind::Network,
                    None,
                    &err.to_string(),
                    Some(admin_key),
                )
            })?;
        let parsed = parse_cost_report_page(
            reply.status().as_u16(),
            reply.body(),
            start_ms,
            Some(end_ms),
            admin_key,
            ws_filter,
        )?;
        spent_minor += parsed.spent_minor;
        match parsed.next_page {
            None => return Ok(spent_minor),
            Some(next) if seen.insert(next.clone()) => page = Some(next),
            Some(_) => {
                return Err(CostReportError::new(
                    CostReportErrorKind::Parse,
                    Some(reply.status().as_u16()),
                    "cost report says has_more without a new next_page",
                    Some(admin_key),
                ));
            }
        }
    }
    Err(CostReportError::new(
        CostReportErrorKind::Parse,
        None,
        &format!("cost report still has_more after {COST_REPORT_MAX_PAGES} pages"),
        Some(admin_key),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_config::Config;
    use tug_providers::{StreamScanner, parse_workspace_id};

    fn parse_credit(toml: &str) -> CreditConfig {
        let cfg: Config = toml.parse().unwrap();
        cfg.account(&tug_domain::AccountName::new("fable").unwrap())
            .credit()
            .cloned()
            .unwrap()
    }

    #[test]
    fn pay_as_you_go_local_tracks_spend_without_cap() {
        let now_ms = tug_providers::utc_date_ms(2026, 12, 3) + 3_600_000;
        let acct = AccountId::from(1);
        let local_cfg = parse_credit("[accounts.fable.credit]\ncurrency = \"USD\"\n");
        let mut book = CreditBook::default();
        let mut scan = StreamScanner::json();
        scan.feed(
            br#"{"type":"message","id":"m1","usage":{"input_tokens":100000,"output_tokens":20000}}"#,
        );
        scan.finish();
        let usage = scan.usage().unwrap();
        // claude-fable-5-2: 100k*$8/M ($0.80) + 20k*$40/M ($0.80) = $1.60 = 160 cents.
        book.record_usage(acct, &local_cfg, Some("claude-fable-5-2"), &usage, now_ms);
        let view = book.view(acct, &local_cfg, None, now_ms);
        assert_eq!(
            (
                local_cfg.amount_minor(),
                local_cfg.anchor_day(),
                view.amount_minor,
                view.spent_minor,
                view.remaining_minor,
                view.exceeded_minor,
                view.used_fraction.is_none(),
                view.estimate,
                view.upper_bound,
            ),
            (None, 1, None, Some(160), None, None, true, true, false)
        );
    }

    #[test]
    fn auto_workspace_waits_for_identity_then_scopes_admin_reads() {
        let now_ms = tug_providers::utc_date_ms(2026, 12, 3) + 3_600_000;
        let acct = AccountId::from(1);
        let mut book = CreditBook::default();
        let admin_cfg = parse_credit(
            "[accounts.fable.credit]\nadmin_key = \"sk-ant-admin-test\"\nworkspace_id = \"auto\"\n",
        );
        let pending_ws = ResolvedWorkspace::resolve(&admin_cfg, None);
        let pending_view = book.view(acct, &admin_cfg, None, now_ms);
        assert_eq!(
            (
                pending_ws.clone(),
                book.is_due(acct, &admin_cfg, &pending_ws, now_ms),
                pending_view.workspace_id.as_deref(),
                pending_view.spent_minor,
            ),
            (ResolvedWorkspace::AwaitingAuto, false, Some("auto"), None)
        );

        let identity = Identity::default().with_workspace_id(parse_workspace_id("wrkspc_fable"));
        let resolved_ws = ResolvedWorkspace::resolve(&admin_cfg, Some(&identity));
        let due = book.is_due(acct, &admin_cfg, &resolved_ws, now_ms);
        let (cycle_start, _) = cycle_bounds(admin_cfg.anchor_day(), now_ms);
        book.apply_report(
            acct,
            &admin_cfg,
            resolved_ws.label(),
            Ok(425.0),
            cycle_start,
            now_ms,
        );
        let admin_view = book.view(acct, &admin_cfg, Some(&identity), now_ms);
        assert_eq!(
            (
                resolved_ws,
                due,
                admin_view.source,
                admin_view.amount_minor,
                admin_view.spent_minor,
                admin_view.remaining_minor,
                admin_view.workspace_id.as_deref(),
            ),
            (
                ResolvedWorkspace::Id("wrkspc_fable".to_owned()),
                true,
                CreditSource::Admin,
                None,
                Some(425),
                None,
                Some("wrkspc_fable"),
            )
        );
    }
}
