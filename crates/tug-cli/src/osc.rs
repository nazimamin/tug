//! Terminal OSC escape sequences and remote-session detection.
//!
//! Only values composed by Tug itself (sign-in links) are passed to these
//! helpers. Untrusted text from the server never carries OSC sequences.

use std::fmt::Write as _;

use crate::execute::Context;

const ESC: char = '\x1b';
const BEL: char = '\x07';

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Percent-encodes every byte outside printable ASCII (`0x21..=0x7e`) so an OSC
/// 8 URI can never terminate the escape sequence early.
fn ascii_only(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if (0x21..=0x7e).contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Formats `text` as a terminal OSC 8 hyperlink to `url`.
#[must_use]
pub(crate) fn hyperlink(url: &str, text: &str, id: Option<&str>) -> String {
    let params = match id {
        Some(id) if !id.is_empty() => {
            let clean: String = ascii_only(id)
                .chars()
                .filter(|c| !matches!(c, ':' | ';'))
                .collect();
            format!("id={clean}")
        }
        Some(_) | None => String::new(),
    };
    format!(
        "{ESC}]8;{params};{}{ESC}\\{text}{ESC}]8;;{ESC}\\",
        ascii_only(url)
    )
}

/// Wraps `seq` in tmux's DCS passthrough, doubling every `ESC` byte inside.
#[must_use]
pub(crate) fn tmux_passthrough(seq: &str) -> String {
    let doubled = seq.replace(ESC, "\x1b\x1b");
    format!("{ESC}Ptmux;{doubled}{ESC}\\")
}

/// Builds an OSC 52 clipboard-write sequence for `text`. Inside tmux, sends
/// both the plain sequence (for `set-clipboard on`) and the DCS-wrapped
/// sequence (for `allow-passthrough on`).
#[must_use]
pub(crate) fn clipboard_sequence(text: &str, in_tmux: bool) -> String {
    let encoded = base64_encode(text.as_bytes());
    let osc = format!("{ESC}]52;c;{encoded}{BEL}");
    if in_tmux {
        let mut both = osc.clone();
        both.push_str(&tmux_passthrough(&osc));
        both
    } else {
        osc
    }
}

/// Whether `context` runs inside a tmux session (`TMUX` non-empty).
#[must_use]
pub(crate) fn in_tmux(context: &Context) -> bool {
    context.var("TMUX").is_some_and(|value| !value.is_empty())
}

/// Whether `context` looks like a remote or headless terminal where opening a
/// local browser would not be visible.
///
/// `TUG_REMOTE=1` forces remote and `TUG_REMOTE=0` forces local. Otherwise,
/// `SSH_CONNECTION`, `SSH_CLIENT`, or `SSH_TTY` marks a remote session, and
/// on Linux the absence of both `DISPLAY` and `WAYLAND_DISPLAY` marks a
/// headless terminal.
#[must_use]
pub(crate) fn is_remote_session(context: &Context) -> bool {
    is_remote_env(
        |name| context.var(name).and_then(|v| v.to_str()),
        cfg!(target_os = "linux"),
    )
}

fn is_remote_env<'a>(var: impl Fn(&str) -> Option<&'a str>, is_linux: bool) -> bool {
    if let Some(forced) = var("TUG_REMOTE") {
        if forced == "1" {
            return true;
        }
        if forced == "0" {
            return false;
        }
    }
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()))
    {
        return true;
    }
    is_linux
        && var("DISPLAY").is_none_or(str::is_empty)
        && var("WAYLAND_DISPLAY").is_none_or(str::is_empty)
}

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        out.push(char::from(BASE64_TABLE[b0 >> 2]));
        out.push(char::from(BASE64_TABLE[((b0 & 0x03) << 4) | (b1 >> 4)]));
        if chunk.len() > 1 {
            out.push(char::from(BASE64_TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(BASE64_TABLE[b2 & 0x3f]));
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn clipboard_sequence_emits_osc52_and_tmux_passthrough_when_in_tmux() {
        let plain = clipboard_sequence("https://example.test/a", false);
        assert_eq!(plain, "\x1b]52;c;aHR0cHM6Ly9leGFtcGxlLnRlc3QvYQ==\x07");

        let wrapped = clipboard_sequence("hi", true);
        assert_eq!(
            wrapped,
            "\x1b]52;c;aGk=\x07\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"
        );
    }

    #[test]
    fn hyperlink_escapes_controls_and_strips_param_delimiters_in_id() {
        let link = hyperlink("https://example.test/a b\x1b", "sign in", Some("id:1;2"));
        assert_eq!(
            link,
            "\x1b]8;id=id12;https://example.test/a%20b%1B\x1b\\sign in\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn remote_detection_respects_override_ssh_and_linux_display() {
        let check = |pairs: &[(&str, &str)], is_linux: bool| {
            let map: BTreeMap<&str, &str> = pairs.iter().copied().collect();
            is_remote_env(|k| map.get(k).copied(), is_linux)
        };
        assert!(!check(&[], false));
        assert!(check(&[], true));
        assert!(!check(&[("DISPLAY", ":0")], true));
        assert!(!check(&[("WAYLAND_DISPLAY", "wayland-0")], true));
        assert!(check(&[("SSH_CONNECTION", "1.2.3.4 1 5.6.7.8 22")], false));
        assert!(check(&[("SSH_TTY", "/dev/pts/0")], false));
        assert!(check(&[("TUG_REMOTE", "1")], false));
        assert!(!check(
            &[
                ("TUG_REMOTE", "0"),
                ("SSH_CONNECTION", "1.2.3.4 1 5.6.7.8 22")
            ],
            true
        ));
    }
}
