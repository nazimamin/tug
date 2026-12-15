//! Read-only environment preflight detection for `tug setup`.
//!
//! Never prompts the OS Keychain and never modifies files on disk.

use std::path::PathBuf;
use std::time::Duration;

use tug_client::{Client, SOCKET_NAME};
use tug_protocol::{Account, DistributionMode, Text};
use tug_providers::{CODEX_CONFIG_DIR, CODEX_STORED_LOGIN_FILE, STORED_LOGIN_FILE};

use crate::alias;
use crate::cli::AliasShellArg;
use crate::execute::Context;
use crate::fs_edit;
use crate::hook;
use crate::osc;
use crate::server;
use crate::service;
use crate::settings;
use crate::skill;

/// Running server summary observed during preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerInfo {
    pub(crate) version: Text,
    pub(crate) proxy_addr: Text,
    pub(crate) distribute_mode: DistributionMode,
}

/// Read-only snapshot of the user's local environment before prompting.
#[derive(Debug, Clone)]
pub(crate) struct Preflight {
    pub(crate) claude_cli: bool,
    pub(crate) codex_cli: bool,
    pub(crate) claude_import_hint: bool,
    pub(crate) codex_import_hint: bool,
    pub(crate) shell: AliasShellArg,
    pub(crate) rc_path: Option<PathBuf>,
    pub(crate) alias_installed: bool,
    pub(crate) claude_hooks_installed: bool,
    pub(crate) codex_hooks_installed: bool,
    pub(crate) claude_skill_installed: bool,
    pub(crate) codex_skill_installed: bool,
    pub(crate) service_installed: bool,
    pub(crate) service_supported: bool,
    pub(crate) remote: bool,
    pub(crate) server: Option<ServerInfo>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) distribute_mode: DistributionMode,
}

/// Scans the local environment and running server without prompting or writing.
pub(crate) async fn scan(context: &Context) -> Preflight {
    let claude_cli = has_cli(context, "claude");
    let codex_cli = has_cli(context, "codex");
    let shell = alias::detect_shell(context.var("SHELL").and_then(|v| v.to_str()));
    let rc_path = alias::rc_path_for_shell(shell, context).ok();
    let alias_installed = rc_path.as_deref().is_some_and(alias::is_installed);
    let (claude_hooks_installed, codex_hooks_installed) = hook::install::installed_status(context);
    let (claude_skill_installed, codex_skill_installed) = skill::installed_status(context);
    let (server, accounts) = probe_server(context).await;
    let distribute_mode = resolve_distribute_mode(server.as_ref(), context).await;

    Preflight {
        claude_cli,
        codex_cli,
        claude_import_hint: has_claude_import_hint(context, claude_cli),
        codex_import_hint: has_codex_import_hint(context),
        shell,
        rc_path,
        alias_installed,
        claude_hooks_installed,
        codex_hooks_installed,
        claude_skill_installed,
        codex_skill_installed,
        service_installed: is_service_file_present(context),
        service_supported: cfg!(any(target_os = "macos", target_os = "linux")),
        remote: osc::is_remote_session(context),
        server,
        accounts,
        distribute_mode,
    }
}

fn has_cli(context: &Context, name: &str) -> bool {
    if context.program(name).is_some() {
        return true;
    }
    context
        .var("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .is_some_and(|home| home.join(".local").join("bin").join(name).is_file())
}

/// Checks for Claude Code's credential file, or macOS + `claude` CLI (where
/// credentials live in Keychain and are only read if the user opts to import).
fn has_claude_import_hint(context: &Context, claude_cli: bool) -> bool {
    let file_present = fs_edit::claude_config_dir(context)
        .is_some_and(|dir| dir.join(STORED_LOGIN_FILE).is_file());
    file_present || (cfg!(target_os = "macos") && claude_cli)
}

fn has_codex_import_hint(context: &Context) -> bool {
    let in_codex_home = fs_edit::codex_config_dir(context)
        .is_some_and(|dir| dir.join(CODEX_STORED_LOGIN_FILE).is_file());
    if in_codex_home {
        return true;
    }
    context
        .var("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .is_some_and(|home| {
            home.join(CODEX_CONFIG_DIR)
                .join(CODEX_STORED_LOGIN_FILE)
                .is_file()
        })
}

fn is_service_file_present(context: &Context) -> bool {
    let Some(home) = context
        .var("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
    else {
        return false;
    };
    if cfg!(target_os = "macos") {
        return service::launch_agent_path(&home).is_file();
    }
    if cfg!(target_os = "linux") {
        let xdg = context
            .var("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        return service::systemd_unit_path(&home, xdg.as_deref()).is_file();
    }
    false
}

/// Probes the running server with a bounded per-request `timeout`.
pub(crate) async fn probe_server_info(context: &Context, timeout: Duration) -> Option<ServerInfo> {
    let dir = server::state_dir(context).ok()?;
    let client = Client::with_timeout(dir.join(SOCKET_NAME), timeout);
    let srv = client.server().await.ok()?;
    Some(ServerInfo {
        version: srv.version,
        proxy_addr: Text::new(&srv.proxy.address.to_string()),
        distribute_mode: srv.distribute_mode,
    })
}

async fn probe_server(context: &Context) -> (Option<ServerInfo>, Vec<Account>) {
    let Some(info) = probe_server_info(context, Duration::from_secs(2)).await else {
        return (None, Vec::new());
    };
    let Ok(client) = server::client(context) else {
        return (Some(info), Vec::new());
    };
    let accounts = client
        .accounts()
        .await
        .map_or_else(|_| Vec::new(), |list| list.accounts);
    (Some(info), accounts)
}

async fn resolve_distribute_mode(
    server: Option<&ServerInfo>,
    context: &Context,
) -> DistributionMode {
    if let Some(info) = server {
        return info.distribute_mode;
    }
    settings::read_file(context)
        .await
        .map_or(DistributionMode::Off, |file| {
            settings::distribution_mode_of(file.config().pool().distribute())
        })
}

/// Counts accounts by provider (`(claude_count, codex_count)`).
pub(crate) fn count_by_provider(accounts: &[Account]) -> (usize, usize) {
    let mut claude = 0_usize;
    let mut codex = 0_usize;
    for acct in accounts {
        match acct.provider {
            tug_protocol::Provider::Anthropic => claude += 1,
            tug_protocol::Provider::Codex => codex += 1,
            tug_protocol::Provider::Unknown | _ => {}
        }
    }
    (claude, codex)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn scan_detects_local_clis_credentials_and_integrations() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let bin = root.path().join("bin");
        let state = root.path().join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&state).unwrap();

        let claude_bin = bin.join("claude");
        fs::write(&claude_bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&claude_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let codex_dir = home.join(CODEX_CONFIG_DIR);
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join(CODEX_STORED_LOGIN_FILE), "{}").unwrap();

        let rc = home.join(".zshrc");
        fs::write(
            &rc,
            "# tug alias\nalias claude='tug claude --'\n# end tug alias\n",
        )
        .unwrap();

        let ctx = Context::new(
            [
                ("HOME", home.as_os_str()),
                ("PATH", bin.as_os_str()),
                ("SHELL", std::ffi::OsStr::new("/bin/zsh")),
                ("TUG_STATE_DIR", state.as_os_str()),
            ],
            root.path(),
            Vec::<u8>::new(),
        );
        let found = scan(&ctx).await;
        assert!(found.claude_cli);
        assert!(!found.codex_cli);
        assert!(found.codex_import_hint);
        assert_eq!(found.shell, AliasShellArg::Zsh);
        assert!(found.alias_installed);
        assert!(!found.claude_hooks_installed);
        assert!(!found.claude_skill_installed);
        assert!(found.server.is_none());
        assert_eq!(found.distribute_mode, DistributionMode::Off);
    }
}
