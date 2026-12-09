//! `tug import`: imports stored OAuth logins from Claude Code or Codex CLI
//! into the running server.
//!
//! Credentials are read in the CLI process as the invoking user only after
//! verifying that `tug serve` is reachable, avoiding unnecessary Keychain
//! prompts when offline. Stored login formats and macOS Keychain queries live
//! in `tug-providers`. Keychain lookups invoke `/usr/bin/security` directly
//! (ignoring `PATH`) unless config explicitly enables `testing = true` with
//! `test.keychain_binary`. Lookup stdout is bounded to 128 KiB raw (allowing
//! hex-encoded non-ASCII secrets up to 64 KiB decoded JSON) with stderr
//! discarded. Lookups have no timeout because the Keychain may prompt
//! interactively, and always stop when the command exits. The Keychain service
//! name and default credential path stay fixed regardless of
//! `CLAUDE_CONFIG_DIR`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tug_domain::Time;
use tug_protocol::{
    NewCredential, NewIdentity, NewSignIn, Provider, Secret, SignIn, SignInMethod, SignInState,
    Text, Timestamp,
};
use tug_providers::{
    CODEX_CONFIG_DIR, CODEX_STORED_LOGIN_FILE, CONFIG_IN_HOME, Error as ProviderError,
    KEYCHAIN_SERVICE, RENEW_AHEAD, STORED_LOGIN_FILE, StoredLogin, keychain_lookups,
    read_codex_stored_login, read_stored_login,
};

use crate::account;
use crate::cli::{ClaudeCodeArgs, CodexImportArgs, ImportArgs, ImportFrom};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{Span, millis};
use crate::login;
use crate::out::Line;
use crate::server;

/// The program that reads the Keychain on macOS, fixed so `PATH` cannot
/// hijack it.
const SECURITY: &str = "/usr/bin/security";
/// The most of a stored login that is read, from a file, from standard
/// input or after decoding a Keychain item, as much as the API takes in
/// one body. A login is a few hundred bytes.
const READ_AT_MOST: u64 = 64 * 1024;
/// The most raw output read from `security find-generic-password -w`:
/// macOS hex-encodes secrets containing non-ASCII bytes, doubling byte
/// length.
const KEYCHAIN_READ_AT_MOST: u64 = 128 * 1024;
/// The shell that runs a lookup under [`GUARD`].
const SHELL: &str = "/bin/sh";
/// The script a lookup runs under, with `security` and its arguments as its
/// own: `security` runs in the background, with no input, and a second job
/// waits for the end of the script's standard input, a pipe this process holds
/// and never writes, and then ends `security`. That pipe ends when this process
/// ends, also by a signal no handler sees, and when it gives up a lookup that
/// prints too much, so `security` never outlives the command. A process cannot
/// ask the system to end its child at its own death on macOS, and a child that
/// waits on a Keychain dialog writes nothing that would fail. The script uses
/// the shell's own commands alone, and its exit is `security`'s.
const GUARD: &str = "exec 3<&0 0</dev/null
\"$@\" 3<&- &
lookup=$!
{ read -r line <&3; kill \"$lookup\"; } >/dev/null 2>&1 &
guard=$!
wait \"$lookup\"
ended=$?
kill \"$guard\" 2>/dev/null
wait \"$guard\" 2>/dev/null
exit \"$ended\"
";
/// The command to run again after a failure.
const COMMAND: &str = "tug import claude-code";
/// The command to run again after a Codex import failure.
const CODEX_COMMAND: &str = "tug import codex";
/// Default fallback access-token TTL for imported Codex tokens (1 hour).
const CODEX_DEFAULT_TTL_MS: i64 = 3_600_000;

/// `tug import` with `args`, in `context`.
pub(crate) async fn run(args: &ImportArgs, context: &mut Context) -> Result<Exit, Error> {
    match &args.from {
        ImportFrom::ClaudeCode(claude) => run_claude_code(claude, context).await,
        ImportFrom::Codex(codex) => run_codex(codex, context).await,
    }
}

async fn run_claude_code(args: &ClaudeCodeArgs, context: &mut Context) -> Result<Exit, Error> {
    if let Some(name) = &args.name {
        account::new_name(name)?;
    }
    let client = server::client(context)?;
    // Whether the server runs, before any login is read.
    client.server().await?;
    let (wire_routing, used_routing) = login::prepare_routing(
        args.routing.as_deref(),
        args.no_check,
        args.name.as_deref(),
        Provider::Anthropic,
        &client,
        context,
    )
    .await?;
    let now = Time::from_millis(millis(context.now()));
    let stored = if args.json {
        from_input(context, now).await?
    } else {
        from_store(args.from.clone(), context, now).await?
    };
    let new = NewSignIn {
        provider: None,
        name: args.name.clone(),
        method: SignInMethod::Credential {
            credential: credential(&stored).map_err(Error::Import)?,
            identity: None,
        },
        routing: wire_routing,
    };
    let started = login::start(&client, &new, COMMAND).await?;
    let sign_in = login::follow(&client, started.sign_in, COMMAND, context).await?;
    login::report_signed_in(&sign_in, true, args.name.as_deref(), context);
    login::note_unused_routing(&sign_in, used_routing, args.routing.is_some(), context);
    for line in shared(&sign_in, millis(context.now())) {
        context.print(&line);
    }
    Ok(Exit::SUCCESS)
}

async fn run_codex(args: &CodexImportArgs, context: &mut Context) -> Result<Exit, Error> {
    if let Some(name) = &args.name {
        account::new_name(name)?;
    }
    let client = server::client(context)?;
    client.server().await?;
    let (wire_routing, used_routing) = login::prepare_routing(
        args.routing.as_deref(),
        args.no_check,
        args.name.as_deref(),
        Provider::Codex,
        &client,
        context,
    )
    .await?;
    let home = context
        .var("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let from = args.from.clone();
    let now_ms = millis(context.now());
    let (cred, identity) = tokio::task::spawn_blocking(move || read_codex_from(from, home, now_ms))
        .await
        .map_err(|_| Error::Stopped)?
        .map_err(Error::Import)?;
    let new = NewSignIn {
        provider: Some(Provider::Codex),
        name: args.name.clone(),
        method: SignInMethod::Credential {
            credential: cred,
            identity: Some(Box::new(identity)),
        },
        routing: wire_routing,
    };
    let started = login::start(&client, &new, CODEX_COMMAND).await?;
    let sign_in = login::follow(&client, started.sign_in, CODEX_COMMAND, context).await?;
    if args.json {
        context.print_json(&sign_in)?;
    } else {
        login::report_signed_in(&sign_in, true, args.name.as_deref(), context);
        login::note_unused_routing(&sign_in, used_routing, args.routing.is_some(), context);
    }
    Ok(Exit::SUCCESS)
}

fn read_codex_from(
    from: Option<PathBuf>,
    home: Option<PathBuf>,
    now_ms: i64,
) -> Result<(NewCredential, NewIdentity), Refusal> {
    let path = match from {
        Some(path) => expand(&path, home.as_deref())?,
        None => home
            .ok_or(Refusal::NoHome)?
            .join(CODEX_CONFIG_DIR)
            .join(CODEX_STORED_LOGIN_FILE),
    };
    let shown = Text::new(&path.display().to_string());
    let document = read_file(&path).map_err(|error| Refusal::CannotRead {
        path: shown.clone(),
        why: Text::new(&error.to_string()),
    })?;
    let stored = match read_codex_stored_login(&document) {
        Ok(Some(login)) => login,
        Ok(None) => return Err(Refusal::NoCodexToken),
        Err(ProviderError::NotJson) => {
            return Err(Refusal::CannotRead {
                path: shown,
                why: Text::new("it is not JSON"),
            });
        }
        Err(_) => return Err(Refusal::Unusable),
    };
    let expires_at = Timestamp::from_unix_millis(now_ms.saturating_add(CODEX_DEFAULT_TTL_MS))
        .map_err(|_| Refusal::OutOfRange)?;
    let profile = stored.profile();
    let cred = NewCredential {
        access_token: Secret::new(stored.access().expose()),
        refresh_token: stored.refresh().map(|r| Secret::new(r.expose())),
        expires_at,
        refresh_expires_at: None,
    };
    let identity = NewIdentity {
        email: profile.email().map(|e| e.as_str().to_owned()),
        account_uuid: None,
        org_uuid: None,
        org_name: None,
        codex_account_id: profile
            .identity()
            .codex_account_id()
            .map(|id| id.as_str().to_owned()),
        codex_user_id: profile
            .identity()
            .codex_user_id()
            .map(|id| id.as_str().to_owned()),
        codex_plan_type: profile
            .plan()
            .codex_plan_type()
            .map(|p| p.as_str().to_owned()),
    };
    Ok((cred, identity))
}

/// Notice printed when an import had to renew an expired refresh token,
/// signing Claude Code out regardless of whether the sign-in finished cleanly.
pub(crate) fn signed_out() -> [Line; 2] {
    [
        Line::of(
            "The login had expired, and Tug renewed it to read the account. Claude Code is \
             signed out now.",
        ),
        Line::of("Sign Claude Code in again: claude /login"),
    ]
}

/// What the import did to Claude Code's own login, after the account's line.
/// A renewal retires the refresh token that was sent, so whichever of the two
/// renews first signs the other out. The lines promise no more than that.
fn shared(sign_in: &SignIn, now: i64) -> Vec<Line> {
    if sign_in.renewed {
        return signed_out().into();
    }
    let renews_in = if let SignInState::SignedIn { account, .. } = &sign_in.state {
        account
            .login
            .as_ref()
            .map(|login| login.expires_at.unix_millis() - renewed_ahead() - now)
    } else {
        None
    };
    let when = match renews_in {
        Some(left) if left > 0 => Line::of("Tug renews it in about ")
            .shown(Span(left))
            .word(". "),
        Some(_) => Line::of("Tug renews it before the next request it serves. "),
        None => Line::new(),
    };
    vec![
        Line::of(
            "Tug and Claude Code now share this login. The first of them to renew it signs the \
             other out.",
        ),
        when.word("To stop sharing, sign one of them in again: tug login, or claude /login"),
    ]
}

/// How long before its access token expires the server renews a login, in
/// milliseconds: the providers crate's margin, which the core renews by.
fn renewed_ahead() -> i64 {
    i64::try_from(RENEW_AHEAD.as_millis()).unwrap_or(i64::MAX)
}

/// The tokens of `stored`, as `POST /v1/logins` takes them.
fn credential(stored: &StoredLogin) -> Result<NewCredential, Refusal> {
    let moment = |time: Time| Timestamp::from_unix_millis(time.as_millis());
    Ok(NewCredential {
        access_token: Secret::new(stored.access().expose()),
        refresh_token: stored
            .refresh()
            .map(|refresh| Secret::new(refresh.expose())),
        expires_at: moment(stored.expires_at()).map_err(|_| Refusal::OutOfRange)?,
        refresh_expires_at: stored
            .refresh_expires_at()
            .map(moment)
            .transpose()
            .map_err(|_| Refusal::OutOfRange)?,
    })
}

/// Reads a stored login JSON document from standard input (`--json`), capped
/// at 64 KiB.
///
/// Accepting the payload on stdin keeps credentials out of process argument
/// lists visible in `ps`. Error messages never echo raw input.
async fn from_input(context: &mut Context, now: Time) -> Result<StoredLogin, Error> {
    let input = context.take_input();
    let read = tokio::task::spawn_blocking(move || read_at_most(input))
        .await
        .map_err(|_| Error::Stopped)?;
    let document = read.map_err(|error| {
        Error::Import(if error.kind() == io::ErrorKind::FileTooLarge {
            Refusal::InputTooLong
        } else {
            Refusal::Input(Text::new(&error.to_string()))
        })
    })?;
    let refused = match read_stored_login(&document, now) {
        Ok(Some(stored)) => return Ok(stored),
        Ok(None) => Refusal::NoAccessToken,
        Err(ProviderError::NotJson) => Refusal::InputNotJson,
        Err(_) => Refusal::Unusable,
    };
    Err(Error::Import(refused))
}

/// The Keychain binary for macOS lookups: strictly [`SECURITY`] (ignoring
/// `PATH`), unless the config file sets `testing = true` and
/// `test.keychain_binary`. Falls back to [`SECURITY`] if the config file
/// cannot be read or fails validation.
async fn keychain_binary(context: &Context) -> PathBuf {
    crate::settings::read_file(context)
        .await
        .ok()
        .and_then(|file| {
            file.config()
                .testing()
                .and_then(tug_config::TestConfig::keychain_binary)
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from(SECURITY))
}

/// The login Claude Code keeps, or the one in the file `--from` names: the
/// home folder, the login name and the Keychain binary from the context
/// and config, and the reading on a thread that may block, as a Keychain
/// lookup can wait on a dialog.
async fn from_store(
    from: Option<PathBuf>,
    context: &Context,
    now: Time,
) -> Result<StoredLogin, Error> {
    let home = context
        .var("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    // `USER`, else `LOGNAME`. With neither, the lookup by the service alone
    // runs.
    let user = ["USER", "LOGNAME"]
        .into_iter()
        .filter_map(|name| context.var(name))
        .find(|user| !user.is_empty())
        .map(|user| user.to_string_lossy().into_owned());
    let security = keychain_binary(context).await;
    let vars = context.vars().clone();
    let place = Place {
        from,
        platform: Platform::this(),
        home,
    };
    tokio::task::spawn_blocking(move || {
        stored(&place, user.as_deref(), now, |arguments| {
            look_up(&security, &vars, arguments)
        })
    })
    .await
    .map_err(|_| Error::Stopped)?
    .map_err(Error::Import)
}

/// Runs `security` with `arguments` under [`GUARD`], and gives what it
/// printed when it ended well and printed [`KEYCHAIN_READ_AT_MOST`] bytes
/// at most. A lookup that prints more is ended at once and gives nothing:
/// no login is that long. Its standard error is dropped.
fn look_up(
    security: &Path,
    vars: &BTreeMap<OsString, OsString>,
    arguments: &[String],
) -> Option<Printed> {
    let mut child = Command::new(SHELL)
        .arg("-c")
        .arg(GUARD)
        .arg(SHELL)
        .arg(security)
        .args(arguments)
        .env_clear()
        .envs(vars)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let guard = child.stdin.take();
    let mut printed = Vec::new();
    let read = child.stdout.take().map(|stdout| {
        stdout
            .take(KEYCHAIN_READ_AT_MOST + 1)
            .read_to_end(&mut printed)
    });
    // Closing the guard's pipe ends a lookup still running.
    drop(guard);
    let ended = child.wait().ok()?;
    let whole = matches!(read, Some(Ok(_))) && printed.len() as u64 <= KEYCHAIN_READ_AT_MOST;
    (whole && ended.success()).then_some(Printed(printed))
}

/// What `security` printed: the stored login itself, so its `Debug` shows
/// none of it.
pub(crate) struct Printed(Vec<u8>);

impl fmt::Debug for Printed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// The system the command runs on, which decides where Claude Code keeps
/// its login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    /// macOS: the Keychain, and a file that may be a stale copy.
    Mac,
    /// Elsewhere: the file alone.
    Other,
}

impl Platform {
    fn this() -> Platform {
        if cfg!(target_os = "macos") {
            Platform::Mac
        } else {
            Platform::Other
        }
    }
}

/// Where to look: the path `--from` gave, the system, and the home folder.
#[derive(Debug)]
pub(crate) struct Place {
    pub(crate) from: Option<PathBuf>,
    pub(crate) platform: Platform,
    pub(crate) home: Option<PathBuf>,
}

/// Claude Code's login, read as `importCredentials` reads it: from the file
/// `--from` names, with a leading `~` read as the home folder, or else from
/// `~/.claude/.credentials.json`. On a Mac, and for that file alone, the
/// Keychain is asked first through `look_up`, which runs one `security` lookup,
/// and the file is read only when no item holds a token: there the file is a
/// copy from an earlier login that Claude Code never refreshes.
///
/// # Errors
///
/// A [`Refusal`] for every way no login with a token was found.
pub(crate) fn stored(
    place: &Place,
    user: Option<&str>,
    now: Time,
    look_up: impl FnMut(&[String]) -> Option<Printed>,
) -> Result<StoredLogin, Refusal> {
    let home = place.home.as_deref();
    // Claude Code's config folder in the home folder.
    let default = home.map(|home| home.join(CONFIG_IN_HOME).join(STORED_LOGIN_FILE));
    let path = match &place.from {
        Some(from) => expand(from, home)?,
        None => default.clone().ok_or(Refusal::NoHome)?,
    };
    // `isDefaultPath` and `useKeychain`.
    let keychain = place.platform == Platform::Mac && default.as_ref() == Some(&path);
    if keychain {
        match from_keychain(user, now, look_up) {
            Found::Login(login) => return Ok(login),
            Found::Unusable => return Err(Refusal::Unusable),
            Found::Nothing => {}
        }
    }
    let shown = Text::new(&path.display().to_string());
    let document = match read_file(&path) {
        Ok(document) => document,
        // Only a missing file falls through to the joined message; any other
        // failure is reported as it is.
        Err(error) if keychain && error.kind() == io::ErrorKind::NotFound => {
            return Err(Refusal::NoLogin { path: shown });
        }
        Err(error) => {
            return Err(Refusal::CannotRead {
                path: shown,
                why: Text::new(&error.to_string()),
            });
        }
    };
    match read_stored_login(&document, now) {
        Ok(Some(login)) => Ok(login),
        Ok(None) => Err(Refusal::NoToken),
        Err(ProviderError::NotJson) => Err(Refusal::CannotRead {
            path: shown,
            why: Text::new("it is not JSON"),
        }),
        Err(_) => Err(Refusal::Unusable),
    }
}

/// What the Keychain held.
enum Found {
    /// An item held a login.
    Login(StoredLogin),
    /// An item held a token that no header can carry.
    Unusable,
    /// No lookup answered with a token.
    Nothing,
}

/// The first item that holds a token, asking for the user's own item first and
/// then for the service alone. An item that is not JSON, one with no login and
/// a lookup that fails are each passed over: Claude Code has been seen to leave
/// a second item under the same service that holds no login.
fn from_keychain(
    user: Option<&str>,
    now: Time,
    mut look_up: impl FnMut(&[String]) -> Option<Printed>,
) -> Found {
    for arguments in keychain_lookups(user) {
        let Some(printed) = look_up(&arguments) else {
            continue;
        };
        match parse_keychain_item(&printed.0, now) {
            Found::Nothing => {}
            found @ (Found::Login(_) | Found::Unusable) => return found,
        }
    }
    Found::Nothing
}

/// Parses one raw Keychain item as plain JSON (up to [`READ_AT_MOST`]
/// bytes), or as hex-encoded JSON from `security find-generic-password -w`
/// when the secret holds non-ASCII bytes (decoded to at most
/// [`READ_AT_MOST`] bytes).
fn parse_keychain_item(raw: &[u8], now: Time) -> Found {
    if raw.len() as u64 <= READ_AT_MOST {
        match read_stored_login(raw, now) {
            Ok(Some(login)) => return Found::Login(login),
            Ok(None) => return Found::Nothing,
            Err(ProviderError::NotJson) => {}
            Err(_) => return Found::Unusable,
        }
    }
    let Some(decoded) = decode_keychain_hex(raw) else {
        return Found::Nothing;
    };
    match read_stored_login(&decoded, now) {
        Ok(Some(login)) => Found::Login(login),
        Ok(None) | Err(ProviderError::NotJson) => Found::Nothing,
        Err(_) => Found::Unusable,
    }
}

/// Decodes hex output printed by macOS `security find-generic-password -w`
/// when a Keychain item contains non-ASCII bytes. Trims surrounding ASCII
/// whitespace, strips an optional `0x`/`0X` prefix, requires non-empty
/// even-length ASCII hex digits, and caps the decoded payload at
/// [`READ_AT_MOST`].
fn decode_keychain_hex(raw: &[u8]) -> Option<Vec<u8>> {
    let trimmed = trim_ascii_whitespace(raw);
    let hex = trimmed
        .strip_prefix(b"0x")
        .or_else(|| trimmed.strip_prefix(b"0X"))
        .unwrap_or(trimmed);
    let (pairs, remainder) = hex.as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() || pairs.len() as u64 > READ_AT_MOST {
        return None;
    }
    let mut decoded = Vec::with_capacity(pairs.len());
    for &[high, low] in pairs {
        decoded.push((hex_nibble(high)? << 4) | hex_nibble(low)?);
    }
    Some(decoded)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if !matches!(first, b'\n' | b'\r' | b' ' | b'\t') {
            break;
        }
        bytes = rest;
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if !matches!(last, b'\n' | b'\r' | b' ' | b'\t') {
            break;
        }
        bytes = rest;
    }
    bytes
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Why no login was read. Each is found before anything is sent, and none
/// quotes what was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// `--json`: standard input is not JSON.
    InputNotJson,
    /// `--json`: the document holds no access token.
    NoAccessToken,
    /// `--json`: standard input is over 64 KiB.
    InputTooLong,
    /// `--json`: standard input could not be read.
    Input(Text),
    /// The file could not be read, or is not JSON.
    CannotRead { path: Text, why: Text },
    /// On a Mac, neither the Keychain nor the default file holds a login.
    NoLogin { path: Text },
    /// The stored login holds no token: Claude Code signed out.
    NoToken,
    /// The Codex stored login file holds no OAuth token.
    NoCodexToken,
    /// A token is there and no header can carry it.
    Unusable,
    /// The path needs the home folder, and `HOME` is not set.
    NoHome,
    /// The expiry is past what a moment on the wire can be.
    OutOfRange,
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Error {
        Error::Import(refusal)
    }
}

impl Refusal {
    /// Each is a failure, exit 1.
    pub(crate) fn exit(&self) -> Exit {
        Exit::FAILURE
    }

    /// Formats the refusal message printed on standard error.
    pub(crate) fn lines(&self) -> Vec<Line> {
        let line = match self {
            // Never quote raw stdin so secrets cannot leak into error output.
            Refusal::InputNotJson => Line::of("tug: standard input is not JSON."),
            Refusal::NoAccessToken => Line::of(
                "tug: the JSON must hold \"accessToken\", directly or under \"claudeAiOauth\".",
            ),
            Refusal::InputTooLong => {
                Line::of("tug: standard input is over 64 KiB, more than a stored login holds.")
            }
            Refusal::Input(why) => Line::of("tug: cannot read standard input: ").text(why),
            Refusal::CannotRead { path, why } => Line::of("tug: cannot import from ")
                .text(path)
                .word(": ")
                .text(why),
            Refusal::NoLogin { path } => {
                Line::of("tug: Claude Code has no login on this machine: no file at ")
                    .text(path)
                    .word(", and the Keychain has no item \"")
                    .word(KEYCHAIN_SERVICE)
                    .word("\" with a token.")
            }
            Refusal::NoToken => Line::of(
                "tug: Claude Code's stored login holds no token. Sign Claude Code in, or run tug \
                 login.",
            ),
            Refusal::NoCodexToken => Line::of(
                "tug: Codex's stored login holds no OAuth token. Sign Codex in, or run tug login \
                 --codex.",
            ),
            Refusal::Unusable => Line::of(
                "tug: Claude Code's stored login holds a token that cannot be used: a token must \
                 be visible ASCII characters with no space.",
            ),
            Refusal::NoHome => Line::of(
                "tug: HOME is not set, so Claude Code's login cannot be found. Pass --from with \
                 its path.",
            ),
            Refusal::OutOfRange => {
                Line::of("tug: the expiry in Claude Code's stored login is past the year 9999.")
            }
        };
        vec![line]
    }
}

/// The file at `path`, 64 KiB at most. A path that is no regular file is
/// refused before it is opened: the open of a named pipe that nobody writes
/// waits for ever, and a device such as `/dev/zero` never ends. A link is
/// followed follows it.
fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    read_at_most(File::open(path)?)
}

/// All of `input`, or an error of the kind `FileTooLarge` when it holds
/// more than 64 KiB.
fn read_at_most(input: impl Read) -> io::Result<Vec<u8>> {
    let mut read = Vec::new();
    input.take(READ_AT_MOST + 1).read_to_end(&mut read)?;
    if read.len() as u64 > READ_AT_MOST {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "it is over 64 KiB, more than a stored login holds",
        ));
    }
    Ok(read)
}

/// `path` with a leading `~` replaced by `home`, as `filePath.replace(/^~/,
/// home)` does.
fn expand(path: &Path, home: Option<&Path>) -> Result<PathBuf, Refusal> {
    let Some(rest) = path.as_os_str().as_bytes().strip_prefix(b"~") else {
        return Ok(path.to_owned());
    };
    let home = home.ok_or(Refusal::NoHome)?;
    let joined = [home.as_os_str().as_bytes(), rest].concat();
    Ok(PathBuf::from(OsStr::from_bytes(&joined)))
}

#[cfg(test)]
mod tests;
