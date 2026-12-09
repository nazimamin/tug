//! The secret search: no token a test makes reaches a log line, an event or
//! a reply of the built program, run at its most verbose log level.
//!
//! Every token the test makes carries the mark `tugmark7q`: the pool's
//! tokens and the rotated ones, which the fake makes from an account ID that
//! carries the mark; the client's own login; and the email address of a
//! made-up identity. The fake's tokens also start with `fake-access-` and
//! `fake-refresh-`, and those prefixes are searched for too, so a line that
//! kept a token's first characters alone is found. The server makes the
//! launch tokens: the test learns each one from the child's environment or
//! from the reply that registered it, and searches for it as it is and in
//! the base64 of the proxy credentials it rides in.
//!
//! The program is driven through a served request in each mode, a token refresh
//! with rotation, a refresh the provider refuses, a 401, a 403, both kinds of
//! 429, streams that fail, accounts added through the API, the API's refusals
//! of requests that carry tokens, launches registered and ended, and a stop of
//! every server. Runtime events are logged one line each, so the log search
//! covers them as well.
//!
//! A mark may appear in three places only: `credentials.json`, the creation
//! reply of `POST /v1/launches` (for that launch's own token), and the child's
//! environment (which is not searched).
//!
//! The second test exercises sign-ins, imports, control API routes, and the
//! SSE event stream with server logging at `debug` (where the proxy logs
//! request header names): browser sign-in, pasted-code sign-in, cancelled
//! sign-in, expired-token import renewal, every control API route, and the
//! full event stream. Each signed-in account's email carries the mark and may
//! appear only in account names, identity fields, `credentials.json`, the
//! SQLite `name` column, and `config.toml`. Sign-in links may appear only in
//! the `POST /v1/logins` creation reply, and OAuth authorization codes must
//! never appear anywhere.
//!
//! Nothing here reads the owner's config, state or `~/.claude`, starts the
//! real `claude`, or listens anywhere but on `127.0.0.1` at a port the
//! system chooses. A shell script named `claude` stands in for the client.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use nix::sys::signal::Signal;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tug_protocol::{
    AddAccount, Client as Program, ClientMode, LaunchEnd, NewCredential, NewIdentity, NewLaunch,
    NewSignIn, Provider, Secret, SignInMethod, SignInStarted, Timestamp,
};
use tug_testkit::{
    Account, ErrorType, FakeAnthropic, Plan, Profile, Refusal, Reply, Rule, SESSION_HEADER,
    TokenReply, Window,
};

use program::{
    ClaudeLaunch, Folder, Listening, PATIENCE, Served, claude_bin, ended, request, visited,
};

/// The mark every token the test makes carries.
const MARK: &str = "tugmark7q";
/// How every token of the fake starts, whatever its account and generation,
/// and every code it issues for a sign-in.
const TOKEN_PREFIXES: [&str; 3] = ["fake-access-", "fake-refresh-", "fake-code-"];
/// The client's own login, which the proxy must drop on a pooled request.
const CLIENT_LOGIN: &str = "tugmark7q-login-of-the-client";
/// The email address of a made-up identity.
const EMAIL: &str = "tugmark7q-ada@example.com";
/// A moment far ahead, for a token that does not need a refresh.
const LATER: i64 = 4_000_000_000_000;
/// The session every request names.
const SESSION: &str = "5b1e8c2a-7d4f-4e3b-9a6c-1f2e3d4c5b6a";
/// The file that may hold every token.
const CREDENTIALS: &str = "credentials.json";

/// The program, driven through every path that handles a token, writes no
/// marked token, no launch token and no email address to its log, its
/// standard output or its state database, and answers with none in a reply,
/// apart from the token in the reply that registers a launch.
#[tokio::test(flavor = "multi_thread")]
async fn no_marked_token_is_in_a_log_an_event_or_a_reply() {
    claude_bin();
    let mut evidence = Evidence::default();

    launches_in_each_mode(&mut evidence).await;
    a_refresh_with_rotation(&mut evidence).await;
    a_refresh_the_provider_refuses(&mut evidence).await;
    refusals_and_failed_streams(&mut evidence).await;

    assert_eq!(evidence.launch_tokens.len(), 3, "three launches were made");
    let bytes: usize = evidence.items.iter().map(|item| item.bytes.len()).sum();
    println!(
        "searched {} things the program wrote, {bytes} bytes, for {} secrets",
        evidence.items.len(),
        evidence.needles().len()
    );
    let leaks = evidence.leaks();
    assert!(
        leaks.is_empty(),
        "{} of {} things the program wrote hold a secret:\n{}",
        leaks.len(),
        evidence.items.len(),
        leaks.join("\n")
    );
}

/// A forward and a pass-through tunnel each give one line at debug level
/// that names the destination's host and port, and nothing else of the
/// request: not its path, its query or a header.
#[tokio::test]
async fn a_forward_and_a_passed_tunnel_are_logged_by_their_host_alone() {
    claude_bin();
    let echo = Echo::start().await;
    let folder = Folder::new();
    folder.configure("testing = true\n\n[proxy]\nport = 0\n\n[test]\nallow_loopback = true\n");
    let mut command = folder.serve();
    command.env("TUG_LOG", "debug");
    let (served, at) = Served::spawn(command).await;
    let destination = format!("127.0.0.1:{}", echo.port);
    let marked = [
        ("authorization", format!("Bearer {MARK}-bearer")),
        (
            "proxy-authorization",
            format!("Basic {}", base64(&format!("tug:{MARK}"))),
        ),
    ];

    let forwarded = proxy_exchange(
        at.proxy,
        &request(
            "GET",
            &format!("http://{destination}/{MARK}-path?key={MARK}-query"),
            &destination,
            &pairs(&marked),
            b"",
        ),
    )
    .await;
    let tunneled = through_a_tunnel(at.proxy, &destination, &pairs(&marked)).await;
    served.signal(Signal::SIGTERM);
    let exited = served.finish().await;

    assert_eq!(forwarded.status(), 200, "{}", exited.log);
    assert!(tunneled.ends_with(b"ok"), "{}", exited.log);
    let line = |module: &str, message: &str| {
        exited
            .log
            .lines()
            .find(|line| line.contains(module) && line.contains(message))
            .unwrap_or_else(|| panic!("no line `{message}`:\n{}", exited.log))
            .to_owned()
    };
    let forward = line(" tug_proxy::forward:", "a request to forward");
    assert!(forward.contains(" DEBUG "), "{forward}");
    assert!(
        forward.ends_with(&format!("host=127.0.0.1 port={}", echo.port)),
        "{forward}"
    );
    let tunnel = line(" tug_proxy::tunnel:", "a pass-through tunnel ended");
    assert!(
        tunnel.contains(&format!("target={destination}")),
        "{tunnel}"
    );
    let credentials = base64(&format!("tug:{MARK}"));
    for secret in [MARK, credentials.as_str()] {
        assert!(!exited.log.contains(secret), "{}", exited.log);
    }
}

/// The fake's accounts that sign in during the second search, and the
/// email address each one's profile gives, which carries the mark.
const SIGNING: [(&str, &str); 3] = [
    ("browser", "tugmark7q-browser@example.com"),
    ("paste", "tugmark7q-paste@example.com"),
    ("import", "tugmark7q-import@example.com"),
];

/// End-to-end secret-redaction scan across sign-in, import, proxy, control
/// API, and SSE event surfaces with server logging at `debug`.
///
/// Inspects every HTTP reply, SSE stream frame, callback listener response,
/// server log line, stdout/stderr, state directory file, SQLite database cell,
/// and `config.toml`. Marked emails may appear only in account names, identity
/// replies, `credentials.json`, the database `name` column, and `config.toml`;
/// sign-in links only in `POST /v1/logins` creation replies; and no other
/// marked secrets anywhere outside permitted storage.
#[tokio::test(flavor = "multi_thread")]
async fn no_marked_secret_is_in_a_log_an_event_or_a_reply() {
    claude_bin();
    let mut evidence = Evidence::default();
    evidence
        .emails
        .extend(SIGNING.iter().map(|(_, email)| (*email).to_owned()));
    let others: Vec<&str> = SIGNING.iter().map(|(name, _)| *name).collect();
    let bench = Bench::open(
        "surfaces",
        &[Spec::later("a").with_identity()],
        &others,
        "debug",
        &mut evidence,
    )
    .await;
    for (name, email) in SIGNING {
        let profile = Profile::new(&format!("account-{name}"), email, "org-1", "Example Org")
            .unwrap()
            .with_plan(Plan::Max);
        bench
            .fake
            .set_profile(&bench.other(name).id, profile)
            .unwrap();
    }
    let following = bench.follow_events().await;

    let by_browser = sign_in_by_the_browser(&bench, &mut evidence).await;
    let by_paste = sign_in_by_a_paste(&bench, &mut evidence).await;
    a_cancelled_and_an_unknown_sign_in(&bench, &mut evidence).await;
    let imported = an_import_that_renews(&bench, &mut evidence).await;
    let reply = bench.ask().await;
    assert_eq!(reply.status(), 200, "{}", reply.text());
    evidence.add("surfaces: the proxy's reply", &reply.0);
    every_other_route(&bench, [by_browser, by_paste, imported], &mut evidence).await;

    // The stop takes the bench's folder with it.
    let configured = fs::read(bench.folder.config()).unwrap();
    let log = bench.stop(&mut evidence).await;
    let events = tokio::time::timeout(PATIENCE, following)
        .await
        .expect("the event stream did not end at the stop")
        .unwrap();
    for kind in ["sign_in.started", "sign_in.ended", "account.added"] {
        let named = format!("event: {kind}\n");
        assert!(
            contains(&events, named.as_bytes()),
            "no {kind} in the stream"
        );
    }
    evidence.add("surfaces: the event stream", &events);
    assert!(
        contains(&configured, SIGNING[0].1.as_bytes()),
        "the config file names the account the priority was set for"
    );
    let shown = evidence.without_addresses(&configured);
    evidence.add("surfaces: the config file", shown);
    assert!(
        log.iter()
            .any(|line| line.contains(" tug_proxy::path::capture:")),
        "the proxy's capture line is not in the log at debug"
    );

    let bytes: usize = evidence.items.iter().map(|item| item.bytes.len()).sum();
    println!(
        "searched {} things the program wrote, {bytes} bytes, for {} secrets",
        evidence.items.len(),
        evidence.needles().len()
    );
    let leaks = evidence.leaks();
    assert!(
        leaks.is_empty(),
        "{} of {} things the program wrote hold a secret:\n{}",
        leaks.len(),
        evidence.items.len(),
        leaks.join("\n")
    );
}

/// The ID of the account a sign-in saved, from the body of its last poll.
fn signed_in_account(reply: &Raw) -> u64 {
    let body = reply.json();
    assert_eq!(body["state"], "signed_in", "{body}");
    body["account"]["id"].as_u64().unwrap()
}

/// Starts a browser sign-in through the API and adds the reply, whose links
/// it gives, with their state and challenge as secrets to search for.
async fn start_a_sign_in(bench: &Bench, evidence: &mut Evidence) -> SignInStarted {
    let reply = bench
        .api("POST", "/v1/logins", br#"{"method":"browser"}"#)
        .await;
    assert_eq!(reply.status(), 201, "{}", reply.text());
    let started: SignInStarted = serde_json::from_slice(&reply.body()).unwrap();
    let id = started.sign_in.id;
    for link in [&started.url, &started.browser_url] {
        let link = link.as_ref().unwrap().expose();
        evidence.secret(format!("a link of sign-in {id}"), link);
        for parameter in ["state", "code_challenge"] {
            let value = parameter_of(link, parameter);
            evidence.secret(format!("the {parameter} of sign-in {id}"), value);
        }
    }
    evidence.add_start(
        format!("surfaces: the reply that started sign-in {id}"),
        &reply,
    );
    started
}

/// The value of the query parameter `name` in `link`.
fn parameter_of<'l>(link: &'l str, name: &str) -> &'l str {
    let (_, rest) = link.split_once(&format!("{name}=")).unwrap();
    rest.split('&').next().unwrap()
}

/// Polls the sign-in `id` until it has ended, and adds the last poll's
/// reply.
async fn last_poll(bench: &Bench, id: u64, evidence: &mut Evidence) -> Raw {
    ended(&bench.at.client(), id).await;
    let path = format!("/v1/logins/{id}");
    let reply = bench.api("GET", &path, b"").await;
    assert_eq!(reply.status(), 200, "{}", reply.text());
    evidence.add_reply(format!("surfaces: the last reply to GET {path}"), &reply);
    reply
}

/// A sign-in by the browser's return: a poll while it waits, the fake's
/// approval of the link that comes back to this machine, and the visit to
/// the listener, whose answer is searched too. Gives the account's ID.
async fn sign_in_by_the_browser(bench: &Bench, evidence: &mut Evidence) -> u64 {
    let started = start_a_sign_in(bench, evidence).await;
    let id = started.sign_in.id;
    let path = format!("/v1/logins/{id}");
    let waiting = bench.api("GET", &path, b"").await;
    assert_eq!(waiting.status(), 200, "{}", waiting.text());
    evidence.add_reply(
        format!("surfaces: a reply to GET {path} while it waits"),
        &waiting,
    );
    let link = started.browser_url.unwrap();
    let approved = bench
        .fake
        .authorize(&bench.other("browser").id, link.expose())
        .unwrap();
    evidence.secret("the browser's code", approved.code());
    let answer = visited(&approved.callback_url()).await;
    assert!(
        answer.starts_with(b"HTTP/1.1 302"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
    evidence.add("surfaces: the listener's answer to the browser", answer);
    signed_in_account(&last_poll(bench, id, evidence).await)
}

/// A sign-in by a pasted code: first a marked paste with another sign-in's
/// state, which the server refuses without echoing it, then the code the
/// provider's page shows. Gives the account's ID.
async fn sign_in_by_a_paste(bench: &Bench, evidence: &mut Evidence) -> u64 {
    let started = start_a_sign_in(bench, evidence).await;
    let id = started.sign_in.id;
    let path = format!("/v1/logins/{id}/code");
    let wrong = json!({"text": format!("{MARK}-not-a-code#{MARK}-another-state")}).to_string();
    let refused = bench.api("POST", &path, wrong.as_bytes()).await;
    assert_eq!(refused.status(), 422, "{}", refused.text());
    evidence.add_reply(
        format!("surfaces: the refusal of a marked paste by POST {path}"),
        &refused,
    );
    let link = started.url.unwrap();
    let approved = bench
        .fake
        .authorize(&bench.other("paste").id, link.expose())
        .unwrap();
    evidence.secret("the pasted code", approved.code());
    let code = json!({"text": approved.pasted_code()}).to_string();
    let reply = bench.api("POST", &path, code.as_bytes()).await;
    assert_eq!(reply.status(), 200, "{}", reply.text());
    evidence.add_reply(format!("surfaces: the reply to POST {path}"), &reply);
    signed_in_account(&last_poll(bench, id, evidence).await)
}

/// A sign-in cancelled while it waits, polled after; and a poll, a paste
/// and a cancel of a sign-in the server does not know.
async fn a_cancelled_and_an_unknown_sign_in(bench: &Bench, evidence: &mut Evidence) {
    let started = start_a_sign_in(bench, evidence).await;
    let path = format!("/v1/logins/{}", started.sign_in.id);
    let cancelled = bench.api("DELETE", &path, b"").await;
    assert_eq!(cancelled.status(), 204, "{}", cancelled.text());
    evidence.add(
        format!("surfaces: the reply to DELETE {path}"),
        &cancelled.0,
    );
    last_poll(bench, started.sign_in.id, evidence).await;
    let code = json!({"text": format!("{MARK}-code#{MARK}-state")}).to_string();
    for (method, path, body) in [
        ("GET", "/v1/logins/999", &b""[..]),
        ("POST", "/v1/logins/999/code", code.as_bytes()),
        ("DELETE", "/v1/logins/999", b""),
    ] {
        let reply = bench.api(method, path, body).await;
        assert_eq!(reply.status(), 404, "{}", reply.text());
        evidence.add_reply(format!("surfaces: the reply to {method} {path}"), &reply);
    }
}

/// An import of the fake's account `import`, whose access token expired a
/// minute ago: the server renews it, the fake rotates both tokens, and the
/// account is added under its address. Gives the account's ID.
async fn an_import_that_renews(bench: &Bench, evidence: &mut Evidence) -> u64 {
    let given = bench.fake.tokens(&bench.other("import").id).unwrap();
    let expired = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let expired = i64::try_from(expired.as_millis()).unwrap() - 60_000;
    let new = NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Credential {
            credential: NewCredential {
                access_token: Secret::new(given.access.clone()),
                refresh_token: Some(Secret::new(given.refresh.clone())),
                expires_at: Timestamp::from_unix_millis(expired).unwrap(),
                refresh_expires_at: None,
            },
            identity: None,
        },
        routing: None,
    };
    let reply = bench
        .api("POST", "/v1/logins", &serde_json::to_vec(&new).unwrap())
        .await;
    assert_eq!(reply.status(), 201, "{}", reply.text());
    let id = reply.json()["sign_in"]["id"].as_u64().unwrap();
    evidence.add_start(
        format!("surfaces: the reply that started import {id}"),
        &reply,
    );
    let last = last_poll(bench, id, evidence).await;
    assert_eq!(last.json()["renewed"], true, "{}", last.text());
    let renewed = bench.fake.tokens(&bench.other("import").id).unwrap();
    assert_ne!(renewed.refresh, given.refresh, "the import renewed nothing");
    signed_in_account(&last)
}

/// Every route of the control API that the sign-ins did not take, each
/// reply searched: the reads of the server, the accounts, the sessions, the
/// quota and the settings; a rename, a disable, an enable and a switch; a
/// priority set through `PATCH /v1/settings`, which writes the signed-in
/// account's address into the config file; a reload; a launch registered
/// and ended; and the import's account removed. `signed` are the IDs of
/// the browser's, the paste's and the import's accounts.
async fn every_other_route(bench: &Bench, signed: [u64; 3], evidence: &mut Evidence) {
    let [by_browser, by_paste, imported] = signed;
    let listed = bench.api("GET", "/v1/accounts", b"").await.json();
    let a = listed["accounts"][0]["id"].as_u64().unwrap();
    let priority = json!({"edits": [
        {"edit": "priority", "account": by_browser, "place": "at", "priority": 4},
    ]})
    .to_string();
    let routes: Vec<(&str, String, Vec<u8>)> = vec![
        ("GET", "/v1/server".to_owned(), Vec::new()),
        ("GET", "/v1/accounts".to_owned(), Vec::new()),
        ("GET", "/v1/sessions".to_owned(), Vec::new()),
        ("GET", "/v1/quota".to_owned(), Vec::new()),
        ("GET", "/v1/settings".to_owned(), Vec::new()),
        (
            "POST",
            format!("/v1/accounts/{a}/rename"),
            br#"{"name":"spare"}"#.to_vec(),
        ),
        (
            "POST",
            format!("/v1/accounts/{by_browser}/disable"),
            Vec::new(),
        ),
        (
            "POST",
            format!("/v1/accounts/{by_browser}/enable"),
            Vec::new(),
        ),
        (
            "POST",
            format!("/v1/accounts/{by_paste}/switch"),
            Vec::new(),
        ),
        ("PATCH", "/v1/settings".to_owned(), priority.into_bytes()),
        ("POST", "/v1/server/reload".to_owned(), Vec::new()),
        (
            "GET",
            format!("/v1/sessions?account={by_paste}"),
            Vec::new(),
        ),
    ];
    for (method, path, body) in routes {
        let reply = bench.api(method, &path, &body).await;
        assert_eq!(reply.status(), 200, "{method} {path}: {}", reply.text());
        evidence.add_reply(format!("surfaces: the reply to {method} {path}"), &reply);
    }
    a_launch_through_the_api(bench, evidence).await;
    let path = format!("/v1/accounts/{imported}");
    let reply = bench.api("DELETE", &path, b"").await;
    assert_eq!(reply.status(), 200, "{}", reply.text());
    evidence.add_reply(format!("surfaces: the reply to DELETE {path}"), &reply);
}

// ----------------------------------------------------------- the scenarios

/// One account added with an identity; the API's reads and its refusals of
/// requests that carry tokens; a launch registered and ended through the
/// API; and `tug claude` with the stand-in in base-URL mode and in MITM mode,
/// where it speaks HTTP/2 inside the tunnel.
async fn launches_in_each_mode(evidence: &mut Evidence) {
    let bench = Bench::start("launches", &[Spec::later("a").with_identity()], evidence).await;
    reads_of_the_api(&bench, evidence).await;
    refusals_of_marked_accounts(&bench, evidence).await;
    a_launch_through_the_api(&bench, evidence).await;
    a_run_in_each_mode(&bench, evidence).await;
    let served = bench.fake.requests();
    assert_eq!(served.len(), 2, "both launches reached the fake");
    let log = bench.stop(evidence).await;
    // The real client's test reads the protocol inside a tunnel from these
    // lines: the h2 crate logs each frame it sends and receives at debug
    // level and below, and an HTTP/1.1 connection writes nothing like them.
    assert!(
        log.iter().any(|line| line.contains(" h2::")),
        "an HTTP/2 tunnel left no line of the h2 crate"
    );
}

/// The API's two reads, of the server and of the accounts.
async fn reads_of_the_api(bench: &Bench, evidence: &mut Evidence) {
    for path in ["/v1/server", "/v1/accounts"] {
        let reply = bench.api("GET", path, b"").await;
        assert_eq!(reply.status(), 200, "GET {path}");
        evidence.add_reply(format!("{}: the reply to GET {path}", bench.name), &reply);
    }
}

/// `tug claude` with the stand-in, in base-URL mode and in MITM mode: each
/// request is served, and the stand-in speaks HTTP/2 inside the tunnel.
async fn a_run_in_each_mode(bench: &Bench, evidence: &mut Evidence) {
    for (mode, flags) in [("base-URL", &["--no-mitm"][..]), ("MITM", &[][..])] {
        let launch = ClaudeLaunch::new(&bench.folder, mode, SESSION)
            .env_var("TUG_LOG", "trace")
            .env_var("TUG_TEST_LOGIN", CLIENT_LOGIN)
            .env_var("TUG_TEST_WRITE_OUT", "%{http_code} %{http_version}")
            .env_var("TUG_TEST_HTTP2", "1");
        let args: Vec<&str> = flags.iter().copied().chain(["--", "-p", "hello"]).collect();
        let output = launch.run(&bench.folder, &args).await;
        assert_eq!(output.status.code(), Some(0), "{mode}: {output:?}");
        evidence.add(
            format!("launches: tug claude's output in {mode} mode"),
            &output.stdout,
        );
        evidence.add(
            format!("launches: tug claude's errors in {mode} mode"),
            &output.stderr,
        );
        let status = launch.wrote("status").unwrap_or_default();
        assert!(
            status.starts_with("200 "),
            "{mode}: {status} {}",
            launch.wrote("curl").unwrap_or_default()
        );
        evidence.add(
            format!("launches: the proxy's reply in {mode} mode"),
            fs::read(launch.out.join("body")).unwrap(),
        );
        evidence.launch_tokens.push(launch_token(&launch));
        if mode == "MITM" {
            assert!(
                status.ends_with(" 2"),
                "curl spoke {status} inside the tunnel"
            );
        }
    }
}

/// The API refuses three requests to add an account, each carrying marked
/// tokens: a name that is taken, a token that cannot be used, and a body
/// that is cut short in the middle of a token.
async fn refusals_of_marked_accounts(bench: &Bench, evidence: &mut Evidence) {
    let taken = add_account(&Spec::later("a"), &bench.accounts[0]);
    let unusable = serde_json::to_vec(&json!({
        "name": "u",
        "provider": "anthropic",
        "credential": {
            "access_token": format!("{MARK} has a space"),
            "refresh_token": format!("{MARK}-refresh-u"),
            "expires_at": "2096-10-02T07:06:40Z",
        },
    }))
    .unwrap();
    let cut = format!(
        r#"{{"name":"m","provider":"anthropic","credential":{{"access_token":"{MARK}-access-m"#
    );
    for (what, body, status) in [
        ("a name that is taken", taken, 409),
        ("a token that cannot be used", unusable, 400),
        ("a body cut short", cut.into_bytes(), 400),
    ] {
        let reply = bench.api("POST", "/v1/accounts", &body).await;
        assert_eq!(reply.status(), status, "{what}: {}", reply.text());
        evidence.add(format!("launches: the API's refusal of {what}"), &reply.0);
    }
}

/// A launch registered through the API: the reply holds its token, the
/// database holds a hash of it, and the end is reported.
async fn a_launch_through_the_api(bench: &Bench, evidence: &mut Evidence) {
    let new = NewLaunch {
        client: Program::ClaudeCode,
        cwd: bench.folder.path("home").display().to_string(),
        pid: std::process::id(),
        mode: ClientMode::Mitm,
        claude_config_dir: None,
        profile: None,
        rule: None,
    };
    let reply = bench
        .api("POST", "/v1/launches", &serde_json::to_vec(&new).unwrap())
        .await;
    assert_eq!(reply.status(), 201, "{}", reply.text());
    let launch = reply.json();
    let id = launch["id"].as_u64().unwrap();
    let token = launch["token"].as_str().unwrap().to_owned();
    assert!(
        contains(&reply.0, token.as_bytes()),
        "the reply holds its token"
    );
    assert_eq!(
        hash_on_file(&bench.folder.state(), id),
        Some(32),
        "the database keeps a 32-byte hash of the launch's token"
    );
    evidence.items.push(Item {
        from: "launches: the reply that registered a launch".to_owned(),
        bytes: reply.0,
        may_hold: Some(token.clone()),
    });
    evidence.launch_tokens.push(token);
    let end = LaunchEnd {
        exit_code: Some(0),
        signal: None,
    };
    let path = format!("/v1/launches/{id}/end");
    let reply = bench
        .api("POST", &path, &serde_json::to_vec(&end).unwrap())
        .await;
    assert_eq!(reply.status(), 204, "{}", reply.text());
    evidence.add("launches: the reply to a launch's end", &reply.0);
}

/// An account whose token expires within a minute is renewed before its
/// first request, and the fake rotates both tokens: the request goes up on
/// the new access token.
async fn a_refresh_with_rotation(evidence: &mut Evidence) {
    let bench = Bench::start("rotation", &[Spec::expiring("r", 60_000)], evidence).await;
    let reply = bench.ask().await;
    assert_eq!(reply.status(), 200, "{}", reply.text());
    evidence.add("rotation: the proxy's reply", &reply.0);
    let id = &bench.accounts[0].id;
    let requests = bench.fake.requests();
    let refreshed = requests
        .iter()
        .any(|r| r.path == "/v1/oauth/token" && r.account.as_ref() == Some(id));
    assert!(refreshed, "no refresh reached the fake");
    let now = bench.fake.tokens(id).unwrap();
    assert_ne!(now.access, bench.accounts[0].access_token, "no rotation");
    let bearer = format!("Bearer {}", now.access);
    let sent = requests
        .iter()
        .rev()
        .find(|r| r.path.starts_with("/v1/messages"));
    assert!(
        sent.and_then(|r| r.header("authorization")) == Some(bearer.as_str()),
        "the request did not go up on the rotated token"
    );
    bench.stop(evidence).await;
}

/// An account whose token has expired is renewed before its request, and
/// the provider refuses the grant: the account is in error, and its error
/// shows in the API's list.
async fn a_refresh_the_provider_refuses(evidence: &mut Evidence) {
    let bench = Bench::start("refused", &[Spec::expiring("x", -60_000)], evidence).await;
    bench
        .fake
        .script_token(&bench.accounts[0].id, TokenReply::Refused)
        .unwrap();
    let reply = bench.ask().await;
    assert_ne!(reply.status(), 200, "{}", reply.text());
    evidence.add("refused: the proxy's reply", &reply.0);
    let tried = bench.fake.requests();
    assert!(
        tried.iter().any(|r| r.path == "/v1/oauth/token"),
        "no refresh reached the fake"
    );
    let list = bench.api("GET", "/v1/accounts", b"").await;
    assert_eq!(
        list.json()["accounts"][0]["state"]["kind"],
        "error",
        "{}",
        list.text()
    );
    evidence.add("refused: the reply to GET /v1/accounts", &list.0);
    bench.stop(evidence).await;
}

/// Five accounts, and one request for each refusal the fake scripts on
/// whichever account serves it: a 401, a 403, a spent window's 429, a
/// per-minute 429, a stream that fails at its head and one that fails
/// after it, and a stream the upstream cuts. Each is answered, and the
/// accounts' states then show in the API's list.
async fn refusals_and_failed_streams(evidence: &mut Evidence) {
    let specs: Vec<Spec> = ["a", "b", "c", "d", "e"]
        .into_iter()
        .map(Spec::later)
        .collect();
    let bench = Bench::start("refusals", &specs, evidence).await;
    let overloaded = |after_message_start| Reply::StreamError {
        error: ErrorType::Overloaded,
        after_message_start,
    };
    let cases = [
        ("a 401", Reply::Unauthorized, 200),
        ("a 403", Reply::Refused(Refusal::NotAllowed), 200),
        (
            "a spent window's 429",
            Reply::WindowSpent {
                window: Window::Weekly,
                retry_after: 3600,
                resets_at: 1_900_000_000,
            },
            200,
        ),
        (
            "a per-minute 429",
            Reply::RateLimited { retry_after: 1 },
            200,
        ),
        ("a stream that fails at its head", overloaded(false), 200),
        ("a stream that fails after its head", overloaded(true), 200),
        ("a stream the upstream cuts", Reply::CutStream, 200),
    ];
    for (what, scripted, status) in cases {
        let before = bench.fake.requests().len();
        bench.fake.script(Rule::next(scripted));
        let reply = bench.ask().await;
        assert_eq!(reply.status(), status, "{what}: {}", reply.text());
        assert!(
            bench.fake.requests().len() > before,
            "{what} reached no account"
        );
        evidence.add(format!("refusals: the proxy's reply to {what}"), &reply.0);
    }
    let list = bench.api("GET", "/v1/accounts", b"").await;
    assert_eq!(list.status(), 200);
    evidence.add("refusals: the reply to GET /v1/accounts", &list.0);
    bench.stop(evidence).await;
}

// ---------------------------------------------------------------- a bench

/// One account as a bench adds it: its name in Tug, when its access token
/// expires, and whether it comes with a made-up identity.
struct Spec {
    name: &'static str,
    expires_at: i64,
    identity: bool,
}

impl Spec {
    /// An account whose token needs no refresh.
    fn later(name: &'static str) -> Spec {
        Spec {
            name,
            expires_at: LATER,
            identity: false,
        }
    }

    /// An account whose token expires `from_now` milliseconds from now.
    fn expiring(name: &'static str, from_now: i64) -> Spec {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        Spec {
            name,
            expires_at: i64::try_from(now.as_millis()).unwrap() + from_now,
            identity: false,
        }
    }

    fn with_identity(mut self) -> Spec {
        self.identity = true;
        self
    }
}

/// The body of `POST /v1/accounts` for `spec`, with `account`'s tokens.
fn add_account(spec: &Spec, account: &Account) -> Vec<u8> {
    let identity = spec.identity.then(|| NewIdentity {
        account_uuid: Some("0f8e2c4a-1b3d-4e5f-8a7b-9c0d1e2f3a4b".to_owned()),
        org_uuid: Some("7c6b5a49-3827-4615-a4b3-c2d1e0f9a8b7".to_owned()),
        org_name: Some("Example Org".to_owned()),
        email: Some(EMAIL.to_owned()),
        codex_account_id: None,
        codex_user_id: None,
        codex_plan_type: None,
    });
    serde_json::to_vec(&AddAccount {
        name: spec.name.to_owned(),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new(account.access_token.clone()),
            refresh_token: Some(Secret::new(account.refresh_token.clone())),
            expires_at: Timestamp::from_unix_millis(spec.expires_at).unwrap(),
            refresh_expires_at: None,
        },
        identity,
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    })
    .unwrap()
}

/// A fake, and a `tug serve` on it whose accounts were all added through
/// the control API.
struct Bench {
    name: &'static str,
    fake: FakeAnthropic,
    /// The fake's account for each spec, in order. Each ID carries the mark.
    accounts: Vec<Account>,
    /// The fake's accounts that the server does not have at its start, for
    /// a sign-in to add. Each ID carries the mark.
    others: Vec<Account>,
    folder: Folder,
    served: Served,
    at: Listening,
}

impl Bench {
    /// A bench whose server logs at `trace`, with an account for each of
    /// `specs`.
    async fn start(name: &'static str, specs: &[Spec], evidence: &mut Evidence) -> Bench {
        Bench::open(name, specs, &[], "trace", evidence).await
    }

    /// A bench whose server logs at `level`, with an account for each of
    /// `specs`, and whose fake also knows the accounts `others`, which the
    /// server does not.
    async fn open(
        name: &'static str,
        specs: &[Spec],
        others: &[&str],
        level: &str,
        evidence: &mut Evidence,
    ) -> Bench {
        let marked = |name: &str| Account::new(&format!("{MARK}-{name}"));
        let accounts: Vec<Account> = specs.iter().map(|spec| marked(spec.name)).collect();
        let others: Vec<Account> = others.iter().map(|name| marked(name)).collect();
        let fake = FakeAnthropic::start([accounts.clone(), others.clone()].concat())
            .await
            .unwrap();
        let folder = Folder::new();
        let origin = fake.base_url();
        folder.configure(&format!(
            "testing = true\n\n[pool]\nhold_seconds = 0\n\n[proxy]\nport = 0\n\n[test]\n\
             upstream = \"{origin}\"\nallow_loopback = true\n\
             token_endpoint = \"{origin}/v1/oauth/token\"\n"
        ));
        let mut command = folder.serve();
        command.env("TUG_LOG", level).stdout(Stdio::piped());
        let (served, at) = Served::spawn(command).await;
        let bench = Bench {
            name,
            fake,
            accounts,
            others,
            folder,
            served,
            at,
        };
        for (spec, account) in specs.iter().zip(&bench.accounts) {
            let reply = bench
                .api("POST", "/v1/accounts", &add_account(spec, account))
                .await;
            assert_eq!(reply.status(), 201, "{name}: {}", reply.text());
            evidence.add_reply(
                format!("{name}: the reply that added account {}", spec.name),
                &reply,
            );
        }
        bench
    }

    /// The fake's account `name` among the others.
    fn other(&self, name: &str) -> &Account {
        let id = format!("{MARK}-{name}");
        self.others
            .iter()
            .find(|account| account.id.as_str() == id)
            .unwrap()
    }

    /// Opens the event stream, and gives what it carried once it ends,
    /// which the server's stop makes it do.
    async fn follow_events(&self) -> tokio::task::JoinHandle<Vec<u8>> {
        let mut stream = UnixStream::connect(&self.at.socket).await.unwrap();
        stream
            .write_all(b"GET /v1/events HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let count = tokio::time::timeout(PATIENCE, stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap();
            assert_ne!(count, 0, "{}", String::from_utf8_lossy(&head));
            head.push(byte[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        tokio::spawn(async move {
            let mut read = head;
            let _ = stream.read_to_end(&mut read).await;
            read
        })
    }

    /// One request to the control API, as it came back.
    async fn api(&self, method: &str, path: &str, body: &[u8]) -> Raw {
        let stream = UnixStream::connect(&self.at.socket).await.unwrap();
        let headers = [
            ("content-type", "application/json"),
            ("accept", "application/json"),
        ];
        exchange(stream, &request(method, path, "localhost", &headers, body)).await
    }

    /// A streamed Opus request in base-URL mode, on the client's own login,
    /// as it came back.
    async fn ask(&self) -> Raw {
        let body = br#"{"model":"claude-opus-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hello"}]}"#;
        let login = format!("Bearer {CLIENT_LOGIN}");
        let headers = [
            ("content-type", "application/json"),
            ("anthropic-version", "2023-06-01"),
            ("authorization", login.as_str()),
            (SESSION_HEADER, SESSION),
        ];
        let host = self.at.proxy.to_string();
        let sent = request("POST", "/v1/messages?beta=true", &host, &headers, body);
        proxy_exchange(self.at.proxy, &sent).await
    }

    /// Stops the server with `SIGTERM`, checks it exits 0, and adds to
    /// `evidence` its log, its standard output and every file of its state
    /// folder but the credentials file. Gives the log's lines.
    async fn stop(self, evidence: &mut Evidence) -> Vec<String> {
        self.served.signal(Signal::SIGTERM);
        let exited = self.served.finish().await;
        let name = self.name;
        assert_eq!(exited.status.code(), Some(0), "{name}: {}", exited.log);
        evidence.add(
            format!("{name}: the log of tug serve"),
            exited.log.as_bytes(),
        );
        evidence.add(format!("{name}: the output of tug serve"), &exited.printed);
        let state = self.folder.state();
        let credentials = fs::read(state.join(CREDENTIALS)).unwrap();
        assert!(
            contains(&credentials, MARK.as_bytes()),
            "{name}: the credentials file holds the marked tokens, so the mark is found where it is"
        );
        for file in files_under(&state) {
            let file_name = file.file_name().and_then(|name| name.to_str());
            if file_name == Some(CREDENTIALS) {
                continue;
            }
            let shown = file.strip_prefix(&state).unwrap().display().to_string();
            let mut bytes = fs::read(&file).unwrap();
            // The database's name column may hold an address, which its
            // cells below hold to that column alone; its files' bytes are
            // searched for every other secret.
            if file_name.is_some_and(|file_name| file_name.starts_with(DATABASE)) {
                bytes = evidence.without_addresses(&bytes);
            }
            evidence.add(format!("{name}: the state file {shown}"), bytes);
        }
        for (column, values) in database_columns(&state) {
            let values = if column == NAMES {
                values
                    .into_iter()
                    .filter(|value| !evidence.addresses().contains(&value.as_slice()))
                    .collect()
            } else {
                values
            };
            evidence.add(
                format!("{name}: the database's column {column}"),
                values.join(&b"\n"[..]),
            );
        }
        exited.log.lines().map(str::to_owned).collect()
    }
}

/// The state database's file, and the start of its journal's names.
const DATABASE: &str = "state.db";
/// The one column of the database that may hold an email address: the
/// accounts' names.
const NAMES: &str = "accounts.name";

/// Every value in every column of the state database in `state`, each
/// column named `<table>.<column>`, read once the server has stopped. A
/// number is written out; an empty value is left out.
fn database_columns(state: &Path) -> BTreeMap<String, Vec<Vec<u8>>> {
    let database =
        Connection::open_with_flags(state.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let tables: Vec<String> = database
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut columns = BTreeMap::new();
    for table in tables {
        let mut query = database
            .prepare(&format!("SELECT * FROM \"{table}\""))
            .unwrap();
        let names: Vec<String> = query
            .column_names()
            .map(|column| format!("{table}.{column}"))
            .collect();
        let mut rows = query.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (index, name) in names.iter().enumerate() {
                let value = match row.get_ref(index).unwrap() {
                    rusqlite::types::ValueRef::Null => continue,
                    rusqlite::types::ValueRef::Integer(number) => number.to_string().into_bytes(),
                    rusqlite::types::ValueRef::Real(number) => number.to_string().into_bytes(),
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => bytes.to_vec(),
                };
                columns
                    .entry(name.clone())
                    .or_insert_with(Vec::new)
                    .push(value);
            }
        }
    }
    columns
}

/// Every regular file under `dir`, at any depth.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files.extend(files_under(&entry.path()));
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
    files
}

/// The length of the token hash the database keeps for launch `id`, read
/// while the server runs.
fn hash_on_file(state: &Path, id: u64) -> Option<i64> {
    let database =
        Connection::open_with_flags(state.join("state.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    database
        .query_row(
            "SELECT length(token_hash) FROM launches WHERE id = ?1",
            [i64::try_from(id).unwrap()],
            |row| row.get(0),
        )
        .ok()
}

// ------------------------------------------------------------- the search

/// What the test read back from the program, each with where it came from,
/// and the secrets it learned along the way.
#[derive(Default)]
struct Evidence {
    items: Vec<Item>,
    launch_tokens: Vec<String>,
    /// The email addresses of the sign-ins, each marked, beside [`EMAIL`].
    emails: Vec<String>,
    /// Each secret of a sign-in that carries no mark, with its name: its
    /// links, their state and challenge, and the code the fake issued.
    secrets: Vec<(String, String)>,
}

struct Item {
    from: String,
    bytes: Vec<u8>,
    /// The one secret this item may hold: the token of the launch whose
    /// registration it answers.
    may_hold: Option<String>,
}

impl Evidence {
    fn add(&mut self, from: impl Into<String>, bytes: impl AsRef<[u8]>) {
        self.items.push(Item {
            from: from.into(),
            bytes: bytes.as_ref().to_vec(),
            may_hold: None,
        });
    }

    /// Searches for `text`, a secret of a sign-in named `name`, as well.
    fn secret(&mut self, name: impl Into<String>, text: &str) {
        self.secrets.push((name.into(), text.to_owned()));
    }

    /// Every email address the test made: an identity's and the
    /// sign-ins'.
    fn addresses(&self) -> Vec<&[u8]> {
        std::iter::once(EMAIL)
            .chain(self.emails.iter().map(String::as_str))
            .map(str::as_bytes)
            .collect()
    }

    /// `bytes` with each of the test's email addresses in it replaced, for a
    /// file that may hold them: the state database's and the config file.
    fn without_addresses(&self, bytes: &[u8]) -> Vec<u8> {
        let mut left = bytes.to_vec();
        for address in self.addresses() {
            let mut replaced = Vec::with_capacity(left.len());
            let mut rest = left.as_slice();
            while let Some(at) = find(rest, address) {
                replaced.extend_from_slice(&rest[..at]);
                replaced.extend_from_slice(b"<an address>");
                rest = &rest[at + address.len()..];
            }
            replaced.extend_from_slice(rest);
            left = replaced;
        }
        left
    }

    /// A reply of the API. Since revision 3 an account holds who it is, and an
    /// account's name and its identity's email may each hold one of the test's
    /// addresses, in the account itself and in any reference to it. Each such
    /// place that holds one is taken out; the head and the rest of the body are
    /// searched.
    fn add_reply(&mut self, from: String, reply: &Raw) {
        let text = reply.text();
        let head = text.split("\r\n\r\n").next().unwrap_or_default();
        self.add(format!("{from}, its head"), head);
        let mut json = reply.json();
        self.take_out_addresses(&mut json);
        self.add(from, json.to_string());
    }

    /// The reply that starts a sign-in, the one place its two links may
    /// be: they are taken out, and the rest is searched as
    /// [`Evidence::add_reply`] searches a reply.
    fn add_start(&mut self, from: String, reply: &Raw) {
        let text = reply.text();
        let head = text.split("\r\n\r\n").next().unwrap_or_default();
        self.add(format!("{from}, its head"), head);
        let mut json = reply.json();
        for link in ["url", "browser_url"] {
            if let Some(Value::String(given)) = json.get_mut(link) {
                assert!(
                    self.secrets.iter().any(|(_, secret)| secret == given),
                    "{from}: an unknown link"
                );
                *given = "<a link>".to_owned();
            }
        }
        self.take_out_addresses(&mut json);
        self.add(from, json.to_string());
    }

    /// Replaces in `value` each of the test's addresses that is the `name`
    /// of an object with an `id`, an account or a reference to one, or the
    /// `email` of an `identity`.
    fn take_out_addresses(&self, value: &mut Value) {
        let known = |value: &Value| {
            value
                .as_str()
                .is_some_and(|text| self.addresses().contains(&text.as_bytes()))
        };
        match value {
            Value::Object(fields) => {
                if fields.contains_key("id")
                    && let Some(name) = fields.get_mut("name")
                    && known(name)
                {
                    *name = json!("<an address>");
                }
                if let Some(Value::Object(identity)) = fields.get_mut("identity")
                    && let Some(email) = identity.get_mut("email")
                    && known(email)
                {
                    *email = json!("<an address>");
                }
                for field in fields.values_mut() {
                    self.take_out_addresses(field);
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.take_out_addresses(value);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    /// What is searched for. A launch token is searched for whole, by its
    /// first 16 characters, which a line that cut it short keeps, and as
    /// the base64 of the proxy credentials it rides in.
    fn needles(&self) -> Vec<Needle> {
        let plain = |name: String, text: &str| Needle {
            name,
            text: text.to_owned(),
            of_launch: None,
        };
        let mut needles = vec![
            plain("the mark".to_owned(), MARK),
            plain("the email address".to_owned(), EMAIL),
        ];
        for prefix in TOKEN_PREFIXES {
            needles.push(plain(format!("the token prefix {prefix}"), prefix));
        }
        for email in &self.emails {
            needles.push(plain(format!("the email address {email}"), email));
        }
        for (name, secret) in &self.secrets {
            needles.push(plain(name.clone(), secret));
        }
        for (index, token) in self.launch_tokens.iter().enumerate() {
            let forms = [
                ("", token.clone()),
                (" cut to 16 characters", token.chars().take(16).collect()),
                (" as proxy credentials", base64(&format!("tug:{token}"))),
            ];
            for (form, text) in forms {
                needles.push(Needle {
                    name: format!("launch token {index}{form}"),
                    text,
                    of_launch: Some(token.clone()),
                });
            }
        }
        needles
    }

    /// Each needle found, with the item it was found in.
    fn leaks(&self) -> Vec<String> {
        let needles = self.needles();
        let mut found = Vec::new();
        for item in &self.items {
            for needle in &needles {
                let allowed = item.may_hold.is_some() && needle.of_launch == item.may_hold;
                if !allowed && contains(&item.bytes, needle.text.as_bytes()) {
                    found.push(format!("{} is in {}", needle.name, item.from));
                }
            }
        }
        found
    }
}

/// One secret the search looks for.
struct Needle {
    /// How a finding names it.
    name: String,
    text: String,
    /// The launch token it is a form of, when it is one.
    of_launch: Option<String>,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// `text` in standard base64 with padding, as `Proxy-Authorization: Basic`
/// carries it.
fn base64(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for place in 0..4 {
            if place <= chunk.len() {
                let index = (n >> (18 - 6 * place)) & 63;
                out.push(char::from(ALPHABET[usize::try_from(index).unwrap()]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

// --------------------------------------------------------- HTTP by hand

/// A reply as it came off the wire, head and body.
struct Raw(Vec<u8>);

impl Raw {
    fn status(&self) -> u16 {
        let text = String::from_utf8_lossy(&self.0);
        text.split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }

    /// The body, its chunks joined when it came in chunks.
    fn body(&self) -> Vec<u8> {
        let at = find(&self.0, b"\r\n\r\n").map_or(self.0.len(), |at| at + 4);
        let head = String::from_utf8_lossy(&self.0[..at]).to_ascii_lowercase();
        let body = &self.0[at..];
        if head.contains("transfer-encoding: chunked") {
            dechunk(body)
        } else {
            body.to_vec()
        }
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body()).unwrap_or_else(|_| panic!("not JSON: {}", self.text()))
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut joined = Vec::new();
    while let Some(end) = find(body, b"\r\n") {
        let line = String::from_utf8_lossy(&body[..end]);
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = end + 2;
        let stop = (start + size).min(body.len());
        joined.extend_from_slice(&body[start..stop]);
        body = &body[(stop + 2).min(body.len())..];
    }
    joined
}

fn pairs<'a>(owned: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    owned
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect()
}

/// Sends `request` on `stream` and reads until the other side closes or
/// fails, which a cut reply does.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, request: &[u8]) -> Raw {
    stream.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    let reading = async {
        while let Ok(count @ 1..) = stream.read(&mut buffer).await {
            reply.extend_from_slice(&buffer[..count]);
        }
    };
    tokio::time::timeout(PATIENCE, reading)
        .await
        .expect("the reply did not end");
    Raw(reply)
}

async fn proxy_exchange(proxy: std::net::SocketAddr, request: &[u8]) -> Raw {
    exchange(TcpStream::connect(proxy).await.unwrap(), request).await
}

/// A `CONNECT` to `destination` through the proxy with `headers`, then one
/// request through the tunnel, whose reply comes back.
async fn through_a_tunnel(
    proxy: std::net::SocketAddr,
    destination: &str,
    headers: &[(&str, &str)],
) -> Vec<u8> {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    let mut connect = format!("CONNECT {destination} HTTP/1.1\r\nhost: {destination}\r\n");
    for (name, value) in headers {
        connect.push_str(&format!("{name}: {value}\r\n"));
    }
    connect.push_str("\r\n");
    stream.write_all(connect.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let count = tokio::time::timeout(PATIENCE, stream.read(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0, "{}", String::from_utf8_lossy(&head));
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    let inside = request("GET", &format!("/{MARK}-inside"), destination, headers, b"");
    exchange(stream, &inside).await.0
}

/// A server on `127.0.0.1` that answers every request on a connection with
/// `200 ok` and closes it.
struct Echo {
    port: u16,
    _task: tokio::task::JoinHandle<()>,
}

impl Echo {
    async fn start() -> Echo {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut seen = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer).await {
                            Ok(count @ 1..) => seen.extend_from_slice(&buffer[..count]),
                            Ok(0) | Err(_) => return,
                        }
                    }
                    let answer =
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
                    let _ = stream.write_all(answer).await;
                });
            }
        });
        Echo { port, _task: task }
    }
}

/// The launch's token, from the stand-in's environment: the password of
/// the proxy in MITM mode, the last part of the base address otherwise.
fn launch_token(launch: &ClaudeLaunch) -> String {
    let env = launch.env();
    let token = match env.get("ANTHROPIC_BASE_URL") {
        Some(base) => base.rsplit_once("/tug-launch/").map(|(_, token)| token),
        None => env["HTTPS_PROXY"]
            .strip_prefix("http://tug:")
            .and_then(|rest| rest.split_once('@'))
            .map(|(token, _)| token),
    };
    token
        .expect("the stand-in's environment names its launch")
        .to_owned()
}
