//! Refusal handling for 401, 403, account-refusal 400, model-unsupported 400,
//! usage-credits, and billing failures.
//!
//! Each refusal skips the failing account for the rest of the request because
//! clients never see the injected upstream credentials and cannot repair them.

use crate::account::{CreditsReason, ErrorCode, RefusalCode};
use crate::changes::{Event, Record};
use crate::decision::Next;
use crate::id::{AccountId, ModelId, Text};
use crate::learn::Learning;
use crate::model::{AuthKind, Model};
use crate::outcome::{AccountRefusal, CreditsScope, Denial};
use crate::request::{RefusedHow, TriedWhy};
use crate::settings::BILLING_COOLDOWN;

/// Error detail stored when an OAuth login without a refresh token receives a
/// 401 response.
const NO_REFRESH: &str = "upstream rejected its token (401) and it has no refresh token";

/// Handles [`Head::Unauthorized`](crate::Head::Unauthorized).
///
/// On a renewable OAuth login, forces one token refresh and retries the
/// request. A second 401 skips the account for this request while leaving it in
/// rotation. Non-renewable OAuth logins enter [`Health::Error`](crate::Health::Error),
/// while API-key accounts enter an escalating ephemeral cooldown. A
/// usage-credits recheck refreshes the token for later requests and falls
/// through to the pool's answer. Removed accounts skip refresh and re-choose.
pub(super) fn unauthorized(learning: &mut Learning<'_>, renewable: bool) -> Next {
    let account = learning.receipt.account;
    let rechecks = learning.attempt.rechecks_credits();
    let is_oauth = learning
        .pool
        .account(account)
        .is_some_and(|a| a.auth_kind == AuthKind::OAuth);
    let can_renew = renewable && is_oauth;
    let first = can_renew
        && !learning.attempt.reauthed.contains(&account)
        && (learning.resend_left() || rechecks);
    if first {
        learning.attempt.reauthed.push(account);
        if !rechecks {
            learning.attempt.spend();
            return Next::Renew { account };
        }
    }
    if !can_renew && let Some(found) = learning.pool.account_mut(account) {
        match found.auth_kind {
            // API-key 401 enters the ephemeral escalating cooldown `[60s, 300s,
            // 900s, 3600s]`, never permanent `Health::Error`.
            AuthKind::ApiKey => {
                found.reject_credential(learning.now, &mut learning.changes.events);
            }
            AuthKind::OAuth => {
                let detail = Text::ours(NO_REFRESH);
                if found.fail(
                    ErrorCode::CredentialRejected,
                    detail,
                    None,
                    learning.now,
                    &mut learning.changes.events,
                ) {
                    learning.changes.records.push(Record::rests_of(found));
                }
            }
        }
    }
    learning
        .attempt
        .mark(account, TriedWhy::Refused(RefusedHow::Status401));
    learning.attempt.spend();
    renewal(account, first)
}

fn renewal(account: AccountId, renew: bool) -> Next {
    if renew {
        Next::Renew { account }
    } else {
        Next::Choose { after: None }
    }
}

/// Handles [`Head::Forbidden`](crate::Head::Forbidden).
///
/// Scope 403s on GET requests with a client bearer token relay once on the
/// client's own credential without moving the pool. Other 403s skip the account
/// for this request (bounded by the tried list), applying entitlement cooldowns
/// or permanent account errors when indicated.
pub(super) fn forbidden(learning: &mut Learning<'_>, denial: &Denial) -> Next {
    let how = match denial {
        Denial::Scope {
            client_credential: true,
        } if !learning.attempt.rechecks_credits() => return Next::RelayOnClientCredential,
        Denial::Plain | Denial::Scope { .. } => RefusedHow::Status403,
        Denial::Entitlement { detail } => {
            let epoch = learning.receipt.entitlement_epoch;
            learning.write(|account, now, events| {
                account.deny_entitlement(epoch, detail.as_ref(), now, events)
            });
            RefusedHow::Entitlement
        }
        // A 403 refusing the account for verification names where to verify.
        Denial::Account(refusal) => {
            refuse(learning, refusal);
            RefusedHow::Account {
                verify_at: refusal.verify_at().cloned(),
                verification: refusal.code() == RefusalCode::VerificationRequired,
            }
        }
    };
    learning.move_on(TriedWhy::Refused(how))
}

/// Handles [`Head::AccountRefused`](crate::Head::AccountRefused): marks the
/// account in error and fails over without attaching a verification link.
pub(super) fn account_refused(learning: &mut Learning<'_>, refusal: &AccountRefusal) -> Next {
    refuse(learning, refusal);
    learning.move_on(TriedWhy::Refused(RefusedHow::Account {
        verify_at: None,
        verification: false,
    }))
}

/// Handles [`Head::ModelUnsupported`](crate::Head::ModelUnsupported): puts
/// `model` on the `[5m, 15m, 1h]` denial ladder for this account and fails
/// over.
pub(super) fn model_unsupported(
    learning: &mut Learning<'_>,
    model: &ModelId,
    detail: Option<&Text>,
) -> Next {
    let epoch = learning.receipt.model_denial_epoch;
    learning.write(|account, now, events| account.deny_model(model, epoch, detail, now, events));
    learning.move_on(TriedWhy::ModelUnsupported)
}

fn refuse(learning: &mut Learning<'_>, refusal: &AccountRefusal) {
    learning.write(|account, now, events| {
        let code = ErrorCode::Refused(refusal.code());
        account.fail(
            code,
            refusal.message().clone(),
            refusal.link().cloned(),
            now,
            events,
        )
    });
}

/// Handles [`Head::CreditsRequired`](crate::Head::CreditsRequired).
///
/// Family-scoped refusals arm a usage-credits hold and fail over while
/// retaining the refusal body in case no other account can serve.
/// Request-scoped refusals (such as fast mode) and non-403 recheck responses
/// relay directly to the client. A 403 during a recheck is not relayed so the
/// client does not treat it as a dead login.
pub(super) fn credits_required(
    learning: &mut Learning<'_>,
    forbidden: bool,
    scope: &CreditsScope,
) -> Next {
    let request = learning.request;
    let relayed = match scope {
        CreditsScope::Family {
            model,
            reason,
            detail,
        } => {
            if let Some(model) = model.as_ref().or(request.model.as_ref()) {
                hold(learning, model, *reason, detail);
            }
            false
        }
        CreditsScope::Request => true,
    };
    let rechecks = learning.attempt.rechecks_credits();
    if rechecks && forbidden {
        return learning.again();
    }
    if relayed || rechecks {
        return learning.relay();
    }
    let account = learning.receipt.account;
    learning.attempt.kept_credits_refusal = true;
    if !learning.attempt.credits_refused.contains(&account) {
        learning.attempt.credits_refused.push(account);
    }
    learning.move_on(TriedWhy::Credits)
}

fn hold(learning: &mut Learning<'_>, model: &Model, reason: CreditsReason, detail: &Text) {
    if learning.pool.account(learning.receipt.account).is_none() {
        return;
    }
    let order = learning.pool.next_order();
    let Some(account) = learning.pool.account_mut(learning.receipt.account) else {
        return;
    };
    account.hold_credits(
        model,
        reason,
        detail,
        order,
        learning.now,
        &mut learning.changes,
    );
    learning.changes.records.push(Record::rests_of(account));
}

/// Handles [`Head::BillingRefused`](crate::Head::BillingRefused): arms a
/// five-minute billing cooldown and fails over to another account.
pub(super) fn billing_refused(learning: &mut Learning<'_>) -> Next {
    learning.write(|account, now, events| {
        let until = now + BILLING_COOLDOWN;
        account.billing_until = Some(until);
        events.push(Event::BillingRefused {
            account: account.id,
            until,
        });
        true
    });
    learning.move_on(TriedWhy::Billing)
}
