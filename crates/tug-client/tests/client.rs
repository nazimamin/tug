//! Client integration tests against lightweight temporary Unix-socket servers
//! that mimic `tug-api` or simulate protocol and timeout failures.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;
use tug_client::{Client, Error, SOCKET_NAME};
use tug_protocol::{
    Account, AccountList, AccountRef, AccountRemoved, AccountState, AddAccount, AdvisorEligibility,
    ClientMode, Counts, ErrorCode, Launch, LaunchEnd, NewCredential, NewLaunch, NewSignIn,
    PastedCode, Place, Plan, PoolQuota, PoolSettings, ProbeStatus, Problem, Provider, ProxyState,
    Quota, QuotaSummary, RenameAccount, Secret, ServerState, SessionCounts, SessionList, Settings,
    SettingsChanged, SettingsEdit, SettingsFile, SettingsPatch, SignIn, SignInMethod,
    SignInStarted, SignInState, SignInStep, Switched, Text, ThresholdKey, Thresholds, Timestamp,
};
use tug_testkit::clock_held;

/// What the server was sent: the method, the path, the host, the content
/// type and the body.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    host: Option<String>,
    content_type: Option<String>,
    body: String,
}

/// The status, the content type and the body of a reply.
type Reply = (u16, &'static str, Vec<u8>);

/// A server on `tug.sock` in a temporary folder that answers each request
/// with `answer` and keeps what it was sent.
struct Server {
    _folder: TempDir,
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn start(answer: fn(&Seen) -> Reply) -> Server {
        let folder = tempfile::tempdir().unwrap();
        let socket = folder.path().join(SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let kept = Arc::clone(&kept);
                let service = service_fn(move |request: Request<Incoming>| {
                    let kept = Arc::clone(&kept);
                    async move {
                        let seen = read(request).await;
                        kept.lock().unwrap().push(seen.clone());
                        let (status, content_type, body) = answer(&seen);
                        let reply = Response::builder()
                            .status(status)
                            .header("content-type", content_type)
                            .body(Full::new(Bytes::from(body)))
                            .unwrap();
                        Ok::<_, Infallible>(reply)
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        Server {
            _folder: folder,
            socket,
            seen,
        }
    }

    fn client(&self) -> Client {
        Client::new(&self.socket)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

async fn read(request: Request<Incoming>) -> Seen {
    let (head, body) = request.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    Seen {
        method: head.method.to_string(),
        path: head.uri.to_string(),
        host: header(&head.headers, "host"),
        content_type: header(&head.headers, "content-type"),
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

fn header(headers: &hyper::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

fn at(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(millis).unwrap()
}

fn server_state() -> ServerState {
    ServerState {
        version: "0.1.0".into(),
        api_revision: 1,
        capabilities: vec!["launches".into()],
        pid: 77,
        started_at: at(1_795_858_200_000),
        run: "7f3a09c2".into(),
        testing: true,
        proxy: ProxyState {
            address: "127.0.0.1:3457".parse().unwrap(),
            default_client_mode: ClientMode::BaseUrl,
            hold_seconds: 0,
            authority_certificate: "/state/ca/ca.pem".to_owned(),
            authority_renews_from: at(1_865_000_000_000),
        },
        current: Vec::new(),
        counts: Counts::default(),
        config_fault: None,
        thresholds: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
        next: Vec::new(),
        narrowing: Vec::new(),
        sessions: SessionCounts::default(),
        stall_count: 0,
        max_lag_ms: 0,
        probe: None,
        fleet_forecast: None,
        fleet_timeline: None,
        compact_before_switch: None,
        distribute_mode: tug_protocol::DistributionMode::Off,
        draining_count: 0,
        adaptive: Vec::new(),
        expiry_routing: None,
        warmup: None,
        callback_sync: None,
        drain: tug_protocol::DrainStatus::default(),
        drain_timeout_seconds: None,
        client_limits: Vec::new(),
        caller: None,
        control_url: None,
        starved_max: 0,
        upstream_proxy: None,
        sx: None,
        last_event: "7f3a09c2:0".into(),
    }
}

fn account() -> Account {
    Account {
        id: 1_795_858_200_001,
        name: "work".into(),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        priority: 0,
        disabled: false,
        current: true,
        state: AccountState::Ok,
        cannot_serve: None,
        quota: Quota::default(),
        login: None,
        source: None,
        identity: None,
        plan: Plan::default(),
        switch_threshold: None,
        entitlement: None,
        billing_until: None,
        credential_until: None,
        credential_rejections: 0,
        credits: Vec::new(),
        serves: Vec::new(),
        cordoned_at: None,
        cordon_remaining: 0,
        display_order: None,
        recent_models: Vec::new(),
        model_denials: Vec::new(),
        subscription_lost: None,
        outside_spend: std::collections::BTreeMap::new(),
        forecast: std::collections::BTreeMap::new(),
        ends_at: None,
        max_usage: None,
        max_spend: None,
        allow_extra_usage: false,
        prefer_extra_usage: false,
        on_extra_usage: false,
        fallback_tier: None,
        auto_redeem_reset: true,
        allowed_models: Vec::new(),
        routing: None,
        routing_failed_until: None,
        upstream: None,
        is_local_upstream: false,
        message_threads: false,
        credit: None,
        backend_quota: None,
        import_from: None,
    }
}

/// The reply of a removal whose table left the config file.
fn removed() -> AccountRemoved {
    AccountRemoved {
        account: AccountRef {
            id: 1_795_858_200_001,
            name: Some("work".into()),
        },
        table_left: false,
    }
}

fn json<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

const JSON: &str = "application/json";
const SIGN_IN: u64 = 7;

fn settings() -> Settings {
    Settings {
        file: SettingsFile {
            path: "/home/me/.config/tug/config.toml".into(),
            exists: true,
            fault: None,
            restart_needed: Vec::new(),
        },
        pool: PoolSettings {
            switch_threshold: Thresholds::from_iter([(ThresholdKey::Default, 0.98)]),
            hold_seconds: 3600,
            prefer_soonest_weekly_reset: true,
            switch_on_session_reset: false,
            advisor_eligibility: AdvisorEligibility::Strict,
            quota_probe_seconds: 0,
            probe_disabled_accounts: false,
            max_held: 256,
            compact_before_switch: None,
            distribute_sessions: tug_protocol::DistributionMode::Off,
            persist_session_affinity: false,
            adaptive_distribution: None,
            expiry_routing: None,
            warmup_seconds: 0,
            warmup_schedule: None,
            auto_redeem_resets: false,
            codex_redeem_policy: None,
            session_advice: None,
        },
        proxy: None,
        sx: None,
        control: None,
        display: None,
        sources: std::collections::BTreeMap::new(),
        last_event: "7f3a09c2:5".into(),
    }
}

fn sign_in(state: SignInState) -> SignIn {
    SignIn {
        id: SIGN_IN,
        renewed: false,
        state,
    }
}

fn waiting() -> SignIn {
    sign_in(SignInState::Waiting {
        gives_up_at: at(1_795_858_320_000),
    })
}

fn finishing() -> SignIn {
    sign_in(SignInState::Finishing {
        step: SignInStep::Exchanging,
    })
}

/// Mock responses for account, session, quota, settings, and sign-in control
/// routes.
fn api_of_control_routes(seen: &Seen) -> Option<Reply> {
    let reply = match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/v1/accounts/1795858200001/enable" | "/v1/accounts/1795858200001/disable") => {
            (200, JSON, json(&account()))
        }
        ("POST", "/v1/accounts/1795858200001/rename") => (200, JSON, json(&account())),
        ("DELETE", "/v1/accounts/1795858200001") => (200, JSON, json(&removed())),
        ("POST", "/v1/accounts/1795858200001/switch") => {
            let switched = Switched {
                account: account(),
                eligible: true,
                reason: None,
                outranked_by: None,
            };
            (200, JSON, json(&switched))
        }
        ("GET", "/v1/sessions" | "/v1/sessions?account=1795858200001") => {
            let list = SessionList {
                sessions: Vec::new(),
                last_event: "7f3a09c2:4".into(),
            };
            (200, JSON, json(&list))
        }
        ("GET", "/v1/quota") => {
            let summary = QuotaSummary {
                accounts: Vec::new(),
                pool: PoolQuota::default(),
                unknown_tiers: Vec::new(),
                fleet_forecast: None,
                fleet_timeline: None,
                last_event: "7f3a09c2:4".into(),
            };
            (200, JSON, json(&summary))
        }
        ("POST", "/v1/probe") => {
            let status = ProbeStatus {
                enabled: false,
                interval_seconds: 0,
                running: false,
                last_run_started_at: Some(at(1_795_858_200_000)),
                last_run_finished_at: Some(at(1_795_858_201_000)),
                next_run_at: None,
                accounts: Vec::new(),
            };
            (200, JSON, json(&status))
        }
        ("GET", "/v1/settings") | ("POST", "/v1/server/reload") => (200, JSON, json(&settings())),
        ("PATCH", "/v1/settings") => {
            let changed = SettingsChanged {
                settings: settings(),
                dropped: vec![ThresholdKey::Unified5h],
                accounts: vec![account()],
            };
            (200, JSON, json(&changed))
        }
        ("POST", "/v1/logins") => {
            let started = SignInStarted {
                sign_in: waiting(),
                url: Some(Secret::new("marked-sign-in-link-0003")),
                browser_url: None,
            };
            (201, JSON, json(&started))
        }
        ("GET", "/v1/logins/7") => (200, JSON, json(&waiting())),
        ("POST", "/v1/logins/7/code") => (200, JSON, json(&finishing())),
        ("DELETE", "/v1/logins/7") => (204, JSON, Vec::new()),
        _ => return None,
    };
    Some(reply)
}

/// What `tug-api` answers on each route.
fn api(seen: &Seen) -> Reply {
    if let Some(reply) = api_of_control_routes(seen) {
        return reply;
    }
    match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/v1/server") => (200, JSON, json(&server_state())),
        ("POST", "/v1/server/drain") => (
            200,
            JSON,
            json(&tug_protocol::DrainReply {
                drain: tug_protocol::DrainStatus {
                    draining: true,
                    since: Some(at(1_795_858_200_000)),
                    in_flight: 1,
                },
                last_event: "7f3a09c2:4".into(),
            }),
        ),
        ("POST", "/v1/server/undrain") => (
            200,
            JSON,
            json(&tug_protocol::DrainReply {
                drain: tug_protocol::DrainStatus::default(),
                last_event: "7f3a09c2:5".into(),
            }),
        ),
        ("GET", "/v1/clients") => (
            200,
            JSON,
            json(&tug_protocol::ClientsUsage {
                clients: Vec::new(),
                dimensions: Vec::new(),
                limits: Vec::new(),
                last_event: "7f3a09c2:6".into(),
            }),
        ),
        ("GET", "/v1/accounts") => {
            let list = AccountList {
                accounts: vec![account()],
                last_event: "7f3a09c2:3".into(),
            };
            (200, JSON, json(&list))
        }
        ("POST", "/v1/accounts") => (201, JSON, json(&account())),
        ("PUT", "/v1/accounts/1795858200001/credential") => (200, JSON, json(&account())),
        ("POST", "/v1/launches") => {
            let launch = Launch {
                id: 1_795_858_200_002,
                token: Secret::new("ab12cd34"),
            };
            (201, JSON, json(&launch))
        }
        ("POST", "/v1/launches/1795858200002/end") => (204, JSON, Vec::new()),
        _ => (
            404,
            Problem::CONTENT_TYPE,
            json(&Problem::new(ErrorCode::NotFound, None)),
        ),
    }
}

#[tokio::test]
async fn each_call_sends_its_route_and_body_and_reads_its_reply() {
    let server = Server::start(api);
    let client = server.client();
    assert_eq!(client.socket(), server.socket.as_path());

    assert_eq!(client.server().await.unwrap(), server_state());
    assert!(client.drain().await.unwrap().drain.draining);
    assert!(!client.undrain().await.unwrap().drain.draining);
    assert!(client.clients_usage().await.unwrap().clients.is_empty());
    assert_eq!(client.accounts().await.unwrap().accounts, [account()]);
    let add = AddAccount {
        name: "work".to_owned(),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new("marked-access-token-0002"),
            refresh_token: None,
            expires_at: at(1_795_880_000_000),
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    };
    assert_eq!(client.add_account(&add).await.unwrap(), account());
    let rotate = tug_protocol::ReplaceCredential {
        api_key: Secret::new("sk-ant-api03-marked-rotate"),
    };
    assert_eq!(
        client
            .replace_credential(1_795_858_200_001, &rotate)
            .await
            .unwrap(),
        account()
    );
    let new = NewLaunch {
        client: tug_protocol::Client::ClaudeCode,
        cwd: "/work".to_owned(),
        pid: 4242,
        mode: ClientMode::Mitm,
        claude_config_dir: None,
        profile: None,
        rule: None,
    };
    let launch = client.register_launch(&new).await.unwrap();
    assert_eq!(launch.id, 1_795_858_200_002);
    assert_eq!(launch.token.expose(), "ab12cd34");
    let end = LaunchEnd {
        exit_code: Some(0),
        signal: None,
    };
    client.end_launch(launch.id, &end).await.unwrap();

    assert_eq!(
        server.seen(),
        [
            sent("GET", "/v1/server", None),
            sent("POST", "/v1/server/drain", None),
            sent("POST", "/v1/server/undrain", None),
            sent("GET", "/v1/clients", None),
            sent("GET", "/v1/accounts", None),
            sent("POST", "/v1/accounts", Some(json(&add))),
            sent(
                "PUT",
                "/v1/accounts/1795858200001/credential",
                Some(json(&rotate)),
            ),
            sent("POST", "/v1/launches", Some(json(&new))),
            sent("POST", "/v1/launches/1795858200002/end", Some(json(&end))),
        ]
    );
}

/// What a client sends: the method, the path, the host every request
/// carries, and the body as JSON with its content type when it has one.
fn sent(method: &str, path: &str, body: Option<Vec<u8>>) -> Seen {
    Seen {
        method: method.to_owned(),
        path: path.to_owned(),
        // HTTP/1.1 needs a host, and a socket has none of its own.
        host: Some("localhost".to_owned()),
        content_type: body.as_ref().map(|_| "application/json".to_owned()),
        body: body
            .map(|body| String::from_utf8(body).unwrap())
            .unwrap_or_default(),
    }
}

/// Exercises account actions, sessions, quota, probe, settings, and sign-in
/// routes against the mock control API server.
#[tokio::test]
async fn each_call_sends_its_method_and_path_and_reads_its_reply() {
    let server = Server::start(api);
    let client = server.client();
    let work = 1_795_858_200_001;

    assert_eq!(client.enable_account(work).await.unwrap(), account());
    assert_eq!(client.disable_account(work).await.unwrap(), account());
    let rename = RenameAccount {
        name: "home".to_owned(),
    };
    assert_eq!(
        client.rename_account(work, &rename).await.unwrap(),
        account()
    );
    assert_eq!(client.remove_account(work).await.unwrap(), removed());
    let switched = client.switch_account(work).await.unwrap();
    assert_eq!((switched.account, switched.eligible), (account(), true));
    let all = client.sessions(None).await.unwrap();
    assert_eq!(all.last_event.as_str(), "7f3a09c2:4");
    client.sessions(Some(work)).await.unwrap();
    assert_eq!(client.quota().await.unwrap().pool, PoolQuota::default());
    let probed = client.probe().await.unwrap();
    assert!(!probed.enabled);
    assert!(probed.last_run_finished_at.is_some());
    assert_eq!(client.settings().await.unwrap(), settings());
    let patch = SettingsPatch {
        edits: vec![SettingsEdit::Priority {
            account: work,
            place: Place::First,
        }],
    };
    let changed = client.edit_settings(&patch).await.unwrap();
    assert_eq!(changed.dropped, [ThresholdKey::Unified5h]);
    let new = NewSignIn {
        provider: None,
        name: Some("work".to_owned()),
        method: SignInMethod::Browser,
        routing: None,
    };
    let started = client.start_sign_in(&new).await.unwrap();
    assert_eq!(started.sign_in, waiting());
    let link = started.url.as_ref().map(Secret::expose);
    assert_eq!(link, Some("marked-sign-in-link-0003"));
    assert_eq!(client.sign_in(SIGN_IN).await.unwrap(), waiting());
    let code = PastedCode {
        text: Secret::new("marked-pasted-code-0002"),
    };
    assert_eq!(
        client.submit_code(SIGN_IN, &code).await.unwrap(),
        finishing()
    );
    client.cancel_sign_in(SIGN_IN).await.unwrap();

    assert_eq!(
        server.seen(),
        [
            sent("POST", "/v1/accounts/1795858200001/enable", None),
            sent("POST", "/v1/accounts/1795858200001/disable", None),
            sent(
                "POST",
                "/v1/accounts/1795858200001/rename",
                Some(json(&rename))
            ),
            sent("DELETE", "/v1/accounts/1795858200001", None),
            sent("POST", "/v1/accounts/1795858200001/switch", None),
            sent("GET", "/v1/sessions", None),
            sent("GET", "/v1/sessions?account=1795858200001", None),
            sent("GET", "/v1/quota", None),
            sent("POST", "/v1/probe", None),
            sent("GET", "/v1/settings", None),
            sent("PATCH", "/v1/settings", Some(json(&patch))),
            sent("POST", "/v1/logins", Some(json(&new))),
            sent("GET", "/v1/logins/7", None),
            sent("POST", "/v1/logins/7/code", Some(json(&code))),
            sent("DELETE", "/v1/logins/7", None),
        ]
    );
}

/// Verifies `POST /v1/server/reload` returns the active settings on success
/// and surfaces a `409 config_invalid` problem with validation detail on error.
#[tokio::test]
async fn reload_posts_to_the_server_and_reads_the_settings_in_force() {
    let server = Server::start(api);
    assert_eq!(server.client().reload().await.unwrap(), settings());
    assert_eq!(server.seen(), [sent("POST", "/v1/server/reload", None)]);

    fn refuse(_: &Seen) -> Reply {
        let problem = Problem::new(
            ErrorCode::ConfigInvalid,
            Some(Text::new("`pool.hold_seconds` must be a whole number")),
        );
        (409, Problem::CONTENT_TYPE, json(&problem))
    }
    let server = Server::start(refuse);
    let error = server.client().reload().await.unwrap_err();
    let Error::Refused(problem) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        (problem.status, problem.code),
        (409, ErrorCode::ConfigInvalid)
    );
    assert_eq!(
        error.to_string(),
        "the server refused the request: the config file does not pass its check; \
         the detail says why (`pool.hold_seconds` must be a whole number)"
    );
}

#[tokio::test]
async fn a_missing_socket_is_not_running() {
    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join(SOCKET_NAME);
    let error = Client::new(&socket).server().await.unwrap_err();
    assert!(matches!(error, Error::NotRunning), "{error:?}");

    // A socket file that nothing listens on any more, as a server that died
    // leaves it.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    let error = Client::new(&socket).server().await.unwrap_err();
    assert!(matches!(error, Error::NotRunning), "{error:?}");
    assert_eq!(error.to_string(), "the server is not running");
}

#[tokio::test]
async fn a_socket_path_too_long_for_the_system_is_refused_with_the_path_and_the_limit() {
    // The system's own error, "path must be shorter than SUN_LEN", names
    // neither the path nor its limit. The server refuses the same path in
    // the same words when it binds (`tug_api::Error::PathTooLong`).
    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("s".repeat(120)).join(SOCKET_NAME);
    let client = Client::new(&socket);
    let said = format!(
        "the socket's path {socket:?} is {} bytes, too long for a Unix socket on this system, \
         which takes at most {}",
        socket.as_os_str().len(),
        tug_protocol::SOCKET_PATH_MAX
    );

    let error = client.server().await.unwrap_err();
    assert!(
        matches!(&error, Error::SocketPathTooLong(too_long) if too_long.path == socket),
        "{error:?}"
    );
    assert_eq!(error.to_string(), said);
    let error = client.events(None).await.unwrap_err();
    assert_eq!(error.to_string(), said);
}

#[tokio::test]
async fn a_problem_is_an_error_with_its_code() {
    fn refuse(_: &Seen) -> Reply {
        let problem = Problem {
            status: 409,
            code: ErrorCode::NameTaken,
            title: Text::new("an account has this name"),
            detail: Some(Text::new("account 7")),
        };
        (409, Problem::CONTENT_TYPE, json(&problem))
    }
    let server = Server::start(refuse);
    let error = server.client().accounts().await.unwrap_err();
    let Error::Refused(problem) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(problem.code, ErrorCode::NameTaken);
    assert_eq!(problem.status, 409);
    assert_eq!(
        error.to_string(),
        "the server refused the request: an account has this name (account 7)"
    );

    // A code this client does not know, with text a terminal would obey.
    fn newer(_: &Seen) -> Reply {
        let body = br#"{"status":423,"code":"rule_conflict","title":"held\u001b[2J by\na rule"}"#;
        (423, Problem::CONTENT_TYPE, body.to_vec())
    }
    let server = Server::start(newer);
    let Error::Refused(problem) = server.client().server().await.unwrap_err() else {
        panic!("not refused");
    };
    assert_eq!(problem.code, ErrorCode::Unknown);
    assert_eq!(problem.title.as_str(), "held by a rule");

    // An error status with no problem is not what the route promises.
    fn bare(_: &Seen) -> Reply {
        (500, "text/plain", b"oops marked-secret-text".to_vec())
    }
    let server = Server::start(bare);
    let error = server.client().server().await.unwrap_err();
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "GET /v1/server was answered 500 with no problem document"
    );
}

#[tokio::test]
async fn a_reply_that_is_not_the_routes_is_a_protocol_error_that_quotes_none_of_it() {
    fn wrong_status(_: &Seen) -> Reply {
        (200, "application/json", json(&account()))
    }
    let server = Server::start(wrong_status);
    let error = server
        .client()
        .add_account(&add_account())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "POST /v1/accounts was answered 200 where the route promises 201"
    );

    fn wrong_body(_: &Seen) -> Reply {
        (
            200,
            "application/json",
            br#"{"version":"marked-secret-text"}"#.to_vec(),
        )
    }
    let server = Server::start(wrong_body);
    let error = server.client().server().await.unwrap_err();
    let message = error.to_string();
    assert!(
        message.starts_with("the reply to GET /v1/server is not what the route promises (line 1"),
        "{message}"
    );
    assert!(!message.contains("marked-secret-text"), "{message}");

    // A reply over 16 MiB is not read to its end.
    fn huge(_: &Seen) -> Reply {
        (200, "application/json", vec![b' '; 16 * 1024 * 1024 + 1])
    }
    let server = Server::start(huge);
    let error = server.client().server().await.unwrap_err();
    assert_eq!(error.to_string(), "the reply is over 16 MiB");
}

#[tokio::test]
async fn path_segments_with_spaces_slashes_and_dots_are_percent_encoded() {
    fn reject_invalid(_: &Seen) -> Reply {
        let problem = Problem {
            status: 400,
            code: ErrorCode::InvalidRule,
            title: Text::new("invalid rule"),
            detail: None,
        };
        (400, Problem::CONTENT_TYPE, json(&problem))
    }
    let server = Server::start(reject_invalid);
    for bad in ["bad id", "a/b?c=1#d", "..", "."] {
        let err = server.client().rule(bad).await.unwrap_err();
        assert!(
            matches!(err, Error::Refused(ref p) if p.code == ErrorCode::InvalidRule),
            "rule({bad:?}): got {err:?}"
        );
        let err = server.client().session_detail(bad).await.unwrap_err();
        assert!(
            matches!(err, Error::Refused(ref p) if p.code == ErrorCode::InvalidRule),
            "session_detail({bad:?}): got {err:?}"
        );
    }
    let seen = server.seen();
    assert_eq!(seen[0].path, "/v1/rules/bad%20id");
    assert_eq!(seen[1].path, "/v1/sessions/bad%20id");
    assert_eq!(seen[2].path, "/v1/rules/a%2Fb%3Fc%3D1%23d");
    assert_eq!(seen[4].path, "/v1/rules/%2E%2E");
    assert_eq!(seen[6].path, "/v1/rules/%2E");
}

fn add_account() -> AddAccount {
    AddAccount {
        name: "work".to_owned(),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        credential: NewCredential {
            access_token: Secret::new("marked-access-token-0003"),
            refresh_token: None,
            expires_at: at(1_795_880_000_000),
            refresh_expires_at: None,
        },
        identity: None,
        plan: None,
        priority: None,
        routing: None,
        upstream: None,
    }
}

/// A listener on `tug.sock` in `folder` that takes each connection and
/// hands it to `hold`, which never answers.
fn silent(
    folder: &Path,
    hold: fn(tokio::net::UnixStream) -> tokio::task::JoinHandle<()>,
) -> PathBuf {
    let socket = folder.join(SOCKET_NAME);
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            drop(hold(stream));
        }
    });
    socket
}

#[tokio::test(start_paused = true)]
async fn a_server_that_says_nothing_is_no_answer() {
    // It takes the connection and closes it with no reply.
    let folder = tempfile::tempdir().unwrap();
    let socket = silent(folder.path(), |stream| {
        tokio::spawn(async move { drop(stream) })
    });
    let error = Client::new(&socket).server().await.unwrap_err();
    assert!(matches!(error, Error::NoAnswer), "{error:?}");

    // It reads the request and never answers: the call ends after 5 seconds
    // of the paused clock. The clock moves on to the next timer whenever
    // every task waits, also while bytes are on their way, so it is held
    // until the server has the request: the call's 5 seconds start on the
    // clock as the test's stopwatch does, and end with the call itself.
    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join(SOCKET_NAME);
    let listener = UnixListener::bind(&socket).unwrap();
    let (heard, request_in) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 1024];
        let _ = stream.read(&mut request).await;
        let _ = heard.send(());
        tokio::time::sleep(Duration::from_secs(3600)).await;
    });
    let client = Client::new(&socket);
    let started = tokio::time::Instant::now();
    let (error, _) = tokio::join!(client.server(), clock_held(request_in));
    let error = error.unwrap_err();
    assert!(matches!(error, Error::NoAnswer), "{error:?}");
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(
        error.to_string(),
        "the server took the request and did not answer"
    );
}

#[tokio::test]
async fn a_reply_that_is_not_http_is_a_protocol_error() {
    let folder = tempfile::tempdir().unwrap();
    let socket = silent(folder.path(), |mut stream| {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut request = vec![0; 1024];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(b"hello there\r\n\r\n").await;
        })
    });
    let error = Client::new(&socket).server().await.unwrap_err();
    assert!(matches!(error, Error::Protocol(_)), "{error:?}");
    assert_eq!(error.to_string(), "the reply is not HTTP/1.1");
}

#[tokio::test]
async fn client_calls_hit_expected_paths_and_methods() {
    use tug_protocol::{
        AddedRule, ClearModelHoldRequest, Cordoned, NewRule, Released, ReservationList, Rule,
        RuleEnd, RuleEndSpec, RuleList, RuleScope, RuleScopeSpec, RuleWhen, RuleWhenSpec,
        RulesChanged, SessionDetail, SessionTimeline, UnpinRequest, UnreserveRequest, UsageGroupBy,
        UsageSummary, UsageTotals, UsageWindow,
    };

    fn answer(seen: &Seen) -> Reply {
        let sample_rule = Rule {
            id: "r-1".into(),
            scope: RuleScope::Session {
                session: "s1".into(),
            },
            when: RuleWhen::default(),
            accounts: None,
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            ends: RuleEnd::Cleared,
            created_at: at(1_795_858_200_000),
            last_seen_at: at(1_795_858_200_000),
            shadowed: false,
            target: None,
            color: None,
        };
        let cordoned = Cordoned {
            account: account(),
            cordoned: true,
            remaining: 0,
            in_service: 1,
        };
        let released = Released {
            account: account(),
            released: 2,
            still_current: true,
        };
        let detail = SessionDetail {
            id: "s1".into(),
            client: "claude-code".into(),
            launch: None,
            folder: None,
            pid: None,
            title: None,
            first_seen: at(1_795_858_200_000),
            last_seen: at(1_795_858_200_000),
            active: true,
            in_flight: 0,
            requests: 1,
            conversations: 1,
            models: Vec::new(),
            persisted_usage: Vec::new(),
            rules: Vec::new(),
            last_decision: None,
            last_event: "7f3a09c2:1".into(),
        };
        let timeline = SessionTimeline {
            session: "s1".into(),
            entries: Vec::new(),
            next_cursor: None,
        };
        let usage = UsageSummary {
            group_by: UsageGroupBy::Model,
            window: UsageWindow::FiveHour,
            totals: UsageTotals::default(),
            rows: Vec::new(),
            next_cursor: None,
        };
        match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/accounts/1/cordon" | "/v1/accounts/1/uncordon") => {
                (200, "application/json", json(&cordoned))
            }
            ("POST", "/v1/accounts/1/release") => (200, "application/json", json(&released)),
            ("GET", "/v1/rules") => (
                200,
                "application/json",
                json(&RuleList {
                    rules: vec![sample_rule],
                    last_event: "7f3a09c2:1".into(),
                }),
            ),
            ("GET", "/v1/rules/r-1") => (200, "application/json", json(&sample_rule)),
            ("POST", "/v1/rules") => (
                201,
                "application/json",
                json(&AddedRule {
                    rule: sample_rule,
                    session_seen: Some(true),
                }),
            ),
            ("DELETE", "/v1/rules/r-1") => (204, "application/json", Vec::new()),
            ("POST", "/v1/rules/unpin" | "/v1/rules/unreserve" | "/v1/rules/clear-model-hold") => {
                (200, "application/json", json(&RulesChanged { changed: 1 }))
            }
            ("GET", "/v1/reservations") => (
                200,
                "application/json",
                json(&ReservationList {
                    reservations: Vec::new(),
                    last_event: "7f3a09c2:1".into(),
                }),
            ),
            ("GET", "/v1/sessions/s1") => (200, "application/json", json(&detail)),
            ("GET", "/v1/sessions/s1/timeline?before=10&limit=5") => {
                (200, "application/json", json(&timeline))
            }
            ("GET", "/v1/usage?by=model&window=5h&cursor=2&limit=10") => {
                (200, "application/json", json(&usage))
            }
            ("GET", "/v1/routes/preview") => (
                200,
                "application/json",
                json(&tug_protocol::RoutePreviewList {
                    routes: Vec::new(),
                    last_event: "7f3a09c2:1".into(),
                }),
            ),
            other => panic!("unexpected call: {other:?}"),
        }
    }

    let server = Server::start(answer);
    let client = Client::with_timeout(&server.socket, Duration::from_secs(2));

    assert!(client.cordon_account(1).await.unwrap().cordoned);
    assert!(client.uncordon_account(1).await.unwrap().cordoned);
    assert_eq!(client.release_account(1).await.unwrap().released, 2);
    assert_eq!(client.rules().await.unwrap().rules.len(), 1);
    assert_eq!(client.rule("r-1").await.unwrap().id.as_str(), "r-1");
    client
        .add_rule(&NewRule {
            scope: RuleScopeSpec::Session {
                session: "s1".to_owned(),
            },
            when: RuleWhenSpec::default(),
            accounts: None,
            model: None,
            reserve: None,
            on_unavailable: None,
            ends: RuleEndSpec::Cleared,
        })
        .await
        .unwrap();
    client.remove_rule("r-1").await.unwrap();
    client
        .unpin(&UnpinRequest {
            session: "s1".to_owned(),
            launch: None,
            models: Vec::new(),
        })
        .await
        .unwrap();
    client
        .unreserve(&UnreserveRequest {
            account: 1,
            session: None,
            models: Vec::new(),
        })
        .await
        .unwrap();
    client
        .clear_model_hold(&ClearModelHoldRequest {
            session: "s1".to_owned(),
        })
        .await
        .unwrap();
    assert!(client.reservations().await.unwrap().reservations.is_empty());
    assert_eq!(client.session_detail("s1").await.unwrap().id.as_str(), "s1");
    assert!(
        client
            .session_timeline("s1", Some(10), Some(5))
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    let u = client
        .usage(
            UsageGroupBy::Model,
            UsageWindow::FiveHour,
            Some(2),
            Some(10),
        )
        .await
        .unwrap();
    assert_eq!(u.window, UsageWindow::FiveHour);
    assert!(client.routes_preview().await.unwrap().routes.is_empty());

    let paths: Vec<(String, String)> = server
        .seen()
        .into_iter()
        .map(|s| (s.method, s.path))
        .collect();
    let refs: Vec<(&str, &str)> = paths
        .iter()
        .map(|(m, p)| (m.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        refs,
        [
            ("POST", "/v1/accounts/1/cordon"),
            ("POST", "/v1/accounts/1/uncordon"),
            ("POST", "/v1/accounts/1/release"),
            ("GET", "/v1/rules"),
            ("GET", "/v1/rules/r-1"),
            ("POST", "/v1/rules"),
            ("DELETE", "/v1/rules/r-1"),
            ("POST", "/v1/rules/unpin"),
            ("POST", "/v1/rules/unreserve"),
            ("POST", "/v1/rules/clear-model-hold"),
            ("GET", "/v1/reservations"),
            ("GET", "/v1/sessions/s1"),
            ("GET", "/v1/sessions/s1/timeline?before=10&limit=5"),
            ("GET", "/v1/usage?by=model&window=5h&cursor=2&limit=10"),
            ("GET", "/v1/routes/preview"),
        ]
    );
}

#[tokio::test]
async fn resets_and_advice_client_calls_hit_every_route() {
    use tug_protocol::{
        AdviceDeclineReply, AdviceReason, CodexRedeemPolicy, ResetReadReply, ResetRedeemReply,
        ResetsSnapshot, SessionAdvice, StopHookAction, WarmupMode, WarmupStatus,
    };

    fn handler(seen: &Seen) -> Reply {
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET" | "POST", "/v1/warmup") => (
                200,
                JSON,
                json(&WarmupStatus {
                    enabled: false,
                    mode: WarmupMode::Off,
                    interval_seconds: 0,
                    schedule: None,
                    resolved: None,
                    running: false,
                    last_run_started_at: None,
                    last_run_finished_at: None,
                    next_run_at: None,
                    accounts: Vec::new(),
                }),
            ),
            ("GET", "/v1/resets") => (
                200,
                JSON,
                json(&ResetsSnapshot {
                    auto_redeem_resets: false,
                    codex_policy: CodexRedeemPolicy {
                        min_days_to_reset: 0.0,
                        max_share: 1.0,
                        max_per_day: 0,
                    },
                    codex_redeemed_last_24h: 0,
                    claude_fleet_hold_until: None,
                    codex_fleet_hold_until: None,
                    accounts: Vec::new(),
                    last_event: "7f3a09c2:0".into(),
                }),
            ),
            ("POST", "/v1/resets/read") => (
                200,
                JSON,
                json(&ResetReadReply {
                    account: AccountRef {
                        id: 1,
                        name: Some("work".into()),
                    },
                    read: true,
                    details: None,
                    readable_at: None,
                }),
            ),
            ("POST", "/v1/resets/redeem") => (
                200,
                JSON,
                json(&ResetRedeemReply {
                    account: AccountRef {
                        id: 1,
                        name: Some("work".into()),
                    },
                    provider: Provider::Anthropic,
                    redeemed: true,
                    message: "redeemed".into(),
                    result: Some("reset".into()),
                    resets_left: Some(1),
                    cleared: vec!["seven_day".into()],
                    windows_reset: None,
                }),
            ),
            ("GET", "/v1/sessions/s1/advice") => (
                200,
                JSON,
                json(&SessionAdvice {
                    account: None,
                    via: None,
                    context: None,
                    enabled: false,
                    ask: false,
                    recommendation: None,
                    reason: AdviceReason::Disabled,
                    last_event: "7f3a09c2:0".into(),
                }),
            ),
            ("POST", "/v1/sessions/s1/advice/decline") => (
                200,
                JSON,
                json(&AdviceDeclineReply {
                    recorded: false,
                    cooldown_until: None,
                }),
            ),
            ("POST", "/v1/sessions/s1/advice/stop-hook") => {
                (200, JSON, json(&StopHookAction::None))
            }
            ("POST", "/v1/api") => (
                200,
                JSON,
                json(&tug_protocol::ApiCallResponse {
                    account: 1,
                    provider: tug_protocol::Provider::Anthropic,
                    status: 200,
                    reason: "OK".into(),
                    headers: vec![tug_protocol::ApiHeader {
                        name: "content-type".into(),
                        value: "application/json".into(),
                    }],
                    body: r#"{"ok":true}"#.to_owned(),
                    routing: None,
                }),
            ),
            other => panic!("unexpected route {other:?}"),
        }
    }

    let server = Server::start(handler);
    let client = server.client();
    assert_eq!(client.warmup_status().await.unwrap().mode, WarmupMode::Off);
    assert_eq!(client.warmup_now().await.unwrap().mode, WarmupMode::Off);
    assert!(!client.resets().await.unwrap().auto_redeem_resets);
    assert!(client.resets_read(1).await.unwrap().read);
    assert!(client.resets_redeem(1, "g-1", true).await.unwrap().redeemed);
    assert_eq!(
        client.session_advice("s1").await.unwrap().reason,
        AdviceReason::Disabled
    );
    assert!(!client.decline_session_advice("s1").await.unwrap().recorded);
    assert_eq!(client.stop_hook("s1").await.unwrap(), StopHookAction::None);
    let api_res = client
        .call_api(&tug_protocol::ApiCallRequest {
            path: "/v1/models".to_owned(),
            method: None,
            account: None,
            data: None,
        })
        .await
        .unwrap();
    assert_eq!(api_res.status, 200);
    assert_eq!(api_res.body, r#"{"ok":true}"#);

    let paths: Vec<(String, String)> = server
        .seen()
        .into_iter()
        .map(|s| (s.method, s.path))
        .collect();
    let refs: Vec<(&str, &str)> = paths
        .iter()
        .map(|(m, p)| (m.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        refs,
        [
            ("GET", "/v1/warmup"),
            ("POST", "/v1/warmup"),
            ("GET", "/v1/resets"),
            ("POST", "/v1/resets/read"),
            ("POST", "/v1/resets/redeem"),
            ("GET", "/v1/sessions/s1/advice"),
            ("POST", "/v1/sessions/s1/advice/decline"),
            ("POST", "/v1/sessions/s1/advice/stop-hook"),
            ("POST", "/v1/api"),
        ]
    );
}

#[tokio::test]
async fn callback_routes_round_trip() {
    fn handler(seen: &Seen) -> Reply {
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/v1/callback") => (
                200,
                JSON,
                json(&tug_protocol::CallbackStatus {
                    signed_in: true,
                    expired: false,
                    user: Some(tug_protocol::CallbackUser {
                        id: Some("u-1".into()),
                        email: Some("owner@example.com".into()),
                        name: Some("Owner".into()),
                    }),
                    error: None,
                    sync: tug_protocol::CallbackSyncSummary::default(),
                }),
            ),
            ("POST", "/v1/callback/login") => (
                200,
                JSON,
                json(&tug_protocol::CallbackLogin {
                    id: 9,
                    state: tug_protocol::CallbackLoginState::Waiting,
                    url: Some(tug_protocol::Secret::new("https://oid.jp/TEST01")),
                    expires_at: Some(at(1_795_858_800_000)),
                    user: None,
                    error: None,
                }),
            ),
            ("GET", "/v1/callback/login/9") => (
                200,
                JSON,
                json(&tug_protocol::CallbackLogin {
                    id: 9,
                    state: tug_protocol::CallbackLoginState::Succeeded,
                    url: None,
                    expires_at: None,
                    user: None,
                    error: None,
                }),
            ),
            ("DELETE", "/v1/callback/login/9") => (204, JSON, Vec::new()),
            ("POST", "/v1/callback/sync") => (
                200,
                JSON,
                json(&tug_protocol::CallbackSyncReply {
                    signed_in: true,
                    adopted: 2,
                    ..tug_protocol::CallbackSyncReply::default()
                }),
            ),
            ("POST", "/v1/callback/logout") => (
                200,
                JSON,
                json(&tug_protocol::CallbackLogoutReply {
                    was_signed_in: true,
                    revoked: true,
                }),
            ),
            other => panic!("unexpected route {other:?}"),
        }
    }

    let server = Server::start(handler);
    let client = server.client();
    assert!(client.callback_status().await.unwrap().signed_in);
    let started = client.callback_login(false).await.unwrap();
    assert_eq!(started.id, 9);
    assert_eq!(
        client.callback_login_status(9).await.unwrap().state,
        tug_protocol::CallbackLoginState::Succeeded
    );
    client.callback_login_cancel(9).await.unwrap();
    assert_eq!(client.callback_sync().await.unwrap().adopted, 2);
    assert!(client.callback_logout().await.unwrap().revoked);
}

#[tokio::test]
async fn tcp_client_sends_bearer_auth_for_unary_and_sse_and_redacts_debug() {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_state = server_state();
    let state_bytes = json(&expected_state);

    let server_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let state_bytes = state_bytes.clone();
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let state_bytes = state_bytes.clone();
                async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    assert_eq!(auth.as_deref(), Some("Bearer super-secret-key"));
                    if req.uri().path() == "/v1/events" {
                        let body = "id: 7f3a09c2:0\nevent: hello\ndata: \
                            {\"run\":\"7f3a09c2\",\"last_event\":\"7f3a09c2:0\",\"api_revision\":10}\n\n";
                        let mut resp = Response::new(Full::new(Bytes::from(body)));
                        resp.headers_mut().insert(
                            "content-type",
                            hyper::header::HeaderValue::from_static("text/event-stream"),
                        );
                        Ok::<_, hyper::Error>(resp)
                    } else {
                        let mut resp = Response::new(Full::new(Bytes::from(state_bytes)));
                        resp.headers_mut().insert(
                            "content-type",
                            hyper::header::HeaderValue::from_static(JSON),
                        );
                        Ok::<_, hyper::Error>(resp)
                    }
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        }
    });

    let client = Client::tcp(addr, Some("super-secret-key".to_owned()));
    assert_eq!(client.tcp_addr(), Some(addr));
    let dbg = format!("{client:?}");
    assert!(!dbg.contains("super-secret-key"), "{dbg}");
    assert!(dbg.contains("[redacted]"), "{dbg}");

    let got = client.server().await.unwrap();
    assert_eq!(got, expected_state);

    let mut events = client.events(None).await.unwrap();
    let frame = events.next().await.unwrap().unwrap();
    assert!(matches!(frame, tug_client::Frame::Hello(_)), "{frame:?}");
    drop(events);

    server_task.await.unwrap();
}

#[tokio::test]
async fn routing_and_sx_client_calls_round_trip() {
    fn handler(seen: &Seen) -> Reply {
        match (seen.method.as_str(), seen.path.as_str()) {
            ("PUT", "/v1/accounts/1795858200001/routing") => (200, JSON, json(&account())),
            ("POST", "/v1/routing/check") => (
                200,
                JSON,
                json(&tug_protocol::CheckRoutingReply {
                    ok: true,
                    host: "upstream.example".into(),
                    ms: Some(42),
                    error: None,
                }),
            ),
            ("GET", "/v1/sx/balance") => (
                200,
                JSON,
                json(&tug_protocol::SxBalance {
                    balance: Some(12.5),
                    traffic_gb: Some(3.25),
                }),
            ),
            other => panic!("unexpected route {other:?}"),
        }
    }

    let server = Server::start(handler);
    let client = server.client();
    let work = 1_795_858_200_001;
    let set = tug_protocol::SetAccountRouting {
        routing: Some(Secret::new("socks5h://u:p@10.0.0.5:1080")),
    };
    assert_eq!(
        client.set_account_routing(work, &set).await.unwrap(),
        account()
    );
    let check = tug_protocol::CheckRoutingRequest {
        routing: Some(Secret::new("socks5h://u:p@10.0.0.5:1080")),
        account: None,
        provider: None,
    };
    let reply = client.check_routing(&check).await.unwrap();
    assert!(reply.ok);
    assert_eq!(reply.ms, Some(42));
    let bal = client.sx_balance().await.unwrap();
    assert_eq!(bal.balance, Some(12.5));
    assert_eq!(bal.traffic_gb, Some(3.25));

    assert_eq!(
        server.seen(),
        [
            sent(
                "PUT",
                "/v1/accounts/1795858200001/routing",
                Some(json(&set))
            ),
            sent("POST", "/v1/routing/check", Some(json(&check))),
            sent("GET", "/v1/sx/balance", None),
        ]
    );
}
