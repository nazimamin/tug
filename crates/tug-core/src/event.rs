//! Ordered event log, bounded replay ring buffer, and live subscriber broadcast.
//!
//! Every state change receives a monotonic [`EventId`] inside the pool lock, is retained in a
//! [`REPLAY_CAPACITY`]-entry ring buffer for reconnect replay, and is broadcast to live
//! subscribers.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use tug_domain::{AccountId, Provider, SessionId, Time};

use crate::core::Core;
use crate::error::Error;
use crate::launch::{Exit, LaunchId};
use crate::sign_in::{SignInEnd, SignInId};

/// Maximum number of distinct interned strings retained by [`EventLog`]. Once
/// full, entries no longer referenced by any event in the replay ring are
/// pruned so idle memory stays strictly bounded across long runs.
const INTERN_CAP: usize = 512;

/// Thin-pointer immutable shared string (`Option<SharedStr>` is 8 bytes) used
/// by high-volume request-lifecycle events so a full 4,096-event replay ring
/// shares repeated session, model, method, and path strings instead of holding
/// thousands of duplicate heap allocations.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SharedStr(Arc<String>);

impl SharedStr {
    /// Wraps `value` in a shared string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> SharedStr {
        SharedStr(Arc::new(value.into()))
    }

    /// Borrows the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for SharedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for SharedStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for SharedStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Minimum interval between repeated log lines for high-frequency per-request events
/// (narrowing changes and advisor-bypass routing).
const LOG_THROTTLE_WINDOW: Duration = Duration::from_secs(60);

/// Maximum number of recent events retained in memory for `Last-Event-ID`
/// replay.
pub const REPLAY_CAPACITY: usize = 4_096;

/// One run of the server: four random bytes, written as eight hexadecimal
/// digits. Event numbers start again with each run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId([u8; 4]);

impl RunId {
    /// A new run's ID, from the system's random source.
    pub(crate) fn new() -> Result<RunId, Error> {
        let mut bytes = [0; 4];
        getrandom::fill(&mut bytes).map_err(|_| Error::Random)?;
        Ok(RunId(bytes))
    }

    /// Parses an eight-hex-digit run ID (`7f3a09c2`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<RunId> {
        if raw.len() != 8 || !raw.is_ascii() {
            return None;
        }
        let mut bytes = [0_u8; 4];
        for (i, slot) in bytes.iter_mut().enumerate() {
            let start = i * 2;
            *slot = u8::from_str_radix(raw.get(start..start + 2)?, 16).ok()?;
        }
        Some(RunId(bytes))
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// An event's ID: its run, and its place in the run. The order of IDs is
/// the order in which the state changed. Written as `7f3a09c2:4812`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId {
    /// The run.
    pub run: RunId,
    /// The place in the run, from 1. An ID with 0 names no event: the run
    /// has had none yet.
    pub seq: u64,
}

impl EventId {
    /// Parses `<run_id>:<seq>` (for example, from an SSE `Last-Event-ID`
    /// header or `?after=` query parameter).
    #[must_use]
    pub fn parse(raw: &str) -> Option<EventId> {
        let (run_str, seq_str) = raw.trim().split_once(':')?;
        let run = RunId::parse(run_str)?;
        if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let seq = seq_str.parse::<u64>().ok()?;
        Some(EventId { run, seq })
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.run, self.seq)
    }
}

/// What a replay subscription caught up on before switching to live events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replay {
    /// Zero or more buffered events strictly after the caller's cursor.
    Events(Vec<Arc<Stamped>>),
    /// The caller's cursor belonged to an earlier server run or fell behind
    /// the oldest event still in the ring buffer: reload snapshots.
    Reset,
}

/// One event-stream subscription taken in a single lock hold: the latest event
/// ID at subscription time, any replayed events (or [`Replay::Reset`]), and
/// the live broadcast receiver carrying every subsequent event.
#[derive(Debug)]
pub struct Subscription {
    /// The latest event ID when the subscription opened.
    pub last: EventId,
    /// Events strictly after the requested cursor, or [`Replay::Reset`].
    pub replay: Replay,
    /// Live receiver for events published after `last`.
    pub live: broadcast::Receiver<Arc<Stamped>>,
}

/// An event with its ID and the time it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamped {
    /// Its ID.
    pub id: EventId,
    /// When it happened.
    pub at: Time,
    /// What happened.
    pub event: Event,
}

/// Something that changed. No event holds a token, an email address or
/// message text: an account is named by its ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The pool changed.
    Pool(tug_domain::Event),
    /// A client session sent its first request.
    SessionSeen {
        /// The session.
        session: SessionId,
        /// The launch its first request came from.
        launch: Option<LaunchId>,
    },
    /// A session's title was read or changed.
    SessionTitled {
        /// The session.
        session: SessionId,
    },
    /// `tug claude` registered a launch.
    LaunchRegistered {
        /// The launch.
        launch: LaunchId,
    },
    /// A launch's client ended.
    LaunchEnded {
        /// The launch.
        launch: LaunchId,
        /// How its client ended.
        exit: Exit,
    },
    /// A request presented a launch token the core does not know.
    UnknownLaunchToken,
    /// An account's tokens were renewed.
    LoginRenewed {
        /// The account.
        account: AccountId,
    },
    /// An account's renewals wait after a failure.
    RenewalHeld {
        /// The account.
        account: AccountId,
        /// Until when.
        until: Time,
    },
    /// An account's renewed tokens are in use but not yet in the
    /// credentials file.
    CredentialNotSaved {
        /// The account.
        account: AccountId,
    },
    /// An account's refresh token lapses soon.
    LoginLapsing {
        /// The account.
        account: AccountId,
        /// When it lapses.
        lapses_at: Time,
    },
    /// The settings were read again and are in force.
    Reloaded,
    /// The settings file fails its check, and the settings in force stay.
    ReloadRefused,
    /// A setting changed that takes effect at the next start.
    RestartNeeded {
        /// The setting's key.
        key: &'static str,
    },
    /// A sign-in started.
    SignInStarted {
        /// The sign-in.
        sign_in: SignInId,
    },
    /// A sign-in ended.
    SignInEnded {
        /// The sign-in.
        sign_in: SignInId,
        /// How.
        outcome: SignInEnd,
    },
    /// A sign-in replaced an account's tokens.
    LoginReplaced {
        /// The account.
        account: AccountId,
    },
    /// A pooled request was admitted to an account and dispatched upstream.
    RequestStarted {
        /// Server-assigned monotonic flight ID pairing start and finish events.
        flight_id: u64,
        /// Upstream provider.
        provider: Provider,
        /// Account serving this attempt.
        account: AccountId,
        /// Client session ID, when known.
        session: Option<SharedStr>,
        /// Requested model, when known.
        model: Option<SharedStr>,
        /// Reasoning effort label, when sent.
        effort: Option<SharedStr>,
        /// HTTP method (`POST`, `GET`, ...).
        method: Option<SharedStr>,
        /// Sanitized request path shape (`tug_providers::path_shape`).
        path: Option<SharedStr>,
        /// Whether this request was routed by a pin or reservation.
        pinned: bool,
    },
    /// A pooled request finished (completed, refused, failed, or aborted).
    RequestFinished {
        /// Server-assigned monotonic flight ID pairing start and finish events.
        flight_id: u64,
        /// Upstream provider.
        provider: Provider,
        /// Account that served the request, or `None` for an unserved refusal.
        account: Option<AccountId>,
        /// Client session ID, when known.
        session: Option<SharedStr>,
        /// Requested model, when known.
        model: Option<SharedStr>,
        /// Reasoning effort label, when sent.
        effort: Option<SharedStr>,
        /// HTTP method (`POST`, `GET`, ...).
        method: Option<SharedStr>,
        /// Sanitized request path shape (`tug_providers::path_shape`).
        path: Option<SharedStr>,
        /// Whether this request was routed by a pin or reservation.
        pinned: bool,
        /// Final HTTP status (`499` client abort, `502` cut stream).
        status: u16,
        /// Sanitized upstream error type (at most 32 ASCII chars), when present.
        error_type: Option<SharedStr>,
        /// Non-cached input tokens.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Prompt-cache read tokens.
        cache_read_tokens: u64,
        /// Prompt-cache creation tokens.
        cache_write_tokens: u64,
        /// End-to-end duration in milliseconds.
        duration_ms: u64,
    },
    /// A pooled request finished and its usage (including prompt-cache counts
    /// and reasoning effort) was recorded.
    UsageRecorded {
        /// Upstream provider.
        provider: Provider,
        /// Account that served the request, or `None` for an unserved refusal.
        account: Option<AccountId>,
        /// Client session ID, when known.
        session: Option<SharedStr>,
        /// Requested model, when known.
        model: Option<SharedStr>,
        /// Reasoning effort label, when sent.
        effort: Option<SharedStr>,
        /// Final HTTP status (`499` client abort, `502` cut stream).
        status: u16,
        /// Non-cached input tokens.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Prompt-cache read tokens.
        cache_read_tokens: u64,
        /// Prompt-cache creation tokens.
        cache_write_tokens: u64,
        /// Estimated API-equivalent USD cost in microdollars, when known.
        cost_micro: Option<u64>,
    },
    /// A quota probe cycle finished (periodic or on-demand `POST /v1/probe`).
    ProbeFinished {
        /// Accounts whose probe succeeded.
        ok: u32,
        /// Accounts whose probe failed or timed out.
        failed: u32,
    },
    /// A keep-warm sweep finished (scheduled, periodic, or on-demand).
    WarmupFinished {
        /// Accounts warmed successfully.
        warmed: u32,
        /// Accounts whose warm-up failed or timed out.
        failed: u32,
        /// Accounts skipped before spawning.
        skipped: u32,
    },
    /// A banked Claude reset or Codex reset credit was redeemed.
    ResetRedeemed {
        /// Account that redeemed.
        account: AccountId,
        /// Provider (`Anthropic` or `Codex`).
        provider: Provider,
        /// Whether the redemption was triggered manually (`true`) or automatically for a dry pool (`false`).
        manual: bool,
    },
    /// The server entered drain mode and stopped admitting new proxy requests.
    ServerDraining {
        /// Guarded proxy requests still in flight when draining started.
        in_flight: u32,
    },
    /// The server lifted drain mode and resumed accepting proxy requests.
    ServerDrainLifted,
}

/// The run's events: their numbers, a 4,096-event replay ring buffer, an
/// active-string interner for high-volume request events, and when a quiet
/// event's log line was last written.
#[derive(Debug)]
pub(crate) struct EventLog {
    run: RunId,
    seq: u64,
    buffer: VecDeque<Arc<Stamped>>,
    intern: HashSet<Arc<String>>,
    /// When a line was last logged for a narrowing and for a request routed
    /// without its advisor.
    quiet: [Option<Time>; 2],
}

impl EventLog {
    pub(crate) fn new(run: RunId) -> EventLog {
        EventLog {
            run,
            seq: 0,
            buffer: VecDeque::new(),
            intern: HashSet::new(),
            quiet: [None; 2],
        }
    }

    fn intern_str(&mut self, value: &mut Option<SharedStr>) {
        let Some(slot) = value.as_mut() else {
            return;
        };
        if let Some(existing) = self.intern.get(slot.0.as_ref()) {
            slot.0 = Arc::clone(existing);
            return;
        }
        if self.intern.len() >= INTERN_CAP {
            self.intern.retain(|s| Arc::strong_count(s) > 1);
        }
        if self.intern.len() < INTERN_CAP {
            self.intern.insert(Arc::clone(&slot.0));
        }
    }

    fn intern_event(&mut self, event: &mut Event) {
        if let Event::RequestStarted {
            session,
            model,
            effort,
            method,
            path,
            ..
        } = event
        {
            self.intern_str(session);
            self.intern_str(model);
            self.intern_str(effort);
            self.intern_str(method);
            self.intern_str(path);
        } else if let Event::RequestFinished {
            session,
            model,
            effort,
            method,
            path,
            error_type,
            ..
        } = event
        {
            self.intern_str(session);
            self.intern_str(model);
            self.intern_str(effort);
            self.intern_str(method);
            self.intern_str(path);
            self.intern_str(error_type);
        } else if let Event::UsageRecorded {
            session,
            model,
            effort,
            ..
        } = event
        {
            self.intern_str(session);
            self.intern_str(model);
            self.intern_str(effort);
        }
    }

    /// The ID of the last event, or the run's ID 0 when it has had none.
    pub(crate) fn last(&self) -> EventId {
        EventId {
            run: self.run,
            seq: self.seq,
        }
    }

    /// Numbers `event`, appends it to the bounded replay ring buffer, and
    /// reports whether its log line is due: a narrowing and a request routed
    /// without its advisor come with every such request, and are logged once
    /// a minute at most. The events themselves all go out.
    pub(crate) fn push(&mut self, at: Time, mut event: Event) -> (Arc<Stamped>, bool) {
        self.seq = self.seq.saturating_add(1);
        self.intern_event(&mut event);
        let logged = match log_throttle_slot(&event) {
            Some(index) => {
                let due = self.quiet[index].is_none_or(|last| at - last >= LOG_THROTTLE_WINDOW);
                if due {
                    self.quiet[index] = Some(at);
                }
                due
            }
            None => true,
        };
        let stamped = Arc::new(Stamped {
            id: self.last(),
            at,
            event,
        });
        if self.buffer.len() >= REPLAY_CAPACITY {
            self.buffer.pop_front();
        }
        self.buffer.push_back(Arc::clone(&stamped));
        (stamped, logged)
    }

    /// Computes what to replay for a subscriber resuming from `after`.
    ///
    /// - `None` starts live with no replay.
    /// - Another [`RunId`] or a sequence number past `self.seq` returns
    ///   [`Replay::Reset`].
    /// - A cursor equal to `self.seq` is already caught up (`Events([])`).
    /// - A cursor older than `oldest_buffered - 1` lost evicted events and
    ///   returns [`Replay::Reset`].
    /// - Otherwise returns all buffered events with `id.seq > after.seq`.
    pub(crate) fn replay(&self, after: Option<EventId>) -> Replay {
        let Some(cursor) = after else {
            return Replay::Events(Vec::new());
        };
        if cursor.run != self.run || cursor.seq > self.seq {
            return Replay::Reset;
        }
        if cursor.seq == self.seq {
            return Replay::Events(Vec::new());
        }
        let Some(oldest) = self.buffer.front().map(|e| e.id.seq) else {
            return Replay::Reset;
        };
        if cursor.seq.saturating_add(1) < oldest {
            return Replay::Reset;
        }
        let events = self
            .buffer
            .iter()
            .filter(|e| e.id.seq > cursor.seq)
            .cloned()
            .collect();
        Replay::Events(events)
    }
}

/// Returns the rate-limit slot index for per-request events whose log output is throttled.
fn log_throttle_slot(event: &Event) -> Option<usize> {
    let Event::Pool(pool_event) = event else {
        return None;
    };
    if matches!(pool_event, tug_domain::Event::NarrowingChanged { .. }) {
        Some(0)
    } else if matches!(pool_event, tug_domain::Event::RoutedWithoutAdvisor { .. }) {
        Some(1)
    } else {
        None
    }
}

/// Writes an event's log line. The event's `Debug` names accounts by ID and
/// holds no secret.
pub(crate) fn log(stamped: &Stamped) {
    match &stamped.event {
        Event::UnknownLaunchToken => {
            tracing::warn!(id = %stamped.id, "a request presented a launch token that is not known");
        }
        Event::LoginLapsing { account, lapses_at } => {
            // The server's warning ahead of a refresh token's lapse, at most
            // once a day for each account. It names the account by its ID.
            let lapsed = lapses_at.as_millis() <= stamped.at.as_millis();
            tracing::warn!(
                id = %stamped.id,
                %account,
                lapses_at = lapses_at.as_millis(),
                lapsed,
                "an account's refresh token lapses within five days, or has lapsed: sign it in again"
            );
        }
        Event::Pool(pool_event) => log_pool(stamped, pool_event),
        Event::UsageRecorded { .. }
        | Event::RequestStarted { .. }
        | Event::RequestFinished { .. } => {
            tracing::debug!(id = %stamped.id, event = ?stamped.event, "activity");
        }
        Event::SessionSeen { .. }
        | Event::SessionTitled { .. }
        | Event::LaunchRegistered { .. }
        | Event::LaunchEnded { .. }
        | Event::LoginRenewed { .. }
        | Event::RenewalHeld { .. }
        | Event::CredentialNotSaved { .. }
        | Event::Reloaded
        | Event::ReloadRefused
        | Event::RestartNeeded { .. }
        | Event::SignInStarted { .. }
        | Event::SignInEnded { .. }
        | Event::LoginReplaced { .. }
        | Event::ProbeFinished { .. }
        | Event::WarmupFinished { .. }
        | Event::ResetRedeemed { .. }
        | Event::ServerDraining { .. }
        | Event::ServerDrainLifted => {
            tracing::info!(id = %stamped.id, event = ?stamped.event, "changed");
        }
    }
}

fn log_pool(stamped: &Stamped, pool_event: &tug_domain::Event) {
    if log_pool_billing(stamped, pool_event) {
        return;
    }
    if let tug_domain::Event::SubscriptionLost { account, plan } = pool_event {
        tracing::warn!(
            id = %stamped.id,
            %account,
            plan = plan.as_str(),
            "an account's subscription plan no longer appears on its profile"
        );
    } else if let tug_domain::Event::CredentialRejected {
        account,
        until,
        count,
    } = pool_event
    {
        tracing::warn!(
            id = %stamped.id,
            %account,
            until = until.as_millis(),
            count = *count,
            "an API-key account was rejected with 401 and placed on cooldown"
        );
    } else if let tug_domain::Event::RoutingFailed { account, until } = pool_event {
        tracing::warn!(
            id = %stamped.id,
            %account,
            until = until.as_millis(),
            "an account's routing proxy could not be reached; cooling down for failover"
        );
    } else {
        tracing::info!(id = %stamped.id, event = ?stamped.event, "changed");
    }
}

fn log_pool_billing(stamped: &Stamped, pool_event: &tug_domain::Event) -> bool {
    if let tug_domain::Event::SpendEnabled { account } = pool_event {
        tracing::info!(
            id = %stamped.id,
            %account,
            "an account can bill real money past its plan limits"
        );
    } else if let tug_domain::Event::SpendStarted { account } = pool_event {
        tracing::warn!(
            id = %stamped.id,
            %account,
            "an account has started spending real money past its plan limits"
        );
    } else if let tug_domain::Event::ExtraUsageEntered { account, tier, .. } = pool_event {
        tracing::warn!(
            id = %stamped.id,
            %account,
            ?tier,
            "pool entered extra-usage fallback"
        );
    } else if let tug_domain::Event::ExtraUsageLeft { account, .. } = pool_event {
        tracing::info!(
            id = %stamped.id,
            %account,
            "pool left extra-usage fallback"
        );
    } else {
        return false;
    }
    true
}

impl Core {
    /// Subscribes to live events starting after the returned [`EventId`].
    ///
    /// Both the latest event ID and the broadcast receiver are captured under a single lock hold,
    /// so a caller that subsequently loads a snapshot can ignore events already reflected in it.
    /// Subscribers that fall more than 256 events behind receive a lag error from the channel.
    #[must_use]
    pub fn subscribe(&self) -> (EventId, broadcast::Receiver<Arc<Stamped>>) {
        let sub = self.subscribe_after(None);
        (sub.last, sub.live)
    }

    /// Subscribes to the event stream, replaying buffered events strictly
    /// after `after` (or returning [`Replay::Reset`] when `after` is stale or
    /// belongs to an earlier run) and attaching a live broadcast receiver in
    /// the same lock hold so no event can be missed between replay and live.
    #[must_use]
    pub fn subscribe_after(&self, after: Option<EventId>) -> Subscription {
        let events = &self.inner().outlets.events;
        self.with(|state, _, _| Subscription {
            last: state.log.last(),
            replay: state.log.replay(after),
            live: events.subscribe(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IDs are written as the run's eight digits and the number, and parse back.
    #[test]
    fn an_id_is_written_as_its_run_and_number() {
        let id = EventId {
            run: RunId([0x7f, 0x3a, 0x09, 0xc2]),
            seq: 4812,
        };
        assert_eq!(id.to_string(), "7f3a09c2:4812");
        assert_eq!(EventId::parse("7f3a09c2:4812"), Some(id));
        assert_eq!(
            EventId::parse(" 7F3A09C2:0 "),
            Some(EventId {
                run: id.run,
                seq: 0
            })
        );
        for bad in [
            "",
            "7f3a09c:1",
            "7f3a09c2:",
            "7f3a09c2:-1",
            "zzzzzzzz:1",
            "7f3a09c2",
        ] {
            assert_eq!(EventId::parse(bad), None, "{bad:?}");
        }
    }

    /// The log keeps the newest 4,096 events, numbers each one after the
    /// last, and logs a per-request event once a minute at most.
    #[test]
    fn the_log_keeps_the_newest_events_and_quiets_per_request_ones() {
        let at = Time::from_millis(1_800_000_000_000);
        let mut log = EventLog::new(RunId([1, 2, 3, 4]));
        assert_eq!(log.last().seq, 0);
        let narrowing = || {
            let provider = tug_domain::Provider::Anthropic;
            Event::Pool(tug_domain::Event::NarrowingChanged { provider })
        };
        let logged: Vec<bool> = [
            at,
            at + Duration::from_secs(59),
            at + Duration::from_secs(60),
        ]
        .into_iter()
        .map(|at| log.push(at, narrowing()).1)
        .collect();
        assert_eq!(logged, [true, false, true]);
        assert!(log.push(at, Event::Reloaded).1);
        assert_eq!(log.last().seq, 4);
    }

    #[test]
    fn replay_ring_returns_missed_events_in_same_run() {
        let at = Time::from_millis(1_800_000_000_000);
        let run = RunId([0xaa, 0xbb, 0xcc, 0xdd]);
        let mut log = EventLog::new(run);

        assert_eq!(log.replay(None), Replay::Events(Vec::new()));
        assert_eq!(
            log.replay(Some(EventId { run, seq: 0 })),
            Replay::Events(Vec::new())
        );

        for _ in 0..5 {
            log.push(at, Event::Reloaded);
        }
        let Replay::Events(missed) = log.replay(Some(EventId { run, seq: 2 })) else {
            panic!("expected replayed events");
        };
        let seqs: Vec<u64> = missed.iter().map(|e| e.id.seq).collect();
        assert_eq!(seqs, [3, 4, 5]);
        assert_eq!(
            log.replay(Some(EventId { run, seq: 5 })),
            Replay::Events(Vec::new())
        );
    }

    #[test]
    fn replay_ring_resets_when_evicted_or_other_run() {
        let at = Time::from_millis(1_800_000_000_000);
        let run = RunId([0xaa, 0xbb, 0xcc, 0xdd]);
        let other = RunId([0x11, 0x22, 0x33, 0x44]);
        let mut log = EventLog::new(run);

        assert_eq!(
            log.replay(Some(EventId { run: other, seq: 0 })),
            Replay::Reset
        );
        assert_eq!(log.replay(Some(EventId { run, seq: 1 })), Replay::Reset);

        for _ in 0..(REPLAY_CAPACITY + 10) {
            log.push(at, Event::Reloaded);
        }
        let total = u64::try_from(REPLAY_CAPACITY + 10).unwrap();
        let oldest = total - u64::try_from(REPLAY_CAPACITY).unwrap() + 1;
        assert_eq!(
            log.replay(Some(EventId {
                run,
                seq: oldest - 2
            })),
            Replay::Reset
        );
        let Replay::Events(all) = log.replay(Some(EventId {
            run,
            seq: oldest - 1,
        })) else {
            panic!("expected exact boundary replay");
        };
        assert_eq!(all.len(), REPLAY_CAPACITY);
        assert_eq!(all.first().unwrap().id.seq, oldest);
        assert_eq!(all.last().unwrap().id.seq, total);
    }

    #[test]
    fn event_log_interns_shared_strings_bounds_stamped_size_and_prunes_evicted_entries() {
        assert!(
            std::mem::size_of::<Option<SharedStr>>() == std::mem::size_of::<usize>(),
            "Option<SharedStr> should fit in one pointer"
        );
        assert!(
            std::mem::size_of::<Stamped>() <= 160,
            "Stamped grew to {} bytes",
            std::mem::size_of::<Stamped>()
        );
        let at = Time::from_millis(1_800_000_000_000);
        let mut log = EventLog::new(RunId([1, 2, 3, 4]));
        let (first, _) = log.push(
            at,
            Event::RequestStarted {
                flight_id: 1,
                provider: Provider::Anthropic,
                account: AccountId::from(1),
                session: Some(SharedStr::new("sess-a")),
                model: Some(SharedStr::new("claude-opus-5")),
                effort: None,
                method: Some(SharedStr::new("POST")),
                path: Some(SharedStr::new("/v1/messages")),
                pinned: false,
            },
        );
        let (second, _) = log.push(
            at,
            Event::RequestStarted {
                flight_id: 2,
                provider: Provider::Anthropic,
                account: AccountId::from(1),
                session: Some(SharedStr::new("sess-a")),
                model: Some(SharedStr::new("claude-opus-5")),
                effort: None,
                method: Some(SharedStr::new("POST")),
                path: Some(SharedStr::new("/v1/messages")),
                pinned: false,
            },
        );
        let (Event::RequestStarted { model: m1, .. }, Event::RequestStarted { model: m2, .. }) =
            (&first.event, &second.event)
        else {
            panic!("expected RequestStarted");
        };
        assert!(Arc::ptr_eq(
            &m1.as_ref().unwrap().0,
            &m2.as_ref().unwrap().0
        ));

        // Fill past REPLAY_CAPACITY with distinct session labels to verify intern pruning.
        for i in 0..(REPLAY_CAPACITY + INTERN_CAP + 32) {
            log.push(
                at,
                Event::RequestStarted {
                    flight_id: u64::try_from(i).unwrap(),
                    provider: Provider::Anthropic,
                    account: AccountId::from(1),
                    session: Some(SharedStr::new(format!("ephemeral-session-{i}"))),
                    model: None,
                    effort: None,
                    method: None,
                    path: None,
                    pinned: false,
                },
            );
        }
        assert!(log.intern.len() <= INTERN_CAP);
    }
}
