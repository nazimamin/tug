//! Pure domain model and routing rules for Tug's account pool.
//!
//! This crate owns the in-memory state of every account and of the [`Pool`], along
//! with all deterministic routing and lifecycle decisions: which account may serve
//! a request, when rests and rules lapse, and what each transition must persist or
//! emit.
//!
//! Callers keep one [`Pool`] behind synchronization and mutate it only through the
//! functions in this crate. Every function takes the current [`Time`] explicitly
//! and returns its side effects as [`Changes`] (records for persistence and events
//! for observers), so the same pool state and timestamp always produce the same
//! result.
//!
//! # Invariants
//!
//! - Pure and deterministic: no clock reads, filesystem access, networking, async
//!   runtime, or external crate dependencies.
//! - Safe and sanitized: `unsafe` is forbidden, credentials and message text never
//!   enter the domain, and untrusted external strings pass through validating or
//!   sanitizing wrappers such as [`AccountName`] and [`Text`].
//!
//! # Lifecycle
//!
//! The store restores accounts and standings into [`Pool::new`]. For each incoming
//! request, the caller runs [`decide()`] to choose an account, [`admit()`] to acquire
//! a concurrency slot, and [`learn()`] to record the upstream outcome:
//!
//! ```
//! use tug_domain::{
//!     Account, AccountId, AccountName, AccountSettings, Admit, Answer, Attempt, Family, Head,
//!     How, Model, ModelId, NewAccount, Next, Outcome, Plan, Pool, Provider, Readings, Request,
//!     Restored, Role, Saved, Serve, Settings, Time, admit, decide, learn,
//! };
//!
//! let id = AccountId::from(1);
//! let name = AccountName::new("work")?;
//! let settings = AccountSettings::default();
//! let work = NewAccount::new(id, Provider::Anthropic, name, settings, Plan::default());
//! let accounts = vec![Account::restore(work, false, Saved::default())];
//! let start = Time::from_millis(1_800_000_000_000);
//! let (mut pool, _changes) = Pool::new(
//!     Settings::default(),
//!     accounts,
//!     [Restored::default(); Provider::COUNT],
//!     start,
//! )?;
//!
//! let request = Request {
//!     provider: Provider::Anthropic,
//!     model: ModelId::new("claude-opus-5").map(|id| Model::new(id, Family::Opus)),
//!     advisor: None,
//!     conversation: None,
//!     launch: None,
//!     profile: None,
//!     role: Role::Main,
//!     completion: true,
//! };
//! let now = Time::from_millis(1_800_000_060_000);
//! let mut attempt = Attempt::new(pool.settings());
//! let (decision, _changes) = decide(&mut pool, &request, &mut attempt, now);
//! let current = Serve { account: id, how: How::Current };
//! assert_eq!(decision.answer, Answer::Serve(current));
//! let (admitted, _changes) = admit(&mut pool, &request, &mut attempt, id, now);
//! assert!(matches!(admitted, Admit::Go(_)));
//! if let Admit::Go(sent) = admitted {
//!     // The head gives the slot back; a relayed whole 2xx then reports its
//!     // completion with the receipt the relay hands back.
//!     let head = Head::Answered { status: 200, readings: Readings::default() };
//!     let outcome = Outcome::Head { sent, head };
//!     let (next, _changes) = learn(&mut pool, &request, &mut attempt, outcome, now);
//!     let Next::Relay(receipt) = next else { unreachable!() };
//!     let done = Outcome::Completed { receipt };
//!     let (next, _changes) = learn(&mut pool, &request, &mut attempt, done, now);
//!     assert_eq!(next, Next::Done);
//! }
//! # Ok::<(), tug_domain::Error>(())
//! ```

mod account;
mod adaptive;
mod admit;
mod advance;
mod advice;
mod affinity;
mod apply;
mod band;
mod burn;
mod cap;
mod changes;
mod compact;
mod conversation;
mod decide;
mod decision;
mod error;
mod fallback;
mod forecast;
mod id;
mod learn;
mod model;
mod outcome;
mod outside_spend;
mod pool;
mod probe;
mod quota;
mod reason;
mod request;
mod resets;
mod rollover;
mod rules;
mod series;
mod settings;
mod time;
mod view;

pub use account::{
    Account, CreditsHold, CreditsKey, CreditsReason, Entitlement, ErrorCode, ErrorReason, Health,
    ModelDenial, NewAccount, Pace, Plan, RecentModel, RefusalCode, Saved, SubscriptionLost,
};
pub use adaptive::{
    AdaptiveConfig, AdaptiveScoring, AdaptiveStatRow, ConcurrencyLearner, DistributionMode,
    ScoreInput, ScoreOutput, adaptive_stats, score_candidate,
};
pub use admit::{Admit, admit, release};
pub use advance::advance;
pub use advice::{
    AdviceDecision, AdviceReason, AdviceRecommendation, AdviceSnapshot, AdviceVia,
    DEFAULT_ADVICE_COOLDOWN_MINUTES, DEFAULT_MAX_CONTEXT_TOKENS, MAX_ADVICE_COOLDOWNS, NoticeState,
    SessionAdviceConfig, SessionAdviceOutcome, StopHookAction, decide_advice, session_advice,
    stop_hook_transition,
};
pub use affinity::{
    AffinityConversation, AffinityPin, AffinityReading, AffinityRoutedBucket, AffinitySnapshot,
    LOAD_WINDOW, MAX_AFFINITY_PINS, MAX_READING_WINDOWS, MAX_ROUTED, MINUTE_MS,
};
pub use apply::{Command, Reload, apply, prepare, prepare_at};
pub use band::{
    AbsentReason, BandAccount, BandDecision, GoverningWindow, PassthroughReason, Pressure,
    WEEKLY_WINDOW_SECONDS, decide_band, expiry_pressure, five_hour_headroom_fraction,
    governing_window, placement_pressure, pressure_of, pressure_rank, spendable_fraction,
};
pub use burn::{
    BurnRateConfig, BurnRateLearner, BurnRateSlot, DEFAULT_BURN_ALPHA, DEFAULT_BURN_WINDOW_MS,
    DEFAULT_INITIAL_BURN_RATE, DEFAULT_LOOKAHEAD_MS, DEFAULT_MAX_RESERVE,
    DEFAULT_MAX_SAMPLE_AGE_MS, DEFAULT_MIN_RESERVE,
};
pub use cap::{AccountCaps, CAPPED_FAMILY_HOLD, Cap, CapOverrides, MaxSpend, spend_cap_reached};
pub use changes::{Changes, Event, MoveWhy, Record, RestEndedHow, RestartSetting, Unblocked};
pub use compact::{
    COMPACT_SESSION_GAP, CompactAsks, CompactBlock, CompactDecision, CompactDecisionReason,
    CompactSettings, DEFAULT_COMPACT_COOLDOWN_SECONDS, DEFAULT_COMPACT_MARGIN,
    DEFAULT_COMPACT_MIN_BODY_BYTES, MAX_COMPACT_ASKS, SwitchWindow, decide_compact_before_switch,
    prompt_too_long_counts,
};
pub use conversation::{
    Conversation, Conversations, Placed, Thread, close, note_context, note_message, open,
};
pub use decide::decide;
pub use decision::{
    Answer, Decision, Exhausted, ExhaustedCode, How, Named, Next, PassedOver, RefusedAccount,
    RenewalFailed, Reply, Serve, UnrenewedAccount, Why,
};
pub use error::Error;
pub use fallback::{FallbackTier, fallback_tier, on_extra_usage, sweep_fallback};
pub use forecast::{
    AccountTimelineState, BUSIER_LOAD_FACTOR, BoundBy, BucketThresholds, FIVE_HOUR_PERIOD_MS,
    FIVE_HOUR_RATE_WINDOW_MS, FORECAST_HORIZON_MS, FleetAccount, FleetForecast, FleetTimeline,
    MAX_SAMPLE_GAP_MS, MIN_FIVE_HOUR_COVERAGE_MS, MIN_HISTORY_MS, MIN_WEEK_WINDOW_COVERAGE_MS,
    MIN_WEEKLY_COVERAGE_MS, MeasuredRates, Outage, TIMELINE_MS, WEEKLY_PERIOD_MS, WindowForecast,
    WindowForecastInput, covered_spans, fleet_timeline, forecast_fleet, forecast_window,
    measure_rates,
};
pub use id::{
    AccountId, AccountName, ConversationDigest, ConversationKey, LaunchId, Link, MessageId,
    ModelId, ProfileName, RuleId, RuleName, SessionId, Text,
};
pub use learn::{learn, login_lost, mark_routing_failed};
pub use model::{AuthKind, Bucket, CursorKey, Family, Model, Provider};
pub use outcome::{
    AccountRefusal, CreditsScope, Denial, Head, NotRenewed, Outcome, RateLimit, Receipt, Sent,
};
pub use outside_spend::{
    OUTSIDE_SPEND_SETTLE, OutsideSpendSlot, OutsideSpendState, OutsideSpendTracker,
    OutsideSpendView, outside_spend_key,
};
pub use pool::{Current, Narrowing, Pool, Restored, Standing};
pub use probe::{
    AnthropicProbe, CodexProbe, ProbeOutcome, ProbedBucket, ProbedQuota, ProbedResetCredits,
    ProbedScopedWeekly, WeeklyObservation, fresh_weekly_observations, note_probed_quota,
    note_profile, note_readings,
};
pub use quota::{
    ApiDimensionReading, ApiRateLimit, ApiReadings, CodexBucketReading, CodexModelBucket,
    CodexModelLimit, CodexReadings, PoolQuotaReadings, PoolWindowReading, Quota, Readings,
    ResetCredits, ScopedWeekly, Seen, Spend, Stated, Used, Verdict, Window, pool_quota_readings,
};
pub use reason::{Reason, reason as why_not};
pub use request::{Attempt, RefusedHow, Request, Role, TriedWhy, WaitKind};
pub use resets::{
    AutoRedeemStanding, CLAUDE_DECLINED_COOLDOWN_MS, CLAUDE_NOTHING_COOLDOWN_MS,
    CLAUDE_REDEEM_BUDGET_MS, CLAUDE_SUCCESS_HOLD_MS, CLAUDE_UNKNOWN_HOLD_MS, CODEX_DETAIL_TTL_MS,
    CODEX_REDEEM_BUDGET_MS, CODEX_RETRY_COOLDOWN_MS, CODEX_SUCCESS_COOLDOWN_MS,
    CREDIT_EXPIRY_WINDOW_MS, ClaudeGrantKind, ClaudeGrantType, ClaudeResetGrant, ClaudeResetStatus,
    CodexRedeemPolicy, CodexRedeemRecord, CodexRedeemVerdict, CodexResetCredit, DailyCapVerdict,
    ParkedLimits, RESET_CLAIM_TTL_MS, RESET_OPEN_TTL_MS, RESET_READ_FLOOR_MS, ShareCapVerdict,
    choose_auto_claude_grant, claude_blocked_until, claude_fleet_hold_until,
    claude_limit_for_bucket, clear_reset_block, codex_armed_members, codex_auto_redeem_standing,
    codex_by_exhaustion, codex_daily_cap_verdict, codex_days_to_reset, codex_min_days_reason,
    codex_recent_redemptions, codex_redeem_preconditions, codex_redeemable_credit,
    codex_redeemed_last_24h, codex_reset_cohort, codex_share_cap_verdict,
    codex_should_redeem_reset, codex_shown_to_reset, codex_weekly_exhausted, resettable_accounts,
    set_claude_reset_hold, warm_applicable, warm_skip_reason, weekly_parked_limits,
};
pub use rollover::{
    HoldKind, Observation, ObservedGeneration, ROLLOVER_MIN_JUMP_MS, RolloverHold, account_windows,
    jumped,
};
pub use rules::{
    AccountChoice, ActiveReservation, ConfigRules, ModelChoice, ModelPattern, OnUnavailable,
    Reservation, ReserveOthers, Rule, RuleColor, RuleEnd, RuleEndReason, RuleHolder, RuleScope,
    Rules, When, find_family_block,
};
pub use series::{
    QuotaSample, QuotaSeries, SAMPLE_INTERVAL_MS, SERIES_MAX_AGE_MS, SERIES_MAX_SAMPLES,
    SampleReading,
};
pub use settings::{
    AccountSettings, AccountThresholds, AdvisorEligibility, DEFAULT_RESERVATION_IDLE_SECONDS,
    DEFAULT_RULE_IDLE_DAYS, ExpiryRoutingSettings, MAX_RECENT_MODELS, Overrides, Ramp, Ratio,
    RoutingTag, Settings, Thresholds, UpstreamTag,
};
pub use time::Time;
pub use view::{
    Eligibility, active_reservations, cordon_remaining, eligibility, has_detour, next_for,
};
