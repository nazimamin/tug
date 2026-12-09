//! Stored-credential discovery tests using temporary home directories and
//! in-process Keychain lookup stubs, plus a fake `security` binary test for
//! process output bounding.

use std::fs;

use tempfile::TempDir;

use super::*;

/// Fixed test clock shared across stored-login test cases.
const NOW: Time = Time::from_millis(1_754_400_000_000);
/// Synthetic stored credentials in Claude Code's nested JSON layout.
const STORED: &str = r#"{"claudeAiOauth":{"accessToken":"made-up-access","refreshToken":"made-up-refresh","expiresAt":1754500000000}}"#;
/// A newer login than the file's.
const FRESH: &str = r#"{"claudeAiOauth":{"accessToken":"made-up-fresh","refreshToken":"made-up-refresh","expiresAt":1754500000000}}"#;
/// An older copy from an earlier login.
const STALE: &str = r#"{"claudeAiOauth":{"accessToken":"made-up-stale","expiresAt":1}}"#;
/// What a logout leaves.
const BLANK: &str = r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#;
/// The stray item Claude Code leaves under the same service.
const STRAY: &str = r#"{"mcpOAuth":{}}"#;
/// A token that no header can carry.
const SPACED: &str = r#"{"accessToken":"made up access"}"#;
/// Not JSON, with something in it that must not be quoted.
const BROKEN: &str = r#"{"accessToken":"made-up-secret-text"#;
/// Stands for a folder where the file should be.
const FOLDER: &str = "<a folder>";
/// Stands for a document larger than any login.
const BIG: &str = "<over 64 KiB>";

/// Claude Code's file, in the home folder.
const DEFAULT: &str = ".claude/.credentials.json";
const MISSING: &str =
    "tug: cannot import from ~/.claude/.credentials.json: No such file or directory (os error 2)";
const NO_LOGIN: &str = "tug: Claude Code has no login on this machine: no file at ~/.claude/.credentials.json, and the Keychain has no item \"Claude Code-credentials\" with a token.";
const NO_TOKEN: &str =
    "tug: Claude Code's stored login holds no token. Sign Claude Code in, or run tug login.";
const UNUSABLE: &str = "tug: Claude Code's stored login holds a token that cannot be used: a token must be visible ASCII characters with no space.";

/// The lookups by the user's own item and by the service alone.
const BOTH: &[&str] = &["scoped", "service"];
const SCOPED: &[&str] = &["scoped"];
const NONE: &[&str] = &[];

/// A Keychain whose items answer by the lookup: `scoped` for the user's own
/// item, `service` for the lookup by the service alone, and `None` for a
/// lookup that fails. It keeps the arguments of each lookup.
struct Keychain {
    scoped: Option<&'static str>,
    service: Option<&'static str>,
    asked: Vec<Vec<String>>,
}

impl Keychain {
    fn new([scoped, service]: [Option<&'static str>; 2]) -> Keychain {
        Keychain {
            scoped,
            service,
            asked: Vec::new(),
        }
    }

    fn look_up(&mut self, arguments: &[String]) -> Option<Printed> {
        self.asked.push(arguments.to_vec());
        let item = if is_scoped(arguments) {
            self.scoped
        } else {
            self.service
        };
        item.map(|item| Printed(format!("{item}\n").into_bytes()))
    }
}

fn is_scoped(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| argument == "-a")
}

/// One reading: the files in the home folder, the two Keychain items, the
/// system, and the path `--from` gives, where `HOME` stands for the home
/// folder.
struct Setup {
    files: &'static [(&'static str, &'static str)],
    items: [Option<&'static str>; 2],
    platform: Platform,
    from: Option<&'static str>,
}

/// Expected lookup outcome: either the access token or the refusal message
/// (with the home directory shortened to `~`), paired with the lookups issued.
type Came = (Result<String, String>, Vec<&'static str>);

/// A home folder that holds `files`.
fn home(files: &[(&str, &str)]) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = home.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        match *text {
            FOLDER => fs::create_dir(&path).unwrap(),
            BIG => fs::write(&path, format!("{{\"padding\":\"{}\"}}", "x".repeat(70_000))).unwrap(),
            text => fs::write(&path, text).unwrap(),
        }
    }
    home
}

/// Reads as `setup` says, for the user `ada`.
fn reading(setup: &Setup) -> Came {
    let home = home(setup.files);
    let shown_home = home.path().display().to_string();
    let mut keychain = Keychain::new(setup.items);
    let place = Place {
        from: setup
            .from
            .map(|from| PathBuf::from(from.replace("HOME", &shown_home))),
        platform: setup.platform,
        home: Some(home.path().to_owned()),
    };
    let got = stored(&place, Some("ada"), NOW, |arguments| {
        keychain.look_up(arguments)
    });
    let came = got
        .map(|login| login.access().expose().to_owned())
        .map_err(|refusal| said(&refusal).replace(&shown_home, "~"));
    let asked = keychain
        .asked
        .iter()
        .map(|arguments| {
            if is_scoped(arguments) {
                "scoped"
            } else {
                "service"
            }
        })
        .collect();
    (came, asked)
}

/// The lines `refusal` prints.
fn said(refusal: &Refusal) -> String {
    let lines: Vec<String> = refusal
        .lines()
        .iter()
        .map(|line| line.render(false))
        .collect();
    lines.join("\n")
}

/// Each reading on the default file, with what it comes to.
fn on_the_default_file(cases: &[(Setup, Result<&str, &str>, &[&str])]) {
    for (setup, login, asked) in cases {
        let came = (
            login.map(str::to_owned).map_err(str::to_owned),
            asked.to_vec(),
        );
        assert_eq!(
            reading(setup),
            came,
            "{:?} {:?} {:?}",
            setup.files,
            setup.items,
            setup.from
        );
    }
}

fn on(
    platform: Platform,
    files: &'static [(&'static str, &'static str)],
    items: [Option<&'static str>; 2],
) -> Setup {
    Setup {
        files,
        items,
        platform,
        from: None,
    }
}

fn from(from: &'static str, items: [Option<&'static str>; 2]) -> Setup {
    Setup {
        files: &[(DEFAULT, STORED), ("login.json", FRESH)],
        items,
        platform: Platform::Mac,
        from: Some(from),
    }
}

#[test]
fn import_asks_the_keychain_first_on_a_mac_and_reads_the_file_elsewhere() {
    use Platform::{Mac, Other};
    let file: &[(&str, &str)] = &[(DEFAULT, STORED)];
    on_the_default_file(&[
        // No file present: the user-scoped Keychain item is queried first and succeeds.
        (
            on(Mac, &[], [Some(STORED), Some(STORED)]),
            Ok("made-up-access"),
            SCOPED,
        ),
        // Keychain entry takes precedence over a stale file.
        (
            on(Mac, &[(DEFAULT, STALE)], [Some(FRESH), None]),
            Ok("made-up-fresh"),
            SCOPED,
        ),
        // Falls back to the file when no Keychain item holds a token or answers.
        (
            on(Mac, file, [Some(BLANK), Some(BLANK)]),
            Ok("made-up-access"),
            BOTH,
        ),
        (on(Mac, file, [None, None]), Ok("made-up-access"), BOTH),
        // A stray, blank, or missing user-scoped Keychain item falls through to
        // the unscoped service item.
        (
            on(Mac, file, [Some(STRAY), Some(FRESH)]),
            Ok("made-up-fresh"),
            BOTH,
        ),
        (
            on(Mac, file, [Some(BLANK), Some(FRESH)]),
            Ok("made-up-fresh"),
            BOTH,
        ),
        (
            on(Mac, file, [None, Some(FRESH)]),
            Ok("made-up-fresh"),
            BOTH,
        ),
        // Non-macOS platforms skip the Keychain and report missing files directly.
        (
            on(Other, &[], [Some(FRESH), Some(FRESH)]),
            Err(MISSING),
            NONE,
        ),
        (
            on(Other, file, [Some(FRESH), Some(FRESH)]),
            Ok("made-up-access"),
            NONE,
        ),
    ]);

    // Verify `security` arguments with and without a login username.
    let scoped = [
        "find-generic-password",
        "-s",
        "Claude Code-credentials",
        "-a",
        "ada",
        "-w",
    ];
    let service = [
        "find-generic-password",
        "-s",
        "Claude Code-credentials",
        "-w",
    ];
    let both = [scoped.to_vec(), service.to_vec()];
    for (user, lookups) in [(Some("ada"), &both[..]), (None, &both[1..])] {
        let mut keychain = Keychain::new([None, None]);
        let place = Place {
            from: None,
            platform: Platform::Mac,
            home: Some(home(&[]).path().to_owned()),
        };
        let refused = stored(&place, user, NOW, |arguments| keychain.look_up(arguments));
        assert!(refused.is_err());
        assert_eq!(keychain.asked, lookups, "{user:?}");
    }
}

#[test]
fn import_from_a_path_never_asks_the_keychain() {
    // Non-default paths bypass the Keychain even on macOS and expand a leading
    // `~`. Naming the default path explicitly still resolves as the default store.
    let missing = "tug: cannot import from ~/missing.json: No such file or directory (os error 2)";
    let items = [Some(STORED), Some(STORED)];
    on_the_default_file(&[
        (from("HOME/login.json", items), Ok("made-up-fresh"), NONE),
        (from("~/login.json", items), Ok("made-up-fresh"), NONE),
        (from("~/missing.json", items), Err(missing), NONE),
        (
            from("~/.claude/.credentials.json", [Some(FRESH), None]),
            Ok("made-up-fresh"),
            SCOPED,
        ),
    ]);

    // A path that needs the home folder needs `HOME`, and one that does not,
    // does not.
    let folder = home(&[("login.json", FRESH)]);
    let other = folder.path().join("login.json");
    let cases = [
        (None, Err(Refusal::NoHome)),
        (Some(PathBuf::from("~/login.json")), Err(Refusal::NoHome)),
        (Some(other), Ok("made-up-fresh".to_owned())),
    ];
    for (from, came) in cases {
        let place = Place {
            from,
            platform: Platform::Mac,
            home: None,
        };
        let got = stored(&place, Some("ada"), NOW, |_| None);
        let got = got.map(|login| login.access().expose().to_owned());
        assert_eq!(got, came);
    }
}

#[test]
fn import_says_so_when_the_keychain_and_the_file_both_fail() {
    use Platform::{Mac, Other};
    let blank: &[(&str, &str)] = &[(DEFAULT, BLANK)];
    on_the_default_file(&[
        // No file and no Keychain item holding a token (whether blank or absent).
        (
            on(Mac, &[], [Some(BLANK), Some(STRAY)]),
            Err(NO_LOGIN),
            BOTH,
        ),
        (on(Mac, &[], [None, None]), Err(NO_LOGIN), BOTH),
        // A file that is there with no token is a login Claude Code signed
        // out of, on a Mac and elsewhere.
        (
            on(Mac, blank, [Some(BLANK), Some(BLANK)]),
            Err(NO_TOKEN),
            BOTH,
        ),
        (on(Other, blank, [None, None]), Err(NO_TOKEN), NONE),
    ]);
}

#[test]
fn a_file_that_cannot_be_read_is_reported_as_it_is() {
    use Platform::{Mac, Other};
    let not_json = "tug: cannot import from ~/.claude/.credentials.json: it is not JSON";
    // A folder is no regular file, and is refused before it is opened.
    let folder = "tug: cannot import from ~/.claude/.credentials.json: it is not a regular file";
    let big = "tug: cannot import from ~/.claude/.credentials.json: it is over 64 KiB, more than a \
               stored login holds";
    on_the_default_file(&[
        // An existing non-JSON file is reported even when Keychain lookups fail,
        // without echoing any bytes from the file.
        (
            on(Mac, &[(DEFAULT, BROKEN)], [None, None]),
            Err(not_json),
            BOTH,
        ),
        // A folder where the file should be, on a Mac with no item too, and
        // a file larger than any login.
        (
            on(Mac, &[(DEFAULT, FOLDER)], [None, None]),
            Err(folder),
            BOTH,
        ),
        (
            on(Other, &[(DEFAULT, FOLDER)], [None, None]),
            Err(folder),
            NONE,
        ),
        (on(Other, &[(DEFAULT, BIG)], [None, None]), Err(big), NONE),
        // A token that no header can carry is there, and cannot be used: in
        // a file, and in the item that holds the login.
        (
            on(Other, &[(DEFAULT, SPACED)], [None, None]),
            Err(UNUSABLE),
            NONE,
        ),
        (
            on(Mac, &[], [Some(SPACED), Some(STORED)]),
            Err(UNUSABLE),
            SCOPED,
        ),
    ]);
}

/// A stand-in for `security`, alone in a folder: it writes its process ID
/// where `TUG_TEST_PID` says, and then runs `body`. These tests start it,
/// as the command would, to see what a lookup reads and when it ends.
fn stand_in(body: &str) -> (TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let folder = tempfile::tempdir().unwrap();
    let script = folder.path().join("security");
    let text = format!("#!/bin/sh\nprintf '%s' \"$$\" > \"$TUG_TEST_PID\"\n{body}\n");
    fs::write(&script, text).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (folder, script)
}

/// Whether the process `pid` is gone, waiting up to five seconds for it.
fn gone(pid: i32) -> bool {
    let pid = nix::unistd::Pid::from_raw(pid);
    for _ in 0..200 {
        if nix::sys::signal::kill(pid, None).is_err() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    false
}

#[test]
fn a_lookup_reads_up_to_128_kib_and_ends_security_when_more_comes() {
    // Lookups cap raw output at 128 KiB (enough for hex-encoded secrets up to
    // 64 KiB decoded), terminate `security` immediately on overflow, and return None.
    let out = tempfile::tempdir().unwrap();
    let pid_file = out.path().join("pid");
    let vars: BTreeMap<OsString, OsString> = [(
        OsString::from("TUG_TEST_PID"),
        pid_file.clone().into_os_string(),
    )]
    .into();
    let pid = || {
        fs::read_to_string(&pid_file)
            .unwrap()
            .parse::<i32>()
            .unwrap()
    };

    let (_folder, endless) = stand_in("exec /usr/bin/head -c 268435456 /dev/zero");
    let started = std::time::Instant::now();
    let printed = look_up(&endless, &vars, &["find-generic-password".to_owned()]);
    assert!(printed.is_none());
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(gone(pid()), "the lookup outlived the read");

    // 100 KiB raw output (between 64 KiB and 128 KiB) is read whole.
    let (_folder, hundred_k) = stand_in("exec /usr/bin/head -c 102400 /dev/zero");
    let printed = look_up(&hundred_k, &vars, &[]).unwrap();
    assert_eq!(printed.0.len(), 102_400);

    let (_folder, login) = stand_in(&format!("printf '%s\\n' '{STORED}'"));
    let printed = look_up(&login, &vars, &[]).unwrap();
    assert_eq!(printed.0, format!("{STORED}\n").into_bytes());
    // A lookup that fails gives nothing.
    let (_folder, failing) = stand_in("exit 44");
    assert!(look_up(&failing, &vars, &[]).is_none());
}

#[tokio::test]
async fn keychain_binary_uses_fixed_usr_bin_security_unless_testing_config_overrides_it() {
    let dir = tempfile::tempdir().unwrap();
    // Place a decoy executable named `security` on PATH; it must be ignored.
    let (_decoy_dir, decoy_script) = stand_in("exit 0");
    let decoy_path_dir = decoy_script.parent().unwrap();
    let config_path = dir.path().join("config.toml");

    let make_context = |extra: &[(&str, String)]| {
        let mut vars = vec![
            ("PATH", decoy_path_dir.display().to_string()),
            ("HOME", dir.path().display().to_string()),
            ("TUG_CONFIG", config_path.display().to_string()),
        ];
        vars.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
        Context::new(vars, dir.path(), std::io::sink())
    };

    // Missing config file: strictly /usr/bin/security, ignoring PATH.
    assert_eq!(
        keychain_binary(&make_context(&[])).await,
        PathBuf::from("/usr/bin/security")
    );

    // `test.keychain_binary` without `testing = true` fails config check and
    // falls back strictly to /usr/bin/security.
    let override_bin = dir.path().join("fake-security");
    fs::write(
        &config_path,
        format!(
            "[test]\nkeychain_binary = {:?}\n",
            override_bin.display().to_string()
        ),
    )
    .unwrap();
    assert_eq!(
        keychain_binary(&make_context(&[])).await,
        PathBuf::from("/usr/bin/security")
    );

    // `testing = false` with `[test].keychain_binary` also falls back strictly.
    fs::write(
        &config_path,
        format!(
            "testing = false\n[test]\nkeychain_binary = {:?}\n",
            override_bin.display().to_string()
        ),
    )
    .unwrap();
    assert_eq!(
        keychain_binary(&make_context(&[])).await,
        PathBuf::from("/usr/bin/security")
    );

    // `testing = true` without `test.keychain_binary` still uses /usr/bin/security.
    fs::write(&config_path, "testing = true\n").unwrap();
    assert_eq!(
        keychain_binary(&make_context(&[])).await,
        PathBuf::from("/usr/bin/security")
    );

    // Broken TOML falls back to /usr/bin/security rather than failing.
    fs::write(&config_path, "not valid toml = [[[\n").unwrap();
    assert_eq!(
        keychain_binary(&make_context(&[])).await,
        PathBuf::from("/usr/bin/security")
    );

    // `testing = true` AND `test.keychain_binary` overrides the binary.
    fs::write(
        &config_path,
        format!(
            "testing = true\n[test]\nkeychain_binary = {:?}\n",
            override_bin.display().to_string()
        ),
    )
    .unwrap();
    assert_eq!(keychain_binary(&make_context(&[])).await, override_bin);

    // No config path env vars at all still resolves strictly to /usr/bin/security.
    let empty_context = Context::new(
        [("PATH", decoy_path_dir.display().to_string())],
        dir.path(),
        std::io::sink(),
    );
    assert_eq!(
        keychain_binary(&empty_context).await,
        PathBuf::from("/usr/bin/security")
    );
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn parse_one(raw: Vec<u8>) -> Found {
    let mut item = Some(Printed(raw));
    from_keychain(None, NOW, |_| item.take())
}

#[test]
fn keychain_plain_json_within_64_kib_succeeds_and_over_64_kib_is_rejected() {
    let Found::Login(login) = parse_one(format!("{STORED}\n").into_bytes()) else {
        panic!("expected plain JSON login");
    };
    assert_eq!(login.access().expose(), "made-up-access");

    let huge_plain = format!(
        r#"{{"accessToken":"made-up-huge","padding":"{}"}}"#,
        "x".repeat(READ_AT_MOST as usize)
    );
    assert!(huge_plain.len() as u64 > READ_AT_MOST);
    assert!(matches!(parse_one(huge_plain.into_bytes()), Found::Nothing));
}

#[test]
fn keychain_hex_encoded_json_with_non_ascii_decodes_cleanly() {
    let non_ascii = r#"{"claudeAiOauth":{"accessToken":"made-up-hex","note":"café — 日本語","expiresAt":1754500000000}}"#;
    let hex = hex_encode(non_ascii.as_bytes());
    for raw in [
        format!("{hex}\n"),
        format!("  0x{hex}\r\n"),
        format!("\t0X{}\n", hex.to_ascii_uppercase()),
    ] {
        let Found::Login(login) = parse_one(raw.into_bytes()) else {
            panic!("expected hex-encoded login");
        };
        assert_eq!(login.access().expose(), "made-up-hex");
    }
}

#[test]
fn keychain_hex_payload_between_64_and_128_kib_succeeds_and_over_64_kib_decoded_is_rejected() {
    let padded = format!(
        r#"{{"accessToken":"made-up-mid","padding":"{}"}}"#,
        "a".repeat(40 * 1024)
    );
    assert!(padded.len() as u64 <= READ_AT_MOST);
    let mid_hex = format!("{}\n", hex_encode(padded.as_bytes()));
    assert!(mid_hex.len() as u64 > READ_AT_MOST);
    assert!(mid_hex.len() as u64 <= KEYCHAIN_READ_AT_MOST);
    let Found::Login(login) = parse_one(mid_hex.into_bytes()) else {
        panic!("expected 64..128 KiB hex login to decode");
    };
    assert_eq!(login.access().expose(), "made-up-mid");

    let over_64k = format!(
        r#"{{"accessToken":"made-up-over","padding":"{}"}}"#,
        "b".repeat(READ_AT_MOST as usize)
    );
    assert!(over_64k.len() as u64 > READ_AT_MOST);
    let over_hex = format!("{}\n", hex_encode(over_64k.as_bytes()));
    assert!(matches!(parse_one(over_hex.into_bytes()), Found::Nothing));
}

#[test]
fn keychain_invalid_hex_and_unusable_hex_tokens_follow_rules() {
    let hex_spaced = format!("{}\n", hex_encode(SPACED.as_bytes()));
    assert!(matches!(
        parse_one(hex_spaced.into_bytes()),
        Found::Unusable
    ));

    let hex_stray = format!("{}\n", hex_encode(STRAY.as_bytes()));
    assert!(matches!(parse_one(hex_stray.into_bytes()), Found::Nothing));

    for bad in ["", "   \n", "0x\n", "abc\n", "zzzz\n", "0x12g4\n", "ffff\n"] {
        assert!(
            matches!(parse_one(bad.as_bytes().to_vec()), Found::Nothing),
            "{bad:?}"
        );
    }
}
