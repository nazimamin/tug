//! A Claude Code session's title, read from the files Claude Code keeps for
//! it.
//!
//! Claude Code keeps each session under `<config>/projects/<slug>/`, where the
//! slug comes from the session's folder. A `/rename` writes
//! `<session-id>/custom-title.json` and appends a `custom-title` record to the
//! transcript `<session-id>.jsonl`, and Claude Code appends its own `ai-title`
//! records as it names the session. The proxy does not know a session's folder,
//! so the caller lists the projects folder and tries each project in turn. This
//! module builds the paths and parses the bytes. File I/O stays in the caller.

use std::path::{Path, PathBuf};

use serde_json::Value;
use tug_domain::{SessionId, Text};

/// How much of a transcript's end is read. The last title record sat within
/// 32.7 KB of the end at p99 and 46.3 KB at most, across 218 transcripts.
pub const TRANSCRIPT_TAIL: u64 = 64 * 1024;

/// A transcript line is read only when it holds this.
const TITLE_MARKER: &[u8] = b"-title\"";

/// The files that can hold a session's title under one project folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleFiles {
    sidecar: PathBuf,
    transcript: PathBuf,
}

impl TitleFiles {
    /// The files of `session` under `project`, a folder of the projects folder,
    /// or `None` unless the session ID is a UUID. Claude Code sends a UUID, and
    /// anything else never reaches the file system, where a `..` would lead out
    /// of the projects folder.
    #[must_use]
    pub fn new(project: &Path, session: &SessionId) -> Option<TitleFiles> {
        let id = session.as_str();
        // `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`, in
        // any case.
        if !crate::identity::is_uuid(id.as_bytes()) {
            return None;
        }
        Some(TitleFiles {
            sidecar: project.join(id).join("custom-title.json"),
            transcript: project.join(format!("{id}.jsonl")),
        })
    }

    /// `<session-id>/custom-title.json`, written by `/rename`. Read it whole
    /// with [`read_sidecar`]. It takes precedence over the transcript.
    #[must_use]
    pub fn sidecar(&self) -> &Path {
        &self.sidecar
    }

    /// `<session-id>.jsonl`. Read its last [`TRANSCRIPT_TAIL`] bytes with
    /// [`read_transcript_tail`].
    #[must_use]
    pub fn transcript(&self) -> &Path {
        &self.transcript
    }
}

/// The folder that holds a folder for each project: `<config>/projects`, where
/// `config_dir` is Claude Code's configuration folder, `~/.claude` unless
/// `CLAUDE_CONFIG_DIR` names another.
#[must_use]
pub fn projects_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("projects")
}

/// The title in a sidecar's bytes: its `customTitle`, cleaned, or `None` when
/// the file is not JSON or the title is empty once cleaned.
#[must_use]
pub fn read_sidecar(bytes: &[u8]) -> Option<Text> {
    let record: Value = serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()?;
    clean(record.get("customTitle"))
}

/// Reads a session title from the trailing bytes of a transcript.
///
/// `from_start` indicates whether `tail` begins at byte 0 of the file. When
/// `false`, the first line is a partial fragment and is skipped.
///
/// Lines are scanned from the end backward. Any `custom-title` record in the
/// tail takes precedence. Otherwise the last `ai-title` record is returned.
/// Titles are sanitized through [`Text`], which also caps them at 200
/// characters.
#[must_use]
pub fn read_transcript_tail(tail: &[u8], from_start: bool) -> Option<Text> {
    let mut lines = tail.split(|&b| b == b'\n');
    if !from_start {
        lines.next();
    }
    let mut generated = None;
    for line in lines.rev() {
        if line.first() != Some(&b'{') || !crate::request::contains(line, TITLE_MARKER) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&String::from_utf8_lossy(line)) else {
            continue;
        };
        match record.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if let Some(typed) = clean(record.get("customTitle")) {
                    return Some(typed);
                }
            }
            Some("ai-title") if generated.is_none() => generated = clean(record.get("aiTitle")),
            Some(_) | None => {}
        }
    }
    generated
}

/// Extracts and sanitizes a string value for display, returning `None` when
/// absent or empty after cleaning.
fn clean(value: Option<&Value>) -> Option<Text> {
    Text::new(value?.as_str()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "7fc09547-5aee-43e7-ac7d-a48246fb367a";

    fn record(kind: &str, key: &str, value: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({ "type": kind, key: value, "sessionId": SID })
        )
    }

    fn custom(value: &str) -> String {
        record("custom-title", "customTitle", value)
    }

    fn ai(value: &str) -> String {
        record("ai-title", "aiTitle", value)
    }

    fn noise(n: usize) -> String {
        format!(
            "{}\n",
            serde_json::json!({ "type": "user", "message": { "content": "x".repeat(n) } })
        )
    }

    fn title(transcript: &str) -> Option<String> {
        read_transcript_tail(transcript.as_bytes(), true).map(|title| title.to_string())
    }

    /// The proxy's tail: the last `TRANSCRIPT_TAIL` bytes of `transcript`, or a
    /// smaller window as its tests set one.
    fn windowed(transcript: &str, window: usize) -> Option<String> {
        let start = transcript.len().saturating_sub(window);
        read_transcript_tail(&transcript.as_bytes()[start..], start == 0)
            .map(|title| title.to_string())
    }

    #[test]
    fn titles_are_parsed_correctly() {
        // The cases on reading.
        assert_eq!(
            read_sidecar(br#"{"customTitle":"adv-review-rewrite"}"#)
                .unwrap()
                .as_str(),
            "adv-review-rewrite"
        );
        assert_eq!(read_sidecar(b"{not json"), None);
        assert_eq!(read_sidecar(br#"{"customTitle":"   "}"#), None);
        let whole = [
            (
                ai("generated") + &custom("typed by hand"),
                Some("typed by hand"),
            ),
            (
                custom("typed by hand") + &ai("generated"),
                Some("typed by hand"),
            ),
            (
                noise(50) + &ai("Adversarial review system refactor"),
                Some("Adversarial review system refactor"),
            ),
            (
                ai("first guess") + &noise(100) + &ai("second guess"),
                Some("second guess"),
            ),
            (noise(200), None),
        ];
        for (transcript, want) in whole {
            assert_eq!(title(&transcript).as_deref(), want);
        }
        assert_eq!(windowed(&(ai("long ago") + &noise(4000)), 1024), None);
        assert_eq!(
            windowed(&(noise(4000) + &ai("after the cut")), 1024).as_deref(),
            Some("after the cut")
        );
    }

    #[test]
    fn control_characters_in_a_title_become_spaces() {
        let sidecar = serde_json::json!({ "customTitle": "adv\u{1b}[31m-review\r\nrewrite\u{0}\u{7f}\u{9b}!" }).to_string();
        assert_eq!(
            read_sidecar(sidecar.as_bytes()).unwrap().as_str(),
            "adv -review rewrite !"
        );
        assert_eq!(
            title(&(custom("\u{1b}\u{1b}\n") + &ai("\tgenerated\t"))).as_deref(),
            Some("generated")
        );
    }

    #[test]
    fn only_a_uuid_session_reaches_a_path() {
        let project = Path::new("/projects/-Volumes-Code-district");
        let files = TitleFiles::new(project, &SessionId::try_from(SID).unwrap()).unwrap();
        assert_eq!(files.sidecar(), project.join(SID).join("custom-title.json"));
        assert_eq!(files.transcript(), project.join(format!("{SID}.jsonl")));
        let upper = SID.to_uppercase();
        assert!(TitleFiles::new(project, &SessionId::try_from(upper.as_str()).unwrap()).is_some());
        for bad in [
            "sess-1",
            "..",
            "7fc09547-5aee-43e7-ac7d-a48246fb367a-1",
            "7fc09547_5aee-43e7-ac7d-a48246fb367a",
        ] {
            assert!(
                TitleFiles::new(project, &SessionId::try_from(bad).unwrap()).is_none(),
                "{bad}"
            );
        }
        assert_eq!(
            projects_dir(Path::new("/home/u/.claude")),
            Path::new("/home/u/.claude/projects")
        );
    }
}
