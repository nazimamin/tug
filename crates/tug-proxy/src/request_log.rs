//! Opt-in per-request file logging (`--log-to DIR` or `proxy.log_*`).
//!
//! Sensitive headers (`authorization`, the API-key header,
//! `proxy-authorization`, `cookie`, and `set-cookie`) are replaced completely
//! with `[redacted]` with zero prefix exposed.

use std::fmt::{self, Write as _};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufWriter, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::HeaderMap;
use http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, PROXY_AUTHORIZATION, SET_COOKIE};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tug_core::{API_KEY_HEADER, AccountId, LogLevel};

/// Interval between background retention sweeps.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// File permissions for per-request log files (`0600`).
const FILE_MODE: u32 = 0o600;

/// Folder permissions when creating `log_dir` (`0700`).
const DIR_MODE: u32 = 0o700;

/// Process-wide monotonic sequence for log filenames so concurrent requests
/// within the same millisecond never collide.
static LOG_SEQ: AtomicU64 = AtomicU64::new(0);

/// Configuration for opt-in per-request file logging.
///
/// Defaults to disabled (`dir: None`), body-level capture when enabled, a
/// 256 KiB per-direction truncation cap, and 72-hour retention.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestLogSettings {
    /// Target directory for `.log` files, or `None` to disable logging.
    pub dir: Option<PathBuf>,
    /// Capture detail level (`Off`, `Headers`, or `Body`).
    pub level: LogLevel,
    /// Maximum bytes captured per direction. Set to `0` for unlimited.
    pub max_body_bytes: usize,
    /// Retention horizon in hours. Set to `0` to keep log files indefinitely.
    pub retention_hours: u64,
}

impl Default for RequestLogSettings {
    fn default() -> RequestLogSettings {
        RequestLogSettings {
            dir: None,
            level: LogLevel::Body,
            max_body_bytes: 262_144,
            retention_hours: 72,
        }
    }
}

/// Shared request-log coordinator owned by [`Shared`](crate::proxy::Shared).
#[derive(Debug)]
pub(crate) struct RequestLogger {
    dir: PathBuf,
    level: LogLevel,
    max_body_bytes: usize,
}

impl RequestLogger {
    /// Initializes logging into `settings.dir` (`0700`) and spawns the
    /// 10-minute retention sweep on `tasks`. Returns `None` when disabled or if
    /// the directory cannot be created (warning once and continuing without
    /// failing startup).
    pub(crate) fn start(
        settings: &RequestLogSettings,
        tasks: &TaskTracker,
        stop: &CancellationToken,
        cut: &CancellationToken,
    ) -> Option<Arc<RequestLogger>> {
        if settings.level == LogLevel::Off {
            return None;
        }
        let dir = settings.dir.as_ref()?.clone();
        if let Err(error) = DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(&dir)
        {
            tracing::warn!(
                path = %dir.display(),
                %error,
                "could not create request log directory; disabling request logging"
            );
            return None;
        }
        let logger = Arc::new(RequestLogger {
            dir: dir.clone(),
            level: settings.level,
            max_body_bytes: settings.max_body_bytes,
        });
        if settings.retention_hours > 0 {
            let retention_hours = settings.retention_hours;
            let stop = stop.clone();
            let cut = cut.clone();
            tasks.spawn(async move {
                loop {
                    let sweep_dir = dir.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        sweep_request_logs(&sweep_dir, retention_hours, SystemTime::now());
                    })
                    .await;
                    tokio::select! {
                        () = stop.cancelled() => break,
                        () = cut.cancelled() => break,
                        () = tokio::time::sleep(SWEEP_INTERVAL) => {}
                    }
                }
            });
        }
        Some(logger)
    }

    /// Opens a fresh `0600` log file (`YYYYMMDD_HHMMSS.mmm_NNNNN.log`). Disk
    /// errors are logged once and produce a no-op logger so proxied traffic is
    /// never disrupted.
    pub(crate) fn open(&self) -> RequestLogFile {
        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let name = format_log_filename(SystemTime::now(), seq);
        let path = self.dir.join(&name);
        let file = match OpenOptions::new()
            .create(true)
            .append(true)
            .mode(FILE_MODE)
            .open(&path)
        {
            Ok(f) => Some(BufWriter::with_capacity(16 * 1024, f)),
            Err(error) => {
                tracing::warn!(file = %name, %error, "request log abandoned on open");
                None
            }
        };
        RequestLogFile {
            name,
            file,
            level: self.level,
            max_body_bytes: self.max_body_bytes,
            response_body: None,
            ended: false,
        }
    }
}

/// Lazily written per-request `.log` file.
///
/// Never propagates I/O errors to proxied requests. On any write failure, it
/// logs a single warning and silently abandons the file.
pub(crate) struct RequestLogFile {
    name: String,
    file: Option<BufWriter<File>>,
    level: LogLevel,
    max_body_bytes: usize,
    response_body: Option<StreamBodyWriter>,
    ended: bool,
}

impl fmt::Debug for RequestLogFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestLogFile")
            .field("name", &self.name)
            .field("open", &self.file.is_some())
            .field("ended", &self.ended)
            .finish()
    }
}

impl RequestLogFile {
    /// Writes the `=== REQUEST ===` header block and (when `level == Body`)
    /// the capped `=== REQUEST BODY ===` section.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_request(
        &mut self,
        account: AccountId,
        attempt: u32,
        request_id: Option<&str>,
        caller: Option<&str>,
        method: &str,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) {
        let req_id = request_id.unwrap_or("-");
        let caller = caller.unwrap_or("local");
        let mut head = String::with_capacity(256);
        let _ = writeln!(
            head,
            "=== REQUEST (account: {account}, attempt: {attempt}, request: {req_id}, caller: {caller}) ==="
        );
        let _ = writeln!(head, "{method} {path}");
        write_redacted_headers(&mut head, headers);
        self.write_raw(head.as_bytes());
        if self.level == LogLevel::Body {
            let ct = headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            self.write_buffered_body("REQUEST BODY", body, ct);
        }
    }

    /// Writes `=== RESPONSE <status> ===` headers and opens the streaming
    /// response body writer when `level == Body`.
    pub(crate) fn write_response_head(&mut self, status: u16, headers: &HeaderMap, streamed: bool) {
        let mut head = String::with_capacity(256);
        let _ = writeln!(head, "\n\n=== RESPONSE {status} ===");
        write_redacted_headers(&mut head, headers);
        self.write_raw(head.as_bytes());
        if self.level == LogLevel::Body {
            let ct = headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let label = if streamed {
                "RESPONSE BODY (streamed)"
            } else {
                "RESPONSE BODY"
            };
            self.response_body = Some(StreamBodyWriter::new(label, ct, self.max_body_bytes));
        }
    }

    /// Feeds one response chunk into the streaming body writer.
    pub(crate) fn push_response_chunk(&mut self, chunk: &[u8]) {
        if self.file.is_none() || self.ended || chunk.is_empty() {
            return;
        }
        let Some(mut writer) = self.response_body.take() else {
            return;
        };
        let mut out = Vec::new();
        writer.push(chunk, &mut out);
        self.response_body = Some(writer);
        if !out.is_empty() {
            self.write_raw(&out);
        }
    }

    /// Writes `=== ERROR ===` for a terminal transport error and closes the log.
    pub(crate) fn write_error(&mut self, detail: &str) {
        let text = format!("\n\n=== ERROR ===\n{detail}\n");
        self.write_raw(text.as_bytes());
        self.finish();
    }

    /// Flushes any streaming truncation footer and closes the file. Idempotent.
    pub(crate) fn finish(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        if let Some(mut writer) = self.response_body.take() {
            let mut tail = Vec::new();
            writer.finish(&mut tail);
            if !tail.is_empty() {
                self.write_raw(&tail);
            }
        }
        self.write_raw(b"\n");
        if let Some(mut f) = self.file.take()
            && let Err(error) = f.flush()
        {
            tracing::warn!(file = %self.name, %error, "request log flush failed");
        }
    }

    fn write_buffered_body(&mut self, label: &'static str, buf: &[u8], content_type: &str) {
        if buf.is_empty() {
            let text = format!("\n\n=== {label} ===\n(empty)");
            self.write_raw(text.as_bytes());
            return;
        }
        if self.max_body_bytes > 0 {
            let half = (self.max_body_bytes / 2).max(1);
            if buf.len() > 2 * half {
                let dropped = buf.len() - 2 * half;
                let mut out = Vec::new();
                let mut head = StreamBodyWriter::new(label, content_type, 0);
                head.push(&buf[..half], &mut out);
                head.finish(&mut out);
                let note = format!("\n... truncated {dropped} bytes ...\n");
                out.extend_from_slice(note.as_bytes());
                out.extend_from_slice(&buf[buf.len() - half..]);
                self.write_raw(&out);
                return;
            }
        }
        let mut out = Vec::new();
        let mut whole = StreamBodyWriter::new(label, content_type, 0);
        whole.push(buf, &mut out);
        whole.finish(&mut out);
        self.write_raw(&out);
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if let Err(error) = file.write_all(bytes) {
            tracing::warn!(file = %self.name, %error, "request log abandoned on write");
            self.file = None;
        }
    }
}

impl Drop for RequestLogFile {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Formats `headers` as indented lines, completely redacting credential and
/// cookie headers as `[redacted]` with zero prefix.
fn write_redacted_headers(out: &mut String, headers: &HeaderMap) {
    let mut first = true;
    for (name, value) in headers {
        if !first {
            out.push('\n');
        }
        first = false;
        let sensitive = *name == AUTHORIZATION
            || *name == API_KEY_HEADER
            || *name == PROXY_AUTHORIZATION
            || *name == COOKIE
            || *name == SET_COOKIE;
        if sensitive {
            let _ = write!(out, "  {}: [redacted]", name.as_str());
        } else {
            let val = String::from_utf8_lossy(value.as_bytes());
            let _ = write!(out, "  {}: {val}", name.as_str());
        }
    }
}

/// Streaming body formatter. Pretty-prints JSON on the fly when the first
/// non-whitespace byte is `{` or `[` (unless `event-stream`) and enforces head
/// truncation.
struct StreamBodyWriter {
    label: &'static str,
    is_event_stream: bool,
    header_written: bool,
    decided: bool,
    json: Option<JsonPretty>,
    /// Remaining bytes allowed (`None` = unlimited).
    remaining: Option<usize>,
    dropped: usize,
}

impl StreamBodyWriter {
    fn new(label: &'static str, content_type: &str, max_bytes: usize) -> StreamBodyWriter {
        StreamBodyWriter {
            label,
            is_event_stream: content_type.to_ascii_lowercase().contains("event-stream"),
            header_written: false,
            decided: false,
            json: None,
            remaining: (max_bytes > 0).then_some(max_bytes),
            dropped: 0,
        }
    }

    fn push(&mut self, buf: &[u8], out: &mut Vec<u8>) {
        if buf.is_empty() {
            return;
        }
        let kept = match self.remaining {
            Some(0) => {
                self.dropped = self.dropped.saturating_add(buf.len());
                return;
            }
            Some(rem) => {
                let take = buf.len().min(rem);
                self.remaining = Some(rem - take);
                self.dropped = self.dropped.saturating_add(buf.len() - take);
                &buf[..take]
            }
            None => buf,
        };
        if !self.header_written {
            self.header_written = true;
            let header = format!("\n\n=== {} ===\n", self.label);
            out.extend_from_slice(header.as_bytes());
        }
        if !self.decided {
            self.decided = true;
            let first = kept.iter().copied().find(|b| !b.is_ascii_whitespace());
            if !self.is_event_stream && matches!(first, Some(b'{' | b'[')) {
                self.json = Some(JsonPretty::default());
            }
        }
        match self.json.as_mut() {
            Some(fmt) => fmt.push(kept, out),
            None => out.extend_from_slice(kept),
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if self.dropped > 0 {
            let note = format!("\n... truncated {} bytes ...\n", self.dropped);
            out.extend_from_slice(note.as_bytes());
        }
    }
}

/// Minimal streaming JSON pretty-printer. Handles strings, escapes, nested
/// objects/arrays, and arbitrary chunk splits without buffering the JSON
/// document.
#[derive(Default)]
struct JsonPretty {
    depth: usize,
    in_string: bool,
    escape: bool,
    pending_open: Option<u8>,
}

impl JsonPretty {
    fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        for &byte in chunk {
            if self.in_string {
                out.push(byte);
                if self.escape {
                    self.escape = false;
                } else if byte == b'\\' {
                    self.escape = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            if byte.is_ascii_whitespace() {
                continue;
            }
            if let Some(open) = self.pending_open.take() {
                if (open == b'{' && byte == b'}') || (open == b'[' && byte == b']') {
                    out.push(open);
                    out.push(byte);
                    continue;
                }
                out.push(open);
                self.depth = self.depth.saturating_add(1);
                push_indent(out, self.depth);
            }
            match byte {
                b'"' => {
                    self.in_string = true;
                    out.push(b'"');
                }
                b'{' | b'[' => {
                    self.pending_open = Some(byte);
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    push_indent(out, self.depth);
                    out.push(byte);
                }
                b',' => {
                    out.push(b',');
                    push_indent(out, self.depth);
                }
                b':' => {
                    out.extend_from_slice(b": ");
                }
                _ => out.push(byte),
            }
        }
    }
}

fn push_indent(out: &mut Vec<u8>, depth: usize) {
    out.push(b'\n');
    let spaces = depth.min(64) * 2;
    out.resize(out.len() + spaces, b' ');
}

/// Deletes expired `.log` files in `dir` matching
/// `YYYYMMDD_HHMMSS.mmm_NNNNN.log` whose filename timestamp AND filesystem
/// `mtime` are both older than `retention_hours`.
pub(crate) fn sweep_request_logs(dir: &Path, retention_hours: u64, now: SystemTime) -> usize {
    if retention_hours == 0 {
        return 0;
    }
    let retention = Duration::from_secs(retention_hours.saturating_mul(3600));
    let Some(cutoff) = now.checked_sub(retention) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0_usize;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(started) = parse_log_filename_time(name_str) else {
            continue;
        };
        if started >= cutoff {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if mtime >= cutoff {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Formats `YYYYMMDD_HHMMSS.mmm_NNNNN.log` in UTC.
fn format_log_filename(now: SystemTime, seq: u64) -> String {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let ms = i64::try_from(dur.as_millis()).unwrap_or(0);
    let day_ms = ms.rem_euclid(86_400_000);
    let hour = day_ms / 3_600_000;
    let minute = (day_ms % 3_600_000) / 60_000;
    let second = (day_ms % 60_000) / 1_000;
    let millis = day_ms % 1_000;
    let (year, month, day) = tug_providers::utc_ymd(ms);
    format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}.{millis:03}_{seq:05}.log")
}

/// Parses `YYYYMMDD_HHMMSS.mmm_NNNNN.log` strictly.
fn parse_log_filename_time(name: &str) -> Option<SystemTime> {
    let stem = name.strip_suffix(".log")?;
    let bytes = stem.as_bytes();
    // Minimum: 8 + 1 + 6 + 1 + 3 + 1 + 5 = 25 ASCII bytes.
    if bytes.len() < 25 {
        return None;
    }
    if bytes[8] != b'_' || bytes[15] != b'.' || bytes[19] != b'_' {
        return None;
    }
    let seq = &stem[20..];
    if seq.len() < 5 || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = i32::try_from(parse_digits(&stem[0..4])?).ok()?;
    let month = u32::try_from(parse_digits(&stem[4..6])?).ok()?;
    let day = u8::try_from(parse_digits(&stem[6..8])?).ok()?;
    let hour: u64 = parse_digits(&stem[9..11])?;
    let minute: u64 = parse_digits(&stem[11..13])?;
    let second: u64 = parse_digits(&stem[13..15])?;
    let millis: u64 = parse_digits(&stem[16..19])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let day_ms = u64::try_from(tug_providers::utc_date_ms(year, month, day)).ok()?;
    let total_ms = day_ms
        .checked_add((hour * 3_600 + minute * 60 + second) * 1_000)?
        .checked_add(millis)?;
    UNIX_EPOCH.checked_add(Duration::from_millis(total_ms))
}

fn parse_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use http::HeaderValue;

    use super::*;

    #[test]
    fn redacts_all_credential_headers_without_prefix_and_pretty_prints_json() {
        let dir = tempfile::tempdir().unwrap();
        let settings = RequestLogSettings {
            dir: Some(dir.path().to_path_buf()),
            level: LogLevel::Body,
            max_body_bytes: 262_144,
            retention_hours: 0,
        };
        let tasks = TaskTracker::new();
        let stop = CancellationToken::new();
        let cut = CancellationToken::new();
        let logger = RequestLogger::start(&settings, &tasks, &stop, &cut).unwrap();

        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer SECRET-TOKEN-XYZ"),
        );
        req_headers.insert(
            API_KEY_HEADER,
            HeaderValue::from_static("sk-ant-SECRET-KEY"),
        );
        req_headers.insert(COOKIE, HeaderValue::from_static("session=SECRET-COOKIE"));
        req_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let mut log = logger.open();
        log.write_request(
            AccountId::from(1),
            1,
            Some("req-1"),
            Some("alice"),
            "POST",
            "/v1/messages",
            &req_headers,
            br#"{"model":"m","nested":{"a":1},"empty":[]}"#,
        );
        let mut res_headers = HeaderMap::new();
        res_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        res_headers.insert(SET_COOKIE, HeaderValue::from_static("id=SECRET-SET"));
        log.write_response_head(200, &res_headers, true);
        log.push_response_chunk(b"event: ping\ndata: {}\n\n");
        log.finish();

        let files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let mode = fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = fs::read_to_string(&files[0]).unwrap();
        for forbidden in ["SECRET", "sk-ant", "Bearer"] {
            assert!(!text.contains(forbidden), "{forbidden} leaked in:\n{text}");
        }
        for expected in [
            "authorization: [redacted]",
            "set-cookie: [redacted]",
            "\"nested\": {\n    \"a\": 1\n  }",
            "=== RESPONSE BODY (streamed) ===",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        assert!(text.contains("event: ping\ndata: {}\n\n"), "{text}");
    }

    #[test]
    fn truncates_buffered_body_head_and_tail_and_streamed_body_head_only() {
        let dir = tempfile::tempdir().unwrap();
        let settings = RequestLogSettings {
            dir: Some(dir.path().to_path_buf()),
            level: LogLevel::Body,
            max_body_bytes: 20,
            retention_hours: 0,
        };
        let tasks = TaskTracker::new();
        let logger = RequestLogger::start(
            &settings,
            &tasks,
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .unwrap();
        let mut log = logger.open();
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        log.write_request(
            AccountId::from(1),
            1,
            None,
            None,
            "POST",
            "/x",
            &headers,
            b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
        );
        log.write_response_head(200, &headers, true);
        log.push_response_chunk(b"0123456789abcdefghij");
        log.push_response_chunk(b"EXTRA12345");
        log.finish();

        let path = fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("0123456789"), "{text}");
        assert!(text.contains("... truncated 26 bytes ..."), "{text}");
        assert!(text.contains("0123456789\n\n=== RESPONSE"), "{text}");
        assert!(text.contains("... truncated 10 bytes ..."), "{text}");
        assert!(!text.contains("EXTRA"), "{text}");
    }

    #[test]
    fn sweep_removes_only_matching_old_files_and_keeps_unrelated_or_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("20200101_000000.000_00001.log");
        let keep_unrelated = dir.path().join("notes.txt");
        let fresh_name = format_log_filename(SystemTime::now() + Duration::from_secs(5_400), 2);
        let fresh = dir.path().join(&fresh_name);
        fs::write(&old, "old").unwrap();
        fs::write(&keep_unrelated, "keep").unwrap();
        fs::write(&fresh, "fresh").unwrap();

        // Newly created `old` still has fresh mtime -> must NOT be removed yet!
        assert_eq!(sweep_request_logs(dir.path(), 1, SystemTime::now()), 0);
        assert!(old.exists());

        // Advance `now` by 2 hours: now BOTH filename and mtime are older than cutoff.
        let future = SystemTime::now() + Duration::from_secs(7_200);
        assert_eq!(sweep_request_logs(dir.path(), 1, future), 1);
        assert!(!old.exists());
        assert!(keep_unrelated.exists());
        assert!(fresh.exists());
    }
}
