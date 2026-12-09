//! A launch: `POST /v1/launches` and `POST /v1/launches/{id}/end`.

use std::path::PathBuf;

use tug_core::{Exit, Registered};
use tug_protocol::{Client, ClientMode, ErrorCode, Launch, LaunchEnd, NewLaunch, Secret, Text};

use super::unsupported;
use crate::reply::Refused;

/// `POST /v1/launches`: the launch to register.
pub(crate) fn new_launch(new: NewLaunch) -> Result<tug_core::NewLaunch, Refused> {
    let NewLaunch {
        client,
        cwd,
        pid,
        mode,
        claude_config_dir,
        profile,
        rule,
    } = new;
    let client = match client {
        Client::ClaudeCode => tug_core::Client::ClaudeCode,
        Client::Codex => tug_core::Client::Codex,
        _ => return Err(unsupported("this server does not start that client")),
    };
    let mode = match mode {
        ClientMode::Mitm => tug_core::ClientMode::Mitm,
        ClientMode::BaseUrl => tug_core::ClientMode::BaseUrl,
        ClientMode::Unknown | _ => return Err(unsupported("this server does not know that mode")),
    };
    let profile = profile
        .as_deref()
        .map(super::rules::profile_name)
        .transpose()?;
    let rule = rule.map(super::rules::launch_rule).transpose()?;
    Ok(tug_core::NewLaunch {
        client,
        cwd: launch_path("cwd", cwd)?,
        pid,
        mode,
        claude_config_dir: claude_config_dir
            .map(|dir| launch_path("claude_config_dir", dir))
            .transpose()?,
        profile,
        rule,
    })
}

/// A path of a launch as the caller gives it, which must be absolute and
/// hold no control character, or a 400 that names its `field`. The text is
/// from outside: the core's title job reads files under
/// `claude_config_dir`, and the session list prints `cwd`.
fn launch_path(field: &str, text: String) -> Result<PathBuf, Refused> {
    let path = PathBuf::from(&text);
    if path.is_absolute() && !text.chars().any(char::is_control) {
        return Ok(path);
    }
    let detail = format!("`{field}` must be an absolute path with no control character");
    Err(Refused::new(
        ErrorCode::BadRequest,
        Some(Text::new(&detail)),
    ))
}

/// The reply of `POST /v1/launches`: the one reply that holds a secret,
/// the launch's token, given this once.
pub(crate) fn launch(registered: &Registered) -> Launch {
    Launch {
        id: u64::from(registered.launch),
        token: Secret::new(registered.token.as_str()),
    }
}

/// `POST /v1/launches/{id}/end`: how the client ended.
pub(crate) fn exit(end: LaunchEnd) -> Exit {
    Exit {
        code: end.exit_code,
        signal: end.signal,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    use super::*;

    /// Launch paths (`cwd` and `claude_config_dir`) must be absolute and free
    /// of control characters, or the request is rejected with `400 bad_request`
    /// naming the offending field.
    #[test]
    fn a_launch_path_is_absolute_with_no_control_character() {
        let launch = |cwd: &str, config: Option<&str>| NewLaunch {
            client: Client::ClaudeCode,
            cwd: cwd.to_owned(),
            pid: 1,
            mode: ClientMode::Mitm,
            claude_config_dir: config.map(str::to_owned),
            profile: None,
            rule: None,
        };
        assert!(new_launch(launch("/work/tug", None)).is_ok());
        assert!(new_launch(launch("/work/tug", Some("/home/me/.claude"))).is_ok());
        let refused = [
            (launch("work/tug", None), "cwd"),
            (launch("", None), "cwd"),
            (launch("/work/\u{1b}[2Jtug", None), "cwd"),
            (launch("/work/tug\n", None), "cwd"),
            (launch("/work/tug", Some("../.claude")), "claude_config_dir"),
            (launch("/work/tug", Some("")), "claude_config_dir"),
            (
                launch("/work/tug", Some("/home/me/\u{7}.claude")),
                "claude_config_dir",
            ),
        ];
        for (new, field) in refused {
            let Err(refused) = new_launch(new) else {
                panic!("taken: {field}");
            };
            let detail = format!("`{field}` must be an absolute path with no control character");
            assert_eq!(
                refused,
                Refused::new(ErrorCode::BadRequest, Some(Text::new(&detail)))
            );
            assert_eq!(refused.into_response().status(), StatusCode::BAD_REQUEST);
        }
    }
}
