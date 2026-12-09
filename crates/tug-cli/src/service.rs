//! `tug service [install|uninstall|status|print]`: per-user login service
//! integration (`launchd` LaunchAgent on macOS, `systemd --user` unit on Linux).
//!
//! - Uses `dev.tug.serve` (macOS) and `tug.service` (Linux).
//! - Keeps LaunchAgent logs inside `~/.local/state/tug/logs/service.log`.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;
use tokio::time::sleep;
use tug_protocol::Text;

use crate::cli::{ServiceAction, ServiceArgs, ServicePlatformArg};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

/// macOS LaunchAgent label.
pub const LAUNCHD_LABEL: &str = "dev.tug.serve";
/// Linux `systemd --user` unit name.
pub const SYSTEMD_UNIT: &str = "tug.service";
/// Maximum wait for `launchctl bootout` to release the label.
const LAUNCHD_UNLOAD_WAIT_MS: u64 = 30_000;
/// Polling step while waiting for `launchctl print` to disappear.
const LAUNCHD_UNLOAD_POLL_MS: u64 = 250;
/// Exit code `launchctl bootstrap` returns on transient EIO.
const BOOTSTRAP_EIO: i32 = 5;
/// Retry delays after transient `launchctl bootstrap` EIO.
const BOOTSTRAP_RETRY_MS: [u64; 2] = [1_000, 2_000];
const UNIT_FILE_MODE: u32 = 0o644;

/// Target service manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    /// macOS `launchd` per-user LaunchAgent.
    Launchd,
    /// Linux `systemd --user` service.
    Systemd,
}

/// Failures specific to `tug service`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Current OS has no built-in service manager support.
    UnsupportedPlatform,
    /// `HOME` is unset.
    NoHome,
    /// A path or environment value holds a control character.
    ControlChar(Text),
    /// Writing or removing the unit file failed.
    Io { path: Text, why: Text },
    /// `launchctl` or `systemctl` returned a non-zero exit status.
    Manager(Text),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Service(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        Exit::FAILURE
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::UnsupportedPlatform => {
                vec![Line::of(
                    "tug: no login service integration for this platform",
                )]
            }
            Failure::NoHome => vec![Line::of("tug: HOME is not set")],
            Failure::ControlChar(field) => {
                vec![Line::of("tug: cannot write service unit: control character in ").text(field)]
            }
            Failure::Io { path, why } => vec![
                Line::of("tug: cannot update \"")
                    .text(path)
                    .word("\": ")
                    .text(why),
            ],
            Failure::Manager(detail) => vec![Line::of("tug: ").text(detail)],
        }
    }
}

/// Service status payload (rendered as text or `--json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceStatus {
    /// Service manager kind (`launchd` or `systemd`).
    pub kind: Text,
    /// Path to the plist or systemd unit file.
    pub file: Text,
    /// Whether the unit file exists on disk.
    pub installed: bool,
    /// Whether the service is currently running.
    pub running: bool,
    /// Active PID when reported by `launchctl print`.
    pub pid: Option<u32>,
    /// Short status word (`loaded`, `not loaded`, `active`, etc.).
    pub detail: Text,
}

/// Runs `tug service`.
pub(crate) async fn run(args: &ServiceArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.action {
        None => status(false, context),
        Some(ServiceAction::Status(s)) => status(s.json, context),
        Some(ServiceAction::Print(p)) => print_unit(p.platform, context),
        Some(ServiceAction::Install) => install(context).await,
        Some(ServiceAction::Uninstall) => uninstall(context),
    }
}

fn current_kind() -> Result<ServiceKind, Error> {
    if cfg!(target_os = "macos") {
        Ok(ServiceKind::Launchd)
    } else if cfg!(target_os = "linux") {
        Ok(ServiceKind::Systemd)
    } else {
        Err(Failure::UnsupportedPlatform.into())
    }
}

fn home_dir(context: &Context) -> Result<PathBuf, Error> {
    context
        .var("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Failure::NoHome.into())
}

/// Path to the macOS LaunchAgent plist.
#[must_use]
pub fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

/// Path to the Linux `systemd --user` unit file.
#[must_use]
pub fn systemd_unit_path(home: &Path, xdg_config: Option<&Path>) -> PathBuf {
    let root = xdg_config.map_or_else(|| home.join(".config"), Path::to_path_buf);
    root.join("systemd").join("user").join(SYSTEMD_UNIT)
}

/// Builds the daemon `PATH` containing the binary's directory, standard system
/// paths, and `~/.local/bin` when present.
#[must_use]
pub fn service_path(binary: &Path, home: &Path) -> String {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(parent) = binary.parent()
        && !parent.as_os_str().is_empty()
    {
        dirs.push(parent.to_string_lossy().into_owned());
    }
    for standard in ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        if !dirs.iter().any(|d| d == standard) {
            dirs.push(standard.to_owned());
        }
    }
    let local_bin = home.join(".local").join("bin");
    if local_bin.exists() {
        let s = local_bin.to_string_lossy().into_owned();
        if !dirs.iter().any(|d| d == &s) {
            dirs.push(s);
        }
    }
    dirs.join(":")
}

fn resolve_binary(context: &Context) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        // Prefer a stable `tug` symlink on PATH resolving to the same binary.
        if let Ok(real_exe) = fs::canonicalize(&exe)
            && let Some(path_env) = context.var("PATH")
        {
            for dir in std::env::split_paths(path_env) {
                let candidate = dir.join("tug");
                if let Ok(real_cand) = fs::canonicalize(&candidate)
                    && real_cand == real_exe
                {
                    return candidate;
                }
            }
        }
        return exe;
    }
    PathBuf::from("tug")
}

/// Escapes XML special characters for a LaunchAgent plist.
fn xml_escape(raw: &str) -> Result<String, Failure> {
    if raw.chars().any(char::is_control) {
        return Err(Failure::ControlChar(Text::new("plist value")));
    }
    Ok(raw
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;"))
}

/// Quotes one value for a `systemd` unit, rejecting control characters.
pub(crate) fn systemd_quote(raw: &str) -> Result<String, Failure> {
    if raw.chars().any(char::is_control) {
        return Err(Failure::ControlChar(Text::new("systemd unit value")));
    }
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

/// Renders the macOS LaunchAgent plist.
pub(crate) fn render_launch_agent(
    binary: &Path,
    log_file: &Path,
    path_env: &str,
    config_env: Option<&str>,
    state_env: Option<&str>,
) -> Result<String, Failure> {
    let bin = xml_escape(&binary.to_string_lossy())?;
    let log = xml_escape(&log_file.to_string_lossy())?;
    let path_xml = xml_escape(path_env)?;
    let mut env_xml = format!("    <key>PATH</key>\n    <string>{path_xml}</string>");
    if let Some(cfg) = config_env {
        let _ = write!(
            env_xml,
            "\n    <key>TUG_CONFIG</key>\n    <string>{}</string>",
            xml_escape(cfg)?
        );
    }
    if let Some(state) = state_env {
        let _ = write!(
            env_xml,
            "\n    <key>TUG_STATE_DIR</key>\n    <string>{}</string>",
            xml_escape(state)?
        );
    }
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{LAUNCHD_LABEL}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n\
         \x20   <string>{bin}</string>\n\
         \x20   <string>serve</string>\n\
         \x20 </array>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <true/>\n\
         \x20 <key>KeepAlive</key>\n\
         \x20 <true/>\n\
         \x20 <key>ProcessType</key>\n\
         \x20 <string>Standard</string>\n\
         \x20 <key>StandardOutPath</key>\n\
         \x20 <string>{log}</string>\n\
         \x20 <key>StandardErrorPath</key>\n\
         \x20 <string>{log}</string>\n\
         \x20 <key>EnvironmentVariables</key>\n\
         \x20 <dict>\n\
         {env_xml}\n\
         \x20 </dict>\n\
         </dict>\n\
         </plist>\n"
    ))
}

/// Renders the Linux `systemd --user` unit.
pub(crate) fn render_systemd_unit(
    binary: &Path,
    path_env: &str,
    config_env: Option<&str>,
    state_env: Option<&str>,
) -> Result<String, Failure> {
    let exec = systemd_quote(&binary.to_string_lossy())?;
    let mut env_lines = vec![format!(
        "Environment={}",
        systemd_quote(&format!("PATH={path_env}"))?
    )];
    if let Some(cfg) = config_env {
        env_lines.push(format!(
            "Environment={}",
            systemd_quote(&format!("TUG_CONFIG={cfg}"))?
        ));
    }
    if let Some(state) = state_env {
        env_lines.push(format!(
            "Environment={}",
            systemd_quote(&format!("TUG_STATE_DIR={state}"))?
        ));
    }
    Ok(format!(
        "[Unit]\n\
         Description=Tug multi-account Claude and Codex proxy\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={exec} serve\n\
         Restart=always\n\
         RestartSec=5\n\
         {}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        env_lines.join("\n")
    ))
}

fn render_for_context(kind: ServiceKind, context: &Context) -> Result<(String, PathBuf), Error> {
    let home = home_dir(context)?;
    let binary = resolve_binary(context);
    let path_env = service_path(&binary, &home);
    let cfg_env = context
        .var("TUG_CONFIG")
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned());
    let state_env = context
        .var("TUG_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned());
    let log_file = server::state_dir(context)?.join("logs").join("service.log");
    let rendered = match kind {
        ServiceKind::Launchd => render_launch_agent(
            &binary,
            &log_file,
            &path_env,
            cfg_env.as_deref(),
            state_env.as_deref(),
        )?,
        ServiceKind::Systemd => {
            render_systemd_unit(&binary, &path_env, cfg_env.as_deref(), state_env.as_deref())?
        }
    };
    Ok((rendered, log_file))
}

fn print_unit(platform: Option<ServicePlatformArg>, context: &mut Context) -> Result<Exit, Error> {
    let kind = match platform {
        Some(ServicePlatformArg::Macos) => ServiceKind::Launchd,
        Some(ServicePlatformArg::Linux) => ServiceKind::Systemd,
        None => current_kind()?,
    };
    let (unit, _) = render_for_context(kind, context)?;
    for line in unit.lines() {
        context.print(&Line::of("").text(&Text::new(line)));
    }
    Ok(Exit::SUCCESS)
}

async fn install(context: &mut Context) -> Result<Exit, Error> {
    let kind = current_kind()?;
    let home = home_dir(context)?;
    let (unit_text, log_file) = render_for_context(kind, context)?;
    match kind {
        ServiceKind::Launchd => install_launchd(&home, &log_file, &unit_text, context).await,
        ServiceKind::Systemd => install_systemd(&home, &unit_text, context),
    }
}

async fn install_launchd(
    home: &Path,
    log_file: &Path,
    plist_text: &str,
    context: &mut Context,
) -> Result<Exit, Error> {
    let plist = launch_agent_path(home);
    write_unit_file(&plist, plist_text)?;
    if let Some(log_dir) = log_file.parent() {
        let _ = fs::create_dir_all(log_dir);
    }
    let domain = gui_domain();
    let target = format!("{domain}/{LAUNCHD_LABEL}");
    let _ = run_mgr("launchctl", &["bootout", &target]);

    // Wait for launchd to release the booted-out label.
    let polls = LAUNCHD_UNLOAD_WAIT_MS / LAUNCHD_UNLOAD_POLL_MS;
    for _ in 0..polls {
        let check = run_mgr("launchctl", &["print", &target]);
        if check.0 != 0 {
            break;
        }
        sleep(Duration::from_millis(LAUNCHD_UNLOAD_POLL_MS)).await;
    }

    let plist_str = plist.to_string_lossy().into_owned();
    let mut boot = run_mgr("launchctl", &["bootstrap", &domain, &plist_str]);
    for pause in BOOTSTRAP_RETRY_MS {
        if boot.0 != BOOTSTRAP_EIO {
            break;
        }
        sleep(Duration::from_millis(pause)).await;
        boot = run_mgr("launchctl", &["bootstrap", &domain, &plist_str]);
    }
    if boot.0 != 0 {
        let detail = first_line_or(&boot.2, &format!("launchctl bootstrap exited {}", boot.0));
        return Err(Failure::Manager(Text::new(&detail)).into());
    }
    context.print(&Line::of("Service installed: ").text(&server::shown_path(&plist)));
    context.print(&Line::of("Logs: ").text(&server::shown_path(log_file)));
    Ok(Exit::SUCCESS)
}

fn install_systemd(home: &Path, unit_text: &str, context: &mut Context) -> Result<Exit, Error> {
    let xdg = context.var("XDG_CONFIG_HOME").map(PathBuf::from);
    let unit = systemd_unit_path(home, xdg.as_deref());
    write_unit_file(&unit, unit_text)?;
    let _ = run_mgr("systemctl", &["--user", "daemon-reload"]);
    let en = run_mgr("systemctl", &["--user", "enable", SYSTEMD_UNIT]);
    if en.0 != 0 {
        let detail = first_line_or(&en.2, &format!("systemctl enable exited {}", en.0));
        return Err(Failure::Manager(Text::new(&detail)).into());
    }
    let rs = run_mgr("systemctl", &["--user", "restart", SYSTEMD_UNIT]);
    if rs.0 != 0 {
        let detail = first_line_or(&rs.2, &format!("systemctl restart exited {}", rs.0));
        return Err(Failure::Manager(Text::new(&detail)).into());
    }
    context.print(&Line::of("Service installed: ").text(&server::shown_path(&unit)));
    context.print(&Line::of(
        "Logs: journalctl --user --unit tug.service --follow",
    ));
    context.print(&Line::of(
        "To keep it running with no session open: loginctl enable-linger $USER",
    ));
    Ok(Exit::SUCCESS)
}

fn uninstall(context: &mut Context) -> Result<Exit, Error> {
    let kind = current_kind()?;
    let home = home_dir(context)?;
    match kind {
        ServiceKind::Launchd => {
            let plist = launch_agent_path(&home);
            let target = format!("{}/{LAUNCHD_LABEL}", gui_domain());
            let _ = run_mgr("launchctl", &["bootout", &target]);
            if plist.exists() {
                fs::remove_file(&plist).map_err(|err| Failure::Io {
                    path: server::shown_path(&plist),
                    why: Text::new(&err.to_string()),
                })?;
            }
            context.print(&Line::of("Service removed: ").text(&server::shown_path(&plist)));
        }
        ServiceKind::Systemd => {
            let xdg = context.var("XDG_CONFIG_HOME").map(PathBuf::from);
            let unit = systemd_unit_path(&home, xdg.as_deref());
            let _ = run_mgr("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT]);
            if unit.exists() {
                fs::remove_file(&unit).map_err(|err| Failure::Io {
                    path: server::shown_path(&unit),
                    why: Text::new(&err.to_string()),
                })?;
            }
            let _ = run_mgr("systemctl", &["--user", "daemon-reload"]);
            context.print(&Line::of("Service removed: ").text(&server::shown_path(&unit)));
        }
    }
    Ok(Exit::SUCCESS)
}

fn status(as_json: bool, context: &mut Context) -> Result<Exit, Error> {
    let kind = current_kind()?;
    let home = home_dir(context)?;
    let info = match kind {
        ServiceKind::Launchd => {
            let plist = launch_agent_path(&home);
            let target = format!("{}/{LAUNCHD_LABEL}", gui_domain());
            let (code, stdout, _) = run_mgr("launchctl", &["print", &target]);
            let pid = parse_launchctl_pid(&stdout);
            ServiceStatus {
                kind: Text::new("launchd"),
                file: server::shown_path(&plist),
                installed: plist.exists(),
                running: code == 0 && pid.is_some(),
                pid,
                detail: Text::new(if code == 0 { "loaded" } else { "not loaded" }),
            }
        }
        ServiceKind::Systemd => {
            let xdg = context.var("XDG_CONFIG_HOME").map(PathBuf::from);
            let unit = systemd_unit_path(&home, xdg.as_deref());
            let (_, stdout, stderr) = run_mgr("systemctl", &["--user", "is-active", SYSTEMD_UNIT]);
            let state = stdout.trim();
            let detail = if state.is_empty() {
                stderr.trim()
            } else {
                state
            };
            ServiceStatus {
                kind: Text::new("systemd"),
                file: server::shown_path(&unit),
                installed: unit.exists(),
                running: state == "active",
                pid: None,
                detail: Text::new(if detail.is_empty() {
                    "inactive"
                } else {
                    detail
                }),
            }
        }
    };
    if as_json {
        context.print_json(&info)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(
        &Line::of("Service (")
            .text(&info.kind)
            .word("): ")
            .text(&info.detail),
    );
    context.print(&Line::of("File: ").text(&info.file));
    if let Some(pid) = info.pid {
        context.print(&Line::of("PID: ").shown(pid));
    }
    Ok(Exit::SUCCESS)
}

/// Extracts `pid = <digits>` from `launchctl print` output.
#[must_use]
pub(crate) fn parse_launchctl_pid(output: &str) -> Option<u32> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pid = ") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(pid) = digits.parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

fn write_unit_file(path: &Path, text: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| Failure::Io {
            path: server::shown_path(path),
            why: Text::new(&err.to_string()),
        })?;
    }
    fs::write(path, text).map_err(|err| Failure::Io {
        path: server::shown_path(path),
        why: Text::new(&err.to_string()),
    })?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(UNIT_FILE_MODE));
    Ok(())
}

fn gui_domain() -> String {
    let uid = nix::unistd::Uid::effective().as_raw();
    format!("gui/{uid}")
}

fn run_mgr(bin: &str, args: &[&str]) -> (i32, String, String) {
    match Command::new(bin).args(args).output() {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(err) => (1, String::new(), err.to_string()),
    }
}

fn first_line_or(stderr: &str, fallback: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_launch_agent_and_systemd_unit() {
        let plist = render_launch_agent(
            Path::new("/usr/local/bin/tug"),
            Path::new("/home/me/.local/state/tug/logs/service.log"),
            "/usr/local/bin:/usr/bin",
            Some("/tmp/tug.toml"),
            None,
        )
        .unwrap();
        assert!(plist.contains("<string>dev.tug.serve</string>"));
        assert!(plist.contains("<key>ProcessType</key>\n  <string>Standard</string>"));
        assert!(plist.contains("<string>serve</string>"));
        assert!(plist.contains("<key>TUG_CONFIG</key>"));

        let unit = render_systemd_unit(
            Path::new("/usr/local/bin/tug"),
            "/usr/local/bin:/usr/bin",
            None,
            Some("/var/tmp/tug state"),
        )
        .unwrap();
        assert!(unit.contains("ExecStart=\"/usr/local/bin/tug\" serve"));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("Environment=\"TUG_STATE_DIR=/var/tmp/tug state\""));
    }

    #[test]
    fn rejects_control_chars_and_parses_launchctl_pid() {
        assert!(systemd_quote("/bad\nExecStart=evil").is_err());
        assert_eq!(
            parse_launchctl_pid("    state = running\n    pid = 12345\n"),
            Some(12345)
        );
        assert_eq!(parse_launchctl_pid("not found"), None);
    }
}
