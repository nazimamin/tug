//! Bottom key bar renderer showing actions for the current focus and mode.
//!
//! Only keys that apply to the row under the cursor are shown, dropping lower-priority
//! bindings when the terminal narrows.

use ratatui::text::Line;
use tug_protocol::Account;

use super::{Palette, Role, Row};
use crate::input::rule_removal;
use crate::layout::{KeyItem, fit_keys};
use crate::pool::{can_cordon, send_choices};
use crate::state::{Confirm, Focus, Mode, PromptUi, State, View};
use crate::text::{sanitize_line, strip_controls};

const fn key(key: &'static str, label: &'static str, priority: u8) -> KeyItem {
    KeyItem::Key {
        key,
        label,
        priority,
    }
}

/// The last line of the screen.
pub(super) fn key_bar(state: &State, cols: usize, now_ms: i64, palette: Palette) -> Line<'static> {
    if let Mode::Prompt(ui) = &state.mode {
        return prompt_line(ui, cols, palette).cut(cols);
    }
    let mut items = items(state, now_ms);
    if crate::layout::tier(cols) == crate::layout::Tier::Narrow {
        items.retain(|item| *item != KeyItem::Divider);
        for item in &mut items {
            if let KeyItem::Key { label, .. } = item
                && *label == "send traffic here"
            {
                *label = "send here";
            }
        }
    }
    let mut row = Row::new(palette);
    let mut first = true;
    for item in fit_keys(&items, cols) {
        match item {
            KeyItem::Divider => {
                row.add("  │", Role::Quiet);
            }
            KeyItem::Key { key, label, .. } => {
                row.add(if first { " " } else { "   " }, Role::Plain)
                    .add(key, Role::You)
                    .add(format!(" {label}"), Role::Quiet);
                first = false;
            }
        }
    }
    row.cut(cols)
}

fn items(state: &State, now_ms: i64) -> Vec<KeyItem> {
    match &state.mode {
        Mode::Send(_) => vec![
            key("↑↓", "choose what moves", 3),
            key("⏎", "apply", 1),
            key("esc", "cancel", 2),
        ],
        Mode::Resets(_) => vec![
            key("↑↓", "choose grant", 3),
            key("r", "read fresh", 2),
            key("⏎", "redeem", 1),
            key("esc", "back", 1),
        ],
        Mode::Confirm(Confirm::RedeemReset { force, .. }) => vec![
            key("⏎", if *force { "force redeem" } else { "redeem" }, 1),
            key("esc", "cancel", 1),
        ],
        Mode::Confirm(Confirm::RemoveAccount(_) | Confirm::RemoveRule(_)) => {
            vec![key("⏎", "remove", 1), key("esc", "keep", 1)]
        }
        Mode::Help => vec![key("esc", "close", 1), key("q", "close", 2)],
        Mode::Settings(_) => vec![
            key("↑↓", "move", 2),
            key("⏎", "edit or toggle", 1),
            key("esc", "dashboard", 1),
        ],
        Mode::AddAccount(_) => vec![
            key("↑↓", "choose", 2),
            key("⏎", "continue", 1),
            key("esc", "back", 1),
        ],
        Mode::SignIn(ui) => {
            let mut out = vec![key("⏎", "submit the pasted code", 1)];
            if ui.input.is_empty() && !ui.url.is_empty() {
                out.push(key("c", "copy URL", 2));
            }
            out.push(key("esc", "cancel sign-in", 1));
            out
        }
        Mode::Dashboard | Mode::Prompt(_) => dashboard_items(state, now_ms),
    }
}

fn dashboard_items(state: &State, now_ms: i64) -> Vec<KeyItem> {
    if !state.connected {
        return vec![key("?", "keys", 2), key("q", "quit", 1)];
    }
    let mut out = match state.focus {
        Focus::Pool => pool_items(state, now_ms),
        Focus::Feed => feed_items(state),
    };
    out.push(KeyItem::Divider);
    out.push(key("p", "probe", 10));
    out.push(key("w", "warm-up", 10));
    out.push(key("g", "settings", 6));
    out.push(key("?", "keys", 2));
    out.push(key("q", "quit", 4));
    out
}

fn pool_items(state: &State, now_ms: i64) -> Vec<KeyItem> {
    if state.grabbed {
        return vec![
            key("↑↓", "move", 1),
            key("space", "drop", 1),
            KeyItem::Divider,
            key("tab", "feed", 5),
        ];
    }
    let mut out = Vec::new();
    if let Some(account) = state.cursor_account(now_ms) {
        account_items(state, account, now_ms, &mut out);
    }
    out.push(key("a", "add account", 8));
    out.push(KeyItem::Divider);
    out.push(key("tab", "feed", 5));
    out.push(key("1-3", "view", 7));
    out
}

fn account_items(state: &State, account: &Account, now_ms: i64, out: &mut Vec<KeyItem>) {
    // The key is named only when it would move requests now; `⏎` still
    // opens the sheet on any account.
    if send_choices(state, account, now_ms)
        .iter()
        .any(|c| c.blocked.is_none() && c.caution.is_none())
    {
        out.push(key("⏎", "send traffic here", 1));
    }
    out.push(if account.disabled {
        key("d", "enable", 2)
    } else {
        key("d", "disable", 2)
    });
    if can_cordon(account) {
        out.push(if account.cordoned_at.is_some() {
            key("c", "uncordon", 3)
        } else {
            key("c", "cordon", 3)
        });
    }
    if !can_cordon(account) {
        out.push(key("x", "remove", 3));
    } else {
        out.push(key("x", "remove", 9));
    }
    out.push(key("space", "move", 9));
    if account.auth_kind == tug_protocol::AuthKind::OAuth {
        out.push(key("r", "resets", 10));
    }
}

fn feed_items(state: &State) -> Vec<KeyItem> {
    let mut out = Vec::new();
    if state.view == View::Rules {
        out.push(key("a", "add rule", 2));
        out.push(key("b", "block model", 5));
        if let Some(rule) = state.cursor_rule() {
            if rule_removal(rule).is_some() {
                out.push(key("x", "remove", 2));
            }
            if crate::input::recolor_edit(rule).is_some() {
                out.push(key("c", "color", 6));
            }
        }
    }
    if state.view != View::Activity {
        out.push(key("↑↓", "move", 8));
    }
    out.push(KeyItem::Divider);
    out.push(key("tab", "pool", 3));
    out.push(key("1-3", "view", 7));
    out
}

fn prompt_line(ui: &PromptUi, cols: usize, palette: Palette) -> Row {
    let mut row = Row::new(palette);
    row.add(" ", Role::Plain)
        .add(ui.label.clone(), Role::YouBold)
        .add(strip_controls(&ui.buffer), Role::Plain)
        .add("▌", Role::You);
    if let Some(err) = ui.error.as_deref() {
        row.gap(2).add(sanitize_line(err, cols / 2), Role::Stop);
    }
    row
}
