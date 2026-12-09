//! Live activity feed state and optional `0600` append-only activity log writer.
//!
//! Tracks currently in-flight requests alongside a newest-first ring of up to
//! [`MAX_ENTRIES`] completed requests and operational notices, optionally
//! mirroring sanitized lines to `--activity-log FILE`.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use tug_protocol::{Provider, Text};

use crate::error::Error;
use crate::text::{
    cache_usage_label, format_hhmmss, format_model_paren, sanitize_line, short_session_id,
};

/// Maximum finished activity entries retained in memory.
pub const MAX_ENTRIES: usize = 200;
const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

/// One request currently in flight, keyed by `flight_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveFlight {
    /// Monotonic flight ID matching `RequestStarted` and `RequestFinished`.
    pub flight_id: u64,
    /// Sequence number of the `RequestStarted` event in the current server run,
    /// when known, used to prune orphaned flights once the server reports zero
    /// requests in flight at or past this sequence.
    pub started_seq: Option<u64>,
    /// When the flight began (Unix milliseconds).
    pub started_ms: i64,
    /// Provider serving the request.
    pub provider: Provider,
    /// Assigned account ID, if known.
    pub account_id: Option<u64>,
    /// Assigned account display name, if known.
    pub account_name: Option<String>,
    /// Session ID, if known.
    pub session_id: Option<String>,
    /// Model ID, if known.
    pub model: Option<String>,
    /// Reasoning effort, if known.
    pub effort: Option<String>,
    /// HTTP method (`POST`, `GET`, etc.).
    pub method: String,
    /// Request path.
    pub path: String,
    /// Whether routed via an explicit pin.
    pub pinned: bool,
}

/// What a notice in the feed is about, which picks its glyph and color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Neutral informational notice.
    Info,
    /// Positive confirmation or recovery.
    Good,
    /// Warning (lag, refusal).
    Warn,
    /// Error.
    Error,
    /// Traffic moved to another account.
    Move,
    /// An account rests after a rate limit.
    Rest,
    /// An account or a window is full, or refused a model.
    Full,
}

/// One completed row in the Activity pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Timestamp (Unix milliseconds).
    pub at_ms: i64,
    /// Structured entry payload.
    pub kind: Kind,
}

/// Structured content of a finished Activity pane row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Completed upstream request.
    Request(RequestRow),
    /// Pool or TUI operational notice.
    Notice {
        /// Visual severity.
        level: NoticeLevel,
        /// Sanitized message text.
        message: String,
    },
}

/// Structured fields of a completed request row in the Activity pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRow {
    /// Provider that served the request.
    pub provider: Provider,
    /// Account ID, when assigned.
    pub account_id: Option<u64>,
    /// Account display name, when known.
    pub account_name: Option<String>,
    /// Session ID, when present.
    pub session_id: Option<String>,
    /// HTTP method.
    pub method: String,
    /// Request path.
    pub path: String,
    /// Model ID, when present.
    pub model: Option<String>,
    /// Effort tag, when present.
    pub effort: Option<String>,
    /// Whether pinned.
    pub pinned: bool,
    /// HTTP status code.
    pub status: u16,
    /// Sanitized upstream error type (<= 32 chars).
    pub error_type: Option<String>,
    /// Elapsed milliseconds.
    pub duration_ms: u64,
    /// Prompt-cache read tokens.
    pub cache_read_tokens: u64,
    /// Prompt-cache write tokens.
    pub cache_write_tokens: u64,
    /// Uncached input tokens.
    pub input_tokens: u64,
}

/// Append-only `0600` activity log file writer (`--activity-log FILE`).
///
/// Writes plain timestamped lines (`HH:MM:SS  <safe>\n`) naming accounts by
/// numeric ID (`acct#<id>`) only. Tokens, keys, email addresses, and account
/// names are never written.
#[derive(Debug)]
pub struct LogFile {
    file: File,
}

impl LogFile {
    /// Opens `path` append-only with `0600` permissions (creating missing parent
    /// directories at `0700` and tightening an existing file to `0600`).
    ///
    /// # Errors
    ///
    /// [`Error::ActivityLog`] if the parent directory or file cannot be created,
    /// opened, or chmodded.
    pub fn open(path: &Path) -> Result<Self, Error> {
        open_file(path)
            .map(|file| Self { file })
            .map_err(|source| Error::ActivityLog {
                path: path.to_owned(),
                source,
            })
    }

    /// Writes one sanitized timestamped line, ignoring transient I/O errors so
    /// the dashboard keeps running.
    pub fn write_entry(&mut self, at_ms: i64, message: &str) {
        let line = format_log_line(at_ms, message);
        let _ = self.file.write_all(line.as_bytes());
        let _ = self.file.flush();
    }
}

fn open_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(FILE_MODE)
        .open(path)?;
    fs::set_permissions(path, Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

/// Formats one sanitized `0600` activity-log line (`HH:MM:SS  <safe>\n`).
#[must_use]
pub fn format_log_line(at_ms: i64, message: &str) -> String {
    let timestamp = format_hhmmss(at_ms);
    let safe = Text::new(message);
    format!("{timestamp}  {safe}\n")
}

/// Formats a completed request into a secret-free string for `--activity-log`.
///
/// Accounts are identified only by numeric ID (`acct#<id>`), never by name.
#[must_use]
pub fn format_request_for_log(row: &RequestRow) -> String {
    let mut out = String::new();
    let provider_tag = match row.provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "other",
    };
    let _ = write!(out, "[{provider_tag}] ");
    if let Some(session_id) = row.session_id.as_deref() {
        let _ = write!(out, "{} ", short_session_id(session_id));
    }
    let _ = write!(
        out,
        "{} {}{}",
        sanitize_line(&row.method, 16),
        sanitize_line(&row.path, 256),
        format_model_paren(row.model.as_deref(), row.effort.as_deref()),
    );
    match row.account_id {
        Some(id) => {
            let _ = write!(out, " -> acct#{id}");
        }
        None => out.push_str(" -> ?"),
    }
    if row.pinned {
        out.push_str(" [pin]");
    }
    let duration_secs = (row.duration_ms as f64) / 1000.0;
    match row.error_type.as_deref() {
        Some(error_type) if !error_type.is_empty() => {
            let _ = write!(
                out,
                " ({} {}, {duration_secs:.1}s)",
                row.status,
                sanitize_line(error_type, 32)
            );
        }
        _ => {
            let _ = write!(out, " ({}, {duration_secs:.1}s)", row.status);
        }
    }
    if let Some(cache) = cache_usage_label(
        row.cache_read_tokens,
        row.cache_write_tokens,
        row.input_tokens,
    ) {
        let _ = write!(out, " {cache}");
    }
    out
}

/// In-memory activity feed holding active flights, a completed ring, and an
/// optional `0600` log file writer.
#[derive(Debug, Default)]
pub struct Feed {
    /// Active flights keyed by monotonic `flight_id`.
    pub active: BTreeMap<u64, ActiveFlight>,
    /// Finished entries, newest first (capped at [`MAX_ENTRIES`]).
    pub entries: VecDeque<Entry>,
    log_file: Option<LogFile>,
}

impl Feed {
    /// Creates an empty feed optionally mirrored to `log_file`.
    #[must_use]
    pub fn new(log_file: Option<LogFile>) -> Self {
        Self {
            active: BTreeMap::new(),
            entries: VecDeque::with_capacity(MAX_ENTRIES),
            log_file,
        }
    }

    /// Inserts or updates an in-flight request.
    pub fn start_flight(&mut self, flight: ActiveFlight) {
        self.active.insert(flight.flight_id, flight);
    }

    /// Finishes an in-flight request, prepending it to the activity feed and
    /// appending a sanitized line to `--activity-log` when enabled.
    pub fn finish_flight(&mut self, flight_id: u64, at_ms: i64, row: RequestRow) {
        self.active.remove(&flight_id);
        if let Some(file) = self.log_file.as_mut() {
            file.write_entry(at_ms, &format_request_for_log(&row));
        }
        self.push_entry(Entry {
            at_ms,
            kind: Kind::Request(row),
        });
    }

    /// Records a sanitized operational notice in the feed.
    ///
    /// When `log_message` is `Some`, it is written to `--activity-log` instead
    /// of `screen_message` so account names stay out of the log file.
    pub fn push_notice(
        &mut self,
        at_ms: i64,
        level: NoticeLevel,
        screen_message: String,
        log_message: Option<&str>,
    ) {
        let clean = sanitize_line(&screen_message, 256);
        if let Some(file) = self.log_file.as_mut() {
            file.write_entry(at_ms, log_message.unwrap_or(&clean));
        }
        self.push_entry(Entry {
            at_ms,
            kind: Kind::Notice {
                level,
                message: clean,
            },
        });
    }

    /// Clears stale in-flight spinners (for example on server restart / `Reset`).
    pub fn clear_active(&mut self) {
        self.active.clear();
    }

    fn push_entry(&mut self, entry: Entry) {
        self.entries.push_front(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.truncate(MAX_ENTRIES);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn activity_log_enforces_0600_and_omits_account_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("tui-activity.log");
        let file = LogFile::open(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut feed = Feed::new(Some(file));
        feed.finish_flight(
            1,
            3_661_000,
            RequestRow {
                provider: Provider::Codex,
                account_id: Some(7),
                account_name: Some("secret-email@example.com".to_owned()),
                session_id: Some("abcdef123456".to_owned()),
                method: "POST".to_owned(),
                path: "/responses".to_owned(),
                model: Some("gpt-5.4".to_owned()),
                effort: Some("high".to_owned()),
                pinned: true,
                status: 200,
                error_type: None,
                duration_ms: 1_500,
                cache_read_tokens: 1_000,
                cache_write_tokens: 8_000,
                input_tokens: 1_000,
            },
        );
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("01:01:01  [codex] abcdef POST /responses"));
        assert!(written.contains("-> acct#7 [pin]"));
        assert!(written.contains("cache r1k w8k in1k MISS"));
        assert!(!written.contains("secret-email@example.com"));
    }

    #[test]
    fn activity_feed_caps_at_200_newest_first() {
        let mut feed = Feed::new(None);
        for i in 0..250_i64 {
            feed.push_notice(i * 1000, NoticeLevel::Info, format!("msg-{i}"), None);
        }
        assert_eq!(feed.entries.len(), MAX_ENTRIES);
        let first = feed.entries.front().unwrap();
        assert_eq!(first.at_ms, 249_000);
    }
}
