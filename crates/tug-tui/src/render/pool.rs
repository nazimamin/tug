//! Account pool renderer with providers stacked as groups.
//!
//! Each group title row labels the quota windows reported by its accounts. Each
//! account row shows the cursor marker, status glyph, account name, plan or
//! state tag, and one cell per quota window.

use tug_protocol::{Account, AccountCredit, AccountState, AuthKind, Provider, ThresholdKey};

use super::{Palette, Role, Row};
use crate::layout::{
    BarCell, PoolGeometry, Tier, Tone, WindowReading, longest_name, pool_geometry, provider_groups,
};
use crate::pool::{
    Status, WindowKey, api_rate_heat, api_rate_summary, credit_reading, credit_tag,
    cycle_spend_words, group_windows, pays_per_request, plan_tag, pool_total, reading, route_marks,
    route_window, routes_to, status, usage_cost, usage_volume,
};
use crate::state::{Focus, Mode, State, error_words, provider_label};
use crate::text::{align_right_cols, display_width, format_reset, pad_right_cols, sanitize_line};

/// The pool's rows, ready to be windowed by the height plan.
pub(super) struct Pool {
    groups: Vec<Group>,
    empty: Option<Row>,
    palette: Palette,
    tier: Tier,
}

struct Group {
    title: Row,
    rows: Vec<Row>,
    cursor: Option<usize>,
}

/// How the cursor shows on a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    None,
    Thick,
    Thin,
    Grabbed,
}

impl Pool {
    pub(super) fn build(state: &State, cols: usize, now_ms: i64, palette: Palette) -> Self {
        if state.accounts.is_empty() {
            let mut row = Row::new(palette);
            row.add("  No accounts yet. Press a to add one.", Role::Watch);
            return Self {
                groups: Vec::new(),
                empty: Some(row),
                palette,
                tier: crate::layout::tier(cols),
            };
        }
        let order = state.display_order(false, now_ms);
        let grouped = provider_groups(&state.accounts, &order);
        let windows: Vec<Vec<WindowKey>> = grouped
            .iter()
            .map(|(provider, idx)| {
                let accounts: Vec<&Account> = idx.iter().map(|&i| &state.accounts[i]).collect();
                group_windows(state, *provider, &accounts)
            })
            .collect();
        let all: Vec<&Account> = state.accounts.iter().collect();
        let most = windows.iter().map(Vec::len).max().unwrap_or(1);
        let geom = fit_heads(cols, longest_name(&all), most, &grouped);
        let cursor_id = state.cursor_account(now_ms).map(|a| a.id);
        let groups = grouped
            .iter()
            .zip(&windows)
            .map(|((provider, idx), keys)| {
                let ctx = RowCtx {
                    state,
                    geom,
                    keys,
                    now_ms,
                    palette,
                };
                let rows: Vec<Row> = idx
                    .iter()
                    .map(|&i| {
                        account_row(
                            &ctx,
                            &state.accounts[i],
                            cursor_mark(state, &state.accounts[i], cursor_id),
                        )
                    })
                    .collect();
                Group {
                    title: group_row(&ctx, *provider, idx.len()),
                    cursor: idx
                        .iter()
                        .position(|&i| Some(state.accounts[i].id) == cursor_id),
                    rows,
                }
            })
            .collect();
        Self {
            groups,
            empty: None,
            palette,
            tier: geom.tier,
        }
    }

    /// The tier the pool settled on, which may be narrower than the
    /// terminal's when many windows leave the bars no room.
    pub(super) fn tier(&self) -> Tier {
        self.tier
    }

    /// Rows without blank lines.
    pub(super) fn rows(&self) -> usize {
        if self.empty.is_some() {
            return 1;
        }
        self.groups.iter().map(|g| 1 + g.rows.len()).sum()
    }

    /// Provider groups.
    pub(super) fn groups(&self) -> usize {
        self.groups.len().max(1)
    }

    /// The rows to draw: all of them with blank lines between groups when
    /// `spaced`, or `visible` rows around the cursor.
    pub(super) fn lines(self, visible: usize, spaced: bool) -> Vec<Row> {
        if let Some(empty) = self.empty {
            return vec![empty];
        }
        let total = self.rows();
        let mut out = Vec::with_capacity(total + self.groups.len());
        let mut cursor_at = 0;
        for (i, group) in self.groups.into_iter().enumerate() {
            if i > 0 && spaced && visible >= total {
                out.push(Row::new(self.palette));
            }
            if let Some(c) = group.cursor {
                cursor_at = out.len() + 1 + c;
            }
            out.push(group.title);
            out.extend(group.rows);
        }
        if visible >= total {
            return out;
        }
        let start = cursor_at
            .saturating_sub(visible / 2)
            .min(out.len().saturating_sub(visible));
        out.into_iter().skip(start).take(visible).collect()
    }
}

/// The pool's geometry, with the name column widened when a group's title
/// (`Claude  5 accounts`) would not fit before the first window label.
fn fit_heads(
    cols: usize,
    longest: usize,
    windows: usize,
    groups: &[(Provider, Vec<usize>)],
) -> PoolGeometry {
    let geom = pool_geometry(cols, longest, windows);
    if geom.tier == Tier::Narrow {
        return geom;
    }
    let need = groups
        .iter()
        .map(|(provider, idx)| {
            1 + display_width(provider_label(*provider))
                + display_width(&format!("  {} accounts", idx.len()))
                + 1
        })
        .max()
        .unwrap_or(0);
    if need <= geom.left {
        return geom;
    }
    let wider = pool_geometry(cols, longest + need - geom.left, windows);
    if wider.tier == geom.tier && wider.bar >= crate::layout::BAR_MIN {
        wider
    } else {
        geom
    }
}

fn cursor_mark(state: &State, account: &Account, cursor_id: Option<u64>) -> Cursor {
    if Some(account.id) != cursor_id {
        return Cursor::None;
    }
    if state.grabbed {
        return Cursor::Grabbed;
    }
    let pool_has_keys = state.focus == Focus::Pool
        && matches!(
            state.mode,
            Mode::Dashboard | Mode::Send(_) | Mode::Resets(_) | Mode::Confirm(_) | Mode::Prompt(_)
        );
    if pool_has_keys {
        Cursor::Thick
    } else {
        Cursor::Thin
    }
}

struct RowCtx<'a> {
    state: &'a State,
    geom: PoolGeometry,
    keys: &'a [WindowKey],
    now_ms: i64,
    palette: Palette,
}

fn group_row(ctx: &RowCtx<'_>, provider: Provider, count: usize) -> Row {
    let geom = ctx.geom;
    let label = provider_label(provider);
    let long = if count == 1 {
        "  1 account".to_owned()
    } else {
        format!("  {count} accounts")
    };
    // The count shortens, then goes, so the window labels stay over their
    // cells.
    let count_text = [long, format!("  {count}"), String::new()]
        .into_iter()
        .filter(|c| geom.tier != Tier::Narrow || !c.contains("account"))
        .find(|c| 1 + display_width(label) + display_width(c) < geom.left)
        .unwrap_or_default();
    let mut row = Row::new(ctx.palette);
    row.add(" ", Role::Plain)
        .add(label, Role::Bold)
        .add(count_text, Role::Quiet)
        .pad_to(geom.left);
    for i in 0..geom.windows {
        if i > 0 {
            row.gap(geom.gap);
        }
        let Some(&key) = ctx.keys.get(i) else {
            row.gap(geom.cell);
            continue;
        };
        if geom.tier == Tier::Narrow {
            row.add(align_right_cols(key.label(), geom.cell), Role::Quiet);
            continue;
        }
        let mut label = format!(" {}", key.label());
        if geom.tier == Tier::Wide
            && let Some(total) = pool_total(ctx.state, provider, key)
        {
            label.push_str(&format!(" · pool {}", percent(total)));
        }
        row.add(pad_right_cols(&label, geom.cell), Role::Quiet);
    }
    row
}

fn account_row(ctx: &RowCtx<'_>, account: &Account, cursor: Cursor) -> Row {
    let state = ctx.state;
    let geom = ctx.geom;
    let st = status(state, account);
    let dim = st == Status::Off;
    let mut row = account_row_prefix(ctx, account, cursor, st, dim);
    if let AccountState::Error { code, remedy, .. } = &account.state {
        let lead = usize::from(geom.tier != Tier::Narrow);
        row.gap(lead).add(error_words(*code), Role::Stop);
        if let Some(fix) = remedy {
            row.add(" · fix: ", Role::Quiet)
                .add(sanitize_line(fix.as_str(), 128), Role::Plain);
        }
        return row;
    }
    let cells: Vec<Option<WindowReading>> = (0..geom.windows)
        .map(|i| {
            ctx.keys
                .get(i)
                .and_then(|&key| reading(state, account, key, ctx.now_ms))
        })
        .collect();
    let windowless = cells.iter().all(Option::is_none)
        && (account.auth_kind == AuthKind::ApiKey || account.backend_quota.is_some());
    if account.credit.is_some() || windowless {
        return metered_row(ctx, row, account, dim);
    }
    let marks = route_marks(state, account.id);
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            row.gap(geom.gap);
        }
        let Some(reading) = cell else {
            row.gap(geom.cell);
            continue;
        };
        let key = ctx.keys.get(i).copied();
        let mark = key.and_then(|k| marks.iter().find(|(w, _)| *w == k).map(|(_, c)| *c));
        row.join(window_cell(ctx, reading, mark, dim));
    }
    row
}

/// A row with no quota window to draw: an API key, an account with prepaid
/// credit or pay-as-you-go spend, a custom upstream. Where the bars start it
/// says what the account has cost and served, money first, and then it
/// names the routes that send requests to it.
fn metered_row(ctx: &RowCtx<'_>, mut row: Row, account: &Account, dim: bool) -> Row {
    let narrow = ctx.geom.tier == Tier::Narrow;
    if !narrow {
        // The lead slot of a window cell, so the words start where bars do.
        row.gap(1);
    }
    let words_from = row.width();
    let plain = if dim { Role::Quiet } else { Role::Plain };
    match account.credit.as_ref() {
        Some(credit) if credit.amount_minor.is_some() => {
            if !narrow {
                row.add("credit", Role::Quiet)
                    .join(window_cell(ctx, credit_reading(credit), None, dim))
                    .gap(2);
            }
            row.add(credit_tag(credit), credit_tag_role(credit, dim));
        }
        Some(credit) => {
            let words = cycle_spend_words(credit).unwrap_or_else(|| credit_tag(credit));
            row.add(words, credit_tag_role(credit, dim));
        }
        None => metered_words(ctx, &mut row, account, plain),
    }
    if !narrow {
        rate_chip(ctx, &mut row, account, words_from, dim);
        route_chips(ctx, &mut row, account, words_from, dim);
    }
    row
}

/// From this share of a key's tightest per-minute limit, the row names it.
const RATE_SHOWN_FROM: f64 = 0.5;
/// From this share, it is yellow.
const RATE_WATCH_FROM: f64 = 0.75;

/// `91% of rate limit`, once half of an API key's tightest per-minute limit
/// is used: yellow from three quarters, red at the key's switch threshold.
fn rate_chip(ctx: &RowCtx<'_>, row: &mut Row, account: &Account, words_from: usize, dim: bool) {
    let Some(heat) = account
        .quota
        .api
        .as_ref()
        .and_then(|api| api_rate_heat(api, ctx.now_ms))
        .filter(|&heat| heat >= RATE_SHOWN_FROM)
    else {
        return;
    };
    let role = if dim {
        Role::Quiet
    } else if heat >= ctx.state.threshold_for(account, ThresholdKey::Tokens) {
        Role::Stop
    } else if heat >= RATE_WATCH_FROM {
        Role::Watch
    } else {
        Role::Plain
    };
    if row.width() > words_from {
        row.add(" · ", Role::Quiet);
    }
    row.add(format!("{} of rate limit", percent(heat)), role);
}

/// What an account without credit says for itself: its backend's balance,
/// or the last 7 days as `~$13.50 in 7d · 37 req · 12.7M tok`.
fn metered_words(ctx: &RowCtx<'_>, row: &mut Row, account: &Account, plain: Role) {
    if let Some(backend) = account.backend_quota.as_ref() {
        row.add(sanitize_line(backend.label.as_str(), 12), Role::Quiet)
            .add(" ", Role::Plain)
            .add(sanitize_line(backend.text.as_str(), 64), plain);
        return;
    }
    let totals = ctx.state.account_usage.get(&account.id);
    let Some(volume) = totals.and_then(usage_volume) else {
        // Nothing served in 7 days: the limits the provider stated, if any.
        if let Some(rate) = account.quota.api.as_ref().and_then(api_rate_summary) {
            row.add(format!("{rate} per min"), Role::Quiet);
        }
        return;
    };
    let cost = totals
        .and_then(usage_cost)
        .filter(|_| pays_per_request(account));
    match cost {
        Some(cost) => {
            row.add(cost, plain).add(" in 7d", Role::Quiet);
            if ctx.geom.tier != Tier::Narrow {
                row.add(format!(" · {volume}"), Role::Quiet);
            }
        }
        None => {
            row.add(volume, plain).add(" in 7d", Role::Quiet);
        }
    }
}

/// Names each route that sends requests to a row without windows:
/// `▸ routes fable reqs`, the mark in the rule's color. A route of a window the
/// group labels stands under that label, where the mark of a row with bars
/// stands, when the words before it leave the room. Any other follows the
/// words.
fn route_chips(ctx: &RowCtx<'_>, row: &mut Row, account: &Account, words_from: usize, dim: bool) {
    let geom = ctx.geom;
    for route in routes_to(ctx.state, account.id) {
        let column = route_window(route)
            .and_then(|window| ctx.keys.iter().position(|key| *key == window))
            .map(|i| geom.left + i * (geom.cell + geom.gap));
        match column {
            Some(column) if row.width() == words_from || row.width() + 2 <= column => {
                row.pad_to(column);
            }
            Some(_) | None => {
                if row.width() > words_from {
                    row.add(" · ", Role::Quiet);
                }
            }
        }
        let mark = if dim {
            Role::Quiet
        } else {
            Role::Mark(route.color)
        };
        row.add("▸", mark).add(
            format!(" routes {} reqs", sanitize_line(route.name.as_str(), 18)),
            if dim { Role::Quiet } else { Role::Plain },
        );
    }
}

fn account_row_prefix(
    ctx: &RowCtx<'_>,
    account: &Account,
    cursor: Cursor,
    st: Status,
    dim: bool,
) -> Row {
    let state = ctx.state;
    let geom = ctx.geom;
    let mut row = Row::new(ctx.palette);
    match cursor {
        Cursor::None => row.add(" ", Role::Plain),
        Cursor::Thick => row.add("▌", Role::You),
        Cursor::Thin => row.add("▏", Role::Quiet),
        Cursor::Grabbed => row.add("↕", Role::You),
    };
    let (glyph, glyph_role) = gutter(state, account, st);
    row.add(glyph, glyph_role).add(" ", Role::Plain);
    let name_role = if dim {
        Role::Quiet
    } else if cursor == Cursor::Thick || cursor == Cursor::Grabbed {
        Role::Bold
    } else {
        Role::Plain
    };
    row.add(
        pad_right_cols(&sanitize_line(account.name.as_str(), 256), geom.name),
        name_role,
    );
    if geom.tier == Tier::Wide {
        let (tag, tag_role) = match st.word(ctx.now_ms) {
            Some(word) => (word, status_role(st)),
            None => (plan_tag(state, account).unwrap_or_default(), Role::Quiet),
        };
        row.gap(2)
            .add(pad_right_cols(&tag, geom.tag), tag_role)
            .gap(1);
    } else {
        row.gap(1);
    }
    row
}

fn credit_tag_role(credit: &AccountCredit, dim: bool) -> Role {
    if dim {
        return Role::Quiet;
    }
    let reading = if credit.amount_minor.is_some() {
        if credit.remaining_minor == Some(0) {
            return Role::Stop;
        }
        credit.remaining_minor
    } else {
        credit.spent_minor
    };
    match reading {
        None if credit.error.is_some() => Role::Stop,
        None => Role::Quiet,
        Some(_) if credit.error.is_some() || credit.incomplete.is_some() => Role::Watch,
        Some(_) => Role::You,
    }
}

/// The gutter glyph and its role. While the send sheet is open, the
/// account it would send to shows `○` when nothing else marks it.
fn gutter(state: &State, account: &Account, st: Status) -> (&'static str, Role) {
    if st == Status::Ready
        && let Mode::Send(ui) = &state.mode
        && ui.account == account.id
    {
        return ("○", Role::You);
    }
    (st.glyph(), status_role(st))
}

fn status_role(st: Status) -> Role {
    match st {
        Status::Off => Role::Quiet,
        Status::Error | Status::Full => Role::Stop,
        Status::Draining(_) | Status::Resting(_) => Role::Watch,
        Status::Serving => Role::Live,
        Status::Ready => Role::Plain,
    }
}

fn tone_role(tone: Tone) -> Role {
    match tone {
        Tone::Calm => Role::Plain,
        Tone::Ahead => Role::Watch,
        Tone::Hot => Role::Stop,
    }
}

fn percent(used: f64) -> String {
    format!("{:.0}%", (used * 100.0).max(0.0))
}

fn window_cell(
    ctx: &RowCtx<'_>,
    reading: WindowReading,
    mark: Option<Option<tug_protocol::RuleColor>>,
    dim: bool,
) -> Row {
    let geom = ctx.geom;
    let tone = reading.tone(ctx.now_ms);
    let quiet_number = dim || reading.used.is_none_or(|u| u <= 0.0);
    let number_role = if quiet_number {
        Role::Quiet
    } else {
        tone_role(tone)
    };
    if geom.tier == Tier::Narrow {
        return narrow_cell(ctx, reading, tone, number_role);
    }
    let mut cell = Row::new(ctx.palette);
    match (reading.full, mark) {
        (true, _) => cell.add("⊘", if dim { Role::Quiet } else { Role::Stop }),
        (false, Some(color)) => cell.add("▸", if dim { Role::Quiet } else { Role::Mark(color) }),
        (false, None) => cell.gap(1),
    };
    cell.join(bar_cells(ctx, reading, tone, dim));
    let Some(used) = reading.used else {
        cell.add("    –", Role::Quiet).gap(5 + geom.reset_gap);
        return cell;
    };
    cell.add(
        format!(" {}", align_right_cols(&percent(used), 4)),
        number_role,
    );
    let countdown = reading
        .resets_at_ms
        .and_then(|at| format_reset(at, ctx.now_ms))
        .unwrap_or_default();
    let countdown_role = if reading.full && !dim {
        Role::Plain
    } else {
        Role::Quiet
    };
    cell.gap(geom.reset_gap)
        .add(pad_right_cols(&countdown, 5), countdown_role);
    cell
}

/// One number and its flag: `▲ 61%`, `⊘ 99%`.
fn narrow_cell(ctx: &RowCtx<'_>, reading: WindowReading, tone: Tone, number_role: Role) -> Row {
    let mut cell = Row::new(ctx.palette);
    let Some(used) = reading.used else {
        cell.add("    –", Role::Quiet);
        return cell;
    };
    let flag = if reading.full {
        "⊘"
    } else if tone == Tone::Calm {
        " "
    } else {
        "▲"
    };
    cell.add(flag, tone_role(tone))
        .add(align_right_cols(&percent(used), 4), number_role);
    cell
}

/// The line bar: fill in the window's tone, track quiet, tick plain.
fn bar_cells(ctx: &RowCtx<'_>, reading: WindowReading, tone: Tone, dim: bool) -> Row {
    let fill_role = if dim { Role::Quiet } else { tone_role(tone) };
    let tick_role = if dim { Role::Quiet } else { Role::Plain };
    let mut bar = Row::new(ctx.palette);
    for part in reading.bar(ctx.geom.bar, ctx.now_ms) {
        let role = match part {
            BarCell::Fill | BarCell::FillTick => fill_role,
            BarCell::TrackTick => tick_role,
            BarCell::Track => Role::Quiet,
        };
        bar.add(part.glyph().to_string(), role);
    }
    bar
}
