//! Pure `ratatui` frame renderer for `tug-tui`.
//!
//! Renders the dashboard from top to bottom: the status line (plus an optional
//! banner when the server reports an alert), the account pool, the detail pane,
//! the active feed, and the key bar. Every color maps to one of six semantic
//! roles using named ANSI colors. Under `NO_COLOR`, styling is omitted while
//! every state stays readable through its glyph or text label. All rendering is
//! deterministic for a given `state` and `now_ms`.

mod detail;
mod feed;
mod keys;
mod pool;
mod screens;
mod status;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tug_protocol::RuleColor;

use crate::layout::{HeightNeeds, MIN_HEIGHT, MIN_WIDTH, plan_height};
use crate::state::{Mode, PromptReturn, State};
use crate::text::{display_width, truncate_cols};

/// Renders one complete frame of `state` into `frame` at `now_ms`.
pub fn draw(frame: &mut Frame<'_>, state: &State, now_ms: i64) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let msg = Paragraph::new("Terminal too small (need 40x8+)");
        frame.render_widget(msg, area);
        return;
    }
    let cols = usize::from(area.width);
    let height = usize::from(area.height);
    let palette = Palette::new(state.no_color);
    let mut lines = vec![status::status_line(state, cols, now_ms, palette).cut(cols)];
    let banner = status::banner(state, cols, palette);
    let has_banner = banner.is_some();
    lines.extend(banner.map(|row| row.cut(cols)));
    let body_height = height.saturating_sub(lines.len() + 1);
    let body = match &state.mode {
        Mode::Settings(ui) => screens::settings(state, ui.cursor, cols, body_height, palette),
        Mode::Prompt(p) if p.return_to == PromptReturn::Settings => {
            screens::settings(state, 0, cols, body_height, palette)
        }
        Mode::AddAccount(ui) => screens::add_account(ui.cursor, cols, palette),
        Mode::SignIn(ui) => screens::sign_in(ui, cols, palette),
        Mode::Help => screens::help(state, cols, palette),
        Mode::Dashboard | Mode::Send(_) | Mode::Resets(_) | Mode::Confirm(_) | Mode::Prompt(_) => {
            dashboard(state, cols, height, has_banner, now_ms, palette)
        }
    };
    lines.extend(body.into_iter().take(body_height).map(|row| row.cut(cols)));
    while lines.len() < height.saturating_sub(1) {
        lines.push(Line::default());
    }
    lines.push(keys::key_bar(state, cols, now_ms, palette));
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(0, 0, area.width, area.height),
    );
}

fn dashboard(
    state: &State,
    cols: usize,
    height: usize,
    banner: bool,
    now_ms: i64,
    palette: Palette,
) -> Vec<Row> {
    let body = if state.connected {
        palette
    } else {
        palette.dimmed()
    };
    let pool = pool::Pool::build(state, cols, now_ms, body);
    let detail = detail::detail(state, cols, pool.tier(), now_ms, body);
    let feed = feed::Feed::build(state, cols, now_ms, body);
    let plan = plan_height(HeightNeeds {
        height,
        banner,
        pool: pool.rows(),
        groups: pool.groups(),
        detail: detail.as_ref().map_or(0, |d| d.lines.len()),
        keep_detail: matches!(
            state.mode,
            Mode::Send(_) | Mode::Resets(_) | Mode::Confirm(_)
        ),
        feed_rows: feed.rows.len(),
    });
    let mut out = Vec::with_capacity(height);
    if plan.after_status {
        out.push(Row::new(body));
    }
    out.extend(pool.lines(plan.pool, plan.between_groups));
    if plan.after_pool {
        out.push(Row::new(body));
    }
    if let (Some(detail), Some(room)) = (detail, plan.detail) {
        // A sheet too tall for its room scrolls so its highlighted line shows.
        let start = detail
            .focus
            .map_or(0, |at| (at + 1).saturating_sub(room))
            .min(detail.lines.len().saturating_sub(room));
        out.push(detail.title);
        out.extend(detail.lines.into_iter().skip(start).take(room));
        if plan.after_detail {
            out.push(Row::new(body));
        }
    }
    out.extend(feed.lines(plan.feed));
    out
}

/// The job a piece of text does, which decides its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Content: names, numbers, bars on pace.
    Plain,
    /// Bold content.
    Bold,
    /// Labels, units, empty track, rows with nothing to report.
    Quiet,
    /// The cursor, the title of the pane in focus, the keys.
    You,
    /// The title of the pane in focus.
    YouBold,
    /// The serving account and a request in flight.
    Live,
    /// Ahead of the clock, resting, draining, a cache that mostly missed.
    Watch,
    /// Held requests.
    WatchBold,
    /// Full, in error, a failed request, a cache miss.
    Stop,
    /// A session's identity color, by slot.
    Ident(usize),
    /// A rule's mark, in the rule's color.
    Mark(Option<RuleColor>),
}

/// Maps roles to styles, or to no style at all under `NO_COLOR`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Palette {
    color: bool,
    dim: bool,
}

const IDENTITY: [Color; 4] = [
    Color::Blue,
    Color::Magenta,
    Color::LightBlue,
    Color::LightMagenta,
];

impl Palette {
    fn new(no_color: bool) -> Self {
        Self {
            color: !no_color,
            dim: false,
        }
    }

    /// The same palette with every role drawn quiet: the last readings while
    /// the server does not answer.
    fn dimmed(self) -> Self {
        Self { dim: true, ..self }
    }

    pub(crate) fn style(self, role: Role) -> Style {
        if !self.color {
            return Style::default();
        }
        let role = if self.dim && role != Role::Plain {
            Role::Quiet
        } else {
            role
        };
        let fg = |c: Color| Style::default().fg(c);
        match role {
            Role::Plain => {
                if self.dim {
                    fg(Color::DarkGray)
                } else {
                    Style::default()
                }
            }
            Role::Bold => Style::default().add_modifier(Modifier::BOLD),
            Role::Quiet => fg(Color::DarkGray),
            Role::You => fg(Color::Cyan),
            Role::YouBold => fg(Color::Cyan).add_modifier(Modifier::BOLD),
            Role::Live => fg(Color::Green),
            Role::Watch => fg(Color::Yellow),
            Role::WatchBold => fg(Color::Yellow).add_modifier(Modifier::BOLD),
            Role::Stop => fg(Color::Red),
            Role::Ident(slot) => fg(IDENTITY[slot % IDENTITY.len()]),
            Role::Mark(color) => fg(rule_color(color)),
        }
    }
}

fn rule_color(color: Option<RuleColor>) -> Color {
    match color {
        Some(RuleColor::Red) => Color::Red,
        Some(RuleColor::Green) => Color::Green,
        Some(RuleColor::Yellow) => Color::Yellow,
        Some(RuleColor::Magenta) => Color::Magenta,
        Some(RuleColor::Cyan) => Color::Cyan,
        Some(RuleColor::Blue | RuleColor::Unknown | _) | None => Color::Blue,
    }
}

/// One terminal row being built from styled pieces.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    spans: Vec<Span<'static>>,
    width: usize,
    palette: Palette,
}

impl Row {
    pub(crate) fn new(palette: Palette) -> Self {
        Self {
            spans: Vec::new(),
            width: 0,
            palette,
        }
    }

    /// Appends `text` in `role`. The text is already clean.
    pub(crate) fn add(&mut self, text: impl Into<String>, role: Role) -> &mut Self {
        let text = text.into();
        if text.is_empty() {
            return self;
        }
        self.width += display_width(&text);
        self.spans
            .push(Span::styled(text, self.palette.style(role)));
        self
    }

    /// Appends `n` spaces.
    pub(crate) fn gap(&mut self, n: usize) -> &mut Self {
        self.add(" ".repeat(n), Role::Plain)
    }

    /// Pads with spaces to `width` columns.
    pub(crate) fn pad_to(&mut self, width: usize) -> &mut Self {
        let short = width.saturating_sub(self.width);
        self.gap(short)
    }

    /// Appends `other`'s pieces.
    pub(crate) fn join(&mut self, other: Row) -> &mut Self {
        self.width += other.width;
        self.spans.extend(other.spans);
        self
    }

    /// Columns used so far.
    pub(crate) fn width(&self) -> usize {
        self.width
    }

    /// The row as a line, cut to `cols` columns.
    pub(crate) fn cut(self, cols: usize) -> Line<'static> {
        let mut out = Vec::with_capacity(self.spans.len());
        let mut used = 0_usize;
        for span in self.spans {
            let room = cols.saturating_sub(used);
            if room == 0 {
                break;
            }
            let w = display_width(span.content.as_ref());
            if w <= room {
                used += w;
                out.push(span);
            } else {
                out.push(Span::styled(
                    truncate_cols(span.content.as_ref(), room),
                    span.style,
                ));
                break;
            }
        }
        Line::from(out)
    }
}

/// A pane's title rule: `─ title ───── right ─`.
pub(crate) fn title_rule(
    cols: usize,
    title: &str,
    title_role: Role,
    right: Option<Row>,
    palette: Palette,
) -> Row {
    let mut row = Row::new(palette);
    row.add("─ ", Role::Quiet)
        .add(title.to_owned(), title_role)
        .add(" ", Role::Plain);
    let tail = right.as_ref().map_or(1, |r| r.width() + 3);
    let fill = cols.saturating_sub(row.width() + tail).max(1);
    row.add("─".repeat(fill), Role::Quiet);
    match right {
        Some(r) => {
            row.add(" ", Role::Plain).join(r).add(" ─", Role::Quiet);
        }
        None => {
            row.add("─", Role::Quiet);
        }
    }
    row
}

/// A label and a value in the detail pane: `  label    value`.
pub(crate) fn key_value(label: &str, width: usize, value: Row, palette: Palette) -> Row {
    let mut row = Row::new(palette);
    row.add("  ", Role::Plain)
        .add(crate::text::pad_right_cols(label, width), Role::Quiet)
        .join(value);
    row
}
