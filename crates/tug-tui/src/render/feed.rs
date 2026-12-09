//! Feed pane renderer shown beneath the detail pane.
//!
//! Renders whichever feed view is active: live activity (in-flight requests
//! followed by newest-first completed rows and notices), active sessions, or
//! routing rules.

use tug_protocol::{Rule, RuleScope, Session};

use super::detail::{rule_name, rule_now, rule_then, rule_until, rule_when, session_what};
use super::{Palette, Role, Row, title_rule};
use crate::activity::{ActiveFlight, Entry, Kind, NoticeLevel, RequestRow};
use crate::layout::{ActivityGeometry, Tier, activity_geometry, tier};
use crate::state::{Focus, Mode, State, View, is_blocklist_rule};
use crate::text::{
    align_right_cols, cache_mostly_missed, cache_share, format_ago, format_hhmmss, pad_right_cols,
    sanitize_line, session_color_index, short_session_id,
};

/// Spinner frames for a request in flight.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The feed's rows, ready to be windowed by the height plan.
pub(super) struct Feed {
    title: Row,
    header: Row,
    /// Rows under the title and the column heads.
    pub(super) rows: Vec<Row>,
    cursor: Option<usize>,
}

impl Feed {
    pub(super) fn build(state: &State, cols: usize, now_ms: i64, palette: Palette) -> Self {
        let ctx = Ctx {
            state,
            cols,
            tier: tier(cols),
            now_ms,
            palette,
            keys: state.focus == Focus::Feed
                && matches!(
                    state.mode,
                    Mode::Dashboard | Mode::Confirm(_) | Mode::Prompt(_)
                ),
        };
        let title = feed_title(&ctx);
        let (header, rows, cursor) = match state.view {
            View::Activity => {
                let geom = activity_geometry(cols);
                (activity_header(&ctx, geom), activity_rows(&ctx, geom), None)
            }
            View::Sessions => sessions(&ctx),
            View::Rules => rules(&ctx),
        };
        let rows = if rows.is_empty() {
            let mut row = Row::new(palette);
            row.add(format!("  {}", empty_words(state.view)), Role::Quiet);
            vec![row]
        } else {
            rows
        };
        Self {
            title,
            header,
            rows,
            cursor,
        }
    }

    /// The title, the column heads, and `visible` rows around the cursor.
    pub(super) fn lines(self, visible: usize) -> Vec<Row> {
        let total = self.rows.len();
        let start = match self.cursor {
            Some(at) if total > visible => at
                .saturating_sub(visible / 2)
                .min(total.saturating_sub(visible)),
            Some(_) | None => 0,
        };
        let mut out = vec![self.title, self.header];
        out.extend(self.rows.into_iter().skip(start).take(visible));
        out
    }
}

fn empty_words(view: View) -> &'static str {
    match view {
        View::Activity => "no requests yet",
        View::Sessions => "no sessions yet",
        View::Rules => "no rules · a adds a route, b blocks a model",
    }
}

struct Ctx<'a> {
    state: &'a State,
    cols: usize,
    tier: Tier,
    now_ms: i64,
    palette: Palette,
    /// Whether the feed holds the keys.
    keys: bool,
}

impl Ctx<'_> {
    fn row(&self) -> Row {
        Row::new(self.palette)
    }

    /// The cursor column of a sessions or rules row.
    fn cursor(&self, here: bool) -> (&'static str, Role) {
        match (here, self.keys) {
            (false, _) => (" ", Role::Plain),
            (true, true) => ("▌", Role::You),
            (true, false) => ("▏", Role::Quiet),
        }
    }
}

fn feed_title(ctx: &Ctx<'_>) -> Row {
    let state = ctx.state;
    let title = match state.view {
        View::Activity => "Activity",
        View::Sessions => "Sessions",
        View::Rules => "Rules",
    };
    let mut hints = ctx.row();
    for (i, view) in View::ALL.iter().enumerate() {
        if i > 0 {
            hints.gap(if ctx.tier == Tier::Narrow { 2 } else { 3 });
        }
        let word_role = if *view == state.view {
            Role::Plain
        } else {
            Role::Quiet
        };
        hints
            .add(format!("{}", i + 1), Role::You)
            .add(format!(" {}", view.name()), word_role);
        let count = match view {
            View::Activity => None,
            View::Sessions => Some(state.sessions.len()),
            View::Rules => Some(state.rules.len()),
        };
        if ctx.tier != Tier::Narrow
            && let Some(n) = count
        {
            hints.add(format!(" {n}"), Role::Quiet);
        }
    }
    let role = if ctx.keys { Role::YouBold } else { Role::Bold };
    title_rule(ctx.cols, title, role, Some(hints), ctx.palette)
}

// ---------------------------------------------------------------- activity

fn activity_header(ctx: &Ctx<'_>, g: ActivityGeometry) -> Row {
    let mut row = ctx.row();
    let (time, session) = if g.tier == Tier::Narrow {
        ("UTC", "sess")
    } else {
        ("time UTC", "session")
    };
    row.gap(g.indent)
        .add(pad_right_cols(time, g.time), Role::Quiet)
        .gap(g.gap)
        .add(pad_right_cols(session, g.session), Role::Quiet)
        .gap(g.gap)
        .add(pad_right_cols("model", g.model), Role::Quiet)
        .gap(g.gap)
        .add(pad_right_cols("account", g.account), Role::Quiet)
        .gap(g.gap)
        .gap(g.status)
        .gap(g.gap)
        .add(align_right_cols("took", g.took), Role::Quiet);
    if g.cache {
        row.gap(g.gap)
            .add(align_right_cols("cache", 5), Role::Quiet);
    }
    row
}

fn activity_rows(ctx: &Ctx<'_>, g: ActivityGeometry) -> Vec<Row> {
    let activity = &ctx.state.activity;
    let mut out: Vec<Row> = activity
        .active
        .values()
        .rev()
        .map(|f| flight_row(ctx, g, f))
        .collect();
    out.extend(activity.entries.iter().map(|e| entry_row(ctx, g, e)));
    out
}

fn time_text(g: ActivityGeometry, at_ms: i64) -> String {
    let full = format_hhmmss(at_ms);
    full.chars().take(g.time).collect()
}

/// Time, session, model and account: the columns every request row shares.
struct Lead<'a> {
    at_ms: i64,
    session: Option<&'a str>,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    method: &'a str,
    path: &'a str,
    account: Option<&'a str>,
    account_id: Option<u64>,
    pinned: bool,
}

fn lead_columns(ctx: &Ctx<'_>, g: ActivityGeometry, lead: &Lead<'_>) -> Row {
    let mut row = ctx.row();
    row.gap(g.indent)
        .add(time_text(g, lead.at_ms), Role::Quiet)
        .gap(g.gap);
    match lead.session.filter(|s| !s.is_empty()) {
        Some(sid) => row.add(
            pad_right_cols(&short_session_id(sid), g.session),
            Role::Ident(session_color_index(sid)),
        ),
        None => row.gap(g.session),
    };
    row.gap(g.gap)
        .add(pad_right_cols(&model_text(lead), g.model), Role::Plain)
        .gap(g.gap);
    let name = lead
        .account
        .map(|n| sanitize_line(n, 64))
        .or_else(|| lead.account_id.map(|id| format!("account {id}")))
        .unwrap_or_else(|| "–".to_owned());
    if lead.pinned {
        row.add("▸ ", Role::You).add(
            pad_right_cols(&name, g.account.saturating_sub(2)),
            Role::Plain,
        );
    } else {
        row.add(pad_right_cols(&name, g.account), Role::Plain);
    }
    row.gap(g.gap);
    row
}

/// The model and effort as they arrived, or the method and path when the
/// request named no model.
fn model_text(lead: &Lead<'_>) -> String {
    match lead.model.filter(|m| !m.is_empty()) {
        Some(model) => {
            let mut text = sanitize_line(model, 64);
            if let Some(effort) = lead.effort.filter(|e| !e.is_empty()) {
                text.push(' ');
                text.push_str(&sanitize_line(effort, 16));
            }
            text
        }
        None => format!(
            "{} {}",
            sanitize_line(lead.method, 8),
            sanitize_line(lead.path, 64)
        ),
    }
}

fn took_text(ms: u64) -> String {
    format!("{:.1}s", ms as f64 / 1_000.0)
}

fn flight_row(ctx: &Ctx<'_>, g: ActivityGeometry, flight: &ActiveFlight) -> Row {
    let lead = Lead {
        at_ms: flight.started_ms,
        session: flight.session_id.as_deref(),
        model: flight.model.as_deref(),
        effort: flight.effort.as_deref(),
        method: &flight.method,
        path: &flight.path,
        account: flight.account_name.as_deref(),
        account_id: flight.account_id,
        pinned: flight.pinned,
    };
    let mut row = lead_columns(ctx, g, &lead);
    let spin = SPINNER[ctx.state.spinner_frame % SPINNER.len()];
    let took = u64::try_from(ctx.now_ms.saturating_sub(flight.started_ms)).unwrap_or(0);
    row.add(pad_right_cols(spin, g.status), Role::Live)
        .gap(g.gap)
        .add(align_right_cols(&took_text(took), g.took), Role::Plain);
    row
}

fn entry_row(ctx: &Ctx<'_>, g: ActivityGeometry, entry: &Entry) -> Row {
    match &entry.kind {
        Kind::Request(req) => request_row(ctx, g, entry.at_ms, req),
        Kind::Notice { level, message } => {
            let (glyph, role) = notice_glyph(*level);
            let mut row = ctx.row();
            row.gap(g.indent)
                .add(time_text(g, entry.at_ms), Role::Quiet)
                .gap(g.gap)
                .add(glyph, role)
                .add(
                    format!(" {}", sanitize_line(message, 256)),
                    notice_role(*level),
                );
            row
        }
    }
}

fn notice_glyph(level: NoticeLevel) -> (&'static str, Role) {
    match level {
        NoticeLevel::Info => ("·", Role::Quiet),
        NoticeLevel::Good => ("●", Role::Live),
        NoticeLevel::Warn => ("▲", Role::Watch),
        NoticeLevel::Error => ("✗", Role::Stop),
        NoticeLevel::Move => ("⇄", Role::You),
        NoticeLevel::Rest => ("◷", Role::Watch),
        NoticeLevel::Full => ("⊘", Role::Stop),
    }
}

fn notice_role(level: NoticeLevel) -> Role {
    match level {
        NoticeLevel::Error => Role::Stop,
        NoticeLevel::Info
        | NoticeLevel::Good
        | NoticeLevel::Warn
        | NoticeLevel::Move
        | NoticeLevel::Rest
        | NoticeLevel::Full => Role::Plain,
    }
}

fn request_row(ctx: &Ctx<'_>, g: ActivityGeometry, at_ms: i64, req: &RequestRow) -> Row {
    let lead = Lead {
        at_ms,
        session: req.session_id.as_deref(),
        model: req.model.as_deref(),
        effort: req.effort.as_deref(),
        method: &req.method,
        path: &req.path,
        account: req.account_name.as_deref(),
        account_id: req.account_id,
        pinned: req.pinned,
    };
    let mut row = lead_columns(ctx, g, &lead);
    let failed = req.status >= 400;
    let status_role = if failed { Role::Stop } else { Role::Quiet };
    row.add(
        align_right_cols(&req.status.to_string(), g.status),
        status_role,
    )
    .gap(g.gap);
    let error = req
        .error_type
        .as_deref()
        .filter(|e| failed && !e.is_empty())
        .map(|e| sanitize_line(e, 32));
    match (g.tier, error) {
        (Tier::Medium, Some(err)) => {
            row.add(err, Role::Stop);
            return row;
        }
        (Tier::Wide, Some(err)) => {
            row.add(
                align_right_cols(&took_text(req.duration_ms), g.took),
                Role::Quiet,
            )
            .gap(g.gap)
            .add(err, Role::Stop);
            return row;
        }
        (Tier::Wide | Tier::Medium | Tier::Narrow, _) => {}
    }
    row.add(
        align_right_cols(&took_text(req.duration_ms), g.took),
        Role::Quiet,
    );
    if g.cache
        && let Some(share) = cache_share(
            req.cache_read_tokens,
            req.cache_write_tokens,
            req.input_tokens,
        )
    {
        let (text, role) = cache_cell(share);
        row.gap(g.gap).add(align_right_cols(&text, 5), role);
    }
    row
}

/// `91%`, or `miss` when nothing came from the cache.
fn cache_cell(share: f64) -> (String, Role) {
    if share <= 0.0 {
        return ("miss".to_owned(), Role::Stop);
    }
    let role = if cache_mostly_missed(share) {
        Role::Watch
    } else {
        Role::Quiet
    };
    (format!("{:.0}%", share * 100.0), role)
}

// ---------------------------------------------------------------- sessions

struct SessionCols {
    what: usize,
    on: Option<usize>,
}

fn session_cols(ctx: &Ctx<'_>) -> SessionCols {
    let want = ctx.state.session_tag_width().max(6);
    match ctx.tier {
        Tier::Wide => SessionCols {
            what: want,
            on: Some(28),
        },
        Tier::Medium => SessionCols {
            what: want.min(ctx.cols.saturating_sub(3 + 10 + 18 + 7 + 7 + 8)),
            on: None,
        },
        Tier::Narrow => SessionCols {
            what: ctx.cols.saturating_sub(3 + 10 + 7 + 7).max(4),
            on: None,
        },
    }
}

fn sessions(ctx: &Ctx<'_>) -> (Row, Vec<Row>, Option<usize>) {
    let cols = session_cols(ctx);
    let narrow = ctx.tier == Tier::Narrow;
    let mut header = ctx.row();
    header
        .gap(3)
        .add(pad_right_cols("session", 8), Role::Quiet)
        .gap(2)
        .add(pad_right_cols("what", cols.what), Role::Quiet)
        .gap(2);
    if !narrow {
        header.add(pad_right_cols("model", 16), Role::Quiet).gap(2);
    }
    if let Some(on) = cols.on {
        header.add(pad_right_cols("on", on), Role::Quiet).gap(2);
    }
    header.add(align_right_cols("reqs", 5), Role::Quiet);
    if !narrow {
        header.gap(2).add(align_right_cols("cache", 5), Role::Quiet);
    }
    header.gap(3).add("last", Role::Quiet);
    let here = ctx.state.cursor_session().map(|s| s.id.as_str().to_owned());
    let cursor = ctx
        .state
        .sessions
        .iter()
        .position(|s| Some(s.id.as_str()) == here.as_deref());
    let rows = ctx
        .state
        .sessions
        .iter()
        .map(|s| session_row(ctx, &cols, s, Some(s.id.as_str()) == here.as_deref()))
        .collect();
    (header, rows, cursor)
}

fn session_row(ctx: &Ctx<'_>, cols: &SessionCols, session: &Session, here: bool) -> Row {
    let narrow = ctx.tier == Tier::Narrow;
    let (mark, mark_role) = ctx.cursor(here);
    let id = session.id.as_str();
    let quiet = !session.active;
    let text_role = if quiet { Role::Quiet } else { Role::Plain };
    let mut row = ctx.row();
    row.add(mark, mark_role)
        .gap(2)
        .add(
            pad_right_cols(&sanitize_line(id, 8), 8),
            Role::Ident(session_color_index(id)),
        )
        .gap(2)
        .add(
            pad_right_cols(&session_what(ctx.state, session), cols.what),
            text_role,
        )
        .gap(2);
    let latest = session
        .models
        .iter()
        .max_by_key(|m| m.placed_at.map(|t| t.unix_millis()));
    if !narrow {
        let model = latest.map_or_else(String::new, |m| sanitize_line(m.model.as_str(), 32));
        row.add(pad_right_cols(&model, 16), text_role).gap(2);
    }
    if let Some(on) = cols.on {
        let name = latest
            .and_then(|m| m.account.as_ref())
            .and_then(|a| a.name.as_ref())
            .map_or_else(|| "–".to_owned(), |n| sanitize_line(n.as_str(), 64));
        row.add(pad_right_cols(&name, on), text_role).gap(2);
    }
    row.add(
        align_right_cols(&session.requests.to_string(), 5),
        text_role,
    );
    if !narrow {
        let tokens = session.models.iter().fold((0_u64, 0_u64, 0_u64), |acc, m| {
            (
                acc.0.saturating_add(m.tokens.cache_read),
                acc.1.saturating_add(m.tokens.cache_creation),
                acc.2.saturating_add(m.tokens.input),
            )
        });
        let (text, role) = cache_share(tokens.0, tokens.1, tokens.2)
            .map_or_else(|| (String::new(), Role::Quiet), cache_cell);
        row.gap(2).add(align_right_cols(&text, 5), role);
    }
    row.gap(3);
    if session.in_flight > 0 {
        let spin = SPINNER[ctx.state.spinner_frame % SPINNER.len()];
        row.add(spin, Role::Live).add(" now", Role::Plain);
    } else {
        row.add(
            format_ago(session.last_seen.unix_millis(), ctx.now_ms),
            Role::Quiet,
        );
    }
    row
}

// ---------------------------------------------------------------- rules

struct RuleCols {
    when: Option<usize>,
    then: usize,
    now: Option<usize>,
    until: usize,
}

fn rule_cols(ctx: &Ctx<'_>) -> RuleCols {
    let fixed = 5 + 11 + 2;
    match ctx.tier {
        Tier::Wide => RuleCols {
            when: Some(18),
            then: ctx.cols.saturating_sub(fixed + 20 + 2 + 24 + 15).max(8),
            now: Some(22),
            until: 13,
        },
        Tier::Medium => RuleCols {
            when: Some(18),
            then: ctx.cols.saturating_sub(fixed + 20 + 2 + 13).max(8),
            now: None,
            until: 13,
        },
        Tier::Narrow => RuleCols {
            when: None,
            then: ctx.cols.saturating_sub(fixed + 2 + 10).max(6),
            now: None,
            until: 9,
        },
    }
}

fn rules(ctx: &Ctx<'_>) -> (Row, Vec<Row>, Option<usize>) {
    let cols = rule_cols(ctx);
    let mut header = ctx.row();
    header
        .gap(5)
        .add(pad_right_cols("rule", 11), Role::Quiet)
        .gap(2);
    if let Some(w) = cols.when {
        header.add(pad_right_cols("when", w), Role::Quiet).gap(2);
    }
    header
        .add(pad_right_cols("then", cols.then), Role::Quiet)
        .gap(2);
    if let Some(w) = cols.now {
        header
            .add(pad_right_cols("now goes to", w), Role::Quiet)
            .gap(2);
    }
    header.add(pad_right_cols("until", cols.until), Role::Quiet);
    let rows_of = ctx.state.rule_rows();
    let here = ctx.state.cursor_rule().map(|r| r.id.as_str().to_owned());
    let cursor = rows_of
        .iter()
        .position(|r| Some(r.id.as_str()) == here.as_deref());
    let rows = rows_of
        .iter()
        .map(|r| rule_row(ctx, &cols, r, Some(r.id.as_str()) == here.as_deref()))
        .collect();
    (header, rows, cursor)
}

fn rule_row(ctx: &Ctx<'_>, cols: &RuleCols, rule: &Rule, here: bool) -> Row {
    let (mark, mark_role) = ctx.cursor(here);
    let blocks = is_blocklist_rule(rule);
    let mut row = ctx.row();
    row.add(mark, mark_role).gap(2);
    if blocks {
        row.add("⊘", Role::Stop);
    } else {
        row.add("▸", Role::Mark(rule.color));
    }
    let name = match &rule.scope {
        RuleScope::Session { session } => short_session(session.as_str()),
        RuleScope::Standing { .. }
        | RuleScope::Launch { .. }
        | RuleScope::Profile { .. }
        | RuleScope::Unknown
        | _ => rule_name(rule),
    };
    let quiet = rule.shadowed;
    let role = if quiet { Role::Quiet } else { Role::Plain };
    row.gap(1).add(pad_right_cols(&name, 11), role).gap(2);
    if let Some(w) = cols.when {
        row.add(pad_right_cols(&rule_when(rule, true), w), role)
            .gap(2);
    }
    row.add(pad_right_cols(&rule_then(rule), cols.then), role)
        .gap(2);
    if let Some(w) = cols.now {
        let (now, now_role) = rule_now(rule);
        row.add(pad_right_cols(&now, w), now_role).gap(2);
    }
    row.add(
        pad_right_cols(&rule_until(rule, ctx.now_ms), cols.until),
        Role::Quiet,
    );
    row
}

fn short_session(id: &str) -> String {
    sanitize_line(id, 8)
}
