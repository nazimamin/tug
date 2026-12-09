//! The problem every reply that is not 2xx carries.

use tug_protocol::{ErrorCode, Problem, Text};

use crate::{Reply, line, reply, shape};

pub fn config_invalid() -> Problem {
    Problem::new(
        ErrorCode::ConfigInvalid,
        Some(Text::new(
            "`pool.switch_threshold` must be a number above 0 and at most 1",
        )),
    )
}

pub fn shapes() {
    shape(
        &Problem::new(
            ErrorCode::NameTaken,
            Some(Text::new("account 1795858200001")),
        ),
        r#"{
  "status": 409,
  "code": "name_taken",
  "title": "an account has this name",
  "detail": "account 1795858200001"
}"#,
    );
    shape(
        &Problem::new(ErrorCode::NotFound, None),
        r#"{
  "status": 404,
  "code": "not_found",
  "title": "no such route; check the path"
}"#,
    );
    shape(
        &Problem::new(ErrorCode::MethodNotAllowed, None),
        r#"{
  "status": 405,
  "code": "method_not_allowed",
  "title": "the path does not take this method; the Allow header names those it takes"
}"#,
    );
    shape(
        &config_invalid(),
        r#"{
  "status": 409,
  "code": "config_invalid",
  "title": "the config file does not pass its check; the detail says why",
  "detail": "`pool.switch_threshold` must be a number above 0 and at most 1"
}"#,
    );
    line(
        &Problem::new(
            ErrorCode::ConfigLocked,
            Some(Text::new("/home/me/.config/tug/config.toml.lock")),
        ),
        r#"{"status":423,"code":"config_locked","title":"another program holds the config file's lock; the detail names the lock file","detail":"/home/me/.config/tug/config.toml.lock"}"#,
    );
    line(
        &Problem::new(ErrorCode::UnknownSignIn, None),
        r#"{"status":404,"code":"unknown_sign_in","title":"no sign-in has this ID; one that ended more than ten minutes ago is forgotten"}"#,
    );
}

pub fn replies() -> Vec<Reply> {
    vec![reply("problem", &config_invalid())]
}
