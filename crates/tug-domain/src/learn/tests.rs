//! Unit tests for `learn` when processing the outcome of a usage-credits
//! recheck probe.

use std::num::NonZeroU32;
use std::time::Duration;

use super::*;
use crate::account::{CreditsHold, CreditsReason, NewAccount, Plan, Saved};
use crate::admit::{Admit, admit};
use crate::decision::Next;
use crate::id::{AccountName, ModelId, Text};
use crate::model::{Family, Model, Provider};
use crate::outcome::{Denial, RateLimit, Receipt};
use crate::pool::Restored;
use crate::quota::{Stated, Verdict};
use crate::request::{CreditsRecheck, RefusedHow};
use crate::settings::{AccountSettings, Settings};

const NOW: Time = Time::from_millis(1_800_000_000_000);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn fable() -> Model {
    Model::new(ModelId::new("claude-fable-5").unwrap(), Family::Fable)
}

/// Account `number`, holding Fable off it for a day, its hold `order`th.
fn held(number: u64, order: u64) -> Account {
    let name = AccountName::new(&format!("account-{number}")).unwrap();
    let new = NewAccount::new(
        AccountId::from(number),
        Provider::Anthropic,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    let detail = Text::new("Usage credits are required for this model.");
    let hold = CreditsHold::new(
        &fable(),
        CreditsReason::NotInPlan,
        detail,
        NOW,
        NonZeroU32::MIN,
        Some(NOW + DAY),
        order,
    );
    let saved = Saved::new(Default::default(), Health::Ok, None, None, vec![hold]);
    Account::restore(new, false, saved)
}

/// What `learn` makes of `head` from `a`, sent as the recheck of its hold,
/// after `resends` resends: the next step, why `a` is tried if it is, the
/// resends used, and the order of `a`'s hold after.
fn recheck(head: Head, resends: u32) -> (Next, Option<TriedWhy>, u32, u64) {
    let accounts = vec![held(1, 0), held(2, 1)];
    let restored = [Restored::default(); Provider::COUNT];
    let (mut pool, _) = Pool::new(Settings::default(), accounts, restored, NOW).unwrap();
    let request = Request {
        provider: Provider::Anthropic,
        model: Some(fable()),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: crate::request::Role::Main,
        completion: true,
    };
    let mut attempt = Attempt {
        credits: CreditsRecheck::Out,
        resends,
        ..Attempt::new(&Settings::default())
    };
    let a = AccountId::from(1);
    let (Admit::Go(sent), _) = admit(&mut pool, &request, &mut attempt, a, NOW) else {
        panic!("the recheck is not admitted");
    };
    let outcome = Outcome::Head { sent, head };
    let (next, _) = learn(&mut pool, &request, &mut attempt, outcome, NOW);
    let order = pool.account(a).map_or(u64::MAX, |a| a.credits[0].order);
    assert_eq!(attempt.directed, None, "a recheck never detours");
    (next, attempt.tried(a).cloned(), attempt.resends, order)
}

/// A 429 that refuses `stated`'s windows, or none, with `retry_after`.
fn limit(spent: bool, retry_after: i64) -> Head {
    let refused = Stated {
        rejected: Some(spent),
        ..Stated::default()
    };
    Head::RateLimited(RateLimit::Limited {
        readings: Readings {
            five_hour: refused,
            verdict: Some(Verdict::Rejected),
            ..Readings::default()
        },
        retry_after: Some(retry_after),
    })
}

/// The relay of a reply to the recheck that went out on account 1 at the
/// start, with the account's epochs then.
fn relay() -> Next {
    Next::Relay(Receipt {
        account: AccountId::from(1),
        entitlement_epoch: 0,
        credits_epoch: 0,
        model_denial_epoch: 0,
        admitted_load: 1,
    })
}

/// A recheck that is not served takes the pool's answer: it spends a resend and
/// chooses again, which then refuses, and it never detours. A 403 that Claude
/// Code would read as a dead login is not relayed. A refused window rests the
/// account also with no resend left. Each answer but a 200, a stream and a
/// family refusal moves the holds rechecked to the back, past the pool's last
/// order, 2.
#[test]
fn a_credits_recheck_takes_the_pools_answer() {
    let again = Next::Choose { after: None };
    let status = |status| Head::Answered {
        status,
        readings: Readings::default(),
    };
    let family = |forbidden| Head::CreditsRequired {
        forbidden,
        scope: CreditsScope::Family {
            model: None,
            reason: CreditsReason::NotInPlan,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    };
    let request_scoped = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Request,
    };
    let refused = |how| Some(TriedWhy::Refused(how));
    let unauthorized = Head::Unauthorized {
        readings: Readings::default(),
        renewable: true,
    };
    let scope = Head::Forbidden {
        readings: Readings::default(),
        denial: Denial::Scope {
            client_credential: true,
        },
    };
    let cases = [
        (status(200), 0, (relay(), None, 0, 0)),
        (status(529), 0, (again.clone(), None, 1, 2)),
        (
            limit(true, 60),
            2,
            (again.clone(), Some(TriedWhy::Quota), 3, 2),
        ),
        (limit(false, 5), 0, (again.clone(), None, 1, 2)),
        (
            unauthorized,
            0,
            (
                Next::Renew {
                    account: AccountId::from(1),
                },
                refused(RefusedHow::Status401),
                1,
                2,
            ),
        ),
        (
            scope,
            0,
            (again.clone(), refused(RefusedHow::Status403), 1, 2),
        ),
        (family(true), 0, (again.clone(), None, 1, 2)),
        (family(false), 0, (relay(), None, 0, 2)),
        (request_scoped, 0, (relay(), None, 0, 2)),
        (
            Head::BillingRefused,
            0,
            (again.clone(), Some(TriedWhy::Billing), 1, 2),
        ),
        (
            Head::StreamFailed {
                readings: Readings::default(),
            },
            0,
            (relay(), None, 0, 0),
        ),
        (
            Head::TransportFailed { transient: false },
            0,
            (again, None, 1, 2),
        ),
    ];
    let wrong: Vec<_> = cases
        .into_iter()
        .map(|(head, resends, expected)| (recheck(head.clone(), resends), expected, head))
        .filter(|(found, expected, _)| found != expected)
        .collect();
    assert!(wrong.is_empty(), "found, expected, head: {wrong:#?}");
}
