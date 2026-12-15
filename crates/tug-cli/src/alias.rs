//! `tug alias [--install|--uninstall|--shell bash|zsh|fish|sh] [--codex|--all]`:
//! prints, installs, or removes shell aliases routing `claude` and/or `codex`
//! through `tug claude` / `tug codex`.
//!
//! Shell alias installation (`claude` by default, `--codex` for `codex`, `--all`
//! for both).

use std::fs;
use std::path::{Path, PathBuf};

use tug_protocol::Text;

use crate::cli::{AliasArgs, AliasShellArg};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::fs_edit;
use crate::out::Line;
use crate::server;

const MARKER_START: &str = "# tug alias";
const MARKER_END: &str = "# end tug alias";

/// Failures specific to `tug alias`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// `HOME` is unset so the shell rc path cannot be resolved.
    NoHome,
    /// Reading or atomically replacing the shell rc file failed.
    Io { path: Text, why: Text },
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Alias(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        Exit::FAILURE
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NoHome => vec![Line::of("tug: HOME is not set")],
            Failure::Io { path, why } => vec![
                Line::of("tug: cannot update \"")
                    .text(path)
                    .word("\": ")
                    .text(why),
            ],
        }
    }
}

/// Which client aliases to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AliasTarget {
    Claude,
    Codex,
    All,
}

/// Runs `tug alias`.
pub(crate) fn run(args: &AliasArgs, context: &mut Context) -> Result<Exit, Error> {
    let shell = args
        .shell
        .unwrap_or_else(|| detect_shell(context.var("SHELL").and_then(|v| v.to_str())));
    let target = if args.all {
        AliasTarget::All
    } else if args.codex {
        AliasTarget::Codex
    } else {
        AliasTarget::Claude
    };
    let rc_path = rc_path_for_shell(shell, context)?;
    let bin_ref = tug_ref(context);
    let defs = alias_lines(shell, target, &bin_ref);

    if args.install {
        install(&rc_path, &defs, context)?;
    } else if args.uninstall {
        uninstall(&rc_path, shell, context)?;
    } else {
        print_snippet(&rc_path, &defs, context);
    }
    Ok(Exit::SUCCESS)
}

/// Infers the shell family from `$SHELL`.
#[must_use]
pub(crate) fn detect_shell(shell_env: Option<&str>) -> AliasShellArg {
    let base = shell_env
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or("bash");
    match base {
        "zsh" => AliasShellArg::Zsh,
        "fish" => AliasShellArg::Fish,
        "sh" => AliasShellArg::Sh,
        _ => AliasShellArg::Bash,
    }
}

/// Shell rc file path.
pub(crate) fn rc_path_for_shell(shell: AliasShellArg, context: &Context) -> Result<PathBuf, Error> {
    let home = context
        .var("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or(Failure::NoHome)?;
    Ok(match shell {
        AliasShellArg::Zsh => home.join(".zshrc"),
        AliasShellArg::Sh => home.join(".profile"),
        AliasShellArg::Fish => {
            let cfg = context
                .var("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));
            cfg.join("fish").join("conf.d").join("tug.fish")
        }
        AliasShellArg::Bash => home.join(".bashrc"),
    })
}

/// Prefers bare `tug` when on `PATH`, else a quoted absolute binary path.
fn tug_ref(context: &Context) -> String {
    if let Some(path_env) = context.var("PATH") {
        for dir in std::env::split_paths(path_env) {
            if dir.join("tug").is_file() {
                return "tug".to_owned();
            }
        }
    }
    match std::env::current_exe() {
        Ok(exe) => {
            let abs = fs::canonicalize(&exe).unwrap_or(exe);
            let s = abs.to_string_lossy();
            let escaped = s
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$");
            format!("\"{escaped}\"")
        }
        Err(_) => "tug".to_owned(),
    }
}

/// Renders the alias definition lines for `shell` and `target`.
#[must_use]
pub(crate) fn alias_lines(shell: AliasShellArg, target: AliasTarget, tug_ref: &str) -> Vec<String> {
    let format_one = |cmd: &str, sub: &str| {
        let body = format!("{tug_ref} {sub} --").replace('\'', "'\"'\"'");
        if shell == AliasShellArg::Fish {
            format!("alias {cmd} '{body}'")
        } else {
            format!("alias {cmd}='{body}'")
        }
    };
    match target {
        AliasTarget::Claude => vec![format_one("claude", "claude")],
        AliasTarget::Codex => vec![format_one("codex", "codex")],
        AliasTarget::All => vec![format_one("claude", "claude"), format_one("codex", "codex")],
    }
}

fn render_block(defs: &[String]) -> String {
    let mut block = String::from(MARKER_START);
    block.push('\n');
    for line in defs {
        block.push_str(line);
        block.push('\n');
    }
    block.push_str(MARKER_END);
    block.push('\n');
    block
}

fn print_snippet(rc_path: &Path, defs: &[String], context: &mut Context) {
    context.print(&Line::of(
        "# Route CLI launches through Tug (append --auto-fallback before `--` to fall back when \
         the server is down).",
    ));
    context.print(&Line::of("# Add to your shell config:"));
    context.print(&Line::new());
    for line in defs {
        context.print(&Line::of("  ").text(&Text::new(line)));
    }
    context.print(&Line::new());
    context.print(&Line::of("# Or install automatically: tug alias --install"));
    context.print(
        &Line::of("#   writes to ")
            .text(&server::shown_path(rc_path))
            .word(" (override with --shell <bash|zsh|fish|sh>)"),
    );
}

fn install(rc_path: &Path, defs: &[String], context: &mut Context) -> Result<(), Error> {
    if let Some(parent) = rc_path.parent() {
        fs::create_dir_all(parent).map_err(|err| Failure::Io {
            path: server::shown_path(rc_path),
            why: Text::new(&err.to_string()),
        })?;
    }
    let existing = if rc_path.exists() {
        fs::read_to_string(rc_path).map_err(|err| Failure::Io {
            path: server::shown_path(rc_path),
            why: Text::new(&err.to_string()),
        })?
    } else {
        String::new()
    };
    let block = render_block(defs);
    if existing.contains(&block) {
        context.print(&Line::of("Alias already present in ").text(&server::shown_path(rc_path)));
        return Ok(());
    }
    let mut updated = strip_marker_block(&existing);
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&block);
    write_file_atomic(rc_path, &updated)?;
    context.print(&Line::of("Installed alias in ").text(&server::shown_path(rc_path)));
    context.print(&Line::of(
        "Reload your shell (or open a new terminal) to use it.",
    ));
    Ok(())
}

fn uninstall(rc_path: &Path, shell: AliasShellArg, context: &mut Context) -> Result<(), Error> {
    if !rc_path.exists() {
        context.print(
            &Line::of("Nothing to remove (")
                .text(&server::shown_path(rc_path))
                .word(" does not exist)"),
        );
        return Ok(());
    }
    let existing = fs::read_to_string(rc_path).map_err(|err| Failure::Io {
        path: server::shown_path(rc_path),
        why: Text::new(&err.to_string()),
    })?;
    let cleaned = strip_marker_block(&existing);
    if cleaned == existing {
        context.print(&Line::of("Alias not found in ").text(&server::shown_path(rc_path)));
        return Ok(());
    }
    if shell == AliasShellArg::Fish
        && rc_path
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == "tug.fish")
        && cleaned.trim().is_empty()
    {
        fs::remove_file(rc_path).map_err(|err| Failure::Io {
            path: server::shown_path(rc_path),
            why: Text::new(&err.to_string()),
        })?;
        context.print(&Line::of("Removed ").text(&server::shown_path(rc_path)));
        return Ok(());
    }
    write_file_atomic(rc_path, &cleaned)?;
    context.print(&Line::of("Removed alias from ").text(&server::shown_path(rc_path)));
    Ok(())
}

/// Returns `true` when `rc_path` already contains a Tug alias block.
pub(crate) fn is_installed(rc_path: &Path) -> bool {
    fs::read_to_string(rc_path)
        .is_ok_and(|text| text.contains(MARKER_START) && text.contains(MARKER_END))
}

/// Removes any `# tug alias` ... `# end tug alias` block cleanly.
#[must_use]
pub(crate) fn strip_marker_block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == MARKER_START {
            skipping = true;
            continue;
        }
        if skipping {
            if trimmed == MARKER_END {
                skipping = false;
            }
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Atomically replaces `path`, preserving its Unix mode.
fn write_file_atomic(path: &Path, text: &str) -> Result<(), Error> {
    fs_edit::write_file_atomic(path, text.as_bytes(), "alias").map_err(|err| {
        Failure::Io {
            path: server::shown_path(path),
            why: Text::new(&err.to_string()),
        }
        .into()
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn quotes_paths_with_apostrophes_and_installs_idempotently() {
        let lines = alias_lines(
            AliasShellArg::Zsh,
            AliasTarget::All,
            "\"/home/o'brien/tug\"",
        );
        assert_eq!(
            lines,
            vec![
                "alias claude='\"/home/o'\"'\"'brien/tug\" claude --'",
                "alias codex='\"/home/o'\"'\"'brien/tug\" codex --'",
            ]
        );
        let fish = alias_lines(AliasShellArg::Fish, AliasTarget::Codex, "tug");
        assert_eq!(fish, vec!["alias codex 'tug codex --'"]);

        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        fs::write(&rc, "export FOO=1\n").unwrap();
        fs::set_permissions(&rc, fs::Permissions::from_mode(0o600)).unwrap();
        let mut ctx = Context::new(
            [("HOME", dir.path().as_os_str())],
            dir.path(),
            Vec::<u8>::new(),
        );
        install(&rc, &fish, &mut ctx).unwrap();
        let after_first = fs::read_to_string(&rc).unwrap();
        assert_eq!(
            fs::metadata(&rc).unwrap().permissions().mode() & 0o777,
            0o600
        );
        install(&rc, &fish, &mut ctx).unwrap();
        assert_eq!(fs::read_to_string(&rc).unwrap(), after_first);
        uninstall(&rc, AliasShellArg::Zsh, &mut ctx).unwrap();
        assert_eq!(fs::read_to_string(&rc).unwrap(), "export FOO=1\n");
    }
}
