//! Persistence messages emitted by [`Core`](crate::Core) for the store writer to drain.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio::sync::oneshot;
use tug_domain::{
    AccountId, AffinitySnapshot, BurnRateSlot, NoticeState, OutsideSpendSlot, Provider,
    QuotaSample, Record, Role, RuleId, SessionId, Text, Time,
};

use crate::launch::{Launch, LaunchId, LaunchToken};
use crate::login::Credential;
use crate::sync::CallbackToken;

const PENDING: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;
const CANCELLED: u8 = 3;

/// Three-state gate coordinating an interactive save timeout with the store's
/// writer thread so a timed-out write either never starts or is awaited to
/// completion, preventing memory and disk from diverging.
#[derive(Clone)]
pub struct SaveGate(Arc<AtomicU8>);

impl SaveGate {
    /// Creates a gate in the pending state.
    #[must_use]
    pub fn new() -> SaveGate {
        SaveGate(Arc::new(AtomicU8::new(PENDING)))
    }

    /// Transitions from pending to running. Returns `true` if the writer may
    /// start the transaction, or `false` if the caller already cancelled it.
    #[must_use]
    pub fn try_start(&self) -> bool {
        self.0
            .compare_exchange(PENDING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Marks a running write as finished.
    pub fn finish(&self) {
        self.0.store(DONE, Ordering::Release);
    }

    /// Transitions from pending to cancelled. Returns `true` if the write was
    /// cancelled before starting, or `false` if the writer already started or
    /// finished it.
    #[must_use]
    pub fn try_cancel(&self) -> bool {
        self.0
            .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl Default for SaveGate {
    fn default() -> SaveGate {
        SaveGate::new()
    }
}

impl fmt::Debug for SaveGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.0.load(Ordering::Acquire) {
            PENDING => "Pending",
            RUNNING => "Running",
            DONE => "Done",
            CANCELLED => "Cancelled",
            _ => "Unknown",
        };
        f.debug_tuple("SaveGate").field(&state).finish()
    }
}

/// A persistence message sent from [`Core`](crate::Core) to the store writer.
///
/// Batched variants are fire-and-forget and may be dropped on channel saturation or crash. All
/// interactive variants carry an [`Ack`] channel that the store resolves once the write commits or
/// fails.
#[derive(Debug)]
pub enum Save {
    /// A record of change that a request or a lapse made. Losing it to a
    /// crash costs what traffic teaches again.
    Batched(Record),
    /// Records an operator's change needs on disk before it takes effect.
    Records {
        /// The records, in order.
        records: Vec<Record>,
        /// Answered once they are on disk.
        done: Ack,
        /// Optional cancellation gate for bounded interactive saves.
        gate: Option<SaveGate>,
    },
    /// An account's tokens, new or renewed.
    Credential {
        /// The account.
        account: AccountId,
        /// Its tokens.
        credential: Credential,
        /// Answered once they are on disk.
        done: Ack,
    },
    /// The removal of an account's tokens.
    RemoveCredential {
        /// The account.
        account: AccountId,
        /// Answered once they are gone from disk.
        done: Ack,
    },
    /// A launch just registered, together with any launch rule records written
    /// atomically in the same transaction. The token travels with it because
    /// the store builds its hash from the token and from nothing else.
    Launch {
        /// The launch.
        launch: Launch,
        /// Its token.
        token: LaunchToken,
        /// Optional rule records persisted atomically with the launch row.
        records: Vec<Record>,
        /// Answered once it is on disk.
        done: Ack,
        /// Optional cancellation gate for bounded interactive saves.
        gate: Option<SaveGate>,
    },
    /// A launch whose client ended, together with any rule removal records
    /// written atomically in the same transaction.
    LaunchEnded {
        /// The launch.
        launch: LaunchId,
        /// When its client ended.
        at: Time,
        /// Optional rule removal records persisted atomically with the end row.
        records: Vec<Record>,
        /// Answered once it is on disk.
        done: Ack,
        /// Optional cancellation gate for bounded interactive saves.
        gate: Option<SaveGate>,
    },
    /// A batched session metadata upsert (`sessions` table).
    Session(SessionSave),
    /// A batched routing decision trail row (`decisions` table).
    Decision(DecisionSave),
    /// A batched usage ledger row (`usage_ledger` table).
    Usage(UsageSave),
    /// A batched retention prune for history tables.
    Prune(PruneSave),
    /// A batched EWMA burn-rate learner slot upsert (`burn_rates` table).
    BurnRate {
        /// The account.
        account: AccountId,
        /// The weekly bucket key (`"unified7d"`, `"unified7dFable"`, ...).
        bucket: String,
        /// The updated slot.
        slot: BurnRateSlot,
    },
    /// A batched outside-proxy spend slot upsert (`outside_spend` table).
    OutsideSpend {
        /// The account.
        account: AccountId,
        /// Canonical weekly bucket key.
        bucket: String,
        /// The updated slot.
        slot: OutsideSpendSlot,
    },
    /// A batched 15-minute quota series sample (`quota_series` table).
    QuotaSample {
        /// The account.
        account: AccountId,
        /// The recorded sample.
        sample: QuotaSample,
    },
    /// A batched quota series age and cap prune (`quota_series` table).
    PruneSeries {
        /// Drop samples older than `min_at`.
        min_at: Time,
        /// Drop future-dated samples later than `max_at`.
        max_at: Time,
    },
    /// A batched AIMD concurrency cap upsert (`conc_caps` table).
    ConcCap {
        /// The account.
        account: AccountId,
        /// Learned concurrency cap.
        cap: f64,
    },
    /// A batched session-affinity snapshot upsert (`Some`) or clear (`None`)
    /// (`session_affinity` table).
    SessionAffinity(Option<AffinitySnapshot>),
    /// A batched client-key and usage-dimension sliding state upsert (`Some`)
    /// or clear (`None`) (`client_usage_state` table).
    ClientUsage(Option<(u32, serde_json::Value)>),
    /// A batched prepaid API credit ledger upsert (`Some`) or deletion (`None`)
    /// (`credit_ledgers` table).
    CreditLedger {
        /// The account.
        account: AccountId,
        /// `(body_version, json)` to upsert, or `None` to remove.
        body: Option<(u32, serde_json::Value)>,
    },
    /// An acknowledged Stop-hook once-only advice notice state upsert
    /// (`advice_notices` table), committed before `tug hook stop` prints.
    AdviceNotice {
        /// Session ID.
        session: SessionId,
        /// Updated once-only notice flags.
        state: NoticeState,
        /// Timestamp of the update.
        now: Time,
        /// Answered once it is on disk.
        done: Ack,
    },
    /// Persists (`Some`) or deletes (`None`) the `callback.net` cross-machine
    /// sync session token in `<state_dir>/callback.json` (`0600`).
    CallbackToken {
        /// The token to write, or `None` to remove the file.
        token: Option<CallbackToken>,
        /// Answered once the file is updated on disk.
        done: Ack,
    },
}

/// Session metadata sent to the store's batched writer (`sessions` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSave {
    /// Client session ID.
    pub id: SessionId,
    /// Client program name (for example `"claude-code"`).
    pub client: String,
    /// Associated launch ID, if started through `tug claude` or `tug env`.
    pub launch_id: Option<LaunchId>,
    /// Working directory path, sanitized.
    pub folder: Option<Text>,
    /// Client process ID, if known.
    pub pid: Option<u32>,
    /// Client process start time, if known.
    pub pid_started_at: Option<Time>,
    /// Human-readable session title, sanitized.
    pub title: Option<Text>,
    /// First time this session was observed.
    pub first_seen_at: Time,
    /// Most recent time this session was observed.
    pub last_seen_at: Time,
}

/// One account passed over during a routing decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassedOverSave {
    /// Account ID passed over.
    pub account_id: u64,
    /// Stable reason code (`"tried"`, `"ranked"`, or unavailability reason).
    pub reason: String,
}

/// Routing decision audit row sent to the store's batched writer (`decisions` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionSave {
    /// Decision timestamp.
    pub ts: Time,
    /// Correlation request ID, if present.
    pub request_id: Option<String>,
    /// Client session ID, if present.
    pub session_id: Option<SessionId>,
    /// Launch ID, if present.
    pub launch_id: Option<LaunchId>,
    /// Provider for the request.
    pub provider: Provider,
    /// Requested model ID.
    pub model: Option<String>,
    /// Declared advisor model ID, if any.
    pub advisor_model: Option<String>,
    /// Request role (`Main` or `Subagent`).
    pub role: Role,
    /// Chosen account ID (`None` for wait or refusal).
    pub account_id: Option<AccountId>,
    /// `"serve"`, `"wait"`, or `"refuse"`.
    pub outcome_kind: String,
    /// Stable `How` code for `"serve"`.
    pub how: Option<String>,
    /// Stable refusal reason code for `"refuse"`.
    pub reason: Option<String>,
    /// Whether this decision changed the session/model's account placement.
    pub moved: bool,
    /// Previous account ID when `moved` is `true`.
    pub from_account_id: Option<AccountId>,
    /// Accounts skipped during selection.
    pub passed_over: Vec<PassedOverSave>,
    /// Rule IDs that participated in this decision.
    pub rule_ids: Vec<RuleId>,
}

/// Usage ledger row sent to the store's batched writer (`usage_ledger` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageSave {
    /// Completion/refusal timestamp.
    pub ts: Time,
    /// Correlation request ID, if present.
    pub request_id: Option<String>,
    /// Client session ID, if present.
    pub session_id: Option<SessionId>,
    /// Account that served the request (`None` for unserved pool refusals).
    pub account_id: Option<AccountId>,
    /// Provider.
    pub provider: Provider,
    /// Client program name (for example `"claude-code"`).
    pub client: String,
    /// Requested model ID (or `"(unknown)"`).
    pub model: String,
    /// Reasoning effort label (`output_config.effort`), if present.
    pub effort: Option<String>,
    /// Final HTTP status (`499` for client abort, `502` for cut stream).
    pub status: u16,
    /// Non-cached input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Prompt-cache read tokens.
    pub cache_read_tokens: u64,
    /// Prompt-cache creation tokens.
    pub cache_write_tokens: u64,
    /// Total tokens across all four categories.
    pub tokens: u64,
    /// Estimated API-equivalent cost in microdollars (`1e-6` USD), `None` if unpriced.
    pub cost_micro: Option<u64>,
    /// Authenticated client-key name from `[[proxy.client_keys]]`, if any.
    pub client_key: Option<String>,
    /// True when the request was refused by a weekly USD client cap (`403`).
    pub capped: bool,
}

/// Retention prune cutoffs sent to the store's batched writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneSave {
    /// Delete `decisions` older than this timestamp.
    pub decisions_before: Time,
    /// Delete `usage_ledger` rows older than this timestamp.
    pub usage_before: Time,
    /// Delete ended `rules` rows whose `ended_at` is older than this timestamp.
    pub ended_rules_before: Time,
    /// Delete `sessions` rows whose `last_seen_at` is older than this timestamp.
    pub sessions_before: Time,
}

/// Oneshot channel carrying the store's commit confirmation or [`NotSaved`] refusal.
pub type Ack = oneshot::Sender<Result<(), NotSaved>>;

/// Reason why the store did not persist a [`Save`] request.
///
/// Never contains secrets or credential material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotSaved {
    /// Human-readable failure description from the store.
    pub reason: String,
}

/// The reason of a launch the store refused because a launch it has holds
/// the same ID.
const ID_TAKEN: &str = "a launch with that ID is registered already";

impl NotSaved {
    /// The store's refusal of a launch whose ID a launch it has holds already.
    /// The core mints another ID for it and tries again.
    #[must_use]
    pub fn id_taken() -> NotSaved {
        NotSaved {
            reason: ID_TAKEN.to_owned(),
        }
    }

    /// Whether this is [`NotSaved::id_taken`].
    #[must_use]
    pub fn is_id_taken(&self) -> bool {
        self.reason == ID_TAKEN
    }
}

impl fmt::Display for NotSaved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not saved: {}", self.reason)
    }
}

impl std::error::Error for NotSaved {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_gate_allows_start_and_finish_and_blocks_late_cancel() {
        let gate = SaveGate::new();
        assert_eq!(format!("{gate:?}"), "SaveGate(\"Pending\")");
        assert!(gate.try_start());
        assert_eq!(format!("{gate:?}"), "SaveGate(\"Running\")");
        assert!(!gate.try_start(), "cannot start twice");
        assert!(!gate.try_cancel(), "cannot cancel once running");
        gate.finish();
        assert_eq!(format!("{gate:?}"), "SaveGate(\"Done\")");
        assert!(!gate.try_cancel());
    }

    #[test]
    fn save_gate_cancel_blocks_subsequent_start() {
        let cancelled = SaveGate::new();
        assert!(cancelled.try_cancel());
        assert_eq!(format!("{cancelled:?}"), "SaveGate(\"Cancelled\")");
        assert!(!cancelled.try_cancel(), "cannot cancel twice");
        assert!(!cancelled.try_start(), "cancelled gate cannot start");
    }
}
