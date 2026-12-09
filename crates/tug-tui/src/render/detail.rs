//! Detail pane renderer for the row under the active cursor.
//!
//! Draws additional metadata from the control API without repeating percentages
//! already shown in the pool row. On the narrow width tier, where pool rows
//! show compact percentages only, the detail pane renders the selected
//! account's quota bars.

use tug_protocol::{
    Account, AccountChoiceKind, AccountState, AuthKind, CannotServe, ModelChoiceKind,
    OnUnavailable, ResetGrant, ResetGrantKind, Rule, RuleEnd, RuleScope, Session, ThresholdKey,
};

use super::{Palette, Role, Row, key_value, title_rule};
use crate::layout::{BarCell, DETAIL_BAR_W, Tier};
use crate::pool::{
    SendChoice, SendTarget, Status, api_rate_summary, cannot_words, credit_tag, cycle_spend_words,
    group_windows, pays_per_request, plan_tag, reading, routes_to, send_choices, status,
    usage_cost, usage_words,
};
use crate::state::{Confirm, Focus, Mode, State, View, error_words, provider_label};
use crate::text::{
    align_right_cols, format_ago, format_clock, format_clock_utc, format_reset, pad_right_cols,
    sanitize_line, short_session_id, truncate_cols,
};

/// Label column of the detail pane.
const LABEL_W: usize = 9;
/// Where the right column starts on the wide tier.
const RIGHT_AT: usize = 80;
/// Label width in the send sheet.
const CHOICE_W: usize = 22;

/// The pane's title rule and the lines under it.
pub(super) struct Detail {
    pub(super) title: Row,
    pub(super) lines: Vec<Row>,
    /// The line that must stay on screen when the pane is short.
    pub(super) focus: Option<usize>,
}

/// The detail of the row under the active cursor, if there is one.
pub(super) fn detail(
    state: &State,
    cols: usize,
    tier: Tier,
    now_ms: i64,
    palette: Palette,
) -> Option<Detail> {
    let ctx = Ctx {
        state,
        cols,
        tier,
        now_ms,
        palette,
    };
    match &state.mode {
        Mode::Send(ui) => send_sheet(&ctx, ui.account, ui.choice),
        Mode::Resets(ui) => resets_sheet(&ctx, ui.account, ui.choice),
        Mode::Confirm(confirm) => confirm_lines(&ctx, confirm),
        Mode::Dashboard
        | Mode::Prompt(_)
        | Mode::Help
        | Mode::Settings(_)
        | Mode::AddAccount(_)
        | Mode::SignIn(_) => match (state.focus, state.view) {
            (Focus::Feed, View::Sessions) => {
                state.cursor_session().map(|s| session_detail(&ctx, s))
            }
            (Focus::Feed, View::Rules) => state.cursor_rule().map(|r| rule_detail(&ctx, r)),
            (Focus::Pool, View::Activity | View::Sessions | View::Rules)
            | (Focus::Feed, View::Activity) => state
                .cursor_account(now_ms)
                .map(|a| account_detail(&ctx, a)),
        },
    }
}

struct Ctx<'a> {
    state: &'a State,
    cols: usize,
    tier: Tier,
    now_ms: i64,
    palette: Palette,
}

impl Ctx<'_> {
    fn row(&self) -> Row {
        Row::new(self.palette)
    }

    fn text(&self, text: impl Into<String>, role: Role) -> Row {
        let mut row = self.row();
        row.add(text, role);
        row
    }

    fn line(&self, label: &str, value: Row) -> Row {
        let width = if self.tier == Tier::Narrow {
            LABEL_W - 1
        } else {
            LABEL_W
        };
        key_value(label, width, value, self.palette)
    }

    fn title(&self, title: &str, right: Option<String>) -> Row {
        let right = right
            .filter(|r| !r.is_empty())
            .map(|r| self.text(r, Role::Quiet));
        let room = self
            .cols
            .saturating_sub(4 + right.as_ref().map_or(0, |r| r.width() + 3));
        title_rule(
            self.cols,
            &truncate_cols(title, room),
            Role::YouBold,
            right,
            self.palette,
        )
    }
}

fn name_of(account: &Account) -> String {
    sanitize_line(account.name.as_str(), 64)
}

// ---------------------------------------------------------------- account

fn account_detail(ctx: &Ctx<'_>, account: &Account) -> Detail {
    let title = ctx.title(&name_of(account), account_title_right(ctx, account));
    let lines = match ctx.tier {
        Tier::Wide => {
            let left = account_left(ctx, account);
            let right = account_right(ctx, account);
            let n = left.len().max(right.len());
            (0..n)
                .map(|i| {
                    let mut row = left.get(i).cloned().unwrap_or_else(|| ctx.row());
                    if let Some(r) = right.get(i) {
                        let cut = truncate_row(row, RIGHT_AT - 2, ctx.palette);
                        row = cut;
                        row.pad_to(RIGHT_AT - 2).join(r.clone());
                    }
                    row
                })
                .collect()
        }
        Tier::Medium => account_left(ctx, account).into_iter().take(2).collect(),
        Tier::Narrow => {
            let mut lines = narrow_bars(ctx, account);
            lines.extend(account_left(ctx, account).into_iter().take(2));
            lines.extend(account_right(ctx, account).into_iter().take(1));
            lines
        }
    };
    Detail {
        title,
        lines,
        focus: None,
    }
}

fn truncate_row(row: Row, cols: usize, palette: Palette) -> Row {
    if row.width() <= cols {
        return row;
    }
    let line = row.cut(cols);
    let mut out = Row::new(palette);
    for span in line.spans {
        out.spans.push(span.clone());
        out.width += crate::text::display_width(span.content.as_ref());
    }
    out
}

fn account_title_right(ctx: &Ctx<'_>, account: &Account) -> Option<String> {
    let org = account
        .identity
        .as_ref()
        .and_then(|i| i.org_name.as_ref().or(i.org_uuid.as_ref()))
        .map(|o| sanitize_line(o.as_str(), 32));
    let plan = plan_tag(ctx.state, account);
    let parts: Vec<String> = match ctx.tier {
        Tier::Wide => org
            .into_iter()
            .chain(plan)
            .chain(Some(format!("priority {}", account.priority)))
            .collect(),
        Tier::Medium => org.into_iter().chain(plan).collect(),
        Tier::Narrow => plan.into_iter().collect(),
    };
    Some(parts.join(" · "))
}

/// `now`, `resets` or `fix`, `routes` or `last`, then `usage` and `limits`.
fn account_left(ctx: &Ctx<'_>, account: &Account) -> Vec<Row> {
    let mut out = vec![ctx.line("now", now_value(ctx, account))];
    if let AccountState::Error { remedy, .. } = &account.state {
        if let Some(fix) = remedy {
            out.push(ctx.line(
                "fix",
                ctx.text(sanitize_line(fix.as_str(), 128), Role::Plain),
            ));
        }
        out.push(ctx.line("last", ctx.text(last_reading(ctx, account), Role::Plain)));
        return out;
    }
    if ctx.tier != Tier::Narrow
        && let Some(resets) = resets_value(ctx, account)
    {
        out.push(ctx.line("resets", ctx.text(resets, Role::Plain)));
    }
    out.push(ctx.line("routes", routes_value(ctx, account)));
    if ctx.tier != Tier::Narrow {
        if let Some(usage) = usage_value(ctx, account) {
            out.push(ctx.line("usage", ctx.text(usage, Role::Plain)));
        }
        if let Some(rate) = account.quota.api.as_ref().and_then(api_rate_summary) {
            out.push(ctx.line("limits", ctx.text(format!("{rate} per min"), Role::Plain)));
        }
    }
    out
}

/// The last 7 days. A direct API key spent the money, so it comes first.
/// A subscription spent none, so its traffic is priced last and the line
/// says by whose prices.
fn usage_value(ctx: &Ctx<'_>, account: &Account) -> Option<String> {
    let totals = ctx.state.account_usage.get(&account.id)?;
    let mut text = usage_words(account, totals)?;
    if !pays_per_request(account)
        && account.upstream.is_none()
        && let Some(cost) = usage_cost(totals)
    {
        text.push_str(&format!(" · {cost} at API prices"));
    }
    Some(text)
}

fn now_value(ctx: &Ctx<'_>, account: &Account) -> Row {
    let st = status(ctx.state, account);
    if let (Status::Serving | Status::Ready, Some(reason)) = (st, account.cannot_serve) {
        return ctx.text(
            format!("can't serve · {}", cannot_words(reason)),
            Role::Watch,
        );
    }
    match st {
        Status::Serving => ctx.text(
            serving_words(ctx, account).unwrap_or_else(|| "serving".to_owned()),
            Role::Plain,
        ),
        // A route can place sessions on an account that is not its
        // provider's current one.
        Status::Ready => ctx.text(
            serving_words(ctx, account).unwrap_or_else(|| "ready".to_owned()),
            Role::Plain,
        ),
        Status::Off => ctx.text("off · d turns it on", Role::Quiet),
        Status::Full => ctx.text(full_words(ctx, account), Role::Stop),
        Status::Resting(until) => ctx.text(
            format!(
                "rate limited · back at {}",
                format_clock_utc(until, ctx.now_ms)
            ),
            Role::Watch,
        ),
        Status::Draining(left) => {
            let left = match left {
                0 => "no conversations left".to_owned(),
                1 => "1 conversation left".to_owned(),
                n => format!("{n} conversations left"),
            };
            ctx.text(format!("cordoned · {left} · c uncordons"), Role::Watch)
        }
        Status::Error => error_now(ctx, account),
    }
}

/// `full · week and fable hit the limit`: the windows at their switch
/// threshold, by the names their columns carry.
fn full_words(ctx: &Ctx<'_>, account: &Account) -> String {
    if account.cannot_serve == Some(CannotServe::UpstreamRejected) {
        return format!("full · {}", cannot_words(CannotServe::UpstreamRejected));
    }
    let full: Vec<&str> = group_windows(ctx.state, account.provider, &[account])
        .into_iter()
        .filter(|&key| reading(ctx.state, account, key, ctx.now_ms).is_some_and(|r| r.full))
        .map(|key| key.label())
        .collect();
    match full.as_slice() {
        [] => format!("full · {}", cannot_words(CannotServe::Quota)),
        [one] => format!("full · {one} hit the limit"),
        [first, second] => format!("full · {first} and {second} hit the limit"),
        many => format!("full · {} hit the limit", many.join(", ")),
    }
}

fn error_now(ctx: &Ctx<'_>, account: &Account) -> Row {
    let mut row = ctx.row();
    if let AccountState::Error {
        code,
        detail,
        since,
        ..
    } = &account.state
    {
        let mut text = "error".to_owned();
        if let Some(at) = since {
            text.push_str(&format!(
                " since {}",
                format_clock_utc(at.unix_millis(), ctx.now_ms)
            ));
        }
        text.push_str(" · ");
        let detail = sanitize_line(detail.as_str(), 96);
        text.push_str(if detail.is_empty() {
            error_words(*code)
        } else {
            &detail
        });
        row.add(text, Role::Stop);
    }
    row
}

/// The sessions placed on the account: `serving 2 sessions · 01a234 opus-5-5`,
/// or `None` when no session is on it.
fn serving_words(ctx: &Ctx<'_>, account: &Account) -> Option<String> {
    let on: Vec<(&Session, String)> = ctx
        .state
        .sessions
        .iter()
        .filter(|s| s.active)
        .filter_map(|s| {
            s.models
                .iter()
                .find(|m| m.account.as_ref().is_some_and(|a| a.id == account.id))
                .map(|m| (s, sanitize_line(m.model.as_str(), 24)))
        })
        .collect();
    let mut text = match on.len() {
        0 => return None,
        1 => "serving 1 session".to_owned(),
        n => format!("serving {n} sessions"),
    };
    if ctx.tier == Tier::Narrow {
        return Some(text);
    }
    for (session, model) in on.iter().take(3) {
        text.push_str(&format!(
            " · {} {model}",
            short_session_id(session.id.as_str())
        ));
    }
    Some(text)
}

fn resets_value(ctx: &Ctx<'_>, account: &Account) -> Option<String> {
    let keys = group_windows(ctx.state, account.provider, &[account]);
    let parts: Vec<String> = keys
        .iter()
        .filter_map(|&key| {
            let r = reading(ctx.state, account, key, ctx.now_ms)?;
            let at = r.resets_at_ms.filter(|&at| at > ctx.now_ms)?;
            Some(format!("{} {}", key.label(), format_clock(at, ctx.now_ms)))
        })
        .collect();
    (!parts.is_empty()).then(|| format!("{} UTC", parts.join(" · ")))
}

fn last_reading(ctx: &Ctx<'_>, account: &Account) -> String {
    let seen = [
        account.quota.five_hour.seen_at,
        account.quota.weekly.seen_at,
        account.quota.fable.seen_at,
    ]
    .into_iter()
    .flatten()
    .map(|t| t.unix_millis())
    .max();
    let mut text = seen.map_or_else(
        || "no quota read yet".to_owned(),
        |at| format!("quota read {}", format_clock_utc(at, ctx.now_ms)),
    );
    for key in group_windows(ctx.state, account.provider, &[account]) {
        let shown = reading(ctx.state, account, key, ctx.now_ms)
            .and_then(|r| r.used)
            .map_or_else(|| "–".to_owned(), |u| format!("{:.0}%", u * 100.0));
        text.push_str(&format!(" · {} {shown}", key.label()));
    }
    text
}

/// What is routed to the account: all of its provider's traffic when it is
/// the current one, then each route by name, as `▸ fable · ▸ sonnet reqs`.
fn routes_value(ctx: &Ctx<'_>, account: &Account) -> Row {
    let mut row = ctx.row();
    let current = ctx.state.is_current(account.id);
    if current {
        row.add(
            format!("all {} traffic", provider_label(account.provider)),
            Role::Plain,
        );
    }
    let mut routed = false;
    for route in routes_to(ctx.state, account.id) {
        if row.width() > 0 {
            row.add(" · ", Role::Quiet);
        }
        let name = sanitize_line(route.name.as_str(), 24);
        row.add("▸", Role::Mark(route.color))
            .add(format!(" {name}"), Role::Plain);
        routed = true;
    }
    if routed {
        row.add(" reqs", Role::Plain);
    }
    if row.width() == 0 {
        row.add("nothing right now", Role::Quiet);
    }
    row
}

/// `sign-in`, `switch`, `models`, and what the account's kind adds.
fn account_right(ctx: &Ctx<'_>, account: &Account) -> Vec<Row> {
    let mut out = vec![ctx.line("sign-in", sign_in_value(ctx, account))];
    if ctx.tier == Tier::Narrow {
        return out;
    }
    out.push(ctx.line("switch", ctx.text(switch_words(ctx, account), Role::Plain)));
    if !account.allowed_models.is_empty() {
        let only: Vec<String> = account
            .allowed_models
            .iter()
            .take(4)
            .map(|pattern| sanitize_line(pattern.as_str(), 24))
            .collect();
        out.push(ctx.line(
            "models",
            ctx.text(format!("only {}", only.join(", ")), Role::Plain),
        ));
    }
    let recent: Vec<String> = account
        .recent_models
        .iter()
        .take(3)
        .map(|m| {
            format!(
                "{} {}",
                sanitize_line(m.model.as_str(), 24),
                format_ago(m.at.unix_millis(), ctx.now_ms)
            )
        })
        .collect();
    append_upstream_and_credit(ctx, account, &mut out);
    if let Some(banked) = banked_resets_row(ctx, account) {
        out.push(ctx.line("banked", banked));
    }
    if let Some(route) = account.routing.as_ref() {
        out.push(ctx.line(
            "route",
            ctx.text(
                format!("via {}", sanitize_line(route.as_str(), 64)),
                Role::Plain,
            ),
        ));
    }
    if let Some(path) = account.import_from.as_ref() {
        out.push(ctx.line(
            "import",
            ctx.text(sanitize_line(path.as_str(), 64), Role::Plain),
        ));
    }
    if !recent.is_empty() {
        out.push(ctx.line("recent", ctx.text(recent.join(" · "), Role::Plain)));
    }
    out
}

/// Where the pool moves off the account: a share of a quota window, or for
/// an API key a share of its per-minute limit.
fn switch_words(ctx: &Ctx<'_>, account: &Account) -> String {
    if pays_per_request(account) {
        let at = ctx.state.threshold_for(account, ThresholdKey::Tokens);
        return format!("at {:.0}% of a per-minute limit", at * 100.0);
    }
    let at = ctx.state.threshold_for(account, ThresholdKey::Default);
    format!("at {:.0}% used", at * 100.0)
}

fn append_upstream_and_credit(ctx: &Ctx<'_>, account: &Account, out: &mut Vec<Row>) {
    if let Some(upstream) = account.upstream.as_ref() {
        let suffix = if account.is_local_upstream {
            " (local)"
        } else {
            ""
        };
        out.push(ctx.line(
            "upstream",
            ctx.text(
                format!("{}{suffix}", sanitize_line(upstream.as_str(), 56)),
                Role::Plain,
            ),
        ));
    }
    if let Some(credit) = account.credit.as_ref() {
        out.push(credit_detail_row(ctx, credit));
    }
    if let Some(bq) = account.backend_quota.as_ref() {
        out.push(ctx.line(
            "backend",
            ctx.text(
                format!(
                    "{}: {}",
                    sanitize_line(bq.label.as_str(), 16),
                    sanitize_line(bq.text.as_str(), 64)
                ),
                Role::Plain,
            ),
        ));
    }
    if let Some(ws) = account
        .identity
        .as_ref()
        .and_then(|i| i.workspace_id.as_ref())
    {
        out.push(ctx.line("ws", ctx.text(sanitize_line(ws.as_str(), 48), Role::Plain)));
    }
}

fn credit_detail_row(ctx: &Ctx<'_>, credit: &tug_protocol::AccountCredit) -> Row {
    let prepaid = credit.amount_minor.is_some();
    let mut text = cycle_spend_words(credit).unwrap_or_else(|| credit_tag(credit));
    if let Some(ws) = credit.workspace_id.as_ref() {
        text.push_str(&format!(" · ws {}", sanitize_line(ws.as_str(), 32)));
    }
    if let Some(reset) = format_reset(credit.cycle_end.unix_millis(), ctx.now_ms) {
        text.push_str(&if prepaid {
            format!(" · renews in {reset}")
        } else {
            format!(" · next cycle in {reset}")
        });
    }
    if let Some(err) = credit.error.as_ref() {
        text.push_str(&format!(" · {}", sanitize_line(err.message.as_str(), 48)));
    }
    let unread = if credit.amount_minor.is_some() {
        credit.remaining_minor.is_none()
    } else {
        credit.spent_minor.is_none()
    };
    let role = if credit.remaining_minor == Some(0) || (unread && credit.error.is_some()) {
        Role::Stop
    } else if credit.error.is_some() || credit.incomplete.is_some() {
        Role::Watch
    } else {
        Role::Plain
    };
    let label = if prepaid { "credit" } else { "spend" };
    ctx.line(label, ctx.text(text, role))
}

fn sign_in_value(ctx: &Ctx<'_>, account: &Account) -> Row {
    if let AccountState::Error { code, since, .. } = &account.state {
        let words = error_words(*code);
        let mut text = words.strip_prefix("sign-in ").unwrap_or(words).to_owned();
        if let Some(at) = since {
            text.push_str(&format!(
                " {} ago",
                format_ago(at.unix_millis(), ctx.now_ms)
            ));
        }
        return ctx.text(text, Role::Stop);
    }
    if account.auth_kind == AuthKind::ApiKey {
        if let Some(until) = account.credential_until
            && until.unix_millis() > ctx.now_ms
        {
            let left = format_reset(until.unix_millis(), ctx.now_ms)
                .unwrap_or_else(|| "shortly".to_owned());
            return ctx.text(format!("API key rejected · retry in {left}"), Role::Watch);
        }
        return ctx.text("API key", Role::Plain);
    }
    let Some(login) = account.login.as_ref() else {
        return ctx.text("no sign-in on file", Role::Quiet);
    };
    let left = |at: tug_protocol::Timestamp| {
        let ms = at.unix_millis();
        format_reset(ms, ctx.now_ms).map(|short| days_words(ms - ctx.now_ms).unwrap_or(short))
    };
    if login.long_lived {
        let remaining_ms = login.expires_at.unix_millis() - ctx.now_ms;
        let (mut text, role) = match left(login.expires_at) {
            Some(l) if remaining_ms <= 14 * 86_400_000 => {
                (format!("long-lived · expires in {l}"), Role::Watch)
            }
            Some(l) => (format!("long-lived · expires in {l}"), Role::Plain),
            None => ("long-lived · expired".to_owned(), Role::Stop),
        };
        if login.unsaved {
            text.push_str(" · unsaved");
        }
        return ctx.text(text, role);
    }
    let mut text = match (login.renewable, login.refresh_expires_at) {
        // The refresh token has a stated end, and the sign-in lasts until it.
        (true, Some(end)) => left(end).map_or_else(
            || "lapsed · sign in again".to_owned(),
            |l| format!("good for {l}"),
        ),
        // No stated end: the server renews the token as it runs out.
        (true, None) => "renews itself".to_owned(),
        (false, _) => left(login.expires_at).map_or_else(
            || "expired · no renewal".to_owned(),
            |l| format!("expires in {l} · no renewal"),
        ),
    };
    if login.unsaved {
        text.push_str(" · unsaved");
    }
    ctx.text(text, Role::Plain)
}

fn days_words(ms: i64) -> Option<String> {
    let days = ms / 86_400_000;
    (days >= 2).then(|| format!("{days} days"))
}

fn narrow_bars(ctx: &Ctx<'_>, account: &Account) -> Vec<Row> {
    if matches!(account.state, AccountState::Error { .. }) {
        return Vec::new();
    }
    group_windows(ctx.state, account.provider, &[account])
        .into_iter()
        .filter_map(|key| reading(ctx.state, account, key, ctx.now_ms).map(|r| (key, r)))
        .map(|(key, r)| {
            let mut bar = ctx.row();
            for cell in r.bar(DETAIL_BAR_W, ctx.now_ms) {
                let role = match cell {
                    BarCell::Fill | BarCell::FillTick => Role::Plain,
                    BarCell::TrackTick => Role::Plain,
                    BarCell::Track => Role::Quiet,
                };
                bar.add(cell.glyph().to_string(), role);
            }
            let pct = r
                .used
                .map_or_else(|| "–".to_owned(), |u| format!("{:.0}%", u * 100.0));
            let left = r
                .resets_at_ms
                .and_then(|at| format_reset(at, ctx.now_ms))
                .unwrap_or_default();
            bar.add(format!(" {}", align_right_cols(&pct, 4)), Role::Plain)
                .add(format!("  {}", align_right_cols(&left, 5)), Role::Quiet);
            let mut row = ctx.row();
            row.add("  ", Role::Plain)
                .add(pad_right_cols(key.label(), LABEL_W - 1), Role::Quiet)
                .join(bar);
            row
        })
        .collect()
}

// ---------------------------------------------------------------- send

fn send_sheet(ctx: &Ctx<'_>, account_id: u64, choice: usize) -> Option<Detail> {
    let account = ctx.state.account(account_id)?;
    let title = ctx.title(
        &format!("Send traffic to {}", name_of(account)),
        (ctx.tier != Tier::Narrow).then(|| "nothing moves until you apply".to_owned()),
    );
    let lines = send_choices(ctx.state, account, ctx.now_ms)
        .iter()
        .enumerate()
        .map(|(i, c)| choice_line(ctx, account, c, i == choice))
        .collect();
    Some(Detail {
        title,
        lines,
        focus: Some(choice),
    })
}

fn choice_line(ctx: &Ctx<'_>, account: &Account, choice: &SendChoice, selected: bool) -> Row {
    let mut row = ctx.row();
    if selected {
        row.add("  ", Role::Plain)
            .add("▸", Role::You)
            .add(" ", Role::Plain);
    } else {
        row.gap(4);
    }
    let label = choice_label(ctx, account, choice.target);
    let label_w = if ctx.tier == Tier::Narrow {
        18
    } else {
        CHOICE_W
    };
    let label_role = match (&choice.blocked, selected) {
        (Some(_), _) => Role::Quiet,
        (None, true) => Role::Bold,
        (None, false) => Role::Plain,
    };
    row.add(pad_right_cols(&label, label_w), label_role).gap(2);
    match (&choice.blocked, &choice.caution) {
        (Some(reason), _) => {
            row.add("⊘", Role::Stop)
                .add(format!(" {reason}"), Role::Quiet);
        }
        (None, Some(caution)) => {
            row.add("▲", Role::Watch)
                .add(format!(" {caution}"), Role::Plain);
        }
        (None, None) => {
            row.add(choice_effect(ctx, account, choice.target), Role::Plain);
        }
    }
    row
}

fn choice_label(ctx: &Ctx<'_>, account: &Account, target: SendTarget) -> String {
    match target {
        SendTarget::All => format!("all {} traffic", provider_label(account.provider)),
        SendTarget::Route(idx) => ctx.state.routes.get(idx).map_or_else(String::new, |r| {
            format!("{} only", sanitize_line(r.name.as_str(), 18))
        }),
    }
}

fn choice_effect(ctx: &Ctx<'_>, account: &Account, target: SendTarget) -> String {
    match target {
        SendTarget::All => match ctx.state.current_of(account.provider) {
            Some(cur) if cur.id == account.id => {
                format!(
                    "keeps {} here while it can serve",
                    provider_label(account.provider)
                )
            }
            Some(cur) => format!("moves off {}", name_of(cur)),
            None => format!(
                "makes it the current {} account",
                provider_label(account.provider)
            ),
        },
        SendTarget::Route(idx) => {
            let Some(route) = ctx.state.routes.get(idx) else {
                return String::new();
            };
            let name = sanitize_line(route.name.as_str(), 24);
            if route.pinned.as_ref().is_some_and(|p| p.id == account.id) {
                format!("unpins {name} from this account")
            } else if route.auto_created {
                format!("adds rule {name} to config.toml, preferring this account")
            } else {
                format!("sets rule {name} to prefer this account")
            }
        }
    }
}

// ---------------------------------------------------------------- resets sheet

fn banked_resets_row(ctx: &Ctx<'_>, account: &Account) -> Option<Row> {
    let mut parts = Vec::new();
    if let Some(rc) = account.quota.reset_credits.as_ref()
        && (rc.available > 0 || rc.fable > 0)
    {
        if rc.fable > 0 {
            parts.push(format!("{} left ({} fable)", rc.available, rc.fable));
        } else {
            parts.push(format!("{} left", rc.available));
        }
    } else if let Some(details) = ctx
        .state
        .account_resets(account.id)
        .and_then(|e| e.details.as_ref())
        && !details.grants.is_empty()
    {
        let usable: u32 = details.grants.iter().map(|g| g.resets_left).sum();
        parts.push(format!("{usable} left"));
    }
    if let Some(until) = ctx.state.active_fleet_hold(account.provider, ctx.now_ms) {
        parts.push(format!(
            "hold until {}",
            format_clock_utc(until, ctx.now_ms)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let mut row = ctx.row();
    row.add(parts.join(" · "), Role::Plain)
        .add(" · ", Role::Quiet)
        .add("r", Role::You)
        .add(" inspect", Role::Quiet);
    Some(row)
}

fn resets_sheet(ctx: &Ctx<'_>, account_id: u64, choice: usize) -> Option<Detail> {
    let account = ctx.state.account(account_id)?;
    let entry = ctx.state.account_resets(account_id);
    let details = entry.and_then(|e| e.details.as_ref());
    let right = resets_right_label(ctx, account_id, details.and_then(|d| d.seen_at));
    let title = ctx.title(
        &format!("Banked resets · {}", name_of(account)),
        Some(right),
    );
    let mut lines = Vec::new();
    if let Some(until) = ctx.state.active_fleet_hold(account.provider, ctx.now_ms) {
        let mut warn = ctx.row();
        warn.add("  ▲ ", Role::Watch).add(
            format!(
                "fleet hold until {} · redeeming asks to force",
                format_clock_utc(until, ctx.now_ms)
            ),
            Role::Plain,
        );
        lines.push(warn);
    }
    append_resets_status_lines(ctx, details, &mut lines);
    let grants = details.map_or(&[][..], |d| d.grants.as_slice());
    let focus = if grants.is_empty() {
        let hint = if ctx.state.resets_reading == Some(account_id) {
            "  fetching banked resets from provider…"
        } else if details.is_none() {
            "  not read yet · press r to fetch grants from the provider"
        } else {
            "  no banked reset grants reported · press r to refresh"
        };
        lines.push(ctx.text(hint, Role::Quiet));
        None
    } else {
        let first_row = lines.len();
        let selected = choice.min(grants.len().saturating_sub(1));
        for (idx, grant) in grants.iter().enumerate() {
            lines.push(grant_line(ctx, grant, idx == selected));
        }
        Some(first_row + selected)
    };
    Some(Detail {
        title,
        lines,
        focus,
    })
}

fn resets_right_label(
    ctx: &Ctx<'_>,
    account_id: u64,
    seen_at: Option<tug_protocol::Timestamp>,
) -> String {
    if ctx.state.resets_redeeming == Some(account_id) {
        return "redeeming…".to_owned();
    }
    if ctx.state.resets_reading == Some(account_id) {
        return "reading…".to_owned();
    }
    match seen_at {
        Some(ts) => format!("read {} ago", format_ago(ts.unix_millis(), ctx.now_ms)),
        None => "not read yet".to_owned(),
    }
}

fn append_resets_status_lines(
    ctx: &Ctx<'_>,
    details: Option<&tug_protocol::AccountResetDetails>,
    lines: &mut Vec<Row>,
) {
    let Some(details) = details else {
        return;
    };
    if let Some(err) = details.error.as_ref() {
        let prefix = if details.stale { "stale · " } else { "" };
        let mut row = ctx.row();
        row.add("  ▲ ", Role::Watch).add(
            format!("{prefix}{}", sanitize_line(err.as_str(), 80)),
            Role::Plain,
        );
        lines.push(row);
    }
    if let Some(why) = details.ineligible_reason.as_ref() {
        let mut row = ctx.row();
        row.add("  ⊘ ", Role::Stop)
            .add(sanitize_line(why.as_str(), 80), Role::Quiet);
        lines.push(row);
    }
}

fn grant_line(ctx: &Ctx<'_>, grant: &ResetGrant, selected: bool) -> Row {
    let mut row = ctx.row();
    if selected {
        row.add("  ", Role::Plain)
            .add("▸", Role::You)
            .add(" ", Role::Plain);
    } else {
        row.gap(4);
    }
    let kind = grant_kind_word(grant.kind);
    let label = grant
        .label
        .as_ref()
        .map_or_else(|| kind.to_owned(), |l| sanitize_line(l.as_str(), 22));
    let count = match grant.resets_total {
        Some(total) => format!("{}/{total} left", grant.resets_left),
        None => format!("{} left", grant.resets_left),
    };
    let blocked = grant.blocked.is_some() || grant.resets_left == 0;
    let label_role = match (blocked, selected) {
        (true, _) => Role::Quiet,
        (false, true) => Role::Bold,
        (false, false) => Role::Plain,
    };
    row.add(pad_right_cols(&label, 22), label_role)
        .add(format!(" [{kind}]  {count}"), Role::Plain);
    if let Some(ends) = grant.ends_at
        && let Some(when) = format_reset(ends.unix_millis(), ctx.now_ms)
    {
        row.add(format!("  exp {when}"), Role::Quiet);
    }
    if let Some(reason) = grant.blocked.as_ref() {
        row.add("  ⊘ ", Role::Stop)
            .add(sanitize_line(reason.as_str(), 48), Role::Quiet);
    } else if let Some(warning) = grant.warnings.first() {
        row.add("  ▲ ", Role::Watch)
            .add(sanitize_line(warning.as_str(), 48), Role::Plain);
    }
    row
}

fn grant_kind_word(kind: ResetGrantKind) -> &'static str {
    match kind {
        ResetGrantKind::Fable => "fable",
        ResetGrantKind::Session => "5h",
        ResetGrantKind::Weekly => "weekly",
        ResetGrantKind::Codex => "codex",
        ResetGrantKind::Unknown | _ => "reset",
    }
}

// ---------------------------------------------------------------- confirm

fn confirm_lines(ctx: &Ctx<'_>, confirm: &Confirm) -> Option<Detail> {
    match confirm {
        Confirm::RemoveAccount(id) => {
            let account = ctx.state.account(*id)?;
            let title = ctx.title(&format!("Remove {}?", name_of(account)), None);
            Some(question(
                ctx,
                title,
                "tug forgets the account and its sign-in",
                "removes it",
                "keeps it",
            ))
        }
        Confirm::RemoveRule(id) => {
            let rule = ctx.state.rules.iter().find(|r| r.id.as_str() == id)?;
            let title = ctx.title(&format!("Remove rule {}?", rule_name(rule)), None);
            let what = match &rule.scope {
                RuleScope::Standing { .. } => "removes it from config.toml",
                RuleScope::Session { .. } | RuleScope::Launch { .. } => "ends it now",
                RuleScope::Profile { .. } | RuleScope::Unknown | _ => "removes it",
            };
            Some(question(ctx, title, what, "removes it", "keeps it"))
        }
        Confirm::RedeemReset {
            account,
            label,
            force,
            ..
        } => {
            let acct = ctx.state.account(*account)?;
            let clean = sanitize_line(label, 40);
            let title = ctx.title(&format!("Redeem {clean} on {}?", name_of(acct)), None);
            let what = if *force {
                "spends one banked reset now and overrides the active fleet hold"
            } else {
                "spends one banked reset now; this cannot be undone"
            };
            let accept = if *force {
                "force-redeems it"
            } else {
                "redeems it"
            };
            Some(question(ctx, title, what, accept, "cancels"))
        }
    }
}

/// A confirmation question in the detail pane: what confirming does, then the two keys.
fn question(ctx: &Ctx<'_>, title: Row, what: &str, accept: &str, cancel: &str) -> Detail {
    let mut first = ctx.row();
    first
        .add("  ", Role::Plain)
        .add(what.to_owned(), Role::Plain);
    let mut second = ctx.row();
    second
        .add("  ", Role::Plain)
        .add("⏎", Role::You)
        .add(format!(" {accept} · "), Role::Plain)
        .add("esc", Role::You)
        .add(format!(" {cancel}"), Role::Plain);
    Detail {
        title,
        lines: vec![first, second],
        focus: Some(1),
    }
}

// ---------------------------------------------------------------- rules

/// A rule's name as the rules view shows it.
pub(super) fn rule_name(rule: &Rule) -> String {
    match &rule.scope {
        RuleScope::Standing { name } => sanitize_line(name.as_str(), 32),
        RuleScope::Session { session } => sanitize_line(session.as_str(), 8),
        RuleScope::Launch { launch } => format!("launch {launch}"),
        RuleScope::Profile { profile } => sanitize_line(profile.as_str(), 32),
        RuleScope::Unknown | _ => sanitize_line(rule.id.as_str(), 16),
    }
}

/// `model matches claude-haiku-*`, `this session`, `every request`.
pub(super) fn rule_when(rule: &Rule, short: bool) -> String {
    let patterns: Vec<String> = rule
        .when
        .models
        .iter()
        .chain(
            rule.model
                .iter()
                .filter(|_| rule.when.models.is_empty())
                .flat_map(|m| m.patterns.iter()),
        )
        .map(|p| sanitize_line(p.as_str(), 32))
        .collect();
    let scope = match &rule.scope {
        RuleScope::Session { .. } => Some("this session"),
        RuleScope::Launch { .. } => Some("this launch"),
        RuleScope::Standing { .. } | RuleScope::Profile { .. } | RuleScope::Unknown | _ => None,
    };
    match (patterns.is_empty(), scope, short) {
        (true, Some(s), _) => s.to_owned(),
        (true, None, _) => "every request".to_owned(),
        (false, _, true) => patterns.join(", "),
        (false, _, false) => format!("model matches {}", patterns.join(", ")),
    }
}

/// `prefer work`, `only work, spare`, `never`.
pub(super) fn rule_then(rule: &Rule) -> String {
    let mut parts = Vec::new();
    if let Some(model) = rule.model.as_ref()
        && matches!(model.kind, ModelChoiceKind::Never)
    {
        parts.push("never".to_owned());
    }
    if let Some(accounts) = rule.accounts.as_ref() {
        let names: Vec<String> = accounts
            .accounts
            .iter()
            .map(|a| {
                a.name.as_ref().map_or_else(
                    || format!("account {}", a.id),
                    |n| sanitize_line(n.as_str(), 32),
                )
            })
            .collect();
        let kind = match accounts.kind {
            AccountChoiceKind::Prefer => "prefer",
            AccountChoiceKind::Only => "only",
            AccountChoiceKind::Unknown | _ => "use",
        };
        parts.push(format!("{kind} {}", names.join(", ")));
    }
    if let Some(reserve) = rule.reserve.as_ref() {
        let name = reserve.account.name.as_ref().map_or_else(
            || format!("account {}", reserve.account.id),
            |n| sanitize_line(n.as_str(), 32),
        );
        parts.push(format!("reserve {name}"));
    }
    if parts.is_empty() {
        "nothing".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// Where the rule sends a request now.
pub(super) fn rule_now(rule: &Rule) -> (String, Role) {
    if rule.shadowed {
        return ("shadowed".to_owned(), Role::Quiet);
    }
    if rule
        .model
        .as_ref()
        .is_some_and(|m| matches!(m.kind, ModelChoiceKind::Never))
    {
        return ("refused".to_owned(), Role::Stop);
    }
    match rule.target.as_ref() {
        Some(target) => (
            target.name.as_ref().map_or_else(
                || format!("account {}", target.id),
                |n| sanitize_line(n.as_str(), 32),
            ),
            Role::Plain,
        ),
        None => ("the pool".to_owned(), Role::Quiet),
    }
}

/// How long the rule lasts.
pub(super) fn rule_until(rule: &Rule, now_ms: i64) -> String {
    match (&rule.scope, &rule.ends) {
        (RuleScope::Standing { .. }, _) => "standing".to_owned(),
        (RuleScope::Profile { .. }, _) => "profile".to_owned(),
        (_, RuleEnd::SessionEnd) => "exit".to_owned(),
        (_, RuleEnd::At { at }) => format_clock_utc(at.unix_millis(), now_ms),
        (_, RuleEnd::Cleared) => "cleared".to_owned(),
        (_, RuleEnd::Unknown | _) => "–".to_owned(),
    }
}

fn rule_detail(ctx: &Ctx<'_>, rule: &Rule) -> Detail {
    let right = match &rule.scope {
        RuleScope::Standing { .. } => "standing · config.toml".to_owned(),
        RuleScope::Session { session } => format!("session {}", sanitize_line(session.as_str(), 8)),
        RuleScope::Launch { launch } => format!("launch {launch}"),
        RuleScope::Profile { profile } => {
            format!("profile {}", sanitize_line(profile.as_str(), 24))
        }
        RuleScope::Unknown | _ => String::new(),
    };
    let title = ctx.title(&format!("rule {}", rule_name(rule)), Some(right));
    let mut then = rule_then(rule);
    if let Some(words) = unavailable_words(rule) {
        then.push_str(&format!(" · {words}"));
    }
    let (now, now_role) = rule_now(rule);
    let now = if now_role == Role::Plain {
        format!("goes to {now}")
    } else {
        now
    };
    let lines = vec![
        ctx.line("when", ctx.text(rule_when(rule, false), Role::Plain)),
        ctx.line("then", ctx.text(then, Role::Plain)),
        ctx.line("now", ctx.text(now, now_role)),
    ];
    Detail {
        title,
        lines,
        focus: None,
    }
}

fn unavailable_words(rule: &Rule) -> Option<&'static str> {
    match rule.on_unavailable? {
        OnUnavailable::Fail => Some("if none can serve, the request is refused"),
        OnUnavailable::Pool => Some("if none can serve, the pool decides"),
        OnUnavailable::Wait => Some("if none can serve, the request waits"),
        OnUnavailable::Unknown | _ => None,
    }
}

// ---------------------------------------------------------------- sessions

/// A session's title, when titles are read, or its folder.
pub(super) fn session_what(state: &State, session: &Session) -> String {
    let title = state
        .session_titles_enabled()
        .then_some(session.title.as_ref())
        .flatten()
        .map(|t| sanitize_line(t.as_str(), 96));
    title
        .or_else(|| {
            session
                .folder
                .as_ref()
                .map(|f| sanitize_line(f.as_str(), 96))
        })
        .unwrap_or_default()
}

fn session_detail(ctx: &Ctx<'_>, session: &Session) -> Detail {
    let id = sanitize_line(session.id.as_str(), 8);
    let right = session.launch.map(|l| format!("launch {l}"));
    let title = ctx.title(&format!("session {id}"), right);
    let mut lines = Vec::new();
    let what = session_what(ctx.state, session);
    if !what.is_empty() {
        lines.push(ctx.line("what", ctx.text(what, Role::Plain)));
    }
    let models: Vec<String> = session
        .models
        .iter()
        .take(4)
        .map(|m| {
            let on = m
                .account
                .as_ref()
                .and_then(|a| a.name.as_ref())
                .map_or_else(
                    || "no account".to_owned(),
                    |n| sanitize_line(n.as_str(), 32),
                );
            format!("{} on {on}", sanitize_line(m.model.as_str(), 24))
        })
        .collect();
    if !models.is_empty() {
        lines.push(ctx.line("models", ctx.text(models.join(" · "), Role::Plain)));
    }
    let seen = format!(
        "{} requests · {} in flight · first seen {} · last {} ago",
        session.requests,
        session.in_flight,
        format_clock_utc(session.first_seen.unix_millis(), ctx.now_ms),
        format_ago(session.last_seen.unix_millis(), ctx.now_ms)
    );
    lines.push(ctx.line("seen", ctx.text(seen, Role::Plain)));
    Detail {
        title,
        lines,
        focus: None,
    }
}
