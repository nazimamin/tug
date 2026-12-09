//! Shared session selector, model pattern, and duration helpers for session
//! and rule commands.
//!
//! `.` resolves `$CLAUDE_CODE_SESSION_ID` (or `$CODEX_THREAD_ID`). Otherwise
//! matches a live session by exact ID, ID prefix, or case-insensitive title
//! substring, refusing ambiguous matches with exit 2. An unmatched string that
//! has a valid session ID shape is returned as-is so operators can pre-pin an
//! unseen session or query a persisted post-restart session.

use tug_client::Client;
use tug_domain::{ModelPattern, SessionId};
use tug_protocol::{OnUnavailable, RuleEndSpec, Session, Text};

use crate::cli::{OnUnavailableArg, UntilArg};
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;

/// Failures while resolving a session or parsing rule flags.
#[derive(Debug)]
pub(crate) enum Failure {
    /// `.` was passed outside a Claude Code or Codex session
    /// (`CLAUDE_CODE_SESSION_ID` and `CODEX_THREAD_ID` unset or empty).
    NoCurrentSession,
    /// Prefix or title substring matched more than one live session.
    AmbiguousSession {
        query: Text,
        matches: Vec<(Text, Option<Text>)>,
    },
    /// Query matched no live session and is not a valid session ID shape.
    InvalidSession(Text),
    /// Invalid profile name passed to `--profile`.
    InvalidProfile(Text),
    /// Invalid duration passed to `--for`.
    InvalidDuration(Text),
    /// Invalid model pattern passed to `--model` / `--hold-model` / `--match`.
    InvalidPattern(Text),
    /// Both `--for` and `--until` were passed together.
    BothEndFlags,
    /// `--permanent` combined with `--for`.
    PermanentWithFor,
    /// Conflicting `--soft` and `--hard` flags.
    BothStrengthFlags,
    /// `--clear` combined with model arguments or end flags.
    ClearConflict,
    /// Missing required model arguments when `--clear` is not set.
    MissingModels,
    /// Missing required account argument when `--profile` is not set.
    MissingAccount,
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Session(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::NoCurrentSession
            | Failure::AmbiguousSession { .. }
            | Failure::InvalidSession(_)
            | Failure::InvalidProfile(_)
            | Failure::InvalidDuration(_)
            | Failure::InvalidPattern(_)
            | Failure::BothEndFlags
            | Failure::PermanentWithFor
            | Failure::BothStrengthFlags
            | Failure::ClearConflict
            | Failure::MissingModels
            | Failure::MissingAccount => Exit::USAGE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NoCurrentSession => vec![Line::of(
                "tug: `.` needs CLAUDE_CODE_SESSION_ID or CODEX_THREAD_ID; name a session ID or \
                 title instead",
            )],
            Failure::AmbiguousSession { query, matches } => {
                let mut lines = vec![
                    Line::of("tug: \"")
                        .text(query)
                        .word("\" matches more than one session:"),
                ];
                for (id, title) in matches {
                    let mut line = Line::of("  ").text(id);
                    if let Some(title) = title {
                        line = line.word("  ").text(title);
                    }
                    lines.push(line);
                }
                lines
            }
            Failure::InvalidSession(query) => vec![
                Line::of("tug: \"")
                    .text(query)
                    .word("\" matches no live session and is not a valid session ID"),
            ],
            Failure::InvalidProfile(name) => vec![
                Line::of("tug: \"")
                    .text(name)
                    .word("\" is not a valid profile name"),
            ],
            Failure::InvalidDuration(raw) => vec![
                Line::of("tug: invalid duration \"")
                    .text(raw)
                    .word("\" (use e.g. 30m, 2h, 1h30m, 7d)"),
            ],
            Failure::InvalidPattern(raw) => vec![
                Line::of("tug: invalid model pattern \"")
                    .text(raw)
                    .word("\""),
            ],
            Failure::BothEndFlags => {
                vec![Line::of("tug: choose either --for or --until, not both")]
            }
            Failure::PermanentWithFor => {
                vec![Line::of("tug: --permanent cannot be combined with --for")]
            }
            Failure::BothStrengthFlags => {
                vec![Line::of("tug: choose either --soft or --hard, not both")]
            }
            Failure::ClearConflict => vec![Line::of(
                "tug: --clear cannot be combined with model names, --never, --for, or --until",
            )],
            Failure::MissingModels => {
                vec![Line::of("tug: name at least one model, or pass --clear")]
            }
            Failure::MissingAccount => {
                vec![Line::of("tug: name an account, or pass --profile <name>")]
            }
        }
    }
}

/// Resolved session reference together with its launch ID when known live.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedSession {
    pub(crate) id: String,
    pub(crate) launch: Option<u64>,
}

/// Returns the current session ID from `$CLAUDE_CODE_SESSION_ID` or
/// `$CODEX_THREAD_ID`, trimmed and non-empty.
pub(crate) fn current_session_env(context: &Context) -> Option<&str> {
    for var in ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"] {
        if let Some(value) = context
            .var(var)
            .and_then(|v| v.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(value);
        }
    }
    None
}

/// Resolves `query` against `$CLAUDE_CODE_SESSION_ID` / `$CODEX_THREAD_ID`
/// and live sessions.
pub(crate) async fn resolve(
    client: &Client,
    query: &str,
    context: &Context,
) -> Result<ResolvedSession, Error> {
    if query == "." {
        let Some(raw) = current_session_env(context) else {
            return Err(Failure::NoCurrentSession.into());
        };
        if SessionId::try_from(raw).is_err() {
            return Err(Failure::InvalidSession(Text::new(raw)).into());
        }
        let list = client.sessions(None).await?;
        let launch = list
            .sessions
            .iter()
            .find(|s| s.id.as_str() == raw)
            .and_then(|s| s.launch);
        return Ok(ResolvedSession {
            id: raw.to_owned(),
            launch,
        });
    }
    let list = client.sessions(None).await?;
    resolve_in_list(&list.sessions, query)
}

/// Pure resolver over `sessions` for unit testing and reuse.
pub(crate) fn resolve_in_list(sessions: &[Session], query: &str) -> Result<ResolvedSession, Error> {
    if query.is_empty() {
        return Err(Failure::InvalidSession(Text::new(query)).into());
    }
    if let Some(exact) = sessions.iter().find(|s| s.id.as_str() == query) {
        return Ok(ResolvedSession {
            id: exact.id.as_str().to_owned(),
            launch: exact.launch,
        });
    }
    let folded = query.to_lowercase();
    let matched: Vec<&Session> = sessions
        .iter()
        .filter(|s| {
            s.id.as_str().starts_with(query)
                || s.title
                    .as_ref()
                    .is_some_and(|t| t.as_str().to_lowercase().contains(&folded))
        })
        .collect();
    match matched.as_slice() {
        [one] => Ok(ResolvedSession {
            id: one.id.as_str().to_owned(),
            launch: one.launch,
        }),
        [_, _, ..] => Err(Failure::AmbiguousSession {
            query: Text::new(query),
            matches: matched
                .iter()
                .map(|s| (s.id.clone(), s.title.clone()))
                .collect(),
        }
        .into()),
        [] => {
            if SessionId::try_from(query).is_ok() {
                Ok(ResolvedSession {
                    id: query.to_owned(),
                    launch: None,
                })
            } else {
                Err(Failure::InvalidSession(Text::new(query)).into())
            }
        }
    }
}

/// Expands bare family words (`fable`, `opus`, `sonnet`, `haiku`) into globs
/// (`*fable*`, etc.) and validates the resulting pattern.
pub(crate) fn parsed_model_patterns(words: &[String]) -> Result<Vec<ModelPattern>, Error> {
    words
        .iter()
        .map(|w| {
            ModelPattern::from_cli_word(w)
                .map_err(|_| Error::Session(Failure::InvalidPattern(Text::new(w))))
        })
        .collect()
}

/// Expands bare family words into validated glob strings for wire requests.
pub(crate) fn model_patterns(words: &[String]) -> Result<Vec<String>, Error> {
    Ok(parsed_model_patterns(words)?
        .into_iter()
        .map(|p| p.as_str().to_owned())
        .collect())
}

/// Parses `--for` and `--until` flags into a [`RuleEndSpec`], falling back to
/// `default` when neither is supplied.
pub(crate) fn rule_end(
    for_duration: Option<&str>,
    until: Option<UntilArg>,
    default: RuleEndSpec,
) -> Result<RuleEndSpec, Error> {
    if for_duration.is_some() && until.is_some() {
        return Err(Failure::BothEndFlags.into());
    }
    if let Some(raw) = for_duration {
        let dur = tug_config::parse_duration(raw)
            .ok_or_else(|| Error::Session(Failure::InvalidDuration(Text::new(raw))))?;
        return Ok(RuleEndSpec::For {
            seconds: dur.as_secs().max(1),
        });
    }
    match until {
        Some(UntilArg::Exit) => Ok(RuleEndSpec::SessionEnd),
        Some(UntilArg::Cleared) => Ok(RuleEndSpec::Cleared),
        None => Ok(default),
    }
}

/// Maps CLI `--on-unavailable` into wire [`OnUnavailable`].
pub(crate) fn on_unavailable(arg: OnUnavailableArg) -> OnUnavailable {
    match arg {
        OnUnavailableArg::Fail => OnUnavailable::Fail,
        OnUnavailableArg::Pool => OnUnavailable::Pool,
        OnUnavailableArg::Wait => OnUnavailable::Wait,
    }
}
