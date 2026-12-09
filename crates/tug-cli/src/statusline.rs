//! `tug statusline`: single-line plain status output for Claude Code's status
//! bar.
//!
//! Safety contract:
//! - Returns `{}` immediately when stdin is a TTY.
//! - Caps stdin reading to 256 KiB and 1,000 ms on a dedicated thread.
//! - Bounds control API calls to `TUG_SURFACE_TIMEOUT_MS` (default 1,000 ms).
//! - Always prints a single ANSI-free line and exits 0.

use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tug_client::{Client, SOCKET_NAME};
use tug_domain::SessionId;
use tug_protocol::{
    AccountQuota, AdviceReason, ApiQuota, AuthKind, Family, QuotaSummary, RuleScope, SessionAdvice,
    SessionDetail, Text,
};

use crate::execute::Context;
use crate::exit::Exit;
use crate::format::{Percent, credit_compact, family_word};
use crate::out::Line;
use crate::server;
use crate::session_ref;

/// Maximum bytes read from Claude Code's stdin payload (`256 KiB`).
const STDIN_MAX_BYTES: u64 = 256 * 1024;
/// Maximum wait for Claude Code's stdin payload (`1,000 ms`).
const STDIN_TIMEOUT: Duration = Duration::from_millis(1_000);
/// Default control API timeout (`1,000 ms`).
const DEFAULT_API_TIMEOUT_MS: u64 = 1_000;
/// Maximum display length for any account name in the status line.
const MAX_NAME_CHARS: usize = 60;

#[derive(Debug, Default, Deserialize)]
struct StdinInput {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
}

/// Runs `tug statusline` in `context`. Never fails and always exits `0`.
pub(crate) async fn run(context: &mut Context) -> Exit {
    let stdin_session = read_stdin_session(context).await;
    let env_session = session_ref::current_session_env(context).map(str::to_owned);
    let api_timeout = surface_timeout(context);
    let Ok(state_dir) = server::state_dir(context) else {
        context.print(&Line::of("tug offline"));
        return Exit::SUCCESS;
    };
    let client = Client::with_timeout(state_dir.join(SOCKET_NAME), api_timeout);
    let fetched = timeout(
        api_timeout,
        fetch(&client, stdin_session.as_deref(), env_session.as_deref()),
    )
    .await;
    let line = match fetched {
        Ok(Some((quota, detail, advice))) => render(&quota, detail.as_ref(), advice.as_ref()),
        Ok(None) | Err(_) => Line::of("tug offline"),
    };
    context.print(&line);
    Exit::SUCCESS
}

/// Reads stdin JSON up to [`STDIN_MAX_BYTES`] within [`STDIN_TIMEOUT`]. When
/// stdin is a terminal, returns `None` immediately without blocking.
pub(crate) async fn read_stdin_session(context: &mut Context) -> Option<String> {
    if context.input_is_terminal() {
        return None;
    }
    let input = context.take_input();
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = input.take(STDIN_MAX_BYTES).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let bytes = timeout(STDIN_TIMEOUT, rx).await.ok()?.ok()?;
    parse_session_id(&bytes)
}

/// Extracts a non-empty `session_id` (or `thread_id`) from raw stdin JSON bytes.
pub(crate) fn parse_session_id(bytes: &[u8]) -> Option<String> {
    let parsed: StdinInput = serde_json::from_slice(bytes).ok()?;
    parsed
        .session_id
        .or(parsed.thread_id)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Resolves the surface timeout from `TUG_SURFACE_TIMEOUT_MS`, defaulting to
/// 1,000 ms.
pub(crate) fn surface_timeout(context: &Context) -> Duration {
    context
        .var("TUG_SURFACE_TIMEOUT_MS")
        .and_then(|v| v.to_str())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or_else(
            || Duration::from_millis(DEFAULT_API_TIMEOUT_MS),
            Duration::from_millis,
        )
}

async fn fetch(
    client: &Client,
    stdin_session: Option<&str>,
    env_session: Option<&str>,
) -> Option<(QuotaSummary, Option<SessionDetail>, Option<SessionAdvice>)> {
    let quota = client.quota().await.ok()?;
    let (session_id, detail) = lookup_session(client, stdin_session, env_session).await;
    let advice = match session_id {
        Some(ref id) => client.session_advice(id).await.ok(),
        None => None,
    };
    Some((quota, detail, advice))
}

async fn lookup_session(
    client: &Client,
    stdin_session: Option<&str>,
    env_session: Option<&str>,
) -> (Option<String>, Option<SessionDetail>) {
    let mut candidate = None;
    if let Some(id) = stdin_session
        && SessionId::try_from(id).is_ok()
    {
        candidate = Some(id.to_owned());
        if let Ok(detail) = client.session_detail(id).await {
            return (candidate, Some(detail));
        }
    }
    if let Some(id) = env_session
        && Some(id) != stdin_session
        && SessionId::try_from(id).is_ok()
    {
        if candidate.is_none() {
            candidate = Some(id.to_owned());
        }
        if let Ok(detail) = client.session_detail(id).await {
            return (Some(id.to_owned()), Some(detail));
        }
    }
    (candidate, None)
}

/// Renders one ANSI-free line from `quota`, optional `detail`, and optional `advice`.
pub(crate) fn render(
    quota: &QuotaSummary,
    detail: Option<&SessionDetail>,
    advice: Option<&SessionAdvice>,
) -> Line {
    let usage = per_account(&quota.accounts);
    let Some(placement) = detail.and_then(placement_summary) else {
        let fleet = quota.pool.weekly.as_ref().map(|b| b.used);
        let mut parts = vec![
            Line::of("session unknown"),
            Line::of("fleet ").shown(Percent(fleet)),
        ];
        if let Some(usage) = usage {
            parts.push(usage);
        }
        return Line::join(parts, " | ");
    };
    let mut parts = vec![placement];
    if let Some(usage) = usage {
        parts.push(usage);
    }
    if let Some(suffix) = advice.and_then(advice_suffix) {
        parts.push(suffix);
    }
    Line::join(parts, " | ")
}

/// Suffix rendered from `SessionAdvice` `renderStatusLine`.
fn advice_suffix(advice: &SessionAdvice) -> Option<Line> {
    let to = advice
        .recommendation
        .as_ref()
        .map(|rec| safe_name(rec.to.name.as_ref()));
    if advice.reason == AdviceReason::PinnedUnavailable {
        return Some(match to {
            Some(dest) => Line::of("pinned account unavailable, move to ").text(&dest),
            None => Line::of("pinned account unavailable"),
        });
    }
    to.map(|dest| Line::of("move to ").text(&dest))
}

/// Formats `<acct1> <pct1> · <acct2> <pct2>` for the pool's accounts, using
/// credit, backend quota, or live API-limit utilization for API-key accounts.
fn per_account(accounts: &[AccountQuota]) -> Option<Line> {
    if accounts.is_empty() {
        return None;
    }
    let items: Vec<Line> = accounts.iter().map(account_quota_chip).collect();
    Some(Line::join(items, " · "))
}

fn account_quota_chip(a: &AccountQuota) -> Line {
    let name = safe_name(a.account.name.as_ref());
    if a.auth_kind == AuthKind::ApiKey {
        if let Some(credit) = a.credit.as_ref() {
            return Line::new()
                .text(&name)
                .word(" ")
                .text(&Text::new(&credit_compact(credit)));
        }
        if let Some(bq) = a.backend_quota.as_ref() {
            return Line::new().text(&name).word(" ").text(&bq.text);
        }
        if let Some(used) = a.api.as_ref().and_then(api_max_used) {
            return Line::new().text(&name).word(" ").shown(Percent(Some(used)));
        }
        return Line::new().text(&name).word(" API");
    }
    let pct = a.buckets.weekly.as_ref().map(|b| b.used);
    Line::new().text(&name).word(" ").shown(Percent(pct))
}

fn api_max_used(api: &ApiQuota) -> Option<f64> {
    [
        dim_used(api.tokens_limit, api.tokens_remaining),
        dim_used(api.input_tokens_limit, api.input_tokens_remaining),
        dim_used(api.output_tokens_limit, api.output_tokens_remaining),
        dim_used(api.requests_limit, api.requests_remaining),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::max)
}

fn dim_used(limit: Option<u64>, remaining: Option<i64>) -> Option<f64> {
    let limit = limit.filter(|&l| l > 0)?;
    let rem = remaining.unwrap_or_else(|| i64::try_from(limit).unwrap_or(i64::MAX));
    Some((1.0 - (rem.max(0) as f64 / limit as f64)).clamp(0.0, 1.0))
}

/// Summarizes where `detail` is running, showing per-model accounts when
/// multiple models sit on different accounts, plus `(pinned)` / `(reserved)`
/// when a session or launch rule selects or reserves accounts.
fn placement_summary(detail: &SessionDetail) -> Option<Line> {
    let tag = rule_tag(detail);
    let mut pairs: Vec<(Family, &Text, Text)> = Vec::new();
    for m in &detail.models {
        if let Some(acct) = &m.account {
            let name = safe_name(acct.name.as_ref());
            if !pairs
                .iter()
                .any(|(fam, _, existing)| *fam == m.family && *existing == name)
            {
                pairs.push((m.family, &m.model, name));
            }
        }
    }
    if pairs.is_empty() {
        let fallback = detail
            .last_decision
            .as_ref()
            .and_then(|d| d.account.as_ref())
            .map(|a| safe_name(a.name.as_ref()))
            .or_else(|| first_rule_account(detail))?;
        return Some(single_account(&fallback, tag));
    }
    let first_name = &pairs[0].2;
    if pairs.iter().all(|(_, _, n)| n == first_name) {
        return Some(single_account(first_name, tag));
    }
    let entries = pairs.iter().map(|(family, model, name)| {
        let family_splits = pairs.iter().filter(|(f, _, _)| f == family).count() > 1;
        if family_splits || *family == Family::Other {
            Line::new().text(model).word(" on ").text(name)
        } else {
            Line::of(family_word(*family)).word(" on ").text(name)
        }
    });
    let line = Line::join(entries, ", ");
    Some(match tag {
        Some(tag) => line.word(tag),
        None => line,
    })
}

fn single_account(name: &Text, tag: Option<&'static str>) -> Line {
    let line = Line::of("on ").text(name);
    match tag {
        Some(tag) => line.word(tag),
        None => line,
    }
}

fn rule_tag(detail: &SessionDetail) -> Option<&'static str> {
    let mut pinned = false;
    let mut reserved = false;
    for rule in &detail.rules {
        if !matches!(
            rule.scope,
            RuleScope::Session { .. } | RuleScope::Launch { .. }
        ) {
            continue;
        }
        if rule.accounts.is_some() {
            pinned = true;
        }
        if rule.reserve.is_some() {
            reserved = true;
        }
    }
    match (pinned, reserved) {
        (true, true) => Some(" (pinned, reserved)"),
        (true, false) => Some(" (pinned)"),
        (false, true) => Some(" (reserved)"),
        (false, false) => None,
    }
}

fn first_rule_account(detail: &SessionDetail) -> Option<Text> {
    detail.rules.iter().find_map(|rule| {
        if !matches!(
            rule.scope,
            RuleScope::Session { .. } | RuleScope::Launch { .. }
        ) {
            return None;
        }
        rule.accounts
            .as_ref()
            .and_then(|a| a.accounts.first())
            .or_else(|| rule.reserve.as_ref().map(|r| &r.account))
            .map(|a| safe_name(a.name.as_ref()))
    })
}

fn safe_name(name: Option<&Text>) -> Text {
    let Some(name) = name else {
        return Text::new("removed");
    };
    let clipped: String = name.as_str().chars().take(MAX_NAME_CHARS).collect();
    Text::new(&clipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_protocol::{
        AccountCredit, AccountRef, AccountState, BackendQuota, Buckets, CreditSource, Provider,
        Tier, Timestamp,
    };

    fn base_quota(id: u64, name: &str, auth_kind: AuthKind) -> AccountQuota {
        AccountQuota {
            account: AccountRef {
                id,
                name: Some(Text::new(name)),
            },
            disabled: false,
            state: AccountState::Ok,
            tier: Tier {
                rate_limit_tier: None,
                seat_tier: None,
                weight: None,
            },
            five_hour_window: None,
            weekly_window: None,
            buckets: Buckets::default(),
            provider: Provider::Anthropic,
            auth_kind,
            codex_plan_type: None,
            codex_buckets: Vec::new(),
            spend: None,
            reset_credits: None,
            subscription_lost: None,
            outside_spend: std::collections::BTreeMap::new(),
            forecast: std::collections::BTreeMap::new(),
            api: None,
            upstream: None,
            is_local_upstream: false,
            credit: None,
            backend_quota: None,
        }
    }

    #[test]
    fn per_account_renders_api_key_credit_backend_limits_and_fallback() {
        let mut with_payg = base_quota(1, "fable-payg", AuthKind::ApiKey);
        with_payg.credit = Some(AccountCredit {
            source: CreditSource::Admin,
            estimate: false,
            upper_bound: false,
            currency: Text::new("USD"),
            exponent: 2,
            amount_minor: None,
            spent_minor: Some(1_420),
            remaining_minor: None,
            exceeded_minor: None,
            used_fraction: None,
            workspace_id: None,
            cycle_start: Timestamp::from_unix_millis(1_795_000_000_000).unwrap(),
            cycle_end: Timestamp::from_unix_millis(1_797_600_000_000).unwrap(),
            as_of: None,
            tracked_since: None,
            last_reply_at: None,
            replies: None,
            next_refresh_at: None,
            incomplete: None,
            error: None,
        });

        let mut with_api = base_quota(2, "fable-api", AuthKind::ApiKey);
        with_api.api = Some(ApiQuota {
            input_tokens_limit: Some(80_000),
            input_tokens_remaining: Some(40_000),
            ..ApiQuota::default()
        });

        let mut with_backend = base_quota(3, "gw", AuthKind::ApiKey);
        with_backend.backend_quota = Some(BackendQuota {
            label: Text::new("Balance"),
            text: Text::new("$26.11"),
            utilization: None,
            at: Timestamp::from_unix_millis(1_795_000_000_000).unwrap(),
            windows: None,
        });

        let bare_api = base_quota(4, "bare", AuthKind::ApiKey);

        let rendered = per_account(&[with_payg, with_api, with_backend, bare_api])
            .unwrap()
            .render(false);
        assert_eq!(
            rendered,
            "fable-payg $14.20 spent · fable-api 50% · gw $26.11 · bare API"
        );
    }
}
