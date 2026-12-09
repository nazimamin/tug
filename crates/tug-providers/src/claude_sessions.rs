//! Claude Code's per-process session metadata files.
//!
//! When a user starts Claude Code outside `tug claude`, Claude Code writes a JSON
//! record naming its PID, session ID, working folder, and start timestamp under
//! `<claude_config_dir>/sessions/<pid>.json`. This module builds the folder
//! path and parses the bytes. File I/O stays in the caller so this crate never
//! touches disk.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tug_domain::{SessionId, Text, Time};

/// Metadata read from one `<claude_config_dir>/sessions/<pid>.json` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSession {
    session: SessionId,
    pid: u32,
    folder: Option<Text>,
    started_at: Option<Time>,
}

impl ProcessSession {
    /// The session ID recorded in the file.
    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    /// The Claude Code process ID recorded in the file.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The session's working folder, cleaned through [`Text`].
    #[must_use]
    pub fn folder(&self) -> Option<&Text> {
        self.folder.as_ref()
    }

    /// When the session process started, if recorded in the file.
    #[must_use]
    pub fn started_at(&self) -> Option<Time> {
        self.started_at
    }
}

/// The folder where Claude Code writes one JSON file per running process:
/// `<config>/sessions`, where `config_dir` is `~/.claude` unless
/// `CLAUDE_CONFIG_DIR` names another.
#[must_use]
pub fn sessions_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("sessions")
}

/// Parses one `<config>/sessions/<pid>.json` file's bytes, returning `None`
/// when the JSON is malformed, lacks a valid `sessionId`/`session_id`, or
/// lacks a positive `pid`.
#[must_use]
pub fn read_process_session(bytes: &[u8]) -> Option<ProcessSession> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let raw_session = value
        .get("sessionId")
        .or_else(|| value.get("session_id"))
        .and_then(Value::as_str)?;
    let session = SessionId::try_from(raw_session).ok()?;
    let pid_u64 = value.get("pid").and_then(Value::as_u64)?;
    let pid = u32::try_from(pid_u64).ok().filter(|&p| p > 0)?;
    let folder = value
        .get("cwd")
        .or_else(|| value.get("folder"))
        .and_then(Value::as_str)
        .and_then(Text::new);
    let started_at = value
        .get("startedAt")
        .or_else(|| value.get("started_at"))
        .and_then(Value::as_i64)
        .filter(|&ms| ms > 0)
        .map(Time::from_millis);
    Some(ProcessSession {
        session,
        pid,
        folder,
        started_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_camel_and_snake_case_session_records() {
        let camel = br#"{"pid":4210,"sessionId":"0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b","cwd":"/Users/dev/app","startedAt":1700000000123}"#;
        let parsed = read_process_session(camel).unwrap();
        assert_eq!(parsed.pid(), 4210);
        assert_eq!(
            parsed.session().as_str(),
            "0f6b7f2a-1c3d-4e5f-8a9b-0c1d2e3f4a5b"
        );
        assert_eq!(parsed.folder().map(Text::as_str), Some("/Users/dev/app"));
        assert_eq!(
            parsed.started_at(),
            Some(Time::from_millis(1_700_000_000_123))
        );

        let snake = br#"{"pid":99,"session_id":"sess-1","folder":"/tmp/work"}"#;
        let parsed2 = read_process_session(snake).unwrap();
        assert_eq!(parsed2.pid(), 99);
        assert_eq!(parsed2.session().as_str(), "sess-1");
        assert_eq!(parsed2.folder().map(Text::as_str), Some("/tmp/work"));
        assert_eq!(parsed2.started_at(), None);
    }

    #[test]
    fn rejects_invalid_or_incomplete_records() {
        assert!(read_process_session(b"not json").is_none());
        assert!(read_process_session(br#"{"pid":0,"sessionId":"s1"}"#).is_none());
        assert!(read_process_session(br#"{"pid":12,"sessionId":"bad/id"}"#).is_none());
        assert!(read_process_session(br#"{"sessionId":"s1"}"#).is_none());
        assert_eq!(
            sessions_dir(Path::new("/tmp/claude")),
            PathBuf::from("/tmp/claude/sessions")
        );
    }
}
