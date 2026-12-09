//! Terminal window title updater for `tug tui`.
//!
//! Displays the active account slot for single-provider pools and both
//! providers (`C:... · X:...`) in mixed Claude and Codex pools. Uses the xterm
//! title stack (`\x1b[22;2t` and `\x1b[23;2t`) with OSC 0 updates on stderr
//! when enabled (`TUG_NO_TITLE` unset and [`Options::no_title`](crate::Options::no_title)
//! is `false`).

use std::env;
use std::io::{self, IsTerminal, Write};

use tug_protocol::{Account, Provider, ServerState};

/// xterm title stack push.
pub const TITLE_STACK_PUSH: &str = "\x1b[22;2t";
/// xterm title stack pop.
pub const TITLE_STACK_POP: &str = "\x1b[23;2t";
const OSC_TITLE: &str = "\x1b]0;";
const BEL: &str = "\x07";
const MAX_NAME_CHARS: usize = 24;

/// Summary of one provider's active slot for terminal title rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTitle {
    /// 0-based position of the active account within this provider's accounts.
    pub index: usize,
    /// Total accounts belonging to this provider.
    pub total: usize,
    /// Active account's display name, when one is current.
    pub name: Option<String>,
}

/// Returns whether TTY terminal title updates should run.
#[must_use]
pub fn enabled(no_title_flag: bool) -> bool {
    if no_title_flag {
        return false;
    }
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

fn truncate(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Formats the glanceable terminal title for single-provider or mixed pools.
#[must_use]
pub fn format_title(claude: Option<&ProviderTitle>, codex: Option<&ProviderTitle>) -> String {
    match (claude, codex) {
        (Some(claude_slot), Some(codex_slot)) => format!(
            "tug C:{} · X:{}",
            format_slot(claude_slot),
            format_slot(codex_slot)
        ),
        (Some(slot), None) | (None, Some(slot)) => format!("tug {}", format_slot(slot)),
        (None, None) => "tug 0/0".to_owned(),
    }
}

fn format_slot(slot: &ProviderTitle) -> String {
    let position = if slot.total > 0 {
        format!("{}/{}", slot.index + 1, slot.total)
    } else {
        "0/0".to_owned()
    };
    match &slot.name {
        Some(name) if !name.is_empty() => format!("{position} {}", truncate(name, MAX_NAME_CHARS)),
        Some(_) | None => position,
    }
}

/// Wraps `title` in an OSC 0 set-title escape sequence.
///
/// Replaces control characters with spaces so a crafted account name cannot
/// break out of the escape sequence.
#[must_use]
pub fn title_sequence(title: &str) -> String {
    let safe: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    format!("{OSC_TITLE}{}{BEL}", safe.trim_end())
}

/// Computes the current terminal title from the TUI's API snapshot.
#[must_use]
pub fn title_for_snapshot(server: Option<&ServerState>, accounts: &[Account]) -> String {
    let slot_for = |provider: Provider| -> Option<ProviderTitle> {
        let provider_accounts: Vec<&Account> =
            accounts.iter().filter(|a| a.provider == provider).collect();
        if provider_accounts.is_empty() {
            return None;
        }
        let current_id = server
            .and_then(|s| s.current.iter().find(|c| c.provider == provider))
            .and_then(|c| c.account.as_ref().map(|a| a.id))
            .or_else(|| provider_accounts.iter().find(|a| a.current).map(|a| a.id));
        let (index, name) = current_id
            .and_then(|active_id| {
                provider_accounts
                    .iter()
                    .position(|a| a.id == active_id)
                    .map(|idx| (idx, Some(provider_accounts[idx].name.as_str().to_owned())))
            })
            .unwrap_or((0, None));
        Some(ProviderTitle {
            index,
            total: provider_accounts.len(),
            name,
        })
    };
    format_title(
        slot_for(Provider::Anthropic).as_ref(),
        slot_for(Provider::Codex).as_ref(),
    )
}

/// Manages xterm title stack push, incremental OSC 0 updates, and pop on drop.
#[derive(Debug)]
pub struct TitleGuard {
    active: bool,
    last: String,
}

impl TitleGuard {
    /// Pushes the xterm title stack and writes the initial title when enabled.
    #[must_use]
    pub fn start(enabled: bool, initial: String) -> Self {
        if enabled {
            let _ = write_stderr(&format!("{TITLE_STACK_PUSH}{}", title_sequence(&initial)));
        }
        Self {
            active: enabled,
            last: initial,
        }
    }

    /// Updates the terminal title if it changed.
    pub fn update(&mut self, next: String) {
        if self.active && next != self.last {
            self.last = next;
            let _ = write_stderr(&title_sequence(&self.last));
        }
    }
}

impl Drop for TitleGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = write_stderr(TITLE_STACK_POP);
        }
    }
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
    fn formats_mixed_titles_and_sanitizes_control_characters() {
        let claude = ProviderTitle {
            index: 0,
            total: 2,
            name: Some("work".to_owned()),
        };
        let codex = ProviderTitle {
            index: 1,
            total: 3,
            name: Some("codex-pro".to_owned()),
        };
        assert_eq!(format_title(None, None), "tug 0/0");
        assert_eq!(
            format_title(Some(&claude), Some(&codex)),
            "tug C:1/2 work · X:2/3 codex-pro"
        );
        assert_eq!(
            title_sequence("tug 1/1 bad\x07\x1b[2J\n"),
            "\x1b]0;tug 1/1 bad  [2J\x07"
        );
        assert!(!enabled_from(true, Some(OsStr::new("1"))));
        assert!(enabled_from(true, Some(OsStr::new("0"))));
        assert!(!enabled_from(false, None));
    }
}
