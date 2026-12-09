//! The built program as a process, for the tests that run it: a temporary
//! folder that holds every path `tug serve` reads, the command that starts
//! it there with an environment built from nothing, and the running server
//! read through its log on standard error. Nothing here reads the owner's
//! config, state or `~/.claude`, and nothing listens anywhere but on
//! `127.0.0.1` at a port the system chooses.
//!
//! A server is started by a keeper: this test binary run again with
//! `program::keeper` alone, which starts the server, says its process ID,
//! passes on the signals the test asks for, and ends the server when the
//! test's end of its standard input closes. That end closes however the
//! test ends, a panic or a kill of the whole test binary included, so no
//! server outlives its test. The store's kill test makes its children end
//! the same way (`crates/tug-store/tests/store/crash.rs`).

// Every test file that includes this one uses a part of it.
#![allow(dead_code, reason = "each test binary uses a part of this support")]

use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::io::{self, BufRead, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tug_protocol::{
    Account as Listed, AddAccount, Client as Program, ClientMode, NewCredential, NewIdentity,
    NewLaunch, NewSignIn, PastedCode, Provider, Secret, SignIn, SignInMethod, SignInState,
    Timestamp,
};
use tug_testkit::{Account, AccountId, FakeAnthropic, Plan, Profile, SESSION_HEADER};

/// The program under test, as Cargo built it for this test.
pub(crate) const TUG: &str = env!("CARGO_BIN_EXE_tug");
/// macOS's tool that runs a program under a sandbox profile.
pub(crate) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// How long a start or an exit may take before the test gives up on it.
pub(crate) const PATIENCE: Duration = Duration::from_secs(15);

/// The variable that tells the keeper what to start: the program and its
/// arguments, as a JSON list of strings.
const KEEP: &str = "TUG_TEST_KEEP";
/// What starts the line on which the keeper says the server's process ID.
const PID_LINE: &str = "@server-pid ";
/// What the test writes to the keeper to have a signal sent to the server.
const SIGNAL_LINE: &str = "signal ";
/// How the keeper ends once its test is gone.
const ORPHANED: i32 = 125;
/// How often the keeper looks whether the server has exited.
const KEEPER_LOOKS: Duration = Duration::from_millis(5);

/// A temporary folder for one server: its config, its seed, its state
/// folder, Claude Code's config folder and a home.
pub(crate) struct Folder {
    dir: TempDir,
}

impl Folder {
    pub(crate) fn new() -> Folder {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        Folder { dir }
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The state folder, which the server makes on its first start.
    pub(crate) fn state(&self) -> PathBuf {
        self.path("state")
    }

    /// The config file.
    pub(crate) fn config(&self) -> PathBuf {
        self.path("config.toml")
    }

    /// Writes the config file.
    pub(crate) fn configure(&self, text: &str) {
        std::fs::write(self.config(), text).unwrap();
    }

    /// The config file as it is on disk now.
    pub(crate) fn configured(&self) -> String {
        std::fs::read_to_string(self.config()).unwrap()
    }

    /// The variables every command of the program reads for its files, each
    /// naming a path inside this folder.
    pub(crate) fn vars(&self) -> [(&'static str, PathBuf); 4] {
        [
            ("HOME", self.path("home")),
            ("TUG_CONFIG", self.config()),
            ("TUG_STATE_DIR", self.state()),
            ("CLAUDE_CONFIG_DIR", self.path("claude")),
        ]
    }

    /// `tug serve` on this folder, with every variable it reads set to a
    /// path inside it, and no other.
    pub(crate) fn serve(&self) -> Command {
        self.serve_in(None)
    }

    /// [`Folder::serve`], run by macOS's `sandbox-exec` under the profile
    /// at `sandbox` when one is given.
    pub(crate) fn serve_in(&self, sandbox: Option<&Path>) -> Command {
        let mut command = match sandbox {
            Some(profile) => {
                let mut command = self.command(SANDBOX_EXEC);
                command.arg("-f").arg(profile).arg(TUG);
                command
            }
            None => self.command(TUG),
        };
        command.arg("serve");
        command
    }

    /// `program` with the environment and the standard streams that
    /// [`Folder::serve`] gives `tug serve`, for a program that starts it,
    /// such as a shell that first lowers a limit.
    pub(crate) fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(self.vars())
            .env("TUG_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Runs the built `tug` with `args` on this folder's paths, with an
    /// environment built from nothing and no terminal, and gives how it
    /// ended. A command that does not end within [`PATIENCE`] fails the
    /// test.
    pub(crate) async fn tug(&self, args: &[&str]) -> Output {
        finished(self.tug_command(args), b"").await
    }

    /// The built `tug` with `args` on this folder's paths, as
    /// [`Folder::tug`] runs it: an environment built from nothing with
    /// `/usr/bin:/bin` on its `PATH`, the home folder as its working folder,
    /// no input, and its output and its messages read. A test changes what
    /// it needs before the command runs.
    pub(crate) fn tug_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(TUG);
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(self.vars())
            .current_dir(self.path("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

/// Runs `command` and gives how it ended. When `input` is not empty it is
/// the command's standard input, which then ends; when it is, the command
/// keeps the input it was given. A command that does not end within
/// [`PATIENCE`] fails the test.
pub(crate) async fn finished(mut command: Command, input: &[u8]) -> Output {
    let shown = format!("{:?}", command.as_std().get_args().collect::<Vec<_>>());
    if !input.is_empty() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        // A command that exits without reading its input closes the pipe,
        // and the write then fails, which is no fault of the command.
        let _ = stdin.write_all(input).await;
    }
    tokio::time::timeout(PATIENCE, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("tug {shown} did not end"))
        .unwrap()
}

/// The program `tug login` opens a link with: `open` on a Mac and
/// `xdg-open` elsewhere, found on the `PATH` of the command's own
/// environment.
pub(crate) const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// The stand-in for the browser's opener. It adds the link it is given, its
/// one argument, as a line to the file `TUG_TEST_OPENED` names. It runs
/// only the shell's own `printf`, so it needs nothing on the `PATH`.
const OPENER_SCRIPT: &str = "#!/bin/sh\n\
    [ -n \"$TUG_TEST_OPENED\" ] || exit 0\n\
    printf '%s\\n' \"$1\" >> \"$TUG_TEST_OPENED\"\n";

/// The stand-in for macOS's `security`. It adds its arguments as a line to
/// the file `TUG_TEST_LOOKUPS` names, and prints `TUG_TEST_KEYCHAIN` as the
/// item's secret; with that unset it exits 44, as `security` does for an
/// item it does not have. With `TUG_TEST_WAITS` set it writes its process
/// ID to that file and waits ten minutes, as a lookup waits on a Keychain
/// dialog nobody answers. It runs only the shell's own commands and
/// `/bin/sleep`.
const SECURITY_SCRIPT: &str = "#!/bin/sh\n\
    [ -z \"$TUG_TEST_LOOKUPS\" ] || printf '%s\\n' \"$*\" >> \"$TUG_TEST_LOOKUPS\"\n\
    [ -z \"$TUG_TEST_WAITS\" ] || { printf '%s' \"$$\" > \"$TUG_TEST_WAITS\"; exec /bin/sleep 600; }\n\
    [ -n \"$TUG_TEST_KEYCHAIN\" ] || exit 44\n\
    printf '%s\\n' \"$TUG_TEST_KEYCHAIN\"\n";

/// The folder of the stand-ins for the browser's opener and for `security`,
/// which a test makes the only entry of a command's `PATH`, so that neither
/// the real browser nor the real Keychain can be reached even if a
/// stand-in were missing. It is made once for the whole test binary, and
/// every test that uses it asks for it before it starts a process: a file
/// written while another test forks can be held open for writing in the
/// fork, and executing it then fails.
pub(crate) fn stand_ins() -> &'static Path {
    static FOLDER: OnceLock<TempDir> = OnceLock::new();
    FOLDER
        .get_or_init(|| {
            let folder = tempfile::tempdir().unwrap();
            for (name, script) in [(OPENER, OPENER_SCRIPT), ("security", SECURITY_SCRIPT)] {
                let file = folder.path().join(name);
                std::fs::write(&file, script).unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            folder
        })
        .path()
}

/// The profile the fake gives its account `name` in these tests: the
/// address `<name>@example.com`, the organization `Org <name>`, and Claude
/// Max.
pub(crate) fn profile_of(name: &str) -> Profile {
    Profile::new(
        &format!("account-{name}"),
        &format!("{name}@example.com"),
        &format!("org-{name}"),
        &format!("Org {name}"),
    )
    .unwrap()
    .with_plan(Plan::Max)
}

/// How a sign-in through the control API gets its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The browser comes back to the sign-in's listener.
    Browser,
    /// The code the provider's page shows is pasted.
    Paste,
}

/// Signs the fake's account `name` in through the control API at `client`,
/// with `answer`, the fake approving where the browser would, and gives the
/// sign-in once it has ended.
pub(crate) async fn sign_in(
    client: &tug_client::Client,
    fake: &FakeAnthropic,
    name: &str,
    answer: Answer,
) -> SignIn {
    let new = NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Browser,
        routing: None,
    };
    let started = client.start_sign_in(&new).await.unwrap();
    let id = started.sign_in.id;
    match answer {
        Answer::Browser => {
            let link = started.browser_url.unwrap();
            let approved = fake.authorize(&name.into(), link.expose()).unwrap();
            assert_eq!(visit(&approved.callback_url()).await, 302);
        }
        Answer::Paste => {
            let link = started.url.unwrap();
            let approved = fake.authorize(&name.into(), link.expose()).unwrap();
            let code = PastedCode {
                text: Secret::new(approved.pasted_code()),
            };
            client.submit_code(id, &code).await.unwrap();
        }
    }
    ended(client, id).await
}

/// The sign-in `id` once it has ended, asked every 20 ms.
pub(crate) async fn ended(client: &tug_client::Client, id: u64) -> SignIn {
    let polled = async {
        loop {
            let sign_in = client.sign_in(id).await.unwrap();
            if !matches!(
                sign_in.state,
                SignInState::Waiting { .. } | SignInState::Finishing { .. }
            ) {
                return sign_in;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(PATIENCE, polled)
        .await
        .unwrap_or_else(|_| panic!("sign-in {id} did not end"))
}

/// The port of the loopback address `address`, `http://localhost:<port>/..`.
pub(crate) fn port_of(address: &str) -> u16 {
    let rest = address.strip_prefix("http://localhost:").unwrap();
    let (port, _) = rest.split_once('/').unwrap();
    port.parse().unwrap()
}

/// A browser's `GET` of `address`, the loopback address the provider sends
/// it back to, `http://localhost:<port>/callback?...`. Gives the status of
/// the listener's answer.
pub(crate) async fn visit(address: &str) -> u16 {
    let answer = visited(address).await;
    status_of(&answer).unwrap_or_else(|| panic!("{}", String::from_utf8_lossy(&answer)))
}

/// [`visit`], giving the listener's whole answer.
pub(crate) async fn visited(address: &str) -> Vec<u8> {
    let port = port_of(address);
    let target = address
        .strip_prefix(&format!("http://localhost:{port}"))
        .unwrap();
    tokio::time::timeout(PATIENCE, async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nhost: localhost:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        answer
    })
    .await
    .unwrap()
}

/// A port on `127.0.0.1` that nothing listens on now, for a config that a
/// restart must find the proxy at again. It is drawn at random below the
/// ports the system hands out when a program asks for any (49152 and up on
/// macOS, 32768 and up on Linux): a port the system chose and this test let
/// go of is the next one the system gives the fake or a sign-in's listener
/// of a test beside it, and the server's start then finds it taken.
pub(crate) fn free_port() -> u16 {
    use std::hash::{BuildHasher, Hasher};
    loop {
        let mut draw = std::hash::RandomState::new().build_hasher();
        draw.write_u8(0);
        let port = 10_000 + u16::try_from(draw.finish() % 20_000).unwrap();
        if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return port;
        }
    }
}

pub(crate) const MINUTE: i64 = 60_000;
pub(crate) const HOUR: i64 = 60 * MINUTE;
pub(crate) const DAY: i64 = 24 * HOUR;

/// Now, in milliseconds since the Unix epoch, by the system's clock, which
/// the server under test reads too.
pub(crate) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// `millis` since the Unix epoch, in whole seconds, as the fake takes a
/// reset.
pub(crate) fn seconds(millis: i64) -> u64 {
    u64::try_from(millis / 1000).unwrap()
}

/// How many times the first start of a bed draws another port when the
/// one it drew was taken before the server could bind it.
const PORT_TRIES: usize = 5;

/// A temporary folder, a fake provider, and a config that puts the proxy
/// on a port chosen before the first start, so that every restart finds it
/// on the same port, as a running client that holds its address would.
pub(crate) struct Bed {
    pub(crate) fake: FakeAnthropic,
    pub(crate) folder: Folder,
    /// The proxy's port, drawn again while the first start finds it taken.
    port: AtomicU16,
    /// A server has started on the bed's port, which it keeps from then on.
    started: AtomicBool,
    /// Disables the startup quota probe (`TUG_NO_STARTUP_PROBE=1`) for kill
    /// tests that deliberately keep a revoked token across restarts.
    no_startup_probe: bool,
}

impl Bed {
    /// A bed whose fake knows the accounts named in `accounts`. Those in
    /// `seeded`, each with its ID in Tug, its name, and the fields of its
    /// readings, are handed to the server through a seed, in that order,
    /// with the fake's tokens. `extra` follows the config's own tables.
    pub(crate) async fn new(accounts: &[&str], seeded: &[(u64, &str, Value)], extra: &str) -> Bed {
        let fake = FakeAnthropic::start(accounts.iter().map(|name| Account::new(name)).collect())
            .await
            .unwrap();
        let folder = Folder::new();
        let seed: Vec<Value> = seeded
            .iter()
            .map(|(id, name, readings)| {
                let account = Account::new(name);
                let mut entry = json!({
                    "id": id,
                    "name": name,
                    "access_token": account.access_token,
                    "refresh_token": account.refresh_token,
                    "expires_at": now() + DAY,
                });
                if let (Some(entry), Some(readings)) = (entry.as_object_mut(), readings.as_object())
                {
                    entry.extend(readings.clone());
                }
                entry
            })
            .collect();
        let file = folder.path("seed.json");
        std::fs::write(&file, json!({"version": 1, "accounts": seed}).to_string()).unwrap();
        let port = free_port();
        let origin = fake.base_url();
        folder.configure(&format!(
            "testing = true\n\n[proxy]\nport = {port}\n\n[test]\nupstream = \"{origin}\"\n\
             allow_loopback = true\ntoken_endpoint = \"{origin}/v1/oauth/token\"\nseed = \"{}\"\n\
             {extra}",
            file.display()
        ));
        Bed {
            fake,
            folder,
            port: AtomicU16::new(port),
            started: AtomicBool::new(false),
            no_startup_probe: false,
        }
    }

    /// Suppresses the background startup quota probe so restarts do not race
    /// against revoked-token assertions.
    pub(crate) fn without_startup_probe(mut self) -> Self {
        self.no_startup_probe = true;
        self
    }

    /// The proxy's port.
    pub(crate) fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    /// Starts the server, and checks it listens on the bed's port.
    pub(crate) async fn start(&self) -> (Served, Listening) {
        self.start_with(|_| {}).await
    }

    /// Starts [`Folder::serve`] on the bed's folder, as `adjust` changes it,
    /// and checks it listens on the bed's port. The port was free when it
    /// was drawn, and a test beside this one may take it before the server
    /// binds it. The first start then draws another port, writes it into
    /// the config, and starts again, a few times. A later start keeps the
    /// port it had, as a client that holds the proxy's address needs, and
    /// fails as a start fails. A test that compares the config file with
    /// what it was reads it after the first start.
    pub(crate) async fn start_with(&self, adjust: impl Fn(&mut Command)) -> (Served, Listening) {
        let mut tries = 1;
        loop {
            let mut command = self.folder.serve();
            if self.no_startup_probe {
                command.env("TUG_NO_STARTUP_PROBE", "1");
            }
            adjust(&mut command);
            let port = self.port();
            let taken = format!("port {port} is already in use");
            match Served::try_spawn(command).await {
                Ok((served, at)) => {
                    assert_eq!(at.proxy.port(), port, "the proxy is on another port");
                    self.started.store(true, Ordering::Relaxed);
                    return (served, at);
                }
                Err(log) if log.contains(&taken) && !self.started.load(Ordering::Relaxed) => {
                    assert!(tries < PORT_TRIES, "{PORT_TRIES} ports were taken:\n{log}");
                    tries += 1;
                    self.move_to(port, free_port());
                }
                Err(log) => panic!("the server did not start:\n{log}"),
            }
        }
    }

    /// Writes `to` in place of the port `from` in the config.
    fn move_to(&self, from: u16, to: u16) {
        let config = self.folder.configured();
        let old = format!("\n[proxy]\nport = {from}\n");
        assert!(config.contains(&old), "the config has no port {from}");
        let new = format!("\n[proxy]\nport = {to}\n");
        self.folder.configure(&config.replacen(&old, &new, 1));
        self.port.store(to, Ordering::Relaxed);
    }

    /// Kills `served` and starts the server again on the same folder. The
    /// kill leaves the socket file behind, and the start replaces it.
    pub(crate) async fn restart(&self, served: Served) -> (Served, Listening) {
        served.kill().await;
        assert!(
            self.folder.state().join(tug_client::SOCKET_NAME).exists(),
            "a kill leaves the socket file"
        );
        self.start().await
    }

    /// The credentials file as it is on disk now, and nothing when the
    /// store has written none yet.
    pub(crate) fn credentials(&self) -> String {
        match std::fs::read_to_string(self.folder.state().join("credentials.json")) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("the credentials file: {error}"),
        }
    }

    /// The account of the fake that the last model request reached.
    pub(crate) fn last_served(&self) -> Option<AccountId> {
        let requests = self.fake.requests();
        let last = requests
            .iter()
            .rev()
            .find(|request| request.path.starts_with("/v1/messages"));
        last.and_then(|request| request.account.clone())
    }
}

/// The body of `POST /v1/accounts` that adds the fake's account `name`,
/// with a token that needs no renewal today.
pub(crate) fn new_account(name: &str, identity: Option<NewIdentity>) -> AddAccount {
    let account = Account::new(name);
    AddAccount {
        name: name.to_owned(),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new(account.access_token),
            refresh_token: Some(Secret::new(account.refresh_token)),
            expires_at: Timestamp::from_unix_millis(now() + DAY).unwrap(),
            refresh_expires_at: None,
        },
        identity,
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    }
}

/// A launch of Claude Code in `cwd`, in `mode`.
pub(crate) fn launch_in(cwd: &Path, mode: ClientMode) -> NewLaunch {
    NewLaunch {
        client: Program::ClaudeCode,
        cwd: cwd.display().to_string(),
        pid: std::process::id(),
        mode,
        claude_config_dir: None,
        profile: None,
        rule: None,
    }
}

/// A session ID in Claude Code's form, a UUID, made from `number`.
pub(crate) fn session(number: u64) -> String {
    format!("0000aaaa-0000-4000-8000-{number:012x}")
}

/// The accounts the server lists, by ID.
pub(crate) async fn listed(client: &tug_client::Client) -> BTreeMap<u64, Listed> {
    let list = client.accounts().await.unwrap();
    list.accounts
        .into_iter()
        .map(|account| (account.id, account))
        .collect()
}

/// A request's head and body, written by hand, that asks for the
/// connection to close after it.
pub(crate) fn request(
    method: &str,
    target: &str,
    host: &str,
    headers: &[(&str, &str)],
    body: impl AsRef<[u8]>,
) -> Vec<u8> {
    let body = body.as_ref();
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\
         content-length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// A completion for `model`, as Claude Code sends one, streamed or not.
pub(crate) fn completion(model: &str, stream: bool) -> String {
    json!({
        "model": model,
        "max_tokens": 16,
        "stream": stream,
        "messages": [{"role": "user", "content": "hello"}],
    })
    .to_string()
}

/// The headers of a completion Claude Code sends in `session`, with a
/// login of its own that the pool must replace.
pub(crate) fn completion_headers(session: &str) -> [(&str, &str); 4] {
    [
        ("content-type", "application/json"),
        ("anthropic-version", "2023-06-01"),
        ("authorization", "Bearer made-up-client-login"),
        (SESSION_HEADER, session),
    ]
}

/// Sends one completion for `model` through the proxy at `proxy`, under
/// `prefix`, a launch's base address or nothing, in `session`, and gives
/// the reply's status.
pub(crate) async fn ask(proxy: SocketAddr, prefix: &str, session: &str, model: &str) -> u16 {
    let target = format!("{prefix}/v1/messages?beta=true");
    let sent = request(
        "POST",
        &target,
        &proxy.to_string(),
        &completion_headers(session),
        completion(model, false),
    );
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&sent).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    status_of(&reply).unwrap_or_else(|| panic!("no reply: {}", String::from_utf8_lossy(&reply)))
}

/// The status of a reply as it came off the wire, once its first line came.
pub(crate) fn status_of(reply: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(reply);
    text.strip_prefix("HTTP/1.1 ")?.get(..3)?.parse().ok()
}

/// Opens a streamed completion for `model` through the proxy at `proxy`, and
/// returns its connection once the reply's first event has arrived.
pub(crate) async fn open_stream(proxy: SocketAddr, session: &str, model: &str) -> TcpStream {
    let sent = request(
        "POST",
        "/v1/messages?beta=true",
        &proxy.to_string(),
        &completion_headers(session),
        completion(model, true),
    );
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&sent).await.unwrap();
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !String::from_utf8_lossy(&read).contains("message_start") {
        let count = tokio::time::timeout(PATIENCE, stream.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0, "{}", String::from_utf8_lossy(&read));
        read.extend_from_slice(&buffer[..count]);
    }
    stream
}

/// Sends one completion for `model` through the proxy at `proxy` in MITM mode
/// via `curl`: a `CONNECT` tunnel carrying `token` as the proxy password and
/// TLS trusting `certificate` alone. Returns stdout plus stderr.
pub(crate) async fn ask_tunnel(
    proxy: SocketAddr,
    token: &str,
    certificate: &Path,
    session: &str,
    model: &str,
) -> String {
    let host = tug_providers::INTERCEPTED_HOSTS[0];
    let output = Command::new("curl")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "30",
            "--noproxy",
            "",
        ])
        .arg("--proxy")
        .arg(format!("http://tug:{token}@{proxy}"))
        .arg("--cacert")
        .arg(certificate)
        .args(["--header", "content-type: application/json"])
        .args(["--header", "anthropic-version: 2023-06-01"])
        .args(["--header", "authorization: Bearer made-up-client-login"])
        .arg("--header")
        .arg(format!("{SESSION_HEADER}: {session}"))
        .args(["--output", "/dev/null", "--write-out", "%{http_code}"])
        .arg("--data")
        .arg(completion(model, false))
        .arg(format!("https://{host}/v1/messages?beta=true"))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PATIENCE, output)
        .await
        .unwrap()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Stand-in script for `claude` that records its environment, sends one
/// streamed completion via base-URL or MITM mode (or writes `not sent`), and
/// exits with `TUG_TEST_EXIT` (default `0`).
fn claude_script() -> String {
    let intercepted = tug_providers::INTERCEPTED_HOSTS[0];
    format!(
        r#"#!/bin/sh
out="$TUG_TEST_OUT"
env > "$out/env"
body='{{"model":"claude-opus-5","max_tokens":16,"stream":true,"messages":[{{"role":"user","content":"hello"}}]}}'
login="${{TUG_TEST_LOGIN:-made-up-client-login}}"
fmt='%{{http_code}}'
[ -n "$TUG_TEST_WRITE_OUT" ] && fmt="$TUG_TEST_WRITE_OUT"
if [ -n "$ANTHROPIC_BASE_URL" ]; then
  curl --silent --show-error --noproxy '*' --max-time 30 \
    --header 'content-type: application/json' \
    --header 'anthropic-version: 2023-06-01' \
    --header "authorization: Bearer $login" \
    --header "{SESSION_HEADER}: $TUG_TEST_SESSION" \
    --output "$out/body" --write-out "$fmt" \
    --data "$body" "$ANTHROPIC_BASE_URL/v1/messages?beta=true" > "$out/status" 2> "$out/curl"
elif [ -n "$HTTPS_PROXY" ] && [ -n "$NODE_EXTRA_CA_CERTS" ]; then
  curl --silent --show-error ${{TUG_TEST_HTTP2:+--http2}} --proxy "$HTTPS_PROXY" --noproxy '' --max-time 30 \
    --cacert "$NODE_EXTRA_CA_CERTS" \
    --header 'content-type: application/json' \
    --header 'anthropic-version: 2023-06-01' \
    --header "authorization: Bearer $login" \
    --header "{SESSION_HEADER}: $TUG_TEST_SESSION" \
    --output "$out/body" --write-out "$fmt" \
    --data "$body" "https://{intercepted}/v1/messages?beta=true" > "$out/status" 2> "$out/curl"
else
  printf 'not sent' > "$out/status"
fi
exit "${{TUG_TEST_EXIT:-0}}"
"#
    )
}

/// Directory containing the stand-in `claude` executable, created once per test
/// binary before forking child processes.
pub(crate) fn claude_bin() -> &'static Path {
    static BIN: OnceLock<TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("claude");
        std::fs::write(&file, claude_script()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        folder
    })
    .path()
}

/// One launch of the stand-in `claude` script: its output folder, working
/// directory, and extra environment variables passed through `tug claude`.
pub(crate) struct ClaudeLaunch {
    pub(crate) out: PathBuf,
    pub(crate) work: PathBuf,
    extra_env: Vec<(&'static str, String)>,
}

impl ClaudeLaunch {
    /// Creates output and working directories under `name` in `folder`.
    pub(crate) fn new(folder: &Folder, name: &str, session: &str) -> ClaudeLaunch {
        let [out, work] = ["out", "work"].map(|kind| folder.path(&format!("{name}-{kind}")));
        for made in [&out, &work] {
            std::fs::create_dir_all(made).unwrap();
        }
        ClaudeLaunch {
            out,
            work,
            extra_env: vec![("TUG_TEST_SESSION", session.to_owned())],
        }
    }

    /// Adds an environment variable to the `tug claude` invocation.
    pub(crate) fn env_var(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.extra_env.push((name, value.into()));
        self
    }

    /// Runs the built `tug claude` with `args` on `folder`'s paths and the
    /// stand-in first on `PATH`.
    pub(crate) async fn run(&self, folder: &Folder, args: &[&str]) -> Output {
        let mut command = Command::new(TUG);
        command
            .arg("claude")
            .args(args)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", claude_bin().display()))
            .envs(folder.vars())
            .env("TUG_TEST_OUT", &self.out)
            .envs(self.extra_env.iter().map(|(k, v)| (*k, v.as_str())))
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        tokio::time::timeout(PATIENCE, command.output())
            .await
            .expect("tug claude did not end")
            .unwrap()
    }

    /// What the stand-in wrote to `name`, or `None` when it never ran.
    pub(crate) fn wrote(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.out.join(name)).ok()
    }

    /// The stand-in's environment, as it wrote it.
    pub(crate) fn env(&self) -> BTreeMap<String, String> {
        let text = self.wrote("env").expect("the stand-in never ran");
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }
}

/// A config whose pool is one account, `a`, on `fake`, given through a
/// seed in `folder`, followed by `extra`, which may open more tables.
pub(crate) fn on_fake(folder: &Folder, fake: &FakeAnthropic, extra: &str) -> String {
    let a = Account::new("a");
    let seed = serde_json::json!({
        "version": 1,
        "accounts": [{
            "id": 1,
            "name": "a",
            "access_token": a.access_token,
            "refresh_token": a.refresh_token,
            "expires_at": 4_000_000_000_000_i64,
        }],
    });
    let file = folder.path("seed.json");
    std::fs::write(&file, seed.to_string()).unwrap();
    let origin = fake.base_url();
    format!(
        "testing = true\n\n[proxy]\nport = 0\n\n[test]\nupstream = \"{origin}\"\n\
         allow_loopback = true\ntoken_endpoint = \"{origin}/v1/oauth/token\"\nseed = \"{}\"\n\n\
         {extra}",
        file.display()
    )
}

/// The keeper's side, run by [`Served::spawn`] and never on its own: it
/// starts the program `TUG_TEST_KEEP` names with this process's other
/// variables, says its process ID on standard output, and then exits with
/// the program's code, or 128 and the signal that ended it, as a shell
/// gives it. Meanwhile each `signal <number>` line on standard input sends
/// that signal to the program. When standard input ends, the test is gone,
/// and the program is killed. Run by hand, with no program named, it does
/// nothing.
#[test]
#[ignore = "the keeper of a server that a test starts, which the support runs itself"]
fn keeper() {
    let Ok(spec) = std::env::var(KEEP) else {
        return;
    };
    let line: Vec<String> = serde_json::from_str(&spec).unwrap();
    let (program, args) = line.split_first().unwrap();
    let server = std::process::Command::new(program)
        .args(args)
        .env_remove(KEEP)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = Pid::from_raw(i32::try_from(server.id()).unwrap());
    println!("{PID_LINE}{pid}");
    io::stdout().flush().unwrap();
    // The server is reaped only with this lock held, and the process exits
    // before letting it go, so a signal is never sent to an ID that the
    // system has given to another process.
    let server = Arc::new(Mutex::new(server));
    let held = Arc::clone(&server);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let Some(number) = line.strip_prefix(SIGNAL_LINE) else {
                continue;
            };
            let signal = Signal::try_from(number.parse::<i32>().unwrap()).unwrap();
            let _reaped_after_this = held.lock().unwrap();
            let _ = kill(pid, signal);
        }
        let mut server = held.lock().unwrap();
        let _ = server.kill();
        let _ = server.wait();
        std::process::exit(ORPHANED);
    });
    loop {
        if let Some(status) = server.lock().unwrap().try_wait().unwrap() {
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            std::process::exit(code);
        }
        std::thread::sleep(KEEPER_LOOKS);
    }
}

/// A running `tug serve`, and its log as it comes. Dropped, it is killed:
/// its keeper sees the end of its input and kills it.
///
/// Its standard error and standard output are read as they come, on tasks of
/// their own, so that a server whose log runs faster than the test reads it
/// never waits on a full pipe.
pub(crate) struct Served {
    keeper: Child,
    /// The test's end of the keeper's standard input, which asks for
    /// signals and whose close ends the server.
    signals: File,
    pid: Pid,
    log: UnboundedReceiver<String>,
    /// Every line read so far.
    seen: Vec<String>,
    /// What the server printed on standard output.
    printed: Option<JoinHandle<Vec<u8>>>,
}

/// The lines `stderr` gives, as they come, each without its line break. A
/// byte that is not UTF-8 is replaced, which leaves every ASCII byte as it
/// was.
pub(crate) fn lines_of(stderr: ChildStderr) -> UnboundedReceiver<String> {
    let (lines, log) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        while let Ok(1..) = reader.read_until(b'\n', &mut line).await {
            let text = String::from_utf8_lossy(&line);
            if lines.send(text.trim_end_matches('\n').to_owned()).is_err() {
                break;
            }
            line.clear();
        }
    });
    log
}

/// Reads the keeper's standard output: the lines of the test harness up to
/// the one with the server's process ID, which goes to `pid`, and then what
/// the server printed, which the task gives when the output ends.
fn printed_by(stdout: ChildStdout, pid: oneshot::Sender<Pid>) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            if !matches!(reader.read_until(b'\n', &mut line).await, Ok(1..)) {
                return Vec::new();
            }
            let text = String::from_utf8_lossy(&line);
            if let Some(id) = text.trim_end().strip_prefix(PID_LINE) {
                let _ = pid.send(Pid::from_raw(id.parse().unwrap()));
                break;
            }
        }
        let mut printed = Vec::new();
        let _ = reader.read_to_end(&mut printed).await;
        printed
    })
}

/// How a `tug serve` ended: its exit, its whole log, and what it printed on
/// standard output.
pub(crate) struct Exited {
    pub(crate) status: ExitStatus,
    pub(crate) log: String,
    pub(crate) printed: Vec<u8>,
}

impl Served {
    /// Starts the program and reads its log until it says where the proxy
    /// and the control API listen.
    pub(crate) async fn start(folder: &Folder) -> (Served, Listening) {
        Served::spawn(folder.serve()).await
    }

    /// Starts `command`, a [`Folder::serve`] the caller may have changed,
    /// under a keeper, and reads its log as [`Served::start`] does. The
    /// program, its arguments, its variables and its folder are taken from
    /// `command`. Its standard input is empty, its log is read, and what it
    /// prints is kept.
    pub(crate) async fn spawn(command: Command) -> (Served, Listening) {
        Served::try_spawn(command)
            .await
            .unwrap_or_else(|log| panic!("the server did not start:\n{log}"))
    }

    /// [`Served::spawn`], giving the server's log when it ends before it
    /// says where it listens, as a server whose port was taken does.
    pub(crate) async fn try_spawn(command: Command) -> Result<(Served, Listening), String> {
        let wanted = command.as_std();
        let line: Vec<&str> = std::iter::once(wanted.get_program())
            .chain(wanted.get_args())
            .map(|part| part.to_str().unwrap())
            .collect();
        let mut keeper = Command::new(std::env::current_exe().unwrap());
        keeper
            .args(["--exact", "program::keeper", "--ignored", "--nocapture"])
            .args(["--test-threads", "1", "-q"])
            .env_clear()
            .envs(
                wanted
                    .get_envs()
                    .filter_map(|(name, value)| Some((name, value?))),
            )
            .env(KEEP, serde_json::to_string(&line).unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = wanted.get_current_dir() {
            keeper.current_dir(dir);
        }
        let mut child = keeper.spawn().unwrap();
        let log = lines_of(child.stderr.take().unwrap());
        let (said, pid) = oneshot::channel();
        let printed = printed_by(child.stdout.take().unwrap(), said);
        let signals = File::from(child.stdin.take().unwrap().into_owned_fd().unwrap());
        let Ok(Ok(pid)) = tokio::time::timeout(PATIENCE, pid).await else {
            let mut log = log;
            let mut said = Vec::new();
            while let Ok(line) = log.try_recv() {
                said.push(line);
            }
            panic!("the keeper did not start {line:?}:\n{}", said.join("\n"));
        };
        let mut served = Served {
            keeper: child,
            signals,
            pid,
            log,
            seen: Vec::new(),
            printed: Some(printed),
        };
        let Some(line) = served.next_with("listening").await else {
            return Err(served.seen.join("\n"));
        };
        let field = |name: &str| {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix(name))
                .unwrap()
                .to_owned()
        };
        let listening = Listening {
            proxy: field("proxy=").parse().unwrap(),
            // The log writes a path as Rust writes a string, quoted.
            socket: PathBuf::from(field("socket=").trim_matches('"')),
        };
        Ok((served, listening))
    }

    /// Reads the log until a line holds `needle`, and returns that line.
    pub(crate) async fn line_with(&mut self, needle: &str) -> String {
        match self.next_with(needle).await {
            Some(line) => line,
            None => panic!("the log ended:\n{}", self.seen.join("\n")),
        }
    }

    /// [`Served::line_with`], giving nothing when the log ends first.
    async fn next_with(&mut self, needle: &str) -> Option<String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let line = tokio::time::timeout_at(deadline, self.log.recv())
                .await
                .unwrap_or_else(|_| panic!("no line with `{needle}`:\n{}", self.seen.join("\n")))?;
            self.seen.push(line.clone());
            if line.contains(needle) {
                return Some(line);
            }
        }
    }

    /// Asks `probe` again every 20 ms until it gives a value, and gives that
    /// value. When [`PATIENCE`] passes first, the test fails with `what`
    /// and the log so far.
    pub(crate) async fn until<T, F: Future<Output = Option<T>>>(
        &mut self,
        what: &str,
        mut probe: impl FnMut() -> F,
    ) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            if Instant::now() >= deadline {
                panic!("{what} did not come:\n{}", self.seen().join("\n"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The server's process ID.
    pub(crate) fn pid(&self) -> Pid {
        self.pid
    }

    /// Sends `signal` to the server, through its keeper.
    pub(crate) fn signal(&self, signal: Signal) {
        let mut signals = &self.signals;
        writeln!(signals, "{SIGNAL_LINE}{}", signal as i32).unwrap();
    }

    /// Ends the server with `SIGKILL`, which no handler sees, and waits for
    /// it to be gone. Gives its log.
    pub(crate) async fn kill(self) -> String {
        self.signal(Signal::SIGKILL);
        self.killed().await
    }

    /// Waits for a server the test has sent `SIGKILL` to be gone, and checks
    /// that the kill ended it. Gives its log.
    pub(crate) async fn killed(self) -> String {
        let exited = self.finish().await;
        assert_eq!(
            exited.status.code(),
            Some(128 + Signal::SIGKILL as i32),
            "the server ended before the kill:\n{}",
            exited.log
        );
        exited.log
    }

    /// Every log line written so far, those not yet read included.
    pub(crate) fn seen(&mut self) -> &[String] {
        while let Ok(line) = self.log.try_recv() {
            self.seen.push(line);
        }
        &self.seen
    }

    /// Waits for the process to exit, and gives how it exited and the rest
    /// of its log.
    pub(crate) async fn exit(self) -> (ExitStatus, String) {
        let exited = self.finish().await;
        (exited.status, exited.log)
    }

    /// [`Served::exit`], waiting up to `limit` for the exit.
    pub(crate) async fn exit_within(self, limit: Duration) -> (ExitStatus, String) {
        let exited = self.finish_within(limit).await;
        (exited.status, exited.log)
    }

    /// Waits for the process to exit, and gives how it exited, its whole
    /// log and what it printed. The exit is the server's, as its keeper
    /// passes it on: its code, or 128 and the signal that ended it.
    pub(crate) async fn finish(self) -> Exited {
        self.finish_within(PATIENCE).await
    }

    /// [`Served::finish`], waiting up to `limit` for the exit.
    pub(crate) async fn finish_within(mut self, limit: Duration) -> Exited {
        let Ok(status) = tokio::time::timeout(limit, self.keeper.wait()).await else {
            panic!(
                "the server did not exit within {limit:?}:\n{}",
                self.seen().join("\n")
            );
        };
        let status = status.unwrap();
        // The reader ends at the end of the pipe, which the exit closes.
        while let Some(line) = tokio::time::timeout(PATIENCE, self.log.recv())
            .await
            .unwrap()
        {
            self.seen.push(line);
        }
        let printed = match self.printed.take() {
            Some(reading) => tokio::time::timeout(PATIENCE, reading)
                .await
                .unwrap()
                .unwrap(),
            None => Vec::new(),
        };
        Exited {
            status,
            log: self.seen.join("\n"),
            printed,
        }
    }
}

/// Where a started server listens, as its log says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listening {
    pub(crate) proxy: SocketAddr,
    pub(crate) socket: PathBuf,
}

impl Listening {
    /// A client of the server's control API.
    pub(crate) fn client(&self) -> tug_client::Client {
        tug_client::Client::new(&self.socket)
    }
}
