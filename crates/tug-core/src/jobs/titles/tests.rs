//! Tests of the session title job on Tokio's paused clock using a temporary
//! config folder laid out under `projects/<slug>/` with session transcripts
//! and rename sidecars. No test reads the user's home directory.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use tokio::sync::broadcast;

use crate::event::{Event, Stamped};
use crate::launch::{Launch, LaunchId};
use crate::testing::{Bench, SECOND, START, Setup, ask, bench, fresh, session, settle};

const SLUG: &str = "-Volumes-Code-district";
const NO_TITLES: &str = "[proxy.session_titles]\nenabled = false\n";

/// A session ID in Claude Code's form.
fn uuid(number: u32) -> String {
    format!("7fc09547-5aee-43e7-ac7d-{number:012}")
}

fn record(kind: &str, key: &str, value: &str) -> String {
    format!("{}\n", json!({ "type": kind, key: value }))
}

fn custom(value: &str) -> String {
    record("custom-title", "customTitle", value)
}

fn ai(value: &str) -> String {
    record("ai-title", "aiTitle", value)
}

/// A transcript line of about `n` bytes that holds no title.
fn noise(n: usize) -> String {
    format!(
        "{}\n",
        json!({ "type": "user", "message": { "content": "x".repeat(n) } })
    )
}

fn sidecar_text(title: &str) -> String {
    json!({ "customTitle": title }).to_string()
}

/// Writes `session`'s rename sidecar under `config/projects/<slug>`.
fn write_sidecar(config: &Path, slug: &str, session: &str, text: &str) {
    let folder = config.join("projects").join(slug).join(session);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("custom-title.json"), text).unwrap();
}

/// Writes `session`'s transcript under `config/projects/<slug>`.
fn write_transcript(config: &Path, slug: &str, session: &str, text: &str) {
    let folder = config.join("projects").join(slug);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(format!("{session}.jsonl")), text).unwrap();
}

/// `id`'s title as the core keeps it.
fn title(bench: &Bench, id: &str) -> Option<String> {
    bench
        .core
        .with(|state, _, _| state.sessions.title(&session(id)))
}

/// When the title job last read `id`'s files.
fn read_at(bench: &Bench, id: &str) -> Option<crate::Time> {
    bench
        .core
        .with(|state, _, _| state.sessions.title_read_at(&session(id)))
}

/// Whether the title job has read `id`'s files.
fn read(bench: &Bench, id: &str) -> bool {
    bench
        .core
        .with(|state, _, _| state.sessions.title_read_at(&session(id)).is_some())
}

/// The sessions a `SessionTitled` named so far.
fn titled(events: &mut broadcast::Receiver<Arc<Stamped>>) -> Vec<String> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|stamped| {
            if let Event::SessionTitled { session } = &stamped.event {
                Some(session.to_string())
            } else {
                None
            }
        })
        .collect()
}

/// Opens a request of session `id` and ends it.
fn seen(bench: &Bench, id: &str) {
    drop(bench.open(ask(Some(id))));
}

/// Rename sidecars take precedence over transcript titles, corrupt sidecars
/// fall through to the transcript, only the 64 KiB transcript tail is scanned
/// safely across partial leading lines, and non-UUID session IDs never touch
/// the filesystem. Each session is scanned immediately on its first request
/// and emits `SessionTitled`.
#[tokio::test(start_paused = true)]
async fn a_title_comes_from_the_sidecar_before_the_transcript_and_only_for_a_uuid() {
    let bench = bench("", vec![fresh(1)]);
    let config = bench.folder().to_owned();
    let (renamed, corrupt, typed, far, cut) = (uuid(1), uuid(2), uuid(3), uuid(4), uuid(5));
    write_sidecar(&config, SLUG, &renamed, &sidecar_text("renamed"));
    write_transcript(
        &config,
        SLUG,
        &renamed,
        &(custom("older") + &ai("generated")),
    );
    write_sidecar(&config, SLUG, &corrupt, "{not json");
    write_transcript(&config, SLUG, &corrupt, &ai("generated"));
    write_transcript(
        &config,
        SLUG,
        &typed,
        &(ai("generated") + &custom("typed by hand")),
    );
    write_transcript(&config, SLUG, &far, &(ai("long ago") + &noise(70_000)));
    write_transcript(&config, SLUG, &cut, &(noise(70_000) + &ai("after the cut")));
    // A sidecar reachable only by walking up out of a project folder, and
    // files named after an ID that is no UUID.
    let projects = config.join("projects");
    fs::write(projects.join("custom-title.json"), sidecar_text("leaked")).unwrap();
    let doubled = uuid(1).to_uppercase().repeat(2);
    write_sidecar(&config, SLUG, &doubled, &sidecar_text("leaked"));
    write_transcript(&config, SLUG, &doubled, &ai("leaked"));

    settle().await;
    let (_, mut events) = bench.core.subscribe();
    for id in [&renamed, &corrupt, &typed, &far, &cut, "..", &doubled] {
        seen(&bench, id);
    }
    tokio::time::sleep(SECOND).await;

    let found: Vec<Option<String>> = [&renamed, &corrupt, &typed, &far, &cut]
        .iter()
        .map(|id| title(&bench, id))
        .collect();
    let want = [
        Some("renamed"),
        Some("generated"),
        Some("typed by hand"),
        None,
        Some("after the cut"),
    ]
    .map(|title| title.map(str::to_owned));
    assert_eq!(found, want);
    assert!(read(&bench, &far), "a session with no title is read too");
    for id in ["..", doubled.as_str()] {
        assert_eq!((title(&bench, id), read(&bench, id)), (None, false), "{id}");
    }
    let mut told = titled(&mut events);
    told.sort();
    let mut expected = vec![renamed, corrupt, typed, cut];
    expected.sort();
    assert_eq!(told, expected);
}

/// With `proxy.session_titles.enabled` off, no title files are read. Enabling
/// it via config reload triggers scanning on the next pass.
#[tokio::test(start_paused = true)]
async fn no_title_is_read_while_titles_are_off() {
    let bench = bench(NO_TITLES, vec![fresh(1)]);
    let id = uuid(1);
    write_sidecar(bench.folder(), SLUG, &id, &sidecar_text("renamed"));
    settle().await;
    let _open = bench.open(ask(Some(&id)));
    tokio::time::sleep(31 * SECOND).await;
    assert_eq!((title(&bench, &id), read(&bench, &id)), (None, false));

    bench.write_config("[proxy.session_titles]\nenabled = true\n");
    let _ = bench.core.reload().await.unwrap();
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(title(&bench, &id).as_deref(), Some("renamed"));
}

/// Active sessions refresh their titles every 30 seconds and emit
/// `SessionTitled` once per change. A session stays active while a request is
/// in flight or within two minutes of its last request, after which scanning
/// stops.
#[tokio::test(start_paused = true)]
async fn a_title_is_read_again_every_30_seconds_while_its_session_is_active() {
    let bench = bench("", vec![fresh(1)]);
    let config = bench.folder().to_owned();
    let (idle, busy) = (uuid(1), uuid(2));
    write_sidecar(&config, SLUG, &idle, &sidecar_text("first"));
    write_sidecar(&config, SLUG, &busy, &sidecar_text("first"));
    settle().await;
    let (_, mut events) = bench.core.subscribe();
    seen(&bench, &idle);
    let _in_flight = bench.open(ask(Some(&busy)));
    tokio::time::sleep(SECOND).await;
    assert_eq!(title(&bench, &idle).as_deref(), Some("first"));
    assert_eq!(titled(&mut events).len(), 2);

    write_sidecar(&config, SLUG, &idle, &sidecar_text("second"));
    tokio::time::sleep(28 * SECOND).await;
    assert_eq!(title(&bench, &idle).as_deref(), Some("first"), "29 s");
    tokio::time::sleep(2 * SECOND).await;
    assert_eq!(title(&bench, &idle).as_deref(), Some("second"), "31 s");
    assert_eq!(titled(&mut events), std::slice::from_ref(&idle));

    // Two minutes after its last request, the idle session is read for the
    // last time; the one with a request in flight goes on being read.
    tokio::time::sleep(91 * SECOND).await;
    write_sidecar(&config, SLUG, &idle, &sidecar_text("third"));
    write_sidecar(&config, SLUG, &busy, &sidecar_text("third"));
    tokio::time::sleep(120 * SECOND).await;
    assert_eq!(title(&bench, &idle).as_deref(), Some("second"));
    assert_eq!(title(&bench, &busy).as_deref(), Some("third"));
    assert_eq!(titled(&mut events), [busy]);
}

/// Project directories are scanned in sorted name order, symlinks are skipped,
/// and once a session's title is found its project folder is cached for future
/// refreshes.
#[tokio::test(start_paused = true)]
async fn a_title_found_in_a_project_is_read_there_alone() {
    let bench = bench("", vec![fresh(1)]);
    let config = bench.folder().to_owned();
    let (moved, both) = (uuid(1), uuid(2));
    for name in ["h", "g", "f", "e", "d", "c", "b", "a"] {
        let slug = format!("{name}-project");
        write_sidecar(&config, &slug, &both, &sidecar_text(&slug));
    }
    let elsewhere = config.join("elsewhere");
    write_sidecar(&elsewhere, "linked", &both, &sidecar_text("through a link"));
    std::os::unix::fs::symlink(
        elsewhere.join("projects").join("linked"),
        config.join("projects").join("0-link"),
    )
    .unwrap();
    write_sidecar(&config, "m-later", &moved, &sidecar_text("in m"));
    settle().await;
    let _open = [bench.open(ask(Some(&moved))), bench.open(ask(Some(&both)))];
    tokio::time::sleep(SECOND).await;
    assert_eq!(title(&bench, &both).as_deref(), Some("a-project"));
    assert_eq!(title(&bench, &moved).as_deref(), Some("in m"));

    write_sidecar(&config, "a-project", &moved, &sidecar_text("in a"));
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(read_at(&bench, &moved), Some(START + 30 * SECOND));
    assert_eq!(title(&bench, &moved).as_deref(), Some("in m"));
}

/// A session belonging to a launch with a custom `claude_config_dir` reads
/// titles from that directory instead of the server default. Launch records
/// with unknown future schema versions fall back to the server default.
#[tokio::test(start_paused = true)]
async fn a_launch_has_its_titles_read_in_its_own_config_folder() {
    let own = tempfile::tempdir().unwrap();
    let launch = Launch {
        id: LaunchId::from(7),
        token_hash: [7; 32],
        started_at: START,
        body: (1, json!({ "claude_config_dir": own.path() })),
    };
    let later = Launch {
        id: LaunchId::from(8),
        token_hash: [8; 32],
        started_at: START,
        body: (3, json!({ "claude_config_dir": own.path() })),
    };
    let bench = Setup::new("", vec![fresh(1)])
        .launches(vec![launch, later])
        .start();
    let (theirs, ours, unread) = (uuid(1), uuid(2), uuid(3));
    for id in [&theirs, &ours, &unread] {
        write_sidecar(own.path(), SLUG, id, &sidecar_text("the launch's"));
        write_sidecar(bench.folder(), SLUG, id, &sidecar_text("the server's"));
    }
    settle().await;
    let _open = [
        bench
            .core
            .open_with(ask(Some(&theirs)), Some(LaunchId::from(7))),
        bench.core.open_with(ask(Some(&ours)), None),
        bench
            .core
            .open_with(ask(Some(&unread)), Some(LaunchId::from(8))),
    ];
    tokio::time::sleep(SECOND).await;
    assert_eq!(title(&bench, &theirs).as_deref(), Some("the launch's"));
    assert_eq!(title(&bench, &ours).as_deref(), Some("the server's"));
    assert_eq!(title(&bench, &unread).as_deref(), Some("the server's"));
}

/// A title read less than 30 seconds ago is served from cache and not re-read
/// when another session's first request wakes the job.
#[tokio::test(start_paused = true)]
async fn a_title_read_less_than_30_seconds_ago_is_not_read_again() {
    let bench = bench("", vec![fresh(1)]);
    let config = bench.folder().to_owned();
    let (first, other) = (uuid(1), uuid(2));
    write_sidecar(&config, SLUG, &first, &sidecar_text("first"));
    settle().await;
    let _open = bench.open(ask(Some(&first)));
    tokio::time::sleep(SECOND).await;
    assert_eq!(title(&bench, &first).as_deref(), Some("first"));

    write_sidecar(&config, SLUG, &first, &sidecar_text("second"));
    tokio::time::sleep(9 * SECOND).await;
    seen(&bench, &other);
    tokio::time::sleep(SECOND).await;
    assert!(read(&bench, &other), "the new session was read");
    assert_eq!(read_at(&bench, &first), Some(START));
    assert_eq!(title(&bench, &first).as_deref(), Some("first"));
}

/// A single pass scans at most 64 sessions, prioritizing never-read sessions
/// first while leaving the rest for subsequent passes.
#[tokio::test(start_paused = true)]
async fn a_pass_reads_64_sessions_at_most() {
    let bench = bench("", vec![fresh(1)]);
    settle().await;
    let ids: Vec<String> = (1..=129).map(uuid).collect();
    for id in &ids {
        seen(&bench, id);
    }
    let count = || ids.iter().filter(|id| read(&bench, id)).count();
    tokio::time::sleep(SECOND).await;
    assert_eq!(count(), 128);
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(count(), 129);
}

/// Missing titles back off exponentially (`30s -> 2m -> 10m`) so sessions
/// without transcript files do not rescan all project folders every 30 s, and
/// reset to the 30 s cadence when new traffic arrives or a title is found.
#[tokio::test(start_paused = true)]
async fn missing_titles_back_off_30s_2m_10m_and_reset_on_new_traffic_or_find() {
    let bench = bench("", vec![fresh(1)]);
    let config = bench.folder().to_owned();
    let id = uuid(1);
    settle().await;

    // Keep one request open so the session stays active for the whole test.
    let _in_flight = bench.open(ask(Some(&id)));
    tokio::time::sleep(SECOND).await;
    // Miss #1 at START -> next due after 30 s.
    assert_eq!(read_at(&bench, &id), Some(START));
    assert_eq!(title(&bench, &id), None);

    // At START + 30 s: miss #2 -> next due after 2 m (START + 150 s).
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(read_at(&bench, &id), Some(START + 30 * SECOND));

    // At START + 120 s (90 s after miss #2, under 2 m): NOT re-read.
    tokio::time::sleep(90 * SECOND).await;
    assert_eq!(
        read_at(&bench, &id),
        Some(START + 30 * SECOND),
        "2 m backoff holds until 150 s"
    );

    // At START + 150 s (2 m after miss #2): miss #3 -> next due after 10 m (START + 750 s).
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(read_at(&bench, &id), Some(START + 150 * SECOND));

    // At START + 690 s (9 m after miss #3, under 10 m): NOT re-read.
    tokio::time::sleep(9 * 60 * SECOND).await;
    assert_eq!(
        read_at(&bench, &id),
        Some(START + 150 * SECOND),
        "10 m backoff holds until 750 s"
    );

    // At START + 750 s (10 m after miss #3): miss #4 -> would wait another 10 m.
    tokio::time::sleep(60 * SECOND).await;
    assert_eq!(read_at(&bench, &id), Some(START + 750 * SECOND));

    // Now the sidecar appears AND new traffic arrives on the session: backoff
    // resets to 30 s so the next 30 s tick finds the title without waiting 10 m.
    write_sidecar(&config, SLUG, &id, &sidecar_text("arrived"));
    seen(&bench, &id);
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(title(&bench, &id).as_deref(), Some("arrived"));
    assert_eq!(read_at(&bench, &id), Some(START + 780 * SECOND));

    // Once found, the normal 30 s refresh cadence applies.
    write_sidecar(&config, SLUG, &id, &sidecar_text("updated"));
    tokio::time::sleep(30 * SECOND).await;
    assert_eq!(title(&bench, &id).as_deref(), Some("updated"));
}

/// `proxy.session_titles.projects_dir` points directly to the projects
/// directory (without appending `/projects`) and overrides the default config
/// directory lookup.
#[tokio::test(start_paused = true)]
async fn projects_dir_override_scans_configured_directory_directly() {
    let custom_projects = tempfile::tempdir().unwrap();
    let id = uuid(1);
    let sidecar_dir = custom_projects.path().join(SLUG).join(&id);
    fs::create_dir_all(&sidecar_dir).unwrap();
    fs::write(
        sidecar_dir.join("custom-title.json"),
        sidecar_text("from-override"),
    )
    .unwrap();

    let escaped = custom_projects
        .path()
        .to_str()
        .unwrap()
        .replace('\\', "\\\\");
    let config = format!("[proxy.session_titles]\nprojects_dir = \"{escaped}\"\n");
    let bench = bench(&config, vec![fresh(1)]);
    write_sidecar(bench.folder(), SLUG, &id, &sidecar_text("from-default"));
    settle().await;

    let _open = bench.open(ask(Some(&id)));
    tokio::time::sleep(SECOND).await;
    assert_eq!(title(&bench, &id).as_deref(), Some("from-override"));
}
