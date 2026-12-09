//! The log's level, and the lines a start writes, read back from a log set
//! up as `install` sets it up, on a buffer in place of standard error.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use super::*;
use crate::serve::testing::{Captured, Folder};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[test]
fn the_level_is_what_tug_log_names_and_info_when_unset() {
    let read = |value: Option<&str>| parse_level(value.map(OsStr::new)).ok();
    assert_eq!(read(None), Some(LevelFilter::INFO));
    assert_eq!(read(Some("")), Some(LevelFilter::INFO));
    assert_eq!(read(Some("debug")), Some(LevelFilter::DEBUG));
    assert_eq!(read(Some("WARN")), Some(LevelFilter::WARN));
    assert_eq!(read(Some("off")), Some(LevelFilter::OFF));
    assert_eq!(read(Some("loud")), None);
    let not_text = OsString::from_vec(vec![0xff, 0xfe]);
    assert!(matches!(parse_level(Some(&not_text)), Err(Error::LogLevel)));
}

/// The process's log is set up once. The test sets it at `off`, so the
/// other tests, which each write to a log of their own, print nothing.
#[test]
fn the_log_is_set_up_once() {
    assert!(install(LevelFilter::OFF).is_ok());
    assert!(matches!(install(LevelFilter::INFO), Err(Error::Log)));
}

/// A line under the level is not written, and one at it is, with its
/// fields, as plain text with no escape sequence.
#[test]
fn a_line_below_the_level_is_not_written() {
    let captured = Captured::at(LevelFilter::INFO);
    tracing::debug!(account = 1, "below the level");
    tracing::info!(account = 2, "at the level");
    let text = captured.text();
    assert!(!text.contains("below the level"), "{text}");
    assert_eq!(captured.lines("at the level").len(), 1, "{text}");
    assert!(text.contains("account=2"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
}

/// The version and the process ID, the config file and whether it exists,
/// and the state folder, one line each.
#[test]
fn a_start_names_its_version_its_files_and_its_folder() {
    let folder = Folder::new();
    let missing = tug_config::ConfigFile::read(&folder.path("none.toml")).unwrap();
    let captured = Captured::new();
    starting(&missing, &folder.state());
    let version = format!("version=\"{}\"", env!("CARGO_PKG_VERSION"));
    let starting_line = captured.lines("tug serve is starting");
    assert_eq!(starting_line.len(), 1, "{}", captured.text());
    assert!(starting_line[0].contains(&version), "{starting_line:?}");
    let pid = format!("pid={}", std::process::id());
    assert!(starting_line[0].contains(&pid), "{starting_line:?}");
    let config = captured.lines("the config file");
    assert!(config[0].contains("exists=false"), "{config:?}");
    assert!(
        config[0].contains(&format!("{:?}", folder.path("none.toml"))),
        "{config:?}"
    );
    let state = captured.lines("the state folder");
    assert!(
        state[0].contains(&format!("{:?}", folder.state())),
        "{state:?}"
    );
    assert!(captured.lines("testing").is_empty(), "{}", captured.text());

    let present = folder.config("");
    let captured = Captured::new();
    starting(&present, &folder.state());
    assert!(captured.lines("the config file")[0].contains("exists=true"));
}

/// Under `testing = true` every start warns, and names the test settings
/// in force.
#[test]
fn testing_is_announced_with_the_settings_in_force() {
    let folder = Folder::new();
    let config = folder.config(
        "testing = true\n[test]\nupstream = \"http://127.0.0.1:9\"\nallow_loopback = true\n\
         seed = \"/var/tmp/seed.json\"\n",
    );
    let captured = Captured::new();
    starting(&config, &folder.state());
    let warning = captured.lines("testing = true: test settings are in force");
    assert_eq!(warning.len(), 1, "{}", captured.text());
    let line = &warning[0];
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("upstream=http://127.0.0.1:9"), "{line}");
    assert!(line.contains("token_endpoint=the provider's own"), "{line}");
    assert!(line.contains("allow_loopback=true"), "{line}");
    assert!(line.contains("seed=Some(\"/var/tmp/seed.json\")"), "{line}");

    let bare = folder.config("testing = true\n");
    let captured = Captured::new();
    starting(&bare, &folder.state());
    let line = &captured.lines("test settings are in force")[0];
    assert!(line.contains("upstream=the provider's own"), "{line}");
    assert!(line.contains("allow_loopback=false seed=None"), "{line}");
}

/// A path is written quoted and escaped: a control character in it can
/// neither end the line nor repaint a terminal.
#[test]
fn a_path_from_outside_is_written_escaped() {
    let folder = Folder::new();
    let config = folder.config("");
    let state = PathBuf::from("/tmp/state\n\u{1b}[31mred");
    let captured = Captured::new();
    starting(&config, &state);
    let text = captured.text();
    assert!(!text.contains('\u{1b}'), "{text:?}");
    let line = &captured.lines("the state folder")[0];
    assert!(line.contains(r#""/tmp/state\n\u{1b}[31mred""#), "{line}");
}

fn facts(renews_from: SystemTime) -> Started<'static> {
    Started {
        proxy: "127.0.0.1:3457".parse().unwrap(),
        socket: Path::new("/tmp/state/tug.sock"),
        control: None,
        accounts: 3,
        current: Some(AccountId::from(7)),
        launches: 2,
        renews_from,
    }
}

/// Where the proxy and the API listen, the pool, and the launches restored.
#[test]
fn a_start_names_where_it_listens_its_pool_and_its_launches() {
    let now = SystemTime::UNIX_EPOCH + 20_000 * DAY;
    let captured = Captured::new();
    started(&facts(now + 300 * DAY), now);
    let listening = &captured.lines("listening")[0];
    assert!(listening.contains("proxy=127.0.0.1:3457"), "{listening}");
    assert!(
        listening.contains(r#"socket="/tmp/state/tug.sock""#),
        "{listening}"
    );
    let pool = &captured.lines("the pool")[0];
    assert!(pool.contains("accounts=3 current=7"), "{pool}");
    assert!(captured.lines("launches restored")[0].contains("launches=2"));
    assert!(captured.lines("certificate chain").is_empty());

    let captured = Captured::new();
    let mut empty = facts(now + 300 * DAY);
    empty.current = None;
    started(&empty, now);
    assert!(captured.lines("the pool")[0].contains("current=none"));
}

/// The date from which a restart renews the chain is said once it is 14
/// days away or nearer, and not before.
#[test]
fn a_renewal_within_14_days_is_announced_with_its_date() {
    let now = SystemTime::UNIX_EPOCH + 20_000 * DAY;
    let cases = [
        (now + 15 * DAY, false),
        (now + 14 * DAY + Duration::from_secs(1), false),
        (now + 14 * DAY, true),
        (now + DAY, true),
        (now - DAY, true),
    ];
    for (renews_from, said) in cases {
        let captured = Captured::new();
        started(&facts(renews_from), now);
        let lines = captured.lines("makes a new certificate chain");
        assert_eq!(lines.len(), usize::from(said), "{renews_from:?}");
    }
    let captured = Captured::new();
    started(&facts(SystemTime::UNIX_EPOCH + 20_001 * DAY), now);
    let line = &captured.lines("makes a new certificate chain")[0];
    assert!(
        line.contains("renews_from=2024-10-05T00:00:00.000Z"),
        "{line}"
    );
}
