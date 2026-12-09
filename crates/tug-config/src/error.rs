//! The one error type of the crate.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use toml_edit::TableLike;

use crate::keys::{self, LOOPBACK};

/// How the safe form of an error writes the name of an account's table.
const AN_ACCOUNT: &str = "<an account>";

/// Error returned when reading, validating, editing, or writing `config.toml`.
///
/// Error messages never echo raw string values from the file. Because a key
/// path can include an account name (often an email address, as in
/// `accounts."ada@example.com".priority`), errors offer two display forms:
///
/// - [`Error::full`] prints keys as written in the file, with TOML quoting so
///   control characters print as escapes. Use this only on local interactive
///   screens.
/// - [`Error::safe`] replaces the account name with `accounts.<an account>`
///   and appends the 1-based line and column in the file. Use this for logs,
///   startup errors, and HTTP problem details. [`fmt::Display`] uses the safe
///   form.
#[derive(Debug)]
pub enum Error {
    /// The text is not TOML.
    Syntax {
        /// The line of the fault, from 1.
        line: usize,
        /// The column of the fault, in characters from 1.
        column: usize,
        /// What the TOML parser expected.
        message: String,
    },
    /// A key that the table it sits in does not have.
    UnknownKey {
        /// The key.
        key: KeyPath,
        /// The known key of the same table nearest to it.
        nearest: Option<KeyPath>,
    },
    /// A value of the wrong type, or out of range.
    Invalid {
        /// The key.
        key: KeyPath,
        /// What the key may hold.
        allowed: &'static str,
        /// What it holds, unless that is a string of the right type.
        found: Option<String>,
    },
    /// A value that the domain's own type refused, by the domain's rule.
    Refused {
        /// The key.
        key: KeyPath,
        /// The domain's refusal.
        rule: tug_domain::Error,
    },
    /// A rule or profile whose combination of fields is not allowed (for
    /// example `reserve` in `[[rules]]`, standing `model.only` without
    /// `when.provider`, `on_unavailable = "pool"` on `accounts.only`, or
    /// overlapping profile reservations).
    RuleInvalid {
        /// The key or table that failed validation.
        key: KeyPath,
        /// Static explanation naming the violated rule without repeating
        /// secrets or account names.
        detail: &'static str,
    },
    /// An account's table whose name has a space at one end, which no
    /// account's name can have.
    SpacedName {
        /// The table.
        key: KeyPath,
    },
    /// Non-loopback bind address for `[control]` without authentication keys.
    ///
    /// Enabling `[control]` on a non-loopback address requires `proxy.api_key`
    /// or `proxy.client_keys`.
    NotLoopback {
        /// The key's full path.
        key: String,
    },
    /// A setting for tests in a file that does not set `testing = true`.
    TestingOff {
        /// The setting's full path.
        key: String,
    },
    /// A rename onto a name whose table the file already has.
    AccountExists {
        /// The table to rename.
        from: KeyPath,
        /// The table already there.
        to: KeyPath,
    },
    /// The file changed after it was read, so an edit of what was read would
    /// lose that change.
    Changed {
        /// The file.
        path: PathBuf,
    },
    /// The lock file beside the config could not be made or taken, so the
    /// edit was not made.
    Lock {
        /// The lock file.
        path: PathBuf,
        /// What the system said.
        source: io::Error,
    },
    /// Another edit held the lock file beside the config for the whole of
    /// the wait, so the edit was not made.
    LockHeld {
        /// The lock file.
        path: PathBuf,
        /// How long the edit tried it.
        waited: Duration,
    },
    /// The file could not be read.
    Read {
        /// The file.
        path: PathBuf,
        /// What the system said.
        source: io::Error,
    },
    /// The file could not be written.
    Write {
        /// The file.
        path: PathBuf,
        /// What the system said.
        source: io::Error,
    },
    /// The file holds bytes that are not UTF-8.
    NotText {
        /// The file.
        path: PathBuf,
    },
    /// No path names the file: `TUG_CONFIG`, `XDG_CONFIG_HOME` and `HOME`
    /// are all unset or empty.
    NoPath,
    /// No path names the state folder: `TUG_STATE_DIR`, `XDG_STATE_HOME`
    /// and `HOME` are all unset or empty.
    NoStateDir,
}

/// One segment of a [`KeyPath`], remembering whether a huge key was capped
/// after lookup so retained errors stay small without double-truncating.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    text: String,
    truncated: bool,
}

impl Segment {
    fn new(text: &str) -> Segment {
        Segment {
            text: text.to_owned(),
            truncated: false,
        }
    }

    fn written(&self) -> String {
        if self.truncated || self.text.len() > keys::MAX_KEY_BYTES {
            keys::quoted_truncated(&self.text)
        } else {
            keys::quoted(&self.text)
        }
    }

    fn cap(&mut self) {
        if self.text.len() > keys::MAX_KEY_BYTES {
            let end = self.text.floor_char_boundary(keys::MAX_KEY_BYTES);
            self.text.truncate(end);
            self.text.shrink_to_fit();
            self.truncated = true;
        }
    }
}

/// A key of the file as an error names it: its parts as the file writes
/// them, and, once the check has found it in the file's text, the line and
/// the column where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPath {
    parts: Vec<Segment>,
    at: Option<(usize, usize)>,
}

impl KeyPath {
    /// The key `pattern`, a dotted path of plain names, whose `*` stands for
    /// `account`. The root is `""`.
    pub(crate) fn of(pattern: &str, account: Option<&str>) -> KeyPath {
        let parts = pattern
            .split('.')
            .filter(|part| !part.is_empty())
            .map(|part| match (part, account) {
                ("*", Some(name)) => Segment::new(name),
                (part, _) => Segment::new(part),
            })
            .collect();
        KeyPath { parts, at: None }
    }

    /// The key `key` of the table this key names.
    pub(crate) fn below(&self, key: &str) -> KeyPath {
        let mut parts = self.parts.clone();
        parts.push(Segment::new(key));
        KeyPath { parts, at: None }
    }

    /// Whether it is an account's table, or a key inside one.
    fn in_account(&self) -> bool {
        self.parts.len() >= 2
            && self
                .parts
                .first()
                .is_some_and(|first| first.text == "accounts")
    }

    /// The key as TOML writes it, each part quoted as a key is when it must
    /// be, capped to keep errors bounded, and in the safe form with the
    /// account's name hidden.
    fn written(&self, safe: bool) -> String {
        let hidden = safe && self.in_account();
        let parts: Vec<String> = self
            .parts
            .iter()
            .enumerate()
            .map(|(at, part)| {
                if hidden && at == 1 {
                    AN_ACCOUNT.to_owned()
                } else {
                    part.written()
                }
            })
            .collect();
        parts.join(".")
    }

    /// Finds the key in `text`, the file's text, and keeps where the deepest
    /// of its parts that the file has is.
    fn find(&mut self, text: &str) {
        if !self.in_account() {
            return;
        }
        let Ok(doc) = toml_edit::Document::parse(text) else {
            return;
        };
        let mut table: &dyn TableLike = doc.as_table();
        let mut span = None;
        for part in &self.parts {
            let Some((key, item)) = table.get_key_value(&part.text) else {
                break;
            };
            span = key.span().or_else(|| item.span()).or(span);
            match item.as_table_like() {
                Some(inner) => table = inner,
                None => break,
            }
        }
        self.at = span.map(|span| line_and_column(text, span.start));
    }

    /// Caps every stored segment to [`keys::MAX_KEY_BYTES`] bytes once its
    /// location in the file has been resolved.
    fn cap(&mut self) {
        for part in &mut self.parts {
            part.cap();
        }
    }

    /// The line and the column of the key, when it names an account's
    /// table and the file has it.
    fn place(&self) -> Option<(usize, usize)> {
        self.at.filter(|_| self.in_account())
    }
}

/// The key as the file writes it, an account's name in it included.
impl fmt::Display for KeyPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.written(false))
    }
}

/// The line and the column, in characters, both from 1, of the byte `at`
/// of `text`.
pub(crate) fn line_and_column(text: &str, at: usize) -> (usize, usize) {
    let before = text.get(..at).unwrap_or(text);
    let line = before.rsplit('\n').next().unwrap_or(before);
    (before.matches('\n').count() + 1, line.chars().count() + 1)
}

impl Error {
    /// Formats the error with full TOML key paths, including account names.
    ///
    /// Use this only for local user-facing screens and commands that read the
    /// file directly, not for logs or external problem responses.
    #[must_use]
    pub fn full(&self) -> impl fmt::Display + '_ {
        FormattedError {
            error: self,
            safe: false,
        }
    }

    /// Formats the error with account names redacted to `accounts.<an account>`.
    ///
    /// Appends the 1-based line and column when the fault is inside an account
    /// table so the user can locate it without exposing the account name.
    /// Faults outside account tables format identically to [`Error::full`].
    /// This is also what [`fmt::Display`] outputs.
    #[must_use]
    pub fn safe(&self) -> impl fmt::Display + '_ {
        FormattedError {
            error: self,
            safe: true,
        }
    }

    /// This error, with where `text`, the file's text, has the key it names,
    /// for the safe form.
    #[must_use]
    pub(crate) fn located(mut self, text: &str) -> Error {
        if let Some(key) = self.key_mut() {
            key.find(text);
            key.cap();
        }
        self
    }

    /// The key a fault of the check names, whose place the safe form gives.
    fn key_mut(&mut self) -> Option<&mut KeyPath> {
        match self {
            Error::UnknownKey { key, .. }
            | Error::Invalid { key, .. }
            | Error::Refused { key, .. }
            | Error::RuleInvalid { key, .. }
            | Error::SpacedName { key }
            | Error::AccountExists { to: key, .. } => Some(key),
            Error::Syntax { .. }
            | Error::NotLoopback { .. }
            | Error::TestingOff { .. }
            | Error::Changed { .. }
            | Error::Lock { .. }
            | Error::LockHeld { .. }
            | Error::Read { .. }
            | Error::Write { .. }
            | Error::NotText { .. }
            | Error::NoPath
            | Error::NoStateDir => None,
        }
    }

    /// The place [`Error::safe`] adds.
    fn place(&self) -> Option<(usize, usize)> {
        match self {
            Error::UnknownKey { key, .. }
            | Error::Invalid { key, .. }
            | Error::Refused { key, .. }
            | Error::RuleInvalid { key, .. }
            | Error::SpacedName { key }
            | Error::AccountExists { to: key, .. } => key.place(),
            Error::Syntax { .. }
            | Error::NotLoopback { .. }
            | Error::TestingOff { .. }
            | Error::Changed { .. }
            | Error::Lock { .. }
            | Error::LockHeld { .. }
            | Error::Read { .. }
            | Error::Write { .. }
            | Error::NotText { .. }
            | Error::NoPath
            | Error::NoStateDir => None,
        }
    }
}

struct FormattedError<'e> {
    error: &'e Error,
    safe: bool,
}

impl fmt::Display for FormattedError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.message(f, self.safe)?;
        match self.error.place().filter(|_| self.safe) {
            Some((line, column)) => write!(f, " (line {line}, column {column})"),
            None => Ok(()),
        }
    }
}

/// The safe form, [`Error::safe`].
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.safe().fmt(f)
    }
}

impl Error {
    /// The message, with each key in the safe form when `safe` says so.
    fn message(&self, f: &mut fmt::Formatter<'_>, safe: bool) -> fmt::Result {
        let key = |key: &KeyPath| key.written(safe);
        match self {
            Error::Syntax {
                line,
                column,
                message,
            } => write!(
                f,
                "the file is not valid TOML at line {line}, column {column}: {message}"
            ),
            Error::UnknownKey {
                key: unknown,
                nearest,
            } => match nearest {
                Some(nearest) => write!(
                    f,
                    "unknown key `{}`; the nearest known key is `{}`",
                    key(unknown),
                    key(nearest)
                ),
                None => write!(f, "unknown key `{}`", key(unknown)),
            },
            Error::Invalid {
                key: invalid,
                allowed,
                found,
            } => match found {
                Some(found) => write!(f, "`{}` must be {allowed}, not {found}", key(invalid)),
                None => write!(f, "`{}` must be {allowed}", key(invalid)),
            },
            Error::Refused { key: refused, rule } => {
                write!(f, "`{}` is refused: {rule}", key(refused))
            }
            Error::RuleInvalid {
                key: invalid,
                detail,
            } => {
                write!(f, "`{}` is invalid: {detail}", key(invalid))
            }
            Error::SpacedName { key: spaced } => write!(
                f,
                "`{}` is refused: an account name has no space at either end",
                key(spaced)
            ),
            Error::NotLoopback { key } => write!(
                f,
                "`{key}` must be {LOOPBACK} unless `proxy.api_key` or `proxy.client_keys` is \
                 configured"
            ),
            Error::TestingOff { key } => write!(
                f,
                "`{key}` is a setting for tests and is refused unless the file also sets \
                 `testing = true`"
            ),
            Error::AccountExists { from, to } => write!(
                f,
                "cannot rename `{}` to `{}`: the file already has `{}`",
                key(from),
                key(to),
                key(to)
            ),
            Error::Changed { path } => write!(
                f,
                "the config file {} changed after it was read; read it again and make the \
                 change again",
                path.display()
            ),
            Error::Lock { path, source } => write!(
                f,
                "cannot take the lock file {} for the config file: {source}",
                path.display()
            ),
            Error::LockHeld { path, waited } => write!(
                f,
                "the lock file {} for the config file was still held after {} ms, so nothing \
                 was written",
                path.display(),
                waited.as_millis()
            ),
            Error::Read { path, source } => write!(
                f,
                "cannot read the config file {}: {source}",
                path.display()
            ),
            Error::Write { path, source } => write!(
                f,
                "cannot write the config file {}: {source}",
                path.display()
            ),
            Error::NotText { path } => {
                write!(f, "the config file {} is not UTF-8 text", path.display())
            }
            Error::NoPath => f.write_str(
                "no path names the config file: TUG_CONFIG, XDG_CONFIG_HOME and HOME are all \
                 unset",
            ),
            Error::NoStateDir => f.write_str(
                "no path names the state folder: TUG_STATE_DIR, XDG_STATE_HOME and HOME are all \
                 unset",
            ),
        }
    }
}

/// The system's own error is part of the message for [`Error::Lock`],
/// [`Error::Read`] and [`Error::Write`], so it is not given again as the
/// source.
impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    // The messages the check gives are tested where the check makes them,
    // and the file's where it reads and writes. These are the rest.

    #[test]
    fn an_unknown_key_with_no_known_neighbour_is_named_alone() {
        let error = Error::UnknownKey {
            key: KeyPath::of("pool.x", None),
            nearest: None,
        };
        assert_eq!(error.to_string(), "unknown key `pool.x`");
    }

    #[test]
    fn a_ramp_the_domain_refuses_is_named_by_its_table() {
        let error = Error::Refused {
            key: KeyPath::of("pool.storm_ramp", None),
            rule: tug_domain::Error::InvalidRamp,
        };
        assert_eq!(
            error.to_string(),
            "`pool.storm_ramp` is refused: a ramp's start and step must be finite and above 0, \
             and its step time and window longer than zero"
        );
    }

    #[test]
    fn a_huge_account_name_is_located_then_capped_without_double_truncation() {
        let long_account = "a".repeat(300);
        let text = format!("[accounts.\"{long_account}\"]\npriority = 1\n");
        let error = text.parse::<crate::Config>().unwrap_err();
        assert_eq!(
            error.safe().to_string(),
            "`accounts.<an account>` is refused: an account name must be 1 to 128 characters, \
             not digits alone, with single spaces and no control, format or private-use \
             character (line 1, column 11)"
        );
        let full = error.full().to_string();
        assert!(
            full.contains(&format!("\"{}...\"", "a".repeat(128))),
            "{full}"
        );
        assert!(!full.contains("......"), "{full}");
        assert!(full.len() < 512, "{full}");
        let Error::Refused { key, .. } = &error else {
            panic!("expected Error::Refused, got {error:?}");
        };
        assert!(
            key.parts
                .iter()
                .all(|part| part.text.len() <= keys::MAX_KEY_BYTES)
        );
    }

    #[test]
    fn a_huge_unknown_key_inside_an_account_is_located_escaped_and_bounded() {
        let long_key = format!("bad\u{202E}{}", "z".repeat(300));
        let text = format!("[accounts.\"ada@example.com\"]\n\"{long_key}\" = 1\n");
        let error = text.parse::<crate::Config>().unwrap_err();
        let safe = error.safe().to_string();
        assert!(safe.contains("accounts.<an account>."), "{safe}");
        assert!(safe.contains("\\u202E"), "{safe}");
        assert!(safe.contains("..."), "{safe}");
        assert!(safe.ends_with("(line 2, column 1)"), "{safe}");
        assert!(safe.len() < 512, "{safe}");
    }

    #[test]
    fn the_error_can_cross_threads_and_outlive_its_cause() {
        fn holds<T: std::error::Error + Send + Sync + 'static>() {}
        holds::<Error>();
    }

    #[test]
    fn the_messages_start_in_lower_case_and_end_with_no_full_stop() {
        let errors = [
            Error::Changed {
                path: PathBuf::from("/c.toml"),
            },
            Error::NotText {
                path: PathBuf::from("/c.toml"),
            },
            Error::NoPath,
            Error::NoStateDir,
            Error::SpacedName {
                key: KeyPath::of("accounts.*", Some(" a")),
            },
            Error::NotLoopback {
                key: "proxy.host".to_owned(),
            },
            Error::Lock {
                path: PathBuf::from("/c.toml.lock"),
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            },
            Error::LockHeld {
                path: PathBuf::from("/c.toml.lock"),
                waited: Duration::from_millis(250),
            },
            Error::TestingOff {
                key: "test.seed".to_owned(),
            },
            Error::AccountExists {
                from: KeyPath::of("accounts.*", Some("a")),
                to: KeyPath::of("accounts.*", Some("b")),
            },
        ];
        for error in errors {
            let message = error.to_string();
            assert!(!message.ends_with('.'), "{message}");
            let first = message.chars().next().unwrap();
            assert!(first.is_lowercase() || first == '`', "{message}");
        }
    }
}
