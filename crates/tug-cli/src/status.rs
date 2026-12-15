//! `tug status`: renders the pool header followed by each account in priority
//! order with its quota bars, health, rules, and active sessions.
//!
//! Header labels are padded to 12 columns and per-account labels to 8 columns.

use serde::Serialize;
use tug_protocol::{
    Account, AccountErrorCode, AccountList, AccountRef, AccountState, ApiQuota, AuthKind,
    BackendQuota, CannotServe, CodexBucket, CreditsReason, DistributionMode, Family,
    ModelChoiceKind, OutsideSpendState, Provider, QuotaWindow, Reservation, ReservationList,
    ReserveOthers, Rule, RuleHolder, RuleList, RuleScope, ScopedWeekly, ServerState, Session,
    SessionList, Text, ThresholdKey, Thresholds, UsageGroupBy, UsageSummary, UsageWindow,
};

use crate::cli::StatusArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{
    self, Ago, Count, DAY, Day, Percent, Span, Usd, account_name, bar, family_word, millis,
};
use crate::out::{Line, Padded, Style, styled};
use crate::server;

/// How many sessions an account's row names before it counts the rest.
const SESSIONS_SHOWN: usize = 5;
/// How close a refresh token's lapse is when the row says to sign in again.
const LOGIN_WARN: i64 = 5 * DAY;
/// How close a long-lived token's lapse is when the row warns.
const LONG_LIVED_WARN: i64 = 14 * DAY;

/// Optional replies fetched when the server announces their capabilities.
#[derive(Default)]
pub(crate) struct Extras<'a> {
    pub(crate) rules: Option<&'a RuleList>,
    pub(crate) reservations: Option<&'a ReservationList>,
    pub(crate) usage: Option<&'a UsageSummary>,
}

/// What `tug status --json` prints: the replies the screen is made of, under
/// their names. Fields are omitted when the server did not announce those
/// capabilities.
#[derive(Serialize)]
struct Replies<'a> {
    server: &'a ServerState,
    accounts: &'a AccountList,
    sessions: &'a SessionList,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<&'a RuleList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reservations: Option<&'a ReservationList>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'a UsageSummary>,
}

/// Optional replies owned after fetching.
struct FetchedExtras {
    rules: Option<RuleList>,
    reservations: Option<ReservationList>,
    usage: Option<UsageSummary>,
}

impl FetchedExtras {
    async fn fetch(client: &tug_client::Client, server: &ServerState) -> FetchedExtras {
        let has = |cap: &str| server.capabilities.iter().any(|c| c.as_str() == cap);
        let rules = if has("rules") {
            client.rules().await.ok()
        } else {
            None
        };
        let reservations = if has("reservations") {
            client.reservations().await.ok()
        } else {
            None
        };
        let usage = if has("usage") {
            client
                .usage(
                    UsageGroupBy::Account,
                    UsageWindow::SevenDay,
                    None,
                    Some(256),
                )
                .await
                .ok()
        } else {
            None
        };
        FetchedExtras {
            rules,
            reservations,
            usage,
        }
    }

    fn borrowed(&self) -> Extras<'_> {
        Extras {
            rules: self.rules.as_ref(),
            reservations: self.reservations.as_ref(),
            usage: self.usage.as_ref(),
        }
    }
}

/// `tug status` with `args`, in `context`.
pub(crate) async fn run(args: &StatusArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let server = client.server().await?;
    let accounts = client.accounts().await?;
    let sessions = client.sessions(None).await?;
    let fetched = FetchedExtras::fetch(&client, &server).await;
    if args.json {
        let replies = Replies {
            server: &server,
            accounts: &accounts,
            sessions: &sessions,
            rules: fetched.rules.as_ref(),
            reservations: fetched.reservations.as_ref(),
            usage: fetched.usage.as_ref(),
        };
        context.print_json(&replies)?;
        return Ok(Exit::SUCCESS);
    }
    context.use_color(args.color);
    let extras = fetched.borrowed();
    for line in render_with(
        &server,
        &accounts,
        &sessions,
        &extras,
        millis(context.now()),
    ) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

/// The screen at `now`, in milliseconds since 1970, without extras.
#[cfg(test)]
pub(crate) fn render(
    server: &ServerState,
    list: &AccountList,
    sessions: &SessionList,
    now: i64,
) -> Vec<Line> {
    render_with(server, list, sessions, &Extras::default(), now)
}

/// The screen at `now` with optional rules, reservations, and 7d usage summary.
pub(crate) fn render_with(
    server: &ServerState,
    list: &AccountList,
    sessions: &SessionList,
    extras: &Extras<'_>,
    now: i64,
) -> Vec<Line> {
    let mut lines = head(server, list, extras, now);
    lines.push(Line::new());
    if list.accounts.is_empty() {
        lines.push(Line::of(
            "No accounts. Run tug setup (or tug login) to add one.",
        ));
        return lines;
    }
    // By priority, lowest first, and the pool's order between equals: the sort
    // is stable.
    let mut accounts: Vec<&Account> = list.accounts.iter().collect();
    accounts.sort_by_key(|account| account.priority);
    for (index, account) in accounts.into_iter().enumerate() {
        if index > 0 {
            lines.push(Line::new());
        }
        lines.push(header(account, now));
        lines.extend(rows(
            account,
            &server.thresholds,
            sessions,
            extras.usage,
            now,
        ));
    }
    lines
}

/// A line of the head: its label padded to 12, and its value.
fn head_line(label: &'static str, value: Line) -> Line {
    Line::new()
        .styled(Style::Dim, Line::new().shown(Padded(label, 12)))
        .word(" ")
        .then(value)
}

/// A row under an account: two spaces, its label padded to 8, and its
/// value.
pub(crate) fn row(label: &'static str, value: Line) -> Line {
    Line::of("  ")
        .styled(Style::Dim, Line::new().shown(Padded(label, 8)))
        .word(" ")
        .then(value)
}

fn row_dynamic(label: &str, value: Line) -> Line {
    let clean = Text::new(label);
    let pad = 8usize.saturating_sub(clean.as_str().chars().count());
    let spaces = &"        "[..pad];
    Line::of("  ")
        .styled(Style::Dim, Line::new().text(&clean).word(spaces))
        .word(" ")
        .then(value)
}

fn head(server: &ServerState, list: &AccountList, extras: &Extras<'_>, now: i64) -> Vec<Line> {
    let mut lines = vec![
        Line::new().styled(Style::Bold, Line::of("Tug status")),
        head_line("Active", active(server, &list.accounts)),
        head_line("Switch at", switch_at(&server.thresholds)),
    ];
    if !list.accounts.is_empty() && !server.next.is_empty() {
        let next = server.next.iter().map(|next| {
            let label = if next.provider == Provider::Codex && next.family == Family::Other {
                "Codex"
            } else {
                family_word(next.family)
            };
            let on = Line::of(label).word(" on ");
            match &next.account {
                Some(account) => on.then(format::account_name(account)),
                None => on.word("no account"),
            }
        });
        lines.push(head_line("Next", Line::join(next, ", ")));
    }
    if !server.narrowing.is_empty() {
        let narrowed = server.narrowing.iter().map(|narrowing| {
            Line::of("advisor ")
                .text(&narrowing.model)
                .word(" leaves ")
                .shown(narrowing.eligible)
                .word(" of ")
                .shown(narrowing.of)
                .word(" accounts")
        });
        lines.push(head_line("Narrowed", Line::join(narrowed, ", ")));
    }
    append_head_extras(&mut lines, server, extras, now);
    let counts = &server.sessions;
    lines.push(head_line(
        "Sessions",
        Line::new()
            .shown(counts.active)
            .word(" active / ")
            .shown(counts.known)
            .word(" known"),
    ));
    lines.push(head_line(
        "Server",
        Line::of("up ")
            .shown(Span(now - server.started_at.unix_millis()))
            .word(", version ")
            .text(&server.version)
            .word(", pid ")
            .shown(server.pid)
            .word(", proxy ")
            .shown(server.proxy.address),
    ));
    // `docs/plan.`.
    if let Some(fault) = &server.config_fault {
        let value = Line::of("the file is not in force: ").text(fault);
        lines.push(head_line(
            "Config",
            Line::new().styled(Style::Yellow, value),
        ));
    }
    for warning in warnings(server, &list.accounts, now) {
        lines.push(head_line(
            "Warning",
            Line::new().styled(Style::Yellow, warning),
        ));
    }
    lines
}

fn append_head_extras(lines: &mut Vec<Line>, server: &ServerState, extras: &Extras<'_>, now: i64) {
    append_rule_extras(lines, extras, now);
    append_feature_extras(lines, server, now);
}

fn append_rule_extras(lines: &mut Vec<Line>, extras: &Extras<'_>, now: i64) {
    if let Some(line) = reserved_head(extras.reservations, now) {
        lines.push(head_line("Reserved", line));
    }
    if let Some(line) = blocked_models_head(extras.rules) {
        lines.push(head_line("Blocked", line));
    }
    if let Some(line) = routing_head(extras.rules) {
        lines.push(head_line("Routing", line));
    }
    if let Some(line) = pinned_head(extras.rules) {
        lines.push(head_line("Pinned", line));
    }
}

fn append_feature_extras(lines: &mut Vec<Line>, server: &ServerState, now: i64) {
    if let Some(line) = probe_head(server, now) {
        lines.push(head_line("Probe", line));
    }
    if let Some(ff) = &server.fleet_forecast {
        lines.push(head_line(
            "Forecast",
            Line::new().text(&Text::new(&format::fleet_forecast_summary(ff, now))),
        ));
    }
    if let Some(line) = compact_head(server) {
        lines.push(head_line("Compact", line));
    }
    if let Some(line) = distribute_head(server) {
        lines.push(head_line("Distribute", line));
    }
    if let Some(line) = expiry_head(server) {
        lines.push(head_line("Expiry", line));
    }
    append_network_extras(lines, server, now);
}

fn append_network_extras(lines: &mut Vec<Line>, server: &ServerState, now: i64) {
    if let Some(line) = callback_sync_head(server, now) {
        lines.push(head_line("Sync", line));
    }
    if let Some(line) = drain_head(server, now) {
        lines.push(head_line("Drain", Line::new().styled(Style::Yellow, line)));
    }
    if let Some(line) = upstream_proxy_head(server) {
        lines.push(head_line("Proxy", line));
    }
    if let Some(line) = sx_head(server) {
        lines.push(head_line("sx.org", line));
    }
    if let Some(line) = client_limits_head(server) {
        lines.push(head_line("Limits", line));
    }
}

fn upstream_proxy_head(server: &ServerState) -> Option<Line> {
    let status = server.upstream_proxy.as_ref()?;
    let proxy = status.proxy.as_ref()?;
    let mut line = Line::of("via ")
        .text(proxy)
        .word(" (")
        .text(&status.source)
        .word(")");
    if let Some(no_proxy) = status.no_proxy.as_ref() {
        line = line.word(", bypass ").text(no_proxy);
    }
    Some(line)
}

fn sx_head(server: &ServerState) -> Option<Line> {
    let sx = server.sx.as_ref()?;
    if !sx.configured && sx.mode == tug_protocol::SxMode::Off {
        return None;
    }
    let mut line = Line::of(sx.mode.as_str());
    if sx.provisioned {
        if let Some(proxy) = sx.proxy.as_ref() {
            line = line.word(" (").text(proxy).word(")");
        } else {
            line = line.word(" (ready)");
        }
    } else if let Some(err) = sx.last_error.as_ref() {
        line = line
            .word("; ")
            .styled(Style::Yellow, Line::of("error: ").text(err));
    } else if sx.mode != tug_protocol::SxMode::Off {
        line = line.word(" (provisioning)");
    }
    Some(line)
}

fn drain_head(server: &ServerState, now: i64) -> Option<Line> {
    if !server.drain.draining {
        return None;
    }
    let mut line = Line::of("draining (")
        .shown(server.drain.in_flight)
        .word(" in flight");
    if let Some(since) = server.drain.since {
        line = line
            .word(", started ")
            .shown(Ago(now - since.unix_millis()));
    }
    Some(line.word(")"))
}

fn client_limits_head(server: &ServerState) -> Option<Line> {
    if server.client_limits.is_empty() {
        return None;
    }
    let items = server.client_limits.iter().map(|limit| {
        Line::new()
            .text(&limit.name)
            .word(" ")
            .shown(Usd::from_usd(limit.spent_usd))
            .word("/")
            .shown(Usd::from_usd(limit.weekly_usd))
    });
    Some(Line::join(items, ", "))
}

fn callback_sync_head(server: &ServerState, now: i64) -> Option<Line> {
    let sync = server.callback_sync.as_ref().filter(|s| s.signed_in)?;
    let mut line = Line::of("callback.net (").then(format::counted(
        u64::from(sync.rows),
        "account",
        "accounts",
    ));
    if let Some(at) = sync.last_sync_at {
        line = line.word(", last ").shown(Ago(now - at.unix_millis()));
    }
    if sync.sign_in_needed > 0 {
        line = line
            .word(", ")
            .shown(sync.sign_in_needed)
            .word(" need sign-in");
    }
    if sync.pending_removals > 0 {
        line = line.word(", ").then(format::counted(
            u64::from(sync.pending_removals),
            "pending removal",
            "pending removals",
        ));
    }
    line = line.word(")");
    if let Some(err) = &sync.last_error {
        line = line
            .word("; ")
            .styled(Style::Yellow, Line::of("error: ").text(err));
    }
    Some(line)
}

fn distribute_head(server: &ServerState) -> Option<Line> {
    if server.distribute_mode == DistributionMode::Off && server.draining_count == 0 {
        return None;
    }
    let mut line = Line::of(crate::distribute::mode_word(server.distribute_mode));
    if server.draining_count > 0 {
        let noun = if server.draining_count == 1 {
            "session"
        } else {
            "sessions"
        };
        line = line
            .word(" (draining ")
            .shown(server.draining_count)
            .word(" ")
            .word(noun)
            .word(")");
    }
    Some(line)
}

fn expiry_head(server: &ServerState) -> Option<Line> {
    let expiry = server.expiry_routing.filter(|e| e.enabled)?;
    Some(crate::distribute::expiry_summary(expiry))
}

fn compact_head(server: &ServerState) -> Option<Line> {
    let compact = server.compact_before_switch.filter(|c| c.enabled)?;
    let mut line = Line::of("on (margin ")
        .shown(Percent(Some(compact.margin)))
        .word(", min ")
        .shown(Count(compact.min_body_bytes))
        .word("B, cooldown ")
        .shown(Span(
            i64::try_from(compact.cooldown_seconds)
                .unwrap_or(i64::MAX / 1_000)
                .saturating_mul(1_000),
        ));
    if compact.asked > 0 {
        line = line.word(", ").shown(compact.asked).word(" asked");
    }
    Some(line.word(")"))
}

fn probe_head(server: &ServerState, now: i64) -> Option<Line> {
    let probe = server.probe.as_ref()?;
    if !probe.enabled && probe.last_run_finished_at.is_none() {
        return None;
    }
    let mut line = if probe.enabled && probe.interval_seconds > 0 {
        Line::of("every ").shown(Span(i64::from(probe.interval_seconds) * 1_000))
    } else {
        Line::of("off")
    };
    if let Some(at) = probe.last_run_finished_at {
        line = line.word(", last ").shown(Ago(now - at.unix_millis()));
    }
    Some(line)
}

/// The current account's name, or `none`. An account chosen with `tug switch`
/// says so, and when it cannot serve, why, since requests do not go to it until
/// that changes.
fn active(server: &ServerState, accounts: &[Account]) -> Line {
    let entries: Vec<(Provider, &AccountRef, bool)> = server
        .current
        .iter()
        .filter_map(|current| {
            current
                .account
                .as_ref()
                .map(|account| (current.provider, account, current.chosen))
        })
        .collect();
    if entries.is_empty() {
        return styled(Style::Cyan, "none");
    }
    let multi = entries.len() > 1;
    let parts = entries.into_iter().map(|(provider, account, chosen)| {
        let label = format_active_entry(account, chosen, accounts);
        if multi {
            Line::of(format::provider_word(provider))
                .word(": ")
                .then(label)
        } else {
            label
        }
    });
    Line::join(parts, ", ")
}

fn format_active_entry(account: &AccountRef, chosen: bool, accounts: &[Account]) -> Line {
    let name = Line::new().styled(Style::Cyan, format::account_name(account));
    if !chosen {
        return name;
    }
    let cannot_serve = accounts
        .iter()
        .find(|listed| listed.id == account.id)
        .and_then(|listed| listed.cannot_serve);
    let chosen = name.word(" (chosen with tug switch");
    match cannot_serve {
        Some(reason) => chosen
            .word("; cannot serve: ")
            .word(format::cannot_words(reason))
            .word(")"),
        None => chosen.word(")"),
    }
}

/// The pool's default threshold, then each entry of its table.
fn switch_at(thresholds: &Thresholds) -> Line {
    let entries = crate::settings::entries(thresholds)
        .into_iter()
        .map(|(key, ratio)| Line::of(key).word(" ").shown(Percent(Some(ratio))));
    let default = Line::new().shown(Percent(thresholds.get(ThresholdKey::Default)));
    Line::join(std::iter::once(default).chain(entries), ", ")
}

/// Whether `account` is active/usable with a stored Claude login whose account
/// UUID has not been resolved from the profile endpoint yet.
pub(crate) fn is_unidentified(account: &Account) -> bool {
    account.provider == Provider::Anthropic
        && account.auth_kind == AuthKind::OAuth
        && account.upstream.is_none()
        && !account.disabled
        && !matches!(account.state, AccountState::Error { .. })
        && account
            .login
            .as_ref()
            .is_some_and(|login| !login.long_lived)
        && account
            .identity
            .as_ref()
            .and_then(|identity| identity.account_uuid.as_ref())
            .is_none()
}

/// One line with a count and its singular or plural phrasing.
fn counted(count: u64, one: &'static str, many: &'static str) -> Line {
    Line::new()
        .shown(count)
        .word(if count == 1 { one } else { many })
}

/// Each warning that applies: the test settings, records of change that were
/// dropped, renewed tokens not yet on disk, accounts waiting for profile UUID
/// backfill, runtime stalls recorded by the watchdog, and a renewal of the
/// certificate chain in the two weeks before it.
fn warnings(server: &ServerState, accounts: &[Account], now: i64) -> Vec<Line> {
    let mut warnings = Vec::new();
    if server.testing {
        warnings.push(Line::of("testing = true: test settings are in force"));
    }
    let counts = &server.counts;
    let dropped = counts
        .dropped_records
        .saturating_add(counts.store_dropped_records)
        .saturating_add(counts.store_failed_records);
    if dropped > 0 {
        warnings.push(counted(
            dropped,
            " record of change was dropped",
            " records of change were dropped",
        ));
    }
    if counts.credentials_unsaved > 0 {
        warnings.push(counted(
            u64::from(counts.credentials_unsaved),
            " account has renewed tokens that are not on disk yet",
            " accounts have renewed tokens that are not on disk yet",
        ));
    }
    let unidentified = accounts
        .iter()
        .filter(|account| is_unidentified(account))
        .count();
    if unidentified > 0 {
        warnings.push(counted(
            unidentified as u64,
            " account has no account UUID yet (waiting for profile backfill)",
            " accounts have no account UUID yet (waiting for profile backfill)",
        ));
    }
    if server.stall_count > 0 {
        warnings.push(
            Line::of("runtime stalled ")
                .then(counted(server.stall_count, " time", " times"))
                .word(" (max lag ")
                .shown(server.max_lag_ms)
                .word(" ms)"),
        );
    }
    if format::renews_soon(server.proxy.authority_renews_from, now) {
        warnings.push(
            Line::of("a restart from ")
                .shown(Day(server.proxy.authority_renews_from))
                .word(" makes a new certificate chain, and clients started before it must be started again"),
        );
    }
    warnings
}

/// `<marker> <name> (<provider>, prio <n>) <state> <organization>`.
fn header(account: &Account, now: i64) -> Line {
    let (marker, name) = if account.current {
        (
            styled(Style::Cyan, ">"),
            Line::new().styled(Style::Bold, Line::new().text(&account.name)),
        )
    } else {
        (Line::of(" "), Line::new().text(&account.name))
    };
    let about = if account.auth_kind == AuthKind::ApiKey {
        Line::of("(")
            .word(format::provider_word(account.provider))
            .word(", api_key, prio ")
            .shown(account.priority)
            .word(")")
    } else {
        Line::of("(")
            .word(format::provider_word(account.provider))
            .word(", prio ")
            .shown(account.priority)
            .word(")")
    };
    let line = marker
        .word(" ")
        .then(name)
        .word(" ")
        .styled(Style::Dim, about)
        .word(" ")
        .then(state(account, now));
    match account
        .identity
        .as_ref()
        .and_then(|identity| identity.org_name.as_ref().or(identity.org_uuid.as_ref()))
    {
        Some(organization) => line
            .word("  ")
            .styled(Style::Dim, Line::new().text(organization)),
        None => line,
    }
}

/// Formats an account's combined status words joined by ` / `.
///
/// Leads with `disabled` or `cordoned` when set, followed by `active`,
/// `resting <duration>`, or `error` (omitting `active` alongside `disabled` or
/// `cordoned`), then any active cooldowns and extra-usage state.
fn state(account: &Account, now: i64) -> Line {
    let mut words = Vec::new();
    if account.disabled {
        words.push(styled(Style::Gray, "disabled"));
    }
    if account.cordoned_at.is_some() {
        words.push(styled(Style::Yellow, "cordoned"));
    }
    // Omit `active` when `disabled` or `cordoned` is already shown so the
    // status line does not contradict itself and stays consistent with `tug accounts`.
    let state = match &account.state {
        AccountState::Ok if account.disabled || account.cordoned_at.is_some() => None,
        AccountState::Ok => Some(styled(Style::Green, "active")),
        AccountState::Resting { until } if until.unix_millis() > now => Some(Line::new().styled(
            Style::Yellow,
            Line::of("resting ").shown(Span(until.unix_millis() - now)),
        )),
        AccountState::Resting { .. } => Some(styled(Style::Yellow, "resting")),
        AccountState::Error { .. } => Some(styled(Style::Red, "error")),
        AccountState::Unknown | _ => Some(Line::of("in a state this tug does not know")),
    };
    words.extend(state);
    push_cooldown_states(&mut words, account, now);
    if account.on_extra_usage {
        words.push(styled(Style::Yellow, "extra usage"));
    }
    Line::join(words, " / ")
}

fn push_cooldown_states(words: &mut Vec<Line>, account: &Account, now: i64) {
    let until = account
        .entitlement
        .as_ref()
        .and_then(|entitlement| entitlement.until);
    if let Some(until) = until.filter(|until| until.unix_millis() > now) {
        words.push(Line::new().styled(
            Style::Yellow,
            Line::of("entitlement cooldown ").shown(Span(until.unix_millis() - now)),
        ));
    }
    if let Some(until) = account
        .credential_until
        .filter(|until| until.unix_millis() > now)
    {
        words.push(Line::new().styled(
            Style::Yellow,
            Line::of("API key rejected (401), retry in ").shown(Span(until.unix_millis() - now)),
        ));
    }
    if let Some(until) = account
        .billing_until
        .filter(|until| until.unix_millis() > now)
    {
        words.push(Line::new().styled(
            Style::Yellow,
            Line::of("billing cooldown ").shown(Span(until.unix_millis() - now)),
        ));
    }
    if let Some(until) = account
        .routing_failed_until
        .filter(|until| until.unix_millis() > now)
    {
        words.push(Line::new().styled(
            Style::Yellow,
            Line::of("routing down ").shown(Span(until.unix_millis() - now)),
        ));
    }
}

/// The rows under an account, each only when it has something to say.
fn rows(
    account: &Account,
    pool: &Thresholds,
    sessions: &SessionList,
    usage: Option<&UsageSummary>,
    now: i64,
) -> Vec<Line> {
    let mut rows = Vec::new();
    if let Some(plan) = format::plan_line(account.provider, &account.plan) {
        let value = match &account.plan.rate_limit_tier {
            Some(tier) => plan.word(" (").text(tier).word(")"),
            None => plan,
        };
        rows.push(row("Plan", value));
    }
    rows.extend(quota_rows(account, now));
    rows.extend(spend_row(account));
    rows.extend(credit_row(account, now));
    rows.extend(resets_row(account, now));
    rows.extend(outside_row(account));
    rows.extend(forecast_row(account, now));
    rows.extend(subscription_lost_row(account));
    rows.extend(models_row(account));
    rows.extend(allowed_models_row(account));
    rows.extend(upstream_row(account));
    rows.extend(workspace_row(account));
    rows.extend(routing_row(account));
    rows.extend(import_from_row(account));
    rows.extend(token_row(account));
    rows.extend(model_denials_row(account, now));
    rows.extend(switch_row(account.switch_threshold.as_ref(), pool));
    rows.extend(ends_row(account, now));
    rows.extend(caps_row(account));
    rows.extend(extra_usage_row(account));
    rows.extend(cordoned_row(account, now));
    rows.extend(
        blocked(account).map(|words| row("Blocked", Line::new().styled(Style::Yellow, words))),
    );
    rows.extend(denied_row(account, now));
    rows.extend(credits_row(account, now));
    rows.extend(usage_row(account, usage));
    rows.extend(sessions_row(account, sessions));
    rows.extend(login_row(account, now));
    rows
}

/// `Session`, `Weekly`, `Fable`, and named Codex buckets, or `Quota unknown`
/// with no reading. A plan that states it meters no five-hour window and has no
/// reading of one has no `Session` row, and the same for `Weekly`.
fn quota_rows(account: &Account, now: i64) -> Vec<Line> {
    let quota = &account.quota;
    if account.auth_kind == AuthKind::ApiKey {
        return api_quota_rows(quota.api.as_ref(), account.backend_quota.as_ref(), now);
    }
    let readings = [quota.five_hour, quota.weekly, quota.fable, quota.sonnet];
    if readings.iter().all(|window| window.used.is_none())
        && quota.codex_buckets.is_empty()
        && quota.scoped_weekly.iter().all(|s| s.window.used.is_none())
    {
        return match account.backend_quota.as_ref() {
            Some(bq) => vec![backend_quota_row(bq)],
            None => vec![row("Quota", styled(Style::Gray, "unknown"))],
        };
    }
    let mut rows = subscription_quota_rows(quota, now);
    if let Some(bq) = account.backend_quota.as_ref() {
        rows.push(backend_quota_row(bq));
    }
    rows
}

fn subscription_quota_rows(quota: &tug_protocol::Quota, now: i64) -> Vec<Line> {
    let mut rows = Vec::new();
    if quota.five_hour_stated != Some(false) || quota.five_hour.used.is_some() {
        rows.push(window_row("Session", &quota.five_hour, now));
    }
    if quota.weekly_stated != Some(false) || quota.weekly.used.is_some() {
        rows.push(window_row("Weekly", &quota.weekly, now));
    }
    if quota.sonnet.used.is_some() {
        rows.push(window_row("Sonnet", &quota.sonnet, now));
    }
    if quota.fable.used.is_some() {
        rows.push(window_row("Fable", &quota.fable, now));
    }
    for scoped in &quota.scoped_weekly {
        let already_shown = (scoped.family.as_str() == "sonnet" && quota.sonnet.used.is_some())
            || (scoped.family.as_str() == "fable" && quota.fable.used.is_some());
        if !already_shown && scoped.window.used.is_some() {
            rows.push(scoped_weekly_row(scoped, now));
        }
    }
    for bucket in &quota.codex_buckets {
        rows.push(codex_bucket_row(bucket, now));
    }
    rows
}

/// Per-minute `Tokens` and `Requests` rate-limit bars plus optional third-party
/// backend quota for an API-key account.
fn api_quota_rows(api: Option<&ApiQuota>, backend: Option<&BackendQuota>, now: i64) -> Vec<Line> {
    let mut rows = Vec::new();
    if let Some(api) = api {
        for (label, limit, remaining, resets_at) in [
            (
                "Tokens",
                api.tokens_limit,
                api.tokens_remaining,
                api.resets_at,
            ),
            (
                "Input tok",
                api.input_tokens_limit,
                api.input_tokens_remaining,
                api.input_tokens_resets_at,
            ),
            (
                "Output tok",
                api.output_tokens_limit,
                api.output_tokens_remaining,
                api.output_tokens_resets_at,
            ),
            (
                "Requests",
                api.requests_limit,
                api.requests_remaining,
                api.requests_resets_at.or(api.resets_at),
            ),
        ] {
            rows.extend(api_dim_row(label, limit, remaining, resets_at, now));
        }
    }
    if let Some(bq) = backend {
        rows.push(backend_quota_row(bq));
    }
    if rows.is_empty() {
        return vec![row(
            "Quota",
            styled(Style::Gray, "API key (no rate-limit headers yet)"),
        )];
    }
    rows
}

fn backend_quota_row(bq: &BackendQuota) -> Line {
    let label = if bq.label.as_str().is_empty() {
        "Quota"
    } else {
        bq.label.as_str()
    };
    let value = match bq.utilization {
        Some(ratio) => bar(Line::new(), Some(ratio)).word(" ").text(&bq.text),
        None => Line::new().text(&bq.text),
    };
    row_dynamic(label, value)
}

fn api_dim_row(
    label: &'static str,
    limit: Option<u64>,
    remaining: Option<i64>,
    resets_at: Option<tug_protocol::Timestamp>,
    now: i64,
) -> Option<Line> {
    let limit = limit.filter(|&l| l > 0)?;
    let clamped_rem = remaining.map_or(limit, |r| r.max(0) as u64);
    let used = (1.0 - (clamped_rem as f64 / limit as f64)).clamp(0.0, 1.0);
    let value = bar(Line::new(), Some(used))
        .word(" ")
        .shown(Percent(Some(used)))
        .word(" (")
        .shown(Count(clamped_rem))
        .word("/")
        .shown(Count(limit))
        .word(" left)");
    let value = match resets_at {
        Some(reset) if reset.unix_millis() > now => {
            value.word(" reset ").shown(Span(reset.unix_millis() - now))
        }
        Some(_) | None => value,
    };
    Some(row(label, value))
}

fn scoped_weekly_row(scoped: &ScopedWeekly, now: i64) -> Line {
    let value = Line::new()
        .text(&scoped.family)
        .word(" ")
        .then(bar(Line::new(), scoped.window.used))
        .word(" ")
        .shown(Percent(scoped.window.used));
    let value = match scoped.window.resets_at {
        Some(reset) if reset.unix_millis() > now => {
            value.word(" reset ").shown(Span(reset.unix_millis() - now))
        }
        Some(_) | None => value,
    };
    row("Scoped", value)
}

fn spend_row(account: &Account) -> Option<Line> {
    let spend = account.quota.spend.as_ref()?;
    if !spend.enabled && spend.used_minor.is_none() {
        return None;
    }
    Some(row(
        "Spend",
        Line::new().text(&Text::new(&format::spend_summary(spend))),
    ))
}

fn credit_row(account: &Account, now: i64) -> Option<Line> {
    let credit = account.credit.as_ref()?;
    let text = format::credit_text(credit, now);
    let short =
        credit.error.is_some() || credit.incomplete.is_some() || credit.remaining_minor == Some(0);
    let value = if short {
        Line::new().styled(Style::Yellow, Line::new().text(&Text::new(&text)))
    } else {
        Line::new().text(&Text::new(&text))
    };
    let label = if credit.amount_minor.is_some() {
        "Credit"
    } else {
        "Spend"
    };
    Some(row(label, value))
}

fn workspace_row(account: &Account) -> Option<Line> {
    let ws = account
        .identity
        .as_ref()
        .and_then(|i| i.workspace_id.as_ref())?;
    Some(row("Workspace", Line::new().text(ws)))
}

fn upstream_row(account: &Account) -> Option<Line> {
    let upstream = account.upstream.as_ref()?;
    let mut value = Line::new().text(upstream);
    if account.is_local_upstream {
        value = value.word(" (local)");
    }
    Some(row("Upstream", value))
}

fn resets_row(account: &Account, now: i64) -> Option<Line> {
    let credits = account.quota.reset_credits?;
    if credits.available == 0 {
        return None;
    }
    Some(row(
        "Resets",
        Line::new().text(&Text::new(&format::reset_credits_summary(credits, now))),
    ))
}

fn outside_row(account: &Account) -> Option<Line> {
    let items: Vec<String> = account
        .outside_spend
        .iter()
        .filter(|(_, v)| v.state == OutsideSpendState::Measured && v.share.is_some_and(|s| s > 0.0))
        .map(|(bucket, v)| format!("{bucket} {}", Percent(v.share)))
        .collect();
    if items.is_empty() {
        return None;
    }
    Some(row(
        "Outside",
        Line::new().text(&Text::new(&items.join(", "))),
    ))
}

fn forecast_row(account: &Account, now: i64) -> Option<Line> {
    if account.forecast.is_empty() {
        return None;
    }
    let items: Vec<String> = account
        .forecast
        .iter()
        .filter_map(|(bucket, fc)| {
            let rate = fc.rate_per_hour.map(|r| format!("{:.1}%/h", r * 100.0));
            let cap = fc
                .reaches_threshold_at
                .filter(|ts| ts.unix_millis() > now)
                .map(|ts| format!("cap in {}", Span(ts.unix_millis() - now)));
            match (rate, cap) {
                (Some(r), Some(c)) => Some(format!("{bucket} {r}, {c}")),
                (Some(r), None) => Some(format!("{bucket} {r}")),
                (None, Some(c)) => Some(format!("{bucket} {c}")),
                (None, None) => None,
            }
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    Some(row(
        "Forecast",
        Line::new().text(&Text::new(&items.join(", "))),
    ))
}

fn subscription_lost_row(account: &Account) -> Option<Line> {
    let lost = account.subscription_lost.as_ref()?;
    Some(row(
        "Notice",
        Line::new().styled(
            Style::Yellow,
            Line::new()
                .text(&lost.plan)
                .word(" subscription not detected on last profile check"),
        ),
    ))
}

fn codex_bucket_row(bucket: &CodexBucket, now: i64) -> Line {
    let value = Line::new()
        .text(&bucket.name)
        .word(" ")
        .then(bar(Line::new(), Some(bucket.used)))
        .word(" ")
        .shown(Percent(Some(bucket.used)));
    let value = match bucket.resets_at {
        Some(reset) if reset.unix_millis() > now => {
            value.word(" reset ").shown(Span(reset.unix_millis() - now))
        }
        Some(_) | None => value,
    };
    row("Bucket", value)
}

fn model_denials_row(account: &Account, now: i64) -> Option<Line> {
    let active: Vec<Line> = account
        .model_denials
        .iter()
        .filter(|d| d.until.is_some_and(|u| u.unix_millis() > now))
        .map(|d| {
            let mut item = Line::new().text(&d.model);
            if let Some(until) = d.until {
                item = item
                    .word(" (")
                    .shown(Span(until.unix_millis() - now))
                    .word(")");
            }
            item
        })
        .collect();
    if active.is_empty() {
        return None;
    }
    Some(row(
        "Refused",
        Line::new().styled(Style::Yellow, Line::join(active, ", ")),
    ))
}

/// `[<bar>] <percent> reset <duration>`, the reset while it is ahead.
fn window_row(label: &'static str, window: &QuotaWindow, now: i64) -> Line {
    let value = bar(Line::new(), window.used)
        .word(" ")
        .shown(Percent(window.used));
    let value = match window.resets_at {
        Some(reset) if reset.unix_millis() > now => {
            value.word(" reset ").shown(Span(reset.unix_millis() - now))
        }
        Some(_) | None => value,
    };
    row(label, value)
}

/// `Opus <mark> Fable <mark>` for an account with a Fable reading. The marks
/// come from the server's `serves`, which is the router's own answer, so the
/// row does not work out a second one.
fn models_row(account: &Account) -> Option<Line> {
    account.quota.fable.used?;
    let cell = |family: Family| {
        let label = Line::of(family_word(family)).word(" ");
        let serves = account.serves.iter().find(|serves| serves.family == family);
        let mark = match serves.map(|serves| serves.cannot_serve) {
            None => styled(Style::Gray, "?"),
            Some(None) => styled(Style::Green, "✓"),
            Some(Some(CannotServe::CreditsRequired)) => {
                styled(Style::Red, "⊘").styled(Style::Dim, Line::of(" needs credits"))
            }
            Some(Some(_)) => styled(Style::Red, "✗"),
        };
        label.then(mark)
    };
    Some(row(
        "Models",
        Line::join([cell(Family::Opus), cell(Family::Fable)], "   "),
    ))
}

/// `switch at <percent>` for the account's own default and `switch <key>
/// <percent>` for each own entry, where the value differs from the pool's for
/// that key. An own default equal to the pool's still governs each bucket the
/// account's table does not list, ahead of the pool's entry for it, so such a
/// bucket is named where the pool's own entry differs.
fn switch_row(own: Option<&Thresholds>, pool: &Thresholds) -> Option<Line> {
    let own = own?;
    let (own_default, pool_default) = (
        own.get(ThresholdKey::Default),
        pool.get(ThresholdKey::Default),
    );
    let mut parts = Vec::new();
    if let Some(default) = own_default.filter(|default| Some(*default) != pool_default) {
        parts.push(Line::of("at ").shown(Percent(Some(default))));
    }
    let buckets = crate::settings::KEYS
        .iter()
        .filter(|(_, key, _)| *key != ThresholdKey::Default);
    for (word, key, _) in buckets {
        let in_force = own
            .get(*key)
            .or_else(|| own_default.filter(|default| Some(*default) == pool_default));
        let pools = pool.get(*key).or(pool_default);
        if let Some(value) = in_force.filter(|value| Some(*value) != pools) {
            parts.push(Line::of(word).word(" ").shown(Percent(Some(value))));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let value = Line::of("switch ").then(Line::join(parts, ", "));
    Some(row("Switch", Line::new().styled(Style::Cyan, value)))
}

/// Why the account cannot serve, in words. A refusal by the provider is named
/// whatever the first reason is, short of the operator's own disable.
pub(crate) fn blocked(account: &Account) -> Option<Line> {
    let reason = account.cannot_serve?;
    if let AccountState::Error {
        code: error,
        detail,
        link,
        remedy,
        ..
    } = &account.state
    {
        if is_refusal(*error) && reason != CannotServe::Disabled {
            // `refusalText`,: the link only when the shortened words lost it.
            let line = Line::of("refused by the provider: ").text(detail);
            let line = match link {
                Some(link) if !detail.as_str().contains(link.as_str()) => line.word(" ").text(link),
                Some(_) | None => line,
            };
            return Some(
                line.word("; once resolved, run: ")
                    .then(remedy_words(remedy.as_ref())),
            );
        }
        if reason == CannotServe::Error {
            return Some(
                Line::of("needs a new sign-in: ")
                    .text(detail)
                    .word("; run: ")
                    .then(remedy_words(remedy.as_ref())),
            );
        }
    }
    Some(Line::of(blocked_words(reason)))
}

/// The words for each reason an account cannot serve. An error has words of its
/// own in [`blocked`].
fn blocked_words(reason: CannotServe) -> &'static str {
    match reason {
        CannotServe::Disabled => "disabled by the operator",
        CannotServe::SpendCapped => "at its monthly extra-usage spend cap",
        CannotServe::Capped => "at its hard usage cap",
        CannotServe::Entitlement => {
            "the provider refused this account for its organization (cooldown)"
        }
        CannotServe::CreditsRequired => {
            "the plan needs usage credits for this model family (held, then checked again)"
        }
        CannotServe::Routing => "cannot reach its routing proxy (cooldown)",
        CannotServe::Credential => {
            "API key rejected (401 cooldown); check key or run: tug accounts set-key"
        }
        CannotServe::Billing => {
            "the provider refused billing (cooldown); check billing or buy credits"
        }
        CannotServe::Resting => "resting after a 429 from the provider",
        CannotServe::Error => "in error",
        CannotServe::Quota => "at its switch threshold",
        CannotServe::UpstreamRejected => "the provider reports its quota as rejected",
        CannotServe::AdvisorCapped => "the advisor model's weekly bucket is at its hard usage cap",
        CannotServe::AdvisorQuota => "the advisor model's weekly bucket is spent",
        CannotServe::Route => "excluded by a standing route for this model",
        CannotServe::AdvisorRoute => "excluded by a standing route for the advisor model",
        CannotServe::Reserved => "reserved for another holder",
        CannotServe::Cordoned => "cordoned by the operator (existing conversations kept)",
        CannotServe::ModelUnsupported => "its plan does not support this model",
        CannotServe::Unknown | _ => "a reason this tug does not know",
    }
}

fn allowed_models_row(account: &Account) -> Option<Line> {
    if account.allowed_models.is_empty() {
        return None;
    }
    Some(row(
        "Allowed",
        Line::join(
            account.allowed_models.iter().map(|m| Line::new().text(m)),
            ", ",
        ),
    ))
}

fn routing_row(account: &Account) -> Option<Line> {
    let route = account.routing.as_ref()?;
    Some(row("Route", Line::new().text(route)))
}

fn import_from_row(account: &Account) -> Option<Line> {
    let path = account.import_from.as_ref()?;
    Some(row("Import", Line::new().text(path)))
}

/// Explains why a `login --long-lived` row has no plan or background usage
/// reads.
fn token_row(account: &Account) -> Option<Line> {
    let login = account.login.as_ref()?;
    if !login.long_lived {
        return None;
    }
    Some(row(
        "Token",
        Line::of(
            "long-lived, inference only: plan and usage are not read, quota is taken from \
             response headers",
        ),
    ))
}

fn ends_row(account: &Account, now: i64) -> Option<Line> {
    let ts = account.ends_at?;
    let desc = tug_config::describe_ends_at_utc(
        tug_domain::Time::from_millis(ts.unix_millis()),
        tug_domain::Time::from_millis(now),
    );
    let style = if ts.unix_millis() <= now {
        Style::Dim
    } else {
        Style::Yellow
    };
    Some(row(
        "Ends",
        Line::new().styled(style, Line::new().text(&Text::new(&desc))),
    ))
}

fn caps_row(account: &Account) -> Option<Line> {
    let mut parts = Vec::new();
    if let Some(cap) = &account.max_usage {
        let mut entries = Vec::new();
        for (label, value) in [
            ("all", cap.all),
            ("default", cap.default),
            ("5h", cap.unified5h),
            ("7d", cap.unified7d),
            ("sonnet", cap.unified7d_sonnet),
            ("fable", cap.unified7d_fable),
            ("tokens", cap.tokens),
            ("requests", cap.requests),
        ] {
            if let Some(v) = value {
                entries.push(format!("{label} {}", Percent(Some(v))));
            }
        }
        if !entries.is_empty() {
            parts.push(format!("usage {}", entries.join(", ")));
        }
    }
    if let Some(spend) = account.max_spend {
        parts.push(format!("spend ${spend:.2}"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(row("Caps", Line::new().text(&Text::new(&parts.join("; ")))))
}

fn extra_usage_row(account: &Account) -> Option<Line> {
    if !account.allow_extra_usage && !account.on_extra_usage {
        return None;
    }
    let label = if account.on_extra_usage {
        let tier = account
            .fallback_tier
            .map_or("active", tug_protocol::FallbackTier::as_str);
        format!("active ({tier})")
    } else if account.prefer_extra_usage {
        "allowed (prefer)".to_owned()
    } else {
        "allowed".to_owned()
    };
    Some(row(
        "Extra",
        Line::new().styled(Style::Yellow, Line::new().text(&Text::new(&label))),
    ))
}

/// Whether an account's error is the provider's refusal of the account,
/// which a new sign-in does not repair. Every other error is a login that
/// needs a new sign-in.
pub(crate) fn is_refusal(code: AccountErrorCode) -> bool {
    match code {
        AccountErrorCode::VerificationRequired
        | AccountErrorCode::AccountOnHold
        | AccountErrorCode::OrganizationOnHold
        | AccountErrorCode::OrganizationDisabled
        | AccountErrorCode::RestrictedRegimeEndpoint
        | AccountErrorCode::IpNotInAllowedRange => true,
        AccountErrorCode::RefreshRejected
        | AccountErrorCode::CredentialRejected
        | AccountErrorCode::Unknown
        | _ => false,
    }
}

/// The command that repairs an account, `tug login` when the server named none.
fn remedy_words(remedy: Option<&Text>) -> Line {
    match remedy {
        Some(remedy) => Line::new().text(remedy),
        None => Line::of("tug login"),
    }
}

/// The provider's denials of the organization's sign-ins.
fn denied_row(account: &Account, now: i64) -> Option<Line> {
    let denial = account.entitlement.as_ref()?;
    let message = match &denial.detail {
        Some(detail) if !detail.is_empty() => Line::new().text(detail),
        Some(_) | None => Line::of("sign-ins denied for the organization"),
    };
    let ago = Ago(now - denial.since.unix_millis());
    let when = if denial.count > 1 {
        Line::of("(")
            .shown(denial.count)
            .word(" in a row, first ")
            .shown(ago)
            .word(")")
    } else {
        Line::of("(").shown(ago).word(")")
    };
    Some(row(
        "Denied",
        Line::new()
            .styled(Style::Yellow, message)
            .word(" ")
            .styled(Style::Dim, when),
    ))
}

/// Each family held off the account for usage credits.
fn credits_row(account: &Account, now: i64) -> Option<Line> {
    if account.credits.is_empty() {
        return None;
    }
    let holds = account.credits.iter().map(|hold| {
        let why = match hold.reason {
            CreditsReason::NotInPlan => " not in plan",
            CreditsReason::AllowanceSpent => " included allowance spent",
            CreditsReason::Unknown | _ => " held",
        };
        let line = Line::of(family_word(hold.family))
            .word(why)
            .word(" (usage credits required; ");
        let line = match hold.until {
            Some(until) if until.unix_millis() > now => line
                .word("checked again in ")
                .shown(Span(until.unix_millis() - now)),
            Some(_) | None => line.word("checked again on the next request"),
        };
        line.word(")")
    });
    Some(row(
        "Credits",
        Line::new().styled(Style::Yellow, Line::join(holds, ", ")),
    ))
}

/// Formats the sessions currently placed on `account`.
///
/// Shows up to five entries (8-character ID prefix and title), summarizing any
/// remaining sessions as a count.
fn sessions_row(account: &Account, list: &SessionList) -> Option<Line> {
    let on: Vec<&Session> = list
        .sessions
        .iter()
        .filter(|session| {
            session
                .models
                .iter()
                .any(|model| model.account.as_ref().is_some_and(|on| on.id == account.id))
        })
        .collect();
    if on.is_empty() {
        return None;
    }
    let mut named: Vec<Line> = on
        .iter()
        .take(SESSIONS_SHOWN)
        .map(|session| short_id(session).word(" ").then(title(session)))
        .collect();
    if on.len() > SESSIONS_SHOWN {
        named.push(
            Line::of("and ")
                .shown(on.len() - SESSIONS_SHOWN)
                .word(" more"),
        );
    }
    Some(row("Sessions", Line::join(named, ", ")))
}

/// The first eight characters of a session's ID.
pub(crate) fn short_id(session: &Session) -> Line {
    let start: String = session.id.as_str().chars().take(8).collect();
    Line::new().text(&Text::new(&start))
}

/// A session's title, or `(no title)`.
pub(crate) fn title(session: &Session) -> Line {
    match &session.title {
        Some(title) => Line::new().text(title),
        None => Line::of("(no title)"),
    }
}

/// When the refresh token lapses, with no error to say more, and what holds the
/// login's renewals back.
fn login_row(account: &Account, now: i64) -> Option<Line> {
    let login = account.login.as_ref()?;
    let in_error = matches!(account.state, AccountState::Error { .. });
    let mut parts = Vec::new();
    if !in_error {
        if login.long_lived {
            parts.push(long_lived_expiry(
                account,
                login.expires_at.unix_millis() - now,
            ));
        } else if let Some(lapse) = login.refresh_expires_at {
            parts.push(refresh_expiry(account.provider, lapse.unix_millis() - now));
        }
    }
    if let Some(until) = login.held_until.filter(|until| until.unix_millis() > now) {
        parts.push(
            Line::of("renewals wait ")
                .shown(Span(until.unix_millis() - now))
                .word(" after a failure"),
        );
    }
    if login.unsaved {
        parts.push(Line::of("renewed tokens are not on disk yet"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(row("Login", Line::join(parts, "; ")))
}

fn expiry_phrase(noun: &'static str, left: i64) -> Line {
    let days = left / DAY;
    match left {
        ..=0 => Line::of(noun).word(" expired"),
        _ if days < 1 => Line::of(noun).word(" expires in less than a day"),
        _ => Line::of(noun)
            .word(" expires in ")
            .shown(days.unsigned_abs())
            .word(if days == 1 { " day" } else { " days" }),
    }
}

fn refresh_expiry(provider: Provider, left: i64) -> Line {
    let words = expiry_phrase("refresh token", left);
    if left <= LOGIN_WARN {
        let cmd = if provider == Provider::Codex {
            "; run: tug login --codex"
        } else {
            "; run: tug login"
        };
        Line::new().styled(Style::Yellow, words.word(cmd))
    } else {
        words
    }
}

fn long_lived_expiry(account: &Account, left: i64) -> Line {
    let words = expiry_phrase("long-lived token", left);
    if left <= LONG_LIVED_WARN {
        Line::new().styled(
            Style::Yellow,
            words
                .word("; run: tug login --long-lived --name ")
                .text(&account.name),
        )
    } else {
        words
    }
}

/// Active permanent reservations for the head `Reserved` row.
fn reserved_head(list: Option<&ReservationList>, now: i64) -> Option<Line> {
    let items: Vec<Line> = list?
        .reservations
        .iter()
        .filter(|r| r.permanent)
        .map(|r| format_reservation(r, now))
        .collect();
    (!items.is_empty()).then(|| Line::join(items, ", "))
}

fn format_reservation(res: &Reservation, now: i64) -> Line {
    let mut line = account_name(&res.account);
    if !res.models.is_empty() {
        line = line
            .word(" (")
            .then(Line::join(
                res.models.iter().map(|m| Line::new().text(m)),
                ", ",
            ))
            .word(")");
    }
    let holder = match &res.holder {
        RuleHolder::Session { session } => Line::of("session ").text(session),
        RuleHolder::Launch { launch } => Line::of("launch ").shown(*launch),
        RuleHolder::Profile { profile } => Line::of("profile ").text(profile),
        RuleHolder::Unknown | _ => Line::of("another holder"),
    };
    line = line.word(" for ").then(holder);
    let mut notes = Vec::new();
    if res.others == ReserveOthers::Overflow {
        notes.push(Line::of("overflow"));
    }
    notes.push(Line::of("last seen ").shown(Ago(now - res.last_seen_at.unix_millis())));
    line.word(" (").then(Line::join(notes, ", ")).word(")")
}

/// Standing `model.never` patterns for the head `Blocked` row.
fn blocked_models_head(list: Option<&RuleList>) -> Option<Line> {
    let patterns: Vec<Line> = list?
        .rules
        .iter()
        .filter(|r| matches!(r.scope, RuleScope::Standing { .. }))
        .filter_map(|r| r.model.as_ref())
        .filter(|m| m.kind == ModelChoiceKind::Never)
        .flat_map(|m| m.patterns.iter().map(|p| Line::new().text(p)))
        .collect();
    (!patterns.is_empty()).then(|| Line::join(patterns, ", "))
}

/// Standing routing rules with shadowed markers and target preview for the head
/// `Routing` row.
fn routing_head(list: Option<&RuleList>) -> Option<Line> {
    let items: Vec<Line> = list?
        .rules
        .iter()
        .filter_map(format_standing_route)
        .collect();
    (!items.is_empty()).then(|| Line::join(items, ", "))
}

fn format_standing_route(rule: &Rule) -> Option<Line> {
    let RuleScope::Standing { name } = &rule.scope else {
        return None;
    };
    if rule.accounts.is_none() && rule.bucket.is_none() {
        return None;
    }
    let mut line = Line::new().text(name);
    if !rule.when.models.is_empty() {
        line = line
            .word(" (")
            .then(Line::join(
                rule.when.models.iter().map(|m| Line::new().text(m)),
                ", ",
            ))
            .word(")");
    }
    if rule.shadowed {
        line = line.word(" [shadowed]");
    } else if let Some(target) = &rule.target {
        line = line.word(" -> ").then(account_name(target));
    }
    Some(line)
}

/// Active session and launch account pins for the head `Pinned` row.
fn pinned_head(list: Option<&RuleList>) -> Option<Line> {
    let items: Vec<Line> = list?.rules.iter().filter_map(format_pin).collect();
    (!items.is_empty()).then(|| Line::join(items, ", "))
}

fn format_pin(rule: &Rule) -> Option<Line> {
    if rule.reserve.is_some() {
        return None;
    }
    let accounts = rule.accounts.as_ref()?;
    let scope = match &rule.scope {
        RuleScope::Session { session } => {
            let short: String = session.as_str().chars().take(8).collect();
            Line::new().text(&Text::new(&short))
        }
        RuleScope::Launch { launch } => Line::of("launch ").shown(*launch),
        RuleScope::Profile { .. } | RuleScope::Standing { .. } | RuleScope::Unknown | _ => {
            return None;
        }
    };
    let mut line = scope
        .word(" -> ")
        .then(Line::join(accounts.accounts.iter().map(account_name), ", "));
    if !rule.when.models.is_empty() {
        line = line
            .word(" (")
            .then(Line::join(
                rule.when.models.iter().map(|m| Line::new().text(m)),
                ", ",
            ))
            .word(")");
    }
    Some(line)
}

/// Per-account `Cordoned` row when the account is cordoned.
fn cordoned_row(account: &Account, now: i64) -> Option<Line> {
    let at = account.cordoned_at?;
    let mut line = Line::of("cordoned ")
        .shown(Ago(now - at.unix_millis()))
        .word(", ")
        .shown(account.cordon_remaining)
        .word(" remaining");
    if account.cordon_remaining == 0 {
        line = line.word(" (safe to disable or remove)");
    }
    Some(row("Cordoned", Line::new().styled(Style::Yellow, line)))
}

/// Per-account 7-day `Usage` row when the usage summary has recorded traffic
/// for this account.
fn usage_row(account: &Account, summary: Option<&UsageSummary>) -> Option<Line> {
    let key = account.id.to_string();
    let entry = summary?
        .rows
        .iter()
        .find(|r| r.key.as_str() == key && r.totals.requests > 0)?;
    let totals = entry.totals;
    let mut value = Line::of("7d: ")
        .then(format::counted(totals.requests, "request", "requests"))
        .word(", ")
        .shown(Count(totals.tokens))
        .word(" tok");
    if totals.cost_micro > 0 {
        value = value.word(", est. ").shown(Usd(totals.cost_micro));
    }
    Some(row("Usage", value))
}

#[cfg(test)]
mod tests;
