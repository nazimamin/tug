//! `tug claude` from the built program, against a whole `tug serve` from the
//! same program, with a shell script named `claude` on a temporary `PATH`
//! in place of Claude Code. The script sends one request the way its
//! environment tells it to, with `curl`, in base-URL mode to the address
//! `ANTHROPIC_BASE_URL` names, and in MITM mode through the proxy
//! `HTTPS_PROXY` names, trusting the authority `NODE_EXTRA_CA_CERTS` names
//! alone, and ends with a code the test chose. Every environment here is one the test built from nothing: no
//! `CLAUDE*` or proxy variable of the parent reaches a child, no test reads
//! `~/.claude` or starts the real `claude`, and every request goes to the
//! fake provider on this machine.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::collections::BTreeMap;
use std::fs;
use std::process::Output;

use nix::sys::signal::Signal;
use tug_client::{Events, Frame};
use tug_protocol::{EventKind, Text};
use tug_testkit::{Account, AccountId, FakeAnthropic, SESSION_HEADER};

use program::{ClaudeLaunch, Folder, Listening, PATIENCE, Served, claude_bin, on_fake};

/// The code the stand-in exits with.
const EXIT: i32 = 7;

fn launch(folder: &Folder, name: &str, session: &str) -> ClaudeLaunch {
    ClaudeLaunch::new(folder, name, session).env_var("TUG_TEST_EXIT", EXIT.to_string())
}

/// What a process wrote to standard error, line by line.
fn errors(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// How the stand-in reaches the proxy, as `tug claude` set it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    BaseUrl,
    Mitm,
}

/// The variables that send a client through a proxy.
const PROXY_VARS: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"];

/// Checks that the stand-in's environment sends it through the proxy at
/// `at` in `mode`, and no other way. Values that hold the launch's token
/// are never printed.
fn assert_routed(env: &BTreeMap<String, String>, mode: Mode, folder: &Folder, at: &Listening) {
    match mode {
        Mode::BaseUrl => assert_base_url(env, at),
        Mode::Mitm => assert_mitm(env, folder, at),
    }
}

/// `ANTHROPIC_BASE_URL` names the proxy with the launch's prefix, and no
/// proxy variable or authority is set.
fn assert_base_url(env: &BTreeMap<String, String>, at: &Listening) {
    let prefix = format!("http://{}/tug-launch/", at.proxy);
    assert!(env["ANTHROPIC_BASE_URL"].starts_with(&prefix));
    for name in PROXY_VARS.iter().chain(&["NODE_EXTRA_CA_CERTS"]) {
        assert!(!env.contains_key(*name), "{name} is set");
    }
}

/// The four proxy variables name the proxy with the launch's token as the
/// password, the server's own authority is the extra one Node trusts, the
/// loopback hosts skip the proxy, and no base address is left.
fn assert_mitm(env: &BTreeMap<String, String>, folder: &Folder, at: &Listening) {
    let proxy = &env["HTTPS_PROXY"];
    assert!(proxy.starts_with("http://tug:"));
    assert!(proxy.ends_with(&format!("@{}", at.proxy)));
    for name in PROXY_VARS {
        assert!(env.get(name) == Some(proxy), "{name} differs");
    }
    let authority = folder.state().join("ca").join("ca.pem");
    assert_eq!(env["NODE_EXTRA_CA_CERTS"], authority.to_str().unwrap());
    assert!(env["NO_PROXY"].starts_with("localhost,127.0.0.1,::1"));
    assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
}

/// The event stream's events from now on, until one makes `last` true or
/// [`PATIENCE`] passes, which fails the test with what came and the log of
/// `served`.
async fn events_until(
    events: &mut Events,
    served: &mut Served,
    last: impl Fn(&EventKind) -> bool,
) -> Vec<EventKind> {
    let mut came = Vec::new();
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let Ok(frame) = tokio::time::timeout_at(deadline, events.next()).await else {
            let log = served.seen().join("\n");
            panic!("the event did not come; these did: {came:?}\n{log}");
        };
        let frame = frame
            .unwrap()
            .unwrap_or_else(|| panic!("the stream ended; these came: {came:?}"));
        if let Frame::Event(event) = frame {
            let done = last(&event.kind);
            came.push(event.kind);
            if done {
                return came;
            }
        }
    }
}

/// The whole path of a launch, from the built program alone, in each mode:
/// `tug claude` finds `tug serve` through its socket, registers a launch, and
/// starts the stand-in, which reaches the proxy as its environment says:
/// in base-URL mode, chosen by `--no-mitm`, and in MITM mode, the server's
/// default, through a `CONNECT` tunnel that carries the launch's token and
/// TLS that trusts the server's own authority. Its request reaches the fake
/// on the pool's account, with its own login replaced. The event stream
/// says the launch was registered, that the session was first seen from
/// it, and that it ended with the stand-in's code, and the session list
/// files the session under the launch, in the folder `tug claude` ran in. When
/// the stand-in exits, `tug claude` exits with the same code, and the store
/// keeps each launch as ended.
#[tokio::test]
async fn tug_run_registers_a_launch_and_its_session_carries_it() {
    claude_bin();
    let fake = FakeAnthropic::start(vec![Account::new("a")]).await.unwrap();
    let folder = Folder::new();
    folder.configure(&on_fake(&folder, &fake, ""));
    let (mut served, listening) = Served::start(&folder).await;
    let client = listening.client();
    let mut events = client.events(None).await.unwrap();
    let modes = [
        (
            Mode::BaseUrl,
            &["--no-mitm"][..],
            "4f0c2a9e-6b1d-4c3a-9e7f-2d5b8a1c0e93",
        ),
        (Mode::Mitm, &[][..], "9a7e3b10-2c4d-4e6f-8a1b-3c5d7e9f0a2b"),
    ];

    for (sent, (mode, flags, session)) in (1..).zip(modes) {
        let launch = launch(&folder, &format!("{mode:?}"), session);
        let args: Vec<&str> = flags.iter().copied().chain(["--", "-p", "hello"]).collect();

        let output = launch.run(&folder, &args).await;

        assert_eq!(
            output.status.code(),
            Some(EXIT),
            "{mode:?}: {:?}",
            errors(&output)
        );
        let curl = launch.wrote("curl").unwrap_or_default();
        assert_eq!(
            launch.wrote("status").as_deref(),
            Some("200"),
            "{mode:?}: {curl}"
        );
        assert_routed(&launch.env(), mode, &folder, &listening);
        let requests: Vec<_> = fake
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/v1/messages"))
            .collect();
        assert_eq!(requests.len(), sent, "{mode:?}");
        let request = requests.last().unwrap();
        assert_eq!(request.account, Some(AccountId::new("a")), "{mode:?}");
        assert_eq!(request.path, "/v1/messages?beta=true", "{mode:?}");
        assert_eq!(request.header(SESSION_HEADER), Some(session), "{mode:?}");

        let came = events_until(&mut events, &mut served, |event| {
            matches!(event, EventKind::LaunchEnded { .. })
        })
        .await;
        let launches: Vec<u64> = came
            .iter()
            .filter_map(|event| {
                if let EventKind::LaunchRegistered { launch } = event {
                    Some(*launch)
                } else {
                    None
                }
            })
            .collect();
        let [id] = launches[..] else {
            panic!("{mode:?}: {came:?}");
        };
        let seen = EventKind::SessionSeen {
            session: session.into(),
            launch: Some(id),
        };
        assert!(came.contains(&seen), "{mode:?}: {came:?}");
        let ended = EventKind::LaunchEnded {
            launch: id,
            exit_code: Some(EXIT),
            signal: None,
        };
        assert_eq!(came.last(), Some(&ended), "{mode:?}: {came:?}");
        let list = client.sessions(None).await.unwrap();
        let row = list
            .sessions
            .iter()
            .find(|row| row.id.as_str() == session)
            .unwrap_or_else(|| panic!("{mode:?}: {list:?}"));
        // `tug claude` names the folder it runs in as the system gives it,
        // with every link in its path followed.
        let work = fs::canonicalize(&launch.work).unwrap();
        assert_eq!(row.launch, Some(id), "{mode:?}");
        assert_eq!(
            row.folder.as_ref().map(Text::as_str),
            work.to_str(),
            "{mode:?}"
        );
    }

    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");
    let (snapshot, _store) = tug_store::Store::open(&folder.state()).unwrap();
    assert!(snapshot.launches.is_empty(), "{:?}", snapshot.launches);
}

/// With no server on the state folder, `tug claude` exits 3 with the three
/// lines that say how to start one, and starts nothing. With
/// `--auto-fallback` it says so in one line and starts the stand-in with
/// the environment it was given: no way through the pool, and a timeout
/// raised past the hold the config file names.
#[tokio::test]
async fn tug_run_with_the_server_down_exits_3_and_auto_fallback_starts_claude_without_the_pool() {
    claude_bin();
    let folder = Folder::new();
    folder.configure("[pool]\nhold_seconds = 3600\n");
    let launch = launch(&folder, "down", "c1d2e3f4-a5b6-4c7d-8e9f-0a1b2c3d4e5f");

    let down = launch.run(&folder, &["--", "-p", "hello"]).await;

    assert_eq!(down.status.code(), Some(3), "{:?}", errors(&down));
    assert_eq!(
        errors(&down),
        [
            "tug: the server is not running.",
            "Start it with: tug serve",
            "Or pass --auto-fallback to start claude without the pool while it is down.",
        ]
    );
    assert_eq!(launch.wrote("env"), None);

    let fallback = launch
        .run(&folder, &["--auto-fallback", "--", "-p", "hello"])
        .await;

    assert_eq!(
        fallback.status.code(),
        Some(EXIT),
        "{:?}",
        errors(&fallback)
    );
    assert_eq!(
        errors(&fallback).first().map(String::as_str),
        Some("tug: the server is not running; starting claude without the pool (--auto-fallback)")
    );
    assert_eq!(launch.wrote("status").as_deref(), Some("not sent"));
    let env = launch.env();
    for name in [
        "ANTHROPIC_BASE_URL",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "https_proxy",
        "http_proxy",
        "NODE_EXTRA_CA_CERTS",
    ] {
        assert!(!env.contains_key(name), "{name} is set");
    }
    assert_eq!(
        env.get("API_TIMEOUT_MS").map(String::as_str),
        Some("3660000")
    );
    assert!(!folder.state().exists());
}
