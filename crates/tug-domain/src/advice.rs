//! Session move advice (`pool.session_advice`) and Claude Code Stop-hook
//! once-only notice transitions, as pure functions over the pool.

use crate::account::Account;
use crate::adaptive::AdaptivePurpose;
use crate::cap::{family_cap_exceeded, spend_cap_reached};
use crate::conversation::Conversation;
use crate::decide::rank::Scope;
use crate::error::Error;
use crate::id::{AccountId, AccountName, ModelId, SessionId, Text};
use crate::model::{Bucket, Family, Model, Provider};
use crate::pool::Pool;
use crate::quota::weekly_bucket_for;
use crate::reason::{Reason, reason};
use crate::request::{Attempt, Request, Role};
use crate::rules::{AccountChoice, ActiveConstraints, RuleScope};
use crate::settings::ACTIVE_FOR;
use crate::time::Time;
use crate::view::next_for;

/// Default maximum context size (tokens) below which move advice is offered.
pub const DEFAULT_MAX_CONTEXT_TOKENS: u64 = 150_000;
/// Default cooldown (minutes) after a session pin or decline.
pub const DEFAULT_ADVICE_COOLDOWN_MINUTES: u32 = 60;
/// Maximum sessions kept in the in-memory advice cooldown map.
pub const MAX_ADVICE_COOLDOWNS: usize = 1_000;

/// Configuration for `pool.session_advice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionAdviceConfig {
    /// Whether session move advice is enabled (default `false`).
    pub enabled: bool,
    /// Maximum context tokens for which move advice is offered (default `150_000`).
    pub max_context_tokens: u64,
    /// Cooldown in minutes after a pin or decline (default `60`).
    pub cooldown_minutes: u32,
    /// When `true`, the Claude Code Stop hook blocks once on `out_of_band`
    /// so Claude asks the user before continuing (default `false`).
    pub ask: bool,
}

impl Default for SessionAdviceConfig {
    fn default() -> SessionAdviceConfig {
        SessionAdviceConfig {
            enabled: false,
            max_context_tokens: DEFAULT_MAX_CONTEXT_TOKENS,
            cooldown_minutes: DEFAULT_ADVICE_COOLDOWN_MINUTES,
            ask: false,
        }
    }
}

impl SessionAdviceConfig {
    /// Builds validated `pool.session_advice` settings.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidSessionAdvice`] if `max_context_tokens == 0` or
    /// `cooldown_minutes == 0`.
    pub fn new(
        enabled: bool,
        max_context_tokens: u64,
        cooldown_minutes: u32,
        ask: bool,
    ) -> Result<SessionAdviceConfig, Error> {
        if max_context_tokens == 0 {
            return Err(Error::InvalidSessionAdvice(
                "max_context_tokens must be at least 1",
            ));
        }
        if cooldown_minutes == 0 {
            return Err(Error::InvalidSessionAdvice(
                "cooldown_minutes must be at least 1",
            ));
        }
        Ok(SessionAdviceConfig {
            enabled,
            max_context_tokens,
            cooldown_minutes,
            ask,
        })
    }
}

/// How the session is currently associated with its shown account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdviceVia {
    /// Explicitly pinned by a session rule (`tug pin`).
    Manual,
    /// Placed by session affinity or recent routing.
    Affinity,
}

/// Exact 11 move-advice reasons in strict precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdviceReason {
    /// `pool.session_advice.enabled` is false.
    Disabled,
    /// No active manual pin or live conversation is known for this session.
    UnknownSession,
    /// The session's manual pin cannot serve requests.
    PinnedUnavailable,
    /// `pool.expiry_routing.enabled` is false.
    ExpiryRoutingOff,
    /// The session is inside its post-pin or post-decline cooldown window.
    Cooldown,
    /// Last observed context size exceeds `max_context_tokens`.
    ContextOverCeiling,
    /// Current affinity account is unavailable (router will rotate it).
    CurrentUnavailable,
    /// Router will already move the session on its next request.
    RouterMoves,
    /// Current account is already inside the top expiry-pressure band.
    InBand,
    /// Current account is outside the top band and a destination is ready.
    OutOfBand,
    /// Current account is outside the top band, but no destination can take it.
    NoDestination,
}

/// Recommended destination for a session move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdviceRecommendation {
    /// Destination account ID.
    pub to_id: AccountId,
    /// Destination account name.
    pub to_name: AccountName,
    /// Estimated context tokens that will be re-read on the destination, if known.
    pub reread: Option<u64>,
}

/// Pure snapshot fed into [`decide_advice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdviceSnapshot {
    /// Current time.
    pub now: Time,
    /// Whether `pool.session_advice.enabled` is on.
    pub enabled: bool,
    /// Context ceiling (`max_context_tokens`).
    pub max_context_tokens: u64,
    /// Whether `pool.expiry_routing.enabled` is on.
    pub expiry_on: bool,
    /// Shown account, if known.
    pub account: Option<AccountName>,
    /// Manual pin vs affinity.
    pub via: Option<AdviceVia>,
    /// Last observed context tokens on the cost conversation.
    pub context: Option<u64>,
    /// Whether the shown account can currently serve this session's requests.
    pub current_available: bool,
    /// Whether the router will already move the session on its next request.
    pub router_moves: bool,
    /// Whether the shown account is in the top expiry-pressure band.
    pub in_band: bool,
    /// Recommended destination `(id, name)`, if any.
    pub destination: Option<(AccountId, AccountName)>,
    /// Active advice cooldown expiry, if any.
    pub cooldown_until: Option<Time>,
}

/// Pure decision returned by [`decide_advice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdviceDecision {
    /// Suggested move, or `None`.
    pub recommendation: Option<AdviceRecommendation>,
    /// Why that decision was made.
    pub reason: AdviceReason,
}

/// Full session-advice answer computed for a session against a [`Pool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAdviceOutcome {
    /// Current shown account ID (when it still exists in the pool).
    pub account_id: Option<AccountId>,
    /// Current shown account name.
    pub account_name: Option<AccountName>,
    /// Manual pin vs affinity.
    pub via: Option<AdviceVia>,
    /// Last observed context tokens, if known.
    pub context: Option<u64>,
    /// Whether `pool.session_advice.enabled` is on.
    pub advice_enabled: bool,
    /// Whether `pool.session_advice.ask` is on.
    pub advice_ask: bool,
    /// Suggested move, or `None`.
    pub recommendation: Option<AdviceRecommendation>,
    /// Why that decision was made.
    pub reason: AdviceReason,
}

/// Pure 11-reason move-advice decision.
#[must_use]
pub fn decide_advice(s: &AdviceSnapshot) -> AdviceDecision {
    let make_move = || {
        s.destination
            .as_ref()
            .map(|(to_id, to_name)| AdviceRecommendation {
                to_id: *to_id,
                to_name: to_name.clone(),
                reread: s.context,
            })
    };
    if !s.enabled {
        return none(AdviceReason::Disabled);
    }
    if s.account.is_none() {
        return none(AdviceReason::UnknownSession);
    }
    if s.via == Some(AdviceVia::Manual) && !s.current_available {
        return AdviceDecision {
            recommendation: make_move(),
            reason: AdviceReason::PinnedUnavailable,
        };
    }
    if !s.expiry_on {
        return none(AdviceReason::ExpiryRoutingOff);
    }
    if s.cooldown_until.is_some_and(|until| s.now < until) {
        return none(AdviceReason::Cooldown);
    }
    if s.context.is_some_and(|ctx| ctx > s.max_context_tokens) {
        return none(AdviceReason::ContextOverCeiling);
    }
    if !s.current_available {
        return none(AdviceReason::CurrentUnavailable);
    }
    if s.router_moves {
        return none(AdviceReason::RouterMoves);
    }
    if s.in_band {
        return none(AdviceReason::InBand);
    }
    match make_move() {
        Some(rec) => AdviceDecision {
            recommendation: Some(rec),
            reason: AdviceReason::OutOfBand,
        },
        None => none(AdviceReason::NoDestination),
    }
}

fn none(reason: AdviceReason) -> AdviceDecision {
    AdviceDecision {
        recommendation: None,
        reason,
    }
}

/// Per-session once-only Stop-hook notice state, persisted across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NoticeState {
    /// Whether an `out_of_band` move notice has already fired for the current
    /// out-of-band episode.
    pub out_of_band: bool,
    /// Account name for which a `pinned_unavailable` notice has already fired.
    pub pinned_announced: Option<Text>,
}

/// Structured Stop-hook emission decided by [`stop_hook_transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopHookAction {
    /// Print nothing.
    None,
    /// Emit a non-blocking Stop-hook `systemMessage` warning that the pinned
    /// account cannot serve. Never blocks.
    PinnedUnavailable {
        /// The pinned account name.
        account: AccountName,
        /// Optional destination account name.
        to: Option<AccountName>,
    },
    /// Emit either a blocking Stop-hook `decision: "block"` prompt (`block == true`)
    /// or a non-blocking `systemMessage` (`block == false`) suggesting a move.
    OutOfBand {
        /// Current account name.
        account: AccountName,
        /// Recommended destination account name.
        to: AccountName,
        /// Estimated context tokens re-read, if known.
        reread: Option<u64>,
        /// True when `pool.session_advice.ask == true`.
        block: bool,
    },
}

/// Computes the Stop-hook action and next persisted [`NoticeState`] for one
/// turn.
#[must_use]
pub fn stop_hook_transition(
    advice: &SessionAdviceOutcome,
    prev: &NoticeState,
) -> (StopHookAction, NoticeState) {
    if !advice.advice_enabled {
        return (StopHookAction::None, prev.clone());
    }
    let mut out_of_band = prev.out_of_band;
    let mut pinned_announced = prev.pinned_announced.clone();

    let acct_text = advice
        .account_name
        .as_ref()
        .and_then(|n| Text::new(n.as_str()));

    if advice.via != Some(AdviceVia::Manual)
        || (advice.reason != AdviceReason::PinnedUnavailable && acct_text != pinned_announced)
    {
        pinned_announced = None;
    }

    let action = match (advice.reason, advice.account_name.as_ref()) {
        (AdviceReason::PinnedUnavailable, Some(account)) => {
            if pinned_announced != acct_text {
                pinned_announced = acct_text;
                StopHookAction::PinnedUnavailable {
                    account: account.clone(),
                    to: advice.recommendation.as_ref().map(|r| r.to_name.clone()),
                }
            } else {
                StopHookAction::None
            }
        }
        (AdviceReason::OutOfBand, Some(account)) => {
            if let Some(rec) = &advice.recommendation {
                if !out_of_band {
                    out_of_band = true;
                    StopHookAction::OutOfBand {
                        account: account.clone(),
                        to: rec.to_name.clone(),
                        reread: rec.reread,
                        block: advice.advice_ask,
                    }
                } else {
                    StopHookAction::None
                }
            } else {
                out_of_band = false;
                StopHookAction::None
            }
        }
        _ => {
            out_of_band = false;
            StopHookAction::None
        }
    };

    (
        action,
        NoticeState {
            out_of_band,
            pinned_announced,
        },
    )
}

/// Evaluates move advice for `session` against `pool` at `now`.
#[must_use]
pub fn session_advice(pool: &Pool, session: &SessionId, now: Time) -> SessionAdviceOutcome {
    let cfg = pool.settings.session_advice();
    let located = locate_session(pool, session, now);
    let shown = located.shown.as_ref();
    let model = located.model.clone();
    let context = located.context;
    let current = shown.and_then(|s| pool.account(s.account_id));
    let served_acct = located.served.and_then(|id| pool.account(id));
    let provider = served_acct
        .or(current)
        .map_or(Provider::Anthropic, |a| a.provider);

    let judged = cfg.enabled && shown.is_some();
    let (current_available, router_moves, in_band, destination) = if judged {
        evaluate_pool(
            pool,
            provider,
            shown,
            current,
            model.as_ref(),
            located.bucket,
            now,
        )
    } else {
        (false, false, false, None)
    };

    let snapshot = AdviceSnapshot {
        now,
        enabled: cfg.enabled,
        max_context_tokens: cfg.max_context_tokens,
        expiry_on: pool.settings.expiry().enabled,
        account: shown.map(|s| s.account_name.clone()),
        via: shown.map(|s| s.via),
        context,
        current_available,
        router_moves,
        in_band,
        destination,
        cooldown_until: pool.advice_cooldown_until(session, now),
    };
    let decision = decide_advice(&snapshot);
    SessionAdviceOutcome {
        account_id: shown.map(|s| s.account_id),
        account_name: shown.map(|s| s.account_name.clone()),
        via: shown.map(|s| s.via),
        context,
        advice_enabled: cfg.enabled,
        advice_ask: cfg.ask,
        recommendation: decision.recommendation,
        reason: decision.reason,
    }
}

struct ShownAccount {
    account_id: AccountId,
    account_name: AccountName,
    via: AdviceVia,
}

struct LocatedSession {
    shown: Option<ShownAccount>,
    model: Option<Model>,
    bucket: Bucket,
    context: Option<u64>,
    served: Option<AccountId>,
}

fn locate_session(pool: &Pool, session: &SessionId, now: Time) -> LocatedSession {
    let rows = pool.conversations.session_conversations(session, now);
    let (model, bucket, context, served) = pick_cost_and_served(pool, &rows);
    let manual = active_session_pin(pool, session, now);
    let shown = if let Some(id) = manual {
        pool.account(id).map(|a| ShownAccount {
            account_id: a.id,
            account_name: a.name.clone(),
            via: AdviceVia::Manual,
        })
    } else if let Some(id) = served {
        pool.account(id).map(|a| ShownAccount {
            account_id: a.id,
            account_name: a.name.clone(),
            via: AdviceVia::Affinity,
        })
    } else {
        None
    };
    LocatedSession {
        shown,
        model,
        bucket,
        context,
        served,
    }
}

fn pick_cost_and_served(
    pool: &Pool,
    rows: &[&Conversation],
) -> (Option<Model>, Bucket, Option<u64>, Option<AccountId>) {
    let Some(last_seen) = rows.iter().map(|r| r.last_seen()).max() else {
        return (None, Bucket::Weekly, None, None);
    };
    let recent: Vec<(&Conversation, Option<Model>, Bucket, Option<u64>)> = rows
        .iter()
        .copied()
        .filter(|r| last_seen - r.last_seen() <= ACTIVE_FOR)
        .map(|r| {
            let model = r.model().cloned().map(infer_model);
            let bucket = model.as_ref().map_or_else(
                || first_placed_bucket(r).unwrap_or(Bucket::Weekly),
                |m| {
                    let provider = first_placed_account(r)
                        .and_then(|id| pool.account(id))
                        .map_or(Provider::Anthropic, |a| a.provider);
                    let over = crate::rules::resolve::standing_bucket_override(
                        pool,
                        provider,
                        Some(m),
                        last_seen,
                    );
                    weekly_bucket_for(Some(m), over)
                },
            );
            let ctx = r.context(bucket);
            (r, model, bucket, ctx)
        })
        .collect();
    let Some((_, model, bucket, context)) = recent
        .iter()
        .max_by_key(|(_, _, _, ctx)| ctx.map_or(-1_i128, i128::from))
        .cloned()
    else {
        return (None, Bucket::Weekly, None, None);
    };
    let display = recent
        .iter()
        .filter(|(_, _, b, _)| *b == bucket)
        .max_by_key(|(r, _, _, ctx)| (r.last_seen(), ctx.map_or(-1_i128, i128::from)))
        .map(|(r, _, _, _)| *r);
    let served = display.and_then(|d| {
        d.placement(bucket)
            .map(|p| p.account())
            .or_else(|| first_placed_account(d))
    });
    (model, bucket, context, served)
}

fn first_placed_bucket(conv: &Conversation) -> Option<Bucket> {
    [Bucket::Weekly, Bucket::Fable, Bucket::Sonnet]
        .into_iter()
        .find(|&b| conv.placement(b).is_some())
}

fn first_placed_account(conv: &Conversation) -> Option<AccountId> {
    [Bucket::Weekly, Bucket::Fable, Bucket::Sonnet]
        .into_iter()
        .find_map(|b| conv.placement(b).map(|p| p.account()))
}

fn infer_model(id: ModelId) -> Model {
    let lower = id.as_str().to_ascii_lowercase();
    let family = if lower.contains("fable") {
        Family::Fable
    } else if lower.contains("sonnet") {
        Family::Sonnet
    } else if lower.contains("opus") {
        Family::Opus
    } else if lower.contains("haiku") {
        Family::Haiku
    } else {
        Family::Other
    };
    Model::new(id, family)
}

fn active_session_pin(pool: &Pool, session: &SessionId, now: Time) -> Option<AccountId> {
    pool.rules
        .all()
        .filter(|r| {
            matches!(&r.scope, RuleScope::Session(s) if s == session)
                && !r.is_expired(now)
                && r.when.models.is_empty()
        })
        .find_map(|r| match &r.accounts {
            Some(AccountChoice::Only(ids)) => ids.first().copied(),
            _ => None,
        })
}

fn evaluate_pool(
    pool: &Pool,
    provider: Provider,
    shown: Option<&ShownAccount>,
    current: Option<&Account>,
    model: Option<&Model>,
    bucket: Bucket,
    now: Time,
) -> (bool, bool, bool, Option<(AccountId, AccountName)>) {
    let req = Request {
        provider,
        model: model.cloned(),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: Role::Main,
        completion: true,
    };
    let attempt = Attempt::new(&pool.settings);
    let constraints = ActiveConstraints::default();
    let scope = Scope {
        pool,
        request: &req,
        attempt: &attempt,
        constraints: &constraints,
        now,
    };

    let (current_available, router_moves) = match (shown, current) {
        (Some(s), Some(acct)) if s.via == AdviceVia::Manual => {
            (manual_pin_available(pool, acct, model, now), false)
        }
        (Some(_), Some(acct)) => affinity_availability(pool, &scope, acct, provider, model, now),
        _ => (false, false),
    };

    let banded = scope.banded_candidates(&[], model, None);
    let top_priority = banded.iter().map(|a| a.priority).min();
    let in_band = current.is_some_and(|acct| {
        top_priority.is_some_and(|top| banded.iter().any(|a| a.id == acct.id && a.priority == top))
    });

    let model_free = bucket == Bucket::Weekly && !pool.rules.has_standing();
    let destination = if model.is_some() || model_free {
        let exclude: Vec<AccountId> = current.map(|a| a.id).into_iter().collect();
        scope
            .pick_least_loaded(&exclude, model, None, AdaptivePurpose::Placement)
            .map(|a| (a.id, a.name.clone()))
    } else {
        None
    };

    (current_available, router_moves, in_band, destination)
}

/// Manual pins bypass disabled, switch threshold, cordon, and standing routes,
/// but still fail on hard caps, errors, resting, quota >= 1.0, upstream
/// rejections, or required credits.
fn manual_pin_available(pool: &Pool, account: &Account, model: Option<&Model>, now: Time) -> bool {
    let bucket_override =
        crate::rules::resolve::standing_bucket_override(pool, account.provider, model, now);
    if family_cap_exceeded(account, model, bucket_override).is_some() || spend_cap_reached(account)
    {
        return false;
    }
    let why = reason(pool, account, model, None, now);
    !matches!(
        why,
        Some(
            Reason::Resting
                | Reason::Error
                | Reason::UpstreamRejected
                | Reason::CreditsRequired
                | Reason::Capped
                | Reason::SpendCapped
                | Reason::ModelUnsupported
        )
    ) && !at_hard_exhaustion(account, model, bucket_override)
}

fn at_hard_exhaustion(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> bool {
    if account
        .quota
        .five_hour()
        .used()
        .is_some_and(|u| u.value() >= 1.0)
    {
        return true;
    }
    crate::quota::governing_weekly_for(&account.quota, model, bucket_override)
        .is_some_and(|u| u.value() >= 1.0)
}

fn affinity_availability(
    pool: &Pool,
    scope: &Scope<'_>,
    acct: &Account,
    provider: Provider,
    model: Option<&Model>,
    now: Time,
) -> (bool, bool) {
    let why = reason(pool, acct, model, None, now);
    let cordoned = why == Some(Reason::Cordoned);
    let available = why.is_none() || cordoned;
    if !available {
        return (false, false);
    }
    let distribute_on = pool.settings.distribute().is_on();
    let outranked = scope.accounts().any(|other| {
        other.id != acct.id && other.priority < acct.priority && scope.avail(other, model, None)
    });
    let reclaimed =
        !cordoned && distribute_on && scope.reclaim_destination(acct, model, None).is_some();
    let mut router_moves = outranked || reclaimed;
    if !router_moves && !cordoned && !distribute_on {
        let mut preview = Request::new(provider);
        preview.model = model.cloned();
        let next = next_for(pool, &preview, now);
        router_moves = next.is_some_and(|id| id != acct.id);
    }
    (true, router_moves)
}
