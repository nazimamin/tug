//! Banked Claude usage-limit resets and Codex rate-limit reset credits.
//!
//! Grant and credit IDs live strictly inside [`ResetsHub`] in memory and are
//! never persisted to `state.db`, written to `config.toml`, or placed in logs
//! or events. Only the Claude fleet hold timestamp (`claude_reset_hold_until`)
//! persists on the account's quota row so a restart minutes after an uncertain
//! or successful claim cannot double-spend.

mod auto;
mod manual;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::Uri;
use tokio::sync::watch;
use tug_domain::{
    Account, AccountId, AccountName, AutoRedeemStanding, CLAUDE_SUCCESS_HOLD_MS,
    CLAUDE_UNKNOWN_HOLD_MS, CODEX_RETRY_COOLDOWN_MS, CODEX_SUCCESS_COOLDOWN_MS, ClaudeGrantKind,
    ClaudeResetStatus, CodexRedeemPolicy, CodexRedeemRecord, CodexResetCredit, ProbedQuota,
    Provider, RESET_READ_FLOOR_MS, Text, Time, claude_fleet_hold_until, clear_reset_block,
    codex_auto_redeem_standing, codex_recent_redemptions, codex_redeemed_last_24h,
    codex_reset_cohort, codex_weekly_exhausted, note_probed_quota, set_claude_reset_hold,
};
use tug_providers::{
    AccessToken, ClaudeResetClaim, ClaudeResetClaimReply, ClaudeResetStatusReply,
    CodexResetConsume, CodexResetConsumeReply, CodexResetDetails, CodexResetDetailsReply,
    CodexUsageReply, PROBE_TIMEOUT, claude_reset_claim_request, claude_reset_claim_url,
    claude_reset_status_request, claude_reset_status_url, codex_reset_consume_request,
    codex_reset_consume_url, codex_reset_credits_request, codex_reset_credits_url,
    codex_usage_request, read_claude_reset_claim_reply, read_claude_reset_status_reply,
    read_codex_reset_consume_reply, read_codex_reset_details_reply, read_codex_usage_reply,
};

use crate::core::{Core, State};
use crate::event::{Event, EventId};
use crate::login::Login;
use crate::net::Lane;

/// Grant kind reported by the resets views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetGrantKind {
    /// Clears Fable-only weekly quota.
    Fable,
    /// Clears 5-hour session quota.
    Session,
    /// Clears shared weekly / full quota.
    Weekly,
    /// Codex reset credit.
    Codex,
}

impl From<ClaudeGrantKind> for ResetGrantKind {
    fn from(kind: ClaudeGrantKind) -> ResetGrantKind {
        match kind {
            ClaudeGrantKind::Fable => ResetGrantKind::Fable,
            ClaudeGrantKind::Session => ResetGrantKind::Session,
            ClaudeGrantKind::Weekly => ResetGrantKind::Weekly,
        }
    }
}

/// One grant or credit displayed by `GET /v1/resets` or `POST /v1/resets/read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetGrantView {
    /// Upstream grant or credit ID (kept in memory only).
    pub id: String,
    /// Grant kind (`fable`, `session`, `weekly`, `codex`).
    pub kind: ResetGrantKind,
    /// Cleaned display label, if stated.
    pub label: Option<Text>,
    /// Remaining redemptions on this grant.
    pub resets_left: u32,
    /// Original total redemptions, if stated.
    pub resets_total: Option<u32>,
    /// Upstream limit names cleared by this grant.
    pub clears: Vec<String>,
    /// Expiry timestamp, if stated.
    pub ends_at: Option<Time>,
    /// Whether upstream names this as `next_grant_id`.
    pub next: bool,
    /// Hard block preventing manual redemption, if any.
    pub blocked: Option<Text>,
    /// Advisory warnings (never prevent a manual claim).
    pub warnings: Vec<Text>,
}

/// Cached or freshly read reset details for one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountResetDetailsView {
    /// Provider (`Anthropic` or `Codex`).
    pub provider: Provider,
    /// Safe error from the latest read, if any (grants may still hold cached data).
    pub error: Option<Text>,
    /// Timestamp of the last successful upstream read.
    pub seen_at: Option<Time>,
    /// True when the latest read failed and `grants` come from an older read.
    pub stale: bool,
    /// Upstream `Retry-After` timestamp, if any.
    pub retry_at: Option<Time>,
    /// Ineligibility reason reported by upstream, if any.
    pub ineligible_reason: Option<Text>,
    /// Whether upstream reports the account at a limit.
    pub at_limit: Option<bool>,
    /// Exhausted limit names.
    pub exhausted: Vec<String>,
    /// Upstream reset cooldown deadline, if any.
    pub cooldown_until: Option<Time>,
    /// Weekly reset timestamp reported alongside reset details.
    pub weekly_resets_at: Option<Time>,
    /// Active fleet hold deadline, if any.
    pub fleet_hold_until: Option<Time>,
    /// Available and historical grants or credits.
    pub grants: Vec<ResetGrantView>,
}

/// Per-account entry returned by `GET /v1/resets`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountResetsView {
    /// Account ID.
    pub account: AccountId,
    /// Account name.
    pub name: AccountName,
    /// Account provider.
    pub provider: Provider,
    /// Cached reset details, or `None` if never read in this server run.
    pub details: Option<AccountResetDetailsView>,
    /// Earliest time the next manual read is allowed, or `None` if readable now.
    pub readable_at: Option<Time>,
    /// Codex automatic redemption standing (present for Codex accounts when
    /// `pool.auto_redeem_resets` is true).
    pub standing: Option<AutoRedeemStanding>,
}

/// Fleet snapshot returned by `GET /v1/resets` (strictly read-only, zero
/// network calls).
#[derive(Debug, Clone, PartialEq)]
pub struct ResetsSnapshotView {
    /// Whether automatic dry-pool reset redemption is enabled.
    pub auto_redeem_resets: bool,
    /// Active Codex auto-redeem strategy knobs.
    pub codex_policy: CodexRedeemPolicy,
    /// Automatic Codex redemptions completed in the rolling last 24 hours.
    pub codex_redeemed_last_24h: u32,
    /// Active Claude fleet hold deadline across memory + persisted accounts.
    pub claude_fleet_hold_until: Option<Time>,
    /// Active Codex fleet hold deadline.
    pub codex_fleet_hold_until: Option<Time>,
    /// Reset-eligible OAuth accounts in pool order.
    pub accounts: Vec<AccountResetsView>,
}

/// Reply from `POST /v1/resets/read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetReadOutcome {
    /// Account ID.
    pub account: AccountId,
    /// Account name.
    pub name: AccountName,
    /// Whether an upstream read actually went out (`false` when served from
    /// cache under the 2-minute floor or `Retry-After`).
    pub read: bool,
    /// Latest details (fresh or cached).
    pub details: Option<AccountResetDetailsView>,
    /// Earliest time another read will be sent, if currently rate-floored.
    pub readable_at: Option<Time>,
}

/// Classification of a manual redemption outcome for API status mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RedeemOutcomeKind {
    /// Claim succeeded (`200 OK`).
    Redeemed,
    /// Refused because an active fleet hold exists and `force` was false (`409`).
    Held,
    /// Refused locally or declined upstream with a clear JSON verdict (`409`).
    Declined,
    /// Transport error or non-2xx: verdict unread, credit may be spent (`502`).
    Uncertain,
}

/// Reply from `POST /v1/resets/redeem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualRedeemOutcome {
    /// Account ID.
    pub account: AccountId,
    /// Account name.
    pub name: AccountName,
    /// Provider.
    pub provider: Provider,
    /// Outcome classification.
    pub status: RedeemOutcomeKind,
    /// True when the reset landed (`result == "reset"` / `"already_used"` / `"already_redeemed"`).
    pub redeemed: bool,
    /// True when no JSON verdict was read and the fleet hold was armed.
    pub uncertain: bool,
    /// Safe one-line summary for logs and CLI output.
    pub message: Text,
    /// Raw upstream verdict string, if received.
    pub result: Option<Text>,
    /// Remaining resets reported by Claude, if stated.
    pub resets_left: Option<u32>,
    /// Limit names cleared by Claude.
    pub cleared: Vec<String>,
    /// Windows reset reported by Codex, if stated.
    pub windows_reset: Option<u32>,
}

/// Outcome of an internal dry-pool automatic redemption attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutoRedeemOutcome {
    /// A grant/credit was redeemed.
    pub(crate) redeemed: bool,
    /// A fresh quota read showed an account can already serve without spending.
    pub(crate) available: bool,
    /// An irreversible claim got no verdict and armed the fleet hold.
    pub(crate) uncertain: bool,
    /// Account this positive outcome applies to, when applicable.
    pub(crate) account: Option<AccountId>,
}

impl AutoRedeemOutcome {
    pub(crate) fn none() -> AutoRedeemOutcome {
        AutoRedeemOutcome {
            redeemed: false,
            available: false,
            uncertain: false,
            account: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedResetReading {
    pub(crate) claude: Option<ClaudeResetStatus>,
    pub(crate) codex: Option<Vec<CodexResetCredit>>,
    pub(crate) read_at: Time,
    pub(crate) seen_at: Option<Time>,
    pub(crate) error: Option<Text>,
    pub(crate) retry_at: Option<Time>,
}

#[derive(Debug, Default)]
pub(crate) struct ClaudeAccountState {
    pub(crate) cooldown_until: Option<Time>,
    pub(crate) declined: HashMap<String, Time>,
    pub(crate) request_ids: HashMap<String, String>,
}

#[derive(Debug, Default)]
pub(crate) struct CodexAccountState {
    pub(crate) cooldown_until: Option<Time>,
    pub(crate) credits: Option<(Vec<CodexResetCredit>, Time)>,
    pub(crate) redeem_request_id: Option<String>,
    pub(crate) request_ids: HashMap<String, String>,
    pub(crate) cohorts: HashMap<String, Option<i64>>,
}

#[derive(Default)]
pub(crate) struct ResetsState {
    pub(crate) readings: HashMap<AccountId, CachedResetReading>,
    pub(crate) claude_accounts: HashMap<AccountId, ClaudeAccountState>,
    pub(crate) claude_fleet_hold: Option<Time>,
    pub(crate) claude_fleet_hold_started_at: Option<Time>,
    pub(crate) codex_accounts: HashMap<AccountId, CodexAccountState>,
    pub(crate) codex_fleet_hold: Option<Time>,
    pub(crate) codex_fleet_hold_started_at: Option<Time>,
    pub(crate) codex_ledger: Vec<CodexRedeemRecord>,
    pub(crate) manual_in_flight: bool,
    pub(crate) pending_reads: HashMap<AccountId, watch::Receiver<bool>>,
    pub(crate) auto_claude_in_flight: Option<(String, watch::Receiver<Option<AutoRedeemOutcome>>)>,
    pub(crate) auto_codex_in_flight: Option<watch::Receiver<Option<AutoRedeemOutcome>>>,
}

/// In-memory coordinator for Claude banked resets and Codex reset credits.
#[derive(Default)]
pub(crate) struct ResetsHub {
    state: Mutex<ResetsState>,
}

impl ResetsHub {
    pub(crate) fn lock(&self) -> MutexGuard<'_, ResetsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn forget(&self, account: AccountId) {
        let mut guard = self.lock();
        guard.readings.remove(&account);
        guard.claude_accounts.remove(&account);
        guard.codex_accounts.remove(&account);
        guard.pending_reads.remove(&account);
    }
}

/// Extracts `scheme://authority` from `uri` so reset endpoints share the same
/// host/port as the configured usage probe (in tests and in production).
pub(crate) fn origin_of_uri(uri: &Uri) -> Uri {
    let mut parts = http::uri::Parts::default();
    parts.scheme = uri.scheme().cloned();
    parts.authority = uri.authority().cloned();
    parts.path_and_query = Some(http::uri::PathAndQuery::from_static("/"));
    Uri::from_parts(parts).unwrap_or_else(|_| uri.clone())
}

/// Generates a random RFC-4122 UUID v4 string via `getrandom`.
pub(crate) fn uuid_v4() -> String {
    let mut bytes = [0_u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (idx, byte) in bytes.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn safe_text(raw: &str) -> Text {
    if let Some(t) = Text::new(raw) {
        return t;
    }
    // Only non-empty ASCII fails `Text::new` if empty or all-control; fall back
    // to a clean fixed label.
    for fallback in ["reset error", "error"] {
        if let Some(t) = Text::new(fallback) {
            return t;
        }
    }
    unreachable_fallback()
}

fn unreachable_fallback() -> Text {
    // Non-empty printable ASCII always yields `Some`; loop avoids `panic!`.
    loop {
        if let Some(t) = Text::new("error") {
            return t;
        }
        std::hint::spin_loop();
    }
}

pub(crate) fn account_block(
    account: &Account,
    login: Option<&Login>,
    long_lived: bool,
) -> Option<&'static str> {
    if !account.is_subscription() {
        return Some("API-key accounts do not have usage-limit resets");
    }
    if long_lived {
        return Some("long-lived tokens are inference-only and cannot read or redeem resets");
    }
    if account.disabled() {
        return Some("account is disabled");
    }
    let Some(login) = login else {
        return Some("no credential on file");
    };
    match account.provider() {
        Provider::Anthropic => {
            if login.credential().identity().org().is_none() {
                return Some("missing Claude organization id");
            }
        }
        Provider::Codex => {
            if login.credential().identity().codex_account_id().is_none() {
                return Some("missing Codex account id");
            }
        }
    }
    None
}

pub(crate) fn readable_at(reading: Option<&CachedResetReading>, now: Time) -> Option<Time> {
    let reading = reading?;
    let floor = reading.read_at + Duration::from_millis(RESET_READ_FLOOR_MS.cast_unsigned());
    let until = match reading.retry_at {
        Some(retry) if retry > floor => retry,
        _ => floor,
    };
    (until > now).then_some(until)
}

pub(crate) fn hold_warning(started_at: Option<Time>, until: Option<Time>, now: Time) -> Vec<Text> {
    let Some(until) = until.filter(|&u| u > now) else {
        return Vec::new();
    };
    let line = match started_at {
        None => {
            let mins = ((until.as_millis() - now.as_millis()).max(0) + 59_999) / 60_000;
            format!("a reset landed or may have landed; hold {mins} min left")
        }
        Some(since) => {
            let mins = ((now.as_millis() - since.as_millis()).max(0)) / 60_000;
            format!("a reset landed or may have landed {mins} min ago")
        }
    };
    Text::new(&line).into_iter().collect()
}

pub(crate) fn build_details(
    account: &Account,
    login: Option<&Login>,
    long_lived: bool,
    reading: &CachedResetReading,
    fleet_hold_until: Option<Time>,
    fleet_hold_started_at: Option<Time>,
    now: Time,
) -> AccountResetDetailsView {
    let blocked = account_block(account, login, long_lived);
    let held = hold_warning(fleet_hold_started_at, fleet_hold_until, now);
    let stale = reading.error.is_some() && reading.seen_at.is_some();
    match account.provider() {
        Provider::Anthropic => {
            build_claude_details(reading, blocked, &held, fleet_hold_until, stale, now)
        }
        Provider::Codex => build_codex_details(
            account,
            reading,
            blocked,
            &held,
            fleet_hold_until,
            stale,
            now,
        ),
    }
}

fn build_claude_details(
    reading: &CachedResetReading,
    blocked: Option<&'static str>,
    held: &[Text],
    fleet_hold_until: Option<Time>,
    stale: bool,
    now: Time,
) -> AccountResetDetailsView {
    let Some(status) = reading.claude.as_ref() else {
        return AccountResetDetailsView {
            provider: Provider::Anthropic,
            error: reading
                .error
                .clone()
                .or_else(|| Text::new("could not read reset status")),
            seen_at: reading.seen_at,
            stale,
            retry_at: reading.retry_at,
            ineligible_reason: None,
            at_limit: None,
            exhausted: Vec::new(),
            cooldown_until: None,
            weekly_resets_at: None,
            fleet_hold_until,
            grants: Vec::new(),
        };
    };
    let grants = status
        .grants
        .iter()
        .map(|g| claude_grant_view(status, g, blocked, held, now))
        .collect();
    AccountResetDetailsView {
        provider: Provider::Anthropic,
        error: reading.error.clone(),
        seen_at: reading.seen_at,
        stale,
        retry_at: reading.retry_at,
        ineligible_reason: (!status.eligible)
            .then(|| status.ineligible_reason.clone())
            .flatten(),
        at_limit: Some(status.at_limit),
        exhausted: status.exhausted.clone(),
        cooldown_until: status.cooldown_until,
        weekly_resets_at: status.weekly_resets_at,
        fleet_hold_until,
        grants,
    }
}

fn claude_grant_view(
    status: &ClaudeResetStatus,
    grant: &tug_domain::ClaudeResetGrant,
    account_blocked: Option<&'static str>,
    held: &[Text],
    now: Time,
) -> ResetGrantView {
    let mut warnings = held.to_vec();
    if !status.at_limit
        && grant.use_requires_limit != Some(false)
        && let Some(w) = Text::new(
            "not at a usage limit — upstream may still accept, and the reset is then spent",
        )
    {
        warnings.push(w);
    }
    if !status.exhausted.iter().any(|l| l.starts_with("seven_day"))
        && let Some(w) = Text::new("no weekly limit is exhausted")
    {
        warnings.push(w);
    }
    let uncovered: Vec<&str> = status
        .exhausted
        .iter()
        .filter(|l| !grant.clears.iter().any(|c| c == *l))
        .map(String::as_str)
        .collect();
    if !uncovered.is_empty()
        && let Some(w) = Text::new(&format!("does not clear {}", uncovered.join(", ")))
    {
        warnings.push(w);
    }
    if status.cooldown_until.is_some_and(|c| c > now)
        && let Some(w) = Text::new("upstream reports a reset cooldown")
    {
        warnings.push(w);
    }
    let blocked = account_blocked
        .map(safe_text)
        .or_else(|| claude_grant_block(status, grant, now).map(|s| safe_text(&s)));
    ResetGrantView {
        id: grant.id.clone(),
        kind: ResetGrantKind::from(grant.kind()),
        label: grant.label.clone(),
        resets_left: grant.resets_left,
        resets_total: grant.resets_total,
        clears: grant.clears.clone(),
        ends_at: grant.ends_at,
        next: status.next_grant_id.as_deref() == Some(grant.id.as_str()),
        blocked,
        warnings,
    }
}

fn claude_grant_block(
    status: &ClaudeResetStatus,
    grant: &tug_domain::ClaudeResetGrant,
    now: Time,
) -> Option<String> {
    if !status.eligible {
        return Some(match &status.ineligible_reason {
            Some(r) => format!("not eligible for resets ({r})"),
            None => "not eligible for resets".to_owned(),
        });
    }
    if grant.resets_left < 1 {
        return Some("no resets left".to_owned());
    }
    if grant.paused {
        return Some("reset is paused".to_owned());
    }
    if !grant.usable_now {
        return Some(match &grant.unavailable_reason {
            Some(r) => format!("reset is not usable now ({r})"),
            None => "reset is not usable now".to_owned(),
        });
    }
    if grant.ends_at.is_some_and(|e| e <= now) {
        return Some("reset has expired".to_owned());
    }
    None
}

fn build_codex_details(
    account: &Account,
    reading: &CachedResetReading,
    account_blocked: Option<&'static str>,
    held: &[Text],
    fleet_hold_until: Option<Time>,
    stale: bool,
    now: Time,
) -> AccountResetDetailsView {
    let Some(credits) = reading.codex.as_ref() else {
        return AccountResetDetailsView {
            provider: Provider::Codex,
            error: reading
                .error
                .clone()
                .or_else(|| Text::new("could not read reset credits")),
            seen_at: reading.seen_at,
            stale,
            retry_at: reading.retry_at,
            ineligible_reason: None,
            at_limit: None,
            exhausted: Vec::new(),
            cooldown_until: None,
            weekly_resets_at: None,
            fleet_hold_until,
            grants: Vec::new(),
        };
    };
    let spent = codex_weekly_exhausted(account, now);
    let grants = credits
        .iter()
        .map(|c| codex_credit_view(c, spent, account_blocked, held, now))
        .collect();
    AccountResetDetailsView {
        provider: Provider::Codex,
        error: reading.error.clone(),
        seen_at: reading.seen_at,
        stale,
        retry_at: reading.retry_at,
        ineligible_reason: None,
        at_limit: Some(spent),
        exhausted: if spent {
            vec!["weekly".to_owned()]
        } else {
            Vec::new()
        },
        cooldown_until: None,
        weekly_resets_at: account.quota().weekly().resets_at(),
        fleet_hold_until,
        grants,
    }
}

fn codex_credit_view(
    credit: &CodexResetCredit,
    spent: bool,
    account_blocked: Option<&'static str>,
    held: &[Text],
    now: Time,
) -> ResetGrantView {
    let mut warnings = Vec::new();
    if !spent && let Some(w) = Text::new("weekly window is not exhausted") {
        warnings.push(w);
    }
    warnings.extend(held.iter().cloned());
    let blocked = account_blocked.map(safe_text).or_else(|| {
        if credit.status.as_deref() != Some("available") {
            let st = credit.status.as_deref().unwrap_or("unavailable");
            Some(safe_text(&format!("credit is {st}")))
        } else if !credit.supported_by_plan {
            Some(safe_text("not supported by this plan"))
        } else if credit.expires_at.is_some_and(|e| e <= now) {
            Some(safe_text("credit has expired"))
        } else {
            None
        }
    });
    ResetGrantView {
        id: credit.id.clone(),
        kind: ResetGrantKind::Codex,
        label: credit.title.clone(),
        resets_left: u32::from(credit.status.as_deref() == Some("available")),
        resets_total: None,
        clears: Vec::new(),
        ends_at: credit.expires_at,
        next: false,
        blocked,
        warnings,
    }
}

impl Core {
    /// Returns cached reset readings, holds, and Codex auto-redeem standing
    /// without making any network request.
    #[must_use]
    pub fn resets_snapshot(&self) -> (ResetsSnapshotView, EventId) {
        let (
            auto_redeem_resets,
            codex_policy,
            claude_mem_hold,
            claude_hold_started,
            codex_hold,
            codex_hold_started,
            ledger,
            readings,
        ) = {
            let resets = self.inner().resets.lock();
            (
                false,
                CodexRedeemPolicy::default(),
                resets.claude_fleet_hold,
                resets.claude_fleet_hold_started_at,
                resets.codex_fleet_hold,
                resets.codex_fleet_hold_started_at,
                resets.codex_ledger.clone(),
                resets.readings.clone(),
            )
        };
        let _ = (auto_redeem_resets, codex_policy);
        self.read(|state, now| {
            let auto_on = state.pool.settings().auto_redeem_resets();
            let policy = state.pool.settings().codex_redeem_policy();
            let claude_hold = claude_fleet_hold_until(&state.pool, claude_mem_hold, now);
            let codex_hold_active = codex_hold.filter(|&t| t > now);
            let accounts = state
                .pool
                .accounts()
                .iter()
                .filter(|acct| acct.is_subscription() && !state.is_long_lived(acct.id()))
                .map(|acct| {
                    let id = acct.id();
                    let login = state.logins.get(&id);
                    let long_lived = state.is_long_lived(id);
                    let reading = readings.get(&id);
                    let (hold_until, hold_started) = match acct.provider() {
                        Provider::Anthropic => (claude_hold, claude_hold_started),
                        Provider::Codex => (codex_hold_active, codex_hold_started),
                    };
                    let details = reading.map(|r| {
                        build_details(acct, login, long_lived, r, hold_until, hold_started, now)
                    });
                    let standing = codex_auto_redeem_standing(&state.pool, acct, &ledger, now);
                    AccountResetsView {
                        account: id,
                        name: acct.name().clone(),
                        provider: acct.provider(),
                        details,
                        readable_at: readable_at(reading, now),
                        standing,
                    }
                })
                .collect();
            ResetsSnapshotView {
                auto_redeem_resets: auto_on,
                codex_policy: policy,
                codex_redeemed_last_24h: codex_redeemed_last_24h(&ledger, now),
                claude_fleet_hold_until: claude_hold,
                codex_fleet_hold_until: codex_hold_active,
                accounts,
            }
        })
    }

    pub(crate) fn claude_hold_until(&self, now: Time) -> Option<Time> {
        let mem = self.inner().resets.lock().claude_fleet_hold;
        self.with(|state, _, _| claude_fleet_hold_until(&state.pool, mem, now))
    }

    pub(crate) fn codex_hold_until(&self, now: Time) -> Option<Time> {
        self.inner()
            .resets
            .lock()
            .codex_fleet_hold
            .filter(|&t| t > now)
    }

    /// Reads Claude banked reset status and caches the reading in memory.
    pub(crate) async fn fetch_claude_status(
        &self,
        account: AccountId,
        access: &AccessToken,
        timeout: Duration,
    ) -> ClaudeStatusFetchResult {
        let url = claude_reset_status_url(&self.inner().claude_reset_base);
        let req = claude_reset_status_request(access, &url);
        let now = self.now();
        let reply = self
            .inner()
            .net
            .call(Lane::Account(account), req, timeout)
            .await;
        let out = match reply {
            Ok(resp) => {
                match read_claude_reset_status_reply(
                    resp.status(),
                    resp.headers(),
                    resp.body(),
                    now,
                ) {
                    ClaudeResetStatusReply::Ok { status, usage } => Ok((status, usage)),
                    ClaudeResetStatusReply::Refused {
                        status,
                        detail,
                        retry_after,
                    } => {
                        let msg = detail
                            .unwrap_or_else(|| safe_text(&format!("HTTP {}", status.as_u16())));
                        Err((msg, retry_after.map(|d| now + d)))
                    }
                }
            }
            Err(err) => Err((
                safe_text(&format!("reset status failed: {}", err.cause())),
                None,
            )),
        };
        let at = self.now();
        self.remember_claude_reading(account, &out, at);
        out
    }

    fn remember_claude_reading(
        &self,
        account: AccountId,
        result: &ClaudeStatusFetchResult,
        now: Time,
    ) {
        let mut resets = self.inner().resets.lock();
        let prev = resets.readings.get(&account).cloned();
        let entry = match result {
            Ok((status, _)) => CachedResetReading {
                claude: status.clone(),
                codex: None,
                read_at: now,
                seen_at: Some(now),
                error: None,
                retry_at: None,
            },
            Err((err, retry_at)) => CachedResetReading {
                claude: prev.as_ref().and_then(|p| p.claude.clone()),
                codex: None,
                read_at: now,
                seen_at: prev.as_ref().and_then(|p| p.seen_at),
                error: Some(err.clone()),
                retry_at: *retry_at,
            },
        };
        resets.readings.insert(account, entry);
    }

    /// Reads Codex reset credit detail rows and remembers the reading in
    /// memory.
    pub(crate) async fn fetch_codex_details(
        &self,
        account: AccountId,
        access: &AccessToken,
        codex_account_id: &str,
        timeout: Duration,
    ) -> Result<CodexResetDetails, (Text, Option<Time>)> {
        let url = codex_reset_credits_url(&self.inner().codex_reset_base);
        let Some(req) = codex_reset_credits_request(access, codex_account_id, &url) else {
            return Err((safe_text("invalid Codex account id"), None));
        };
        let now = self.now();
        let reply = self
            .inner()
            .net
            .call(Lane::Account(account), req, timeout)
            .await;
        let out = match reply {
            Ok(resp) => {
                match read_codex_reset_details_reply(
                    resp.status(),
                    resp.headers(),
                    resp.body(),
                    now,
                ) {
                    CodexResetDetailsReply::Ok(details) => Ok(details),
                    CodexResetDetailsReply::Refused {
                        status,
                        detail,
                        retry_after,
                    } => {
                        let msg = detail
                            .unwrap_or_else(|| safe_text(&format!("HTTP {}", status.as_u16())));
                        Err((msg, retry_after.map(|d| now + d)))
                    }
                }
            }
            Err(err) => Err((
                safe_text(&format!("reset credits failed: {}", err.cause())),
                None,
            )),
        };
        let at = self.now();
        self.remember_codex_reading(account, &out, at);
        out
    }

    fn remember_codex_reading(
        &self,
        account: AccountId,
        result: &Result<CodexResetDetails, (Text, Option<Time>)>,
        now: Time,
    ) {
        let mut resets = self.inner().resets.lock();
        let prev = resets.readings.get(&account).cloned();
        let entry = match result {
            Ok(details) => CachedResetReading {
                claude: None,
                codex: Some(details.credits.clone()),
                read_at: now,
                seen_at: Some(now),
                error: None,
                retry_at: None,
            },
            Err((err, retry_at)) => CachedResetReading {
                claude: None,
                codex: prev.as_ref().and_then(|p| p.codex.clone()),
                read_at: now,
                seen_at: prev.as_ref().and_then(|p| p.seen_at),
                error: Some(err.clone()),
                retry_at: *retry_at,
            },
        };
        resets.readings.insert(account, entry);
    }

    pub(crate) fn apply_probed_usage(&self, account: AccountId, probed: ProbedQuota) {
        self.with(|state, changed, now| {
            let outcome = note_probed_quota(&mut state.pool, account, &probed, now);
            changed.absorb(outcome.changes);
            state.observe_weekly(changed, account, &outcome.observations, now);
        });
    }

    /// Executes the irreversible Claude claim POST, managing idempotency keys,
    /// persisted fleet holds, block clearing, and post-claim quota re-read.
    pub(crate) async fn execute_claude_claim(
        &self,
        account: AccountId,
        grant_id: &str,
        access: &AccessToken,
        org_uuid: &tug_providers::OrgUuid,
        manual: bool,
        deadline: Time,
    ) -> ClaimOutcome {
        let now = self.now();
        let request_id = {
            let mut resets = self.inner().resets.lock();
            let st = resets.claude_accounts.entry(account).or_default();
            st.request_ids
                .entry(grant_id.to_owned())
                .or_insert_with(uuid_v4)
                .clone()
        };
        let Some(url) = claude_reset_claim_url(&self.inner().claude_reset_base, org_uuid) else {
            return ClaimOutcome::declined("malformed Claude reset claim URL");
        };
        let Some(req) = claude_reset_claim_request(access, grant_id, &request_id, &url) else {
            return ClaimOutcome::declined("malformed grant or request id");
        };
        let timeout = remaining_timeout(deadline, self.now());
        tracing::info!(%account, manual, "redeeming a banked Claude reset");
        let reply = self
            .inner()
            .net
            .call(Lane::Account(account), req, timeout)
            .await;
        match reply {
            Ok(resp) => match read_claude_reset_claim_reply(resp.status(), resp.body()) {
                ClaudeResetClaimReply::Ok(claim) => {
                    self.settle_claude_claim_verdict(
                        account, grant_id, claim, access, manual, deadline,
                    )
                    .await
                }
                ClaudeResetClaimReply::Refused { status, detail } => {
                    let msg = detail
                        .map(|t| t.as_str().to_owned())
                        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
                    self.settle_claude_claim_uncertain(account, now, &msg)
                }
            },
            Err(err) => {
                self.settle_claude_claim_uncertain(account, now, &format!("{}", err.cause()))
            }
        }
    }

    fn settle_claude_claim_uncertain(
        &self,
        account: AccountId,
        now: Time,
        detail: &str,
    ) -> ClaimOutcome {
        let hold_until = now + Duration::from_millis(CLAUDE_UNKNOWN_HOLD_MS.cast_unsigned());
        {
            let mut resets = self.inner().resets.lock();
            let r = &mut *resets;
            r.claude_accounts.entry(account).or_default().cooldown_until = Some(hold_until);
            arm_fleet_hold(
                &mut r.claude_fleet_hold,
                &mut r.claude_fleet_hold_started_at,
                hold_until,
                now,
            );
        }
        self.with(|state, changed, _| {
            changed.absorb(set_claude_reset_hold(&mut state.pool, account, hold_until));
        });
        tracing::warn!(%account, detail, "Claude reset claim got no verdict; fleet holds off");
        ClaimOutcome {
            status: RedeemOutcomeKind::Uncertain,
            reason: format!("reset request failed ({detail}); it may still have gone through"),
            result: None,
            resets_left: None,
            cleared: Vec::new(),
            windows_reset: None,
        }
    }

    async fn settle_claude_claim_verdict(
        &self,
        account: AccountId,
        grant_id: &str,
        claim: ClaudeResetClaim,
        access: &AccessToken,
        manual: bool,
        deadline: Time,
    ) -> ClaimOutcome {
        let now = self.now();
        let verdict = claim.result.as_ref().map(Text::as_str);
        if matches!(verdict, Some("reset" | "already_used")) {
            let hold_until = now + Duration::from_millis(CLAUDE_SUCCESS_HOLD_MS.cast_unsigned());
            {
                let mut resets = self.inner().resets.lock();
                let r = &mut *resets;
                let st = r.claude_accounts.entry(account).or_default();
                st.request_ids.remove(grant_id);
                st.cooldown_until = Some(hold_until);
                arm_fleet_hold(
                    &mut r.claude_fleet_hold,
                    &mut r.claude_fleet_hold_started_at,
                    hold_until,
                    now,
                );
            }
            self.with(|state, changed, _| {
                changed.absorb(set_claude_reset_hold(&mut state.pool, account, hold_until));
                changed.absorb(clear_reset_block(&mut state.pool, account));
                changed.event(Event::ResetRedeemed {
                    account,
                    provider: Provider::Anthropic,
                    manual,
                });
            });
            let left = remaining_timeout(deadline, self.now());
            if let Ok((_, usage)) = self.fetch_claude_status(account, access, left).await {
                self.apply_probed_usage(account, ProbedQuota::Anthropic(*usage));
            }
            return ClaimOutcome {
                status: RedeemOutcomeKind::Redeemed,
                reason: if manual {
                    "manual redeem".to_owned()
                } else {
                    "no Claude account could serve the request".to_owned()
                },
                result: claim.result,
                resets_left: claim.resets_left,
                cleared: claim.cleared,
                windows_reset: None,
            };
        }
        let cooldown = if verdict == Some("cooldown") {
            claim.cooldown_until.unwrap_or_else(|| {
                now + Duration::from_millis(tug_domain::CLAUDE_DECLINED_COOLDOWN_MS.cast_unsigned())
            })
        } else {
            now + Duration::from_millis(tug_domain::CLAUDE_DECLINED_COOLDOWN_MS.cast_unsigned())
        };
        {
            let mut resets = self.inner().resets.lock();
            let st = resets.claude_accounts.entry(account).or_default();
            st.request_ids.remove(grant_id);
            st.cooldown_until = Some(cooldown);
        }
        let verdict_label = verdict.unwrap_or("no result");
        let suffix = claim
            .reason
            .as_ref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default();
        ClaimOutcome {
            status: RedeemOutcomeKind::Declined,
            reason: format!("upstream declined ({verdict_label}{suffix})"),
            result: claim.result,
            resets_left: claim.resets_left,
            cleared: claim.cleared,
            windows_reset: None,
        }
    }

    /// Executes the irreversible Codex consume POST.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_codex_consume(
        &self,
        account: AccountId,
        credit_id: Option<&str>,
        access: &AccessToken,
        codex_account_id: &str,
        manual: bool,
        reason: &str,
        deadline: Time,
    ) -> ClaimOutcome {
        let now = self.now();
        let cohort_before =
            self.with(|state, _, _| state.pool.account(account).and_then(codex_reset_cohort));
        let key = credit_id.unwrap_or("").to_owned();
        let redeem_request_id = {
            let mut resets = self.inner().resets.lock();
            let st = resets.codex_accounts.entry(account).or_default();
            let id = if manual {
                st.request_ids.get(&key).cloned().unwrap_or_else(uuid_v4)
            } else {
                st.redeem_request_id
                    .clone()
                    .or_else(|| st.request_ids.get(&key).cloned())
                    .unwrap_or_else(uuid_v4)
            };
            if !manual {
                st.redeem_request_id = Some(id.clone());
            }
            st.request_ids.insert(key, id.clone());
            st.cohorts.entry(id.clone()).or_insert(cohort_before);
            id
        };
        let url = codex_reset_consume_url(&self.inner().codex_reset_base);
        let Some(req) = codex_reset_consume_request(
            access,
            codex_account_id,
            credit_id,
            &redeem_request_id,
            &url,
        ) else {
            return ClaimOutcome::declined("invalid Codex consume parameters");
        };
        let timeout = remaining_timeout(deadline, self.now());
        tracing::info!(%account, manual, "redeeming a Codex rate-limit reset credit");
        let reply = self
            .inner()
            .net
            .call(Lane::Account(account), req, timeout)
            .await;
        match reply {
            Ok(resp) => match read_codex_reset_consume_reply(resp.status(), resp.body()) {
                CodexResetConsumeReply::Ok(consume) => {
                    self.settle_codex_consume_verdict(
                        account,
                        &redeem_request_id,
                        consume,
                        access,
                        codex_account_id,
                        manual,
                        reason,
                        deadline,
                    )
                    .await
                }
                CodexResetConsumeReply::Refused { status, detail } => {
                    let msg = detail
                        .map(|t| t.as_str().to_owned())
                        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
                    self.settle_codex_consume_uncertain(account, now, &msg)
                }
            },
            Err(err) => {
                self.settle_codex_consume_uncertain(account, now, &format!("{}", err.cause()))
            }
        }
    }

    fn settle_codex_consume_uncertain(
        &self,
        account: AccountId,
        now: Time,
        detail: &str,
    ) -> ClaimOutcome {
        let hold_until = now + Duration::from_millis(CODEX_RETRY_COOLDOWN_MS.cast_unsigned());
        {
            let mut resets = self.inner().resets.lock();
            let r = &mut *resets;
            r.codex_accounts.entry(account).or_default().cooldown_until = Some(hold_until);
            arm_fleet_hold(
                &mut r.codex_fleet_hold,
                &mut r.codex_fleet_hold_started_at,
                hold_until,
                now,
            );
        }
        tracing::warn!(%account, detail, "Codex reset consume got no verdict; fleet holds off");
        ClaimOutcome {
            status: RedeemOutcomeKind::Uncertain,
            reason: format!("redeem failed ({detail}); it may still have been spent"),
            result: None,
            resets_left: None,
            cleared: Vec::new(),
            windows_reset: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn settle_codex_consume_verdict(
        &self,
        account: AccountId,
        redeem_request_id: &str,
        consume: CodexResetConsume,
        access: &AccessToken,
        codex_account_id: &str,
        manual: bool,
        reason: &str,
        deadline: Time,
    ) -> ClaimOutcome {
        let now = self.now();
        let cohort = {
            let mut resets = self.inner().resets.lock();
            let st = resets.codex_accounts.entry(account).or_default();
            st.request_ids.retain(|_, v| v != redeem_request_id);
            if st.redeem_request_id.as_deref() == Some(redeem_request_id) {
                st.redeem_request_id = None;
            }
            st.credits = None;
            st.cohorts.remove(redeem_request_id).flatten()
        };
        let code = consume.code.as_ref().map(Text::as_str);
        if matches!(code, Some("reset" | "already_redeemed")) {
            let hold_until = now + Duration::from_millis(CODEX_SUCCESS_COOLDOWN_MS.cast_unsigned());
            {
                let mut resets = self.inner().resets.lock();
                let r = &mut *resets;
                r.codex_accounts.entry(account).or_default().cooldown_until = Some(hold_until);
                arm_fleet_hold(
                    &mut r.codex_fleet_hold,
                    &mut r.codex_fleet_hold_started_at,
                    hold_until,
                    now,
                );
                let mut kept = codex_recent_redemptions(&r.codex_ledger, now);
                kept.push(CodexRedeemRecord {
                    account,
                    cohort,
                    at: now,
                    manual,
                });
                r.codex_ledger = kept;
            }
            self.with(|state, changed, _| {
                changed.absorb(clear_reset_block(&mut state.pool, account));
                changed.event(Event::ResetRedeemed {
                    account,
                    provider: Provider::Codex,
                    manual,
                });
            });
            self.refresh_codex_usage_after_reset(account, access, codex_account_id, deadline)
                .await;
            return ClaimOutcome {
                status: RedeemOutcomeKind::Redeemed,
                reason: reason.to_owned(),
                result: consume.code,
                resets_left: None,
                cleared: Vec::new(),
                windows_reset: Some(consume.windows_reset),
            };
        }
        let cooldown = now + Duration::from_millis(CODEX_RETRY_COOLDOWN_MS.cast_unsigned());
        self.inner()
            .resets
            .lock()
            .codex_accounts
            .entry(account)
            .or_default()
            .cooldown_until = Some(cooldown);
        let label = code.unwrap_or("no code");
        ClaimOutcome {
            status: RedeemOutcomeKind::Declined,
            reason: format!("upstream declined ({label})"),
            result: consume.code,
            resets_left: None,
            cleared: Vec::new(),
            windows_reset: Some(consume.windows_reset),
        }
    }

    async fn refresh_codex_usage_after_reset(
        &self,
        account: AccountId,
        access: &AccessToken,
        codex_account_id: &str,
        deadline: Time,
    ) {
        let left = deadline.as_millis() - self.now().as_millis();
        if left <= 0 {
            return;
        }
        let timeout = Duration::from_millis(left.cast_unsigned()).min(PROBE_TIMEOUT);
        let Some(req) =
            codex_usage_request(access, codex_account_id, &self.inner().codex_usage_url)
        else {
            return;
        };
        if let Ok(resp) = self
            .inner()
            .net
            .call(Lane::Account(account), req, timeout)
            .await
            && let CodexUsageReply::Ok(probe) = read_codex_usage_reply(
                resp.status(),
                resp.headers(),
                resp.body(),
                (self.inner().now)(),
            )
        {
            self.apply_probed_usage(account, ProbedQuota::Codex(probe));
        }
    }
}

pub(crate) type ClaudeStatusFetchResult =
    Result<(Option<ClaudeResetStatus>, Box<tug_domain::AnthropicProbe>), (Text, Option<Time>)>;

pub(crate) struct ClaimOutcome {
    pub(crate) status: RedeemOutcomeKind,
    pub(crate) reason: String,
    pub(crate) result: Option<Text>,
    pub(crate) resets_left: Option<u32>,
    pub(crate) cleared: Vec<String>,
    pub(crate) windows_reset: Option<u32>,
}

impl ClaimOutcome {
    fn declined(reason: &str) -> ClaimOutcome {
        ClaimOutcome {
            status: RedeemOutcomeKind::Declined,
            reason: reason.to_owned(),
            result: None,
            resets_left: None,
            cleared: Vec::new(),
            windows_reset: None,
        }
    }
}

pub(crate) fn remaining_timeout(deadline: Time, now: Time) -> Duration {
    let left_ms = (deadline.as_millis() - now.as_millis()).max(1);
    Duration::from_millis(left_ms.cast_unsigned())
}

fn arm_fleet_hold(slot: &mut Option<Time>, started: &mut Option<Time>, until: Time, now: Time) {
    if slot.is_none_or(|prev| until >= prev) {
        *started = Some(now);
    }
    *slot = Some(slot.map_or(until, |prev| prev.max(until)));
}

pub(crate) fn login_ids(
    state: &State,
    account: AccountId,
) -> Option<(Option<tug_providers::OrgUuid>, Option<String>)> {
    let login = state.logins.get(&account)?;
    let id = login.credential().identity();
    Some((
        id.org().cloned(),
        id.codex_account_id().map(|u| u.as_str().to_owned()),
    ))
}
