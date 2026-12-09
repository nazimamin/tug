//! `POST /v1/launches` and `POST /v1/launches/{id}/end`.

use tug_protocol::{Client, ClientMode, Launch, LaunchEnd, NewLaunch, Secret};

use crate::{LAUNCH_TOKEN, Reply, reply, shape};

pub fn launch() -> Launch {
    Launch {
        id: 1_795_858_200_004,
        token: Secret::new(LAUNCH_TOKEN),
    }
}

pub fn shapes() {
    shape(
        &NewLaunch {
            client: Client::ClaudeCode,
            cwd: "/work/tug".to_owned(),
            pid: 4242,
            mode: ClientMode::BaseUrl,
            claude_config_dir: Some("/home/me/.claude-work".to_owned()),
            profile: None,
            rule: None,
        },
        r#"{
  "client": "claude-code",
  "cwd": "/work/tug",
  "pid": 4242,
  "mode": "base-url",
  "claude_config_dir": "/home/me/.claude-work"
}"#,
    );
    shape(
        &launch(),
        &format!("{{\n  \"id\": 1795858200004,\n  \"token\": \"{LAUNCH_TOKEN}\"\n}}"),
    );
    shape(
        &LaunchEnd {
            exit_code: Some(0),
            signal: None,
        },
        "{\n  \"exit_code\": 0,\n  \"signal\": null\n}",
    );
    shape(
        &LaunchEnd {
            exit_code: None,
            signal: Some(15),
        },
        "{\n  \"exit_code\": null,\n  \"signal\": 15\n}",
    );
}

/// A newer server adds; an older one lacks what a newer field would hold.
pub fn a_newer_and_an_older_launch_read() {
    let launch: Launch =
        serde_json::from_str(r#"{"id":7,"token":"t","rules":[],"expires_at":null}"#).unwrap();
    assert_eq!(launch.id, 7);
    let end: LaunchEnd = serde_json::from_str("{}").unwrap();
    assert_eq!(end, LaunchEnd::default());
}

pub fn replies() -> Vec<Reply> {
    vec![reply("launch", &launch())]
}
