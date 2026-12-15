//! Opt-in `tug hook install`, `tug hook uninstall`, and `tug hook print`
//! helpers for Claude Code (`settings.json`) and Codex (`hooks.json`).
//!
//! Never touches disk unless `install` or `uninstall` is invoked explicitly.
//! Preserves all unrelated JSON keys and sibling hooks, refuses malformed JSON
//! and non-Tug `statusLine` overwrites (unless `--force`), and writes files
//! atomically.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tug_protocol::Text;

use crate::cli::HookScopeArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::fs_edit;
use crate::out::Line;
use crate::server;

const STOP_COMMAND: &str = "tug hook stop";
const STATUSLINE_COMMAND: &str = "tug statusline";

/// Failures specific to `tug hook install` / `uninstall` / `print`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Neither the client config variable nor `HOME` is set.
    NoHome,
    /// `--codex --statusline` was passed without `--stop`.
    CodexStatuslineUnsupported,
    /// Existing settings file is not valid JSON or has an unexpected shape.
    InvalidJson { path: Text, why: Text },
    /// Existing non-Tug `statusLine` would be overwritten without `--force`.
    Conflict { path: Text },
    /// Reading or atomically replacing the settings file failed.
    Io { path: Text, why: Text },
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Hook(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::CodexStatuslineUnsupported => Exit::USAGE,
            Failure::Conflict { .. } => Exit::CONFLICT,
            Failure::NoHome | Failure::InvalidJson { .. } | Failure::Io { .. } => Exit::FAILURE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NoHome => vec![Line::of("tug: HOME is not set")],
            Failure::CodexStatuslineUnsupported => vec![Line::of(
                "tug: Codex does not use a command-based statusLine; omit --statusline or target \
                 Claude Code",
            )],
            Failure::InvalidJson { path, why } => vec![
                Line::of("tug: cannot edit \"")
                    .text(path)
                    .word("\": ")
                    .text(why),
            ],
            Failure::Conflict { path } => vec![
                Line::of("tug: \"")
                    .text(path)
                    .word("\" already defines a non-Tug statusLine (pass --force to replace)"),
            ],
            Failure::Io { path, why } => vec![
                Line::of("tug: cannot update \"")
                    .text(path)
                    .word("\": ")
                    .text(why),
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    label: &'static str,
    want_stop: bool,
    want_statusline: bool,
}

/// Returns `(claude_installed, codex_installed)` for Tug's `Stop` hook without
/// modifying any files.
pub(crate) fn installed_status(context: &Context) -> (bool, bool) {
    let claude = fs_edit::claude_config_dir(context)
        .map(|dir| dir.join("settings.json"))
        .is_some_and(|path| has_tug_stop_in_file(&path));
    let codex = fs_edit::codex_config_dir(context)
        .map(|dir| dir.join("hooks.json"))
        .is_some_and(|path| has_tug_stop_in_file(&path));
    (claude, codex)
}

fn has_tug_stop_in_file(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let Ok(root) = read_object_or_empty(path) else {
        return false;
    };
    root.get("hooks")
        .and_then(Value::as_object)
        .and_then(|hooks| hooks.get("Stop"))
        .and_then(Value::as_array)
        .is_some_and(|stop| stop.iter().any(group_has_tug_stop_hook))
}

/// Runs `tug hook install`.
pub(crate) fn install(
    scope: &HookScopeArgs,
    force: bool,
    context: &mut Context,
) -> Result<Exit, Error> {
    for (target, path) in resolve_targets(scope, context)? {
        install_one(target, &path, force, context)?;
    }
    Ok(Exit::SUCCESS)
}

/// Runs `tug hook uninstall`.
pub(crate) fn uninstall(scope: &HookScopeArgs, context: &mut Context) -> Result<Exit, Error> {
    for (target, path) in resolve_targets(scope, context)? {
        uninstall_one(target, &path, context)?;
    }
    Ok(Exit::SUCCESS)
}

/// Runs `tug hook print` without touching disk.
pub(crate) fn print(scope: &HookScopeArgs, context: &mut Context) -> Result<Exit, Error> {
    let targets = resolve_targets(scope, context)?;
    let multiple = targets.len() > 1;
    for (idx, (target, path)) in targets.iter().enumerate() {
        if multiple {
            if idx > 0 {
                context.print(&Line::new());
            }
            context.print(
                &Line::of("# ")
                    .word(target.label)
                    .word(": ")
                    .text(&server::shown_path(path)),
            );
        }
        let snippet = build_snippet(target.want_stop, target.want_statusline);
        let text = serde_json::to_string_pretty(&snippet).map_err(Error::Json)?;
        context.write_raw(format!("{text}\n").as_bytes());
    }
    Ok(Exit::SUCCESS)
}

fn resolve_targets(
    scope: &HookScopeArgs,
    context: &Context,
) -> Result<Vec<(Target, PathBuf)>, Error> {
    if scope.codex && scope.statusline && !scope.stop {
        return Err(Failure::CodexStatuslineUnsupported.into());
    }
    let want_stop = scope.stop || !scope.statusline;
    let want_statusline = scope.statusline || !scope.stop;
    let mut out = Vec::with_capacity(2);
    if !scope.codex {
        let dir = fs_edit::claude_config_dir(context).ok_or(Failure::NoHome)?;
        out.push((
            Target {
                label: "Claude Code",
                want_stop,
                want_statusline,
            },
            dir.join("settings.json"),
        ));
    }
    if (scope.codex || scope.all) && want_stop {
        let dir = fs_edit::codex_config_dir(context).ok_or(Failure::NoHome)?;
        out.push((
            Target {
                label: "Codex",
                want_stop: true,
                want_statusline: false,
            },
            dir.join("hooks.json"),
        ));
    }
    Ok(out)
}

fn build_snippet(want_stop: bool, want_statusline: bool) -> Value {
    let mut root = Map::new();
    if want_statusline {
        root.insert("statusLine".to_owned(), statusline_entry());
    }
    if want_stop {
        root.insert("hooks".to_owned(), json!({ "Stop": [stop_hook_group()] }));
    }
    Value::Object(root)
}

fn install_one(
    target: Target,
    path: &Path,
    force: bool,
    context: &mut Context,
) -> Result<(), Error> {
    let mut root = read_object_or_empty(path)?;
    let changed = apply_install(
        &mut root,
        target.want_stop,
        target.want_statusline,
        force,
        path,
    )?;
    if !changed {
        context.print(
            &Line::of("Tug ")
                .word(target.label)
                .word(" settings already installed in ")
                .text(&server::shown_path(path)),
        );
        return Ok(());
    }
    write_object(path, &root)?;
    context.print(
        &Line::of("Installed Tug ")
            .word(target.label)
            .word(" settings in ")
            .text(&server::shown_path(path)),
    );
    Ok(())
}

fn uninstall_one(target: Target, path: &Path, context: &mut Context) -> Result<(), Error> {
    if !path.exists() {
        context.print(
            &Line::of("Nothing to remove (")
                .text(&server::shown_path(path))
                .word(" does not exist)"),
        );
        return Ok(());
    }
    let mut root = read_object_or_empty(path)?;
    let changed = apply_uninstall(&mut root, target.want_stop, target.want_statusline, path)?;
    if !changed {
        context.print(
            &Line::of("Tug ")
                .word(target.label)
                .word(" settings not found in ")
                .text(&server::shown_path(path)),
        );
        return Ok(());
    }
    write_object(path, &root)?;
    context.print(
        &Line::of("Removed Tug ")
            .word(target.label)
            .word(" settings from ")
            .text(&server::shown_path(path)),
    );
    Ok(())
}

fn read_object_or_empty(path: &Path) -> Result<Map<String, Value>, Error> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let text = fs::read_to_string(path).map_err(|err| io_err(path, err))?;
    let value: Value = serde_json::from_str(&text).map_err(|err| Failure::InvalidJson {
        path: server::shown_path(path),
        why: Text::new(&err.to_string()),
    })?;
    if let Value::Object(map) = value {
        Ok(map)
    } else {
        Err(invalid_shape(path, "expected a JSON object at top level"))
    }
}

fn write_object(path: &Path, root: &Map<String, Value>) -> Result<(), Error> {
    let mut formatted =
        serde_json::to_string_pretty(&Value::Object(root.clone())).map_err(Error::Json)?;
    formatted.push('\n');
    fs_edit::write_file_atomic(path, formatted.as_bytes(), "hook").map_err(|err| io_err(path, err))
}

fn apply_install(
    root: &mut Map<String, Value>,
    want_stop: bool,
    want_statusline: bool,
    force: bool,
    path: &Path,
) -> Result<bool, Error> {
    let mut changed = false;
    if want_statusline {
        changed |= install_statusline(root, force, path)?;
    }
    if want_stop {
        changed |= install_stop_hook(root, path)?;
    }
    Ok(changed)
}

fn install_statusline(
    root: &mut Map<String, Value>,
    force: bool,
    path: &Path,
) -> Result<bool, Error> {
    let desired = statusline_entry();
    if let Some(existing) = root.get("statusLine") {
        if *existing == desired {
            return Ok(false);
        }
        if !is_tug_statusline(existing) && !force {
            return Err(Failure::Conflict {
                path: server::shown_path(path),
            }
            .into());
        }
    }
    root.insert("statusLine".to_owned(), desired);
    Ok(true)
}

fn install_stop_hook(root: &mut Map<String, Value>, path: &Path) -> Result<bool, Error> {
    let hooks = root
        .entry("hooks".to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| invalid_shape(path, "`hooks` must be a JSON object"))?;
    let stop = hooks
        .entry("Stop".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| invalid_shape(path, "`hooks.Stop` must be a JSON array"))?;
    if stop.iter().any(group_has_tug_stop_hook) {
        return Ok(false);
    }
    stop.push(stop_hook_group());
    Ok(true)
}

fn apply_uninstall(
    root: &mut Map<String, Value>,
    want_stop: bool,
    want_statusline: bool,
    path: &Path,
) -> Result<bool, Error> {
    let mut changed = false;
    if want_statusline && root.get("statusLine").is_some_and(is_tug_statusline) {
        root.remove("statusLine");
        changed = true;
    }
    if want_stop {
        changed |= uninstall_stop_hook(root, path)?;
    }
    Ok(changed)
}

fn uninstall_stop_hook(root: &mut Map<String, Value>, path: &Path) -> Result<bool, Error> {
    let Some(hooks_val) = root.get_mut("hooks") else {
        return Ok(false);
    };
    let hooks = hooks_val
        .as_object_mut()
        .ok_or_else(|| invalid_shape(path, "`hooks` must be a JSON object"))?;
    let Some(stop_val) = hooks.get_mut("Stop") else {
        return Ok(false);
    };
    let stop = stop_val
        .as_array_mut()
        .ok_or_else(|| invalid_shape(path, "`hooks.Stop` must be a JSON array"))?;
    let removed = prune_tug_stop_entries(stop);
    if !removed {
        return Ok(false);
    }
    if stop.is_empty() {
        hooks.remove("Stop");
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    Ok(true)
}

fn prune_tug_stop_entries(stop: &mut Vec<Value>) -> bool {
    let mut removed_any = false;
    let mut kept = Vec::with_capacity(stop.len());
    for mut item in stop.drain(..) {
        if is_tug_stop_hook(&item) {
            removed_any = true;
            continue;
        }
        if let Some(inner) = item.get_mut("hooks").and_then(Value::as_array_mut) {
            let before = inner.len();
            inner.retain(|entry| !is_tug_stop_hook(entry));
            if inner.len() != before {
                removed_any = true;
                if inner.is_empty() {
                    continue;
                }
            }
        }
        kept.push(item);
    }
    *stop = kept;
    removed_any
}

fn statusline_entry() -> Value {
    json!({
        "type": "command",
        "command": STATUSLINE_COMMAND,
    })
}

fn stop_hook_group() -> Value {
    json!({
        "hooks": [
            {
                "type": "command",
                "command": STOP_COMMAND,
            }
        ]
    })
}

fn group_has_tug_stop_hook(entry: &Value) -> bool {
    if is_tug_stop_hook(entry) {
        return true;
    }
    entry
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|inner| inner.iter().any(is_tug_stop_hook))
}

fn is_tug_stop_hook(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("command")
        && entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|cmd| matches_tug_command(cmd, "hook stop"))
}

fn is_tug_statusline(entry: &Value) -> bool {
    entry.get("type").and_then(Value::as_str) == Some("command")
        && entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|cmd| matches_tug_command(cmd, "statusline"))
}

fn matches_tug_command(raw: &str, suffix: &str) -> bool {
    let trimmed = raw.trim();
    let Some(prefix) = trimmed.strip_suffix(suffix) else {
        return false;
    };
    let bin = prefix.trim_end().trim_matches(|c| c == '"' || c == '\'');
    bin == "tug" || bin.ends_with("/tug")
}

fn invalid_shape(path: &Path, why: &str) -> Error {
    Failure::InvalidJson {
        path: server::shown_path(path),
        why: Text::new(why),
    }
    .into()
}

fn io_err(path: &Path, err: std::io::Error) -> Error {
    Failure::Io {
        path: server::shown_path(path),
        why: Text::new(&err.to_string()),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_uninstall_preserve_unrelated_keys_and_sibling_hooks() {
        let path = Path::new("/tmp/settings.json");
        let mut root: Map<String, Value> = serde_json::from_value(json!({
            "theme": "dark",
            "hooks": {
                "PreToolUse": [{ "hooks": [{ "type": "command", "command": "echo pre" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo keep" }] }]
            }
        }))
        .unwrap();

        let first = apply_install(&mut root, true, true, false, path).unwrap();
        let second = apply_install(&mut root, true, true, false, path).unwrap();
        assert_eq!((first, second), (true, false));
        assert_eq!(
            (
                root["theme"].as_str(),
                root["statusLine"]["command"].as_str(),
                root["hooks"]["Stop"].as_array().map(Vec::len),
                root["hooks"].get("PreToolUse").is_some(),
            ),
            (Some("dark"), Some("tug statusline"), Some(2), true)
        );

        let removed = apply_uninstall(&mut root, true, true, path).unwrap();
        let again = apply_uninstall(&mut root, true, true, path).unwrap();
        assert_eq!((removed, again), (true, false));
        assert_eq!(
            (
                root.get("statusLine").is_none(),
                root["hooks"]["Stop"].as_array().map(Vec::len),
                root["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(),
                root["theme"].as_str(),
            ),
            (true, Some(1), Some("echo keep"), Some("dark"))
        );
    }

    #[test]
    fn non_tug_statusline_conflicts_without_force_and_is_never_removed() {
        let path = Path::new("/tmp/settings.json");
        let mut root: Map<String, Value> = serde_json::from_value(json!({
            "statusLine": { "type": "command", "command": "my-custom-bar" }
        }))
        .unwrap();

        let err = apply_install(&mut root, false, true, false, path).unwrap_err();
        assert_eq!(err.exit(), Exit::CONFLICT);
        assert!(!apply_uninstall(&mut root, true, true, path).unwrap());
        assert_eq!(root["statusLine"]["command"], "my-custom-bar");

        assert!(apply_install(&mut root, false, true, true, path).unwrap());
        assert_eq!(root["statusLine"]["command"], "tug statusline");
    }
}
