//! The socket: owner-only, in a folder that keeps other users out, and
//! gone once a stop has let the replies in hand finish.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_api::Error;
use tug_client::{Client, SOCKET_NAME};
use tug_protocol::{Provider, SOCKET_PATH_MAX};
use tug_testkit::clock_held;

use crate::bench::{PATIENCE, STEP, Setup, facts, new_account};

#[tokio::test]
async fn the_socket_is_its_owners_alone() {
    let bench = Setup::new().start().await;
    let mode = std::fs::metadata(&bench.socket)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Starts the API of `bench`'s core again, at `socket`, with `facts` for
/// the folder `folder`.
async fn start_at(bench: &crate::bench::Bench, socket: &Path) -> Result<(), Error> {
    tug_api::start(
        bench.core.clone(),
        facts(&bench.folder),
        socket,
        TaskTracker::new(),
        CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn a_folder_other_users_can_open_is_refused() {
    let bench = Setup::new().start().await;
    let open = bench.folder.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = open.join(SOCKET_NAME);
    let error = start_at(&bench, &socket).await.unwrap_err();
    assert!(
        matches!(&error, Error::FolderOpen { path, mode: 0o755 } if *path == open),
        "{error:?}"
    );
    assert!(!socket.exists());

    // A missing folder, and a file where the folder should be.
    let missing = bench.folder.join("missing").join(SOCKET_NAME);
    let error = start_at(&bench, &missing).await.unwrap_err();
    assert!(matches!(error, Error::Folder { .. }), "{error:?}");
    let file = bench.folder.join("file");
    std::fs::write(&file, "").unwrap();
    let error = start_at(&bench, &file.join(SOCKET_NAME)).await.unwrap_err();
    assert!(matches!(error, Error::Folder { .. }), "{error:?}");
}

#[tokio::test]
async fn a_socket_path_over_the_systems_limit_is_refused() {
    let bench = Setup::new().start().await;
    let length = bench.folder.as_os_str().len();
    let max = SOCKET_PATH_MAX;
    // A path of `max` bytes binds, and one of `max + 1` does not.
    let fits = bench.folder.join("s".repeat(max - length - 1));
    assert_eq!(fits.as_os_str().len(), max);
    start_at(&bench, &fits).await.unwrap();
    let over = bench.folder.join("o".repeat(max - length));
    let error = start_at(&bench, &over).await.unwrap_err();
    assert!(
        matches!(&error, Error::PathTooLong { path, max: limit } if *path == over && *limit == max),
        "{error:?}"
    );
    assert!(!over.exists());
    // A client of that path is refused before it connects, in the same
    // words.
    let refused = Client::new(&over).server().await.unwrap_err();
    assert_eq!(refused.to_string(), error.to_string());
}

#[tokio::test]
async fn a_file_already_at_the_path_is_refused_and_left_alone() {
    let bench = Setup::new().start().await;
    let error = start_at(&bench, &bench.socket).await.unwrap_err();
    assert!(
        matches!(&error, Error::Bind { path, source } if *path == bench.socket
            && source.kind() == std::io::ErrorKind::AddrInUse),
        "{error:?}"
    );
    // The first server still answers on it.
    assert!(bench.client.server().await.is_ok());
}

#[tokio::test]
async fn a_certificate_path_that_is_not_utf8_is_refused() {
    let bench = Setup::new().start().await;
    let mut facts = facts(&bench.folder);
    facts.authority_certificate = PathBuf::from(OsStr::from_bytes(b"/state/ca/\xffca.pem"));
    let socket = bench.folder.join("other.sock");
    let error = tug_api::start(
        bench.core.clone(),
        facts,
        &socket,
        TaskTracker::new(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::CertificatePath { .. }), "{error:?}");
    assert!(!socket.exists());
}

#[tokio::test]
async fn a_stop_closes_the_listener_and_an_idle_connection_and_removes_the_socket() {
    let bench = Setup::new().start().await;
    // A connection that has sent nothing yet.
    let mut idle = UnixStream::connect(&bench.socket).await.unwrap();
    bench.client.server().await.unwrap();

    // Every task ends at once, well inside the two seconds a reply in hand
    // would be given.
    let stopped = Instant::now();
    bench.stop().await;
    assert!(
        stopped.elapsed() < Duration::from_secs(1),
        "{:?}",
        stopped.elapsed()
    );
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_millis(100), idle.read_to_end(&mut rest))
        .await
        .expect("the idle connection stayed open")
        .unwrap();
    assert!(rest.is_empty());
    assert!(!bench.socket.exists());
    assert!(matches!(
        bench.client.server().await,
        Err(tug_client::Error::NotRunning)
    ));
}

#[tokio::test]
async fn a_stop_lets_the_reply_in_hand_finish() {
    let bench = Setup::new().start().await;
    bench.disk.hold();
    let client = Client::new(&bench.socket);
    let adding = tokio::spawn(async move {
        client
            .add_account(&new_account("work", "access-1", "refresh-1"))
            .await
    });
    // The request is in hand: its credential waits at the store.
    tokio::time::timeout(PATIENCE, bench.disk.arrived.notified())
        .await
        .unwrap();

    bench.stop.cancel();
    bench.tasks.close();
    // The listener is gone at once, while the reply in hand waits.
    let gone = Instant::now();
    while bench.socket.exists() {
        assert!(gone.elapsed() < PATIENCE, "the socket file stayed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!adding.is_finished());

    bench.disk.release();
    let added = tokio::time::timeout(PATIENCE, adding)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        (added.name.as_str(), added.provider),
        ("work", Provider::Anthropic)
    );
    tokio::time::timeout(PATIENCE, bench.tasks.wait())
        .await
        .expect("an API task outlived the stop");
}

#[tokio::test]
async fn a_reply_in_hand_is_dropped_two_seconds_after_a_stop_and_the_change_is_still_made() {
    let bench = Setup::new().start().await;
    bench.disk.hold();
    let client = Client::new(&bench.socket);
    let adding = tokio::spawn(async move {
        client
            .add_account(&new_account("work", "access-1", "refresh-1"))
            .await
    });
    tokio::time::timeout(PATIENCE, bench.disk.arrived.notified())
        .await
        .unwrap();

    let stopped = Instant::now();
    bench.stop.cancel();
    bench.tasks.close();
    tokio::time::timeout(PATIENCE, bench.tasks.wait())
        .await
        .expect("an API task outlived the stop");
    let waited = stopped.elapsed();
    assert!(waited >= Duration::from_millis(1_900), "{waited:?}");
    assert!(waited < Duration::from_secs(4), "{waited:?}");
    let answer = tokio::time::timeout(PATIENCE, adding)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(answer, Err(tug_client::Error::NoAnswer)),
        "{answer:?}"
    );

    // The core's queue finishes the job it has: once the store answers,
    // the account is there.
    bench.disk.release();
    let deadline = Instant::now();
    while bench.core.accounts().0.is_empty() {
        assert!(deadline.elapsed() < PATIENCE, "the account was not added");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_sends_no_request_closes_after_30_seconds() {
    // The clock is paused, and moves on to the next timer whenever every
    // task waits, also while bytes are on their way. It is held until the
    // API has taken the connection, which starts its wait, and the wait
    // ends when the API's task for the connection does, which no socket
    // delays.
    let bench = Setup::new().start().await;
    let before = bench.tasks.len();
    let opened = tokio::time::Instant::now();
    let mut silent = clock_held(async {
        let silent = UnixStream::connect(&bench.socket).await.unwrap();
        bench.tasks_rise_above(before).await;
        silent
    })
    .await;
    bench.tasks_fall_to(before).await;
    let waited = opened.elapsed();
    let limit = Duration::from_secs(30);
    assert!((limit..=limit + STEP).contains(&waited), "{waited:?}");
    let mut rest = Vec::new();
    clock_held(silent.read_to_end(&mut rest)).await.unwrap();
    assert!(rest.is_empty());
}

/// Connects and sends the head of a launch whose body declares `length`
/// bytes, then reads the refusal up to the server's end of the stream.
/// The socket is left open for the client's side.
async fn refused_head(socket: &Path, length: usize) -> (UnixStream, Vec<u8>) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    let head = format!(
        "POST /v1/launches HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
         content-type: application/json\r\ncontent-length: {length}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    (stream, reply)
}

#[tokio::test]
async fn a_client_still_sending_a_refused_body_reads_the_refusal_and_can_finish() {
    // The server answers a body over 64 KiB before it reads it, ends its
    // side of the stream, and takes what the client still sends: Linux
    // resets a socket closed with bytes unread, and the client would then
    // lose the refusal.
    let bench = Setup::new().start().await;
    let (mut stream, reply) = refused_head(&bench.socket, 900 * 1024).await;
    let text = String::from_utf8(reply).unwrap();
    assert!(text.starts_with("HTTP/1.1 400 "), "{text}");
    assert!(
        text.ends_with("\"detail\":\"the body is over 64 KiB\"}"),
        "{text}"
    );
    let body = vec![b' '; 900 * 1024];
    tokio::time::timeout(PATIENCE, stream.write_all(&body))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_body_far_past_the_drain_bound_is_cut_off() {
    // After 1 MiB the server stops taking the body and closes.
    let bench = Setup::new().start().await;
    let (mut stream, reply) = refused_head(&bench.socket, 4 * 1024 * 1024).await;
    assert!(reply.starts_with(b"HTTP/1.1 400 "));
    let body = vec![b' '; 4 * 1024 * 1024];
    let sent = tokio::time::timeout(PATIENCE, stream.write_all(&body))
        .await
        .unwrap();
    assert!(sent.is_err(), "the whole body was taken");
}

#[tokio::test(start_paused = true)]
async fn a_client_that_neither_sends_nor_closes_after_a_reply_is_closed_after_a_second() {
    // The clock is paused, and moves on to the next timer whenever every
    // task waits, also while bytes are on their way. It is held while the
    // refusal is sent and read, so the API's wait after its reply starts
    // as the test reads the end of it, and the wait ends when the API's
    // task for the connection does, which no socket delays.
    let bench = Setup::new().start().await;
    let before = bench.tasks.len();
    let (mut stream, replied) = clock_held(async {
        let (stream, _) = refused_head(&bench.socket, 70 * 1024).await;
        (stream, tokio::time::Instant::now())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(bench.tasks.len() > before, "closed before a second");
    clock_held(stream.write_all(b" ")).await.unwrap();
    bench.tasks_fall_to(before).await;
    let kept = replied.elapsed();
    let limit = Duration::from_secs(1);
    assert!((limit..=limit + STEP).contains(&kept), "{kept:?}");
    let late = clock_held(stream.write_all(&[b' '; 64])).await;
    assert!(late.is_err(), "the server took more after it closed");
}
