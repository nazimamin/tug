//! `tug claude` from start to end, against a small server of the control API on
//! a socket in a temporary state folder and a shell script named `claude`
//! on a temporary `PATH`. Every environment here is one the test made: no
//! test reads the real environment, `~/.claude` or a real `claude`.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "run/fake.rs"]
mod fake;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use clap::Parser;
use tempfile::TempDir;
use tug_cli::{Cli, Context, Exit, execute_in};
use tug_protocol::{Client, ClientMode, LaunchEnd, NewLaunch};

use fake::{Answers, Fake, LAUNCH, Replies, TOKEN};

/// A stand-in for `claude`: it writes its environment, its arguments and
/// its folder where `TUG_TEST_OUT` says, then ends as `TUG_TEST_EXIT` and
/// `TUG_TEST_KILL` say.
const CLAUDE: &str = r#"#!/bin/sh
out="$TUG_TEST_OUT"
env > "$out/env"
printf '%s\n' "$@" > "$out/args"
pwd -P > "$out/cwd"
if [ -n "$TUG_TEST_KILL" ]; then kill -TERM $$; fi
exit "${TUG_TEST_EXIT:-0}"
"#;

/// The folder that holds the script, made once for the whole binary. A
/// file written while another test forks can be held open for writing in
/// the fork, and executing it then fails, so no test writes one while
/// others run.
fn bin() -> &'static Path {
    static BIN: OnceLock<TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let folder = tempfile::tempdir().unwrap();
        for name in ["claude", "codex"] {
            let script = folder.path().join(name);
            fs::write(&script, CLAUDE).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        folder
    })
    .path()
}

/// Messages, kept where the test can read them.
#[derive(Clone, Default)]
struct Messages(Arc<Mutex<Vec<u8>>>);

impl Write for Messages {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Messages {
    fn lines(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

/// One test's folders and the environment it gives `tug claude`.
struct Setting {
    _root: TempDir,
    state: PathBuf,
    home: PathBuf,
    work: PathBuf,
    out: PathBuf,
    vars: BTreeMap<String, String>,
}

impl Setting {
    fn new() -> Setting {
        let root = tempfile::tempdir().unwrap();
        let [state, home, work, out] =
            ["state", "home", "work", "out"].map(|name| root.path().join(name));
        for folder in [&state, &home, &work, &out] {
            fs::create_dir(folder).unwrap();
        }
        let mut vars = BTreeMap::new();
        let path = format!("{}:/usr/bin:/bin", bin().display());
        for (name, value) in [
            ("PATH", path.as_str()),
            ("HOME", home.to_str().unwrap()),
            ("TUG_STATE_DIR", state.to_str().unwrap()),
            ("TUG_CONFIG", home.join("config.toml").to_str().unwrap()),
            ("TUG_TEST_OUT", out.to_str().unwrap()),
            ("NO_PROXY", "LOCALHOST,.test,*"),
            ("ANTHROPIC_BASE_URL", "http://elsewhere.invalid"),
            (
                "CLAUDE_CONFIG_DIR",
                home.join("claude-config").to_str().unwrap(),
            ),
        ] {
            vars.insert(name.to_owned(), value.to_owned());
        }
        Setting {
            _root: root,
            state,
            home,
            work,
            out,
            vars,
        }
    }

    fn set(&mut self, name: &str, value: &str) {
        self.vars.insert(name.to_owned(), value.to_owned());
    }

    /// Runs `tug claude` with `args`, and gives its exit and its messages.
    async fn run(&self, args: &[&str]) -> (Exit, Vec<String>) {
        self.invoke("claude", args).await
    }

    /// Runs `tug codex` with `args`, and gives its exit and its messages.
    async fn codex(&self, args: &[&str]) -> (Exit, Vec<String>) {
        self.invoke("codex", args).await
    }

    async fn invoke(&self, subcommand: &str, args: &[&str]) -> (Exit, Vec<String>) {
        let prefix = ["tug", subcommand];
        let line = prefix.iter().chain(args);
        let command = Cli::try_parse_from(line).unwrap().into_command();
        let messages = Messages::default();
        let context = Context::new(self.vars.clone(), &self.work, messages.clone());
        let exit = execute_in(command, context).await;
        (exit, messages.lines())
    }

    /// The child's environment, as it wrote it, or `None` when it never ran.
    fn child_env(&self) -> Option<BTreeMap<String, String>> {
        let text = fs::read_to_string(self.out.join("env")).ok()?;
        let pairs = text.lines().filter_map(|line| line.split_once('='));
        Some(
            pairs
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        )
    }

    fn child_args(&self) -> String {
        fs::read_to_string(self.out.join("args")).unwrap()
    }

    fn child_cwd(&self) -> PathBuf {
        PathBuf::from(fs::read_to_string(self.out.join("cwd")).unwrap().trim_end())
    }
}

/// The line `tug claude` prints when claude ends badly within 20 seconds. It is a
/// hint, and says so in its words: the exit alone does not prove the login
/// failed.
const LOGIN_HINT: &str =
    "tug: if Claude Code reported a login error, sign it in with: claude auth login";
const ALL_HOSTS_DROPPED: &str = "tug: NO_PROXY=* is ignored, because it would send claude's \
     requests around the pool. Use --no-mitm to keep the proxy out of claude's other traffic.";

fn answers(default_mode: ClientMode) -> Answers {
    Answers {
        default_mode,
        hold_seconds: 3600,
        refuse_launch: false,
        stop_after_one: false,
    }
}

#[tokio::test]
async fn run_registers_a_launch_gives_the_child_its_environment_and_reports_its_exit() {
    // The server's default is MITM, and the flag asks for base-URL mode.
    for (flags, mode) in [
        (&[][..], ClientMode::Mitm),
        (&["--no-mitm"][..], ClientMode::BaseUrl),
    ] {
        let mut setting = Setting::new();
        setting.set("TUG_TEST_EXIT", "5");
        let fake = Fake::start(
            &setting.state,
            answers(ClientMode::Mitm).replies(&setting.state),
        );
        let args: Vec<&str> = flags
            .iter()
            .copied()
            .chain(["--", "-p", "hello there"])
            .collect();
        let (exit, messages) = setting.run(&args).await;

        // Step 11: the child's own code.
        assert_eq!(exit.code(), 5, "{mode:?}");
        // Step 5: the launch, with the client, the folder, this process and
        // the mode.
        let home = &setting.home;
        let launch = NewLaunch {
            client: Client::ClaudeCode,
            cwd: setting.work.to_str().unwrap().to_owned(),
            pid: std::process::id(),
            mode,
            claude_config_dir: Some(home.join("claude-config").to_str().unwrap().to_owned()),
            profile: None,
            rule: None,
        };
        let sent = fake.sent();
        assert_eq!(sent.launches(), [launch], "{mode:?}");
        // Step 9: its end.
        let end = LaunchEnd {
            exit_code: Some(5),
            signal: None,
        };
        assert_eq!(sent.ends(), [end], "{mode:?}");
        assert_eq!(
            sent.routes,
            [
                "GET /v1/server".to_owned(),
                "POST /v1/launches".to_owned(),
                format!("POST /v1/launches/{LAUNCH}/end"),
            ]
        );

        // Step 7: claude with its arguments, in the working folder.
        assert_eq!(setting.child_args(), "-p\nhello there\n");
        assert_eq!(setting.child_cwd(), setting.work.canonicalize().unwrap());

        // Step 6: the environment of the mode, with the hold's timeout.
        let env = setting.child_env().unwrap();
        let var = |name: &str| env.get(name).map(String::as_str);
        assert_eq!(var("API_TIMEOUT_MS"), Some("3660000"), "{mode:?}");
        assert_eq!(var("TUG_TEST_OUT"), setting.out.to_str(), "{mode:?}");
        let proxy_url = format!("http://tug:{TOKEN}@127.0.0.1:3457");
        let authority = setting.state.join("ca").join("ca.pem");
        if mode == ClientMode::Mitm {
            for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
                assert_eq!(var(name), Some(proxy_url.as_str()), "{name}");
            }
            for name in ["NO_PROXY", "no_proxy"] {
                assert_eq!(var(name), Some("localhost,127.0.0.1,::1,.test"), "{name}");
            }
            assert_eq!(var("NODE_EXTRA_CA_CERTS"), authority.to_str());
            assert_eq!(var("ANTHROPIC_BASE_URL"), None);
            assert_eq!(messages, [ALL_HOSTS_DROPPED, LOGIN_HINT]);
        } else {
            let base_url = format!("http://127.0.0.1:3457/tug-launch/{TOKEN}");
            assert_eq!(var("ANTHROPIC_BASE_URL"), Some(base_url.as_str()));
            assert_eq!(var("HTTPS_PROXY"), None);
            assert_eq!(var("NODE_EXTRA_CA_CERTS"), None);
            // The loopback three come first, so the parent's proxy never
            // sees the token; its `*` stays and says nothing.
            for name in ["NO_PROXY", "no_proxy"] {
                assert_eq!(var(name), Some("localhost,127.0.0.1,::1,.test,*"), "{name}");
            }
            assert_eq!(messages, [LOGIN_HINT]);
        }
        // The token reached the child's environment and nothing printed.
        assert!(messages.iter().all(|line| !line.contains(TOKEN)));
    }
}

#[tokio::test]
async fn a_child_killed_by_a_signal_exits_128_plus_it_and_its_end_says_so() {
    let mut setting = Setting::new();
    setting.set("TUG_TEST_KILL", "1");
    // An empty `CLAUDE_CONFIG_DIR` names no folder.
    setting.set("CLAUDE_CONFIG_DIR", "");
    let fake = Fake::start(
        &setting.state,
        answers(ClientMode::BaseUrl).replies(&setting.state),
    );
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(fake.sent().launches()[0].claude_config_dir, None);
    assert_eq!(exit.code(), 128 + 15);
    // A child that a signal killed has no exit code, so no login hint.
    assert_eq!(messages, [""; 0]);
    let end = LaunchEnd {
        exit_code: None,
        signal: Some(15),
    };
    assert_eq!(fake.sent().ends(), [end]);
}

#[tokio::test]
async fn run_exits_3_with_the_server_down_and_starts_claude_with_auto_fallback() {
    // Step 2: no server, no flag.
    let setting = Setting::new();
    let (exit, messages) = setting.run(&["-p", "x"]).await;
    assert_eq!(exit, Exit::NOT_RUNNING);
    assert_eq!(exit.code(), 3);
    assert_eq!(
        messages,
        [
            "tug: the server is not running.",
            "Start it with: tug serve",
            "Or pass --auto-fallback to start claude without the pool while it is down.",
        ]
    );
    assert_eq!(setting.child_env(), None, "claude must not start");

    // Step 3: the parent's environment, with the timeout of the hold the
    // config file names, and no launch.
    let setting = Setting::new();
    fs::write(
        setting.home.join("config.toml"),
        "[pool]\nhold_seconds = 3600\n",
    )
    .unwrap();
    let (exit, messages) = setting.run(&["--auto-fallback", "-p", "x"]).await;
    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(
        messages,
        ["tug: the server is not running; starting claude without the pool (--auto-fallback)"]
    );
    assert_eq!(setting.child_args(), "-p\nx\n");
    let env = setting.child_env().unwrap();
    for (name, value) in &setting.vars {
        assert_eq!(env.get(name), Some(value), "{name}");
    }
    assert_eq!(
        env.get("API_TIMEOUT_MS").map(String::as_str),
        Some("3660000")
    );
    assert_eq!(env.get("HTTPS_PROXY"), None);

    // A config file that cannot be read leaves the timeout as it is.
    let setting = Setting::new();
    fs::write(
        setting.home.join("config.toml"),
        "[pool]\nhold_second = 3600\n",
    )
    .unwrap();
    let (exit, messages) = setting.run(&["-p", "x", "--auto-fallback"]).await;
    assert_eq!(exit, Exit::SUCCESS);
    // The file and its path come first.
    let config = setting.home.join("config.toml");
    assert_eq!(
        messages,
        [
            "tug: the server is not running; starting claude without the pool (--auto-fallback)"
                .to_owned(),
            format!(
                "tug: the config file {} does not pass its check: unknown key \
                 `pool.hold_second`; the nearest known key is `pool.hold_seconds`; \
                 API_TIMEOUT_MS is left as it is",
                config.display()
            ),
        ]
    );
    assert_eq!(setting.child_env().unwrap().get("API_TIMEOUT_MS"), None);
}

#[tokio::test]
async fn a_child_that_dies_within_20_seconds_prints_the_login_hint() {
    // A fast, failed exit prints the local-login hint unless the environment
    // already supplies its own API key or OAuth token.
    let cases = [
        (Some("1"), None, true),
        (Some("0"), None, false),
        (Some("1"), Some(("ANTHROPIC_API_KEY", "made-up-key")), false),
        (
            Some("1"),
            Some(("CLAUDE_CODE_OAUTH_TOKEN", "made-up-token")),
            false,
        ),
        (Some("1"), Some(("ANTHROPIC_API_KEY", "")), true),
    ];
    for (code, own_login, hint) in cases {
        let mut setting = Setting::new();
        setting.set("NO_PROXY", "");
        if let Some(code) = code {
            setting.set("TUG_TEST_EXIT", code);
        }
        if let Some((name, value)) = own_login {
            setting.set(name, value);
        }
        let _fake = Fake::start(
            &setting.state,
            answers(ClientMode::Mitm).replies(&setting.state),
        );
        let (exit, messages) = setting.run(&[]).await;
        assert_eq!(Some(exit.code().to_string().as_str()), code);
        let expected: &[&str] = if hint { &[LOGIN_HINT] } else { &[] };
        assert_eq!(messages, expected, "{code:?} {own_login:?}");
    }
}

#[tokio::test]
async fn a_missing_claude_is_named_and_its_launch_is_ended() {
    let mut setting = Setting::new();
    setting.set("PATH", "/usr/bin:/bin");
    let fake = Fake::start(
        &setting.state,
        answers(ClientMode::BaseUrl).replies(&setting.state),
    );
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(exit, Exit::FAILURE);
    assert_eq!(
        messages,
        ["Claude Code not found in PATH. Install it first."]
    );
    assert_eq!(fake.sent().ends(), [LaunchEnd::default()]);
}

#[tokio::test]
async fn a_launch_the_server_refuses_exits_1_and_starts_nothing() {
    let setting = Setting::new();
    let refusing = Answers {
        refuse_launch: true,
        ..answers(ClientMode::Mitm)
    };
    let fake = Fake::start(&setting.state, refusing.replies(&setting.state));
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(exit, Exit::FAILURE);
    assert_eq!(
        messages,
        [
            "tug: the server did not register the launch: the server refused the request: the \
             change could not be saved, so it was not made; the server's log says why",
            "The terminal that runs tug serve shows why.",
        ]
    );
    assert_eq!(setting.child_env(), None, "claude must not start");
    assert!(fake.sent().ends().is_empty());
}

#[tokio::test]
async fn a_server_that_stops_before_the_launch_is_registered_exits_3() {
    let setting = Setting::new();
    let stopping = Answers {
        stop_after_one: true,
        ..answers(ClientMode::Mitm)
    };
    let fake = Fake::start(&setting.state, stopping.replies(&setting.state));
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(exit, Exit::NOT_RUNNING);
    assert_eq!(
        messages,
        [
            "tug: the server stopped before the launch was registered.",
            "Start it with: tug serve",
        ]
    );
    assert_eq!(fake.sent().routes, ["GET /v1/server"]);
    assert_eq!(setting.child_env(), None, "claude must not start");
}

#[tokio::test]
async fn an_argument_before_the_dashes_that_is_no_flag_is_wrong_usage() {
    // Tug drops it. Tug says which one, made safe for the terminal, and starts
    // nothing.
    let setting = Setting::new();
    let fake = Fake::start(
        &setting.state,
        answers(ClientMode::Mitm).replies(&setting.state),
    );
    let (exit, messages) = setting.run(&["-p", "--mitm", "--", "x"]).await;
    assert_eq!(exit, Exit::USAGE);
    assert_eq!(
        messages,
        [
            "tug: \"-p\" comes before -- but is not a flag of tug claude. Write: tug claude \
             [flags] -- <arguments for claude>"
        ]
    );
    let (exit, messages) = setting.run(&["fix\u{1b}[2J it", "--"]).await;
    assert_eq!(exit, Exit::USAGE);
    assert_eq!(
        messages,
        [
            "tug: \"fix it\" comes before -- but is not a flag of tug claude. Write: tug claude \
             [flags] -- <arguments for claude>"
        ]
    );
    assert!(fake.sent().routes.is_empty(), "nothing is registered");
    assert_eq!(setting.child_env(), None, "claude must not start");
}

#[tokio::test]
async fn both_mode_flags_among_claudes_arguments_are_wrong_usage() {
    let setting = Setting::new();
    let (exit, messages) = setting.run(&["-p", "--mitm", "--no-mitm"]).await;
    assert_eq!(exit, Exit::USAGE);
    assert_eq!(messages, ["tug: choose either --mitm or --no-mitm"]);
    assert_eq!(setting.child_env(), None);
}

#[tokio::test]
async fn text_from_outside_is_made_safe_before_it_is_printed() {
    // A config path that would clear the screen and forge a line, named in
    // the fallback's warning: it cannot be read, being a folder.
    let mut setting = Setting::new();
    let odd = setting.home.join("odd\u{1b}[2J\ntug: forged");
    fs::create_dir(&odd).unwrap();
    setting.set("TUG_CONFIG", odd.to_str().unwrap());
    let (exit, messages) = setting.run(&["--auto-fallback"]).await;
    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(messages.len(), 2, "{messages:?}");
    let warning = &messages[1];
    assert!(
        warning.starts_with("tug: cannot read the config file "),
        "{warning}"
    );
    assert!(warning.contains("/odd tug: forged: "), "{warning}");
    assert!(!warning.contains('\u{1b}'), "{warning}");

    // No folder to name at all.

    let mut setting = Setting::new();
    for name in ["TUG_STATE_DIR", "HOME"] {
        setting.vars.remove(name);
    }
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(exit, Exit::FAILURE);
    assert_eq!(
        messages,
        [
            "tug: no path names the state folder: TUG_STATE_DIR, XDG_STATE_HOME and HOME are all \
          unset"
        ]
    );
}

const WITHOUT_POOL: &str =
    "tug: the server is not running; starting claude without the pool (--auto-fallback)";

#[tokio::test]
async fn auto_fallback_falls_back_within_600_ms_when_server_hangs() {
    let setting = Setting::new();
    let _fake = Fake::start(&setting.state, Replies::new().hang("GET /v1/server"));
    let started = Instant::now();
    let (exit, messages) = setting.run(&["--auto-fallback", "-p", "x"]).await;
    let elapsed = started.elapsed();

    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(messages, [WITHOUT_POOL]);
    assert!(
        elapsed >= Duration::from_millis(500) && elapsed < Duration::from_millis(2500),
        "expected ~600 ms fallback timeout, took {elapsed:?}"
    );
    assert_eq!(setting.child_args(), "-p\nx\n");
    assert_eq!(setting.child_env().unwrap().get("HTTPS_PROXY"), None);
}

#[tokio::test]
async fn auto_fallback_falls_back_within_600_ms_when_launch_registration_hangs() {
    let setting = Setting::new();
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .hang("POST /v1/launches");
    let _fake = Fake::start(&setting.state, replies);
    let started = Instant::now();
    let (exit, messages) = setting.run(&["--auto-fallback", "-p", "x"]).await;
    let elapsed = started.elapsed();

    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(messages, [WITHOUT_POOL]);
    assert!(
        elapsed >= Duration::from_millis(500) && elapsed < Duration::from_millis(2500),
        "expected ~600 ms fallback timeout on launch, took {elapsed:?}"
    );
    assert_eq!(setting.child_args(), "-p\nx\n");
    assert_eq!(setting.child_env().unwrap().get("HTTPS_PROXY"), None);
}

#[tokio::test]
async fn auto_fallback_falls_back_when_server_drops_connection_without_answering() {
    // Dropped connection on GET /v1/server (ClientError::NoAnswer).
    let setting = Setting::new();
    let _fake = Fake::start(&setting.state, Replies::new().silent("GET /v1/server"));
    let (exit, messages) = setting.run(&["--auto-fallback", "-p", "x"]).await;
    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(messages, [WITHOUT_POOL]);
    assert_eq!(setting.child_args(), "-p\nx\n");
    assert_eq!(setting.child_env().unwrap().get("HTTPS_PROXY"), None);

    // Dropped connection on POST /v1/launches (ClientError::NoAnswer).
    let setting = Setting::new();
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .silent("POST /v1/launches");
    let _fake = Fake::start(&setting.state, replies);
    let (exit, messages) = setting.run(&["--auto-fallback", "-p", "y"]).await;
    assert_eq!(exit, Exit::SUCCESS);
    assert_eq!(messages, [WITHOUT_POOL]);
    assert_eq!(setting.child_args(), "-p\ny\n");
    assert_eq!(setting.child_env().unwrap().get("HTTPS_PROXY"), None);

    // Without --auto-fallback, a dropped connection still fails with exit 1.
    let setting = Setting::new();
    let _fake = Fake::start(&setting.state, Replies::new().silent("GET /v1/server"));
    let (exit, messages) = setting.run(&["-p", "z"]).await;
    assert_eq!(exit, Exit::FAILURE);
    assert_eq!(
        messages,
        [
            "tug: cannot read the server's state: the server took the request and did not answer",
            "The terminal that runs tug serve shows why.",
        ]
    );
    assert_eq!(setting.child_env(), None, "claude must not start");
}

#[tokio::test]
async fn run_sends_launch_rule_strips_tc_acct_and_refuses_unknown_or_cordoned_pins() {
    use tug_protocol::{
        Account, AccountChoiceKind, AccountList, AccountState, ErrorCode, Plan, Provider, Quota,
        Text, Timestamp,
    };

    let make_acct = |id: u64, name: &str, cordoned: bool| Account {
        id,
        name: Text::new(name),
        provider: Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        priority: 0,
        disabled: false,
        current: id == 1,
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
        cordoned_at: cordoned.then(|| Timestamp::from_unix_millis(1_795_858_000_000).unwrap()),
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
    };
    let account_list = AccountList {
        accounts: vec![make_acct(1, "work", false), make_acct(2, "spare", true)],
        last_event: Text::new("e:1"),
    };

    // 1. TC_ACCT is converted to a launch rule and stripped from child env.
    let mut setting = Setting::new();
    setting.set("TC_ACCT", "work");
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .json("GET /v1/accounts", &account_list);
    let fake = Fake::start(&setting.state, replies);
    let (exit, _) = setting
        .run(&[
            "--profile",
            "main",
            "--hold-model",
            "fable",
            "--",
            "-p",
            "hi",
        ])
        .await;
    assert_eq!(exit, Exit::SUCCESS);
    let launches = fake.sent().launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].profile.as_deref(), Some("main"));
    let rule = launches[0].rule.as_ref().unwrap();
    assert_eq!(
        rule.accounts.as_ref().unwrap().kind,
        AccountChoiceKind::Only
    );
    assert_eq!(rule.accounts.as_ref().unwrap().accounts, [1]);
    assert_eq!(rule.model.as_ref().unwrap().patterns, ["*fable*"]);
    assert_eq!(setting.child_env().unwrap().get("TC_ACCT"), None);

    // 2. Unknown TC_ACCT refuses with exit 1 without printing the full raw token.
    let mut setting = Setting::new();
    setting.set("TC_ACCT", "sk-secret-raw-pin-value-12345");
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .json("GET /v1/accounts", &account_list);
    let _fake = Fake::start(&setting.state, replies);
    let (exit, messages) = setting.run(&[]).await;
    assert_eq!(exit, Exit::FAILURE);
    let joined = messages.join("\n");
    assert!(joined.contains("starts with \"sk\""), "{joined}");
    assert!(!joined.contains("secret-raw-pin-value-12345"), "{joined}");
    assert_eq!(setting.child_env(), None);

    // 3. Cordoned TC_ACCT refuses with exit 4 (CONFLICT).
    let mut setting = Setting::new();
    setting.set("TC_ACCT", "spare");
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .json("GET /v1/accounts", &account_list);
    let _fake = Fake::start(&setting.state, replies);
    let (exit, _) = setting.run(&[]).await;
    assert_eq!(exit, Exit::CONFLICT);

    // 4. Server 409 rule_overlap on POST /v1/launches exits 4.
    let setting = Setting::new();
    let replies = answers(ClientMode::Mitm)
        .replies(&setting.state)
        .json("GET /v1/accounts", &account_list)
        .problem(
            "POST /v1/launches",
            ErrorCode::RuleOverlap,
            Some("reserved"),
        );
    let _fake = Fake::start(&setting.state, replies);
    let (exit, _) = setting.run(&["--reserve", "work"]).await;
    assert_eq!(exit, Exit::CONFLICT);

    // 5. `tug claude --model claude-opus-5-5 -p hi` forwards `--model` to claude
    // without building an effect-less launch rule.
    let setting = Setting::new();
    let replies = answers(ClientMode::Mitm).replies(&setting.state);
    let fake = Fake::start(&setting.state, replies);
    let (exit, _) = setting
        .run(&["--model", "claude-opus-5-5", "-p", "hi"])
        .await;
    assert_eq!(exit, Exit::SUCCESS);
    let args = setting.child_args();
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        ["--model", "claude-opus-5-5", "-p", "hi"]
    );
    let launches: Vec<NewLaunch> = fake.sent().bodies("POST /v1/launches");
    assert!(launches[0].rule.is_none());

    // 6. `--for` without a rule effect and `--permanent` + `--for` exit 2.
    let setting = Setting::new();
    let replies = answers(ClientMode::Mitm).replies(&setting.state);
    let _fake = Fake::start(&setting.state, replies);
    let (exit, _) = setting.run(&["--for", "2h"]).await;
    assert_eq!(exit, Exit::USAGE);
    let (exit, _) = setting
        .run(&["--reserve", "work", "--permanent", "--for", "2h"])
        .await;
    assert_eq!(exit, Exit::USAGE);
}

#[tokio::test]
async fn codex_registers_codex_launch_and_sets_ssl_cert_and_base_url() {
    // 1. MITM mode: registers `Client::Codex`, sets `SSL_CERT_FILE` and
    // `NODE_EXTRA_CA_CERTS`, and clears `OPENAI_BASE_URL` / `CHATGPT_BASE_URL`.
    let mut setting = Setting::new();
    setting.set("OPENAI_BASE_URL", "http://stale.invalid");
    setting.set("CHATGPT_BASE_URL", "http://stale.invalid");
    let fake = Fake::start(
        &setting.state,
        answers(ClientMode::Mitm).replies(&setting.state),
    );
    let (exit, _) = setting.codex(&["--", "exec", "hello"]).await;
    assert_eq!(exit, Exit::SUCCESS);

    let launches = fake.sent().launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].client, Client::Codex);
    assert_eq!(launches[0].mode, ClientMode::Mitm);

    let env = setting.child_env().unwrap();
    let expected_ca = setting
        .state
        .join("ca")
        .join("ca.pem")
        .to_string_lossy()
        .into_owned();
    let expected_bundle = setting
        .state
        .join("ca")
        .join("ca-bundle.pem")
        .to_string_lossy()
        .into_owned();
    assert_eq!(env.get("SSL_CERT_FILE"), Some(&expected_bundle));
    assert_eq!(env.get("CODEX_CA_CERTIFICATE"), Some(&expected_bundle));
    assert_eq!(env.get("NODE_EXTRA_CA_CERTS"), Some(&expected_ca));
    assert_eq!(
        env.get("HTTPS_PROXY").map(String::as_str),
        Some(format!("http://tug:{TOKEN}@127.0.0.1:3457").as_str())
    );
    assert!(!env.contains_key("OPENAI_BASE_URL"));
    assert!(!env.contains_key("CHATGPT_BASE_URL"));
    assert_eq!(
        setting.child_args().lines().collect::<Vec<_>>(),
        ["--no-daemon", "exec", "hello"]
    );

    // 1b. Already passing `--no-daemon` or `--remote` does not inject a second flag.
    for extra in [
        &["--", "--no-daemon", "exec", "hi"][..],
        &["--", "--remote", "ws://127.0.0.1:9000"][..],
    ] {
        let setting = Setting::new();
        let _fake = Fake::start(
            &setting.state,
            answers(ClientMode::Mitm).replies(&setting.state),
        );
        let (exit, _) = setting.codex(extra).await;
        assert_eq!(exit, Exit::SUCCESS);
        assert_eq!(
            setting.child_args().lines().collect::<Vec<_>>(),
            &extra[1..]
        );
    }

    // 2. BaseUrl mode (`--no-mitm`): points `OPENAI_BASE_URL` and
    // `CHATGPT_BASE_URL` at `/tug-launch/<token><CODEX_PREFIX>`.
    let setting = Setting::new();
    let fake = Fake::start(
        &setting.state,
        answers(ClientMode::Mitm).replies(&setting.state),
    );
    let (exit, _) = setting.codex(&["--no-mitm", "--", "--version"]).await;
    assert_eq!(exit, Exit::SUCCESS);

    let launches = fake.sent().launches();
    assert_eq!(launches[0].client, Client::Codex);
    assert_eq!(launches[0].mode, ClientMode::BaseUrl);
    assert_eq!(
        setting.child_args().lines().collect::<Vec<_>>(),
        ["--version"]
    );

    let env = setting.child_env().unwrap();
    let expected_url = format!(
        "http://127.0.0.1:3457/tug-launch/{TOKEN}{}",
        tug_providers::CODEX_PREFIX
    );
    assert_eq!(env.get("OPENAI_BASE_URL"), Some(&expected_url));
    assert_eq!(env.get("CHATGPT_BASE_URL"), Some(&expected_url));
    assert!(!env.contains_key("SSL_CERT_FILE"));
}

#[tokio::test]
async fn codex_auto_fallback_starts_directly_when_server_is_down() {
    let setting = Setting::new();
    let (exit, messages) = setting.codex(&["--auto-fallback", "--", "--help"]).await;
    assert_eq!(exit, Exit::SUCCESS, "{messages:?}");
    let env = setting.child_env().unwrap();
    assert!(!env.contains_key("HTTPS_PROXY"));
    assert!(!env.contains_key("SSL_CERT_FILE"));
    assert_eq!(setting.child_args().lines().collect::<Vec<_>>(), ["--help"]);
}
