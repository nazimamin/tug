//! Mapping between core banked-reset views and `tug-protocol` wire types.

use tug_core::{
    AccountResetDetailsView, AccountResetsView, AutoRedeemStanding as DomainStanding,
    CodexRedeemPolicy as DomainPolicy, EventId, ManualRedeemOutcome, ResetGrantKind as CoreKind,
    ResetGrantView, ResetReadOutcome, ResetsSnapshotView,
};
use tug_protocol::{
    AccountResetDetails, AccountResets, AutoRedeemStanding, CodexRedeemPolicy, ResetGrant,
    ResetGrantKind, ResetReadReply, ResetRedeemReply, ResetsSnapshot, Text,
};

use super::account::named;
use super::{optional_timestamp, provider};

/// Maps [`ResetsSnapshotView`] onto [`ResetsSnapshot`].
pub(crate) fn snapshot(view: &ResetsSnapshotView, last: EventId) -> ResetsSnapshot {
    ResetsSnapshot {
        auto_redeem_resets: view.auto_redeem_resets,
        codex_policy: policy(view.codex_policy),
        codex_redeemed_last_24h: view.codex_redeemed_last_24h,
        claude_fleet_hold_until: optional_timestamp(view.claude_fleet_hold_until),
        codex_fleet_hold_until: optional_timestamp(view.codex_fleet_hold_until),
        accounts: view.accounts.iter().map(account_resets).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

/// Maps [`DomainPolicy`] onto [`CodexRedeemPolicy`].
pub(crate) fn policy(policy: DomainPolicy) -> CodexRedeemPolicy {
    CodexRedeemPolicy {
        min_days_to_reset: policy.min_days_to_reset,
        max_share: policy.max_share,
        max_per_day: policy.max_per_day,
    }
}

/// Maps [`ResetReadOutcome`] onto [`ResetReadReply`].
pub(crate) fn read_reply(outcome: &ResetReadOutcome) -> ResetReadReply {
    ResetReadReply {
        account: named(outcome.account, Some(&outcome.name)),
        read: outcome.read,
        details: outcome.details.as_ref().map(details),
        readable_at: optional_timestamp(outcome.readable_at),
    }
}

/// Maps a successful [`ManualRedeemOutcome`] onto [`ResetRedeemReply`].
pub(crate) fn redeem_reply(outcome: &ManualRedeemOutcome) -> ResetRedeemReply {
    ResetRedeemReply {
        account: named(outcome.account, Some(&outcome.name)),
        provider: provider(outcome.provider),
        redeemed: outcome.redeemed,
        message: Text::new(outcome.message.as_str()),
        result: outcome.result.as_ref().map(|r| Text::new(r.as_str())),
        resets_left: outcome.resets_left,
        cleared: outcome.cleared.iter().map(|s| Text::new(s)).collect(),
        windows_reset: outcome.windows_reset,
    }
}

fn account_resets(view: &AccountResetsView) -> AccountResets {
    AccountResets {
        account: named(view.account, Some(&view.name)),
        provider: provider(view.provider),
        details: view.details.as_ref().map(details),
        readable_at: optional_timestamp(view.readable_at),
        standing: view.standing.as_ref().map(standing),
    }
}

fn details(view: &AccountResetDetailsView) -> AccountResetDetails {
    AccountResetDetails {
        provider: provider(view.provider),
        error: view.error.as_ref().map(|e| Text::new(e.as_str())),
        seen_at: optional_timestamp(view.seen_at),
        stale: view.stale,
        retry_at: optional_timestamp(view.retry_at),
        ineligible_reason: view
            .ineligible_reason
            .as_ref()
            .map(|r| Text::new(r.as_str())),
        at_limit: view.at_limit,
        exhausted: view.exhausted.iter().map(|s| Text::new(s)).collect(),
        cooldown_until: optional_timestamp(view.cooldown_until),
        weekly_resets_at: optional_timestamp(view.weekly_resets_at),
        fleet_hold_until: optional_timestamp(view.fleet_hold_until),
        grants: view.grants.iter().map(grant).collect(),
    }
}

fn grant(g: &ResetGrantView) -> ResetGrant {
    ResetGrant {
        id: Text::new(&g.id),
        kind: match g.kind {
            CoreKind::Fable => ResetGrantKind::Fable,
            CoreKind::Session => ResetGrantKind::Session,
            CoreKind::Weekly => ResetGrantKind::Weekly,
            CoreKind::Codex => ResetGrantKind::Codex,
        },
        label: g.label.as_ref().map(|l| Text::new(l.as_str())),
        resets_left: g.resets_left,
        resets_total: g.resets_total,
        clears: g.clears.iter().map(|s| Text::new(s)).collect(),
        ends_at: optional_timestamp(g.ends_at),
        next: g.next,
        blocked: g.blocked.as_ref().map(|b| Text::new(b.as_str())),
        warnings: g.warnings.iter().map(|w| Text::new(w.as_str())).collect(),
    }
}

fn standing(s: &DomainStanding) -> AutoRedeemStanding {
    AutoRedeemStanding {
        armed: s.armed,
        exempt_reason: s.exempt_reason.as_deref().map(Text::new),
        credit_value_weeks: s.credit_value_weeks,
        days_to_reset: s.days_to_reset,
    }
}
