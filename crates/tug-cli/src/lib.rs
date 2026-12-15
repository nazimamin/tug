//! Command-line interface and command implementations for `tug`.
//!
//! This crate defines the CLI grammar ([`Cli`] and [`Command`]) and executes
//! every subcommand through [`execute()`] and [`execute_in`], except `tug serve`
//! and `tug tui`, which the top-level `tug` binary runs directly.
//!
//! # Command surface
//!
//! - **Launching and shell integration**: `tug setup` runs an interactive
//!   onboarding wizard for accounts, background services, and client
//!   integrations. `tug claude` and `tug codex` register
//!   a launch with the running server, point the child process at the proxy,
//!   forward signals, and exit with the child's status. `tug env`, `tug alias`,
//!   `tug hook`, `tug skill`, `tug statusline`, `tug service`, and
//!   `tug completions` integrate Tug into shells and coding-agent clients.
//! - **Pool inspection and quota**: `tug status`, `tug quota`, `tug probe`,
//!   `tug warmup`, `tug resets`, `tug advice`, `tug sessions`, `tug why`,
//!   `tug usage`, `tug events`, `tug doctor`, and `tug dashboard` inspect pool
//!   health, quota, forecasts, and telemetry through the control API.
//! - **Pool control and routing**: `tug accounts`, `tug switch`, `tug pin`,
//!   `tug unpin`, `tug reserve`, `tug unreserve`, `tug hold-model`, `tug rules`,
//!   `tug distribute`, `tug threshold`, `tug reload`, `tug drain`, and
//!   `tug undrain` manage accounts, routing rules, and settings. Commands that
//!   edit settings ask the running server to update `config.toml`, and fall
//!   back to editing the file directly when the server is stopped.
//! - **Authentication, sync, and tooling**: `tug login`, `tug import`,
//!   `tug callback`, `tug api`, `tug config`, `tug mcp`, and `tug version`
//!   handle sign-ins, stored-credential imports, `callback.net` sync, direct
//!   authenticated provider calls, config inspection, and the stdio MCP server.
//!
//! # Consumer boundaries and safety
//!
//! `tug-cli` is a consumer of the control API and never depends on `tug-core`,
//! `tug-proxy`, or `tug-store`. Launch tokens are passed only to the child's
//! environment and never printed. Imported tokens are forwarded to the server
//! once without being logged or retained. All untrusted text (API replies,
//! paths, and environment values) is sanitized through [`tug_protocol::Text`]
//! before reaching a terminal. Exit codes are defined by [`Exit`].
//!
//! # Example
//!
//! The `tug` binary parses [`Cli`] inside a Tokio runtime with I/O and time
//! drivers enabled, handling `serve` and `tui` directly and delegating every
//! other command here:
//!
//! ```no_run
//! use clap::Parser;
//! use tug_cli::{Cli, Command};
//!
//! # async fn serve() -> std::process::ExitCode { std::process::ExitCode::SUCCESS }
//! # async fn run_tui() -> std::process::ExitCode { std::process::ExitCode::SUCCESS }
//! # async fn run_cli() -> std::process::ExitCode {
//! match Cli::parse().into_command() {
//!     Command::Serve(_) => serve().await,
//!     Command::Tui(_) => run_tui().await,
//!     command => tug_cli::execute(command).await,
//! }
//! # }
//! ```

mod account;
mod accounts;
mod advice;
mod alias;
mod api;
mod callback;
mod cli;
mod completions;
mod config_cmd;
mod dashboard;
mod distribute;
mod doctor;
mod drain;
mod env;
mod events;
mod execute;
mod exit;
mod format;
mod fs_edit;
mod hold_model;
mod hook;
mod import;
mod json;
mod login;
mod mcp;
mod osc;
mod out;
mod pin;
mod probe;
mod quota;
mod reload;
mod reserve;
mod resets;
mod rules_cmd;
mod run;
mod server;
mod service;
mod session_ref;
mod sessions;
mod settings;
mod setup;
mod skill;
mod status;
mod statusline;
mod switch;
mod threshold;
mod usage;
mod version;
mod warmup;
mod why;

pub use cli::{
    AccountsArgs, AdviceArgs, AliasArgs, ApiArgs, CallbackArgs, Cli, Command, CompletionsArgs,
    ConfigArgs, DashboardArgs, DistributeArgs, DoctorArgs, DrainArgs, EnvArgs, EventsArgs,
    HoldModelArgs, HookArgs, ImportArgs, LoginArgs, McpArgs, McpScope, PinArgs, ProbeArgs,
    QuotaArgs, ReloadArgs, ReserveArgs, ResetsArgs, RulesArgs, RunArgs, ServeArgs, ServiceArgs,
    SessionsArgs, SetupArgs, SkillArgs, StatusArgs, SwitchArgs, ThresholdArgs, TuiArgs, UnpinArgs,
    UnreserveArgs, UsageArgs, WarmupArgs, WhyArgs,
};
pub use execute::{Context, execute, execute_in};
pub use exit::Exit;
