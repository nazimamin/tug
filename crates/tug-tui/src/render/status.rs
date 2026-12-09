//! Top status line and optional alert banner renderer for the dashboard.

use super::{Palette, Role, Row};
use crate::layout::{Tier, tier};
use crate::state::State;
use crate::text::{format_ago, format_hhmmss, sanitize_line};

/// ` tug ● 127.0.0.1:3457   3 sessions · 1 in flight     quota read 12s ago · v0.1.0 `
pub(super) fn status_line(state: &State, cols: usize, now_ms: i64, palette: Palette) -> Row {
    let tier = tier(cols);
    let mut left = Row::new(palette);
    left.add(" ", Role::Plain)
        .add("tug", Role::Bold)
        .add(" ", Role::Plain);
    let right = if state.connected {
        live_left(state, tier, &mut left);
        live_right(state, tier, now_ms)
    } else {
        left.add("○", Role::Stop)
            .add(" server not responding · retrying", Role::Stop);
        state
            .read_at_ms
            .filter(|_| tier != Tier::Narrow)
            .map(|at| format!("last reading {} UTC ", format_hhmmss(at)))
    };
    let Some(right) = right else {
        return left;
    };
    let mut row = left;
    let room = cols.saturating_sub(row.width() + crate::text::display_width(&right));
    if room >= 1 {
        row.gap(room).add(right, Role::Quiet);
    }
    row
}

fn live_left(state: &State, tier: Tier, row: &mut Row) {
    let server = state.server.as_ref();
    let address = server.map(|s| s.proxy.address);
    let shown = match (tier, address) {
        (Tier::Narrow, Some(a)) => format!(":{}", a.port()),
        (Tier::Wide | Tier::Medium, Some(a)) => a.to_string(),
        (Tier::Wide | Tier::Medium | Tier::Narrow, None) => "starting".to_owned(),
    };
    row.add("●", Role::Live)
        .add(format!(" {shown}"), Role::Plain);
    let sep = if tier == Tier::Narrow { " · " } else { "   " };
    let sessions = server.map_or(0, |s| s.sessions.active);
    let counts = server.map(|s| s.counts).unwrap_or_default();
    row.add(sep, Role::Quiet)
        .add(plural(u64::from(sessions), "session"), Role::Plain)
        .add(" · ", Role::Quiet)
        .add(
            format!("{} in flight", counts.requests_in_flight),
            Role::Plain,
        );
    if counts.requests_held > 0 {
        row.add(" · ", Role::Quiet)
            .add(format!("{} held", counts.requests_held), Role::WatchBold);
    }
    if server.is_some_and(|s| s.drain.draining) {
        row.add(" · ", Role::Quiet).add("DRAINING", Role::Stop);
    }
    if state.probe_running
        || server
            .and_then(|s| s.probe.as_ref())
            .is_some_and(|p| p.running)
    {
        row.add(" · ", Role::Quiet).add("probing…", Role::You);
    }
    if state.warmup_running
        || server
            .and_then(|s| s.warmup.as_ref())
            .is_some_and(|w| w.running)
    {
        row.add(" · ", Role::Quiet).add("warming…", Role::You);
    }
}

fn live_right(state: &State, tier: Tier, now_ms: i64) -> Option<String> {
    if tier == Tier::Narrow {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(seen) = newest_reading(state) {
        parts.push(format!("quota read {} ago", format_ago(seen, now_ms)));
    }
    if tier == Tier::Wide
        && let Some(server) = state.server.as_ref()
    {
        parts.push(format!("v{}", sanitize_line(server.version.as_str(), 24)));
    }
    (!parts.is_empty()).then(|| format!("{} ", parts.join(" · ")))
}

/// When the newest quota reading of any account was taken.
fn newest_reading(state: &State) -> Option<i64> {
    state
        .accounts
        .iter()
        .flat_map(|a| {
            [
                a.quota.five_hour.seen_at,
                a.quota.weekly.seen_at,
                a.quota.fable.seen_at,
            ]
        })
        .flatten()
        .map(|t| t.unix_millis())
        .max()
}

/// ` ▲ 2 requests held for up to 60m · config file not in force: …`
pub(super) fn banner(state: &State, cols: usize, palette: Palette) -> Option<Row> {
    if !state.connected {
        return None;
    }
    let server = state.server.as_ref()?;
    let mut parts = Vec::new();
    if server.drain.draining {
        let inflight = server.drain.in_flight;
        let noun = if inflight == 1 { "request" } else { "requests" };
        parts.push(format!(
            "draining · {inflight} {noun} in flight · new requests get 503"
        ));
    }
    let held = server.counts.requests_held;
    if held > 0 {
        let noun = if held == 1 { "request" } else { "requests" };
        let mut text = format!("{held} {noun} held");
        let hold = server.proxy.hold_seconds;
        if hold > 0 {
            text.push_str(&format!(", each for up to {}", hold_words(hold)));
        }
        parts.push(text);
    }
    if let Some(fault) = server.config_fault.as_ref() {
        parts.push(format!(
            "config.toml not applied: {}",
            sanitize_line(fault.as_str(), cols)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let mut row = Row::new(palette);
    row.add(" ", Role::Plain)
        .add("▲", Role::WatchBold)
        .add(format!(" {}", parts.join(" · ")), Role::Watch);
    Some(row)
}

fn hold_words(seconds: u64) -> String {
    if seconds >= 3_600 && seconds.is_multiple_of(3_600) {
        format!("{}h", seconds / 3_600)
    } else if seconds >= 60 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

fn plural(n: u64, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}
