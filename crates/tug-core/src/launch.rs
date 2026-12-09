//! Registered client launches (`tug claude`, `tug codex`, `tug env`) and launch-token lookup.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tug_config::ClientMode;
use tug_domain::{
    AccountChoice, ModelChoice, OnUnavailable, ProfileName, Reservation, Rule, RuleEnd, RuleId,
    RuleScope, Time, When,
};

use crate::core::{Changed, Core};
use crate::error::Error;
use crate::event::Event;

/// Maximum number of unknown token hashes cached so each is logged at most once.
const UNKNOWN_TOKEN_CACHE_CAP: usize = 64;
/// Number of random bytes used to generate each launch token.
const TOKEN_BYTES: usize = 32;
/// Schema version written by [`NewLaunch::body`].
///
/// Version 2 adds optional `profile` and `rule_id` fields while remaining backward-compatible with
/// version 1 records.
const BODY_VERSION: u32 = 2;

/// A launch's identity. The core mints it and never uses one twice.
pub use tug_domain::LaunchId;

/// The secret a launch's client presents, 64 hexadecimal characters. It is
/// handed out once, when the launch is registered. Its `Debug` prints
/// `[redacted]`.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchToken(Box<str>);

impl LaunchToken {
    /// A new token: 32 bytes from the system's random source, written as 64
    /// lower-case hexadecimal characters.
    pub(crate) fn mint() -> Result<LaunchToken, Error> {
        let mut bytes = [0; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(|_| Error::Random)?;
        let mut text = String::with_capacity(2 * TOKEN_BYTES);
        for byte in bytes {
            // Writing to a string cannot fail.
            let _ = write!(text, "{byte:02x}");
        }
        Ok(LaunchToken(text.into()))
    }

    /// The token's text, for the client's environment and nothing else.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The SHA-256 of the token's text, as the store keeps it and as
    /// [`Core::launch_of`] looks a token up.
    pub(crate) fn hash(&self) -> [u8; 32] {
        hash(&self.0)
    }
}

/// The SHA-256 of a token's text.
fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl fmt::Debug for LaunchToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LaunchToken([redacted])")
    }
}

/// Which client a launch starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Client {
    /// Claude Code.
    ClaudeCode,
    /// OpenAI Codex CLI.
    Codex,
}

/// When a launch rule ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaunchRuleEnd {
    /// Ends when the launched client exits (default for launches).
    #[default]
    SessionEnd,
    /// Stays until explicitly cleared (used by permanent reservations).
    Cleared,
    /// Ends after `duration` from launch registration.
    For(Duration),
    /// Ends at a fixed timestamp.
    At(Time),
}

impl LaunchRuleEnd {
    pub(crate) fn resolve(self, now: Time) -> RuleEnd {
        match self {
            LaunchRuleEnd::SessionEnd => RuleEnd::SessionEnd,
            LaunchRuleEnd::Cleared => RuleEnd::Cleared,
            LaunchRuleEnd::For(dur) => RuleEnd::At(now + dur),
            LaunchRuleEnd::At(at) => RuleEnd::At(at),
        }
    }
}

/// Optional routing rule attached to a launch (`tug claude` flags or `TC_ACCT`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchRuleSpec {
    /// Optional provider/model filter.
    pub when: When,
    /// Optional account choice (`Prefer` or `Only`).
    pub accounts: Option<AccountChoice>,
    /// Optional model hold (`Only`) or block (`Never`).
    pub model: Option<ModelChoice>,
    /// Optional launch reservation.
    pub reserve: Option<Reservation>,
    /// Optional unavailable policy.
    pub on_unavailable: Option<OnUnavailable>,
    /// When the launch rule ends.
    pub ends: LaunchRuleEnd,
}

impl LaunchRuleSpec {
    /// Materializes a [`Rule`] scoped to `launch` with minted `id` at `now`.
    pub(crate) fn into_rule(self, id: RuleId, launch: LaunchId, now: Time) -> Rule {
        let ends = if self.reserve.as_ref().is_some_and(|r| r.permanent) {
            RuleEnd::Cleared
        } else {
            self.ends.resolve(now)
        };
        Rule {
            id,
            scope: RuleScope::Launch(launch),
            when: self.when,
            accounts: self.accounts,
            model: self.model,
            reserve: self.reserve,
            bucket: None,
            on_unavailable: self.on_unavailable,
            color: None,
            ends,
            created_at: now,
            last_seen_at: now,
            order: 0,
        }
    }
}

/// What `tug claude` asks to register. It never holds the client's arguments,
/// which can carry a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLaunch {
    /// The client it starts.
    pub client: Client,
    /// The folder it starts in.
    pub cwd: PathBuf,
    /// The process ID of `tug claude`, or `0` for a detached shell export such as
    /// `tug env` whose launch stays alive until explicitly cleared or expired.
    pub pid: u32,
    /// How the client reaches the proxy.
    pub mode: ClientMode,
    /// The client's own config folder, when `tug claude` was given one.
    pub claude_config_dir: Option<PathBuf>,
    /// Optional named profile (`--profile <name>`).
    pub profile: Option<ProfileName>,
    /// Optional launch-scoped rule (`--account`, `--prefer`, `--reserve`,
    /// `--hold-model`, or `TC_ACCT`).
    pub rule: Option<LaunchRuleSpec>,
}

impl NewLaunch {
    /// The core's record of the launch, version 2: the client, the folder,
    /// the process ID of `tug claude`, the mode, the client's config folder, and
    /// optional `profile` and `rule_id`. It never holds the client's arguments,
    /// which can carry a prompt.
    pub(crate) fn body(&self, rule_id: Option<&RuleId>) -> (u32, Value) {
        let client = match self.client {
            Client::ClaudeCode => "claude-code",
            Client::Codex => "codex",
        };
        let mode = match self.mode {
            ClientMode::Mitm => "mitm",
            ClientMode::BaseUrl => "base-url",
        };
        let body = json!({
            "client": client,
            "cwd": self.cwd.to_string_lossy(),
            "pid": self.pid,
            "mode": mode,
            "claude_config_dir": self.claude_config_dir.as_ref().map(|dir| dir.to_string_lossy()),
            "profile": self.profile.as_ref().map(ProfileName::as_str),
            "rule_id": rule_id.map(RuleId::as_str),
        });
        (BODY_VERSION, body)
    }
}

/// A launch that has not ended, as the store keeps it: its ID, the SHA-256
/// of its token, when it started, and the core's own record of it as a
/// versioned body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The launch.
    pub id: LaunchId,
    /// The SHA-256 of its token.
    pub token_hash: [u8; 32],
    /// When it was registered.
    pub started_at: Time,
    /// The core's record, with its version.
    pub body: (u32, serde_json::Value),
}

/// A launch just registered, with its token, which is given out this once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    /// The launch.
    pub launch: LaunchId,
    /// The token its client presents.
    pub token: LaunchToken,
}

/// How a launch's client ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Exit {
    /// Its exit code, when it exited.
    pub code: Option<i32>,
    /// The signal that ended it, when one did.
    pub signal: Option<i32>,
}

/// The launches that have not ended, by the hash of their token, and the
/// unknown hashes already logged.
#[derive(Debug, Default)]
pub(crate) struct Launches {
    by_hash: HashMap<[u8; 32], Launch>,
    unknown: VecDeque<[u8; 32]>,
}

impl Launches {
    /// The launches `kept`, as the store gave them back at start.
    pub(crate) fn new(kept: Vec<Launch>) -> Launches {
        let by_hash = kept
            .into_iter()
            .map(|launch| (launch.token_hash, launch))
            .collect();
        Launches {
            by_hash,
            unknown: VecDeque::new(),
        }
    }

    /// Keeps a launch just registered.
    pub(crate) fn add(&mut self, launch: Launch) {
        self.by_hash.insert(launch.token_hash, launch);
    }

    /// Whether `launch` is known and has not ended.
    pub(crate) fn has(&self, launch: LaunchId) -> bool {
        self.by_hash.values().any(|kept| kept.id == launch)
    }

    /// Every running launch ID.
    pub(crate) fn ids(&self) -> impl Iterator<Item = LaunchId> + '_ {
        self.by_hash.values().map(|kept| kept.id)
    }

    /// The config folder of `launch`'s client, when the launch is known and
    /// its record (version 1 or 2) names one. Session titles of the launch are
    /// read under it.
    pub(crate) fn config_dir(&self, launch: LaunchId) -> Option<PathBuf> {
        self.text_of(launch, "claude_config_dir").map(PathBuf::from)
    }

    /// The folder `launch`'s client started in, when the launch is known and
    /// its record (version 1 or 2) names one. A session copies it at its first
    /// request, so the session list keeps it after the launch has ended.
    pub(crate) fn cwd(&self, launch: LaunchId) -> Option<PathBuf> {
        self.text_of(launch, "cwd").map(PathBuf::from)
    }

    /// The named profile of `launch`, when its version-2 record names one.
    pub(crate) fn profile(&self, launch: LaunchId) -> Option<ProfileName> {
        self.text_of(launch, "profile")
            .and_then(|s| ProfileName::new(s).ok())
    }

    /// The process ID and registration time of `launch`, when known.
    pub(crate) fn process(&self, launch: LaunchId) -> Option<(u32, Time)> {
        let kept = self.by_hash.values().find(|kept| kept.id == launch)?;
        let (version, body) = &kept.body;
        if *version != 1 && *version != BODY_VERSION {
            return None;
        }
        let pid = body.get("pid").and_then(Value::as_u64)?;
        let pid = u32::try_from(pid).ok()?;
        Some((pid, kept.started_at))
    }

    /// Snapshots `(launch_id, profile, started_at)` for every restored launch
    /// that named a profile, so startup re-attaches non-permanent profile
    /// reservations across server restarts.
    pub(crate) fn profile_launches(&self) -> Vec<(LaunchId, ProfileName, Time)> {
        self.by_hash
            .values()
            .filter_map(|kept| {
                let (version, body) = &kept.body;
                if *version != 1 && *version != BODY_VERSION {
                    return None;
                }
                let raw = body.get("profile").and_then(Value::as_str)?;
                let profile = ProfileName::new(raw).ok()?;
                Some((kept.id, profile, kept.started_at))
            })
            .collect()
    }

    /// Snapshots `(launch_id, pid, started_at)` for every known launch whose
    /// version-1 or version-2 record names a non-zero process ID, so upkeep can
    /// probe each process (including PID reuse via start time) outside the lock.
    pub(crate) fn pids(&self) -> Vec<(LaunchId, u32, Time)> {
        self.by_hash
            .values()
            .filter_map(|kept| {
                let (version, body) = &kept.body;
                if *version != 1 && *version != BODY_VERSION {
                    return None;
                }
                let pid = body.get("pid").and_then(serde_json::Value::as_u64)?;
                let pid = u32::try_from(pid).ok().filter(|&p| p > 0)?;
                Some((kept.id, pid, kept.started_at))
            })
            .collect()
    }

    /// The text field `key` of `launch`'s record (version 1 or 2), when it is
    /// there and not empty.
    fn text_of(&self, launch: LaunchId, key: &str) -> Option<&str> {
        let kept = self.by_hash.values().find(|kept| kept.id == launch)?;
        let (version, body) = &kept.body;
        if *version != 1 && *version != BODY_VERSION {
            return None;
        }
        let text = body.get(key)?.as_str()?;
        (!text.is_empty()).then_some(text)
    }

    /// Forgets `launch`, whose client ended.
    pub(crate) fn end(&mut self, launch: LaunchId) {
        self.by_hash.retain(|_, kept| kept.id != launch);
    }

    /// Looks up the active launch whose token hashes to `hash`.
    ///
    /// Emits [`Event::UnknownLaunchToken`] once for each unknown hash while it
    /// remains in the 64-entry deduplication cache.
    fn lookup(&mut self, hash: &[u8; 32], changed: &mut Changed) -> Option<LaunchId> {
        if let Some(launch) = self.by_hash.get(hash) {
            return Some(launch.id);
        }
        if !self.unknown.contains(hash) {
            if self.unknown.len() == UNKNOWN_TOKEN_CACHE_CAP {
                self.unknown.pop_front();
            }
            self.unknown.push_back(*hash);
            changed.event(Event::UnknownLaunchToken);
        }
        None
    }
}

impl Core {
    /// Resolves a client's launch token to its active [`LaunchId`].
    ///
    /// Hashes `token` with SHA-256 and looks up the active launch table. Returns
    /// `None` when unknown (the request proceeds without a launch), logging each
    /// distinct unknown token at most once without recording the token value.
    #[must_use]
    pub fn launch_of(&self, token: &str) -> Option<LaunchId> {
        let hash = hash(token);
        self.with(|state, changed, _| state.launches.lookup(&hash, changed))
    }
}
