//! Ignored integration checks running the installed Claude Code CLI against [`FakeAnthropic`](tug_testkit::FakeAnthropic).
//!
//! Both tests are ignored because they require a locally installed `claude`
//! binary on `PATH` (tested with version 2.1.332). They spend no real quota
//! because all traffic points at the local fake on `127.0.0.1`.
//!
//! Run them with `cargo test -p tug-testkit -- --ignored --nocapture`.
//!
//! How the client is started, so that nothing of the session running the tests
//! leaks into it and nothing it sends leaves the machine: its environment
//! starts empty and gets `PATH`, `HOME` and `TMPDIR` from the test's, and
//! nothing else of it. It is then given the fake as `ANTHROPIC_BASE_URL`, a
//! made-up key the fake knows, a fresh `CLAUDE_CONFIG_DIR` so `~/.claude` is
//! never read or written, and a proxy on a closed local port with the fake's
//! address exempt, so a request to any other host fails on this machine. It
//! runs in a fresh working folder, with `-p` and `--model claude-opus-5-5`,
//! never interactively, and is killed when it runs past its time limit.
//!
//! Claude Code 2.1.332 still tries `CONNECT api.anthropic.com:443` once per
//! turn, and the closed proxy port is what stops it. After every run the test
//! checks that the port still refuses a connection and that the fake received
//! only the requests the check expects, and fails loudly when either is not so.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::process::Command;
use tokio::sync::Mutex;
use tug_testkit::{Account, AccountId, FakeAnthropic, Quota, RecordedRequest, Reply, Rule, Usage};

/// The key the client is given. It is made up, and only the fake knows it.
const CLIENT_KEY: &str = "fake-key-for-claude-code";
const MODEL: &str = "claude-opus-5-5";
const RUN_LIMIT: Duration = Duration::from_secs(180);

const MAIN_PROMPT: &str =
    "tug-role-check-main: start one subagent with your subagent tool, then report what it said.";
const SUBAGENT_PROMPT: &str = "tug-role-check-subagent: answer with the single word done.";
const MAIN_MARK: &str = "tug-role-check-main";
const SUBAGENT_MARK: &str = "tug-role-check-subagent";

/// One client at a time: the two checks share the paths fixture, and two
/// clients side by side would make their timing harder to read.
static CLIENT: Mutex<()> = Mutex::const_new(());

/// The variables of the test's environment that the client gets. Everything
/// else it is given is set by [`Client::command`].
const PASSED_THROUGH: [&str; 3] = ["PATH", "HOME", "TMPDIR"];

/// A Claude Code with its own empty configuration folder and working folder,
/// and a proxy port that nothing listens on.
struct Client {
    config: TempDir,
    work: TempDir,
    proxy_port: u16,
}

impl Client {
    fn new() -> Client {
        Client {
            config: tempfile::Builder::new()
                .prefix("tug-claude-config-")
                .tempdir()
                .unwrap(),
            work: tempfile::Builder::new()
                .prefix("tug-claude-work-")
                .tempdir()
                .unwrap(),
            proxy_port: closed_port(),
        }
    }

    fn command(&self, base_url: &str) -> Command {
        let closed = format!("http://127.0.0.1:{}", self.proxy_port);
        let mut command = Command::new("claude");
        command.env_clear();
        for name in PASSED_THROUGH {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("ANTHROPIC_BASE_URL", base_url)
            .env("ANTHROPIC_API_KEY", CLIENT_KEY)
            .env("CLAUDE_CONFIG_DIR", self.config.path())
            .env("HTTPS_PROXY", &closed)
            .env("HTTP_PROXY", &closed)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            .current_dir(self.work.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Runs the client to its end, or kills it at the time limit, and then
    /// checks that it stayed on this machine.
    async fn run(&self, fake: &FakeAnthropic, args: &[&str]) -> Output {
        let before = fake.requests().len();
        let child = self.command(&fake.base_url()).args(args).spawn().unwrap();
        // On the time limit the wait is dropped, and with it the child, which
        // `kill_on_drop` kills.
        let output = match tokio::time::timeout(RUN_LIMIT, child.wait_with_output()).await {
            Ok(output) => output.unwrap(),
            Err(_) => panic!("claude {args:?} ran past {RUN_LIMIT:?} and was killed"),
        };
        self.check_it_stayed_here(&fake.requests()[before..]);
        output
    }

    /// The closed proxy port is the only thing between the client's
    /// `CONNECT api.anthropic.com:443` and the network. If something listens
    /// there now, that attempt may have gone through. And the fake must have
    /// received only `POST /v1/messages` with the made-up key: anything else
    /// means the client's traffic changed and has to be looked at again.
    fn check_it_stayed_here(&self, received: &[RecordedRequest]) {
        let port = self.proxy_port;
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(error) => panic!(
                "the client reached for the network: the proxy port {port} that should refuse \
                 it did not refuse a connection, it failed with {error}"
            ),
            Ok(_) => panic!(
                "the client reached for the network: something listens on the proxy port \
                 {port} that should refuse it, so its CONNECT may have gone through"
            ),
        }
        for request in received {
            let expected = request.method == "POST"
                && request.path == "/v1/messages?beta=true"
                && request.header("x-api-key") == Some(CLIENT_KEY);
            assert!(
                expected,
                "the client reached past what this check expects: the fake received {} {} \
                 with headers {:?}",
                request.method,
                request.path,
                request
                    .headers
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// Runs `claude -p <prompt> --model claude-opus-5-5 --output-format json`
    /// with `extra` arguments, and returns the client's result.
    async fn turn(&self, fake: &FakeAnthropic, prompt: &str, extra: &[&str]) -> Value {
        let mut args = vec!["-p", prompt, "--model", MODEL, "--output-format", "json"];
        args.extend_from_slice(extra);
        let output = self.run(fake, &args).await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let result: Option<Value> = serde_json::from_str(stdout.trim()).ok();
        match result {
            Some(result) if output.status.success() => result,
            Some(_) | None => panic!(
                "claude {args:?} failed with {}\nstdout: {stdout}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }
}

/// A port on `127.0.0.1` that nothing listens on: bound by the system, then
/// let go.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// The fake with one account, whose access token is the client's key.
async fn fake_for_the_client() -> FakeAnthropic {
    let mut account = Account::new("client");
    account.access_token = CLIENT_KEY.to_owned();
    // A plausible quota, so the client sees the headers it would see from a
    // subscription. The reset times are fixed, as the fake has no clock.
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
    FakeAnthropic::start(vec![account]).await.unwrap()
}

fn target_dir() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .unwrap()
        .to_owned()
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/anthropic")
}

/// Writes JSON with the home folder and the user name replaced, so that no
/// capture names this machine's user.
fn write_scrubbed(path: &Path, value: &Value) {
    let mut text = serde_json::to_string_pretty(value).unwrap();
    if let Ok(home) = std::env::var("HOME") {
        text = text.replace(&home, "~");
    }
    if let Ok(user) = std::env::var("USER")
        && !user.is_empty()
    {
        text = text.replace(&user, "<user>");
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text + "\n").unwrap();
}

fn messages_requests(requests: &[RecordedRequest]) -> impl Iterator<Item = &RecordedRequest> {
    requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.split('?').next() == Some("/v1/messages"))
}

/// Adds the paths the client asked for to the fixture of startup paths. The
/// fixture keeps the paths of every run with the same client version.
fn record_paths(version: &str, requests: &[RecordedRequest]) {
    let path = fixture_dir().join("claude-code-startup-paths.json");
    let mut paths = BTreeSet::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let old: Value = serde_json::from_str(&text).unwrap();
        if old["client"] == version {
            for seen in old["paths"].as_array().unwrap() {
                let field = |name: &str| seen[name].as_str().unwrap().to_owned();
                paths.insert((field("method"), field("path")));
            }
        }
    }
    paths.extend(requests.iter().map(|r| (r.method.clone(), r.path.clone())));
    let fixture = json!({
        "source": "Recorded by crates/tug-testkit/tests/real_client.rs: every distinct method and path Claude Code requested against the fake provider. The client ran with ANTHROPIC_BASE_URL pointed at the fake, an API key, -p and --model claude-opus-5-5. The fake answers a path other than POST /v1/messages, POST /v1/oauth/token and GET /api/oauth/profile with a 404.",
        "client": version,
        "paths": paths.iter().map(|(method, path)| json!({"method": method, "path": path})).collect::<Vec<_>>(),
    });
    write_scrubbed(&path, &fixture);
}

async fn client_version() -> String {
    let client = Client::new();
    let mut command = client.command("http://127.0.0.1:9");
    command.arg("--version");
    let output = tokio::time::timeout(RUN_LIMIT, command.output())
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// --------------------------------------------------------- role detection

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

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn has_tool_result(body: &Value) -> bool {
    body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|m| {
            m["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
        })
    })
}

/// The tool that starts a subagent, found in the tools a request offers: the
/// one whose input names a `subagent_type`.
fn subagent_tool(body: &Value) -> Option<Value> {
    body["tools"]
        .as_array()?
        .iter()
        .find(|tool| {
            tool["input_schema"]["properties"]
                .as_object()
                .is_some_and(|properties| properties.contains_key("subagent_type"))
        })
        .cloned()
}

/// The input for the subagent tool, built from its schema: every required
/// field, and the subagent type.
fn subagent_input(tool: &Value) -> Value {
    let mut input = Map::new();
    let required: Vec<&str> = tool["input_schema"]["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for field in required.iter().copied().chain(["subagent_type"]) {
        let value = match field {
            "description" => "Role check",
            "prompt" => SUBAGENT_PROMPT,
            "subagent_type" => "general-purpose",
            other => panic!("the subagent tool requires {other:?}, which this check does not know"),
        };
        input.insert(field.to_owned(), Value::from(value));
    }
    Value::Object(input)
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

fn role_of(request: &RecordedRequest, tool: &str) -> Role {
    if request.path.split('?').next() != Some("/v1/messages") {
        return Role::OtherPath;
    }
    let body = request.json().unwrap_or(Value::Null);
    let first = first_user_text(&body);
    if first.contains(SUBAGENT_MARK) {
        Role::Subagent
    } else if first.contains(MAIN_MARK) && tool_names(&body).iter().any(|t| t == tool) {
        Role::Main
    } else {
        Role::Helper
    }
}

/// A body with its message text, system prompt text and tool descriptions
/// replaced by their lengths in characters.
fn redacted_body(body: &Value) -> Value {
    let Some(fields) = body.as_object() else {
        return json!({"not_json_length": body.to_string().len()});
    };
    let mut out = Map::new();
    for (name, value) in fields {
        let kept = match name.as_str() {
            "messages" | "system" => redact_text(value),
            "tools" => redact_tools(value),
            _ => value.clone(),
        };
        out.insert(name.clone(), kept);
    }
    Value::Object(out)
}

fn text_length(text: &str) -> Value {
    json!({"length": text.chars().count()})
}

/// Replaces every string that holds text with its length. Keys that name a
/// kind or an ID are kept.
fn redact_text(value: &Value) -> Value {
    const KEPT: [&str; 6] = ["type", "role", "id", "tool_use_id", "name", "cache_control"];
    match value {
        Value::String(text) => text_length(text),
        Value::Array(items) => Value::Array(items.iter().map(redact_text).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, field)| {
                    let kept = if KEPT.contains(&key.as_str()) {
                        field.clone()
                    } else {
                        redact_text(field)
                    };
                    (key.clone(), kept)
                })
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
}

fn redact_tools(tools: &Value) -> Value {
    let Some(tools) = tools.as_array() else {
        return tools.clone();
    };
    let summary = tools.iter().map(|tool| {
        let mut out = Map::new();
        for key in ["name", "type"] {
            if let Some(value) = tool.get(key) {
                out.insert(key.to_owned(), value.clone());
            }
        }
        let length = |key: &str| tool.get(key).map(|v| Value::from(v.to_string().len()));
        out.insert(
            "description_length".to_owned(),
            length("description").unwrap_or(Value::Null),
        );
        out.insert(
            "input_schema_length".to_owned(),
            length("input_schema").unwrap_or(Value::Null),
        );
        Value::Object(out)
    });
    Value::Array(summary.collect())
}

fn capture(request: &RecordedRequest, role: Role, run: &str) -> Value {
    let body = request.json().map_or_else(
        || json!({"not_json_length": request.body.len()}),
        |body| redacted_body(&body),
    );
    json!({
        "run": run,
        "role": role.name(),
        "account": request.account.as_ref().map(AccountId::as_str),
        "method": request.method,
        "path": request.path,
        "headers": request.headers,
        "body": body,
    })
}

/// What a role's requests say for one header or field, in full: absent, one
/// value for all of them, or a count of values.
fn cell(values: &[Option<String>]) -> String {
    if values.is_empty() {
        return "(no request)".to_owned();
    }
    let present: BTreeSet<&String> = values.iter().flatten().collect();
    let absent = values.iter().filter(|v| v.is_none()).count();
    let shown = match present.len() {
        0 => return "absent".to_owned(),
        1 => present
            .iter()
            .next()
            .map_or(String::new(), |v| (*v).clone()),
        n => format!("{n} values"),
    };
    if absent > 0 {
        format!("{shown} (absent in {absent})")
    } else {
        shown
    }
}

const WIDTH: usize = 44;

fn short(value: &str) -> String {
    if value.chars().count() <= WIDTH {
        value.to_owned()
    } else {
        format!("{}…", value.chars().take(WIDTH - 1).collect::<String>())
    }
}

/// A body field summarized for the table: the message count, the length of
/// each system block, the tool names, and other fields as they are.
fn field_summary(name: &str, value: &Value) -> String {
    let items = value.as_array().map_or(&[][..], Vec::as_slice);
    match name {
        "messages" => format!("{} messages", items.len()),
        "system" => {
            let lengths: Vec<String> = items
                .iter()
                .map(|block| {
                    block["text"]
                        .as_str()
                        .map_or(0, |t| t.chars().count())
                        .to_string()
                })
                .collect();
            format!("blocks of {} chars", lengths.join(", "))
        }
        "tools" => {
            let names: Vec<&str> = items
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect();
            format!("{} tools: {}", names.len(), names.join(", "))
        }
        _ => value.to_string(),
    }
}

type Rows = BTreeMap<String, BTreeMap<Role, Vec<Option<String>>>>;

/// Prints one row for each name, cut short, then in full every row that
/// differs and had to be cut.
fn print_table(title: &str, roles: &[Role], rows: &Rows) {
    println!("\n{title}");
    let header: Vec<String> = roles.iter().map(|r| r.name().to_owned()).collect();
    println!("| differs | name | {} |", header.join(" | "));
    println!("|---|---|{}", "---|".repeat(roles.len()));
    let mut in_full = Vec::new();
    for (name, by_role) in rows {
        let cells: Vec<String> = roles
            .iter()
            .map(|role| cell(by_role.get(role).map_or(&[][..], Vec::as_slice)))
            .collect();
        // A role that sent nothing neither agrees nor differs.
        let seen: BTreeSet<&String> = cells.iter().filter(|c| *c != "(no request)").collect();
        let differs = seen.len() > 1;
        let shown: Vec<String> = cells.iter().map(|c| short(c)).collect();
        println!(
            "| {} | {name} | {} |",
            if differs { "yes" } else { "" },
            shown.join(" | ")
        );
        if differs && cells.iter().any(|c| c.chars().count() > WIDTH) {
            in_full.push((name, cells));
        }
    }
    for (name, cells) in in_full {
        println!("\n{name}, in full:");
        for (role, cell) in roles.iter().zip(cells) {
            println!("  {}: {cell}", role.name());
        }
    }
}

/// Fills one table row per header name and one per top-level body field,
/// with what each role's requests carried.
fn tabulate(requests: &[(Role, &RecordedRequest)], roles: &[Role]) -> (Rows, Rows) {
    let mut header_names = BTreeSet::new();
    let mut field_names = BTreeSet::new();
    for (_, request) in requests {
        header_names.extend(request.headers.iter().map(|(name, _)| name.clone()));
        if let Some(Value::Object(fields)) = request.json() {
            field_names.extend(fields.keys().cloned());
        }
    }
    let mut headers = Rows::new();
    let mut fields = Rows::new();
    for &(role, request) in requests.iter().filter(|(role, _)| roles.contains(role)) {
        for name in &header_names {
            let value = request.header(name).map(str::to_owned);
            headers
                .entry(name.clone())
                .or_default()
                .entry(role)
                .or_default()
                .push(value);
        }
        let body = request.json().unwrap_or(Value::Null);
        for name in &field_names {
            let value = body.get(name).map(|value| field_summary(name, value));
            fields
                .entry(name.clone())
                .or_default()
                .entry(role)
                .or_default()
                .push(value);
        }
    }
    (headers, fields)
}

/// Verifies which headers and body fields distinguish main-task, subagent, and helper requests.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the installed Claude Code against the fake; see the module comment"]
async fn role_marks_of_main_task_subagent_and_helpers() {
    let _one_client = CLIENT.lock().await;
    let version = client_version().await;
    println!("client: {version}");

    // A first turn answered with plain text shows which tools the client
    // offers, and so the name and input of the one that starts a subagent.
    let fake = fake_for_the_client().await;
    Client::new()
        .turn(&fake, "tug-role-check-main: say hello.", &[])
        .await;
    let discovery = fake.requests();
    let tool = messages_requests(&discovery)
        .find_map(|r| r.json().and_then(|body| subagent_tool(&body)))
        .expect("no request offered a tool with a subagent_type");
    let tool_name = tool["name"].as_str().unwrap().to_owned();
    let input = subagent_input(&tool);
    println!(
        "subagent tool: {tool_name}, required input: {}",
        tool["input_schema"]["required"]
    );
    println!("input sent: {input}");

    // The main task's first request calls the subagent tool, and all other
    // requests (including the subagent) receive the default text reply.
    let fake = fake_for_the_client().await;
    let name = tool_name.clone();
    fake.script(Rule::matching(
        move |request| {
            let body = request.json().unwrap_or(Value::Null);
            first_user_text(&body).contains(MAIN_MARK)
                && !first_user_text(&body).contains(SUBAGENT_MARK)
                && tool_names(&body).contains(&name)
                && !has_tool_result(&body)
        },
        Reply::ToolCall {
            name: tool_name.clone(),
            input,
        },
    ));
    let result = Client::new().turn(&fake, MAIN_PROMPT, &[]).await;
    println!("client result: {}", result["result"]);
    let scripted = fake.requests();

    let mut everything: Vec<(Role, &RecordedRequest, &str)> = Vec::new();
    everything.extend(
        discovery
            .iter()
            .map(|r| (role_of(r, &tool_name), r, "discovery")),
    );
    everything.extend(
        scripted
            .iter()
            .map(|r| (role_of(r, &tool_name), r, "scripted")),
    );
    let captures: Vec<Value> = everything
        .iter()
        .map(|&(role, r, run)| capture(r, role, run))
        .collect();
    let path = target_dir().join("captures/roles.json");
    write_scrubbed(
        &path,
        &json!({
            "client": version,
            "subagent_tool": tool_name,
            "note": "Message text, system prompt text and tool descriptions are replaced by their lengths. The key is made up.",
            "requests": captures,
        }),
    );
    println!("wrote {}", path.display());

    println!("\nrequests of the scripted turn, in order:");
    for (index, request) in scripted.iter().enumerate() {
        let role = role_of(request, &tool_name);
        let body = request.json().unwrap_or(Value::Null);
        let kinds: Vec<String> = body["messages"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|m| {
                let blocks = m["content"].as_array().map_or(&[][..], Vec::as_slice);
                let types: Vec<&str> = blocks.iter().filter_map(|b| b["type"].as_str()).collect();
                format!("{}[{}]", m["role"].as_str().unwrap_or("?"), types.join(","))
            })
            .collect();
        println!(
            "  {index:>2} {:<10} {} {} messages: {}",
            role.name(),
            request.method,
            request.path,
            kinds.join(" ")
        );
    }
    // The table is of the scripted turn alone: one session, every role in it.
    let roles = [Role::Main, Role::Subagent, Role::Helper];
    let messages: Vec<(Role, &RecordedRequest)> = everything
        .iter()
        .filter(|&&(_, _, run)| run == "scripted")
        .map(|&(role, r, _)| (role, r))
        .collect();
    let count = |want: Role| messages.iter().filter(|(role, _)| *role == want).count();
    println!(
        "\nrequests of the scripted turn by role: main {}, subagent {}, helper {}, other paths {}",
        count(Role::Main),
        count(Role::Subagent),
        count(Role::Helper),
        count(Role::OtherPath)
    );
    let (headers, fields) = tabulate(&messages, &roles);
    print_table("Headers by role (POST /v1/messages)", &roles, &headers);
    print_table("Top-level body fields by role", &roles, &fields);

    let all: Vec<RecordedRequest> = discovery.iter().chain(&scripted).cloned().collect();
    record_paths(&version, &all);

    assert!(
        count(Role::Subagent) >= 1,
        "the subagent never sent a request"
    );
    assert!(
        count(Role::Main) >= 2,
        "the main task did not come back after the subagent"
    );
}

// ------------------------------------------------ session resume and fork

/// The headers whose name holds "session", with their values.
fn session_headers(request: &RecordedRequest) -> Vec<(String, String)> {
    request
        .headers
        .iter()
        .filter(|(name, _)| name.contains("session"))
        .cloned()
        .collect()
}

/// Verifies how the client's session header behaves across `--resume` and `--fork-session`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs the installed Claude Code against the fake; see the module comment"]
async fn session_id_across_resume_and_fork() {
    let _one_client = CLIENT.lock().await;
    let version = client_version().await;
    let fake = fake_for_the_client().await;
    let client = Client::new();

    let mut runs: Vec<(&str, Value, usize)> = Vec::new();
    let first = client
        .turn(&fake, "tug-session-check: first turn.", &[])
        .await;
    let id = first["session_id"].as_str().unwrap().to_owned();
    runs.push(("start", first, fake.requests().len()));
    let resumed = client
        .turn(&fake, "tug-session-check: resumed.", &["--resume", &id])
        .await;
    runs.push(("resume", resumed, fake.requests().len()));
    let forked = client
        .turn(
            &fake,
            "tug-session-check: forked.",
            &["--resume", &id, "--fork-session"],
        )
        .await;
    runs.push(("fork", forked, fake.requests().len()));

    let requests = fake.requests();
    let mut rows = Vec::new();
    let mut by_run: Vec<(&str, String, BTreeSet<String>)> = Vec::new();
    let mut start = 0;
    for (run, result, end) in &runs {
        let mut seen = BTreeSet::new();
        for request in &requests[start..*end] {
            let headers = session_headers(request);
            seen.extend(
                headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}")),
            );
            rows.push(json!({"run": run, "method": request.method, "path": request.path, "session_headers": headers}));
        }
        let reported = result["session_id"].as_str().unwrap_or_default().to_owned();
        by_run.push((run, reported, seen));
        start = *end;
    }
    let path = target_dir().join("captures/session-id.json");
    let reported: Vec<Value> = by_run
        .iter()
        .map(|(run, id, _)| json!({"run": run, "session_id_reported_by_client": id}))
        .collect();
    write_scrubbed(
        &path,
        &json!({"client": version, "runs": reported, "requests": rows}),
    );
    println!("client: {version}\nwrote {}", path.display());

    println!("\n| run | session ID the client reported | session headers it sent |");
    println!("|---|---|---|");
    for (run, reported, seen) in &by_run {
        let seen: Vec<&str> = seen.iter().map(String::as_str).collect();
        println!("| {run} | {reported} | {} |", seen.join("; "));
    }
    let header_values = |index: usize| by_run[index].2.clone();
    let kept_on_resume = header_values(0) == header_values(1);
    let kept_on_fork = header_values(0) == header_values(2);
    println!(
        "\nsame session header on resume: {}",
        if kept_on_resume { "yes" } else { "no" }
    );
    println!(
        "same session header on fork: {}",
        if kept_on_fork { "yes" } else { "no" }
    );

    record_paths(&version, &requests);
    assert!(
        by_run.iter().all(|(_, _, seen)| !seen.is_empty()),
        "a run sent no session header"
    );
}
