//! `tug setup`: interactive first-time (and re-runnable) onboarding wizard.
//!
//! Orchestrates existing CLI actions (`service`, `import`, `login`, `alias`,
//! `hook`, `skill`, `distribute`, `doctor`) without duplicating their logic or
//! crossing the consumer crate boundary.

mod detect;
mod prompt;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command as ChildCommand;
use tokio::time::{Instant, sleep};
use tug_protocol::{
    Account, DistributionMode, NewSignIn, PastedCode, Provider, Secret, SignInMethod, Text,
};

use crate::alias;
use crate::cli::{
    AliasArgs, AliasShellArg, ClaudeCodeArgs, CodexImportArgs, ColorChoice, DistributeArgs,
    DoctorArgs, HookScopeArgs, ImportArgs, ImportFrom, LoginArgs, ServiceAction, ServiceArgs,
    SetupArgs, SkillArgs,
};
use crate::distribute;
use crate::doctor;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::fs_edit;
use crate::hook;
use crate::import;
use crate::login;
use crate::out::Line;
use crate::server;
use crate::service;
use crate::skill;

use detect::{Preflight, count_by_provider};
use prompt::{Choice, PromptError};

/// Maximum wall-clock time to wait for `tug service install` to bring up the socket.
const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(8);
/// Per-attempt control-socket probe timeout while waiting for the service.
const SERVICE_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// Interval between spinner frames while waiting for the service to answer.
const SPINNER_TICK: Duration = Duration::from_millis(100);

/// Failures specific to `tug setup`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// `tug setup` was invoked without an interactive stdin terminal.
    NotInteractive,
    /// The user aborted setup with Esc, Ctrl-C, or EOF.
    Cancelled,
    /// Terminal I/O failed while prompting.
    Io(Text),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Setup(failure)
    }
}

impl From<PromptError> for Error {
    fn from(err: PromptError) -> Error {
        match err {
            PromptError::Cancelled => Failure::Cancelled.into(),
            PromptError::Io(io) => Failure::Io(Text::new(&io.to_string())).into(),
        }
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::NotInteractive => Exit::USAGE,
            Failure::Cancelled | Failure::Io(_) => Exit::FAILURE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NotInteractive => vec![
                Line::of("tug: `tug setup` requires an interactive terminal."),
                Line::of(
                    "For scripted setup, run the individual commands: tug service install, \
                     tug login, tug import, tug alias --install, tug hook install, tug skill --install",
                ),
            ],
            Failure::Cancelled => vec![Line::of("Setup cancelled. Re-run `tug setup` anytime.")],
            Failure::Io(why) => vec![Line::of("tug: setup prompt failed: ").text(why)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Agents {
    claude: bool,
    codex: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountAction {
    ClaudeOAuth,
    CodexOAuth,
    ApiKey,
    ImportClaude,
    ImportCodex,
    Done,
}

#[derive(Debug, Default)]
struct Outcome {
    server_up: bool,
    aliases_installed: bool,
    aliases_changed: bool,
}

/// Runs `tug setup`.
pub(crate) async fn run(args: &SetupArgs, context: &mut Context) -> Result<Exit, Error> {
    if !context.input_is_terminal() {
        return Err(Failure::NotInteractive.into());
    }
    context.use_color(ColorChoice::Auto);

    let preflight = detect::scan(context).await;
    print_preflight(&preflight, context);

    let agents = step_agents(&preflight, context)?;
    let mut outcome = Outcome {
        server_up: step_server(&preflight, context).await?,
        aliases_installed: preflight.alias_installed,
        aliases_changed: false,
    };

    let accounts = if outcome.server_up {
        step_accounts(args, &preflight, agents, context).await?
    } else {
        Vec::new()
    };

    if agents.claude || agents.codex {
        let (installed, changed) = step_integrations(&preflight, agents, context)?;
        outcome.aliases_installed = installed;
        outcome.aliases_changed = changed;
    }

    step_distribute(&preflight, &accounts, context).await?;
    step_finish(&preflight, agents, &outcome, context).await;
    Ok(Exit::SUCCESS)
}

fn print_preflight(preflight: &Preflight, context: &mut Context) {
    context.say(&Line::of("Tug interactive setup"));
    context.say(&Line::new());
    let clis = detected_cli_summary(preflight);
    context.say(&Line::of("  Detected CLIs: ").word(clis));
    if let Some(info) = &preflight.server {
        context.say(
            &Line::of("  Server:        running v")
                .text(&info.version)
                .word(" (")
                .text(&info.proxy_addr)
                .word(")"),
        );
    } else {
        context.say(&Line::of("  Server:        not running"));
    }
    context.say(&Line::of("  Accounts:      ").shown(preflight.accounts.len()));
    context.say(&Line::new());
}

fn detected_cli_summary(preflight: &Preflight) -> &'static str {
    match (preflight.claude_cli, preflight.codex_cli) {
        (true, true) => "claude, codex",
        (true, false) => "claude",
        (false, true) => "codex",
        (false, false) => "none on PATH",
    }
}

fn step_agents(preflight: &Preflight, context: &mut Context) -> Result<Agents, Error> {
    let items = [
        Choice::new("Claude Code").with_detail(cli_label(preflight.claude_cli)),
        Choice::new("Codex CLI").with_detail(cli_label(preflight.codex_cli)),
    ];
    let defaults = [
        preflight.claude_cli || !preflight.codex_cli,
        preflight.codex_cli,
    ];
    loop {
        let chosen = prompt::multi_select(
            "Which coding agents do you use with Tug?",
            &items,
            &defaults,
            context,
        )?;
        let agents = Agents {
            claude: chosen.first().copied().unwrap_or(false),
            codex: chosen.get(1).copied().unwrap_or(false),
        };
        if agents.claude || agents.codex {
            return Ok(agents);
        }
        context.say(&Line::of(
            "Select at least one coding agent (or press Esc / q to cancel).",
        ));
    }
}

fn cli_label(found: bool) -> &'static str {
    if found {
        "detected"
    } else {
        "not found on PATH"
    }
}

async fn step_server(preflight: &Preflight, context: &mut Context) -> Result<bool, Error> {
    if preflight.server.is_some() {
        return handle_running_server(preflight, context).await;
    }
    if !preflight.service_supported {
        context.say(&Line::of(
            "Background login service is not supported on this OS; start Tug with `tug serve`.",
        ));
        return Ok(false);
    }
    let mgr = service_manager_label();
    let items = [
        Choice::new("Background service (recommended)").with_detail(mgr),
        Choice::new("Manual").with_detail("run `tug serve` yourself; skip account sign-in for now"),
    ];
    let chosen = prompt::select("How should Tug run?", &items, 0, context)?;
    if chosen == 0 {
        return install_service_and_wait(context).await;
    }
    Ok(false)
}

async fn handle_running_server(
    preflight: &Preflight,
    context: &mut Context,
) -> Result<bool, Error> {
    if preflight.service_installed || !preflight.service_supported {
        return Ok(true);
    }
    let mgr = service_manager_label();
    let items = [
        Choice::new("Keep manual").with_detail("tug serve is currently running"),
        Choice::new("Install background login service").with_detail(mgr),
    ];
    let chosen = prompt::select("How should Tug run?", &items, 0, context)?;
    if chosen == 1 {
        return install_service_and_wait(context).await;
    }
    Ok(is_server_up(context).await)
}

fn service_manager_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "launchd agent, starts on login"
    } else {
        "systemd --user, starts on login"
    }
}

async fn install_service_and_wait(context: &mut Context) -> Result<bool, Error> {
    context.say(&Line::of("Installing background service..."));
    let args = ServiceArgs {
        action: Some(ServiceAction::Install),
    };
    if let Err(err) = service::run(&args, context).await {
        say_error(&err, context);
        return Ok(is_server_up(context).await);
    }
    wait_for_server(context).await
}

async fn wait_for_server(context: &mut Context) -> Result<bool, Error> {
    let started = Instant::now();
    let deadline = started + SERVICE_START_TIMEOUT;
    if !context.is_live_tty() {
        context.say(&Line::of("Waiting for Tug server to start..."));
    }
    let mut frame = 0_usize;
    while Instant::now() < deadline {
        let elapsed = started.elapsed().as_secs_f32();
        prompt::spin_frame(
            frame,
            &format!("Waiting for Tug server to start... ({elapsed:.1}s)"),
            context,
        );
        frame = frame.wrapping_add(1);
        if let Some(info) = detect::probe_server_info(context, SERVICE_PROBE_TIMEOUT).await {
            let msg = format!(
                "Server running (v{}, {})",
                info.version.as_str(),
                info.proxy_addr.as_str()
            );
            prompt::spin_finish(true, &msg, context);
            return Ok(true);
        }
        if wait_tick_or_cancel(context).await {
            return Err(Failure::Cancelled.into());
        }
    }
    prompt::spin_finish(
        false,
        "Server did not respond within 8s (run `tug service status` or check service logs); \
         skipping account sign-in.",
        context,
    );
    Ok(false)
}

async fn wait_tick_or_cancel(context: &Context) -> bool {
    tokio::select! {
        () = sleep(SPINNER_TICK) => false,
        _ = tokio::signal::ctrl_c() => {
            prompt::spin_clear(context);
            true
        }
    }
}

async fn is_server_up(context: &Context) -> bool {
    detect::probe_server_info(context, SERVICE_PROBE_TIMEOUT)
        .await
        .is_some()
}

async fn step_accounts(
    args: &SetupArgs,
    preflight: &Preflight,
    agents: Agents,
    context: &mut Context,
) -> Result<Vec<Account>, Error> {
    let mut accounts = fetch_accounts(context).await;
    let (offered_claude, offered_codex) =
        offer_initial_imports(preflight, agents, &mut accounts, context).await?;
    let mut tipped_multi = false;
    loop {
        if accounts.len() == 1 && !tipped_multi {
            context.say(&Line::of(
                "Tip: Tug switches automatically when you pool 2 or more accounts.",
            ));
            tipped_multi = true;
        }
        let (choices, actions) =
            account_menu(agents, offered_claude, offered_codex, accounts.len());
        let default = if accounts.is_empty() {
            0
        } else {
            actions.len().saturating_sub(1)
        };
        let picked = prompt::select(
            &account_menu_title(accounts.len()),
            &choices,
            default,
            context,
        )?;
        let action = actions.get(picked).copied().unwrap_or(AccountAction::Done);
        if action == AccountAction::Done {
            return Ok(accounts);
        }
        run_account_action(action, args, preflight.remote, context).await;
        accounts = fetch_accounts(context).await;
    }
}

async fn offer_initial_imports(
    preflight: &Preflight,
    agents: Agents,
    accounts: &mut Vec<Account>,
    context: &mut Context,
) -> Result<(bool, bool), Error> {
    let (claude_n, codex_n) = count_by_provider(accounts);
    let mut offered_claude = false;
    let mut offered_codex = false;
    if agents.claude && claude_n == 0 && preflight.claude_import_hint {
        offered_claude = true;
        if prompt::confirm("Import existing Claude Code login?", true, context)? {
            run_import_claude(context).await;
            *accounts = fetch_accounts(context).await;
        }
    }
    if agents.codex && codex_n == 0 && preflight.codex_import_hint {
        offered_codex = true;
        if prompt::confirm("Import existing Codex CLI login?", true, context)? {
            run_import_codex(context).await;
            *accounts = fetch_accounts(context).await;
        }
    }
    Ok((offered_claude, offered_codex))
}

fn account_menu_title(count: usize) -> String {
    match count {
        0 => "Add an account".to_owned(),
        1 => "Add another account? (1 in pool)".to_owned(),
        n => format!("Add another account? ({n} in pool)"),
    }
}

fn account_menu(
    agents: Agents,
    offered_claude_import: bool,
    offered_codex_import: bool,
    count: usize,
) -> (Vec<Choice>, Vec<AccountAction>) {
    let mut choices = Vec::new();
    let mut actions = Vec::new();
    if agents.claude {
        choices.push(
            Choice::new("Sign in a Claude subscription").with_detail("Pro, Max, Team, Enterprise"),
        );
        actions.push(AccountAction::ClaudeOAuth);
    }
    if agents.codex {
        choices.push(Choice::new("Sign in a Codex subscription").with_detail("ChatGPT Plus, Pro"));
        actions.push(AccountAction::CodexOAuth);
    }
    if agents.claude {
        choices.push(Choice::new("Add an Anthropic API key").with_detail("fallback, priority 100"));
        actions.push(AccountAction::ApiKey);
    }
    if agents.claude && !offered_claude_import {
        choices.push(Choice::new("Import Claude Code login"));
        actions.push(AccountAction::ImportClaude);
    }
    if agents.codex && !offered_codex_import {
        choices.push(Choice::new("Import Codex CLI login"));
        actions.push(AccountAction::ImportCodex);
    }
    let done_label = if count == 0 {
        "Skip for now"
    } else {
        "Done adding accounts"
    };
    choices.push(Choice::new(done_label));
    actions.push(AccountAction::Done);
    (choices, actions)
}

async fn run_account_action(
    action: AccountAction,
    args: &SetupArgs,
    remote: bool,
    context: &mut Context,
) {
    match action {
        AccountAction::ClaudeOAuth => run_oauth(false, args, remote, context).await,
        AccountAction::CodexOAuth => run_oauth(true, args, remote, context).await,
        AccountAction::ApiKey => run_api_key(context).await,
        AccountAction::ImportClaude => run_import_claude(context).await,
        AccountAction::ImportCodex => run_import_codex(context).await,
        AccountAction::Done => {}
    }
}

async fn run_import_claude(context: &mut Context) {
    let msg = if cfg!(target_os = "macos") {
        "Importing Claude Code login (approve the macOS Keychain prompt if shown)..."
    } else {
        "Importing Claude Code login..."
    };
    context.say(&Line::of(msg));
    let args = ImportArgs {
        from: ImportFrom::ClaudeCode(ClaudeCodeArgs {
            name: None,
            from: None,
            json: false,
            routing: None,
            no_check: false,
        }),
    };
    if let Err(err) = import::run(&args, context).await {
        say_error(&err, context);
    }
}

async fn run_import_codex(context: &mut Context) {
    context.say(&Line::of("Importing Codex CLI login..."));
    let args = ImportArgs {
        from: ImportFrom::Codex(CodexImportArgs {
            name: None,
            from: None,
            json: false,
            routing: None,
            no_check: false,
        }),
    };
    if let Err(err) = import::run(&args, context).await {
        say_error(&err, context);
    }
}

async fn run_api_key(context: &mut Context) {
    let args = LoginArgs {
        name: None,
        codex: false,
        api_key: true,
        priority: None,
        backend: None,
        no_browser: false,
        json: false,
        oauth: false,
        token: false,
        long_lived: false,
        routing: None,
        no_check: false,
    };
    if let Err(err) = login::run(&args, context).await {
        say_error(&err, context);
    }
}

async fn run_oauth(codex: bool, args: &SetupArgs, remote: bool, context: &mut Context) {
    if context.is_live_tty() {
        spawn_login_child(codex, args, context).await;
    } else {
        run_oauth_scripted(codex, args, remote, context).await;
    }
}

/// Spawns `tug login` as a child process so its blocking paste-reader thread
/// and signal handlers exit cleanly before `tug setup` resumes reading stdin.
async fn spawn_login_child(codex: bool, args: &SetupArgs, context: &mut Context) {
    let Ok(exe) = std::env::current_exe() else {
        context.say(&Line::of("tug: cannot locate current binary for login"));
        return;
    };
    let mut cmd = ChildCommand::new(exe);
    cmd.arg("login");
    if codex {
        cmd.arg("--codex");
    } else if !args.token {
        cmd.arg("--oauth");
    }
    if args.no_browser {
        cmd.arg("--no-browser");
    }
    if args.token {
        cmd.arg("--token");
    }
    cmd.env_clear().envs(context.vars());
    if !context.cwd().as_os_str().is_empty() {
        cmd.current_dir(context.cwd());
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match cmd.status().await {
        Ok(status) if status.success() => {}
        Ok(_) => context.say(&Line::of(
            "Sign-in did not finish; you can retry or continue setup.",
        )),
        Err(err) => context.say(
            &Line::of("tug: could not launch login subprocess: ")
                .text(&Text::new(&err.to_string())),
        ),
    }
}

/// In-process paste sign-in used by non-live test contexts without consuming
/// `context`'s input reader.
async fn run_oauth_scripted(codex: bool, args: &SetupArgs, remote: bool, context: &mut Context) {
    let Ok(client) = server::client(context) else {
        return;
    };
    let paste_only = args.token || remote;
    let new = NewSignIn {
        provider: codex.then_some(Provider::Codex),
        name: None,
        method: if paste_only {
            SignInMethod::Paste
        } else {
            SignInMethod::Browser
        },
        routing: None,
    };
    let command = if codex {
        "tug login --codex"
    } else {
        "tug login"
    };
    let started = match login::start(&client, &new, command).await {
        Ok(started) => started,
        Err(err) => {
            say_error(&err, context);
            return;
        }
    };
    if let Ok(Some(raw)) = context.read_input_line() {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let code = PastedCode {
                text: Secret::new(trimmed),
            };
            let _ = client.submit_code(started.sign_in.id, &code).await;
        }
    }
    match login::follow(&client, started.sign_in, command, context).await {
        Ok(done) => login::report_signed_in(&done, true, None, context),
        Err(err) => say_error(&err, context),
    }
}

async fn fetch_accounts(context: &Context) -> Vec<Account> {
    let Ok(client) = server::client(context) else {
        return Vec::new();
    };
    client
        .accounts()
        .await
        .map_or_else(|_| Vec::new(), |list| list.accounts)
}

fn step_integrations(
    preflight: &Preflight,
    agents: Agents,
    context: &mut Context,
) -> Result<(bool, bool), Error> {
    let alias_detail = integration_detail(
        preflight
            .rc_path
            .as_deref()
            .map_or_else(|| "shell config".to_owned(), |p| short_path(p, context)),
        preflight.alias_installed,
    );
    let hooks_done = (!agents.claude || preflight.claude_hooks_installed)
        && (!agents.codex || preflight.codex_hooks_installed);
    let skill_done = (!agents.claude || preflight.claude_skill_installed)
        && (!agents.codex || preflight.codex_skill_installed);

    let items = [
        Choice::new("Shell aliases").with_detail(alias_detail),
        Choice::new("Hooks & status bar")
            .with_detail(integration_detail(hook_paths(agents, context), hooks_done)),
        Choice::new("/switch skill")
            .with_detail(integration_detail(skill_paths(agents, context), skill_done)),
    ];
    let chosen = prompt::multi_select(
        "Install shell and agent integrations?",
        &items,
        &[true, true, true],
        context,
    )?;
    Ok(apply_integrations(preflight, agents, &chosen, context))
}

fn apply_integrations(
    preflight: &Preflight,
    agents: Agents,
    chosen: &[bool],
    context: &mut Context,
) -> (bool, bool) {
    let mut aliases_installed = preflight.alias_installed;
    let mut aliases_changed = false;
    if chosen.first().copied().unwrap_or(false) {
        let args = AliasArgs {
            install: true,
            uninstall: false,
            shell: Some(preflight.shell),
            codex: agents.codex && !agents.claude,
            all: agents.claude && agents.codex,
        };
        match alias::run(&args, context) {
            Ok(_) => {
                aliases_changed = !preflight.alias_installed;
                aliases_installed = true;
            }
            Err(err) => say_error(&err, context),
        }
    }
    if chosen.get(1).copied().unwrap_or(false) {
        let scope = HookScopeArgs {
            stop: false,
            statusline: false,
            codex: agents.codex && !agents.claude,
            all: agents.claude && agents.codex,
        };
        if let Err(err) = hook::install::install(&scope, false, context) {
            say_error(&err, context);
        }
    }
    if chosen.get(2).copied().unwrap_or(false) {
        let args = SkillArgs {
            install: true,
            uninstall: false,
            codex: agents.codex && !agents.claude,
            all: agents.claude && agents.codex,
            dir: None,
            force: false,
        };
        if let Err(err) = skill::run(&args, context) {
            say_error(&err, context);
        }
    }
    (aliases_installed, aliases_changed)
}

fn integration_detail(paths: String, installed: bool) -> String {
    if installed {
        format!("{paths} (already installed)")
    } else {
        paths
    }
}

fn hook_paths(agents: Agents, context: &Context) -> String {
    let mut out = Vec::new();
    if agents.claude
        && let Some(dir) = fs_edit::claude_config_dir(context)
    {
        out.push(short_path(&dir.join("settings.json"), context));
    }
    if agents.codex
        && let Some(dir) = fs_edit::codex_config_dir(context)
    {
        out.push(short_path(&dir.join("hooks.json"), context));
    }
    if out.is_empty() {
        "client settings".to_owned()
    } else {
        out.join(", ")
    }
}

fn skill_paths(agents: Agents, context: &Context) -> String {
    let mut out = Vec::new();
    if agents.claude
        && let Some(dir) = fs_edit::claude_config_dir(context)
    {
        out.push(short_path(
            &dir.join("skills").join("switch").join("SKILL.md"),
            context,
        ));
    }
    if agents.codex
        && let Some(dir) = fs_edit::codex_config_dir(context)
    {
        out.push(short_path(
            &dir.join("skills").join("switch").join("SKILL.md"),
            context,
        ));
    }
    if out.is_empty() {
        "skills/switch/SKILL.md".to_owned()
    } else {
        out.join(", ")
    }
}

fn short_path(path: &Path, context: &Context) -> String {
    if let Some(home) = context.var("HOME").filter(|v| !v.is_empty())
        && let Ok(rel) = path.strip_prefix(Path::new(home))
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

async fn step_distribute(
    preflight: &Preflight,
    accounts: &[Account],
    context: &mut Context,
) -> Result<(), Error> {
    if accounts.len() < 2 {
        return Ok(());
    }
    let items = [
        Choice::new("Adaptive (recommended)")
            .with_detail("spread sessions by remaining quota and reset window"),
        Choice::new("Sequential").with_detail("fill one account to 98%, then switch"),
        Choice::new("Even").with_detail("round-robin new sessions across accounts"),
    ];
    let default = match preflight.distribute_mode {
        DistributionMode::Even => 2,
        DistributionMode::Adaptive
        | DistributionMode::Off
        | DistributionMode::Load
        | DistributionMode::Unknown
        | _ => 0,
    };
    let chosen = prompt::select(
        "How should Tug distribute sessions across multiple accounts?",
        &items,
        default,
        context,
    )?;
    let (target, word) = match chosen {
        0 => (DistributionMode::Adaptive, "adaptive"),
        1 => (DistributionMode::Off, "off"),
        _ => (DistributionMode::Even, "even"),
    };
    if target != preflight.distribute_mode {
        let args = DistributeArgs {
            mode: Some(word.to_owned()),
            json: false,
        };
        if let Err(err) = distribute::run(&args, context).await {
            say_error(&err, context);
        }
    }
    Ok(())
}

async fn step_finish(
    preflight: &Preflight,
    agents: Agents,
    outcome: &Outcome,
    context: &mut Context,
) {
    context.print(&Line::new());
    let _ = doctor::run(&DoctorArgs { json: false }, context).await;
    context.print(&Line::new());
    context.print(&Line::of("Tug is ready."));
    context.print(&Line::new());
    if outcome.aliases_changed
        && let Some(rc) = &preflight.rc_path
    {
        print_reload_hint(preflight.shell, rc, context);
    }
    if !outcome.server_up {
        context.print(&Line::of("  Start the proxy:    tug serve"));
        context.print(&Line::of(
            "  Add accounts:       tug setup  (or tug login / tug import)",
        ));
    }
    print_launch_hint(agents, outcome.aliases_installed, context);
    context.print(&Line::of("  Open dashboard:     tug tui"));
    context.print(&Line::new());
    context.print(&Line::of(
        "Optional: schedule keep-warm windows with `tug warmup`. Re-run `tug setup` anytime.",
    ));
}

fn print_reload_hint(shell: AliasShellArg, rc: &Path, context: &mut Context) {
    if shell == AliasShellArg::Fish {
        context.print(&Line::of(
            "  Reload your shell:  open a new terminal (fish auto-loads conf.d/tug.fish)",
        ));
    } else {
        context.print(&Line::of("  Reload your shell:  source ").text(&server::shown_path(rc)));
    }
}

fn print_launch_hint(agents: Agents, aliased: bool, context: &mut Context) {
    let cmd = match (agents.claude, agents.codex, aliased) {
        (true, true, true) => "claude  /  codex",
        (true, true, false) => "tug claude  /  tug codex",
        (false, true, true) => "codex",
        (false, true, false) => "tug codex",
        (_, _, true) => "claude",
        (_, _, false) => "tug claude",
    };
    context.print(&Line::of("  Launch your agent:  ").word(cmd));
}

fn say_error(err: &Error, context: &mut Context) {
    for line in err.lines() {
        context.say(&line);
    }
}
