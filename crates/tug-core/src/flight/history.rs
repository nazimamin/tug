//! Builds batched decision and usage records from a [`Flight`](super::Flight)'s
//! domain choices and final completion outcome.
//!
//! Never holds secrets, account names, email addresses, or prompt/reply text.

use tug_domain::{
    AccountId, Answer, Decision, How, PassedOver, Provider, Reason, Reply, Request, Text, Time, Why,
};
use tug_providers::{Usage, price_usage_micro};

use super::End;
use crate::event::Event;
use crate::save::{DecisionSave, PassedOverSave, UsageSave};

/// Label used when a request named no model.
const UNKNOWN_MODEL: &str = "(unknown)";
/// Default client label recorded in `usage_ledger` for Anthropic requests.
const DEFAULT_CLIENT: &str = "claude-code";
/// Default client label recorded in `usage_ledger` for Codex requests.
const CODEX_CLIENT: &str = "codex";

/// Builds a batched [`DecisionSave`] for a `Serve` or `Refuse` decision.
/// Returns `None` for intermediate `Wait` polls so a held request does not
/// spam duplicate rows while waiting.
pub(super) fn decision_save(
    ts: Time,
    request_id: Option<&str>,
    request: &Request,
    decision: &Decision,
    previous_account: Option<AccountId>,
) -> Option<DecisionSave> {
    let (outcome_kind, account_id, how, reason, moved, from_account_id) = match &decision.answer {
        Answer::Serve(serve) => {
            let moved = previous_account.is_some_and(|prev| prev != serve.account);
            (
                "serve",
                Some(serve.account),
                Some(how_code(serve.how).to_owned()),
                None,
                moved,
                moved.then_some(previous_account).flatten(),
            )
        }
        Answer::Refuse(reply) => (
            "refuse",
            None,
            None,
            Some(reply_code(reply).to_owned()),
            false,
            None,
        ),
        Answer::Wait { .. } => return None,
    };
    let passed_over = decision.passed_over.iter().map(passed_over_save).collect();
    Some(DecisionSave {
        ts,
        request_id: request_id.map(str::to_owned),
        session_id: request.session().cloned(),
        launch_id: request.launch,
        provider: request.provider,
        model: request.model.as_ref().map(|m| m.id().as_str().to_owned()),
        advisor_model: request.advisor.as_ref().map(|m| m.id().as_str().to_owned()),
        role: request.role,
        account_id,
        outcome_kind: outcome_kind.to_owned(),
        how,
        reason,
        moved,
        from_account_id,
        passed_over,
        rule_ids: decision.applied_rules.clone(),
    })
}

/// Builds the batched [`UsageSave`], [`Event::UsageRecorded`], and
/// [`Event::RequestFinished`] for a settled pooled request.
#[allow(clippy::too_many_arguments)]
pub(super) fn usage_record(
    ts: Time,
    flight_id: u64,
    request_id: Option<&str>,
    request: &Request,
    effort: Option<&Text>,
    method: Option<&Text>,
    path: Option<&Text>,
    pinned: bool,
    account_id: Option<AccountId>,
    end: &End,
    duration_ms: u64,
    client_key: Option<&str>,
    client_limit_micro: Option<u64>,
) -> (UsageSave, Event, Event) {
    let status = end_status(end);
    let usage = end.usage();
    let (input_tokens, output_tokens, cache_read_tokens, cache_write_tokens) = token_counts(usage);
    let tokens = input_tokens
        .saturating_add(output_tokens)
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    let model_str = request
        .model
        .as_ref()
        .map_or(UNKNOWN_MODEL, |m| m.id().as_str());
    let priced_micro = request
        .model
        .as_ref()
        .and_then(|m| usage.and_then(|u| price_usage_micro(m.id().as_str(), u)));
    // For named client keys, record the limit-cost microdollars (including
    // fast/geo/batch/1h/web-search and ceiling fallback on unpriced models) so
    // seeding WeeklyLimiter from SQLite on restart reproduces exact spend.
    let cost_micro = if client_key.is_some() {
        client_limit_micro.or(priced_micro)
    } else {
        priced_micro
    };
    let client = match request.provider {
        Provider::Anthropic => DEFAULT_CLIENT,
        Provider::Codex => CODEX_CLIENT,
    };

    let save = UsageSave {
        ts,
        request_id: request_id.map(str::to_owned),
        session_id: request.session().cloned(),
        account_id,
        provider: request.provider,
        client: client.to_owned(),
        model: model_str.to_owned(),
        effort: effort.map(|e| e.as_str().to_owned()),
        status,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        tokens,
        cost_micro,
        client_key: client_key.map(str::to_owned),
        capped: false,
    };
    let session_shared = request
        .session()
        .map(|s| crate::event::SharedStr::new(s.as_str()));
    let model_shared = request
        .model
        .as_ref()
        .map(|m| crate::event::SharedStr::new(m.id().as_str()));
    let effort_shared = effort.map(|e| crate::event::SharedStr::new(e.as_str()));
    let usage_event = Event::UsageRecorded {
        provider: request.provider,
        account: account_id,
        session: session_shared.clone(),
        model: model_shared.clone(),
        effort: effort_shared.clone(),
        status,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cost_micro,
    };
    let finished_event = Event::RequestFinished {
        flight_id,
        provider: request.provider,
        account: account_id,
        session: session_shared,
        model: model_shared,
        effort: effort_shared,
        method: method.map(|m| crate::event::SharedStr::new(m.as_str())),
        path: path.map(|p| crate::event::SharedStr::new(p.as_str())),
        pinned,
        status,
        error_type: end
            .error_type()
            .map(|e| crate::event::SharedStr::new(e.as_str())),
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        duration_ms,
    };
    (save, usage_event, finished_event)
}

fn token_counts(usage: Option<&Usage>) -> (u64, u64, u64, u64) {
    match usage {
        Some(u) => (u.input(), u.output(), u.cache_read(), u.cache_creation()),
        None => (0, 0, 0, 0),
    }
}

/// Final HTTP status stored in `usage_ledger`: `499` for client aborts and
/// `502` for cut or failed streams.
fn end_status(end: &End) -> u16 {
    match end {
        End::Completed { status, .. } | End::Refused { status, .. } => status.as_u16(),
        End::FailedInStream { .. } | End::UpstreamDropped { .. } => 502,
        End::ClientLeft { .. } => 499,
    }
}

fn passed_over_save(entry: &PassedOver) -> PassedOverSave {
    let reason = match entry.why {
        Why::Tried(_) => "tried",
        Why::Ranked => "ranked",
        Why::Cannot(r) => reason_code(r),
    };
    PassedOverSave {
        account_id: u64::from(entry.account),
        reason: reason.to_owned(),
    }
}

fn how_code(how: How) -> &'static str {
    match how {
        How::Current => "current",
        How::Moved => "moved",
        How::Diverted => "diverted",
        How::Recheck => "recheck",
        How::Detour => "detour",
        How::SameAccount => "same_account",
        How::CreditsRecheck => "credits_recheck",
        How::Pinned => "pinned",
        How::Reserved => "reserved",
        How::Overflow => "overflow",
        How::CordonedKeep => "cordoned_keep",
        How::ExtraUsage => "extra_usage",
        How::Distributed => "distributed",
        How::Draining => "draining",
        How::Untagged => "untagged",
        How::Reclaimed => "reclaimed",
        How::Rollover => "rollover",
    }
}

fn reason_code(reason: Reason) -> &'static str {
    match reason {
        Reason::Disabled => "disabled",
        Reason::SpendCapped => "spend_capped",
        Reason::Capped => "capped",
        Reason::Entitlement => "entitlement",
        Reason::CreditsRequired => "credits_required",
        Reason::Routing => "routing",
        Reason::Credential => "credential",
        Reason::Billing => "billing",
        Reason::Resting => "resting",
        Reason::Error => "error",
        Reason::Quota => "quota",
        Reason::UpstreamRejected => "upstream_rejected",
        Reason::Route => "route",
        Reason::AdvisorCapped => "advisor_capped",
        Reason::AdvisorQuota => "advisor_quota",
        Reason::AdvisorRoute => "advisor_route",
        Reason::Reserved => "reserved",
        Reason::Cordoned => "cordoned",
        Reason::ModelUnsupported => "model_unsupported",
    }
}

fn reply_code(reply: &Reply) -> &'static str {
    match reply {
        Reply::Exhausted(_) => "exhausted",
        Reply::Billing => "billing",
        Reply::Refused { .. } => "refused",
        Reply::KeptCreditsRefusal => "kept_credits_refusal",
        Reply::Unrenewed { .. } => "unrenewed",
        Reply::RateLimited { .. } => "rate_limited",
        Reply::BareRateLimit { .. } => "bare_rate_limit",
        Reply::UpstreamFailed => "upstream_failed",
        Reply::ModelBlocked { .. } => "model_blocked",
        Reply::ModelHeld { .. } => "model_held",
        Reply::Reserved { .. } => "reserved",
        Reply::RuleUnavailable { .. } => "rule_unavailable",
        Reply::PinnedAccountGone { .. } => "pinned_account_gone",
        Reply::PinnedAccountError { .. } => "pinned_account_error",
        Reply::ModelUnsupported { .. } => "model_unsupported",
        Reply::PinnedWrongProvider { .. } => "pinned_wrong_provider",
    }
}
