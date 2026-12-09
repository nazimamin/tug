//! `tug serve` as a process: the built program, started with an environment
//! built from nothing that points every path into a temporary folder, read
//! through its log on standard error and its control API, and stopped with
//! signals. Nothing here reads the owner's config, state or `~/.claude`,
//! and nothing listens anywhere but on `127.0.0.1` at a port the system
//! chooses.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nix::sys::signal::Signal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tug_testkit::{Account, FakeAnthropic, Reply, Rule};

use program::{Folder, PATIENCE, Served, TUG, on_fake, open_stream, session};

/// A first signal of each of the three stops the server, which exits with
/// code 0. The paths came from the environment: the chain and the control
/// API's socket are in the state folder `TUG_STATE_DIR` names, the API
/// answers there while the server runs, and the stop removes the socket.
#[tokio::test]
async fn each_of_the_three_signals_stops_the_server_with_code_0() {
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        let folder = Folder::new();
        folder.configure("[proxy]\nport = 0\n");
        let (mut served, listening) = Served::start(&folder).await;
        assert_eq!(listening.socket, folder.state().join("tug.sock"));
        let state = tug_client::Client::new(&listening.socket)
            .server()
            .await
            .unwrap();
        assert_eq!(state.proxy.address, listening.proxy);

        served.signal(signal);
        served.line_with("stopping").await;
        let (status, log) = served.exit().await;

        assert_eq!(status.code(), Some(0), "{signal}:\n{log}");
        assert!(log.contains(&format!("signal=\"{signal}\"")), "{log}");
        assert!(folder.state().join("ca").join("ca.pem").is_file());
        assert!(!listening.socket.exists(), "{log}");
    }
}

/// How long a stop lets a stream in flight finish before it cuts it:
/// `GRACE` in `src/serve.rs`.
const GRACE: Duration = Duration::from_secs(2);
/// How many rounds [`a_second_signal_cuts_a_stream_at_once`] runs at most
/// to get one whose second signal the server heard early in the grace.
const ROUNDS: usize = 5;

/// When the log line `line` was written, by the server's clock, in
/// microseconds since the start of its day: the time of the RFC 3339 stamp
/// that starts the line, `2026-11-28T14:33:35.368115Z`.
fn stamp(line: &str) -> i64 {
    let stamp = line.split_whitespace().next().unwrap_or_default();
    let time = stamp
        .split_once('T')
        .and_then(|(_, time)| time.strip_suffix('Z'))
        .unwrap_or_else(|| panic!("no time stamp: {line}"));
    let (whole, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let parts: Vec<i64> = whole.split(':').map(|part| part.parse().unwrap()).collect();
    let [hours, minutes, seconds] = parts[..] else {
        panic!("no time stamp: {line}");
    };
    let micros: i64 = format!("{fraction:0<6}")[..6].parse().unwrap();
    ((hours * 60 + minutes) * 60 + seconds) * 1_000_000 + micros
}

/// The microseconds from the line stamped `from` to the one stamped `to`,
/// which may be on the next day.
fn between(from: i64, to: i64) -> i64 {
    const DAY: i64 = 24 * 60 * 60 * 1_000_000;
    (to - from).rem_euclid(DAY)
}

/// While a stop waits up to two seconds for a stream in flight, a second signal
/// cuts it at once, and with no token refresh under way the stop then ends,
/// with code 0. Tug cuts and still waits for the core.
///
/// "At once" is held on the server's own clock, the stamps of its log, and
/// not on the test's: a cut that waits for the grace is stamped at least
/// two seconds after the line that says the stop began, since the grace
/// starts after that line. Here the cut is stamped after the second
/// signal's line and before the grace could end. The time the test takes
/// to read a line and send a signal through the keeper is no part of the
/// claim. A
/// round whose second signal the server heard more than one second into
/// the grace cannot tell the second signal's cut from the grace's, and is
/// run again, up to [`ROUNDS`] in all; what remains is a bound of one
/// second on two steps of the server's own stop that follow each other.
#[tokio::test]
async fn a_second_signal_cuts_a_stream_at_once() {
    let mut late = Vec::new();
    for round in 1..=ROUNDS {
        match a_second_signal_in_a_round().await {
            Heard::Early => return,
            Heard::Late(after) => late.push(format!("round {round}: {after:?}")),
        }
    }
    panic!(
        "the server heard the second signal more than {:?} into the grace in each round, so no \
         round could tell its cut from the grace's:\n{}",
        GRACE / 2,
        late.join("\n")
    );
}

/// When the server heard the second signal of a round, after the line that
/// says the stop began.
enum Heard {
    /// Within the first half of the grace: the round held the claim.
    Early,
    /// Later: the round says nothing about the second signal.
    Late(Duration),
}

/// One round of [`a_second_signal_cuts_a_stream_at_once`].
async fn a_second_signal_in_a_round() -> Heard {
    let folder = Folder::new();
    let fake = FakeAnthropic::start(vec![Account::new("a")]).await.unwrap();
    fake.script(Rule::next(Reply::StallStream));
    folder.configure(&on_fake(&folder, &fake, ""));
    let (mut served, listening) = Served::start(&folder).await;
    let _stream = open_stream(listening.proxy, &session(1), "claude-opus-5").await;

    served.signal(Signal::SIGTERM);
    let stopping = served.line_with("stopping").await;
    served.signal(Signal::SIGINT);
    let (status, log) = served.exit().await;

    assert_eq!(status.code(), Some(0), "{log}");
    cut_by_the_second_signal(&stopping, &log)
}

/// Checks in `log` that the cut came after the second signal and before
/// the grace that began with the line `stopping` could end, when the
/// server heard the second signal early enough for that to tell: gives
/// [`Heard::Early`] then, and [`Heard::Late`] when it heard it too late.
fn cut_by_the_second_signal(stopping: &str, log: &str) -> Heard {
    let lines: Vec<&str> = log.lines().collect();
    let at = |needle: &str| {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line with `{needle}`:\n{log}"))
    };
    let second = at("a second signal: every connection is cut");
    let cut = at("the connections still open are cut");
    let began = stamp(stopping);
    let heard = between(began, stamp(lines[second]));
    let grace = i64::try_from(GRACE.as_micros()).unwrap();
    if heard >= grace / 2 {
        return Heard::Late(Duration::from_micros(u64::try_from(heard).unwrap()));
    }
    assert!(
        second < cut,
        "the cut came before the second signal:\n{log}"
    );
    let cut_after = between(began, stamp(lines[cut]));
    assert!(
        cut_after < grace,
        "the cut came {cut_after} µs after the stop began, when the grace ended:\n{log}"
    );
    Heard::Early
}

/// A token endpoint that takes each refresh, counts it, and answers it
/// `pause` later with rotated tokens: a provider whose answer is slow. The
/// old refresh token is spent once the endpoint has the request.
async fn slow_token_endpoint(pause: Duration) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let got = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&got);
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let counted = Arc::clone(&counted);
            tokio::spawn(async move {
                read_request(&mut tcp).await;
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(pause).await;
                let body = format!(
                    r#"{{"access_token":"{ROTATED_ACCESS}","refresh_token":"{ROTATED_REFRESH}","token_type":"Bearer","expires_in":28800}}"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                drop(tcp.write_all(reply.as_bytes()).await);
            });
        }
    });
    (address, got)
}

/// Reads one request's head and its body, as `content-length` gives it.
async fn read_request(tcp: &mut TcpStream) {
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&read).to_ascii_lowercase();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if read.len() >= end + 4 + length {
                return;
            }
        }
        match tcp.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(count) => read.extend_from_slice(&buffer[..count]),
        }
    }
}

const OLD_REFRESH: &str = "made-up-old-refresh";
const ROTATED_ACCESS: &str = "made-up-rotated-access";
const ROTATED_REFRESH: &str = "made-up-rotated-refresh";

/// A config whose one account's token has a minute left, so that the first
/// request renews it at `endpoint`, with an upstream where nothing listens.
async fn expiring(folder: &Folder, endpoint: SocketAddr) -> String {
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = closed.local_addr().unwrap();
    drop(closed);
    let soon = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 60_000;
    let seed = serde_json::json!({
        "version": 1,
        "accounts": [{
            "id": 1,
            "name": "a",
            "access_token": "made-up-old-access",
            "refresh_token": OLD_REFRESH,
            "expires_at": u64::try_from(soon).unwrap(),
        }],
    });
    let file = folder.path("seed.json");
    std::fs::write(&file, seed.to_string()).unwrap();
    format!(
        "testing = true\n\n[proxy]\nport = 0\n\n[test]\nupstream = \"http://{upstream}\"\n\
         allow_loopback = true\ntoken_endpoint = \"http://{endpoint}/v1/oauth/token\"\n\
         seed = \"{}\"\n",
        file.display()
    )
}

/// Starts `tug serve` on `folder`, sends one request so that its account's
/// token is renewed, and returns once the endpoint has the refresh, with
/// the request's connection, which is kept open.
async fn refresh_under_way(folder: &Folder, got: &AtomicUsize) -> (Served, TcpStream) {
    let (served, listening) = Served::start(folder).await;
    let body = r#"{"model":"claude-opus-5","max_tokens":16,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let request = format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nhost: {}\r\ncontent-type: \
         application/json\r\ncontent-length: {}\r\n\r\n{body}",
        listening.proxy,
        body.len()
    );
    let mut stream = TcpStream::connect(listening.proxy).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while got.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "the refresh never reached the endpoint"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (served, stream)
}

/// What the credentials file holds of the account's refresh token: the
/// rotated one, the spent one, or neither.
fn kept_refresh(folder: &Folder) -> (bool, bool) {
    let file = std::fs::read_to_string(folder.state().join("credentials.json")).unwrap();
    (file.contains(ROTATED_REFRESH), file.contains(OLD_REFRESH))
}

/// A refresh has reached the token endpoint, which answers eleven seconds later
/// with a rotated refresh token, the only copy of it. A second stop signal cuts
/// every connection at once, says what the stop still waits for, and the stop
/// waits for that answer and its write: the rotated token is on file at exit
/// and the spent one is gone. Eleven seconds is longer than the ten the stop
/// gave the core before; one attempt may take thirty.
#[tokio::test]
async fn a_second_signal_still_waits_for_a_refresh_that_has_gone_out() {
    let pause = Duration::from_secs(11);
    let (endpoint, got) = slow_token_endpoint(pause).await;
    let folder = Folder::new();
    folder.configure(&expiring(&folder, endpoint).await);
    let (mut served, _stream) = refresh_under_way(&folder, &got).await;
    let asked = Instant::now();

    served.signal(Signal::SIGTERM);
    served.line_with("stopping").await;
    served.signal(Signal::SIGTERM);
    let said = served.line_with("a second signal").await;
    let (status, log) = served.exit_within(pause + PATIENCE).await;

    assert_eq!(status.code(), Some(0), "{log}");
    assert!(said.contains("a third signal exits now"), "{said}");
    // `asked` starts up to one 10 ms poll tick after `slow_token_endpoint`
    // begins sleeping `pause`, so allow a small margin while staying well
    // past the previous 10-second limit.
    assert!(
        asked.elapsed() >= pause - Duration::from_millis(100),
        "{:?}:\n{log}",
        asked.elapsed()
    );
    assert_eq!(kept_refresh(&folder), (true, false), "{log}");
    assert_eq!(got.load(Ordering::SeqCst), 1);
}

/// A third signal ends the stop at once, with code 0, while a refresh is
/// still at the token endpoint. "At once" is held by the two waits the exit
/// skips: the endpoint's answer, which comes ten minutes after the refresh,
/// so the spent token is still on file at the exit; and the 35 seconds the
/// stop gives the core (`CORE_LIMIT` in `src/serve.rs`), where the exit
/// comes within the 15 seconds of [`PATIENCE`]. No time is taken from the
/// first signal: the signals and the log lines between them take as long as
/// a loaded machine makes them.
#[tokio::test]
async fn a_third_signal_exits_at_once() {
    let (endpoint, got) = slow_token_endpoint(Duration::from_secs(600)).await;
    let folder = Folder::new();
    folder.configure(&expiring(&folder, endpoint).await);
    let (mut served, _stream) = refresh_under_way(&folder, &got).await;

    served.signal(Signal::SIGTERM);
    served.line_with("stopping").await;
    served.signal(Signal::SIGTERM);
    served.line_with("a second signal").await;
    served.signal(Signal::SIGINT);
    let (status, log) = served.exit_within(PATIENCE).await;

    assert_eq!(status.code(), Some(0), "{log}");
    assert!(log.contains("a third signal: exiting at once"), "{log}");
    assert_eq!(kept_refresh(&folder), (false, true), "{log}");
    assert_eq!(got.load(Ordering::SeqCst), 1);
}

/// A start that fails prints one line on standard error that says which
/// step failed, and exits with code 1; wrong usage exits with code 2.
#[tokio::test]
async fn a_start_that_fails_says_why_in_one_line_and_exits_with_code_1() {
    let folder = Folder::new();
    folder.configure("[pool]\nhold_seconds = -1\n");

    let output = folder.serve().output().await.unwrap();

    assert_eq!(output.status.code(), Some(1));
    let printed = String::from_utf8(output.stderr).unwrap();
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 1, "{printed}");
    assert!(
        lines[0].starts_with("tug serve: the config file cannot be used:"),
        "{printed}"
    );
    assert!(lines[0].contains("pool.hold_seconds"), "{printed}");
    assert!(!folder.state().exists());

    let wrong = folder.serve().arg("extra").output().await.unwrap();
    assert_eq!(wrong.status.code(), Some(2));
}

/// A state folder that other users can open, made by hand before the first
/// start, fails the start before anything is written in it, with one line
/// that holds the command that closes it. With the log off, that line is
/// all the program prints.
#[tokio::test]
async fn a_state_folder_others_can_open_is_one_line_with_the_command_that_closes_it() {
    let folder = Folder::new();
    folder.configure("[proxy]\nport = 0\n");
    std::fs::create_dir(folder.state()).unwrap();
    std::fs::set_permissions(folder.state(), std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = folder.serve().env("TUG_LOG", "off").output().await.unwrap();

    assert_eq!(output.status.code(), Some(1));
    let printed = String::from_utf8(output.stderr).unwrap();
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 1, "{printed}");
    assert!(
        lines[0].starts_with("tug serve: other users can open the state folder"),
        "{printed}"
    );
    let command = format!("run `chmod 700 {}`", folder.state().display());
    assert!(lines[0].contains(&command), "{printed}");
    let left = std::fs::read_dir(folder.state()).unwrap().count();
    assert_eq!(left, 0, "the start wrote in the folder before refusing it");
}

/// Started with a soft limit of 256 open files, which is what macOS gives a
/// process, `tug serve` raises it towards the hard limit before it starts, and
/// says so in one line with the old and the new value. Node raises its own at
/// start.
#[tokio::test]
async fn the_limit_of_open_files_is_raised_at_start() {
    let folder = Folder::new();
    folder.configure("[proxy]\nport = 0\n");
    let mut command = folder.command("/bin/sh");
    command
        .arg("-c")
        .arg("ulimit -S -n 256 && exec \"$0\" serve")
        .arg(TUG);
    let (served, _) = Served::spawn(command).await;
    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;

    assert_eq!(status.code(), Some(0), "{log}");
    let line = log
        .lines()
        .find(|line| line.contains("the limit of open files"))
        .unwrap_or_else(|| panic!("no line about the limit:\n{log}"));
    let value = |name: &str| -> u64 {
        line.split_whitespace()
            .find_map(|field| field.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {line}"))
            .parse()
            .unwrap()
    };
    assert_eq!(value("before="), 256, "{line}");
    assert!(value("after=") > 256, "{line}");
}

/// Running `tug serve` while another `tug serve` already holds the same state
/// folder stops the previous instance with `SIGTERM`, waits for it to flush
/// and release its lock and proxy port, and starts the new server on the same
/// port.
#[tokio::test]
async fn a_second_serve_stops_the_previous_instance_and_restarts_on_the_same_port() {
    let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let folder = Folder::new();
    folder.configure(&format!("[proxy]\nport = {port}\n"));
    let (first, first_listening) = Served::start(&folder).await;
    assert_eq!(first_listening.proxy.port(), port);
    let client = tug_client::Client::new(&first_listening.socket);
    let first_state = client.server().await.unwrap();

    let (second, second_listening) = Served::start(&folder).await;
    let (first_status, first_log) = first.exit().await;
    assert_eq!(first_status.code(), Some(0), "{first_log}");
    assert!(first_log.contains("signal=\"SIGTERM\""), "{first_log}");

    assert_eq!(second_listening.proxy, first_listening.proxy);
    assert_eq!(second_listening.socket, first_listening.socket);
    let second_state = client.server().await.unwrap();
    assert_ne!(second_state.pid, first_state.pid);
    assert_ne!(second_state.run, first_state.run);

    second.signal(Signal::SIGTERM);
    let (second_status, second_log) = second.exit().await;
    assert_eq!(second_status.code(), Some(0), "{second_log}");
}

/// A second `tug serve` whose config file fails validation stops before
/// touching the lock or signalling the healthy server already running.
#[tokio::test]
async fn a_second_serve_with_a_bad_config_fails_without_stopping_the_running_server() {
    let folder = Folder::new();
    folder.configure("[proxy]\nport = 0\n");
    let (first, listening) = Served::start(&folder).await;
    let client = tug_client::Client::new(&listening.socket);
    let before = client.server().await.unwrap();

    folder.configure("[pool]\nhold_seconds = -1\n");
    let output = folder.serve().output().await.unwrap();
    assert_eq!(output.status.code(), Some(1));
    let printed = String::from_utf8(output.stderr).unwrap();
    assert!(
        printed.contains("tug serve: the config file cannot be used:"),
        "{printed}"
    );

    let after = client.server().await.unwrap();
    assert_eq!(after.pid, before.pid);
    assert_eq!(after.run, before.run);

    first.signal(Signal::SIGTERM);
    let (status, log) = first.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");
}

/// When the previous `tug serve` has a stream open, the new `tug serve` sends
/// one `SIGTERM` and waits for its graceful drain (`GRACE`) and store close
/// instead of cutting in ahead of it.
#[tokio::test]
async fn a_second_serve_waits_for_the_previous_instance_to_drain_an_open_stream() {
    let folder = Folder::new();
    let fake = FakeAnthropic::start(vec![Account::new("a")]).await.unwrap();
    fake.script(Rule::next(Reply::StallStream));
    folder.configure(&on_fake(&folder, &fake, ""));
    let (first, first_listening) = Served::start(&folder).await;
    let client = tug_client::Client::new(&first_listening.socket);
    let first_state = client.server().await.unwrap();
    let _stream = open_stream(first_listening.proxy, &session(1), "claude-opus-5").await;

    let (second, second_listening) = Served::start(&folder).await;
    let (first_status, first_log) = first.exit().await;
    assert_eq!(first_status.code(), Some(0), "{first_log}");
    assert!(
        first_log.contains("the connections still open are cut"),
        "{first_log}"
    );

    let second_state = tug_client::Client::new(&second_listening.socket)
        .server()
        .await
        .unwrap();
    assert_ne!(second_state.pid, first_state.pid);

    second.signal(Signal::SIGTERM);
    let (second_status, second_log) = second.exit().await;
    assert_eq!(second_status.code(), Some(0), "{second_log}");
}
