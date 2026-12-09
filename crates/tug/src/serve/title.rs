//! Terminal title updater for `tug serve`, supporting single-provider and
//! mixed Claude + Codex pools.
//!
//! Emits OSC 0 title sequences to stderr only when stderr is a TTY and
//! `TUG_NO_TITLE` is not enabled. Saves and restores the prior terminal title
//! with the xterm title stack (`\x1b[22;2t` and `\x1b[23;2t`) on startup and
//! clean shutdown.

use std::env;
use std::io::{self, IsTerminal, Write};

use tokio::sync::broadcast::error::RecvError;
use tug_core::{Core, Event, Provider};

use super::TaskGroup;

/// xterm title stack push sequence.
const TITLE_STACK_PUSH: &str = "\x1b[22;2t";
/// xterm title stack pop sequence.
const TITLE_STACK_POP: &str = "\x1b[23;2t";
const OSC_TITLE: &str = "\x1b]0;";
const BEL: &str = "\x07";
const MAX_NAME_CHARS: usize = 24;

/// Summary of one provider's active slot for terminal title rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderTitle {
    /// 0-based position of the active account within this provider's accounts.
    index: usize,
    /// Total accounts belonging to this provider.
    total: usize,
    /// Active account's display name, when one is current.
    name: Option<String>,
}

/// Returns whether TTY terminal title updates are enabled for this process.
fn enabled() -> bool {
    enabled_from(
        io::stderr().is_terminal(),
        env::var_os("TUG_NO_TITLE").as_deref(),
    )
}

fn enabled_from(is_tty: bool, no_title: Option<&std::ffi::OsStr>) -> bool {
    if !is_tty {
        return false;
    }
    match no_title.and_then(|v| v.to_str()) {
        None | Some("") | Some("0") | Some("false") => true,
        Some(_) => false,
    }
}

/// Truncates `text` to at most `max` scalar characters, appending `…`.
fn truncate(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Formats a glanceable terminal title for single-provider or mixed pools.
fn format_title(claude: Option<&ProviderTitle>, codex: Option<&ProviderTitle>) -> String {
    match (claude, codex) {
        (Some(c), Some(x)) => format!("tug C:{} · X:{}", format_slot(c), format_slot(x)),
        (Some(one), None) | (None, Some(one)) => format!("tug {}", format_slot(one)),
        (None, None) => "tug 0/0".to_owned(),
    }
}

fn format_slot(slot: &ProviderTitle) -> String {
    let pos = if slot.total > 0 {
        format!("{}/{}", slot.index + 1, slot.total)
    } else {
        "0/0".to_owned()
    };
    match &slot.name {
        Some(name) if !name.is_empty() => format!("{pos} {}", truncate(name, MAX_NAME_CHARS)),
        Some(_) | None => pos,
    }
}

/// Wraps `title` in an OSC 0 set-title escape sequence, replacing control
/// characters (`0x00..=0x1f`, `0x7f`) with spaces so a crafted account name
/// cannot break out of the escape sequence.
fn title_sequence(title: &str) -> String {
    let safe: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    format!("{OSC_TITLE}{}{BEL}", safe.trim_end())
}

/// Snapshot of the running core's active providers for the terminal title.
fn snapshot_title(core: &Core) -> String {
    let (accounts, _) = core.accounts();
    let (server, _) = core.server();
    let slot_for = |provider: Provider| -> Option<ProviderTitle> {
        let list: Vec<_> = accounts
            .iter()
            .filter(|a| a.account().provider() == provider)
            .collect();
        if list.is_empty() {
            return None;
        }
        let current_id = server
            .current()
            .iter()
            .find(|c| c.provider() == provider)
            .and_then(|c| c.account())
            .map(|(id, _)| id);
        let (index, name) = current_id
            .and_then(|cid| {
                list.iter()
                    .position(|a| a.account().id() == cid)
                    .map(|idx| (idx, Some(list[idx].account().name().as_str().to_owned())))
            })
            .unwrap_or((0, None));
        Some(ProviderTitle {
            index,
            total: list.len(),
            name,
        })
    };
    format_title(
        slot_for(Provider::Anthropic).as_ref(),
        slot_for(Provider::Codex).as_ref(),
    )
}

/// Starts updating stderr's terminal title when `enabled()` is true.
pub(crate) fn spawn(core: &Core) -> TaskGroup {
    if !enabled() {
        return TaskGroup::default();
    }
    let task = TaskGroup::default();
    let mut last = snapshot_title(core);
    let _ = write_stderr(&format!("{TITLE_STACK_PUSH}{}", title_sequence(&last)));
    let core = core.clone();
    let (_, mut rx) = core.subscribe();
    let stop = task.stop.clone();
    task.tasks.spawn(async move {
        loop {
            let refresh = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                received = rx.recv() => match received {
                    Ok(stamped) => affects_title(&stamped.event),
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => break,
                }
            };
            if refresh {
                let next = snapshot_title(&core);
                if next != last {
                    last = next;
                    let _ = write_stderr(&title_sequence(&last));
                }
            }
        }
        let _ = write_stderr(TITLE_STACK_POP);
    });
    task
}

fn affects_title(event: &Event) -> bool {
    matches!(
        event,
        Event::Reloaded
            | Event::Pool(
                tug_domain::Event::Moved { .. }
                    | tug_domain::Event::Switched { .. }
                    | tug_domain::Event::Added { .. }
                    | tug_domain::Event::Removed { .. }
                    | tug_domain::Event::Renamed { .. }
            )
    )
}

fn write_stderr(seq: &str) -> io::Result<()> {
    let mut err = io::stderr().lock();
    err.write_all(seq.as_bytes())?;
    err.flush()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn formats_single_provider_and_mixed_titles_and_sanitizes_escape_sequences() {
        let claude = ProviderTitle {
            index: 1,
            total: 4,
            name: Some("work".to_owned()),
        };
        let codex = ProviderTitle {
            index: 0,
            total: 2,
            name: Some("codex-pro".to_owned()),
        };
        assert_eq!(format_title(None, None), "tug 0/0");
        assert_eq!(format_title(Some(&claude), None), "tug 2/4 work");
        assert_eq!(format_title(None, Some(&codex)), "tug 1/2 codex-pro");
        assert_eq!(
            format_title(Some(&claude), Some(&codex)),
            "tug C:2/4 work · X:1/2 codex-pro"
        );

        let long_name = ProviderTitle {
            index: 0,
            total: 1,
            name: Some("abcdefghijklmnopqrstuvwxyz12345".to_owned()),
        };
        let formatted = format_title(Some(&long_name), None);
        assert_eq!(formatted, "tug 1/1 abcdefghijklmnopqrstuvw…");

        let hostile = title_sequence("tug 1/1 evil\x07\x1b]0;pwned\n");
        assert_eq!(hostile, "\x1b]0;tug 1/1 evil  ]0;pwned\x07");
    }

    #[test]
    fn tty_and_env_gate_disables_titles_when_opted_out() {
        assert!(!enabled_from(false, None));
        assert!(enabled_from(true, None));
        assert!(enabled_from(true, Some(OsStr::new(""))));
        assert!(enabled_from(true, Some(OsStr::new("0"))));
        assert!(enabled_from(true, Some(OsStr::new("false"))));
        assert!(!enabled_from(true, Some(OsStr::new("1"))));
        assert!(!enabled_from(true, Some(OsStr::new("true"))));
    }
}
