//! Whole servers, started with `serve::start` on a temporary folder and,
//! where a request goes up, a fake provider on this machine. A client is a
//! plain TCP stream that writes its request by hand.

use std::fs::Permissions;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tug_store::Store;
use tug_testkit::{Account, FakeAnthropic, Quota, Reply, Rule, Usage};

use super::*;
use crate::serve::testing::{Captured, Folder, id};

/// The line every start under `testing = true` writes.
const ANNOUNCED: &str = "testing = true: test settings are in force";

/// A config that has the proxy listen on a port of the system's choice.
const ANY_PORT: &str = "[proxy]\nport = 0\n";

/// The paths of a server whose files are all in `folder`.
fn paths(folder: &Folder) -> Paths {
    Paths {
        config: folder.path("config.toml"),
        state_dir: folder.state(),
        claude_config_dir: folder.claude(),
    }
}

/// Writes `text` as the config file of `folder`.
fn configure(folder: &Folder, text: &str) {
    std::fs::write(folder.path("config.toml"), text).unwrap();
}

/// A config for a pool on `fake`: the test settings send every request and
/// refresh to it, and a seed in `folder` gives the pool `accounts`, with
/// tokens that last.
fn on_fake(folder: &Folder, fake: &FakeAnthropic, accounts: &[Account]) -> String {
    let seed = Seed {
        version: Seed::VERSION,
        accounts: (1..)
            .zip(accounts)
            .map(|(number, account)| SeedAccount {
                id: number,
                name: account.id.as_str().to_owned(),
                provider: None,
                codex_account_id: None,
                codex_plan_type: None,
                access_token: account.access_token.clone(),
                refresh_token: Some(account.refresh_token.clone()),
                expires_at: 4_000_000_000_000,
                five_hour: None,
                weekly: None,
                fable: None,
            })
            .collect(),
    };
    let file = folder.path("seed.json");
    std::fs::write(&file, serde_json::to_vec(&seed).unwrap()).unwrap();
    let origin = fake.base_url();
    format!(
        "testing = true\n\n{ANY_PORT}\n[test]\nupstream = \"{origin}\"\nallow_loopback = true\n\
         token_endpoint = \"{origin}/v1/oauth/token\"\nseed = \"{}\"\n",
        file.display()
    )
}

/// A streamed Opus request in base-URL mode, as Claude Code writes one.
fn message(proxy: SocketAddr) -> Vec<u8> {
    let body = r#"{"model":"claude-opus-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"the conversation of session-1"}]}"#;
    format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nhost: {proxy}\r\ncontent-type: \
         application/json\r\nanthropic-version: 2023-06-01\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Reads from `stream` until what was read holds `needle`, and returns all
/// of it.
async fn read_until(stream: &mut TcpStream, needle: &str) -> String {
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !String::from_utf8_lossy(&read).contains(needle) {
        let count = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(count, 0, "the stream ended before `{needle}`");
        read.extend_from_slice(&buffer[..count]);
    }
    String::from_utf8(read).unwrap()
}

/// Reads `stream` until it ends, by an end of file or an error, and gives
/// what was read and when it ended.
async fn read_to_end(mut stream: TcpStream) -> (String, Instant) {
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => read.extend_from_slice(&buffer[..count]),
        }
    }
    (String::from_utf8_lossy(&read).into_owned(), Instant::now())
}

/// A second server on a state folder that one already has refuses to start and
/// leaves nothing behind: the first goes on, and once it stops, a third starts
/// on the folder.
#[tokio::test]
async fn a_second_server_on_one_state_folder_refuses_to_start() {
    let folder = Folder::new();
    configure(&folder, ANY_PORT);
    let first = start(paths(&folder), system_time()).await.unwrap();

    let second = start(paths(&folder), system_time()).await.unwrap_err();

    assert!(matches!(second, Error::Locked { .. }), "{second:?}");
    assert!(
        second.to_string().starts_with("another `tug serve`"),
        "{second}"
    );
    TcpStream::connect(first.proxy()).await.unwrap();
    let certificate = folder.state().join("ca").join("ca.pem");
    assert_eq!(first.authority_certificate(), certificate);
    assert!(certificate.is_file());
    assert_eq!(first.socket(), folder.state().join("tug.sock"));
    first.stop().await.unwrap();
    let third = start(paths(&folder), system_time()).await.unwrap();
    third.stop().await.unwrap();
}

/// The proxy takes its settings from the config: where it listens, the body
/// limit, HTTP/1.1 alone inside a tunnel, and the test allowance for this
/// machine, which only `testing = true` can turn on.
#[test]
fn the_proxy_takes_its_settings_from_the_config() {
    let read = |text: &str| proxy_settings(&text.parse::<Config>().unwrap(), None, None);
    let set = read(
        "testing = true\n[proxy]\nhost = \"::1\"\nport = 4000\nhttp1_only = true\n\
         max_body_bytes = 1024\n[test]\nallow_loopback = true\n",
    );
    assert_eq!(
        set,
        Settings {
            listen: "[::1]:4000".parse().unwrap(),
            http1_only: true,
            max_body_bytes: std::num::NonZeroU64::new(1024),
            allow_loopback: true,
            loopback_only: true,
            request_log: RequestLogSettings::default(),
        }
    );
    let defaults = read("");
    assert_eq!(defaults.listen, "127.0.0.1:3457".parse().unwrap());
    assert!(!defaults.http1_only && !defaults.allow_loopback && !defaults.loopback_only);
    assert_eq!(
        defaults.max_body_bytes,
        std::num::NonZeroU64::new(64 * 1024 * 1024)
    );
    assert_eq!(read("[proxy]\nmax_body_bytes = 0\n").max_body_bytes, None);

    // TUG_HOST override and --log-to override take precedence over config defaults.
    let overridden = proxy_settings(
        &"".parse::<Config>().unwrap(),
        Some("0.0.0.0".parse().unwrap()),
        Some(Path::new("/tmp/tug-logs")),
    );
    assert_eq!(overridden.listen, "0.0.0.0:3457".parse().unwrap());
    assert_eq!(
        overridden.request_log.dir.as_deref(),
        Some(Path::new("/tmp/tug-logs"))
    );
    assert_eq!(overridden.request_log.level, LogLevel::Body);
}

/// A start that fails after the core has started, at a port another
/// program has, stops the core and the bridge and lets go of the folder: a
/// start on the same folder with a free port then succeeds.
#[tokio::test]
async fn a_start_whose_port_is_taken_leaves_nothing_running() {
    let folder = Folder::new();
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    configure(&folder, &format!("[proxy]\nport = {port}\n"));

    let refused = start(paths(&folder), system_time()).await.unwrap_err();

    assert!(matches!(refused, Error::Proxy(_)), "{refused:?}");
    assert!(
        refused
            .to_string()
            .contains(&format!("port {port} is already in use")),
        "{refused}"
    );
    configure(&folder, ANY_PORT);
    let started = start(paths(&folder), system_time()).await.unwrap();
    started.stop().await.unwrap();
}

/// Every start under `testing = true` says so, a restart on a folder the seed
/// has already filled included, and a start without it does not.
#[tokio::test]
async fn testing_is_announced_at_every_start() {
    let captured = Captured::new();
    let folder = Folder::new();
    let fake = FakeAnthropic::start(vec![Account::new("a")]).await.unwrap();
    let text = on_fake(&folder, &fake, &[Account::new("a")]);
    configure(&folder, &text);

    for _ in 0..2 {
        let running = start(paths(&folder), system_time()).await.unwrap();
        running.stop().await.unwrap();
    }
    let plain = Folder::new();
    configure(&plain, ANY_PORT);
    let running = start(paths(&plain), system_time()).await.unwrap();
    running.stop().await.unwrap();

    let lines = captured.lines(ANNOUNCED);
    assert_eq!(lines.len(), 2, "{}", captured.text());
    for line in lines {
        assert!(line.contains(" WARN "), "{line}");
        assert!(line.contains(&fake.base_url()), "{line}");
    }
    assert_eq!(captured.lines("tug serve is starting").len(), 3);
}

/// A stop lets a stream in flight run for two seconds and then cuts it before
/// it ends (no drain setting the stream is cut), and waits for the writes still
/// pending: the reading the stream's head stated, a batched record the store
/// writes about once a second, is on disk once the stop returns, and the folder
/// can be opened again at once.
#[tokio::test]
async fn a_stop_cuts_a_stream_after_two_seconds_and_waits_for_a_pending_write() {
    let folder = Folder::new();
    let a = Account::new("a");
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    let five_hour = Usage {
        utilization: 0.25,
        resets_at: 4_000_000_000,
    };
    let quota = Quota {
        five_hour: Some(five_hour),
        ..Quota::default()
    };
    fake.set_quota(&a.id, quota).unwrap();
    fake.script(Rule::next(Reply::StallStream));
    configure(&folder, &on_fake(&folder, &fake, &[a]));
    let running = start(paths(&folder), system_time()).await.unwrap();
    let mut stream = TcpStream::connect(running.proxy()).await.unwrap();
    stream.write_all(&message(running.proxy())).await.unwrap();
    let head = read_until(&mut stream, "message_start").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    let stopping = Instant::now();
    let both = async { tokio::join!(running.stop(), read_to_end(stream)) };
    let (stopped, (rest, ended)) = tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("the stop never cut the stream");

    stopped.unwrap();
    let cut_after = ended - stopping;
    assert!(
        (Duration::from_millis(1_900)..Duration::from_secs(5)).contains(&cut_after),
        "the stream ended {cut_after:?} after the stop began"
    );
    assert!(!rest.contains("message_stop"), "{rest}");
    let (snapshot, _store) = Store::open(&folder.state()).unwrap();
    let kept = snapshot
        .accounts
        .into_iter()
        .find(|account| account.id() == id(1))
        .unwrap()
        .restore(Default::default());
    let reading = kept
        .quota()
        .five_hour()
        .reading()
        .map(|seen| seen.value().value());
    assert_eq!(reading, Some(0.25));
}

/// A task that still holds an `Arc<Core>` after `Core::shutdown` times out
/// does not block closing the store: shutdown closes the bridge channel
/// directly and releases the state directory lock.
#[tokio::test]
async fn a_stop_closes_the_store_while_a_task_still_holds_the_core() {
    let folder = Folder::new();
    configure(&folder, ANY_PORT);
    let running = start(paths(&folder), system_time()).await.unwrap();
    let held = running.core.clone();

    tokio::time::timeout(Duration::from_secs(30), running.stop())
        .await
        .expect("the stop waited for the last holder of the core")
        .unwrap();

    Store::open(&folder.state()).unwrap();
    drop(held);
}

/// A port no program listens on now, for a test that needs to know the
/// proxy's port before the start.
async fn free_port() -> u16 {
    let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    probe.local_addr().unwrap().port()
}

/// The state folder made before the start, with `mode`, as a user who made
/// it by hand would leave it.
fn made_by_hand(state: &Path, mode: u32) {
    std::fs::create_dir_all(state).unwrap();
    std::fs::set_permissions(state, Permissions::from_mode(mode)).unwrap();
}

/// A stale socket file left by an unclean exit is removed once the state
/// directory lock is acquired, replaced by the live control API listener, and
/// removed again on clean shutdown.
#[tokio::test]
async fn a_stale_socket_file_is_replaced() {
    let folder = Folder::new();
    configure(&folder, ANY_PORT);
    made_by_hand(&folder.state(), 0o700);
    let socket = folder.state().join(tug_client::SOCKET_NAME);
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    let before = tug_client::Client::new(&socket).server().await.unwrap_err();
    assert!(
        matches!(before, tug_client::Error::NotRunning),
        "{before:?}"
    );

    let running = start(paths(&folder), system_time()).await.unwrap();

    assert_eq!(running.socket(), socket);
    let state = tug_client::Client::new(&socket).server().await.unwrap();
    assert_eq!(state.proxy.address, running.proxy());
    assert_eq!(
        Path::new(&state.proxy.authority_certificate),
        running.authority_certificate()
    );
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    running.stop().await.unwrap();
    assert!(!socket.exists());
}

/// Shutdown waits for control API connections (including half-sent requests)
/// to finish or hit their 2-second grace timeout before shutting down `Core`.
#[tokio::test]
async fn a_stop_waits_for_the_api_s_connections_to_end() {
    let folder = Folder::new();
    configure(&folder, ANY_PORT);
    let running = start(paths(&folder), system_time()).await.unwrap();
    let mut arriving = tokio::net::UnixStream::connect(running.socket())
        .await
        .unwrap();
    arriving
        .write_all(b"GET /v1/server HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::task::yield_now().await;

    let stopping = Instant::now();
    running.stop().await.unwrap();

    let took = stopping.elapsed();
    let mut rest = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_millis(100), arriving.read_to_end(&mut rest)).await;
    assert!(
        closed.is_ok(),
        "the API's connection was open when the stop returned"
    );
    assert!(took >= Duration::from_millis(1_900), "{took:?}");
}

/// A stop in a hurry, as a second signal makes it, does not give the
/// control API's connections their two seconds, nor the proxy's: a request
/// still arriving on the API and a stream in flight are left behind at
/// once, and the stop still waits for the core and closes the store.
#[tokio::test]
async fn a_hurried_stop_leaves_every_connection_at_once() {
    let folder = Folder::new();
    let a = Account::new("a");
    let fake = FakeAnthropic::start(vec![a.clone()]).await.unwrap();
    fake.script(Rule::next(Reply::StallStream));
    configure(&folder, &on_fake(&folder, &fake, &[a]));
    let running = start(paths(&folder), system_time()).await.unwrap();
    let mut stream = TcpStream::connect(running.proxy()).await.unwrap();
    stream.write_all(&message(running.proxy())).await.unwrap();
    read_until(&mut stream, "message_start").await;
    let mut arriving = tokio::net::UnixStream::connect(running.socket())
        .await
        .unwrap();
    arriving
        .write_all(b"GET /v1/server HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::task::yield_now().await;

    let stopping = Instant::now();
    running.hurry().now();
    running.stop().await.unwrap();

    let took = stopping.elapsed();
    assert!(took < Duration::from_millis(1_000), "{took:?}");
    drop(Store::open(&folder.state()).unwrap());
}

/// A state folder that other users can open fails the start at the step
/// that opens it, before anything is written there or listens: no lock, no
/// database and no certificate chain in it, no socket, and the port still
/// free. The one line is the command that closes the folder, and once it
/// is closed the same start succeeds on the same port. A folder the start
/// makes itself is closed to others, as the store makes it.
#[tokio::test]
async fn a_state_folder_others_can_open_fails_the_start_with_the_command_that_closes_it() {
    let folder = Folder::new();
    let port = free_port().await;
    configure(&folder, &format!("[proxy]\nport = {port}\n"));
    made_by_hand(&folder.state(), 0o755);

    let refused = start(paths(&folder), system_time()).await.unwrap_err();

    assert!(matches!(refused, Error::FolderOpen { .. }), "{refused:?}");
    let message = refused.to_string();
    assert!(!message.contains('\n'), "{message}");
    let command = format!("`chmod 700 {}`", folder.state().display());
    assert!(message.contains(&command), "{message}");
    let left: Vec<_> = std::fs::read_dir(folder.state())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    made_by_hand(&folder.state(), 0o700);
    let started = start(paths(&folder), system_time()).await.unwrap();
    assert_eq!(started.proxy().port(), port);
    started.stop().await.unwrap();

    let fresh = Folder::new();
    configure(&fresh, ANY_PORT);
    let started = start(paths(&fresh), system_time()).await.unwrap();
    let mode = std::fs::metadata(fresh.state())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    started.stop().await.unwrap();
}

/// A socket path longer than the system binds fails the start with a line
/// that says to set `TUG_STATE_DIR` to a shorter path, and leaves nothing
/// running: the port is free again and the folder's lock is let go.
#[tokio::test]
async fn a_socket_path_too_long_fails_the_start_and_says_to_move_the_state_folder() {
    let folder = Folder::new();
    let port = free_port().await;
    configure(&folder, &format!("[proxy]\nport = {port}\n"));
    let long = folder.path(&"s".repeat(120));
    let paths_at = |state_dir: PathBuf| Paths {
        state_dir,
        ..paths(&folder)
    };

    let refused = start(paths_at(long.clone()), system_time())
        .await
        .unwrap_err();

    assert!(
        matches!(refused, Error::Api(tug_api::Error::PathTooLong { .. })),
        "{refused:?}"
    );
    let message = refused.to_string();
    assert!(
        message.ends_with("; set TUG_STATE_DIR to a shorter path"),
        "{message}"
    );
    drop(Store::open(&long).unwrap());
    let started = start(paths(&folder), system_time()).await.unwrap();
    assert_eq!(started.proxy().port(), port);
    started.stop().await.unwrap();
}

/// Claude Code's config folder is the one `CLAUDE_CONFIG_DIR` names, else
/// `.claude` in `HOME`, an empty value counting as unset.
#[test]
fn claude_code_s_config_folder_is_its_variable_s_else_in_home() {
    let os = |value: &'static str| Some(OsStr::new(value));
    let found = |own, home| claude_config_dir(own, home).ok();
    assert_eq!(found(os("/c"), os("/h")), Some(PathBuf::from("/c")));
    assert_eq!(found(os(""), os("/h")), Some(PathBuf::from("/h/.claude")));
    assert_eq!(found(None, os("/h")), Some(PathBuf::from("/h/.claude")));
    let missing = claude_config_dir(None, os("")).unwrap_err();
    assert!(matches!(missing, Error::NoClaudeConfigDir), "{missing:?}");
}

/// Idle memory reclaim stays quiet at startup, resets when traffic returns
/// before the quiet window elapses, runs once after a full quiet window
/// without ticking again during extended idle, and stops cleanly on
/// cancellation.
#[tokio::test(start_paused = true)]
async fn idle_reclaim_debounces_bursts_and_stops_cleanly() {
    let (busy_tx, busy_rx) = tokio::sync::watch::channel(false);
    let tracker = TaskTracker::new();
    let stop = CancellationToken::new();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ran = Arc::new(tokio::sync::Notify::new());
    let reclaim: Reclaim = Arc::new({
        let calls = Arc::clone(&calls);
        let ran = Arc::clone(&ran);
        move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ran.notify_one();
        }
    });
    tracker.spawn(reclaim_when_idle(
        busy_rx,
        IDLE_RECLAIM_DELAY,
        stop.clone(),
        reclaim,
    ));

    // Idle startup triggers 0 reclaims, even after extended quiet.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Becoming busy then idle for 1s then busy again resets the debounce.
    busy_tx.send_replace(true);
    tokio::task::yield_now().await;
    busy_tx.send_replace(false);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    busy_tx.send_replace(true);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Staying idle for `IDLE_RECLAIM_DELAY` triggers exactly 1 reclaim.
    busy_tx.send_replace(false);
    tokio::task::yield_now().await;
    tokio::time::advance(IDLE_RECLAIM_DELAY - Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    let notified = ran.notified();
    tokio::pin!(notified);
    tokio::time::advance(Duration::from_millis(1)).await;
    notified.await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Staying idle another 60s triggers 0 more reclaims.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Cancelling on shutdown stops cleanly with 0 leaked tasks.
    stop.cancel();
    tracker.close();
    tracker.wait().await;
    assert_eq!(tracker.len(), 0);
    drop(busy_tx);
}

#[test]
fn bind_host_from_env_parses_ip_and_refuses_garbage() {
    assert_eq!(bind_host_from_env(None).unwrap(), None);
    assert_eq!(bind_host_from_env(Some(OsStr::new(""))).unwrap(), None);
    assert_eq!(
        bind_host_from_env(Some(OsStr::new("0.0.0.0"))).unwrap(),
        Some("0.0.0.0".parse().unwrap())
    );
    assert_eq!(
        bind_host_from_env(Some(OsStr::new("::"))).unwrap(),
        Some("::".parse().unwrap())
    );
    assert!(matches!(
        bind_host_from_env(Some(OsStr::new("not-an-ip"))),
        Err(Error::BindHost)
    ));
}

#[tokio::test]
async fn stop_with_drain_timeout_enters_drain_mode_and_finishes_cleanly() {
    let folder = Folder::new();
    configure(&folder, "[proxy]\nport = 0\ndrain_timeout_seconds = 5\n");
    let running = start(paths(&folder), system_time()).await.unwrap();
    assert_eq!(running.core().drain_timeout(), Some(Duration::from_secs(5)));
    let core = Arc::clone(running.core());
    running.stop().await.unwrap();
    assert!(core.drain_status().draining);
}
