//! `tug env`: shell lines on standard output that point Claude Code at the
//! proxy, and comments on standard error, so that `eval "$(tug env)"` is safe.
//! The mode is the flag's, else the server's default. With the server down, the
//! address, the certificate and the hold come from the config file and the
//! state folder.
//!
//! The address carries no launch token, so a session started from such a shell
//! has no launch. No line sets `ANTHROPIC_API_KEY`, which would drop Claude
//! Code out of subscription mode. The command never makes the certificate
//! chain: in Tug only the server writes it.

use std::ffi::OsStr;
use std::fmt::{self, Display};
use std::net::SocketAddr;
use std::path::PathBuf;

use tug_client::{Client, Error as ClientError};
use tug_protocol::{
    AccountChoiceKind, Client as Program, ClientMode, LaunchRule, NewLaunch, RuleAccountsSpec,
    RuleEndSpec, RuleWhenSpec, Secret, ServerState, Text, Timestamp,
};

use crate::account;
use crate::cli::EnvArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{self, Day, millis};
use crate::out::{Line, Shown};
use crate::run::{self, PinListError, env::no_proxy};
use crate::server;
use crate::settings;

/// The variables that send traffic through a proxy, in the order MITM mode sets
/// them.
const PROXY: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"];
/// The variables a base-URL shell takes back out when they point at this proxy.
const SHELL_PROXY: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];
/// The names of this machine a proxy variable may use for the proxy.
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
/// What a held request's client waits beyond the hold.
const HOLD_MARGIN_MS: u64 = 60_000;
/// The certificate's file in the state folder, as the server writes it.
const CERTIFICATE: [&str; 2] = ["ca", "ca.pem"];

/// How a client reaches the proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Mitm,
    BaseUrl,
}

/// What the lines are made of, from the server or from the file.
#[derive(Debug)]
struct Proxy {
    address: SocketAddr,
    certificate: PathBuf,
    hold_seconds: u64,
    default_mode: Mode,
    /// From when a restart makes a new certificate chain, when the server
    /// said.
    renews_from: Option<Timestamp>,
    running: bool,
}

/// What `tug env` resolved from `--account`/`--prefer`/`--profile`/`TC_ACCT`.
struct PinOutcome {
    token: Option<Secret>,
    unset_tc_acct: bool,
    warnings: Vec<Line>,
}

/// `tug env` with `args`, in `context`.
pub(crate) async fn run(args: &EnvArgs, context: &mut Context) -> Result<Exit, Error> {
    if args.mitm && args.no_mitm {
        return Err(Error::BothModes);
    }
    if !args.account.is_empty() && !args.prefer.is_empty() {
        return Err(Failure::ConflictingAccountFlags.into());
    }
    let client = server::client(context)?;
    let proxy = match client.server().await {
        Ok(server) => from_server(&server)?,
        Err(ClientError::NotRunning) => from_file(context).await?,
        Err(error) => return Err(error.into()),
    };
    let mode = match (args.mitm, args.no_mitm) {
        (true, _) => Mode::Mitm,
        (_, true) => Mode::BaseUrl,
        (false, false) => proxy.default_mode,
    };
    let pin = resolve_env_pin(&client, args, &proxy, mode, context).await?;
    // Every line is checked before the first is written, so a refusal
    // leaves standard output empty.
    let lines = lines(mode, args.codex, &proxy, &pin, context)?;
    for line in &lines {
        context.print(line);
    }
    for comment in comments(mode, &proxy, millis(context.now())) {
        context.say(&comment);
    }
    for warning in &pin.warnings {
        context.say(warning);
    }
    Ok(Exit::SUCCESS)
}

async fn resolve_env_pin(
    client: &Client,
    args: &EnvArgs,
    proxy: &Proxy,
    mode: Mode,
    context: &Context,
) -> Result<PinOutcome, Error> {
    let explicit = !args.account.is_empty() || !args.prefer.is_empty() || args.profile.is_some();
    let tc_acct = if args.account.is_empty() && args.prefer.is_empty() {
        context
            .var("TC_ACCT")
            .and_then(|v| v.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    if !explicit && tc_acct.is_none() {
        return Ok(PinOutcome {
            token: None,
            unset_tc_acct: false,
            warnings: Vec::new(),
        });
    }
    if !proxy.running {
        if explicit {
            return Err(ClientError::NotRunning.into());
        }
        return Ok(PinOutcome {
            token: None,
            unset_tc_acct: true,
            warnings: vec![Line::of(
                "# warning: the server is not running, so TC_ACCT could not be applied",
            )],
        });
    }
    let mut warnings = Vec::new();
    let rule = resolve_env_rule(client, args, tc_acct, &mut warnings).await?;
    if args.profile.is_none() && rule.is_none() {
        return Ok(PinOutcome {
            token: None,
            unset_tc_acct: true,
            warnings,
        });
    }
    let new = NewLaunch {
        client: if args.codex {
            Program::Codex
        } else {
            Program::ClaudeCode
        },
        cwd: context.cwd().to_string_lossy().into_owned(),
        // `tug env` prints exports and exits immediately; `pid = 0` marks a
        // detached launch so background upkeep does not reap the shell's launch
        // rule after 30 seconds.
        pid: 0,
        mode: match mode {
            Mode::Mitm => ClientMode::Mitm,
            Mode::BaseUrl => ClientMode::BaseUrl,
        },
        claude_config_dir: context
            .var("CLAUDE_CONFIG_DIR")
            .filter(|dir| !dir.is_empty())
            .map(|dir| dir.to_string_lossy().into_owned()),
        profile: args.profile.clone(),
        rule,
    };
    let launch = client.register_launch(&new).await?;
    Ok(PinOutcome {
        token: Some(launch.token),
        unset_tc_acct: true,
        warnings,
    })
}

async fn resolve_env_rule(
    client: &Client,
    args: &EnvArgs,
    tc_acct: Option<&str>,
    warnings: &mut Vec<Line>,
) -> Result<Option<LaunchRule>, Error> {
    if args.account.is_empty() && args.prefer.is_empty() && tc_acct.is_none() {
        return Ok(None);
    }
    let list = client.accounts().await?;
    let org = args.org.as_deref();
    let spec = if !args.account.is_empty() {
        let mut ids = Vec::with_capacity(args.account.len());
        for query in &args.account {
            ids.push(account::resolve(&list.accounts, query, org)?.id);
        }
        RuleAccountsSpec {
            kind: AccountChoiceKind::Only,
            accounts: ids,
        }
    } else if !args.prefer.is_empty() {
        let mut ids = Vec::with_capacity(args.prefer.len());
        for query in &args.prefer {
            ids.push(account::resolve(&list.accounts, query, org)?.id);
        }
        RuleAccountsSpec {
            kind: AccountChoiceKind::Prefer,
            accounts: ids,
        }
    } else if let Some(raw) = tc_acct {
        match run::resolve_pin_list(&list.accounts, raw, org) {
            Ok(ids) => RuleAccountsSpec {
                kind: AccountChoiceKind::Only,
                accounts: ids,
            },
            Err(PinListError::Unknown { preview, len }) => {
                warnings.push(
                    Line::of("# warning: TC_ACCT (starts with \"")
                        .text(&preview)
                        .word("\", ")
                        .shown(len)
                        .word(" chars) matches no account; leaving shell unpinned"),
                );
                return Ok(None);
            }
            Err(PinListError::Ambiguous {
                preview,
                len,
                count,
            }) => {
                warnings.push(
                    Line::of("# warning: TC_ACCT (starts with \"")
                        .text(&preview)
                        .word("\", ")
                        .shown(len)
                        .word(" chars) matches ")
                        .shown(count)
                        .word(" accounts; narrow with --org or use an ID, leaving shell unpinned"),
                );
                return Ok(None);
            }
            Err(PinListError::Cordoned(name)) => {
                warnings.push(
                    Line::of("# warning: TC_ACCT names cordoned account \"")
                        .text(&name)
                        .word("\"; leaving shell unpinned"),
                );
                return Ok(None);
            }
        }
    } else {
        return Ok(None);
    };
    Ok(Some(LaunchRule {
        when: RuleWhenSpec::default(),
        accounts: Some(spec),
        model: None,
        reserve: None,
        on_unavailable: None,
        // `tug env` exits immediately after printing; keep the launch rule
        // alive until cleared or idle-pruned so the shell can run sessions.
        ends: RuleEndSpec::Cleared,
    }))
}

fn from_server(server: &ServerState) -> Result<Proxy, Error> {
    let proxy = &server.proxy;
    let default_mode = match proxy.default_client_mode {
        ClientMode::Mitm => Mode::Mitm,
        ClientMode::BaseUrl => Mode::BaseUrl,
        ClientMode::Unknown | _ => return Err(Error::Mode),
    };
    Ok(Proxy {
        address: server::connect_address(proxy.address),
        certificate: PathBuf::from(&proxy.authority_certificate),
        hold_seconds: proxy.hold_seconds,
        default_mode,
        renews_from: Some(proxy.authority_renews_from),
        running: true,
    })
}

async fn from_file(context: &Context) -> Result<Proxy, Error> {
    let file = settings::read_file(context).await?;
    let config = file.config();
    let address = server::connect_address(config.proxy().listen());
    if address.port() == 0 {
        return Err(Failure::PortUnknown.into());
    }
    let certificate = CERTIFICATE
        .iter()
        .fold(server::state_dir(context)?, |path, part| path.join(part));
    Ok(Proxy {
        address,
        certificate,
        hold_seconds: config.pool().hold().as_secs(),
        default_mode: match config.proxy().client_mode() {
            tug_config::ClientMode::Mitm => Mode::Mitm,
            tug_config::ClientMode::BaseUrl => Mode::BaseUrl,
        },
        renews_from: None,
        running: false,
    })
}

/// The shell lines of `mode`, in order.
fn lines(
    mode: Mode,
    codex: bool,
    proxy: &Proxy,
    pin: &PinOutcome,
    context: &Context,
) -> Result<Vec<Line>, Error> {
    let token = validate_token(pin.token.as_ref())?;
    let inherited = ["NO_PROXY", "no_proxy"].map(|name| context.vars().get(OsStr::new(name)));
    let (merged, all_hosts) = no_proxy(&inherited);
    let mut lines = match mode {
        Mode::Mitm => mitm_lines(codex, proxy, token.as_ref(), &merged)?,
        Mode::BaseUrl => base_url_lines(codex, proxy, token.as_ref(), &merged, all_hosts, context)?,
    };
    if pin.unset_tc_acct {
        lines.push(Line::of("unset TC_ACCT"));
    }
    if proxy.hold_seconds > 0 {
        let millis = proxy
            .hold_seconds
            .saturating_mul(1_000)
            .saturating_add(HOLD_MARGIN_MS);
        lines.push(Line::of("export API_TIMEOUT_MS=").shown(millis));
    }
    Ok(lines)
}

fn validate_token(secret: Option<&tug_protocol::Secret>) -> Result<Option<Text>, Error> {
    let Some(secret) = secret else {
        return Ok(None);
    };
    let raw = secret.expose();
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._~".contains(c);
    if raw.is_empty() || !raw.chars().all(plain) {
        return Err(Failure::Token.into());
    }
    Ok(Some(Text::new(raw)))
}

fn mitm_lines(
    codex: bool,
    proxy: &Proxy,
    token: Option<&Text>,
    merged: &str,
) -> Result<Vec<Line>, Error> {
    let mitm_url = || match token {
        Some(t) => Line::of("http://tug:")
            .text(t)
            .word("@")
            .shown(proxy.address),
        None => Line::of("http://").shown(proxy.address),
    };
    let mut lines = Vec::new();
    for name in PROXY {
        lines.push(Line::of("export ").word(name).word("=").then(mitm_url()));
    }
    // `*` would send every host around the proxy, and is dropped.
    let merged = Quoted::new(merged).ok_or(Failure::NoProxy)?;
    lines.push(Line::of("export NO_PROXY=").shown(merged.clone()));
    lines.push(Line::of("export no_proxy=").shown(merged));
    let certificate =
        Quoted::new(&proxy.certificate.to_string_lossy()).ok_or(Failure::CertificatePath)?;
    if proxy.certificate.exists() {
        if codex {
            let bundle_path = crate::run::env::ca_bundle_path(&proxy.certificate.to_string_lossy());
            let bundle = Quoted::new(&bundle_path).ok_or(Failure::CertificatePath)?;
            lines.push(Line::of("export SSL_CERT_FILE=").shown(bundle.clone()));
            lines.push(Line::of("export CODEX_CA_CERTIFICATE=").shown(bundle));
        }
        lines.push(Line::of("export NODE_EXTRA_CA_CERTS=").shown(certificate));
    }
    if codex {
        lines.push(Line::of("unset OPENAI_BASE_URL"));
        lines.push(Line::of("unset CHATGPT_BASE_URL"));
    } else {
        lines.push(Line::of("unset ANTHROPIC_BASE_URL"));
    }
    Ok(lines)
}

fn base_url_lines(
    codex: bool,
    proxy: &Proxy,
    token: Option<&Text>,
    merged: &str,
    all_hosts: bool,
    context: &Context,
) -> Result<Vec<Line>, Error> {
    let base_url = || match token {
        Some(t) => Line::of("http://")
            .shown(proxy.address)
            .word("/tug-launch/")
            .text(t),
        None => Line::of("http://").shown(proxy.address),
    };
    let mut lines = Vec::new();
    if codex {
        let prefix = tug_providers::CODEX_PREFIX;
        lines.push(
            Line::of("export OPENAI_BASE_URL=")
                .then(base_url())
                .word(prefix),
        );
        lines.push(
            Line::of("export CHATGPT_BASE_URL=")
                .then(base_url())
                .word(prefix),
        );
    } else {
        lines.push(Line::of("export ANTHROPIC_BASE_URL=").then(base_url()));
    }
    // As `tug claude` gives a base-URL launch: the loopback names first,
    // so no proxy of the shell's sees the requests, and a `*` kept,
    // which sends nothing around a proxy on this machine.
    let merged = if all_hosts {
        format!("{merged},*")
    } else {
        merged.to_owned()
    };
    let merged = Quoted::new(&merged).ok_or(Failure::NoProxy)?;
    lines.push(Line::of("export NO_PROXY=").shown(merged.clone()));
    lines.push(Line::of("export no_proxy=").shown(merged));
    // `clearSelfProxyEnvLines`.
    for name in SHELL_PROXY {
        let value = context.var(name).map(OsStr::to_string_lossy);
        if value.is_some_and(|value| points_at(&value, proxy.address.port())) {
            lines.push(Line::of("unset ").word(name));
        }
    }
    Ok(lines)
}

/// Why `tug env` printed nothing for the shell, with what each prints and
/// its exit.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The certificate's path holds a character a terminal acts on.
    CertificatePath,
    /// The environment's `NO_PROXY` holds a character a terminal acts on.
    NoProxy,
    /// With the server down, the config lets the system choose the proxy's
    /// port.
    PortUnknown,
    /// Both `--account` and `--prefer` were passed.
    ConflictingAccountFlags,
    /// The server's launch token cannot be placed in a URL.
    Token,
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Env(failure)
    }
}

impl Failure {
    /// The code the command exits with: 3 when the address is known only
    /// while the server runs.
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::ConflictingAccountFlags => Exit::USAGE,
            Failure::PortUnknown => Exit::NOT_RUNNING,
            Failure::CertificatePath | Failure::NoProxy | Failure::Token => Exit::FAILURE,
        }
    }

    /// What the command prints to standard error.
    pub(crate) fn lines(&self) -> Vec<Line> {
        let line = match self {
            Failure::CertificatePath => Line::of(
                "tug env: the certificate's path holds a control character and cannot be printed \
                 for a shell",
            ),
            Failure::NoProxy => Line::of(
                "tug env: NO_PROXY holds a control character and cannot be printed for a shell",
            ),
            Failure::PortUnknown => Line::of(
                "tug env: the config lets the system choose the proxy's port, so its address is \
                 known only while the server runs",
            ),
            Failure::ConflictingAccountFlags => {
                Line::of("tug env: choose either --account or --prefer, not both")
            }
            Failure::Token => Line::of(
                "tug env: the server's launch token cannot be put in an address; tug and the \
                 server may be different versions",
            ),
        };
        vec![line]
    }
}

/// The comments on standard error.
fn comments(mode: Mode, proxy: &Proxy, now: i64) -> Vec<Line> {
    let word = |mode| match mode {
        Mode::Mitm => "MITM",
        Mode::BaseUrl => "base-URL",
    };
    let mut comments = vec![
        Line::of("# tug env: ")
            .word(word(mode))
            .word(" mode, proxy ")
            .shown(proxy.address),
        Line::of("# apply to this shell: eval \"$(tug env ")
            .word(if mode == Mode::Mitm {
                "--mitm"
            } else {
                "--no-mitm"
            })
            .word(")\""),
        Line::of("# the default mode is ")
            .word(word(proxy.default_mode))
            .word(" (proxy.default_client_mode)"),
    ];
    if let Some(renews_from) = proxy
        .renews_from
        .filter(|renews_from| format::renews_soon(*renews_from, now))
    {
        comments.push(
            Line::of("# note: a restart from ")
                .shown(Day(renews_from))
                .word(" makes a new certificate chain, and clients started before it must be started again"),
        );
    }
    if !proxy.running {
        comments.push(Line::of(
            "# note: the server is not running; start it with: tug serve",
        ));
    }
    comments
}

/// Whether the proxy variable's `value` is an address on this machine at
/// `port`. A value that is not an address with a scheme points nowhere.
fn points_at(value: &str, port: u16) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, given) = match host_port.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, after)) => (host, after.strip_prefix(':')),
            None => return false,
        },
        None => match host_port.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host_port, None),
        },
    };
    let default = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let port_given = match given {
        Some(given) => given.parse().ok(),
        None => Some(default),
    };
    let local = LOOPBACK.iter().any(|name| host.eq_ignore_ascii_case(name));
    local && port_given == Some(port)
}

/// A value in single quotes for a shell, with a single quote inside written as
/// `'"'"'`. A value with a character a terminal acts on cannot be one, so no
/// such character reaches the shell's output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Quoted(String);

impl Quoted {
    fn new(value: &str) -> Option<Quoted> {
        // A character that `Text` turns into a space is a control, format or
        // private-use character, or white space other than the space.
        let printable = |c: char| c == ' ' || !Text::new(c.encode_utf8(&mut [0; 4])).is_empty();
        value
            .chars()
            .all(printable)
            .then(|| Quoted(format!("'{}'", value.replace('\'', "'\"'\"'"))))
    }
}

impl Display for Quoted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Shown for Quoted {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_variable_points_at_this_proxy_only_on_this_machine_and_its_port() {
        // Only proxy URLs targeting loopback on this proxy's port are unset.
        let cases = [
            ("http://127.0.0.1:3457", true),
            ("http://localhost:3457/", true),
            ("http://LOCALHOST:3457", true),
            ("http://[::1]:3457", true),
            ("http://tug:5e1f@127.0.0.1:3457", true),
            ("http://127.0.0.1:9999", false),
            ("http://proxy.corp.example:3457", false),
            ("http://127.0.0.1", false),
            ("127.0.0.1:3457", false),
            ("", false),
        ];
        for (value, points) in cases {
            assert_eq!(points_at(value, 3457), points, "{value}");
        }
        assert!(points_at("http://127.0.0.1", 80));
        assert!(points_at("https://localhost", 443));
    }

    #[test]
    fn a_quoted_value_keeps_spaces_and_quotes_and_refuses_what_a_terminal_acts_on() {
        assert_eq!(
            Quoted::new("/home/o'brien/a b/ca.pem").map(|quoted| quoted.0),
            Some("'/home/o'\"'\"'brien/a b/ca.pem'".to_owned())
        );
        for odd in ["a\u{1b}[2Jb", "a\nb", "a\tb", "a\u{9b}b", "a\u{202e}b"] {
            assert_eq!(Quoted::new(odd), None, "{odd:?}");
        }
    }
}
