//! Slice 4's walks of one request: admission, the waits, and the pool's own
//! answers when no account can serve (sections 3.4, 3.5 and 4.6 of the
//! design note).

use std::time::Duration;

use tug_domain::{
    AccountRefusal, Admit, Answer, Attempt, Bucket, CreditsReason, CreditsScope, Denial, Exhausted,
    ExhaustedCode, Family, Head, Health, How, Link, Named, Next, NotRenewed, Outcome, PassedOver,
    Pool, Ramp, Readings, RefusalCode, RefusedAccount, RefusedHow, RenewalFailed, Reply, Request,
    Settings, Text, Thresholds, Time, TriedWhy, UnrenewedAccount, Verdict, Why, admit, apply,
    decide, learn,
};

use crate::support::{
    DAY, Ending, HOUR, MILLISECOND, MINUTE, NOW, SECOND, STEP, Saving, Upstream, account, auto,
    build_all, called, drive, error, five_hour_refused, fresh, get, has_tried, hear, id, ok,
    per_minute, pool_on, pool_with, ratio, rejected, request, resends, sent, served, why,
};

/// A pool of `accounts` on account 1, with `hold`, in whole seconds, and
/// `ramp`.
fn on_1(accounts: Vec<Saving>, hold: Duration, ramp: Ramp) -> Pool {
    let seconds = u32::try_from(hold.as_secs()).unwrap();
    let settings = Settings::default()
        .with_hold_seconds(seconds)
        .with_ramp(ramp);
    pool_on(settings, auto(1), build_all(accounts))
}

/// A pool of `accounts` on account 1 with the default settings.
fn plain(accounts: Vec<Saving>) -> Pool {
    on_1(accounts, Duration::ZERO, Ramp::default())
}

/// A pool of `accounts` on account 1 that may hold a request for `hold`.
fn holding(accounts: Vec<Saving>, hold: Duration) -> Pool {
    on_1(accounts, hold, Ramp::default())
}

/// A 429 that refuses the 5-hour window until `reset`, sent at `now`, with
/// the `retry-after` the fake provider gives: the seconds to the reset.
fn spent_until(reset: Time, now: Time) -> Head {
    let seconds = (reset - now).as_millis().div_ceil(1000);
    let readings = Readings {
        five_hour: rejected(1.0, reset),
        verdict: Some(Verdict::Rejected),
        ..Readings::default()
    };
    Head::RateLimited(tug_domain::RateLimit::Limited {
        readings,
        retry_after: Some(i64::try_from(seconds).unwrap()),
    })
}

/// A 403 that denies the organization's sign-ins.
fn entitlement() -> Head {
    Head::Forbidden {
        readings: Readings::default(),
        denial: Denial::Entitlement {
            detail: Text::new(
                "OAuth authentication is currently not allowed for this organization.",
            ),
        },
    }
}

/// A plain 403.
fn plain_403() -> Head {
    Head::Forbidden {
        readings: Readings::default(),
        denial: Denial::Plain,
    }
}

/// A usage-credits refusal of Fable for a spent allowance.
fn fable_credits() -> Head {
    Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: None,
            reason: CreditsReason::AllowanceSpent,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    }
}

/// How many more requests for `request` account 1 admits at `at`, and the
/// moment it names once it admits no more, or `None` after a hundred.
fn admits(pool: &mut Pool, request: &Request, at: Time) -> (u32, Option<Time>) {
    let mut count = 0;
    while count < 100 {
        match admit(pool, request, &mut fresh(), id(1), at).0 {
            Admit::Go(_) => count += 1,
            Admit::Wait { until } => return (count, Some(until)),
            Admit::Choose => panic!("account 1 sent the request back"),
        }
    }
    (count, None)
}

/// "_rampCap grows linearly during the window and lifts after it", with the
/// defaults and with the proxy test's own ramp, and a ramp whose counts are not
/// whole. A request that waits is told the step at which the cap passes the
/// requests already waiting.
#[test]
fn the_cap_grows_by_a_step_and_lifts_after_the_window() {
    let opus = request(Family::Opus, None);
    let ms = |n: u32| n * MILLISECOND;
    // The defaults: 1 at the start, 2 after 250 ms, 5 after a second, and no
    // limit at 30 seconds.
    let mut pool = plain(vec![account(1)]);
    let found = [NOW, NOW + ms(250), NOW + SECOND, NOW + 30 * SECOND]
        .map(|at| admits(&mut pool, &opus, at));
    let expected = [
        (1, Some(NOW + ms(250))),
        (1, Some(NOW + ms(500))),
        (3, Some(NOW + ms(1250))),
        (100, None),
    ];
    assert_eq!(found, expected);
    assert_eq!(
        get(&pool, 1).pace().ramp_from(),
        None,
        "the window ends the ramp"
    );

    // The proxy's: one at the start and two more each 100 ms, for a second.
    let ramp = Ramp::new(true, 1.0, 2.0, ms(100), SECOND).unwrap();
    let mut pool = on_1(vec![account(1)], Duration::ZERO, ramp);
    let found =
        [NOW, NOW + ms(100), NOW + ms(250), NOW + SECOND].map(|at| admits(&mut pool, &opus, at).0);
    assert_eq!(found, [1, 2, 2, 100]);

    // Half a request at the start and half a request a step.
    let ramp = Ramp::new(true, 0.5, 0.5, ms(250), 30 * SECOND).unwrap();
    let mut pool = on_1(vec![account(1)], Duration::ZERO, ramp);
    let found = [NOW, NOW + ms(250), NOW + ms(500)].map(|at| admits(&mut pool, &opus, at));
    let next = Some(NOW + ms(500));
    assert_eq!(found, [(1, next), (0, next), (1, Some(NOW + ms(1000)))]);
}

/// "admit caps concurrency to a freshly-switched account; release frees a slot"
/// and "switching to a new account begins a ramp on it". Two requests at a move
/// both choose the new account; the second waits until the next step, or until
/// the first one's head frees its slot.
#[test]
fn a_new_current_account_admits_one_request_at_first() {
    let spent = account(1).reading(Bucket::FiveHour, 0.99, NOW);
    let mut pool = plain(vec![spent, account(2)]);
    let opus = request(Family::Opus, None);
    let at = NOW + MINUTE;
    let (mut first, mut second) = (fresh(), fresh());
    let chosen =
        [&mut first, &mut second].map(|attempt| served(&decide(&mut pool, &opus, attempt, at).0));
    assert_eq!(chosen, [Some((2, How::Moved)), Some((2, How::Current))]);
    assert_eq!(get(&pool, 2).pace().ramp_from(), Some(at));

    let Admit::Go(out) = admit(&mut pool, &opus, &mut first, id(2), at).0 else {
        panic!("the first request is not admitted");
    };
    let waits = admit(&mut pool, &opus, &mut second, id(2), at).0;
    assert_eq!(waits, Admit::Wait { until: at + STEP });
    assert_eq!(
        get(&pool, 2).pace().waiting(),
        1,
        "a request that waits takes no slot"
    );

    let head = ok(Readings::default());
    let _ = learn(
        &mut pool,
        &opus,
        &mut first,
        Outcome::Head { sent: out, head },
        at,
    );
    let admitted = admit(&mut pool, &opus, &mut second, id(2), at).0;
    assert!(matches!(admitted, Admit::Go(_)), "{admitted:?}");
}

/// "admit holds a request during a pause, then admits once it lifts" and "ramp
/// disabled → admit is immediate and unbounded"; and the pause still holds
/// requests with storm control off. With the ramp on the backlog then leaves
/// through the ramp armed at the pause's end.
#[test]
fn a_pause_makes_admit_wait_also_with_the_ramp_off() {
    let opus = request(Family::Opus, None);
    let off = Ramp::new(false, 1.0, 1.0, STEP, 30 * SECOND).unwrap();
    for ramp in [off, Ramp::default()] {
        let mut pool = on_1(vec![account(1)], Duration::ZERO, ramp);
        let _ = hear(&mut pool, &opus, &mut fresh(), 1, per_minute(30), NOW);
        let until = NOW + 30 * SECOND;
        let held = [NOW + SECOND, until - MILLISECOND]
            .map(|at| admit(&mut pool, &opus, &mut fresh(), id(1), at).0);
        assert_eq!(held, [Admit::Wait { until }, Admit::Wait { until }]);
        let after = admits(&mut pool, &opus, until);
        let expected = if ramp.enabled() {
            (1, Some(until + STEP))
        } else {
            (100, None)
        };
        assert_eq!(after, expected, "ramp on: {}", ramp.enabled());
    }
}

/// "release never drives inFlight negative". Each head gives back its own slot,
/// once: a slot is neither `Copy` nor `Clone`, so a second report of one does
/// not build (the doc test of `Sent`). With three requests out where the ramp
/// allows three, two heads free two, and the cap still counts the third. A slot
/// this pool never gave, as a bug in the core could bring, frees nothing below
/// zero.
#[test]
fn a_slot_is_given_back_once_and_never_below_zero() {
    let opus = request(Family::Opus, None);
    let mut pool = plain(vec![account(1)]);
    let at = NOW + 2 * STEP;
    let [first, second, _third] = [(); 3].map(|()| sent(&mut pool, &opus, &mut fresh(), 1, at));
    for out in [first, second] {
        let head = ok(Readings::default());
        let _ = learn(
            &mut pool,
            &opus,
            &mut fresh(),
            Outcome::Head { sent: out, head },
            at,
        );
    }
    assert_eq!(get(&pool, 1).pace().waiting(), 1);
    assert_eq!(admits(&mut pool, &opus, at), (2, Some(NOW + 3 * STEP)));

    let mut elsewhere = plain(vec![account(1)]);
    let stray = sent(&mut elsewhere, &opus, &mut fresh(), 1, NOW);
    let mut idle = plain(vec![account(1)]);
    let head = ok(Readings::default());
    let _ = learn(
        &mut idle,
        &opus,
        &mut fresh(),
        Outcome::Head { sent: stray, head },
        NOW,
    );
    assert_eq!(get(&idle, 1).pace().waiting(), 0);
    assert_eq!(admits(&mut idle, &opus, NOW), (1, Some(NOW + STEP)));
}

/// And: a request that was admitted and then never sent, because the proxy's
/// own queue for the upstream was full, or whose client left before its head,
/// gives its slot back with `release`. The slot is free for the next request at
/// once, and nothing else changes: no reading, no rest, no account marked, the
/// pool as it was before the admission.
#[test]
fn a_slot_released_unsent_frees_it_and_changes_nothing_else() {
    let opus = request(Family::Opus, None);
    let mut pool = plain(vec![account(1), account(2)]);
    let before = pool.clone();
    let out = sent(&mut pool, &opus, &mut fresh(), 1, NOW);
    assert_eq!(admits(&mut pool, &opus, NOW), (0, Some(NOW + STEP)));
    tug_domain::release(&mut pool, out);
    assert_eq!(pool, before);
    assert_eq!(admits(&mut pool, &opus, NOW), (1, Some(NOW + STEP)));
}

/// ("requests queued on an account rotate if another request quarantines it"),
/// ("requests queued on an account fail over once another request finds it
/// refused") and (a removed account names no other): a request that chose an
/// account and waits to be admitted is sent back to `decide` when the account
/// left or can no longer serve it. Only the entitlement cooldown spends a
/// resend, and only while one is left; a quota rest armed meanwhile is not
/// checked.
#[test]
fn an_account_that_changed_while_the_request_waited_sends_it_back() {
    let opus = request(Family::Opus, None);
    let advised = request(Family::Opus, Some(Family::Fable));
    let fable_refusal = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: Some(crate::support::model(Family::Fable)),
            reason: CreditsReason::NotInPlan,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    };
    let refusal = AccountRefusal::new(
        RefusalCode::OrganizationDisabled,
        Text::new("This organization has been disabled.").unwrap(),
        None,
        None,
    );
    let opus_credits = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: None,
            reason: CreditsReason::NotInPlan,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    };
    let cases = [
        (
            &opus,
            Head::AccountRefused {
                readings: Readings::default(),
                refusal,
            },
            0,
        ),
        (&opus, opus_credits, 0),
        (&advised, fable_refusal, 0),
        (&opus, Head::BillingRefused, 0),
        (&opus, entitlement(), 1),
    ];
    for (waiting, change, spent) in cases {
        let mut pool = plain(vec![account(1), account(2)]);
        let mut attempt = fresh();
        assert_eq!(
            served(&decide(&mut pool, waiting, &mut attempt, NOW).0),
            Some((1, How::Current))
        );
        // Another request learns something about `a` meanwhile.
        let _ = hear(&mut pool, waiting, &mut fresh(), 1, change.clone(), NOW);
        let answer = admit(&mut pool, waiting, &mut attempt, id(1), NOW).0;
        let (decision, _) = decide(&mut pool, waiting, &mut attempt, NOW);
        let changed = PassedOver {
            account: id(1),
            why: Why::Tried(TriedWhy::Changed),
        };
        let found = (
            answer,
            resends(&attempt),
            served(&decision),
            decision.passed_over,
        );
        let expected = (Admit::Choose, spent, Some((2, How::Moved)), vec![changed]);
        assert_eq!(found, expected, "{change:?}");
    }

    // Removed: no resend is spent, and the next choice is made without it.
    let mut pool = plain(vec![account(1), account(2)]);
    let mut attempt = fresh();
    let _ = decide(&mut pool, &opus, &mut attempt, NOW);
    let _ = apply(
        &mut pool,
        &tug_domain::Command::Remove { account: id(1) },
        NOW,
    )
    .unwrap();
    let answer = admit(&mut pool, &opus, &mut attempt, id(1), NOW).0;
    let found = (answer, resends(&attempt), has_tried(&attempt, 1));
    assert_eq!(found, (Admit::Choose, 0, true));
    let next = served(&decide(&mut pool, &opus, &mut attempt, NOW).0);
    assert_eq!(next, Some((2, How::Moved)));

    // With no resend left the entitlement cooldown no longer sends it back,
    // and a quota rest is never checked: the request draws the refusal itself.
    let mut pool = plain(vec![account(1), account(2)]);
    let mut last = crate::support::out_of_resends(&mut pool, &opus, NOW);
    let _ = hear(&mut pool, &opus, &mut fresh(), 1, entitlement(), NOW);
    let answer = admit(&mut pool, &opus, &mut last, id(1), NOW).0;
    assert!(matches!(answer, Admit::Go(_)), "{answer:?}");
    let mut pool = plain(vec![account(1), account(2)]);
    let _ = hear(
        &mut pool,
        &opus,
        &mut fresh(),
        1,
        five_hour_refused(Some(60)),
        NOW,
    );
    let answer = admit(&mut pool, &opus, &mut fresh(), id(1), NOW).0;
    assert!(matches!(answer, Admit::Go(_)), "{answer:?}");
}

/// The pool's 429 for a request with `attempt` at `now`. Another request
/// takes the recheck first, when one is due, as one would in a pool no
/// account can serve.
fn exhausted(pool: &mut Pool, request: &Request, attempt: &Attempt, now: Time) -> Exhausted {
    let _ = decide(pool, request, &mut attempt.clone(), now);
    let (decision, _) = decide(pool, request, &mut attempt.clone(), now);
    match decision.answer {
        Answer::Refuse(Reply::Exhausted(exhausted)) => exhausted,
        other @ (Answer::Serve(_) | Answer::Wait { .. } | Answer::Refuse(_)) => {
            panic!("not the pool's 429: {other:?}")
        }
    }
}

/// Account `number` with its shared weekly window spent, resetting
/// `resets_in` from `NOW`.
fn weekly_spent(number: u64, resets_in: Duration) -> Saving {
    account(number)
        .reading(Bucket::Weekly, 1.0, NOW)
        .resets(Bucket::Weekly, NOW + resets_in)
}

/// The cases of `computeRetryAfter` that have no API key and no Codex account.
/// Within an account the latest of its blocks with a clock answers; across the
/// pool the soonest account does; only a window that blocks the request names a
/// reset; and an account blocked by nothing with a clock counts as a minute
/// away. A family with a bucket of its own is timed by the shared bucket too
/// when that is spent, Sonnet as well as Fable.
#[test]
fn the_wait_is_the_soonest_account_by_its_latest_block() {
    let [opus, fable, sonnet] =
        [Family::Opus, Family::Fable, Family::Sonnet].map(|f| request(f, None));
    let five_hour = |used: f64, resets_in: Duration| {
        account(1)
            .reading(Bucket::FiveHour, used, NOW)
            .resets(Bucket::FiveHour, NOW + resets_in)
    };
    let resting = |number: u64, until: Duration| {
        account(number).health(Health::Resting {
            until: NOW + until,
            since: NOW,
        })
    };
    let timed = |length: Duration| {
        let seconds = u32::try_from(length.as_secs()).unwrap();
        (seconds, Some(NOW + length))
    };
    let untimed = (60, None);
    let tried_2 = |pool: &mut Pool| {
        let mut attempt = fresh();
        let failed = Head::TransportFailed { transient: false };
        let _ = hear(pool, &opus, &mut attempt, 2, failed, NOW);
        attempt
    };
    let fable_weekly = |fable: f64, fable_in: Duration, shared: f64, shared_in: Duration| {
        account(1)
            .reading(Bucket::Fable, fable, NOW)
            .resets(Bucket::Fable, NOW + fable_in)
            .reading(Bucket::Weekly, shared, NOW)
            .resets(Bucket::Weekly, NOW + shared_in)
    };
    let weekly_at_90 = Thresholds::new(ratio(0.98), None, Some(ratio(0.9)), None, None);
    let at_95 = || {
        account(1)
            .reading(Bucket::Weekly, 0.95, NOW)
            .resets(Bucket::Weekly, NOW + DAY)
            .verdict(Verdict::Rejected, NOW)
    };
    type Case<'a> = (&'a str, Pool, &'a Request, bool, (u32, Option<Time>));
    let cases: Vec<Case<'_>> = vec![
        (
            "a spent weekly window",
            plain(vec![weekly_spent(1, 3 * DAY)]),
            &opus,
            false,
            timed(3 * DAY),
        ),
        (
            "a 5-hour window with headroom",
            plain(vec![
                five_hour(0.12, MINUTE)
                    .reading(Bucket::Weekly, 1.0, NOW)
                    .resets(Bucket::Weekly, NOW + 2 * DAY),
            ]),
            &opus,
            false,
            timed(2 * DAY),
        ),
        (
            "a spent 5-hour window",
            plain(vec![five_hour(1.0, 2 * HOUR)]),
            &opus,
            false,
            timed(2 * HOUR),
        ),
        (
            "the pool's weekly threshold",
            pool_with(weekly_at_90, build_all(vec![at_95()])),
            &opus,
            false,
            timed(DAY),
        ),
        (
            "a weekly window under the threshold",
            plain(vec![at_95()]),
            &opus,
            false,
            untimed,
        ),
        (
            "Fable's own bucket",
            plain(vec![fable_weekly(1.0, 2 * DAY, 0.2, 6 * DAY)]),
            &fable,
            false,
            timed(2 * DAY),
        ),
        (
            "both weekly buckets",
            plain(vec![fable_weekly(1.0, DAY, 1.0, 5 * DAY)]),
            &fable,
            false,
            timed(5 * DAY),
        ),
        (
            "the shared bucket behind Sonnet",
            plain(vec![weekly_spent(1, 5 * DAY)]),
            &sonnet,
            false,
            timed(5 * DAY),
        ),
        (
            "a rest beside a spent week",
            plain(vec![weekly_spent(1, 3 * DAY).health(Health::Resting {
                until: NOW + HOUR,
                since: NOW,
            })]),
            &opus,
            false,
            timed(3 * DAY),
        ),
        (
            "the first account back",
            plain(vec![
                weekly_spent(1, 3 * DAY),
                account(2)
                    .reading(Bucket::FiveHour, 1.0, NOW)
                    .resets(Bucket::FiveHour, NOW + HOUR),
            ]),
            &opus,
            false,
            timed(HOUR),
        ),
        (
            "a tried account with no clock",
            plain(vec![weekly_spent(1, 3 * DAY), account(2)]),
            &opus,
            true,
            untimed,
        ),
        (
            "a rejection with no clock",
            plain(vec![
                weekly_spent(1, 3 * DAY),
                account(2).verdict(Verdict::Rejected, NOW),
            ]),
            &opus,
            false,
            untimed,
        ),
        (
            "a sooner clock beside no clock",
            plain(vec![resting(1, 20 * SECOND), account(2)]),
            &opus,
            true,
            timed(20 * SECOND),
        ),
        (
            "an account in error",
            plain(vec![weekly_spent(1, 3 * DAY), account(2).health(error())]),
            &opus,
            false,
            timed(3 * DAY),
        ),
        (
            "an entitlement cooldown",
            plain(vec![account(1).entitlement(NOW + 10 * MINUTE)]),
            &opus,
            false,
            timed(10 * MINUTE),
        ),
        (
            "a disabled account",
            plain(vec![
                weekly_spent(1, 2 * DAY),
                account(2)
                    .disabled()
                    .reading(Bucket::FiveHour, 1.0, NOW)
                    .resets(Bucket::FiveHour, NOW + MINUTE),
            ]),
            &opus,
            false,
            timed(2 * DAY),
        ),
    ];
    let wrong: Vec<_> = cases
        .into_iter()
        .filter_map(|(what, mut pool, request, tried, expected)| {
            let attempt = if tried { tried_2(&mut pool) } else { fresh() };
            let found = exhausted(&mut pool, request, &attempt, NOW);
            let found = (found.retry_after, found.resets_at);
            (found != expected).then_some((what, found, expected))
        })
        .collect();
    assert!(wrong.is_empty(), "case, found, expected: {wrong:#?}");

    // "retry-after uses the quota reset when the other account needs advisor
    // credits".
    let held = account(1).hold(Family::Fable, CreditsReason::NotInPlan, NOW + DAY);
    let mut pool = plain(vec![held, resting(2, 600 * SECOND)]);
    let advised = request(Family::Opus, Some(Family::Fable));
    let found = exhausted(&mut pool, &advised, &fresh(), NOW);
    assert_eq!((found.retry_after, found.resets_at), timed(600 * SECOND));
}

/// ("an account blocked by nothing the proxy can time still falls back to 60s")
/// and: a rejection with no clock waits a minute and names no reset, and so
/// does an account kept out by its own threshold under the pool's, since the
/// wait reads the pool's thresholds. With nobody to ask, the wait is a minute
/// too.
#[test]
fn a_block_with_no_clock_waits_sixty_seconds() {
    let opus = request(Family::Opus, None);
    let own = account(1)
        .thresholds(tug_domain::AccountThresholds::All(ratio(0.9)))
        .reading(Bucket::Weekly, 0.95, NOW)
        .resets(Bucket::Weekly, NOW + DAY);
    let pools = [
        plain(vec![account(1).verdict(Verdict::Rejected, NOW)]),
        plain(vec![own]),
        plain(vec![account(1).health(error())]),
    ];
    let reasons = pools.each_ref().map(|pool| why(pool, 1, None, None, NOW));
    let expected = [
        Some(tug_domain::Reason::UpstreamRejected),
        Some(tug_domain::Reason::Quota),
        Some(tug_domain::Reason::Error),
    ];
    assert_eq!(reasons, expected);
    let waits = pools.map(|mut pool| {
        let found = exhausted(&mut pool, &opus, &fresh(), NOW);
        (found.retry_after, found.resets_at, found.code)
    });
    assert_eq!(waits, [(60, None, ExhaustedCode::PoolExhausted); 3]);
}

/// "a held request retries an account that recovered after it failed over", "a
/// held request never retries an account upstream refused, even once another
/// has recovered", "a held request never sends a token it could not renew, even
/// once another has recovered" and "an unrenewable token beside a same-named,
/// merely-exhausted account is held, not answered at once". A wait forgets the
/// accounts that waiting can cure, and never one that refused the request or
/// whose token could not be renewed.
#[test]
fn a_held_request_forgets_what_a_wait_can_cure() {
    let opus = request(Family::Opus, None);
    let recovers = |number: u64, reset: Time| {
        let mut calls = 0;
        move |account: u64, now: Time| {
            calls += u32::from(account == number);
            if account == number && calls > 1 {
                Upstream::Answers(ok(Readings::default()))
            } else {
                Upstream::Answers(spent_until(reset, now))
            }
        }
    };
    // `a` recovers after its 429; `b` stays spent for an hour.
    let mut pool = holding(vec![account(1), account(2)], 300 * SECOND);
    let mut a_recovers = recovers(1, NOW + 90 * SECOND);
    let mut upstream = |account: u64, now: Time| match account {
        2 => Upstream::Answers(spent_until(NOW + HOUR, now)),
        _ => a_recovers(account, now),
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    let calls = [(1, NOW), (2, NOW), (1, NOW + MINUTE)];
    assert_eq!(
        (run.calls, run.ending),
        (calls.to_vec(), Ending::Relayed(1))
    );

    // `b` recovers; `a` refused the request, and is never sent it again.
    let mut pool = holding(vec![account(1), account(2)], 300 * SECOND);
    let mut b_recovers = recovers(1, NOW + 90 * SECOND);
    let mut upstream = |account: u64, now: Time| match account {
        2 => Upstream::Answers(plain_403()),
        _ => b_recovers(account, now),
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    assert_eq!(
        (called(&run), run.ending),
        (vec![1, 2, 1], Ending::Relayed(1))
    );

    // `a`'s token could not be renewed: it is never sent, and its renewal
    // is not tried again.
    let mut pool = holding(vec![account(1), account(2)], 300 * SECOND);
    let mut renewals = 0;
    let mut b_recovers = recovers(1, NOW + 90 * SECOND);
    let mut upstream = |account: u64, now: Time| match account {
        2 => {
            renewals += 1;
            Upstream::CannotRenew(NotRenewed::Held {
                until: None,
                status: None,
            })
        }
        _ => b_recovers(account, now),
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    assert_eq!((called(&run), run.ending), (vec![1, 1], Ending::Relayed(1)));
    assert_eq!(renewals, 1);

    // Beside an account that is merely spent, a token that could not be
    // renewed is no reason to answer at once: the request is held.
    let mut pool = holding(vec![account(1), account(2)], 300 * SECOND);
    let mut upstream = |account: u64, now: Time| match account {
        2 => Upstream::CannotRenew(NotRenewed::Held {
            until: None,
            status: None,
        }),
        _ => Upstream::Answers(spent_until(NOW + HOUR, now)),
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    assert_eq!(&run.calls[..2], &[(1, NOW), (1, NOW + MINUTE)]);
}

/// "a held request whose hold budget runs out is answered 429" and "a held
/// request whose retry is still limited waits again and succeeds once upstream
/// recovers", with `hold` 6 s. Each wait is charged what it lasted, and a wait
/// restores the resends. After the budget the one short wait follows, which
/// restores none, so the next refusal goes to the client as a 429 with its
/// `retry-after`: the proxy retries inline with `retryCount` at its bound and
/// relays the limit.
#[test]
fn the_hold_budget_counts_time_held_and_ends_in_the_429() {
    let opus = request(Family::Opus, None);
    let mut pool = holding(vec![account(1), account(2)], 6 * SECOND);
    let mut upstream = |_: u64, now: Time| Upstream::Answers(spent_until(now + SECOND, now));
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    let last = NOW + 7 * SECOND;
    let answer = Ending::Answered(Reply::RateLimited { retry_after: 1 });
    assert_eq!((run.ending, now, run.calls.len()), (answer, last, 15));
    let instants: Vec<Time> = run.calls.iter().map(|(_, at)| *at).step_by(2).collect();
    let seconds: Vec<Time> = (0..8).map(|n| NOW + n * SECOND).collect();
    assert_eq!(instants, seconds, "two calls a second, never back to back");

    // Upstream recovers at 3 s, inside the budget.
    let mut pool = holding(vec![account(1), account(2)], 6 * SECOND);
    let mut upstream = |_: u64, now: Time| {
        if now < NOW + 3 * SECOND {
            Upstream::Answers(spent_until(now + SECOND, now))
        } else {
            Upstream::Answers(ok(Readings::default()))
        }
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    let times: Vec<Time> = run.calls.iter().map(|(_, at)| *at).collect();
    let expected = [0, 0, 1, 1, 2, 2, 3].map(|n| NOW + n * SECOND);
    assert_eq!((times, run.ending), (expected.to_vec(), Ending::Relayed(2)));
}

/// The rule, and 's first a held request wakes no later than the moment the
/// next recheck may go out, so a hold of ten minutes sends one recheck a
/// minute, and the request is served at the reset. The proxy sleeps a minute at
/// a time and charges the whole sleep before it takes it.
#[test]
fn a_hold_ends_when_the_next_recheck_may_go_out() {
    let opus = request(Family::Opus, None);
    let reset = |number: u64| match number {
        1 => NOW + 570 * SECOND,
        _ => NOW + HOUR,
    };
    let spent = |number: u64| {
        account(number)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, reset(number))
    };
    let mut pool = holding(vec![spent(1), spent(2)], 600 * SECOND);
    let mut upstream = |account: u64, now: Time| {
        if now < reset(account) {
            Upstream::Answers(spent_until(reset(account), now))
        } else {
            Upstream::Answers(ok(Readings::default()))
        }
    };
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut upstream);
    let mut expected: Vec<(u64, Time)> = (0..10)
        .map(|n| (if n == 1 { 2 } else { 1 }, NOW + n * MINUTE))
        .collect();
    expected.push((1, reset(1)));
    assert_eq!((run.calls, run.ending), (expected, Ending::Relayed(1)));

    // A request that arrives half a minute after another took the recheck
    // sleeps half a minute, not the minute's ceiling, and takes the next one.
    let mut pool = holding(vec![spent(1), spent(2)], 600 * SECOND);
    let first = served(&decide(&mut pool, &opus, &mut fresh(), NOW).0);
    assert_eq!(first, Some((1, How::Recheck)));
    let mut held = Attempt::new(pool.settings());
    let (waits, _) = decide(&mut pool, &opus, &mut held, NOW + 30 * SECOND);
    let wake = NOW + MINUTE;
    let hold = tug_domain::WaitKind::Hold;
    assert_eq!(
        waits.answer,
        Answer::Wait {
            until: wake,
            kind: hold
        }
    );
    let (woken, _) = decide(&mut pool, &opus, &mut held, wake);
    assert_eq!(served(&woken), Some((1, How::Recheck)));
}

/// ("temporarily exhausted fleet waits and retries instead of surfacing
/// synthetic 429") and ("an inline exhausted wait retries an account that
/// recovered during it"): with no hold, a request waits once, for at most 15
/// seconds; a longer wait is the pool's 429 at once; and a spent hold can be
/// followed by one more short wait.
#[test]
fn one_inline_wait_of_at_most_fifteen_seconds() {
    let opus = request(Family::Opus, None);
    let resting = |until: Duration| {
        account(1).health(Health::Resting {
            until: NOW + until,
            since: NOW,
        })
    };
    let answers = |head: fn(Time) -> Head| move |_: u64, now: Time| Upstream::Answers(head(now));
    let mut serving = answers(|_| ok(Readings::default()));

    let mut pool = plain(vec![resting(SECOND)]);
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut serving);
    assert_eq!(
        (run.calls, run.ending),
        (vec![(1, NOW + SECOND)], Ending::Relayed(1))
    );

    let mut pool = plain(vec![resting(16 * SECOND)]);
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut serving);
    let waited =
        matches!(&run.ending, Ending::Answered(Reply::Exhausted(e)) if e.retry_after == 16);
    assert!(run.calls.is_empty() && waited && now == NOW, "{run:?}");

    let recovering = |_: u64, now: Time| {
        if now < NOW + 5 * SECOND {
            Upstream::Answers(spent_until(NOW + 5 * SECOND, now))
        } else {
            Upstream::Answers(ok(Readings::default()))
        }
    };
    let mut pool = plain(vec![account(1), account(2)]);
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut { recovering });
    // The pool moved to `b` at `a`'s 429, so `b` serves after the wait.
    let calls = [(1, NOW), (2, NOW), (2, NOW + 5 * SECOND)];
    assert_eq!(
        (run.calls, run.ending),
        (calls.to_vec(), Ending::Relayed(2))
    );

    // Once only: the retry after it has no resend left, so the next limit
    // goes to the client. After a spent hold of 2 seconds, which restored
    // the resends, both accounts are tried again and then the pool answers.
    let mut spent = answers(|now| spent_until(now + 5 * SECOND, now));
    let later = NOW + 5 * SECOND;
    let mut pool = plain(vec![account(1), account(2)]);
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut spent);
    let calls = vec![(1, NOW), (2, NOW), (2, later)];
    let relayed = Ending::Answered(Reply::RateLimited { retry_after: 5 });
    assert_eq!((run.calls, run.ending, now), (calls, relayed, later));

    let mut pool = holding(vec![account(1), account(2)], 2 * SECOND);
    let mut now = NOW;
    let run = drive(&mut pool, &opus, &mut now, &mut spent);
    let calls = vec![(1, NOW), (2, NOW), (2, later), (1, later)];
    let answered = matches!(run.ending, Ending::Answered(Reply::Exhausted(_)));
    assert_eq!((run.calls, answered, now), (calls, true, later));
}

/// "an all-exhausted refusal carries error_code pool_exhausted, the retry-after
/// it sent, and the real reset", "the all-exhausted refusal keeps its type and
/// message", "an eligible account with no reset clock is pool_exhausted with
/// resets_at null" and "no eligible account is no_eligible_account with
/// resets_at null, since it is a configuration problem".
#[test]
fn the_429_carries_its_code_seconds_and_reset() {
    let opus = request(Family::Opus, None);
    let refusal = |saving: Saving| {
        let mut pool = plain(vec![saving]);
        let (decision, _) = decide(&mut pool, &opus, &mut fresh(), NOW);
        match decision.answer {
            Answer::Refuse(Reply::Exhausted(answer)) => answer,
            other @ (Answer::Serve(_) | Answer::Wait { .. } | Answer::Refuse(_)) => {
                panic!("not the pool's 429: {other:?}")
            }
        }
    };
    let rest = Health::Resting {
        until: NOW + 300 * SECOND,
        since: NOW,
    };
    let resting = refusal(account(1).health(rest));
    let found = (
        resting.code,
        resting.retry_after,
        resting.resets_at,
        resting.eligible,
    );
    assert_eq!(
        found,
        (
            ExhaustedCode::PoolExhausted,
            300,
            Some(NOW + 300 * SECOND),
            1
        )
    );
    assert_eq!(
        resting.to_string(),
        "No account can serve this request for claude-opus-5: all 1 account are at their quota \
         or rate limit. Quota resets in 5m."
    );

    let dead = refusal(account(1).health(error()));
    let names = vec![tug_domain::AccountName::new("account-1").unwrap()];
    let refused = Named {
        first: names,
        more: 0,
    };
    let found = (dead.code, dead.retry_after, dead.resets_at, dead.refused);
    assert_eq!(found, (ExhaustedCode::PoolExhausted, 60, None, refused));

    let off = refusal(account(1).disabled());
    let found = (
        off.code,
        off.retry_after,
        off.resets_at,
        off.eligible,
        off.disabled,
    );
    assert_eq!(found, (ExhaustedCode::NoEligibleAccount, 60, None, 0, 1));
    assert!(
        off.to_string()
            .contains("every account eligible for it is disabled (1)")
    );
}

/// The facts of a pool's 429 for `model`, retrying after `retry_after`, with
/// `eligible` accounts, `disabled` more, and those in error named.
fn facts(
    model: Option<&str>,
    retry_after: u32,
    counts: (u32, u32),
    need_login: &[&str],
    refused: &[&str],
) -> Exhausted {
    let named = |names: &[&str]| Named {
        first: names
            .iter()
            .take(3)
            .map(|n| tug_domain::AccountName::new(n).unwrap())
            .collect(),
        more: u32::try_from(names.len().saturating_sub(3)).unwrap(),
    };
    Exhausted {
        model: model.and_then(tug_domain::ModelId::new),
        code: if counts.0 == 0 {
            ExhaustedCode::NoEligibleAccount
        } else {
            ExhaustedCode::PoolExhausted
        },
        retry_after,
        resets_at: None,
        eligible: counts.0,
        disabled: counts.1,
        cordoned: 0,
        need_login: named(need_login),
        refused: named(refused),
        routing_down: Named::default(),
    }
}

/// Each case with no cordon and no routing proxy, with `tug` for `tug`: the
/// disabled are set apart, the model is named, one account reads in the
/// singular, an eligible pool of none is not exhaustion, the accounts that need
/// the operator are named by group, at most three in each, and a name is cut to
/// 64 characters. The last case goes through `decide`.
#[test]
fn the_message_counts_and_names_at_most_three() {
    let cases = [
        (
            facts(None, 60, (2, 1), &[], &[]),
            "No account can serve this request: all 2 accounts (1 more disabled) are at their quota or rate limit. Quota resets in 60s.",
        ),
        (
            facts(Some("claude-fable-5"), 60, (1, 0), &[], &[]),
            "No account can serve this request for claude-fable-5: all 1 account are at their quota or rate limit. Quota resets in 60s.",
        ),
        (
            facts(None, 0, (1, 0), &[], &[]),
            "No account can serve this request: all 1 account are at their quota or rate limit. Retry shortly.",
        ),
        (
            facts(None, 60, (0, 2), &[], &[]),
            "No account can serve this request: every account eligible for it is disabled (2).",
        ),
        (
            facts(None, 60, (0, 0), &[], &[]),
            "No account can serve this request: no configured account is eligible for it \u{2014} check which provider its accounts belong to.",
        ),
        (
            facts(Some("claude-fable-5-1"), 60, (2, 0), &["jpeg340"], &[]),
            "No account can serve this request for claude-fable-5-1: account \"jpeg340\" needs re-login (run: tug login); 1 account is at its quota or rate limit. Quota resets in 60s.",
        ),
        (
            facts(Some("claude-opus-5"), 183_600, (2, 1), &["jpeg340"], &[]),
            "No account can serve this request for claude-opus-5: account \"jpeg340\" needs re-login (run: tug login); 1 account is at its quota or rate limit. Quota resets in 2d 3h. (1 more disabled)",
        ),
        (
            facts(None, 0, (3, 0), &["b"], &[]),
            "No account can serve this request: account \"b\" needs re-login (run: tug login); 2 accounts are at their quota or rate limit. Retry shortly.",
        ),
        (
            facts(Some("claude-fable-5-1"), 60, (2, 1), &["a", "b"], &[]),
            "No account can serve this request for claude-fable-5-1: accounts \"a\", \"b\" need re-login (run: tug login), and no other account is eligible for it. (1 more disabled)",
        ),
        (
            facts(None, 60, (1, 0), &["solo"], &[]),
            "No account can serve this request: account \"solo\" needs re-login (run: tug login), and no other account is eligible for it.",
        ),
        (
            facts(None, 60, (6, 0), &["a", "b", "c", "d", "e"], &[]),
            "No account can serve this request: accounts \"a\", \"b\", \"c\" and 2 more need re-login (run: tug login); 1 account is at its quota or rate limit. Quota resets in 60s.",
        ),
        (
            facts(None, 60, (3, 0), &["a", "b", "c"], &[]),
            "No account can serve this request: accounts \"a\", \"b\", \"c\" need re-login (run: tug login), and no other account is eligible for it.",
        ),
        (
            facts(Some("m"), 90, (2, 1), &["x"], &[]),
            "No account can serve this request for m: account \"x\" needs re-login (run: tug login); 1 account is at its quota or rate limit. Quota resets in 90s. (1 more disabled)",
        ),
        (
            facts(None, 60, (3, 0), &["x"], &["r", "s"]),
            "No account can serve this request: account \"x\" needs re-login (run: tug login); accounts \"r\", \"s\" were refused by upstream (see: tug status), and no other account is eligible for it.",
        ),
        (
            facts(None, 60, (2, 0), &[], &["r"]),
            "No account can serve this request: account \"r\" was refused by upstream (see: tug status); 1 account is at its quota or rate limit. Quota resets in 60s.",
        ),
    ];
    let wrong: Vec<_> = cases
        .iter()
        .map(|(facts, said)| (facts.to_string(), *said))
        .filter(|(found, said)| found != said)
        .collect();
    assert!(wrong.is_empty(), "found, expected: {wrong:#?}");

    let long = "n".repeat(100);
    let cut = facts(None, 60, (1, 0), &[&long], &[]).to_string();
    assert!(
        cut.contains(&format!("account \"{}\" needs", "n".repeat(64))),
        "{cut}"
    );

    // Through `decide`: a dead login is named, an entitlement denial stays in
    // the waiting group, and its cooldown is the wait.
    let opus = request(Family::Opus, None);
    let mut pool = plain(vec![
        account(1).health(error_of(tug_domain::ErrorCode::RefreshRejected)),
        account(2).entitlement(NOW + 5 * MINUTE),
    ]);
    let said = exhausted(&mut pool, &opus, &fresh(), NOW).to_string();
    assert_eq!(
        said,
        "No account can serve this request for claude-opus-5: account \"account-1\" needs re-login (run: tug login); 1 account is at its quota or rate limit. Quota resets in 5m."
    );
}

/// An error of `code` that began at `NOW`.
fn error_of(code: tug_domain::ErrorCode) -> Health {
    let detail = Text::new("upstream rejected its refresh token (400 invalid_grant)").unwrap();
    Health::Error(tug_domain::ErrorReason::new(code, detail, NOW, None))
}

/// "with every account refused the error names all of them", "with every
/// reachable account refused, a disabled third account does not turn the 502
/// into a quota wait", "a refusal alongside a merely-exhausted account still
/// reports exhaustion", "an all-entitlement- denied 502 diagnoses policy
/// instead of recommending login", "a verification hold reports the portal link
/// instead of a re-login" and "a 401 and a 403... each print their own status";
/// ("with every account refused the client reads upstream's reason, not a
/// re-login").
#[test]
fn every_account_refused_is_a_502_and_a_partial_refusal_is_a_429() {
    let opus = request(Family::Opus, None);
    let answer = |accounts: Vec<Saving>, heads: [Head; 2]| {
        let mut pool = plain(accounts);
        let mut upstream = |account: u64, _: Time| {
            Upstream::Answers(heads[usize::try_from(account - 1).unwrap()].clone())
        };
        let mut now = NOW;
        let run = drive(&mut pool, &opus, &mut now, &mut upstream);
        assert_eq!(called(&run), [1, 2]);
        run.ending
    };
    let name = |number: u64| tug_domain::AccountName::new(&format!("account-{number}")).unwrap();
    let both = answer(vec![account(1), account(2)], [plain_403(), plain_403()]);
    let plain = |number| RefusedAccount {
        name: name(number),
        how: RefusedHow::Status403,
        refused: None,
        renewal: None,
    };
    let refused = Reply::Refused {
        accounts: vec![plain(1), plain(2)],
    };
    assert_eq!(both, Ending::Answered(refused.clone()));
    assert_eq!(
        refused.to_string(),
        "Upstream refused the credential for account \"account-1\" (403). Check the account, then \
         re-add it with: tug login; upstream refused the credential for account \"account-2\" \
         (403). Check the account, then re-add it with: tug login"
    );
    let beside_disabled = answer(
        vec![account(1), account(2), account(3).disabled()],
        [plain_403(), plain_403()],
    );
    assert_eq!(beside_disabled, Ending::Answered(refused));

    let partial = answer(
        vec![account(1), account(2)],
        [plain_403(), five_hour_refused(Some(300))],
    );
    assert!(
        matches!(partial, Ending::Answered(Reply::Exhausted(_))),
        "{partial:?}"
    );

    let denied = answer(vec![account(1), account(2)], [entitlement(), entitlement()]);
    let Ending::Answered(reply @ Reply::Refused { accounts }) = &denied else {
        panic!("not every account refused: {denied:?}");
    };
    let hows: Vec<_> = accounts.iter().map(|account| account.how.clone()).collect();
    assert_eq!(hows, [RefusedHow::Entitlement, RefusedHow::Entitlement]);
    assert_eq!(
        reply.to_string(),
        "No account served this request. Every account this request could use returned OAuth \
         entitlement denial (oauth_not_allowed_for_organization): \"account-1\", \"account-2\". \
         Tug temporarily removed them from automatic rotation; retry after the cooldown."
    );

    let verify = Link::new("https://claude.ai/settings/verify").unwrap();
    let held = AccountRefusal::new(
        RefusalCode::VerificationRequired,
        Text::new("Identity verification is required.").unwrap(),
        None,
        Some(verify),
    );
    let disabled = AccountRefusal::new(
        RefusalCode::OrganizationDisabled,
        Text::new("This organization has been disabled.").unwrap(),
        None,
        None,
    );
    let heads = [
        Head::AccountRefused {
            readings: Readings::default(),
            refusal: disabled,
        },
        Head::Forbidden {
            readings: Readings::default(),
            denial: Denial::Account(held),
        },
    ];
    let Ending::Answered(reply) = answer(vec![account(1), account(2)], heads) else {
        panic!("not the pool's answer");
    };
    assert_eq!(
        reply.to_string(),
        "Upstream refused account \"account-1\": This organization has been disabled.; upstream \
         requires identity verification for account \"account-2\", whose credential itself is \
         valid, so re-adding it will not help \u{2014} complete it at \
         https://claude.ai/settings/verify"
    );

    let dead = Head::Unauthorized {
        readings: Readings::default(),
        renewable: false,
    };
    let Ending::Answered(reply) = answer(vec![account(1), account(2)], [dead, plain_403()]) else {
        panic!("not the pool's answer");
    };
    let said = reply.to_string();
    assert!(
        said.contains("\"account-1\" (401)") && said.contains("\"account-2\" (403)"),
        "{said}"
    );
}

/// "a depleted account reports billing failure across requests (disabled
/// subscription: true / false)": every account the request could use in its
/// billing cooldown is the 402; one merely spent beside it is the 429.
#[test]
fn every_account_in_a_billing_cooldown_is_a_402() {
    let opus = request(Family::Opus, None);
    let run = |accounts: Vec<Saving>, second: Head| {
        let mut pool = plain(accounts);
        let mut upstream = |account: u64, _: Time| {
            Upstream::Answers(if account == 1 {
                Head::BillingRefused
            } else {
                second.clone()
            })
        };
        let mut now = NOW;
        drive(&mut pool, &opus, &mut now, &mut upstream).ending
    };
    for accounts in [
        vec![account(1), account(2)],
        vec![account(1), account(2), account(3).disabled()],
    ] {
        assert_eq!(
            run(accounts, Head::BillingRefused),
            Ending::Answered(Reply::Billing)
        );
    }
    assert_eq!(
        Reply::Billing.to_string(),
        "Upstream billing refused every eligible account. Check billing or purchase credits; Tug \
         retries after the billing cooldown."
    );
    let spent = run(vec![account(1), account(2)], five_hour_refused(Some(300)));
    assert!(
        matches!(spent, Ending::Answered(Reply::Exhausted(_))),
        "{spent:?}"
    );
}

/// ("an expired token that could not be renewed is not sent upstream; the
/// client is told, not given a 401", "with another account to serve, the
/// request fails over to it") and ("an unrenewable token is still named when a
/// disabled account sits in the fleet", "control: an unrenewable token beside a
/// spent account still gets the quota answer"). The wait is the longest hold on
/// a renewal, rounded up, or 30 seconds.
#[test]
fn tokens_that_could_not_be_renewed_are_a_503() {
    let opus = request(Family::Opus, None);
    let run = |accounts: Vec<Saving>, until: Option<Time>| {
        let mut pool = plain(accounts);
        let mut upstream = |account: u64, _: Time| match account {
            1 => Upstream::CannotRenew(NotRenewed::Held {
                until,
                status: None,
            }),
            _ => Upstream::Answers(ok(Readings::default())),
        };
        let mut now = NOW;
        drive(&mut pool, &opus, &mut now, &mut upstream)
    };
    let names = vec![UnrenewedAccount {
        name: tug_domain::AccountName::new("account-1").unwrap(),
        failed: RenewalFailed::Held { status: None },
    }];
    let unrenewed = |retry_after| {
        Ending::Answered(Reply::Unrenewed {
            retry_after,
            accounts: names.clone(),
        })
    };
    let alone = run(vec![account(1)], None);
    assert_eq!((alone.calls, alone.ending), (Vec::new(), unrenewed(30)));
    let held = run(
        vec![account(1)],
        Some(NOW + 90 * SECOND + 500 * MILLISECOND),
    );
    assert_eq!(held.ending, unrenewed(91));
    let beside_disabled = run(vec![account(1), account(2).disabled()], None);
    assert_eq!(beside_disabled.ending, unrenewed(30));
    assert_eq!(
        Reply::Unrenewed {
            retry_after: 30,
            accounts: names.clone()
        }
        .to_string(),
        "No account served this request: the token of \"account-1\" has expired and could not be \
         renewed (Token refresh failed). Retry shortly."
    );

    let fails_over = run(vec![account(1), account(2)], None);
    assert_eq!(
        (called(&fails_over), fails_over.ending),
        (vec![2], Ending::Relayed(2))
    );

    let mut pool = plain(vec![account(1), weekly_spent(2, 3 * DAY)]);
    let mut upstream = |account: u64, now: Time| match account {
        1 => Upstream::CannotRenew(NotRenewed::Held {
            until: None,
            status: None,
        }),
        _ => Upstream::Answers(spent_until(now + 3 * DAY, now)),
    };
    let mut now = NOW;
    let spent = drive(&mut pool, &opus, &mut now, &mut upstream);
    assert!(
        matches!(spent.ending, Ending::Answered(Reply::Exhausted(_))),
        "{spent:?}"
    );
}

/// The rule of the hold, and its whole seconds: a request held while no account
/// can serve always ends, served or refused, in a number of calls bounded by
/// its hold, with every wait ending ahead of where it began. Two accounts whose
/// 5-hour windows are spent until one and two hours from now answer each
/// recheck with a 429 until their reset. A hold of a fraction of a second,
/// which once ended where it began, cannot be set: the settings hold whole
/// seconds.
#[test]
fn a_held_request_ends_in_calls_its_hold_bounds() {
    let opus = request(Family::Opus, None);
    let reset = |number: u64| NOW + HOUR * u32::try_from(number).unwrap();
    let spent = |number| {
        account(number)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, reset(number))
    };
    for seconds in [0, 1, 2, 10, 90, 600, 4000] {
        let hold = SECOND * seconds;
        let mut pool = holding(vec![spent(1), spent(2)], hold);
        let mut upstream = |number: u64, now: Time| {
            if now >= reset(number) {
                Upstream::Answers(ok(Readings::default()))
            } else {
                Upstream::Answers(spent_until(reset(number), now))
            }
        };
        let mut now = NOW;
        let run = drive(&mut pool, &opus, &mut now, &mut upstream);
        let ended = matches!(
            run.ending,
            Ending::Relayed(_) | Ending::Answered(Reply::Exhausted(_))
        );
        let bound = 3 * (usize::try_from(seconds).unwrap() / 60 + 2);
        assert!(ended && run.calls.len() <= bound, "{seconds} s: {run:?}");
    }
}

/// What the client is told when no account served it names the real cause. The
/// 503 says why each renewal failed: a renewal the token endpoint refused for
/// now, or that a page in front of it answered, is to be retried; a refused
/// grant on the last retry is repaired by a new sign-in; a hold is not, and its
/// own words say what to do. A 401 whose forced renewal failed for now goes out
/// once more on the token it held, and when that is refused too the 502 says
/// the renewal failed rather than to sign in again.
#[test]
fn the_pools_answers_say_why_a_renewal_failed() {
    let opus = request(Family::Opus, None);
    let held = |status| NotRenewed::Held {
        until: None,
        status: Some(status),
    };
    let grant = NotRenewed::GrantRefused {
        detail: Text::new("invalid_grant: Refresh token not found or invalid").unwrap(),
    };
    let on_hold = NotRenewed::OnHold {
        appeal: Link::new("https://claude.ai/restricted").unwrap(),
    };
    // The renewal of account 1's expired token fails on the last retry.
    let last = |cause: NotRenewed| {
        let mut pool = plain(vec![account(1)]);
        let mut attempt = fresh();
        let _ = hear(&mut pool, &opus, &mut attempt, 1, per_minute(5), NOW);
        let outcome = Outcome::NotRenewed {
            account: id(1),
            cause,
        };
        let at = NOW + 5 * SECOND;
        let next = learn(&mut pool, &opus, &mut attempt, outcome, at).0;
        let Next::Answer(reply @ Reply::Unrenewed { .. }) = next else {
            panic!("not the 503: {next:?}");
        };
        reply.to_string()
    };
    let start = "No account served this request: the token of \"account-1\" has expired and could \
                 not be renewed";
    let said = [held(429), held(403), grant, on_hold].map(last);
    let expected = [
        format!("{start} (Token refresh failed (429)). Retry shortly."),
        format!("{start} (Token refresh failed (403)). Retry shortly."),
        format!(
            "{start} (invalid_grant: Refresh token not found or invalid). Re-add it with: tug \
             login"
        ),
        format!(
            "{start} (Your account is on hold and can't use Claude Code. View details or appeal: \
             https://claude.ai/restricted). Retry shortly."
        ),
    ];
    assert_eq!(said, expected);

    // A 401, a forced renewal that a page answered, and a second 401.
    let unauthorized = || Head::Unauthorized {
        readings: Readings::default(),
        renewable: true,
    };
    let mut pool = plain(vec![account(1)]);
    let mut attempt = fresh();
    let (next, _) = hear(&mut pool, &opus, &mut attempt, 1, unauthorized(), NOW);
    assert_eq!(next, Next::Renew { account: id(1) });
    let failed = Outcome::NotRenewed {
        account: id(1),
        cause: held(403),
    };
    let (next, _) = learn(&mut pool, &opus, &mut attempt, failed, NOW);
    assert_eq!(next, Next::Choose { after: None });
    let again = served(&decide(&mut pool, &opus, &mut attempt, NOW).0);
    assert_eq!(again, Some((1, How::Current)));
    let (next, _) = hear(&mut pool, &opus, &mut attempt, 1, unauthorized(), NOW);
    assert_eq!(next, Next::Choose { after: None });
    let answer = decide(&mut pool, &opus, &mut attempt, NOW).0.answer;
    let Answer::Refuse(reply @ Reply::Refused { .. }) = answer else {
        panic!("not the 502: {answer:?}");
    };
    assert_eq!(
        reply.to_string(),
        "The token of \"account-1\" could not be renewed: Token refresh failed (403)"
    );
}

/// "only the requesting client gets" the refusal: when every account holds the
/// family, the request that drew a refusal has it relayed, and a request that
/// drew none is not given another's: it rechecks the oldest hold instead.
#[test]
fn when_every_account_is_held_only_the_requester_gets_the_refusal() {
    let fable = request(Family::Fable, None);
    let mut pool = holding(vec![account(1), account(2)], 30 * SECOND);
    let mut refusing = |_: u64, _: Time| Upstream::Answers(fable_credits());
    let mut now = NOW;
    let first = drive(&mut pool, &fable, &mut now, &mut refusing);
    assert_eq!(
        (called(&first), first.ending),
        (vec![1, 2], Ending::Answered(Reply::KeptCreditsRefusal))
    );

    let (decision, _) = decide(&mut pool, &fable, &mut fresh(), NOW);
    assert_eq!(served(&decision), Some((1, How::CreditsRecheck)));
    let opus = request(Family::Opus, None);
    assert!(served(&decide(&mut pool, &opus, &mut fresh(), NOW).0).is_some());
}

/// "all-held requests re-check just the oldest hold and receive a fresh answer"
/// and "an all-held re-check with upstream 503 returns the hold's retry-after
/// and yields its place". The failed recheck moves its hold to the back, and
/// its request gets the pool's 429 at once, with no hold; the next request
/// rechecks the other account, and a served recheck ends that hold.
#[test]
fn an_all_held_request_rechecks_the_oldest_hold_once() {
    let fable = request(Family::Fable, None);
    let mut pool = holding(vec![account(1), account(2)], 30 * SECOND);
    let mut refusing = |_: u64, _: Time| Upstream::Answers(fable_credits());
    let mut now = NOW;
    let _ = drive(&mut pool, &fable, &mut now, &mut refusing);

    let at = NOW + MINUTE;
    let mut answering = |account: u64, _: Time| {
        Upstream::Answers(match account {
            1 => Head::Answered {
                status: 503,
                readings: Readings::default(),
            },
            _ => ok(Readings::default()),
        })
    };
    let mut now = at;
    let failed = drive(&mut pool, &fable, &mut now, &mut answering);
    let Ending::Answered(Reply::Exhausted(answer)) = &failed.ending else {
        panic!("not the pool's 429: {failed:?}");
    };
    let waited = (failed.calls.clone(), now);
    assert_eq!(waited, (vec![(1, at)], at), "a recheck takes no hold");
    assert!(
        (3000..=3600).contains(&answer.retry_after),
        "{}",
        answer.retry_after
    );

    let mut now = at;
    let next = drive(&mut pool, &fable, &mut now, &mut answering);
    assert_eq!((called(&next), next.ending), (vec![2], Ending::Relayed(2)));
    let fable_model = crate::support::model(Family::Fable);
    let reasons = [1, 2].map(|n| why(&pool, n, Some(&fable_model), None, at));
    assert_eq!(reasons, [Some(tug_domain::Reason::CreditsRequired), None]);
}

/// A refused renewal that names where to appeal puts the account on hold with
/// that link, as a refusal in a reply refuses it: a new sign-in is not the
/// remedy. The request moves on.
#[test]
fn a_refused_renewal_with_an_appeal_link_refuses_the_account() {
    let opus = request(Family::Opus, None);
    let mut pool = plain(vec![account(1), account(2)]);
    let appeal = Link::new("https://claude.ai/appeal").unwrap();
    let cause = NotRenewed::OnHold {
        appeal: appeal.clone(),
    };
    let mut attempt = fresh();
    let outcome = Outcome::NotRenewed {
        account: id(1),
        cause,
    };
    let (next, changes) = learn(&mut pool, &opus, &mut attempt, outcome, NOW);
    let Health::Error(reason) = get(&pool, 1).health() else {
        panic!("not in error");
    };
    let code = tug_domain::ErrorCode::Refused(RefusalCode::AccountOnHold);
    let detail = "Your account is on hold and can't use Claude Code. View details or appeal: \
                  https://claude.ai/appeal";
    let found = (next, reason.code(), reason.detail().as_str(), reason.link());
    assert_eq!(
        found,
        (Next::Choose { after: None }, code, detail, Some(&appeal))
    );
    assert_eq!(
        changes.events,
        [tug_domain::Event::Errored {
            account: id(1),
            code
        }]
    );
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    assert_eq!(served(&decision), Some((2, How::Moved)));
}
