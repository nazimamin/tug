//! Full-body modal screen renderers: settings, add-account chooser, browser
//! sign-in panel, and keyboard help.

use tug_protocol::Provider;

use super::{Palette, Role, Row};
use crate::state::{Focus, SETTINGS_ITEMS, SignInUi, State, View, provider_label, setting_label};
use crate::text::{pad_right_cols, sanitize_line, truncate_cols};

/// Width of a setting's label.
const SETTING_W: usize = 32;

/// The settings screen, scrolled so the cursor shows.
pub(super) fn settings(
    state: &State,
    cursor: usize,
    cols: usize,
    height: usize,
    palette: Palette,
) -> Vec<Row> {
    let mut all = vec![heading(" Settings", palette)];
    for (idx, &item) in SETTINGS_ITEMS.iter().enumerate() {
        let here = idx == cursor;
        let mut row = Row::new(palette);
        row.add("  ", Role::Plain);
        if here {
            row.add("▸", Role::You);
        } else {
            row.gap(1);
        }
        row.add(
            format!(" {}", pad_right_cols(setting_label(item), SETTING_W)),
            if here { Role::Bold } else { Role::Plain },
        )
        .gap(2)
        .add(
            truncate_cols(
                &state.setting_value_label(item),
                cols.saturating_sub(SETTING_W + 7),
            ),
            Role::Plain,
        );
        all.push(row);
    }
    scroll(all, cursor + 1, height)
}

/// The add-account chooser.
pub(super) fn add_account(cursor: usize, cols: usize, palette: Palette) -> Vec<Row> {
    let options = [
        "Claude — browser OAuth sign-in",
        "Codex  — browser OAuth sign-in (port 1455)",
        "Codex  — import stored login",
    ];
    let mut out = vec![
        heading(
            " Add Account ([↑/↓] choose, [Enter] start, [Esc] back)",
            palette,
        ),
        Row::new(palette),
    ];
    for (idx, label) in options.iter().enumerate() {
        let here = idx == cursor;
        let mut row = Row::new(palette);
        row.add("  ", Role::Plain);
        if here {
            row.add("▸", Role::You).add(
                format!(" {}", truncate_cols(label, cols.saturating_sub(4))),
                Role::Bold,
            );
        } else {
            row.add(
                format!("  {}", truncate_cols(label, cols.saturating_sub(4))),
                Role::Plain,
            );
        }
        out.push(row);
    }
    out
}

/// The sign-in panel: the address to open and the pasted code.
pub(super) fn sign_in(ui: &SignInUi, cols: usize, palette: Palette) -> Vec<Row> {
    let mut out = vec![
        heading(
            &format!(" Sign In — {}", provider_label(ui.provider)),
            palette,
        ),
        Row::new(palette),
        plain(
            "  Open this URL in your browser (or wait for callback):",
            palette,
        ),
    ];
    let url = sanitize_line(&ui.url, 2048);
    let wrap = cols.saturating_sub(4).max(16);
    let chars: Vec<char> = url.chars().collect();
    for chunk in chars.chunks(wrap) {
        let mut row = Row::new(palette);
        row.add(format!("  {}", chunk.iter().collect::<String>()), Role::You);
        out.push(row);
    }
    out.push(Row::new(palette));
    if ui.provider == Provider::Codex {
        let mut hint = Row::new(palette);
        hint.add(
            "  Over SSH: ssh -L 1455:localhost:1455 <host>, or paste the redirect URL below.",
            Role::Quiet,
        );
        out.push(hint);
    }
    out.push(plain(
        &format!(
            "  Paste code / redirect URL: {}",
            truncate_cols(
                &sanitize_line(&ui.input, 4096),
                cols.saturating_sub(30).max(8)
            )
        ),
        palette,
    ));
    if let Some(notice) = ui.notice.as_deref() {
        let mut row = Row::new(palette);
        row.add(
            format!("  {}", sanitize_line(notice, cols.saturating_sub(4))),
            Role::Watch,
        );
        out.push(row);
    }
    out
}

/// The keys of the pane in focus.
pub(super) fn help(state: &State, cols: usize, palette: Palette) -> Vec<Row> {
    let (title, keys): (&str, &[(&str, &str)]) = match (state.focus, state.view) {
        (Focus::Pool, View::Activity | View::Sessions | View::Rules) => ("Keys · pool", &POOL_KEYS),
        (Focus::Feed, View::Rules) => ("Keys · rules", &RULE_KEYS),
        (Focus::Feed, View::Activity | View::Sessions) => ("Keys · feed", &FEED_KEYS),
    };
    let mut out = vec![heading(&format!(" {title}"), palette), Row::new(palette)];
    for (key, what) in keys.iter().chain(COMMON_KEYS.iter()) {
        let mut row = Row::new(palette);
        row.add("  ", Role::Plain)
            .add(pad_right_cols(key, 10), Role::You)
            .add(truncate_cols(what, cols.saturating_sub(12)), Role::Plain);
        out.push(row);
    }
    out
}

const POOL_KEYS: [(&str, &str); 10] = [
    ("↑↓ j k", "move the cursor"),
    (
        "⏎ s",
        "send traffic to the account: all of it, or one route",
    ),
    ("d", "disable or enable the account"),
    ("c", "cordon or uncordon the account"),
    ("r", "inspect or redeem banked resets"),
    ("l", "sign in to the account again"),
    ("x", "remove the account (asks first)"),
    (
        "space",
        "grab the account, move it with ↑↓, drop it with space",
    ),
    ("a", "add an account"),
    ("tab", "move the keys to the feed"),
];

const RULE_KEYS: [(&str, &str); 6] = [
    ("↑↓ j k", "move the cursor"),
    ("a", "add a standing route to config.toml"),
    ("b", "block a model in config.toml"),
    ("x", "remove the rule (asks first)"),
    ("c", "change a standing route's color"),
    ("tab esc", "move the keys to the pool"),
];

const FEED_KEYS: [(&str, &str); 2] = [
    ("↑↓ j k", "move the cursor in the sessions view"),
    ("tab esc", "move the keys to the pool"),
];

const COMMON_KEYS: [(&str, &str); 7] = [
    ("1 2 3", "show activity, sessions or rules in the feed"),
    ("p", "probe quota now"),
    ("w", "warm idle accounts now"),
    ("g", "settings"),
    ("R", "reload config.toml"),
    ("?", "this list · esc closes it"),
    ("q", "quit"),
];

fn heading(text: &str, palette: Palette) -> Row {
    let mut row = Row::new(palette);
    row.add(text.to_owned(), Role::Bold);
    row
}

fn plain(text: &str, palette: Palette) -> Row {
    let mut row = Row::new(palette);
    row.add(text.to_owned(), Role::Plain);
    row
}

fn scroll(lines: Vec<Row>, focus: usize, height: usize) -> Vec<Row> {
    if lines.len() <= height || height == 0 {
        return lines;
    }
    let start = focus
        .saturating_sub(height / 2)
        .min(lines.len().saturating_sub(height));
    lines.into_iter().skip(start).take(height).collect()
}
