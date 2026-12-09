//! End-to-end MITM verification: the installed Claude Code CLI completes a
//! turn with a subagent through `tug claude` against the fake provider.
//!
//! The test is ignored, because it needs two things a normal test step does
//! not have:
//!
//! - `claude` on the test's `PATH`, 2.1.332 when this was written;
//! - macOS's `/usr/bin/sandbox-exec`.
//!
//! Run it on its own with
//! `cargo test -p tug --test claude_code -- --ignored --nocapture`.
//!
//! It spends nothing and uses no login. The client is kept on this machine
//! in four ways:
//!
//! - `tug serve` runs with `testing = true` and the fake as
//!   `test.upstream`, so every request to the intercepted host goes to the
//!   fake on `127.0.0.1`, whatever the client believes. Its one account is
//!   added through the control API with the fake's made-up tokens.
//! - `tug claude`'s environment, which the client inherits, is built from
//!   nothing: a temporary `HOME`, `TMPDIR`, `CLAUDE_CONFIG_DIR` and working
//!   folder, a `PATH` whose only extra folder holds `claude`, a made-up
//!   `ANTHROPIC_API_KEY` the fake does not know, the four variables that
//!   switch off the client's other traffic, and no `CLAUDE*` or proxy
//!   variable of the test's own. The client runs with `-p` and
//!   `--model claude-opus-5-5`, never interactively.
//! - `tug serve`, and `tug claude` with the client it starts, run under a sandbox
//!   profile that refuses every outbound connection except to this machine,
//!   every name lookup, the program that reads the keychain, and the owner's
//!   `~/.claude`, `~/.claude.json`, keychains. Whatever
//!   else the client tries fails here.
//! - After the run the test fails if Tug saw a tunnel or a forwarded
//!   request for any host but the intercepted one, and names the host. In
//!   MITM mode Tug passes such a tunnel through, so it is found afterwards.
//!
//! What the run shows is saved, scrubbed, in
//! `fixtures/anthropic/claude-code-through-tug.json`: the distinct methods
//! and paths, and the header names of a main-task request and of a
//! subagent's request as they reached the fake. No header value, no body
//! text.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tug_protocol::{AddAccount, NewCredential, Provider, Secret, Timestamp};
use tug_testkit::{
    AGENT_HEADER, Account, AccountId, FakeAnthropic, Quota, RecordedRequest, Reply, Rule,
    SESSION_HEADER, Usage,
};

use program::{Folder, SANDBOX_EXEC, Served, TUG};

/// The client's own key. It is made up, and the fake does not know it, so
/// a request that carried it would be refused.
const CLIENT_KEY: &str = "made-up-key-the-fake-does-not-know";
const MODEL: &str = "claude-opus-5-5";
/// How long the client may run before it and `tug claude` are killed.
const RUN_LIMIT: Duration = Duration::from_secs(180);
/// The pool's one account, by its name in Tug and in the fake.
const POOL: &str = "pool";

const MAIN_MARK: &str = "tug-e4-main";
const SUBAGENT_MARK: &str = "tug-e4-subagent";
const MAIN_PROMPT: &str =
    "tug-e4-main: start one subagent with your subagent tool, then report what it said.";
const SUBAGENT_PROMPT: &str = "tug-e4-subagent: answer with the single word done.";
const SUBAGENT_ANSWER: &str = "tug-e4-subagent-done";
const FINAL_ANSWER: &str = "tug-e4: the subagent answered.";

/// The variables that switch off the client's traffic other than its turn.
const QUIET: [(&str, &str); 4] = [
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_TELEMETRY", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
];

/// The modules of `tug-proxy` that log a pass-through tunnel and a
/// forwarded request, as their lines name them.
const PASSED_ON: [&str; 3] = [
    " tug_proxy::tunnel:",
    " tug_proxy::forward:",
    " tug_proxy::connect:",
];

/// The installed Claude Code, started by `tug claude` in MITM mode, runs one
/// turn whose first reply calls the tool that starts a subagent. The
/// subagent answers, the main task reports its answer, and the client
/// prints it and exits 0. Every model request reached the fake on the
/// pool's account and none carried the client's key, the launch was
/// registered, its session filed under it and its end reported, a
/// subagent's request carries the subagent header and the main task's does
/// not, with one session header on both, and Tug saw no tunnel or forward
/// for any other host.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the installed Claude Code through tug claude, and needs claude on PATH and \
            macOS's sandbox-exec; it spends nothing (see the module comment)"]
async fn claude_code_completes_a_turn_with_a_subagent_through_tug_run() {
    let claude = claude_on_path();
    let (fake, pool) = fake_with_one_account().await;
    let folder = Folder::new();
    let profile = sandbox_profile(&folder);
    let bin = folder_with_claude(&folder, &claude);
    folder.configure(&config(&fake));
    let mut command = folder.serve_in(Some(&profile));
    command.env("TUG_LOG", "trace");
    let (served, listening) = Served::spawn(command).await;
    add_account(&listening.socket, &pool).await;

    let ran = run_claude(&folder, &profile, &bin).await;

    served.signal(Signal::SIGTERM);
    let exited = served.finish().await;
    let log: Vec<String> = exited.log.lines().map(str::to_owned).collect();
    let requests = fake.requests();
    let seen = Seen::of(&requests);
    report(&seen, &log, &pool);

    // First, so that a client stuck on a tunnel the sandbox refused still
    // names its host.
    stayed_on_this_machine(&log);
    let output = ran.unwrap_or_else(|| {
        panic!("tug claude ran past {RUN_LIMIT:?}; it and the client were killed")
    });
    assert_eq!(
        exited.status.code(),
        Some(0),
        "tug serve did not stop cleanly"
    );
    completed_with_the_scripted_answer(&output);
    served_by_the_pool(&requests, &pool);
    launch_registered_filed_and_ended(&log);
    roles_match_recorded_paths(&seen);
    no_secret_in(&[&exited.log, &output_text(&output)], &pool);
    record(&seen, &log);
}

// ------------------------------------------------------------- the setup

/// The `claude` the test's `PATH` finds first.
fn claude_on_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("claude"))
        .find(|file| {
            fs::metadata(file)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .expect("no claude on PATH: this test runs the installed Claude Code")
}

/// A folder of the test's own that holds `claude` alone, as a link to
/// `claude`, so that the client's `PATH` offers it nothing else.
fn folder_with_claude(folder: &Folder, claude: &Path) -> PathBuf {
    let bin = folder.path("bin");
    for made in [&bin, &folder.path("tmp"), &folder.path("work")] {
        fs::create_dir_all(made).unwrap();
    }
    std::os::unix::fs::symlink(claude, bin.join("claude")).unwrap();
    bin
}

/// The sandbox profile both processes run under, written into `folder`: every
/// outbound connection refused but those to this machine and to local sockets,
/// name lookups refused, the keychain's command refused, and the owner's Claude
/// Code login, settings shut.
fn sandbox_profile(folder: &Folder) -> PathBuf {
    let home = std::env::var("HOME").expect("the test's HOME names the owner's home");
    let profile = format!(
        r#"(version 1)
(allow default)
(deny network-outbound)
(allow network-outbound (remote ip "localhost:*"))
(allow network-outbound (remote unix-socket))
(deny network-outbound (remote unix-socket (path-literal "/private/var/run/mDNSResponder")))
(deny process-exec (literal "/usr/bin/security"))
(deny file-read* file-write* (subpath "{home}/.claude"))
(deny file-read* file-write* (literal "{home}/.claude.json"))
(deny file-read* file-write* (subpath "{home}/Library/Keychains"))
"#
    );
    let path = folder.path("egress.sb");
    fs::write(&path, profile).unwrap();
    path
}

/// The fake, with one account whose quota reads as a subscription's, and
/// the turn scripted.
async fn fake_with_one_account() -> (FakeAnthropic, Account) {
    let mut account = Account::new(POOL);
    // The reset times are fixed, as the fake has no clock.
    let usage = |utilization| {
        Some(Usage {
            utilization,
            resets_at: 1_800_000_000,
        })
    };
    account.quota = Quota {
        five_hour: usage(0.1),
        weekly: usage(0.2),
        fable_weekly: usage(0.3),
    };
    let fake = FakeAnthropic::start(vec![account.clone()]).await.unwrap();
    // The main task's first request calls the subagent tool it offers; the
    // subagent's request gets its answer; the main task's request that
    // carries that answer gets the last answer. Claude Code 2.1.332 starts
    // the subagent in the background: the main task's turn between gets
    // only a notice that it started, and the answer comes in a later turn.
    // Anything else gets the fake's default text.
    fake.script(Rule::built_from(
        |request| role_of(request) == Role::Main && !has_tool_result(request),
        call_the_subagent,
    ));
    fake.script(Rule::matching(
        |request| role_of(request) == Role::Subagent,
        Reply::Text(SUBAGENT_ANSWER.to_owned()),
    ));
    fake.script(Rule::matching(
        |request| role_of(request) == Role::Main && carries_the_subagents_answer(request),
        Reply::Text(FINAL_ANSWER.to_owned()),
    ));
    (fake, account)
}

/// Tug's config: the four test settings, with the fake as the upstream and
/// as the token endpoint, and no seed.
fn config(fake: &FakeAnthropic) -> String {
    let origin = fake.base_url();
    format!(
        "testing = true\n\n[proxy]\nport = 0\n\n[test]\nupstream = \"{origin}\"\n\
         allow_loopback = true\ntoken_endpoint = \"{origin}/v1/oauth/token\"\n"
    )
}

/// Adds the pool's account through the control API, with the fake's tokens.
async fn add_account(socket: &Path, account: &Account) {
    let added = tug_client::Client::new(socket)
        .add_account(&AddAccount {
            name: POOL.to_owned(),
            provider: Provider::Anthropic,
            auth_kind: tug_protocol::AuthKind::OAuth,
            credential: NewCredential {
                access_token: Secret::new(account.access_token.clone()),
                refresh_token: Some(Secret::new(account.refresh_token.clone())),
                expires_at: Timestamp::from_unix_millis(4_000_000_000_000).unwrap(),
                refresh_expires_at: None,
            },
            identity: None,
            plan: None,
            priority: None,
            routing: None,
            upstream: None,
        })
        .await
        .unwrap();
    assert_eq!(added.name.as_str(), POOL);
}

/// Kills a process group when dropped: `tug claude` and the client it started,
/// which shares its group. It runs on every path, a panic included.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            // A group that has ended is gone, and the failed kill is harmless.
            let _ = killpg(group, Signal::SIGKILL);
        }
    }
}

/// Runs `tug claude -- -p <prompt> --model claude-opus-5-5 --output-format
/// json` under the sandbox, with an environment built from nothing, in a
/// group of its own. At the time limit the group is killed and the run
/// gives `None`.
async fn run_claude(folder: &Folder, profile: &Path, bin: &Path) -> Option<Output> {
    let mut command = std::process::Command::new(SANDBOX_EXEC);
    command
        .arg("-f")
        .arg(profile)
        .arg(TUG)
        .args(["claude", "--", "-p", MAIN_PROMPT, "--model", MODEL])
        .args(["--output-format", "json"])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .envs(folder.vars())
        .env("TMPDIR", folder.path("tmp"))
        .env("ANTHROPIC_API_KEY", CLIENT_KEY)
        .envs(QUIET)
        .current_dir(folder.path("work"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut command = Command::from(command);
    command.kill_on_drop(true);
    let child = command.spawn().unwrap();
    let group = Group(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(Pid::from_raw),
    );
    // At the time limit the wait is dropped, and with it `tug claude`, which
    // `kill_on_drop` kills.
    let output = tokio::time::timeout(RUN_LIMIT, child.wait_with_output())
        .await
        .ok()
        .map(Result::unwrap);
    // Whatever the client left running in its group ends here.
    drop(group);
    output
}

// ------------------------------------------------------ the client's turn

fn is_messages(request: &RecordedRequest) -> bool {
    request.method == "POST" && request.path.split('?').next() == Some("/v1/messages")
}

/// The text of the first user message, its blocks joined.
fn first_user_text(body: &Value) -> String {
    let Some(first) = body["messages"].as_array().and_then(|m| m.first()) else {
        return String::new();
    };
    match &first["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => String::new(),
    }
}

/// Whether a request's messages hold the subagent's answer: in a tool
/// result when the subagent ran in the foreground, in a notice of the
/// finished task when it ran in the background. Only the subagent's reply
/// holds the text, so the first user message, which holds the main prompt,
/// cannot match.
fn carries_the_subagents_answer(request: &RecordedRequest) -> bool {
    let body = request.json().unwrap_or(Value::Null);
    body["messages"].as_array().is_some_and(|messages| {
        messages
            .iter()
            .any(|m| m.to_string().contains(SUBAGENT_ANSWER))
    })
}

fn has_tool_result(request: &RecordedRequest) -> bool {
    let body = request.json().unwrap_or(Value::Null);
    body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|m| {
            m["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
        })
    })
}

/// The tool that starts a subagent, among those a request offers: the one
/// whose input names a `subagent_type`.
fn subagent_tool(body: &Value) -> Option<&Value> {
    body["tools"].as_array()?.iter().find(|tool| {
        tool["input_schema"]["properties"]
            .as_object()
            .is_some_and(|properties| properties.contains_key("subagent_type"))
    })
}

/// The reply to the main task's first request: a call of the subagent tool
/// it offers, with every field its schema requires. A field this test does
/// not know is said in a text reply instead, which the client prints and
/// the test then shows.
fn call_the_subagent(request: &RecordedRequest) -> Reply {
    let body = request.json().unwrap_or(Value::Null);
    let Some(tool) = subagent_tool(&body) else {
        return Reply::Text("tug-e4: the request offered no subagent tool".to_owned());
    };
    let required: Vec<&str> = tool["input_schema"]["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut input = Map::new();
    for field in required.into_iter().chain(["subagent_type"]) {
        let value = match field {
            "description" => "Role check",
            "prompt" => SUBAGENT_PROMPT,
            "subagent_type" => "general-purpose",
            other => {
                return Reply::Text(format!(
                    "tug-e4: the subagent tool requires {other:?}, which this test does not fill"
                ));
            }
        };
        input.insert(field.to_owned(), Value::from(value));
    }
    Reply::ToolCall {
        name: tool["name"].as_str().unwrap_or_default().to_owned(),
        input: Value::Object(input),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    Main,
    Subagent,
    Helper,
    OtherPath,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Main => "main",
            Role::Subagent => "subagent",
            Role::Helper => "helper",
            Role::OtherPath => "other path",
        }
    }
}

/// A request's role: the subagent's names the subagent's prompt first, the
/// main task's names the main prompt first and offers the subagent tool,
/// and any other request to the messages path is the client's own helper.
fn role_of(request: &RecordedRequest) -> Role {
    if !is_messages(request) {
        return Role::OtherPath;
    }
    let body = request.json().unwrap_or(Value::Null);
    let first = first_user_text(&body);
    if first.contains(SUBAGENT_MARK) {
        Role::Subagent
    } else if first.contains(MAIN_MARK) && subagent_tool(&body).is_some() {
        Role::Main
    } else {
        Role::Helper
    }
}

// ------------------------------------------------------------ what it did

/// The fake's requests by role, in the order received.
struct Seen<'r> {
    by_role: Vec<(Role, &'r RecordedRequest)>,
}

impl<'r> Seen<'r> {
    fn of(requests: &'r [RecordedRequest]) -> Seen<'r> {
        Seen {
            by_role: requests.iter().map(|r| (role_of(r), r)).collect(),
        }
    }

    fn all(&self, role: Role) -> impl Iterator<Item = &'r RecordedRequest> + '_ {
        self.by_role
            .iter()
            .filter(move |(have, _)| *have == role)
            .map(|(_, request)| *request)
    }

    fn first(&self, role: Role) -> Option<&'r RecordedRequest> {
        self.all(role).next()
    }

    /// Every distinct method and path.
    fn paths(&self) -> BTreeSet<(String, String)> {
        self.by_role
            .iter()
            .map(|(_, r)| (r.method.clone(), r.path.clone()))
            .collect()
    }

    /// The client's version: the first `x.y.z` in the `user-agent` of the
    /// main task's first request. Nothing else of the header is kept.
    fn client(&self) -> String {
        let agent = self
            .first(Role::Main)
            .and_then(|r| r.header("user-agent"))
            .unwrap_or_default();
        agent
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .find(|part| {
                let numbers: Vec<&str> = part.split('.').collect();
                numbers.len() == 3 && numbers.iter().all(|n| !n.is_empty())
            })
            .unwrap_or("unknown")
            .to_owned()
    }
}

fn header_names(request: Option<&RecordedRequest>) -> BTreeSet<String> {
    request
        .map(|r| r.headers.iter().map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

/// The value of `name=` in a log line, up to the next space.
fn field(line: &str, name: &str) -> Option<String> {
    let at = line.find(name)? + name.len();
    line[at..].split_whitespace().next().map(str::to_owned)
}

/// The hosts of every pass-through tunnel and forwarded request the log
/// names, refused or not.
fn passed_on(log: &[String]) -> BTreeSet<String> {
    log.iter()
        .filter(|line| PASSED_ON.iter().any(|module| line.contains(module)))
        .map(|line| {
            field(line, "target=")
                .or_else(|| field(line, "host="))
                .unwrap_or_else(|| format!("(no host named) {line}"))
        })
        .collect()
}

/// The protocol the client chose inside the tunnel. Tug serves HTTP/2 there
/// only when ALPN chose it, and the `h2` crate then logs each frame at
/// debug level and below; with HTTP/1.1 nothing of it is logged. The
/// secret search checks that an HTTP/2 tunnel leaves these lines.
fn protocol(log: &[String]) -> &'static str {
    if log.iter().any(|line| line.contains(" h2::")) {
        "HTTP/2"
    } else {
        "HTTP/1.1"
    }
}

/// How many tunnels closed because their TLS handshake failed or took too
/// long.
fn failed_handshakes(log: &[String]) -> usize {
    log.iter()
        .filter(|line| line.contains("a tunnel closed before its TLS handshake ended"))
        .filter(|line| line.contains("why=Handshake") || line.contains("why=Slow"))
        .count()
}

/// Prints what the run showed, before any check, so a failed run shows it
/// too. Header names only, never a value.
fn report(seen: &Seen<'_>, log: &[String], pool: &Account) {
    println!("client: {}", seen.client());
    println!("protocol inside the tunnel: {}", protocol(log));
    println!("TLS handshakes that failed: {}", failed_handshakes(log));
    let modules: BTreeSet<&str> = log
        .iter()
        .filter_map(|line| line.split_whitespace().find(|word| word.ends_with(':')))
        .filter(|word| word.contains("::") || word.starts_with("tug"))
        .collect();
    println!("log: {} lines, from {modules:?}", log.len());
    println!("requests in order:");
    let bearer = format!("Bearer {}", pool.access_token);
    for (index, (role, request)) in seen.by_role.iter().enumerate() {
        let credential = match request.header("authorization") {
            None => "no credential",
            Some(sent) if sent == bearer => "the pool's token",
            Some(_) => "another credential",
        };
        println!(
            "  {index:>2} {:<10} {} {} ({credential})",
            role.name(),
            request.method,
            request.path
        );
    }
    let main = header_names(seen.first(Role::Main));
    let subagent = header_names(seen.first(Role::Subagent));
    println!("\n| header | main task | subagent |\n|---|---|---|");
    for name in main.union(&subagent) {
        let has = |names: &BTreeSet<String>| if names.contains(name) { "yes" } else { "" };
        println!("| {name} | {} | {} |", has(&main), has(&subagent));
    }
}

// ----------------------------------------------------------------- checks

/// No pass-through tunnel and no forward, which would have gone to a host
/// other than the intercepted one.
fn stayed_on_this_machine(log: &[String]) {
    let hosts = passed_on(log);
    assert!(
        hosts.is_empty(),
        "Tug saw a tunnel or a forwarded request for another host: {hosts:?}"
    );
}

/// What `tug claude` printed and wrote to standard error, as text.
fn output_text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The client, and with it `tug claude`, exited 0 and printed the scripted
/// answer as its result.
fn completed_with_the_scripted_answer(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result: Option<Value> = serde_json::from_str(stdout.trim()).ok();
    let shown = || {
        format!(
            "exit: {}\nstdout: {stdout}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
    };
    assert_eq!(output.status.code(), Some(0), "{}", shown());
    let result = result.unwrap_or_else(|| panic!("the client printed no JSON:\n{}", shown()));
    assert_eq!(result["is_error"], false, "{}", shown());
    assert_eq!(result["result"], FINAL_ANSWER, "{}", shown());
}

/// Every model request reached the fake on the pool's account with its
/// token, no request carried the client's key, and no request carried a
/// credential the test did not give. Values are compared and never shown.
fn served_by_the_pool(requests: &[RecordedRequest], pool: &Account) {
    let bearer = format!("Bearer {}", pool.access_token);
    let account = AccountId::new(POOL);
    assert!(requests.iter().any(is_messages), "no model request came");
    for (index, request) in requests.iter().enumerate() {
        let what = format!("request {index}, {} {}", request.method, request.path);
        let carries_key = request
            .headers
            .iter()
            .any(|(_, value)| value.contains(CLIENT_KEY))
            || String::from_utf8_lossy(&request.body).contains(CLIENT_KEY);
        assert!(!carries_key, "{what} carried the client's key");
        let credential = request.header("authorization");
        if is_messages(request) {
            assert!(
                credential == Some(bearer.as_str()) && request.account.as_ref() == Some(&account),
                "{what} was not sent on the pool's account"
            );
        } else {
            assert!(
                credential.is_none_or(|sent| sent == bearer),
                "{what} carried a credential the test did not give"
            );
        }
    }
}

/// The text between `start` and the first `end` after it in `line`.
fn between<'l>(line: &'l str, start: &str, end: &str) -> Option<&'l str> {
    let from = line.find(start)? + start.len();
    let to = from + line[from..].find(end)?;
    Some(&line[from..to])
}

/// The server's log names the launch when it was registered, files the
/// session under it, and records its end with code 0.
fn launch_registered_filed_and_ended(log: &[String]) {
    let line = |needle: &str| {
        log.iter()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("the log has no line with {needle}"))
    };
    let registered = line("LaunchRegistered");
    let id = between(registered, "LaunchId(", ")").unwrap();
    let launch = format!("launch: Some(LaunchId({id}))");
    let sessions: Vec<&String> = log.iter().filter(|l| l.contains("SessionSeen")).collect();
    assert!(!sessions.is_empty(), "no session was seen");
    assert!(
        sessions.iter().all(|seen| seen.contains(&launch)),
        "a session was not filed under launch {id}: {sessions:?}"
    );
    let ended = line("LaunchEnded");
    let end = format!("launch: LaunchId({id}), exit: Exit {{ code: Some(0), signal: None }}");
    assert!(ended.contains(&end), "{ended}");
}

/// A subagent's request carries the subagent header and the main task's
/// does not, and both carry the same session header.
fn roles_match_recorded_paths(seen: &Seen<'_>) {
    let main: Vec<&RecordedRequest> = seen.all(Role::Main).collect();
    let subagent: Vec<&RecordedRequest> = seen.all(Role::Subagent).collect();
    assert!(
        main.len() >= 2,
        "the main task did not come back after the subagent"
    );
    assert!(!subagent.is_empty(), "the subagent never sent a request");
    assert!(
        main.iter().all(|r| r.header(AGENT_HEADER).is_none()),
        "a main-task request carries {AGENT_HEADER}"
    );
    assert!(
        subagent.iter().all(|r| r.header(AGENT_HEADER).is_some()),
        "a subagent request lacks {AGENT_HEADER}"
    );
    let session = main[0].header(SESSION_HEADER);
    assert!(session.is_some(), "the main task sent no {SESSION_HEADER}");
    assert!(
        main.iter()
            .chain(&subagent)
            .all(|r| r.header(SESSION_HEADER) == session),
        "the session header differs between the main task and the subagent"
    );
}

/// None of the pool's tokens and not the client's key is in `texts`.
fn no_secret_in(texts: &[&str], pool: &Account) {
    let secrets = [
        ("the pool's access token", pool.access_token.as_str()),
        ("the pool's refresh token", pool.refresh_token.as_str()),
        ("the client's key", CLIENT_KEY),
    ];
    for (name, secret) in secrets {
        assert!(
            texts.iter().all(|text| !text.contains(secret)),
            "{name} is in what tug serve or tug claude wrote"
        );
    }
}

// --------------------------------------------------------- the fixture

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/anthropic/claude-code-through-tug.json")
}

/// The fixture's list at `key`, when it was recorded from `client`.
fn kept(old: &Value, client: &str, key: &str) -> Vec<Value> {
    if old["client"] != client {
        return Vec::new();
    }
    old[key].as_array().cloned().unwrap_or_default()
}

/// Saves what the run showed, merged with what earlier runs of the same
/// client version saved: the distinct methods and paths, and the header
/// names of the main task's first request and of the subagent's first
/// request. The home folder and the user name are scrubbed.
fn record(seen: &Seen<'_>, log: &[String]) {
    let path = fixture_path();
    let client = seen.client();
    let old: Value = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let mut paths: BTreeSet<(String, String)> = seen.paths();
    for kept in kept(&old, &client, "paths") {
        let field = |name: &str| kept[name].as_str().unwrap_or_default().to_owned();
        paths.insert((field("method"), field("path")));
    }
    let names = |key: &str, role: Role| -> Vec<String> {
        let mut names = header_names(seen.first(role));
        names.extend(
            kept(&old, &client, key)
                .iter()
                .filter_map(|name| name.as_str().map(str::to_owned)),
        );
        names.into_iter().collect()
    };
    let fixture = json!({
        "source": "Recorded by crates/tug/tests/claude_code.rs: the installed Claude Code, started by tug claude in MITM mode, sent through tug serve to the fake provider, which answered for the intercepted host. The client had an API key, -p and --model claude-opus-5-5, and its first reply called the tool that starts a subagent. Every distinct method and path the fake received, and the header names of the main task's first request and of the subagent's first request as they reached the fake, after Tug put the pool's account in place of the client's key; merged across runs of one client version. No header value and no body text.",
        "client": client,
        "protocol_inside_the_tunnel": protocol(log),
        "paths": paths.iter().map(|(method, path)| json!({"method": method, "path": path})).collect::<Vec<_>>(),
        "main_task_header_names": names("main_task_header_names", Role::Main),
        "subagent_header_names": names("subagent_header_names", Role::Subagent),
    });
    let mut text = serde_json::to_string_pretty(&fixture).unwrap();
    if let Ok(home) = std::env::var("HOME") {
        text = text.replace(&home, "~");
    }
    if let Ok(user) = std::env::var("USER")
        && user.len() >= 3
    {
        text = text.replace(&user, "<user>");
    }
    fs::write(&path, text + "\n").unwrap();
    println!("wrote {}", path.display());
}
