//! `tug env`: shell lines on standard output for `eval "$(tug env)"`, and
//! comments on standard error.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tug_cli::Exit;
use tug_protocol::{ClientMode, ServerState};

use crate::fake::{Fake, Replies};
use crate::replies::{DAY, at, server};
use crate::support::{Ran, World};

/// A running server whose proxy has `mode` as its default, the hold
/// `hold_seconds`, and its certificate at `certificate`.
fn serving(world: &World, mode: ClientMode, hold_seconds: u64, certificate: &Path) -> Fake {
    let mut state: ServerState = server();
    state.proxy.default_client_mode = mode;
    state.proxy.hold_seconds = hold_seconds;
    state.proxy.authority_certificate = certificate.to_str().unwrap().to_owned();
    world.serve(Replies::new().json("GET /v1/server", &state))
}

/// The certificate in the world's state folder, made.
fn certificate(world: &World) -> PathBuf {
    let path = world.state.join("ca").join("ca.pem");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "made-up certificate\n").unwrap();
    path
}

fn out_lines(ran: &Ran) -> Vec<&str> {
    ran.out.lines().collect()
}

const MITM: [&str; 6] = [
    "export HTTPS_PROXY=http://127.0.0.1:3457",
    "export HTTP_PROXY=http://127.0.0.1:3457",
    "export https_proxy=http://127.0.0.1:3457",
    "export http_proxy=http://127.0.0.1:3457",
    "export NO_PROXY='localhost,127.0.0.1,::1'",
    "export no_proxy='localhost,127.0.0.1,::1'",
];

#[tokio::test]
async fn env_prints_the_mitm_lines_in_order() {
    // MITM mode emits the four proxy variables, loopback NO_PROXY entries, and
    // the CA certificate path without overriding the base URL.
    let world = World::new();
    let certificate = certificate(&world);
    let _fake = serving(&world, ClientMode::Mitm, 0, &certificate);
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let ca = format!("export NODE_EXTRA_CA_CERTS='{}'", certificate.display());
    let expected: Vec<&str> = MITM
        .into_iter()
        .chain([ca.as_str(), "unset ANTHROPIC_BASE_URL"])
        .collect();
    assert_eq!(out_lines(&ran), expected);
    assert_eq!(
        ran.err,
        [
            "# tug env: MITM mode, proxy 127.0.0.1:3457",
            "# apply to this shell: eval \"$(tug env --mitm)\"",
            "# the default mode is MITM (proxy.default_client_mode)",
        ]
    );

    // When the CA certificate file does not exist yet, MITM mode omits
    // `NODE_EXTRA_CA_CERTS`.
    let world = World::new();
    let _fake = serving(
        &world,
        ClientMode::Mitm,
        0,
        &world.state.join("ca").join("ca.pem"),
    );
    let ran = world.run(&["env"]).await;
    let expected: Vec<&str> = MITM
        .into_iter()
        .chain(["unset ANTHROPIC_BASE_URL"])
        .collect();
    assert_eq!(out_lines(&ran), expected);

    // In the two weeks before a restart renews the certificate chain, a comment
    // says so.
    let world = World::new();
    let mut state = server();
    state.proxy.authority_renews_from = at(10 * DAY);
    let _fake = world.serve(Replies::new().json("GET /v1/server", &state));
    let ran = world.run(&["env"]).await;
    assert_eq!(
        ran.err.last().map(String::as_str),
        Some(
            "# note: a restart from 2026-12-08 makes a new certificate chain, and clients \
             started before it must be started again"
        )
    );
}

#[tokio::test]
async fn env_quotes_the_certificates_path_and_the_no_proxy_list() {
    // Spaces, single quotes, and `$` are safely shell-quoted.
    let mut world = World::new();
    let folder = world.home.join("first last").join("o'brien");
    fs::create_dir_all(&folder).unwrap();
    let certificate = folder.join("ca $HOME.pem");
    fs::write(&certificate, "made-up certificate\n").unwrap();
    let pwned = world.home.join("pwned");
    let inherited = format!(".test,a b,o'brien,$(touch {})", pwned.display());
    world.set("NO_PROXY", &inherited);
    let _fake = serving(&world, ClientMode::Mitm, 0, &certificate);
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    let script = format!(
        "{}printf '%s\\n' \"$NODE_EXTRA_CA_CERTS\" \"$NO_PROXY\"",
        ran.out
    );
    let shell = Command::new("/bin/sh")
        .args(["-c", &script])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(shell.status.success(), "{shell:?}");
    let printed = String::from_utf8(shell.stdout).unwrap();
    assert_eq!(
        printed,
        format!(
            "{}\nlocalhost,127.0.0.1,::1,{inherited}\n",
            certificate.display()
        )
    );
    assert!(!pwned.exists(), "nothing in a value ran");

    // A value that holds a character a terminal acts on is refused, and
    // nothing reaches the shell.
    let world = World::new();
    let odd = world.home.join("ca\u{1b}[2J.pem");
    fs::write(&odd, "made-up certificate\n").unwrap();
    let _fake = serving(&world, ClientMode::Mitm, 0, &odd);
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug env: the certificate's path holds a control character and cannot be printed for \
             a shell"
        ]
    );
    let mut world = World::new();
    world.set("no_proxy", ".te\u{1b}[2Jst,evil");
    let _fake = serving(&world, ClientMode::BaseUrl, 0, &world.state.join("ca.pem"));
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::FAILURE);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        ["tug env: NO_PROXY holds a control character and cannot be printed for a shell"]
    );
}

#[tokio::test]
async fn env_in_base_url_mode_names_the_proxy_and_unsets_only_what_points_at_it() {
    // Base-URL mode sets the base address and loopback NO_PROXY entries,
    // unsetting only proxy variables left pointing at this proxy while keeping
    // any user-configured proxy intact.
    let mut world = World::new();
    for (name, value) in [
        ("HTTPS_PROXY", "http://127.0.0.1:3457"),
        ("https_proxy", "http://localhost:3457"),
        ("all_proxy", "http://tug:5e1f@[::1]:3457/"),
        ("HTTP_PROXY", "http://proxy.corp.example:8080"),
        ("ALL_PROXY", "http://127.0.0.1:9999"),
        ("NO_PROXY", ".test,*"),
    ] {
        world.set(name, value);
    }
    let _fake = serving(&world, ClientMode::BaseUrl, 0, &certificate(&world));
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        out_lines(&ran),
        [
            "export ANTHROPIC_BASE_URL=http://127.0.0.1:3457",
            "export NO_PROXY='localhost,127.0.0.1,::1,.test,*'",
            "export no_proxy='localhost,127.0.0.1,::1,.test,*'",
            "unset HTTPS_PROXY",
            "unset https_proxy",
            "unset all_proxy",
        ]
    );
    assert_eq!(
        ran.err,
        [
            "# tug env: base-URL mode, proxy 127.0.0.1:3457",
            "# apply to this shell: eval \"$(tug env --no-mitm)\"",
            "# the default mode is base-URL (proxy.default_client_mode)",
        ]
    );
}

#[tokio::test]
async fn env_never_sets_an_api_key_and_raises_the_timeout_past_the_hold() {
    // Never emits an API key in either mode; raises the timeout to hold + 60s
    // when holding is enabled and leaves it alone otherwise.
    let cases = [
        (
            ClientMode::Mitm,
            3600,
            Some("export API_TIMEOUT_MS=3660000"),
        ),
        (
            ClientMode::BaseUrl,
            120,
            Some("export API_TIMEOUT_MS=180000"),
        ),
        (ClientMode::Mitm, 1, Some("export API_TIMEOUT_MS=61000")),
        (ClientMode::Mitm, 0, None),
        (ClientMode::BaseUrl, 0, None),
    ];
    for (mode, hold, timeout) in cases {
        let mut world = World::new();
        world.set("ANTHROPIC_API_KEY", "made-up-key");
        let _fake = serving(&world, mode, hold, &certificate(&world));
        let ran = world.run(&["env"]).await;
        assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
        let lines = out_lines(&ran);
        assert!(
            lines.iter().all(|line| !line.contains("ANTHROPIC_API_KEY")),
            "{lines:?}"
        );
        assert!(!ran.out.contains("made-up-key"));
        let last = lines.last().copied();
        match timeout {
            Some(timeout) => assert_eq!(last, Some(timeout), "{mode:?} {hold}"),
            None => assert!(
                lines.iter().all(|line| !line.contains("API_TIMEOUT_MS")),
                "{lines:?}"
            ),
        }
    }
}

#[tokio::test]
async fn env_with_both_mode_flags_prints_nothing_on_standard_output() {
    // Refuses conflicting mode flags with the same stderr message as `tug claude`.
    let world = World::new();
    let fake = serving(&world, ClientMode::Mitm, 0, &certificate(&world));
    let ran = world.run(&["env", "--mitm", "--no-mitm"]).await;
    assert_eq!(ran.exit, Exit::USAGE);
    assert_eq!(ran.out, "");
    assert_eq!(ran.err, ["tug: choose either --mitm or --no-mitm"]);
    assert_eq!(fake.sent().routes, [""; 0]);
    let ran = world.run(&["claude", "--mitm", "--no-mitm"]).await;
    assert_eq!(ran.exit, Exit::USAGE);
    assert_eq!(ran.err, ["tug: choose either --mitm or --no-mitm"]);
}

#[tokio::test]
async fn a_flag_wins_over_the_servers_default_mode_in_env() {
    // `--mitm` overrides a base-URL server default and vice versa.
    let world = World::new();
    let _fake = serving(
        &world,
        ClientMode::BaseUrl,
        0,
        &world.state.join("none.pem"),
    );
    let ran = world.run(&["env", "--mitm"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        out_lines(&ran)[0],
        "export HTTPS_PROXY=http://127.0.0.1:3457"
    );
    assert_eq!(
        ran.err[1],
        "# apply to this shell: eval \"$(tug env --mitm)\""
    );
    assert_eq!(
        ran.err[2],
        "# the default mode is base-URL (proxy.default_client_mode)"
    );

    let world = World::new();
    let _fake = serving(&world, ClientMode::Mitm, 0, &world.state.join("none.pem"));
    let ran = world.run(&["env", "--no-mitm"]).await;
    assert_eq!(
        out_lines(&ran)[0],
        "export ANTHROPIC_BASE_URL=http://127.0.0.1:3457"
    );
    assert_eq!(
        ran.err[1],
        "# apply to this shell: eval \"$(tug env --no-mitm)\""
    );
}

#[tokio::test]
async fn env_with_the_server_down_reads_the_file_and_says_so() {
    // The address, the mode and the hold from the config file, the certificate
    // from the state folder, and a comment.
    let world = World::new();
    fs::write(
        &world.config,
        "[pool]\nhold_seconds = 60\n\n[proxy]\nport = 4567\ndefault_client_mode = \"base-url\"\n",
    )
    .unwrap();
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert_eq!(
        out_lines(&ran),
        [
            "export ANTHROPIC_BASE_URL=http://127.0.0.1:4567",
            "export NO_PROXY='localhost,127.0.0.1,::1'",
            "export no_proxy='localhost,127.0.0.1,::1'",
            "export API_TIMEOUT_MS=120000",
        ]
    );
    assert_eq!(
        ran.err,
        [
            "# tug env: base-URL mode, proxy 127.0.0.1:4567",
            "# apply to this shell: eval \"$(tug env --no-mitm)\"",
            "# the default mode is base-URL (proxy.default_client_mode)",
            "# note: the server is not running; start it with: tug serve",
        ]
    );
    let certificate = certificate(&world);
    let ran = world.run(&["env", "--mitm"]).await;
    let ca = format!("export NODE_EXTRA_CA_CERTS='{}'", certificate.display());
    assert!(out_lines(&ran).contains(&ca.as_str()), "{ran:?}");
    assert!(out_lines(&ran).contains(&"export HTTPS_PROXY=http://127.0.0.1:4567"));

    // With the port the system chooses, the address is known only while the
    // server runs.
    fs::write(&world.config, "[proxy]\nport = 0\n").unwrap();
    let ran = world.run(&["env"]).await;
    assert_eq!(ran.exit, Exit::NOT_RUNNING);
    assert_eq!(ran.out, "");
    assert_eq!(
        ran.err,
        [
            "tug env: the config lets the system choose the proxy's port, so its address is known \
             only while the server runs"
        ]
    );
}
