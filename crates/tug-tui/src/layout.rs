//! Pure layout calculations for the `tug-tui` dashboard.
//!
//! Computes width tiers, pool column geometry, line bars with clock ticks and
//! pacing tones, activity feed columns, priority-based key bar truncation, and
//! vertical height allocation. Every function is pure arithmetic over sizes and
//! readings so layout rules can be tested without a terminal.

use tug_protocol::{Account, Provider, Quota};

/// Minimum usable terminal width.
pub const MIN_WIDTH: u16 = 40;
/// Minimum usable terminal height.
pub const MIN_HEIGHT: u16 = 8;
/// 5-hour rolling window duration in milliseconds.
pub const FIVE_HOUR_MS: i64 = 5 * 3_600 * 1_000;
/// 7-day rolling window duration in milliseconds.
pub const SEVEN_DAY_MS: i64 = 7 * 24 * 3_600 * 1_000;
/// Points of use ahead of the clock past which a window turns red.
pub const HOT_POINTS: f64 = 15.0;
/// Widest terminal of the middle tier plus one: from here on the pool shows
/// the plan column and the pool totals.
pub const WIDE_FROM: usize = 118;
/// Narrowest terminal that still draws bars in the pool.
pub const MEDIUM_FROM: usize = 76;
/// Longest account name the pool gives room to.
pub const NAME_MAX: usize = 26;
/// Shortest name column a bar layout accepts before it falls to the next tier.
pub const NAME_MIN: usize = 8;
/// Width of the plan or state column on the wide tier.
pub const TAG_W: usize = 8;
/// Shortest bar the pool draws.
pub const BAR_MIN: usize = 6;
/// Longest bar on the wide tier.
pub const BAR_MAX_WIDE: usize = 16;
/// Longest bar on the middle tier.
pub const BAR_MAX_MEDIUM: usize = 12;
/// Width of a bar in the detail pane on the narrow tier.
pub const DETAIL_BAR_W: usize = 20;
/// Feed rows the height plan tries to keep before it gives up blank lines
/// and detail lines.
pub const FEED_WANT: usize = 8;

/// Every glyph the dashboard draws, each one terminal cell wide.
pub const GLYPHS: [&str; 22] = [
    "●", "○", "⊘", "◷", "▽", "✗", "–", "▸", "▲", "⇄", "▌", "▏", "━", "─", "┯", "┬", "⏎", "│", "…",
    "↑", "↓", "·",
];

/// A width tier: how much a row can say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 118 columns and up: plan column, pool totals, two-column detail.
    Wide,
    /// 76 to 117 columns: bars shrink, the plan column goes.
    Medium,
    /// Under 76 columns: one percentage for each window.
    Narrow,
}

/// The tier of a terminal `cols` wide.
#[must_use]
pub fn tier(cols: usize) -> Tier {
    if cols >= WIDE_FROM {
        Tier::Wide
    } else if cols >= MEDIUM_FROM {
        Tier::Medium
    } else {
        Tier::Narrow
    }
}

/// How a window's use compares with its clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// On pace or behind it, or no clock to compare with: no color.
    Calm,
    /// Ahead of the clock by up to 15 points: yellow.
    Ahead,
    /// More than 15 points ahead, or at the switch threshold: red.
    Hot,
}

/// One quota window as the bar maths needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowReading {
    /// Share used, `0.0` and up, or `None` before a reading.
    pub used: Option<f64>,
    /// When the window resets (Unix ms), when stated.
    pub resets_at_ms: Option<i64>,
    /// The window's length in milliseconds.
    pub length_ms: i64,
    /// Whether the window is at its switch threshold.
    pub full: bool,
}

impl WindowReading {
    /// How far the window's clock has run, `0.0..=1.0`, or `None` when no
    /// reset in the future says.
    #[must_use]
    pub fn elapsed(&self, now_ms: i64) -> Option<f64> {
        let resets = self.resets_at_ms?;
        let left = resets.saturating_sub(now_ms);
        if left <= 0 || self.length_ms <= 0 {
            return None;
        }
        let elapsed = self.length_ms.saturating_sub(left).max(0) as f64;
        Some((elapsed / self.length_ms as f64).clamp(0.0, 1.0))
    }

    /// The window's tone: red at the threshold, otherwise by how far the use
    /// runs ahead of the clock.
    #[must_use]
    pub fn tone(&self, now_ms: i64) -> Tone {
        if self.full {
            return Tone::Hot;
        }
        let (Some(used), Some(elapsed)) = (self.used, self.elapsed(now_ms)) else {
            return Tone::Calm;
        };
        let ahead = used * 100.0 - elapsed * 100.0;
        if ahead <= 0.0 {
            Tone::Calm
        } else if ahead <= HOT_POINTS {
            Tone::Ahead
        } else {
            Tone::Hot
        }
    }

    /// The bar's cells, `width` of them.
    #[must_use]
    pub fn bar(&self, width: usize, now_ms: i64) -> Vec<BarCell> {
        let Some(used) = self.used else {
            return vec![BarCell::Track; width];
        };
        let fill = fill_cells(used, width);
        let tick = if self.full {
            None
        } else {
            self.elapsed(now_ms)
                .map(|e| ((e * width as f64) as usize).min(width.saturating_sub(1)))
        };
        (0..width)
            .map(|i| match (i < fill, Some(i) == tick) {
                (true, true) => BarCell::FillTick,
                (true, false) => BarCell::Fill,
                (false, true) => BarCell::TrackTick,
                (false, false) => BarCell::Track,
            })
            .collect()
    }
}

fn fill_cells(used: f64, width: usize) -> usize {
    if used <= 0.0 || width == 0 {
        return 0;
    }
    let cells = (used.min(1.0) * width as f64).round_ties_even() as usize;
    cells.clamp(1, width)
}

/// One cell of a line bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarCell {
    /// Used share: `━`.
    Fill,
    /// Used share with the clock's tick: `┯`.
    FillTick,
    /// Unused track: `─`.
    Track,
    /// Unused track with the clock's tick: `┬`.
    TrackTick,
}

impl BarCell {
    /// The cell's glyph.
    #[must_use]
    pub fn glyph(self) -> char {
        match self {
            Self::Fill => '━',
            Self::FillTick => '┯',
            Self::Track => '─',
            Self::TrackTick => '┬',
        }
    }
}

/// Whether `quota` meters a 5-hour window.
#[must_use]
pub fn has_session_window(quota: &Quota) -> bool {
    quota.five_hour.used.is_some() || quota.five_hour_stated != Some(false)
}

/// Whether `quota` meters a shared weekly window.
#[must_use]
pub fn has_weekly_window(quota: &Quota) -> bool {
    quota.weekly.used.is_some() || quota.weekly_stated != Some(false)
}

/// Column geometry of the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolGeometry {
    /// The tier the pool settled on, which can be narrower than the
    /// screen's when many windows share the row.
    pub tier: Tier,
    /// Account name column.
    pub name: usize,
    /// Plan or state column, 0 when absent.
    pub tag: usize,
    /// Bar width, 0 on the narrow tier.
    pub bar: usize,
    /// One window cell's width.
    pub cell: usize,
    /// Gap between window cells.
    pub gap: usize,
    /// Columns before the first window cell.
    pub left: usize,
    /// Window cells on each row.
    pub windows: usize,
    /// Spaces between the percentage and the countdown.
    pub reset_gap: usize,
}

impl PoolGeometry {
    /// Width of all the window cells with their gaps.
    #[must_use]
    pub fn region(&self) -> usize {
        self.windows * self.cell + self.windows.saturating_sub(1) * self.gap
    }
}

/// Computes the pool's columns for a terminal `cols` wide, the longest
/// account name and the most windows any group shows.
#[must_use]
pub fn pool_geometry(cols: usize, longest: usize, windows: usize) -> PoolGeometry {
    let windows = windows.max(1);
    let room = cols.saturating_sub(1);
    let longest = longest.clamp(1, NAME_MAX);
    if tier(cols) == Tier::Wide {
        let gap = 2;
        let left = 3 + longest + 2 + TAG_W + 1;
        let bar = room.saturating_sub(left + windows * 13 + (windows - 1) * gap) / windows;
        if bar >= BAR_MIN {
            let bar = bar.min(BAR_MAX_WIDE);
            return PoolGeometry {
                tier: Tier::Wide,
                name: longest,
                tag: TAG_W,
                bar,
                cell: bar + 13,
                gap,
                left,
                windows,
                reset_gap: 2,
            };
        }
    }
    if tier(cols) != Tier::Narrow
        && let Some(geom) = medium_geom(room, longest, windows)
    {
        return geom;
    }
    let gap = 1;
    let fit = room.saturating_sub(4 + windows * 5 + (windows - 1) * gap);
    let name = longest.min(fit).max(1);
    PoolGeometry {
        tier: Tier::Narrow,
        name,
        tag: 0,
        bar: 0,
        cell: 5,
        gap,
        left: 4 + name,
        windows,
        reset_gap: 0,
    }
}

fn medium_geom(room: usize, longest: usize, windows: usize) -> Option<PoolGeometry> {
    let gap = 1;
    let fixed = |bar: usize| 4 + windows * (bar + 12) + (windows - 1) * gap;
    let mut name = longest;
    let mut bar = room.saturating_sub(4 + name + windows * 12 + (windows - 1) * gap) / windows;
    if bar < BAR_MIN {
        bar = BAR_MIN;
        name = room.checked_sub(fixed(bar))?;
        if name < NAME_MIN {
            return None;
        }
        name = name.min(longest);
    }
    let bar = bar.min(BAR_MAX_MEDIUM);
    Some(PoolGeometry {
        tier: Tier::Medium,
        name,
        tag: 0,
        bar,
        cell: bar + 12,
        gap,
        left: 4 + name,
        windows,
        reset_gap: 1,
    })
}

/// Column widths of the activity feed for a tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityGeometry {
    /// The tier.
    pub tier: Tier,
    /// Indent before the time.
    pub indent: usize,
    /// Time column: `HH:MM:SS`, or `HH:MM` on the narrow tier.
    pub time: usize,
    /// Session column.
    pub session: usize,
    /// Model and effort column.
    pub model: usize,
    /// Account column.
    pub account: usize,
    /// Status column.
    pub status: usize,
    /// Duration column.
    pub took: usize,
    /// Gap between columns.
    pub gap: usize,
    /// Whether the cache column shows.
    pub cache: bool,
}

/// The activity columns for a terminal `cols` wide.
#[must_use]
pub fn activity_geometry(cols: usize) -> ActivityGeometry {
    match tier(cols) {
        Tier::Wide => ActivityGeometry {
            tier: Tier::Wide,
            indent: 2,
            time: 8,
            session: 7,
            model: 22,
            account: 28,
            status: 3,
            took: 6,
            gap: 2,
            cache: true,
        },
        Tier::Medium => ActivityGeometry {
            tier: Tier::Medium,
            indent: 2,
            time: 8,
            session: 7,
            model: 16,
            account: 19,
            status: 3,
            took: 5,
            gap: 2,
            cache: true,
        },
        Tier::Narrow => ActivityGeometry {
            tier: Tier::Narrow,
            indent: 1,
            time: 5,
            session: 6,
            model: 13,
            account: 11,
            status: 3,
            took: 5,
            gap: 1,
            cache: false,
        },
    }
}

/// One entry of the key bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyItem {
    /// A key, what it does, and its priority: the highest number leaves
    /// first when the bar is too wide.
    Key {
        /// The key as printed.
        key: &'static str,
        /// What it does.
        label: &'static str,
        /// Drop priority.
        priority: u8,
    },
    /// A divider between groups of keys.
    Divider,
}

/// Columns the key bar needs for `items`, with dividers tidied.
#[must_use]
pub fn key_bar_width(items: &[KeyItem]) -> usize {
    let mut width = 1;
    let mut first = true;
    for item in items {
        match item {
            KeyItem::Divider => width += 3,
            KeyItem::Key { key, label, .. } => {
                if !first {
                    width += 3;
                }
                first = false;
                width += crate::text::display_width(key) + 1 + crate::text::display_width(label);
            }
        }
    }
    width
}

/// Drops keys by priority until the bar fits `cols - 1` columns, and
/// removes dividers left at the ends or side by side.
#[must_use]
pub fn fit_keys(items: &[KeyItem], cols: usize) -> Vec<KeyItem> {
    let mut kept: Vec<KeyItem> = items.to_vec();
    loop {
        let tidy = tidy_dividers(&kept);
        if key_bar_width(&tidy) <= cols.saturating_sub(1) {
            return tidy;
        }
        let worst = kept
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                KeyItem::Key { priority, .. } => Some((idx, *priority)),
                KeyItem::Divider => None,
            })
            .fold(
                None,
                |worst: Option<(usize, u8)>, (idx, priority)| match worst {
                    Some((_, worst_priority)) if worst_priority >= priority => worst,
                    _ => Some((idx, priority)),
                },
            );
        let Some((at, _)) = worst else {
            return tidy;
        };
        kept.remove(at);
    }
}

fn tidy_dividers(items: &[KeyItem]) -> Vec<KeyItem> {
    let mut out: Vec<KeyItem> = Vec::with_capacity(items.len());
    for item in items {
        if *item == KeyItem::Divider && out.last().is_none_or(|last| *last == KeyItem::Divider) {
            continue;
        }
        out.push(item.clone());
    }
    while out.last() == Some(&KeyItem::Divider) {
        out.pop();
    }
    out
}

/// What the height plan is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeightNeeds {
    /// Terminal rows.
    pub height: usize,
    /// Whether the status line has a second line.
    pub banner: bool,
    /// Pool rows: group titles and accounts, without blank lines.
    pub pool: usize,
    /// Provider groups in the pool.
    pub groups: usize,
    /// Lines the detail pane would like under its title.
    pub detail: usize,
    /// Whether the detail pane holds a sheet or a question that the keys act
    /// on: it then keeps its lines while the feed shrinks to one row and the
    /// pool scrolls.
    pub keep_detail: bool,
    /// Rows the feed has to show under its title and column heads.
    pub feed_rows: usize,
}

/// Which rows each part of the dashboard gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeightPlan {
    /// Blank line after the status line.
    pub after_status: bool,
    /// Blank lines between provider groups.
    pub between_groups: bool,
    /// Blank line after the pool.
    pub after_pool: bool,
    /// Blank line after the detail pane.
    pub after_detail: bool,
    /// Pool rows shown (it scrolls around the cursor when this is short).
    pub pool: usize,
    /// Detail lines under its title, or `None` when the detail pane is hidden.
    pub detail: Option<usize>,
    /// Feed rows under the feed's title and column heads.
    pub feed: usize,
}

impl HeightPlan {
    fn blanks(&self, groups: usize) -> usize {
        usize::from(self.after_status)
            + usize::from(self.between_groups) * groups.saturating_sub(1)
            + usize::from(self.after_pool)
            + usize::from(self.after_detail && self.detail.is_some())
    }
}

/// Allocates vertical rows across the pool, detail pane, and feed.
///
/// When space is tight and the feed would receive fewer than [`FEED_WANT`]
/// rows (or fewer rows than it has), blank separator lines are dropped first,
/// followed by detail lines, the detail pane itself, and finally pool scrolling
/// so the feed keeps at least one row.
#[must_use]
pub fn plan_height(needs: HeightNeeds) -> HeightPlan {
    let available_rows = needs.height.saturating_sub(2 + usize::from(needs.banner));
    let target_feed_rows = if needs.keep_detail {
        1
    } else {
        needs.feed_rows.clamp(1, FEED_WANT)
    };
    let mut plan = HeightPlan {
        after_status: true,
        between_groups: true,
        after_pool: true,
        after_detail: true,
        pool: needs.pool,
        detail: (needs.detail > 0).then_some(needs.detail),
        feed: 0,
    };
    let feed_room = |p: &HeightPlan| -> isize {
        let detail = p.detail.map_or(0, |d| d + 1);
        available_rows as isize
            - p.pool as isize
            - p.blanks(needs.groups) as isize
            - detail as isize
            - 2
    };
    let steps: [fn(&mut HeightPlan) -> bool; 4] = [
        |p| std::mem::replace(&mut p.between_groups, false),
        |p| std::mem::replace(&mut p.after_detail, false),
        |p| std::mem::replace(&mut p.after_pool, false),
        |p| std::mem::replace(&mut p.after_status, false),
    ];
    for step in steps {
        if feed_room(&plan) >= target_feed_rows as isize {
            break;
        }
        step(&mut plan);
    }
    if needs.keep_detail && feed_room(&plan) < 1 {
        let deficit = (1 - feed_room(&plan)) as usize;
        plan.pool = plan.pool.saturating_sub(deficit).max(1);
    }
    while feed_room(&plan) < target_feed_rows as isize {
        match plan.detail {
            Some(d) if d > 1 => plan.detail = Some(d - 1),
            Some(_) if needs.keep_detail => break,
            Some(_) => plan.detail = None,
            None => break,
        }
    }
    if feed_room(&plan) < 1 {
        let deficit = (1 - feed_room(&plan)) as usize;
        plan.pool = plan.pool.saturating_sub(deficit).max(1);
    }
    plan.feed = feed_room(&plan).max(0) as usize;
    plan
}

/// The longest account name in `accounts`, in display columns.
#[must_use]
pub fn longest_name(accounts: &[&Account]) -> usize {
    accounts
        .iter()
        .map(|a| crate::text::display_width(a.name.as_str()))
        .max()
        .unwrap_or(1)
}

/// Splits ordered indices into provider groups, Claude first.
#[must_use]
pub fn provider_groups(accounts: &[Account], order: &[usize]) -> Vec<(Provider, Vec<usize>)> {
    let mut groups: Vec<(Provider, Vec<usize>)> = Vec::new();
    for &idx in order {
        let Some(acct) = accounts.get(idx) else {
            continue;
        };
        if let Some((_, list)) = groups.iter_mut().find(|(p, _)| *p == acct.provider) {
            list.push(idx);
        } else {
            groups.push((acct.provider, vec![idx]));
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    const NOW: i64 = 1_000_000_000_000;
    const MIN: i64 = 60_000;

    fn win(used: Option<f64>, left_min: Option<i64>, length: i64, full: bool) -> WindowReading {
        WindowReading {
            used,
            resets_at_ms: left_min.map(|m| NOW + m * MIN),
            length_ms: length,
            full,
        }
    }

    fn draw(w: &WindowReading, width: usize) -> String {
        w.bar(width, NOW).into_iter().map(BarCell::glyph).collect()
    }

    #[test]
    fn bars_and_ticks_match_the_design_frames() {
        let five = FIVE_HOUR_MS;
        let week = SEVEN_DAY_MS;
        let three_days_four_hours = 3 * 1440 + 4 * 60;
        assert_eq!(
            draw(&win(Some(0.42), Some(134), five, false), 12),
            "━━━━━─┬─────"
        );
        assert_eq!(
            draw(
                &win(Some(0.61), Some(three_days_four_hours), week, false),
                12
            ),
            "━━━━━━┯─────"
        );
        assert_eq!(
            draw(&win(Some(0.99), Some(1920), week, true), 12),
            "━━━━━━━━━━━━"
        );
        assert_eq!(draw(&win(Some(0.0), None, five, false), 12), "────────────");
        assert_eq!(draw(&win(None, None, five, false), 12), "────────────");
        assert_eq!(
            draw(&win(Some(0.04), Some(6 * 1440 + 960), week, false), 12),
            "┯───────────"
        );
        assert_eq!(
            draw(&win(Some(0.91), Some(134), five, false), 12),
            "━━━━━━┯━━━━─"
        );
        assert_eq!(
            draw(&win(Some(0.42), Some(134), five, false), 20),
            "━━━━━━━━───┬────────"
        );
    }

    #[test]
    fn tone_follows_the_clock_and_the_threshold() {
        let five = FIVE_HOUR_MS;
        // 150 of 300 minutes gone: half the clock.
        assert_eq!(
            win(Some(0.50), Some(150), five, false).tone(NOW),
            Tone::Calm
        );
        assert_eq!(
            win(Some(0.60), Some(150), five, false).tone(NOW),
            Tone::Ahead
        );
        assert_eq!(
            win(Some(0.65), Some(150), five, false).tone(NOW),
            Tone::Ahead
        );
        assert_eq!(win(Some(0.66), Some(150), five, false).tone(NOW), Tone::Hot);
        assert_eq!(win(Some(0.10), Some(299), five, true).tone(NOW), Tone::Hot);
        // No clock: no color, however high the use.
        assert_eq!(win(Some(0.95), None, five, false).tone(NOW), Tone::Calm);
    }

    #[test]
    fn tiers_and_pool_geometryetry_match_the_frames() {
        assert_eq!(tier(120), Tier::Wide);
        assert_eq!(tier(118), Tier::Wide);
        assert_eq!(tier(117), Tier::Medium);
        assert_eq!(tier(76), Tier::Medium);
        assert_eq!(tier(75), Tier::Narrow);

        let wide = pool_geometry(120, 26, 3);
        assert_eq!(
            (wide.tier, wide.bar, wide.left, wide.cell),
            (Tier::Wide, 12, 40, 25)
        );
        let medium = pool_geometry(80, 26, 3);
        assert_eq!(
            (medium.tier, medium.bar, medium.name),
            (Tier::Medium, 6, 19)
        );
        let narrow = pool_geometry(50, 26, 3);
        assert_eq!(
            (narrow.tier, narrow.name, narrow.cell),
            (Tier::Narrow, 26, 5)
        );
    }

    #[test]
    fn four_windows_fall_to_a_narrower_tier_without_underflow() {
        for cols in [40, 60, 76, 80, 100, 118, 140, 200] {
            let geom = pool_geometry(cols, 26, 4);
            assert!(geom.left + geom.region() < cols, "{cols}: {geom:?}");
            assert!(geom.name >= 1, "{cols}: {geom:?}");
        }
        assert_eq!(pool_geometry(118, 26, 4).tier, Tier::Medium);
        assert_eq!(pool_geometry(80, 26, 4).tier, Tier::Narrow);
        assert_eq!(pool_geometry(76, 26, 4).tier, Tier::Narrow);
    }

    #[test]
    fn key_bar_drops_the_highest_priority_first_and_tidies_dividers() {
        let k = |key, label, priority| KeyItem::Key {
            key,
            label,
            priority,
        };
        let items = vec![
            k("⏎", "send traffic here", 1),
            k("d", "disable", 2),
            k("c", "cordon", 3),
            k("a", "add account", 8),
            KeyItem::Divider,
            k("tab", "feed", 5),
            k("1-3", "view", 7),
            KeyItem::Divider,
            k("g", "settings", 6),
            k("?", "keys", 2),
            k("q", "quit", 4),
        ];
        assert_eq!(fit_keys(&items, 120), items);
        let at_80 = fit_keys(&items, 80);
        assert!(!at_80.contains(&k("a", "add account", 8)));
        assert!(!at_80.contains(&k("1-3", "view", 7)));
        assert!(!at_80.contains(&k("g", "settings", 6)));
        assert!(at_80.contains(&k("tab", "feed", 5)));
        assert!(key_bar_width(&at_80) <= 79);
        let at_50 = fit_keys(&items, 50);
        assert_eq!(at_50.last(), Some(&k("?", "keys", 2)));
        assert_ne!(at_50.first(), Some(&KeyItem::Divider));
        assert!(
            at_50
                .windows(2)
                .all(|w| w[0] != KeyItem::Divider || w[1] != KeyItem::Divider)
        );
    }

    #[test]
    fn height_plan_gives_up_blank_lines_before_detail_lines() {
        let needs = |height, pool, detail, feed_rows| HeightNeeds {
            height,
            banner: false,
            pool,
            groups: 2,
            detail,
            keep_detail: false,
            feed_rows,
        };
        // 120x31: everything fits.
        let roomy = plan_height(needs(31, 8, 3, 10));
        assert!(roomy.after_status && roomy.between_groups && roomy.after_pool);
        assert_eq!((roomy.detail, roomy.feed), (Some(3), 11));
        // 120x24 with a short feed: the blank lines stay.
        let short_feed = plan_height(needs(24, 8, 3, 3));
        assert!(short_feed.after_detail && short_feed.between_groups);
        // 80x24: blank lines go before the detail shrinks.
        let tight = plan_height(needs(24, 8, 2, 40));
        assert!(!tight.between_groups && !tight.after_detail && !tight.after_pool);
        assert_eq!((tight.detail, tight.feed), (Some(2), 8));
        // 80x15: the detail pane goes, and the feed keeps its rows.
        let tiny = plan_height(needs(15, 8, 2, 40));
        assert_eq!((tiny.detail, tiny.pool), (None, 8));
        assert!(tiny.feed >= 1);
        // A pool taller than the screen scrolls.
        let crowded = plan_height(needs(10, 30, 3, 40));
        assert!(crowded.pool < 30 && crowded.feed >= 1);
    }

    #[test]
    fn height_plan_keeps_a_sheet_whole_by_shrinking_the_feed_and_scrolling_the_pool() {
        let sheet = |height, detail| {
            plan_height(HeightNeeds {
                height,
                banner: false,
                pool: 8,
                groups: 2,
                detail,
                keep_detail: true,
                feed_rows: 40,
            })
        };
        // 80x15 with a two-line question: the pool scrolls, the feed keeps one row.
        let question = sheet(15, 2);
        assert_eq!(question.detail, Some(2));
        assert_eq!(question.feed, 1);
        assert!(question.pool < 8);
        // 50x12 with five choices: the sheet gives up lines only when the
        // pool is down to one row, and never goes.
        let choices = sheet(12, 5);
        assert_eq!(choices.pool, 1);
        assert!(choices.detail.is_some_and(|d| d >= 1));
    }

    #[test]
    fn every_glyph_is_one_cell_wide() {
        for glyph in GLYPHS {
            assert_eq!(UnicodeWidthStr::width(glyph), 1, "{glyph}");
        }
    }
}
