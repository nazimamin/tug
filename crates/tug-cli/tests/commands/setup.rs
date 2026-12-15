//! End-to-end CLI tests for `tug setup`.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;

use tug_cli::Exit;
use tug_protocol::{
    Account, AccountList, AuthKind, DistributionMode, Login, Provider, SettingsChanged, Timestamp,
};
use tug_providers::{CODEX_CONFIG_DIR, CONFIG_IN_HOME};

use crate::actions::settings;
use crate::fake::Replies;
use crate::replies::{accounts, plain, server, text};
use crate::support::{Streams, World};

const SETUP_API_SECRET: &str = "sk-ant-api03-SETUP-TEST-SECRET-99999";

fn make_fake_cli(dir: &std::path::Path, name: &str) {
    let bin = dir.join(name);
    fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
}

fn api_key_account(name: &str) -> Account {
    Account {
        id: 1_795_858_200_055,
        name: text(name),
        provider: Provider::Anthropic,
        auth_kind: AuthKind::ApiKey,
        priority: 100,
        login: Some(Login {
            expires_at: Timestamp::from_unix_millis(0).unwrap(),
            refresh_expires_at: None,
            renewed_at: None,
            renewable: false,
            long_lived: false,
            held_until: None,
            unsaved: false,
        }),
        ..plain(1_795_858_200_055, name, 100)
    }
}

#[tokio::test]
async fn setup_refuses_non_interactive_stdin() {
    let world = World::new();
    let ran = world.run(&["setup"]).await;
    assert_eq!(ran.exit, Exit::USAGE, "{ran:?}");
    assert!(
        ran.err
            .iter()
            .any(|line| line.contains("requires an interactive terminal")),
        "{:?}",
        ran.err
    );
    assert!(
        ran.err
            .iter()
            .any(|line| line.contains("tug service install")),
        "{:?}",
        ran.err
    );
}

#[tokio::test]
async fn setup_online_installs_integrations_sets_adaptive_and_is_idempotent() {
    let mut world = World::new();
    let bin = world.home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    make_fake_cli(&bin, "claude");
    make_fake_cli(&bin, "codex");
    world.set("PATH", bin.to_str().unwrap());
    world.set("SHELL", "/bin/zsh");

    let mut srv = server();
    srv.distribute_mode = DistributionMode::Off;
    let mut edited = settings();
    edited.pool.distribute_sessions = DistributionMode::Adaptive;
    let changed = SettingsChanged {
        settings: edited,
        dropped: Vec::new(),
        accounts: Vec::new(),
    };
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &srv)
            .json("GET /v1/accounts", &accounts())
            .json("PATCH /v1/settings", &changed),
    );

    // 1. Agents (keep both detected), 2. Server (keep manual), 3. Accounts (Done),
    // 4. Integrations (keep all 3), 5. Distribution (Adaptive).
    let streams = Streams::default();
    let ran = world
        .run_typing(&["setup"], Cursor::new("\n\n\n\n\n"), true, &streams, false)
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");

    let zshrc = fs::read_to_string(world.home.join(".zshrc")).unwrap();
    assert!(zshrc.contains("# tug alias"), "{zshrc}");
    assert!(zshrc.contains("alias claude="), "{zshrc}");
    assert!(zshrc.contains("alias codex="), "{zshrc}");

    let claude_settings =
        fs::read_to_string(world.home.join(CONFIG_IN_HOME).join("settings.json")).unwrap();
    assert!(
        claude_settings.contains("tug statusline"),
        "{claude_settings}"
    );
    assert!(
        claude_settings.contains("tug hook stop"),
        "{claude_settings}"
    );

    let codex_hooks =
        fs::read_to_string(world.home.join(CODEX_CONFIG_DIR).join("hooks.json")).unwrap();
    assert!(codex_hooks.contains("tug hook stop"), "{codex_hooks}");

    assert!(
        world
            .home
            .join(CONFIG_IN_HOME)
            .join("skills/switch/SKILL.md")
            .is_file()
    );
    assert!(
        world
            .home
            .join(CODEX_CONFIG_DIR)
            .join("skills/switch/SKILL.md")
            .is_file()
    );
    assert!(
        world
            .home
            .join(CODEX_CONFIG_DIR)
            .join("skills/switch/agents/openai.yaml")
            .is_file()
    );
    assert!(
        fake.sent().routes.iter().any(|r| r == "PATCH /v1/settings"),
        "{:?}",
        fake.sent().routes
    );
    assert!(ran.out.contains("Tug is ready."), "{}", ran.out);
    assert!(
        ran.out.contains("Reload your shell:  source "),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("Launch your agent:  claude  /  codex"),
        "{}",
        ran.out
    );

    // Re-running `tug setup` detects already-installed integrations cleanly.
    let streams_again = Streams::default();
    let again = world
        .run_typing(
            &["setup"],
            Cursor::new("\n\n\n\n\n"),
            true,
            &streams_again,
            false,
        )
        .await;
    assert_eq!(again.exit, Exit::SUCCESS, "{again:?}");
    assert!(
        again
            .err
            .iter()
            .any(|line| line.contains("(already installed)")),
        "{:?}",
        again.err
    );
    assert_eq!(
        fs::read_to_string(world.home.join(".zshrc")).unwrap(),
        zshrc
    );
    assert!(
        !again.out.contains("Reload your shell:"),
        "should not prompt to reload already-installed aliases:\n{}",
        again.out
    );
}

#[tokio::test]
async fn setup_offline_manual_mode_configures_selected_integrations_and_handoff() {
    let mut world = World::new();
    world.set("SHELL", "/opt/homebrew/bin/fish");

    // 1. Agents: Claude only (1), 2. Server: Manual (2), 3. Integrations: aliases + skill (1,3).
    let streams = Streams::default();
    let ran = world
        .run_typing(
            &["setup"],
            Cursor::new("1\n2\n1,3\n"),
            true,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");

    let fish_cfg = world.home.join(".config/fish/conf.d/tug.fish");
    let fish = fs::read_to_string(&fish_cfg).unwrap();
    assert!(fish.contains("alias claude '"), "{fish}");
    assert!(!fish.contains("alias codex"), "{fish}");
    assert!(
        world
            .home
            .join(CONFIG_IN_HOME)
            .join("skills/switch/SKILL.md")
            .is_file()
    );
    assert!(
        !world
            .home
            .join(CONFIG_IN_HOME)
            .join("settings.json")
            .exists()
    );
    assert!(
        ran.out.contains("Start the proxy:    tug serve"),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("fish auto-loads conf.d/tug.fish"),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("Launch your agent:  claude"),
        "{}",
        ran.out
    );
}

#[tokio::test]
async fn setup_adds_api_key_in_process_without_stealing_stdin_or_leaking_secret() {
    let mut world = World::new();
    world.set("SHELL", "/bin/bash");

    let empty = AccountList {
        accounts: Vec::new(),
        last_event: text("7f3a09c2:1"),
    };
    let created = api_key_account("api-1");
    let fake = world.serve(
        Replies::new()
            .json("GET /v1/server", &server())
            .json("GET /v1/accounts", &empty)
            .status("POST /v1/accounts", 201, &created),
    );

    // 1. Agents: Claude only (default), 2. Server: keep manual (default),
    // 3. Account menu: 2 (Add an Anthropic API key), 4. Secret key line,
    // 5. Account menu: 4 (Skip/Done since fake GET stays empty), 6. Integrations: none.
    let input = format!("\n\n2\n{SETUP_API_SECRET}\n4\nnone\n");
    let streams = Streams::default();
    let ran = world
        .run_typing(&["setup"], Cursor::new(input), true, &streams, false)
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(
        fake.sent().routes.iter().any(|r| r == "POST /v1/accounts"),
        "{:?}",
        fake.sent().routes
    );
    assert!(!ran.out.contains(SETUP_API_SECRET), "{}", ran.out);
    assert!(!ran.both.contains(SETUP_API_SECRET), "{}", ran.both);
    assert!(
        ran.out.contains("Launch your agent:  tug claude"),
        "{}",
        ran.out
    );
}

#[tokio::test]
async fn setup_cancel_exits_cleanly_without_modifying_files() {
    let mut world = World::new();
    world.set("SHELL", "/bin/zsh");

    let streams = Streams::default();
    let ran = world
        .run_typing(&["setup"], Cursor::new("q\n"), true, &streams, false)
        .await;
    assert_eq!(ran.exit, Exit::FAILURE, "{ran:?}");
    assert!(
        ran.err.iter().any(|line| line.contains("Setup cancelled")),
        "{:?}",
        ran.err
    );
    assert!(!world.home.join(".zshrc").exists());
    assert!(!world.home.join(CONFIG_IN_HOME).exists());
}

#[tokio::test]
async fn setup_reprompts_when_no_agent_selected() {
    let mut world = World::new();
    world.set("SHELL", "/bin/zsh");

    // 1. Agents: "none" (re-prompts), then "1" (Claude Code),
    // 2. Server: "2" (Manual), 3. Integrations: "none".
    let streams = Streams::default();
    let ran = world
        .run_typing(
            &["setup"],
            Cursor::new("none\n1\n2\nnone\n"),
            true,
            &streams,
            false,
        )
        .await;
    assert_eq!(ran.exit, Exit::SUCCESS, "{ran:?}");
    assert!(
        ran.err
            .iter()
            .any(|line| line.contains("Select at least one coding agent")),
        "{:?}",
        ran.err
    );
}
