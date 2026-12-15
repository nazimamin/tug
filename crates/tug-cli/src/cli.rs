//! Command-line definitions and argument parsing for `tug`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use tug_protocol::ClientMode;

use crate::exit::Error;
use crate::run::{Argument, Failure as RunFailure};

/// `tug claude`'s own flags, as they are also read among the arguments for
/// `claude`.
const MITM: &str = "--mitm";
const NO_MITM: &str = "--no-mitm";
const AUTO_FALLBACK: &str = "--auto-fallback";
/// What ends `tug claude`'s flags: every argument after it is `claude`'s.
const SEPARATOR: &str = "--";

/// Top-level `tug` command-line parser.
#[derive(Debug, Parser)]
#[command(
    name = "tug",
    version,
    about = "A local proxy that pools Claude and Codex accounts and routes coding-agent sessions \
             across them."
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    /// Extracts the parsed subcommand to execute.
    #[must_use]
    pub fn into_command(self) -> Command {
        self.command
    }
}

/// Top-level subcommands accepted by `tug`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Run interactive first-time setup for accounts, service, and integrations.
    Setup(SetupArgs),
    /// Run the proxy and the control API in this terminal.
    Serve(ServeArgs),
    /// Attach the interactive terminal dashboard to the running server.
    Tui(TuiArgs),
    /// Open or print the web dashboard URL from the running server's TCP control listener.
    Dashboard(DashboardArgs),
    /// Run a local Model Context Protocol (MCP) server over stdio.
    Mcp(McpArgs),
    /// Start Claude Code through the pool.
    Claude(RunArgs),
    /// Start Codex CLI through the pool.
    Codex(RunArgs),
    /// Show the pool: the current account, each account's quota and health,
    /// and the server.
    Status(StatusArgs),
    /// Show each account's quota buckets and the pool's weighted totals.
    Quota(QuotaArgs),
    /// Inspect the zero-spend quota prober, run an immediate probe, or set its interval.
    Probe(ProbeArgs),
    /// Inspect keep-warm status, run an immediate sweep, or schedule periodic/reset warm-ups.
    Warmup(WarmupArgs),
    /// Inspect banked Claude usage-limit resets and Codex reset credits, fetch fresh grants, or spend one.
    Resets(ResetsArgs),
    /// Inspect session move advice or decline a move suggestion for a session.
    Advice(AdviceArgs),
    /// Show or set session distribution mode (`off`, `even`, `adaptive`, `load`).
    Distribute(DistributeArgs),
    /// List the accounts, or rename, remove, enable, disable, cordon, release
    /// or order one.
    Accounts(AccountsArgs),
    /// Make an account the current one, or list them with no account.
    Switch(SwitchArgs),
    /// Show the switch threshold, or set it whole or for one bucket.
    Threshold(ThresholdArgs),
    /// List client sessions, or inspect one session's detail or decision
    /// timeline.
    Sessions(SessionsArgs),
    /// Pin a session to one or more accounts (hard or soft, optionally per
    /// model and time-limited).
    Pin(PinArgs),
    /// Remove pin rules from a session.
    Unpin(UnpinArgs),
    /// Reserve an account (or specific models on it) for a session or profile.
    Reserve(ReserveArgs),
    /// Clear a reservation on an account or profile.
    Unreserve(UnreserveArgs),
    /// Hold a session's main task to specific models, block models across all
    /// roles, or clear the session's model hold.
    HoldModel(HoldModelArgs),
    /// List, inspect, add, or remove routing and session rules.
    Rules(RulesArgs),
    /// Explain why a session's last request landed where it did.
    Why(WhyArgs),
    /// Show persisted request, token, prompt-cache, and estimated cost totals.
    Usage(UsageArgs),
    /// Stream or replay server events over the Unix socket.
    Events(EventsArgs),
    /// Print one plain status line for Claude Code's status bar (or shell prompts).
    Statusline,
    /// Run or install Stop hook and statusLine integration (`stop`, `install`, `uninstall`, `print`).
    Hook(HookArgs),
    /// Print shell lines that point Claude Code or Codex at the proxy, for
    /// `eval "$(tug env)"`.
    Env(EnvArgs),
    /// Show, validate, or print the schema of Tug's configuration file.
    Config(ConfigArgs),
    /// Check config, state permissions, local CA, server, and account health.
    Doctor(DoctorArgs),
    /// Install, remove, inspect, or print a login service (`launchd` / `systemd`).
    Service(ServiceArgs),
    /// Print, install, or remove shell aliases routing `claude` or `codex` through Tug.
    Alias(AliasArgs),
    /// Generate shell completion scripts (`bash`, `zsh`, or `fish`).
    Completions(CompletionsArgs),
    /// Read the config file again and put it in force.
    Reload(ReloadArgs),
    /// Enter graceful drain mode: refuse new proxy requests with 503 while
    /// in-flight requests finish.
    Drain(DrainArgs),
    /// Cancel graceful drain mode and accept new proxy requests again.
    Undrain(DrainArgs),
    /// Sign an account in, in the browser or with the code its page shows.
    Login(LoginArgs),
    /// Add accounts from another program (`claude-code`, `codex`).
    Import(ImportArgs),
    /// Make one authenticated request to a provider API using a stored account.
    Api(ApiArgs),
    /// Manage cross-machine OAuth token sync through callback.net.
    Callback(CallbackArgs),
    /// Print, install, or remove the embedded `/switch` agent skill (`skills/switch/SKILL.md`).
    Skill(SkillArgs),
    /// Print tug's version.
    Version,
}

/// The arguments of `tug setup`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct SetupArgs {
    /// Print sign-in links without opening the browser automatically
    #[arg(long)]
    pub(crate) no_browser: bool,
    /// Use copy/paste OAuth sign-in without a local callback server
    #[arg(long)]
    pub(crate) token: bool,
}

/// The arguments of `tug serve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct ServeArgs {
    /// Append sanitized timestamped activity lines (`0600`) to this file
    #[arg(long, value_name = "FILE")]
    pub activity_log: Option<PathBuf>,
    /// Write redacted per-request logs (`0600`) into this folder
    #[arg(long, value_name = "DIR")]
    pub log_to: Option<PathBuf>,
    /// Enable the opt-in TCP control API and web dashboard listener
    /// (defaults to `127.0.0.1:3458` when given without an address)
    #[arg(
        long,
        value_name = "HOST:PORT",
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:3458"
    )]
    pub control: Option<String>,
}

/// The arguments of `tug dashboard`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DashboardArgs {
    /// Print the URL without opening a browser
    #[arg(long)]
    pub(crate) no_open: bool,
    /// Print the dashboard URL as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// Which tools `tug mcp` exposes over stdio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, ValueEnum)]
pub enum McpScope {
    /// Read-only inspection tools (default).
    #[default]
    Read,
    /// Read tools plus operational write and session-rule tools.
    Full,
}

/// Arguments for `tug mcp`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct McpArgs {
    /// Tool scope exposed to the MCP client (`read` by default, or `full` to enable write tools)
    #[arg(long, value_enum, default_value_t = McpScope::Read)]
    pub(crate) scope: McpScope,
}

impl McpArgs {
    /// Builds `tug mcp` arguments with the given tool `scope`.
    #[must_use]
    pub fn new(scope: McpScope) -> Self {
        Self { scope }
    }
}

/// The arguments of `tug drain` and `tug undrain`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DrainArgs {
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug tui`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct TuiArgs {
    /// Append sanitized timestamped activity lines (`0600`) to this file
    #[arg(long, value_name = "FILE")]
    pub activity_log: Option<PathBuf>,
    /// Disable terminal title updates (also disabled by `TUG_NO_TITLE`)
    #[arg(long)]
    pub no_title: bool,
    /// Disable terminal colors (also disabled by `NO_COLOR`)
    #[arg(long)]
    pub no_color: bool,
}

/// The arguments of `tug login`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct LoginArgs {
    /// The account's name. Without one it is named by its email address (or
    /// `api-<n>` with `--api-key`), and with one it is saved even when its
    /// profile cannot be read
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Sign in a Codex (ChatGPT) subscription account instead of Claude
    #[arg(long, conflicts_with = "api_key")]
    pub(crate) codex: bool,
    /// Add an Anthropic API-key account (reads the key from the terminal with
    /// echo off or from stdin, defaulting to last-resort priority 100)
    #[arg(long, alias = "api", conflicts_with_all = ["codex", "oauth", "no_browser"])]
    pub(crate) api_key: bool,
    /// Initial priority for `--api-key` (lower is preferred, defaulting to 100
    /// so it is used only after OAuth accounts are exhausted)
    #[arg(long, allow_negative_numbers = true, requires = "api_key")]
    pub(crate) priority: Option<i32>,
    /// Custom Anthropic-compatible upstream base URL for `--api-key`
    /// (for example `https://gateway.example/anthropic`)
    #[arg(long, alias = "upstream", value_name = "URL", requires = "api_key")]
    pub(crate) backend: Option<String>,
    /// Print the sign-in link without opening the browser automatically
    #[arg(long)]
    pub(crate) no_browser: bool,
    /// Print the sign-in (or added account) as JSON when it ends
    #[arg(long)]
    pub(crate) json: bool,
    /// Sign in through the browser (same as the default behavior)
    #[arg(long)]
    pub(crate) oauth: bool,
    /// Sign in via copy/paste without starting a local callback server
    /// (for headless or remote terminals)
    #[arg(long, conflicts_with_all = ["api_key", "oauth", "long_lived"])]
    pub(crate) token: bool,
    /// Sign in for a one-year inference-only Claude token via copy/paste
    /// (requires `--name`, never refreshed, no usage reads)
    #[arg(long, conflicts_with_all = ["api_key", "codex", "oauth", "token"])]
    pub(crate) long_lived: bool,
    /// Route this account's sign-in and future traffic through a proxy URL
    /// (`http`, `socks4`, `socks4a`, `socks5`, `socks5h`) or `none`/`off`/`-` to clear
    #[arg(long, value_name = "URL")]
    pub(crate) routing: Option<String>,
    /// Skip the connectivity probe on `--routing` (or stored routing) before signing in
    #[arg(long)]
    pub(crate) no_check: bool,
}

/// The arguments of `tug import`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ImportArgs {
    #[command(subcommand)]
    pub(crate) from: ImportFrom,
}

/// The program whose login or configuration `tug import` copies.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum ImportFrom {
    /// Copy Claude Code's login: from the macOS Keychain, else from
    /// Claude Code's stored credentials file. Tug and Claude Code then share it
    ClaudeCode(ClaudeCodeArgs),
    /// Copy Codex CLI's stored OAuth login into the pool
    Codex(CodexImportArgs),
}

/// The arguments of `tug import codex`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct CodexImportArgs {
    /// The account's name. Without one it is named from the login's email or account ID
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Read the login from this file, where `~` is the home folder
    #[arg(long, value_name = "PATH")]
    pub(crate) from: Option<PathBuf>,
    /// Print the sign-in as JSON when it ends
    #[arg(long)]
    pub(crate) json: bool,
    /// Route this account's import and future traffic through a proxy URL
    /// (`http`, `socks4`, `socks4a`, `socks5`, `socks5h`) or `none`/`off`/`-` to clear
    #[arg(long, value_name = "URL")]
    pub(crate) routing: Option<String>,
    /// Skip the connectivity probe on `--routing` (or stored routing) before importing
    #[arg(long)]
    pub(crate) no_check: bool,
}

/// The arguments of `tug import claude-code`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ClaudeCodeArgs {
    /// The account's name. Without one it is named by its email address, and
    /// with one it is saved even when its profile cannot be read
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Read the login from this file, where `~` is the home folder
    #[arg(long, value_name = "PATH", conflicts_with = "json")]
    pub(crate) from: Option<PathBuf>,
    /// Read the login from standard input, as the JSON document Claude Code
    /// stores
    #[arg(long)]
    pub(crate) json: bool,
    /// Route this account's import and future traffic through a proxy URL
    /// (`http`, `socks4`, `socks4a`, `socks5`, `socks5h`) or `none`/`off`/`-` to clear
    #[arg(long, value_name = "URL")]
    pub(crate) routing: Option<String>,
    /// Skip the connectivity probe on `--routing` (or stored routing) before importing
    #[arg(long)]
    pub(crate) no_check: bool,
}

/// The arguments of `tug status`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct StatusArgs {
    /// Color the screen: on a terminal, always, or never
    #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
    pub(crate) color: ColorChoice,
    /// Print the three replies the screen is made of, as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// When `tug status` colors its screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum ColorChoice {
    /// On a terminal, unless `NO_COLOR` is set.
    Auto,
    /// Always.
    Always,
    /// Never.
    Never,
}

/// An account, by its name, its email address or its ID, and the
/// organization that narrows an email address held in several.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct Named {
    /// The account: its name, its email address or its ID
    pub(crate) account: String,
    /// The organization, by its name or its UUID or the start of it, for an
    /// email address that holds accounts in several
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
}

/// The arguments of `tug accounts`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct AccountsArgs {
    #[command(subcommand)]
    pub(crate) action: Option<AccountsAction>,
    #[command(flatten)]
    pub(crate) list: ListArgs,
}

/// What `tug accounts` does. With none, it lists them.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum AccountsAction {
    /// List the accounts.
    List(ListArgs),
    /// Give an account a new name, in the pool and in the config file.
    Rename(RenameArgs),
    /// Remove an account and its credential.
    Remove(ActionArgs),
    /// Put an account back into rotation, and end its error.
    Enable(ActionArgs),
    /// Take an account out of rotation.
    Disable(ActionArgs),
    /// Set an account's priority: lower is preferred.
    Priority(PriorityArgs),
    /// Keep existing conversations and pre-cordon pins, taking no new work.
    Cordon(ActionArgs),
    /// Return a cordoned account to normal rotation.
    Uncordon(ActionArgs),
    /// Release conversation placements pinned to an account.
    Release(ActionArgs),
    /// Set or clear an account's end time so the pool spends it beforehand.
    Ends(EndsArgs),
    /// Restrict an account to matching models (`accounts.<name>.allowed_models`),
    /// or clear its model restriction.
    Models(AccountModelsArgs),
    /// Rotate an API-key account's key in place, reading the new key from the
    /// terminal or stdin.
    SetKey(ActionArgs),
    /// Show, set, or clear an account's per-account egress routing proxy
    /// (`accounts.<name>.routing`).
    Routing(RoutingArgs),
}

/// The arguments of `tug accounts list`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ListArgs {
    /// Also show when each access token expires and each account's UUID
    #[arg(short, long)]
    pub(crate) verbose: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug accounts rename`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct RenameArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// The new name
    pub(crate) name: String,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of an action on one account.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ActionArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug accounts priority`. The usage is written by hand: clap
/// writes a required group after the plain words, which would put the number
/// before the account.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(
    group(ArgGroup::new("place").required(true).args(["priority", "first", "last"])),
    override_usage = "tug accounts priority [OPTIONS] <ACCOUNT> <PRIORITY|--first|--last>"
)]
pub(crate) struct PriorityArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// The priority, a whole number: lower is preferred
    #[arg(allow_negative_numbers = true)]
    pub(crate) priority: Option<i32>,
    /// One below the lowest priority in the config file
    #[arg(long)]
    pub(crate) first: bool,
    /// One above the highest priority in the config file
    #[arg(long)]
    pub(crate) last: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug accounts ends`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(
    group(ArgGroup::new("when").required(true).args(["time", "clear"])),
    override_usage = "tug accounts ends [OPTIONS] <ACCOUNT> <TIME|--clear>"
)]
pub(crate) struct EndsArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// ISO 8601 date or date-time (2026-12-01, 2026-12-01T09:00:00Z) or epoch milliseconds
    pub(crate) time: Option<String>,
    /// Clear the account's end time
    #[arg(long)]
    pub(crate) clear: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug accounts models`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(
    group(ArgGroup::new("restriction").required(true).args(["models", "clear"])),
    override_usage = "tug accounts models [OPTIONS] <ACCOUNT> <MODEL...|--clear>"
)]
pub(crate) struct AccountModelsArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// Model globs or family words this account may serve (for example `fable`, `*fable*`)
    #[arg(value_delimiter = ',')]
    pub(crate) models: Vec<String>,
    /// Allow every model on this account again
    #[arg(long)]
    pub(crate) clear: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug accounts routing`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(override_usage = "tug accounts routing [OPTIONS] <ACCOUNT> [URL|none|off|-]")]
pub(crate) struct RoutingArgs {
    #[command(flatten)]
    pub(crate) named: Named,
    /// Proxy URL (`http`, `socks4`, `socks4a`, `socks5`, `socks5h`) or `none`/`off`/`-` to clear
    #[arg(value_name = "URL")]
    pub(crate) routing: Option<String>,
    /// Test the account's current routing proxy without changing it
    #[arg(long, conflicts_with = "no_check")]
    pub(crate) check: bool,
    /// Skip the connectivity check before saving a new routing proxy
    #[arg(long, conflicts_with = "check")]
    pub(crate) no_check: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug switch`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct SwitchArgs {
    /// The account: its name, its email address or its ID. With none, the
    /// accounts are listed
    pub(crate) account: Option<String>,
    /// The organization, by its name or its UUID or the start of it, for an
    /// email address that holds accounts in several
    #[arg(long, value_name = "NAME_OR_UUID", requires = "account")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug threshold`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ThresholdArgs {
    /// One percent from 1 to 100 for every bucket, or one or more
    /// `<key>=<percent>` pairs, where `<key>=default` drops the key's entry.
    /// The keys are default, unified5h, unified7d, unified7d_sonnet,
    /// unified7d_fable, tokens and requests
    #[arg(value_name = "PERCENT_OR_KEY=PERCENT")]
    pub(crate) values: Vec<String>,
    /// Set or drop (`default`) the per-minute token threshold for API-key accounts
    #[arg(long, value_name = "1-100|default")]
    pub(crate) tokens: Option<String>,
    /// Set or drop (`default`) the per-minute request threshold for API-key accounts
    #[arg(long, value_name = "1-100|default")]
    pub(crate) requests: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub(crate) action: Option<SessionsAction>,
    #[command(flatten)]
    pub(crate) list: SessionsListArgs,
}

/// What `tug sessions` does. With none, it lists them.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum SessionsAction {
    /// List the client sessions the server knows, newest first.
    List(SessionsListArgs),
    /// Show live and persisted detail, active rules, and usage for one session.
    Show(SessionShowArgs),
    /// Show cursor-paged placement moves and decisions for one session.
    Timeline(SessionTimelineArgs),
}

/// The arguments of `tug sessions list`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct SessionsListArgs {
    /// Keep the sessions with a model on this account: its name, its email
    /// address or its ID
    #[arg(long)]
    pub(crate) account: Option<String>,
    /// The organization, by its name or its UUID or the start of it, for an
    /// email address that holds accounts in several
    #[arg(long, value_name = "NAME_OR_UUID", requires = "account")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug sessions show`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct SessionShowArgs {
    /// Session ID, prefix, title substring, or `.` for the current session
    pub(crate) session: String,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug sessions timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct SessionTimelineArgs {
    /// Session ID, prefix, title substring, or `.` for the current session
    pub(crate) session: String,
    /// Return entries older than this cursor ID
    #[arg(long)]
    pub(crate) before: Option<i64>,
    /// Maximum number of entries to return
    #[arg(long, value_parser = positive_usize)]
    pub(crate) limit: Option<usize>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// When a session or launch rule ends (`--until`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum UntilArg {
    /// End when the session or launch exits.
    Exit,
    /// Keep until explicitly cleared (or idle cleanup).
    Cleared,
}

/// What happens when a rule's named accounts cannot serve (`--on-unavailable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum OnUnavailableArg {
    /// Refuse immediately.
    Fail,
    /// Fall back to the rest of the pool (soft rules only).
    Pool,
    /// Wait up to `hold_seconds` for a reset or blocking rule end.
    Wait,
}

/// Weekly bucket override for standing rules (`--bucket`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum BucketArg {
    /// Shared weekly bucket.
    #[value(name = "unified7d")]
    Unified7d,
    /// Sonnet weekly bucket.
    #[value(name = "unified7d_sonnet")]
    Unified7dSonnet,
    /// Fable weekly bucket.
    #[value(name = "unified7d_fable")]
    Unified7dFable,
}

/// Grouping dimension for `tug usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum UsageByArg {
    /// Group by client session ID.
    Session,
    /// Group by account.
    Account,
    /// Group by model.
    Model,
    /// Group by client label.
    Client,
}

/// Time window for `tug usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum UsageWindowArg {
    /// Last five hours.
    #[value(name = "5h")]
    FiveHour,
    /// Last seven days.
    #[value(name = "7d")]
    SevenDay,
    /// Last thirty days.
    #[value(name = "30d")]
    ThirtyDay,
    /// All retained history.
    #[value(name = "all")]
    All,
}

/// The arguments of `tug pin`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct PinArgs {
    /// Session ID, prefix, title substring, or `.` for the current session
    pub(crate) session: String,
    /// One or more accounts (name, email, or ID)
    #[arg(required = true, num_args = 1..)]
    pub(crate) accounts: Vec<String>,
    /// Soft preference (fall back to the pool if unavailable)
    #[arg(long)]
    pub(crate) soft: bool,
    /// Hard allowlist (default)
    #[arg(long)]
    pub(crate) hard: bool,
    /// Apply only to matching model families or globs
    #[arg(long, value_delimiter = ',')]
    pub(crate) model: Vec<String>,
    /// End the pin after a duration (e.g. 30m, 2h, 1d)
    #[arg(long = "for", value_name = "DURATION")]
    pub(crate) for_duration: Option<String>,
    /// End the pin on session exit or keep until cleared
    #[arg(long, value_enum)]
    pub(crate) until: Option<UntilArg>,
    /// Action when pinned accounts cannot serve (fail, pool, or wait)
    #[arg(long, value_enum)]
    pub(crate) on_unavailable: Option<OnUnavailableArg>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug unpin`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct UnpinArgs {
    /// Session ID, prefix, title substring, or `.` for the current session
    pub(crate) session: String,
    /// Remove only pins matching these model families or globs
    #[arg(long, value_delimiter = ',')]
    pub(crate) model: Vec<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug reserve`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ReserveArgs {
    /// Account to reserve (name, email, or ID)
    pub(crate) account: String,
    /// Session holder (defaults to `.` when neither --session nor --profile is set)
    #[arg(long, conflicts_with = "profile")]
    pub(crate) session: Option<String>,
    /// Profile holder (edits `config.toml`)
    #[arg(long, conflicts_with = "session")]
    pub(crate) profile: Option<String>,
    /// Reserve only matching model families or globs
    #[arg(long, value_delimiter = ',')]
    pub(crate) model: Vec<String>,
    /// Allow other sessions as last resort when no other account can serve
    #[arg(long)]
    pub(crate) overflow: bool,
    /// Keep the reservation across exits, idle timeouts, and restarts until cleared
    #[arg(long)]
    pub(crate) permanent: bool,
    /// End a session reservation after a duration (e.g. 2h)
    #[arg(long = "for", value_name = "DURATION", conflicts_with = "profile")]
    pub(crate) for_duration: Option<String>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug unreserve`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct UnreserveArgs {
    /// Account whose reservation to clear (required unless --profile is given)
    #[arg(required_unless_present = "profile")]
    pub(crate) account: Option<String>,
    /// Clear only the reservation held by this session
    #[arg(long, conflicts_with = "profile")]
    pub(crate) session: Option<String>,
    /// Clear the reservation on this profile in `config.toml`
    #[arg(long, conflicts_with = "session")]
    pub(crate) profile: Option<String>,
    /// Narrow to reservations covering these model families or globs
    #[arg(long, value_delimiter = ',')]
    pub(crate) model: Vec<String>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug hold-model`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct HoldModelArgs {
    /// Session ID, prefix, title substring, or `.` for the current session
    pub(crate) session: String,
    /// Model families or globs to allow (or block with --never)
    #[arg(num_args = 0..)]
    pub(crate) models: Vec<String>,
    /// Block the listed models across main task, subagents, and advisors
    #[arg(long)]
    pub(crate) never: bool,
    /// Clear the session's model hold
    #[arg(long)]
    pub(crate) clear: bool,
    /// End the hold after a duration (e.g. 2h)
    #[arg(long = "for", value_name = "DURATION")]
    pub(crate) for_duration: Option<String>,
    /// End the hold on session exit or keep until cleared
    #[arg(long, value_enum)]
    pub(crate) until: Option<UntilArg>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug rules`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct RulesArgs {
    #[command(subcommand)]
    pub(crate) action: Option<RulesAction>,
    #[command(flatten)]
    pub(crate) list: RulesListArgs,
}

/// What `tug rules` does. With none, it lists active rules.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum RulesAction {
    /// List every active rule across sessions, launches, profiles, and config.
    List(RulesListArgs),
    /// Inspect one rule in detail.
    Show(RuleShowArgs),
    /// Add or replace a standing `[[rules]]` entry in `config.toml`.
    Add(RuleAddArgs),
    /// Remove a saved rule by ID or a standing rule by name.
    Rm(RuleRmArgs),
}

/// The arguments of `tug rules list`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct RulesListArgs {
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug rules show`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct RuleShowArgs {
    /// The rule ID
    pub(crate) id: String,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug rules add`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct RuleAddArgs {
    /// Name for the standing rule
    pub(crate) name: String,
    /// Scope this rule to one provider (`anthropic` or `codex`)
    #[arg(long, value_enum)]
    pub(crate) provider: Option<RuleProviderArg>,
    /// Model globs or family words this rule matches
    #[arg(long = "match", value_delimiter = ',')]
    pub(crate) match_models: Vec<String>,
    /// Restrict matching requests to these accounts (`only`)
    #[arg(long, value_delimiter = ',')]
    pub(crate) accounts: Vec<String>,
    /// Prefer these accounts for matching requests (`prefer`)
    #[arg(long, value_delimiter = ',')]
    pub(crate) prefer: Vec<String>,
    /// Hold matching main-task requests to these models
    #[arg(long = "model-only", value_delimiter = ',')]
    pub(crate) model_only: Vec<String>,
    /// Block these models across all roles and advisors
    #[arg(long = "model-never", value_delimiter = ',')]
    pub(crate) model_never: Vec<String>,
    /// Weekly quota bucket override
    #[arg(long, value_enum)]
    pub(crate) bucket: Option<BucketArg>,
    /// Action when named accounts cannot serve
    #[arg(long, value_enum)]
    pub(crate) on_unavailable: Option<OnUnavailableArg>,
    /// Optional TUI route marker color
    #[arg(long, value_enum)]
    pub(crate) color: Option<RuleColorArg>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// Provider scope for a standing rule (`tug rules add --provider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum RuleProviderArg {
    Anthropic,
    Codex,
}

/// TUI color tag for a standing route (`tug rules add --color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum RuleColorArg {
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
}

/// The arguments of `tug rules rm`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct RuleRmArgs {
    /// Saved rule ID or standing rule name
    pub(crate) id: String,
    /// Treat the argument as a standing rule name in `config.toml`
    #[arg(long)]
    pub(crate) standing: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug why`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct WhyArgs {
    /// Session ID, prefix, title substring, or `.` (default)
    pub(crate) session: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug usage`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct UsageArgs {
    /// Dimension to group rows by
    #[arg(long, value_enum, default_value_t = UsageByArg::Account)]
    pub(crate) by: UsageByArg,
    /// Time window to aggregate
    #[arg(long, value_enum, default_value_t = UsageWindowArg::SevenDay)]
    pub(crate) window: UsageWindowArg,
    /// Cursor from a previous page's `next_cursor`
    #[arg(long)]
    pub(crate) cursor: Option<u64>,
    /// Maximum rows per page
    #[arg(long, value_parser = positive_usize)]
    pub(crate) limit: Option<usize>,
    /// Show per-client-key usage, custom dimensions, and weekly USD limits
    #[arg(long)]
    pub(crate) clients: bool,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug env`. Both mode flags together are refused by the
/// command itself, so that nothing reaches the standard output a shell
/// evaluates and the refusal is in its own words.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct EnvArgs {
    /// Send every request through the proxy, which answers for the
    /// provider with its own certificate
    #[arg(long)]
    pub(crate) mitm: bool,
    /// Point only the client's base address at the proxy
    #[arg(long)]
    pub(crate) no_mitm: bool,
    /// Emit environment variables for Codex CLI instead of Claude Code
    #[arg(long)]
    pub(crate) codex: bool,
    /// Pin the shell's launch token to one or more accounts (hard)
    #[arg(long, value_delimiter = ',')]
    pub(crate) account: Vec<String>,
    /// Prefer one or more accounts on the shell's launch token (soft)
    #[arg(long, value_delimiter = ',')]
    pub(crate) prefer: Vec<String>,
    /// Apply a named profile from `config.toml` on the shell's launch token
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
}

/// The arguments of `tug reload`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ReloadArgs {
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug quota`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct QuotaArgs {
    /// Include burn-rate forecasts and the week-ahead fleet outage timeline
    #[arg(long)]
    pub(crate) forecast: bool,
    /// Run a zero-spend quota probe cycle before reading quota totals
    #[arg(long)]
    pub(crate) refresh: bool,
    /// Print the quota summary as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// Arguments for `tug probe`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ProbeArgs {
    /// `now` to run an immediate zero-spend probe, `off`/`0` to disable
    /// periodic probing, or an interval in seconds (30 to 604800)
    #[arg(value_name = "NOW|OFF|SECONDS")]
    pub(crate) action: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug warmup`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct WarmupArgs {
    /// Action: omit to show status, or `now`, `off`, `<60-604800>`, `reset`, or `rolling`
    #[arg(value_name = "NOW|OFF|SECONDS|RESET|ROLLING")]
    pub(crate) action: Option<String>,
    /// Target reset wall time `HH:MM` (24-hour, required for `reset` and `rolling`)
    #[arg(value_name = "HH:MM")]
    pub(crate) time: Option<String>,
    /// IANA timezone name for `reset` or `rolling` (defaults to the system timezone)
    #[arg(long, value_name = "TZ")]
    pub(crate) timezone: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug resets`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ResetsArgs {
    /// Print the reply as JSON
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(subcommand)]
    pub(crate) command: Option<ResetsCommand>,
}

/// Subcommands of `tug resets`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum ResetsCommand {
    /// Fetch live banked reset grants or credits for one account
    Read(ResetsReadArgs),
    /// Spend one banked reset grant or Codex reset credit on an account
    Redeem(ResetsRedeemArgs),
}

/// The arguments of `tug resets read`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ResetsReadArgs {
    /// Account name, email address, or ID
    pub(crate) account: String,
    /// Narrow by organization name or UUID prefix
    #[arg(long, value_name = "ORG")]
    pub(crate) org: Option<String>,
}

/// The arguments of `tug resets redeem`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ResetsRedeemArgs {
    /// Account name, email address, or ID
    pub(crate) account: String,
    /// Grant or credit ID from `tug resets read`
    pub(crate) grant_id: String,
    /// Override an active fleet hold
    #[arg(long)]
    pub(crate) force: bool,
    /// Narrow by organization name or UUID prefix
    #[arg(long, value_name = "ORG")]
    pub(crate) org: Option<String>,
}

/// The arguments of `tug advice`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct AdviceArgs {
    /// Print the reply as JSON
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(subcommand)]
    pub(crate) command: Option<AdviceCommand>,
}

/// Subcommands of `tug advice`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum AdviceCommand {
    /// Show move advice for a session (defaults to `.` / `$CLAUDE_CODE_SESSION_ID` / `$CODEX_THREAD_ID`)
    Show {
        /// Session selector (`.`, ID, prefix, or title substring)
        session: Option<String>,
    },
    /// Decline move advice for a session and arm its cooldown
    Decline {
        /// Session selector (`.`, ID, prefix, or title substring)
        session: Option<String>,
    },
}

/// The arguments of `tug hook`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub(crate) command: HookCommand,
}

/// Shared scope flags for `tug hook install`, `uninstall`, and `print`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
#[command(group(ArgGroup::new("target").args(["codex", "all"])))]
pub(crate) struct HookScopeArgs {
    /// Manage only the `Stop` hook (default: `Stop` hook and Claude Code `statusLine`)
    #[arg(long)]
    pub(crate) stop: bool,
    /// Manage only Claude Code's `statusLine`
    #[arg(long)]
    pub(crate) statusline: bool,
    /// Target Codex (`hooks.json`) instead of Claude Code (`settings.json`)
    #[arg(long)]
    pub(crate) codex: bool,
    /// Target both Claude Code and Codex
    #[arg(long)]
    pub(crate) all: bool,
}

/// Subcommands of `tug hook`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum HookCommand {
    /// Stop hook handler: emit once-only session move notices as JSON
    Stop,
    /// Install Tug's `Stop` hook (and Claude Code `statusLine`) into client settings
    Install {
        #[command(flatten)]
        scope: HookScopeArgs,
        /// Replace an existing non-Tug `statusLine` entry
        #[arg(long)]
        force: bool,
    },
    /// Remove Tug's `Stop` hook (and Claude Code `statusLine`) from client settings
    Uninstall {
        #[command(flatten)]
        scope: HookScopeArgs,
    },
    /// Print the settings JSON snippet without editing any files
    Print {
        #[command(flatten)]
        scope: HookScopeArgs,
    },
}

/// The arguments of `tug skill`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
#[command(group(ArgGroup::new("action").args(["install", "uninstall"])))]
#[command(group(ArgGroup::new("target").args(["codex", "all", "dir"])))]
pub struct SkillArgs {
    /// Install the `/switch` skill into Claude Code or Codex skills
    #[arg(long)]
    pub(crate) install: bool,
    /// Remove the installed `/switch` skill
    #[arg(long)]
    pub(crate) uninstall: bool,
    /// Target Codex skills instead of Claude Code skills
    #[arg(long)]
    pub(crate) codex: bool,
    /// Target both Claude Code and Codex skills directories
    #[arg(long)]
    pub(crate) all: bool,
    /// Install into or remove from a custom skills directory (`<DIR>/switch/SKILL.md`)
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: Option<PathBuf>,
    /// Replace an existing symlink or modified `SKILL.md`
    #[arg(long)]
    pub(crate) force: bool,
}

/// The arguments of `tug distribute`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DistributeArgs {
    /// `off`, `on`/`even`, `adaptive`, or `load` (with none, shows the current mode)
    #[arg(value_name = "OFF|ON|EVEN|ADAPTIVE|LOAD")]
    pub(crate) mode: Option<String>,
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug events`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct EventsArgs {
    /// Keep streaming live events with automatic reconnect until interrupted
    #[arg(long)]
    pub(crate) follow: bool,
    /// Replay events strictly after this event ID (`<run>:<seq>`)
    #[arg(long, value_name = "EVENT_ID")]
    pub(crate) after: Option<String>,
    /// Emit one compact JSON event object per line (NDJSON)
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug config`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub(crate) action: Option<ConfigAction>,
}

/// Subcommands of `tug config`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum ConfigAction {
    /// Print the resolved config file path
    Path,
    /// Show active settings and their source (`default` vs `file`)
    Show(ConfigShowArgs),
    /// Validate the config file on disk
    Check(ConfigCheckArgs),
    /// Print the JSON Schema for `config.toml`
    Schema,
}

/// The arguments of `tug config show`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ConfigShowArgs {
    /// Print the settings reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug config check`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ConfigCheckArgs {
    /// Print the validation result as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct DoctorArgs {
    /// Print the diagnostic report as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug service`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub(crate) action: Option<ServiceAction>,
}

/// Subcommands of `tug service`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum ServiceAction {
    /// Install and start the login service (`launchd` on macOS, `systemd --user` on Linux)
    Install,
    /// Stop and remove the installed login service
    Uninstall,
    /// Check whether the login service is installed and running
    Status(ServiceStatusArgs),
    /// Print the generated service unit file without installing it
    Print(ServicePrintArgs),
}

/// The arguments of `tug service status`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ServiceStatusArgs {
    /// Print the service status as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug service print`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct ServicePrintArgs {
    /// Target service platform (defaults to the current OS)
    #[arg(long, value_enum)]
    pub(crate) platform: Option<ServicePlatformArg>,
}

/// Service platform override for `tug service print`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum ServicePlatformArg {
    Macos,
    Linux,
}

/// Shell family for `tug alias`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum AliasShellArg {
    Bash,
    Zsh,
    Fish,
    Sh,
}

/// The arguments of `tug alias`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(group(ArgGroup::new("action").args(["install", "uninstall"])))]
#[command(group(ArgGroup::new("target").args(["codex", "all"])))]
pub struct AliasArgs {
    /// Install the alias block into the shell rc file
    #[arg(long)]
    pub(crate) install: bool,
    /// Remove the alias block from the shell rc file
    #[arg(long)]
    pub(crate) uninstall: bool,
    /// Target shell (defaults to `$SHELL`, else `bash`)
    #[arg(long, value_enum)]
    pub(crate) shell: Option<AliasShellArg>,
    /// Alias `codex` instead of `claude`
    #[arg(long)]
    pub(crate) codex: bool,
    /// Alias both `claude` and `codex`
    #[arg(long)]
    pub(crate) all: bool,
}

/// Shell for `tug completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub(crate) enum CompletionShellArg {
    Bash,
    Zsh,
    Fish,
}

/// The arguments of `tug completions`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct CompletionsArgs {
    /// Target shell (`bash`, `zsh`, or `fish`)
    #[arg(value_enum)]
    pub(crate) shell: CompletionShellArg,
}

/// Launch rule and profile flags on `tug claude` and `tug codex`.
#[derive(Default, Clone, PartialEq, Eq, Args)]
pub(crate) struct LaunchFlags {
    /// Apply a named profile from `config.toml`
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// Hard-pin this launch to one or more accounts
    #[arg(long, value_delimiter = ',')]
    pub(crate) account: Vec<String>,
    /// Soft-prefer one or more accounts for this launch
    #[arg(long, value_delimiter = ',')]
    pub(crate) prefer: Vec<String>,
    /// Limit the launch rule to matching model families or globs
    #[arg(long, value_delimiter = ',')]
    pub(crate) model: Vec<String>,
    /// Reserve an account for this launch
    #[arg(long)]
    pub(crate) reserve: Option<String>,
    /// Narrow the launch reservation to matching model families or globs
    #[arg(long = "reserve-model", value_delimiter = ',')]
    pub(crate) reserve_model: Vec<String>,
    /// Allow other sessions to overflow onto the reserved account as last resort
    #[arg(long)]
    pub(crate) overflow: bool,
    /// Keep the launch reservation permanently until cleared
    #[arg(long)]
    pub(crate) permanent: bool,
    /// Hold this launch's main task to matching model families or globs
    #[arg(long = "hold-model", value_delimiter = ',')]
    pub(crate) hold_model: Vec<String>,
    /// End the launch rule after a duration (e.g. 2h)
    #[arg(long = "for", value_name = "DURATION")]
    pub(crate) for_duration: Option<String>,
    /// Action when named accounts cannot serve (fail, pool, or wait)
    #[arg(long, value_enum)]
    pub(crate) on_unavailable: Option<OnUnavailableArg>,
    /// Organization narrowing an ambiguous email address
    #[arg(long, value_name = "NAME_OR_UUID")]
    pub(crate) org: Option<String>,
}

impl LaunchFlags {
    pub(crate) fn has_explicit_effect(&self) -> bool {
        !self.account.is_empty()
            || !self.prefer.is_empty()
            || self.reserve.is_some()
            || !self.hold_model.is_empty()
    }

    pub(crate) fn has_rule(&self) -> bool {
        self.has_explicit_effect()
            || !self.model.is_empty()
            || !self.reserve_model.is_empty()
            || self.overflow
            || self.permanent
            || self.for_duration.is_some()
            || self.on_unavailable.is_some()
    }
}

/// Arguments for `tug claude` and `tug codex`.
///
/// Tug's own flags come first, and everything else is forwarded unchanged to
/// the child CLI. The three mode and fallback flags (`--mitm`, `--no-mitm`,
/// `--auto-fallback`) are also recognized among forwarded arguments up to the
/// first `--` separator (or across all arguments when no `--` is given). Any
/// unrecognized argument before `--` is rejected as invalid usage, and passing
/// both `--mitm` and `--no-mitm` is refused with the same message as `tug env`.
#[derive(Clone, PartialEq, Eq, Args)]
pub struct RunArgs {
    /// Send every request of claude through the proxy, which answers for the
    /// provider with its own certificate. The default, unless the config's
    /// `proxy.default_client_mode` is "base-url"
    #[arg(long)]
    mitm: bool,
    /// Point only claude's base address at the proxy, and leave its other
    /// traffic alone
    #[arg(long)]
    no_mitm: bool,
    /// Start claude without the pool when the server is not running
    #[arg(long)]
    auto_fallback: bool,
    #[command(flatten)]
    launch: LaunchFlags,
    /// Arguments for claude
    #[arg(allow_hyphen_values = true, num_args = 0.., value_name = "ARGS")]
    args: Vec<OsString>,
    /// Arguments for claude after `--`, passed exactly as they are
    #[arg(last = true, num_args = 0.., value_name = "CLAUDE_ARGS")]
    after: Vec<OsString>,
}

/// `claude`'s arguments can carry a prompt, so only their number is shown.
impl fmt::Debug for RunArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunArgs")
            .field("mitm", &self.mitm)
            .field("no_mitm", &self.no_mitm)
            .field("auto_fallback", &self.auto_fallback)
            .field("args", &Counted(self.args.len()))
            .field("after", &Counted(self.after.len()))
            .finish()
    }
}

/// What `Debug` shows of a list of arguments: how many there are.
struct Counted(usize);

impl fmt::Debug for Counted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} arguments", self.0)
    }
}

/// What a `tug claude` or `tug codex` command asks for.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Invocation {
    /// The mode a flag named, if one did.
    pub(crate) mode: Option<ClientMode>,
    /// Whether to start `claude` without the pool when the server is down.
    pub(crate) auto_fallback: bool,
    /// Optional profile and launch rule flags.
    pub(crate) launch: LaunchFlags,
    /// `claude`'s arguments.
    pub(crate) claude: Vec<OsString>,
}

impl RunArgs {
    /// Splits Tug's own flags from the child CLI's forwarded arguments.
    ///
    /// When a `--` separator is present, flags are read before it and every
    /// argument after it is forwarded unchanged. Any unrecognized argument
    /// before `--` fails with invalid usage rather than being silently dropped.
    /// When no `--` is present, every argument other than Tug's three flags is
    /// forwarded. Clap has already parsed leading flags and any leading `--`
    /// into `after`.
    pub(crate) fn read(&self) -> Result<Invocation, Error> {
        let had_separator = !self.after.is_empty() || self.args.iter().any(|arg| arg == SEPARATOR);
        let (flags, mut claude) = if self.after.is_empty() {
            match self.args.iter().position(|arg| arg == SEPARATOR) {
                Some(at) => {
                    let (flags, rest) = self.args.split_at(at);
                    if let Some(stray) = flags.iter().find(|arg| !is_flag(arg)) {
                        return Err(RunFailure::BeforeDashes(Argument(stray.clone())).into());
                    }
                    (flags, rest.iter().skip(1).cloned().collect())
                }
                None => (
                    self.args.as_slice(),
                    self.args
                        .iter()
                        .filter(|arg| !is_flag(arg))
                        .cloned()
                        .collect(),
                ),
            }
        } else {
            (&[][..], self.after.clone())
        };
        let named = |flag: &str| flags.iter().any(|arg| arg == flag);
        let mode = match (self.mitm || named(MITM), self.no_mitm || named(NO_MITM)) {
            (true, true) => return Err(Error::BothModes),
            (true, false) => Some(ClientMode::Mitm),
            (false, true) => Some(ClientMode::BaseUrl),
            (false, false) => None,
        };
        let mut launch = self.launch.clone();
        // `claude --model <id>` collides with `tug claude --model <glob>` when no
        // `--` separator is used. When no tug rule-effect or rule-modifier flag
        // accompanies `--model`, forward it straight to `claude` instead of
        // building an effect-less `LaunchRule`.
        let forward_model = !had_separator
            && !launch.model.is_empty()
            && !launch.has_explicit_effect()
            && launch.for_duration.is_none()
            && launch.on_unavailable.is_none()
            && !launch.overflow
            && !launch.permanent
            && launch.reserve_model.is_empty();
        if forward_model {
            let mut forwarded = Vec::with_capacity(launch.model.len() * 2 + claude.len());
            for value in launch.model.drain(..) {
                forwarded.push(OsString::from("--model"));
                forwarded.push(OsString::from(value));
            }
            forwarded.append(&mut claude);
            claude = forwarded;
        }
        Ok(Invocation {
            mode,
            auto_fallback: self.auto_fallback || named(AUTO_FALLBACK),
            launch,
            claude,
        })
    }
}

/// As [`RunArgs`]'s, it shows how many arguments `claude` gets.
impl fmt::Debug for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invocation")
            .field("mode", &self.mode)
            .field("auto_fallback", &self.auto_fallback)
            .field("claude", &Counted(self.claude.len()))
            .finish()
    }
}

impl Invocation {
    /// The mode of the launch: the flag's, else the server's default.
    pub(crate) fn mode_or(&self, server_default: ClientMode) -> ClientMode {
        self.mode.unwrap_or(server_default)
    }
}

fn is_flag(arg: &OsStr) -> bool {
    [MITM, NO_MITM, AUTO_FALLBACK]
        .iter()
        .any(|flag| arg == *flag)
}

fn positive_usize(raw: &str) -> Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("`{raw}` is not a whole number"))?;
    if value == 0 {
        return Err("must be at least 1".to_owned());
    }
    Ok(value)
}

/// The arguments of `tug api`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ApiArgs {
    /// Relative provider path (e.g. `/v1/models`) or an allowed provider URL
    pub(crate) path: String,
    /// Account name, email, or ID to authenticate with
    #[arg(long)]
    pub(crate) account: Option<String>,
    /// Narrow `--account` by organization name or UUID prefix
    #[arg(long, requires = "account")]
    pub(crate) org: Option<String>,
    /// HTTP method (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`)
    #[arg(long, default_value = "GET")]
    pub(crate) method: String,
    /// Raw JSON request body (sent with `Content-Type: application/json`)
    #[arg(long)]
    pub(crate) data: Option<String>,
    /// Print the structured API response as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug callback`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct CallbackArgs {
    #[command(subcommand)]
    pub(crate) action: Option<CallbackAction>,
    #[command(flatten)]
    pub(crate) status: CallbackStatusArgs,
}

/// What `tug callback` does. With none, it shows sign-in and sync status.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum CallbackAction {
    /// Show the callback.net sign-in and cross-machine sync status.
    Status(CallbackStatusArgs),
    /// Sign in to callback.net using its browser approval link.
    Login(CallbackLoginArgs),
    /// Run an immediate cross-machine token reconciliation pass.
    Sync(CallbackSyncArgs),
    /// Sign out of callback.net and remove the local sync session.
    Logout(CallbackLogoutArgs),
}

/// The arguments of `tug callback status`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct CallbackStatusArgs {
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug callback login`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct CallbackLoginArgs {
    /// Print the approval link without opening a browser automatically
    #[arg(long)]
    pub(crate) no_browser: bool,
    /// Start a fresh sign-in even if already signed in to callback.net
    #[arg(long)]
    pub(crate) force: bool,
    /// Print the reply as JSON when the sign-in finishes
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug callback sync`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct CallbackSyncArgs {
    /// Print the reconciliation summary as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

/// The arguments of `tug callback logout`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct CallbackLogoutArgs {
    /// Print the reply as JSON
    #[arg(long)]
    pub(crate) json: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<RunArgs, clap::Error> {
        let line = ["tug", "claude"].iter().chain(args);
        let Command::Claude(run) = Cli::try_parse_from(line)?.into_command() else {
            panic!("{args:?} parsed as another command");
        };
        Ok(run)
    }

    fn read(args: &[&str]) -> Invocation {
        parsed(args).unwrap().read().unwrap()
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_three_flags_are_read_before_a_separator_and_the_rest_goes_to_claude() {
        // Case by case. The arguments after `run`, the mode, `--auto-fallback`,
        // and claude's arguments.
        type Case = (
            &'static [&'static str],
            Option<ClientMode>,
            bool,
            &'static [&'static str],
        );
        let cases: [Case; 10] = [
            (&[], None, false, &[]),
            (&["-p", "hi"], None, false, &["-p", "hi"]),
            (
                &["--no-mitm", "-p", "hi"],
                Some(ClientMode::BaseUrl),
                false,
                &["-p", "hi"],
            ),
            // With no `--`, a flag among claude's arguments is still tug's.
            (
                &["-p", "hi", "--no-mitm"],
                Some(ClientMode::BaseUrl),
                false,
                &["-p", "hi"],
            ),
            (
                &["--resume", "--auto-fallback", "x"],
                None,
                true,
                &["--resume", "x"],
            ),
            // After `--`, everything is claude's.
            (
                &["--mitm", "--", "--no-mitm"],
                Some(ClientMode::Mitm),
                false,
                &["--no-mitm"],
            ),
            (
                &["--", "--mitm", "--", "x"],
                None,
                false,
                &["--mitm", "--", "x"],
            ),
            (
                &["--mitm", "--", "-c", "--auto-fallback"],
                Some(ClientMode::Mitm),
                false,
                &["-c", "--auto-fallback"],
            ),
            (&["--auto-fallback", "--"], None, true, &[]),
            (&["--", "--help"], None, false, &["--help"]),
        ];
        for (args, mode, auto_fallback, claude) in cases {
            let expected = Invocation {
                mode,
                auto_fallback,
                launch: LaunchFlags::default(),
                claude: os(claude),
            };
            assert_eq!(read(args), expected, "{args:?}");
        }
    }

    #[test]
    fn a_flag_wins_over_the_servers_default_mode() {
        // Explicit flags override the server's configured default, which itself
        // defaults to MITM when omitted from config.
        assert_eq!(
            tug_config::ClientMode::default(),
            tug_config::ClientMode::Mitm
        );
        let cases = [
            (&[][..], ClientMode::Mitm, ClientMode::Mitm),
            (&[][..], ClientMode::BaseUrl, ClientMode::BaseUrl),
            (&["--mitm"][..], ClientMode::BaseUrl, ClientMode::Mitm),
            (&["--no-mitm"][..], ClientMode::Mitm, ClientMode::BaseUrl),
            (&["-p", "--mitm"][..], ClientMode::BaseUrl, ClientMode::Mitm),
        ];
        for (args, server_default, mode) in cases {
            assert_eq!(read(args).mode_or(server_default), mode, "{args:?}");
        }
    }

    #[test]
    fn both_mode_flags_are_wrong_usage() {
        // Wherever the two flags stand, the command refuses them itself, so
        // that `tug claude` says it in the words `tug env` uses, and never in
        // clap's.
        for args in [
            &["--mitm", "--no-mitm"][..],
            &["--no-mitm", "--mitm", "-p"][..],
            &["-p", "--mitm", "--no-mitm"][..],
            &["--no-mitm", "-p", "--mitm"][..],
        ] {
            let error = parsed(args).unwrap().read().unwrap_err();
            assert!(matches!(error, Error::BothModes), "{args:?}");
        }
    }

    #[test]
    fn claudes_arguments_never_print_in_debug() {
        let run = parsed(&["--mitm", "-p", "a prompt with marked-secret-text"]).unwrap();
        let printed = format!(
            "{:?} {:?}",
            Command::Claude(run.clone()),
            run.read().unwrap()
        );
        assert!(!printed.contains("marked-secret-text"), "{printed}");
        assert_eq!(
            printed,
            "Claude(RunArgs { mitm: true, no_mitm: false, auto_fallback: false, args: 2 arguments, \
             after: 0 arguments }) Invocation { mode: Some(Mitm), auto_fallback: false, claude: \
             2 arguments }"
        );
    }

    #[test]
    fn cli_commands_parse_and_invalid_forms_exit_usage() {
        let parse = |args: &[&str]| Cli::try_parse_from(["tug"].iter().chain(args));
        let taken: [&[&str]; 68] = [
            &["login"],
            &["login", "--name", "work", "--json"],
            &["login", "--oauth"],
            &["login", "--oauth", "--name", "work"],
            &["import", "claude-code"],
            &[
                "import",
                "claude-code",
                "--from",
                "~/creds.json",
                "--name",
                "work",
            ],
            &["import", "claude-code", "--json"],
            &["status", "--color", "never", "--json"],
            &["accounts"],
            &["accounts", "-v"],
            &["accounts", "list", "--json"],
            &["accounts", "rename", "work", "main", "--org", "Acme"],
            &["accounts", "priority", "work", "-6"],
            &["accounts", "priority", "work", "--first", "--org", "o-ac"],
            &["switch"],
            &["switch", "ada@example.com", "--org", "Acme", "--json"],
            &["threshold", "unified7d=90", "default=95"],
            &["sessions", "--account", "work"],
            &["env", "--mitm", "--no-mitm"],
            &["env", "--codex", "--no-mitm"],
            &["claude", "--", "--help"],
            &["codex", "--", "--help"],
            &["login", "--codex", "--no-browser"],
            &["import", "codex", "--from", "auth.json"],
            &["quota", "--json"],
            &["probe", "now"],
            &["warmup"],
            &["warmup", "now", "--json"],
            &["warmup", "reset", "09:00", "--timezone", "UTC"],
            &["warmup", "rolling", "09:00"],
            &["resets", "--json"],
            &["resets", "read", "work"],
            &["resets", "redeem", "work", "grant-1", "--force"],
            &["advice", "--json"],
            &["advice", "decline", "."],
            &["pin", ".", "--", "-work"],
            &["hook", "stop"],
            &["hook", "install"],
            &["hook", "install", "--all", "--force"],
            &["hook", "uninstall", "--codex"],
            &["hook", "print", "--stop"],
            &["distribute"],
            &["distribute", "adaptive", "--json"],
            &["events", "--follow", "--after", "r:1", "--json"],
            &["config", "path"],
            &["config", "show", "--json"],
            &["config", "check", "--json"],
            &["config", "schema"],
            &["doctor", "--json"],
            &["service", "print", "--platform", "macos"],
            &["service", "status"],
            &["alias", "--all", "--shell", "zsh"],
            &["completions", "zsh"],
            &["rules", "add", "r1", "--match", "fable", "--color", "cyan"],
            &["reload", "--json"],
            &["callback"],
            &["callback", "--json"],
            &["callback", "status", "--json"],
            &["callback", "login", "--no-browser", "--force", "--json"],
            &["callback", "sync", "--json"],
            &["callback", "logout", "--json"],
            &["api", "/v1/models", "--json"],
            &["mcp"],
            &["mcp", "--scope", "full"],
            &["skill"],
            &["skill", "--install", "--all"],
            &["skill", "--uninstall", "--codex"],
            &["version"],
        ];
        for args in taken {
            assert!(parse(args).is_ok(), "{args:?}");
        }
        let refused: [&[&str]; 15] = [
            // `tug run` was replaced by `tug claude` and `tug codex`.
            &["run"],
            // `--json` is the import's input, so it takes no path as well.
            &["import", "claude-code", "--from", "creds.json", "--json"],
            &["import"],
            &["import", "unknown-tool"],
            &["login", "work"],
            &["accounts", "priority", "work"],
            &["accounts", "priority", "work", "3", "--first"],
            &["accounts", "-v", "rename", "work", "main"],
            &["accounts", "rename", "work"],
            &["switch", "--org", "Acme"],
            &["sessions", "--org", "Acme"],
            &["status", "--color", "sometimes"],
            &["usage", "--limit", "0"],
            &["sessions", "timeline", "abc", "--limit", "0"],
            &["mcp", "--scope", "admin"],
        ];
        for args in refused {
            assert_eq!(parse(args).unwrap_err().exit_code(), 2, "{args:?}");
        }
        // `--oauth` asks for what `tug login` does with no flag.
        let login = |args: &[&str]| {
            let Command::Login(login) = parse(args).unwrap().into_command() else {
                panic!("{args:?} parsed as another command");
            };
            LoginArgs {
                oauth: false,
                ..login
            }
        };
        assert_eq!(login(&["login", "--oauth"]), login(&["login"]));
        let priority = parse(&["accounts", "priority", "work", "-6"]).unwrap();
        let Command::Accounts(AccountsArgs {
            action: Some(AccountsAction::Priority(priority)),
            ..
        }) = priority.into_command()
        else {
            panic!("expected a priority");
        };
        assert_eq!(priority.priority, Some(-6));
    }

    #[test]
    fn the_usage_of_priority_names_the_account_first_as_the_command_takes_it() {
        // Clap writes a group after the plain words, which put the number
        // first, and a person who followed the line was told that the account's
        // name is no number.
        let usage = "Usage: tug accounts priority [OPTIONS] <ACCOUNT> <PRIORITY|--first|--last>";
        let help = Cli::try_parse_from(["tug", "accounts", "priority", "--help"]).unwrap_err();
        assert!(help.to_string().contains(usage), "{help}");
        let wrong = Cli::try_parse_from(["tug", "accounts", "priority", "work"]).unwrap_err();
        assert_eq!(wrong.exit_code(), 2);
        assert!(wrong.to_string().contains(usage), "{wrong}");
        // The order the line gives is the order the command takes.
        let taken = Cli::try_parse_from(["tug", "accounts", "priority", "work", "3"]).unwrap();
        let Command::Accounts(AccountsArgs {
            action: Some(AccountsAction::Priority(priority)),
            ..
        }) = taken.into_command()
        else {
            panic!("expected a priority");
        };
        assert_eq!(
            (priority.named.account.as_str(), priority.priority),
            ("work", Some(3))
        );
    }

    #[test]
    fn serve_takes_no_argument_and_run_has_its_own_help() {
        let serve = Cli::try_parse_from(["tug", "serve"]).unwrap();
        assert_eq!(serve.into_command(), Command::Serve(ServeArgs::default()));
        assert_eq!(
            Cli::try_parse_from(["tug", "serve", "x"])
                .unwrap_err()
                .exit_code(),
            2
        );
        let help = parsed(&["--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(help.to_string().contains("[-- [CLAUDE_ARGS]...]"));
    }
}
