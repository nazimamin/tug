//! `learn`: what a reply or a failure teaches the pool, and what the request
//! does next. Every outcome reaches `learn` through its public surface, with a
//! `Sent` taken just before, as the core hands one over.
//!
//! Unless a test says otherwise, account 1 is `a`, 2 is `b` and 3 is `c`, in
//! config order.

use std::time::Duration;

use tug_domain::{
    AccountRefusal, Answer, Attempt, Bucket, Changes, CreditsReason, CreditsScope, CursorKey,
    Denial, ErrorCode, ErrorReason, Event, Family, Head, Health, How, Link, Model, ModelId, Next,
    NotRenewed, Outcome, PassedOver, Pool, RateLimit, Readings, Reason, Receipt, Record,
    RefusalCode, RefusedHow, RenewalFailed, Reply, Request, RestEndedHow, Seen, Sent, Settings,
    Stated, Text, Time, TriedWhy, Unblocked, UnrenewedAccount, Verdict, Why, Window, advance,
    decide, learn,
};

use crate::support::{
    DAY, HOUR, MILLISECOND, MINUTE, NOW, SECOND, STEP, Saving, account, allowed, auto, build_all,
    current, five_hour_refused, five_hour_spent, get, headroom, hear, id, limited, model, ok,
    out_of_resends, per_minute, pool, pool_on, rejected, relays, request, rests, sent, served,
    used, why,
};

/// "Choose again at once".
const AGAIN: Next = Next::Choose { after: None };

/// Account `number` with its weekly window at 0.2, resetting `resets_in` from
/// `NOW`.
fn weekly(number: u64, resets_in: Duration) -> Saving {
    crate::support::weekly(number, 0.2, resets_in)
}

/// The accounts of section 4: weekly windows that reset in 2, 6 and 4 days.
fn trio() -> Vec<Saving> {
    vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY), weekly(3, 4 * DAY)]
}

/// A pool of `accounts` on `a`, with the default settings.
fn on_a(accounts: Vec<Saving>) -> Pool {
    pool_on(Settings::default(), auto(1), build_all(accounts))
}

/// A pool of `accounts` on `a` that started half a minute before `NOW`, so
/// that the ramp its start began no longer limits how many requests are out
/// on `a` at `NOW`.
fn settled(accounts: Vec<Saving>) -> Pool {
    let restored = [
        tug_domain::Restored::new(auto(1)),
        tug_domain::Restored::default(),
    ];
    let start = NOW - 30 * SECOND;
    Pool::new(Settings::default(), build_all(accounts), restored, start)
        .unwrap()
        .0
}

/// `N` requests for `request` that are out on account `number` at
/// `now`, each with its own attempt.
fn out<const N: usize>(pool: &mut Pool, request: &Request, number: u64, now: Time) -> [Sent; N] {
    std::array::from_fn(|_| {
        sent(
            pool,
            request,
            &mut Attempt::new(&Settings::default()),
            number,
            now,
        )
    })
}

/// The reply `head` to the request that went out with `sent`.
fn reply(sent: Sent, head: Head) -> Outcome {
    Outcome::Head { sent, head }
}

/// A 200 for the request that went out with `sent`, at `now`, relayed: the
/// receipt its completion reports.
fn relayed(pool: &mut Pool, request: &Request, sent: Sent, now: Time) -> Receipt {
    let head = ok(Readings::default());
    let mut attempt = Attempt::new(&Settings::default());
    let next = learned(pool, request, &mut attempt, reply(sent, head), now).0;
    let Next::Relay(receipt) = next else {
        panic!("a 200 was not relayed: {next:?}");
    };
    receipt
}

/// Where `decide` sends `request` at `now`, by number, and how.
fn choose(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    now: Time,
) -> Option<(u64, How)> {
    served(&decide(pool, request, attempt, now).0)
}

/// What `learn` makes of `outcome` at `now`.
fn learned(
    pool: &mut Pool,
    request: &Request,
    attempt: &mut Attempt,
    outcome: Outcome,
    now: Time,
) -> (Next, Changes) {
    learn(pool, request, attempt, outcome, now)
}

/// A 429 marked `x-should-retry: false` that refused no window, as the
/// providers crate classifies one.
fn no_retry() -> Head {
    Head::RateLimited(RateLimit::NotRetryable)
}

/// A 429 with no `retry-after` and no rate-limit header.
fn bare() -> Head {
    Head::RateLimited(RateLimit::Bare {
        message: Text::new("Upstream refused this model."),
    })
}

/// A reply with `status` that states nothing.
fn status(status: u16) -> Head {
    Head::Answered {
        status,
        readings: Readings::default(),
    }
}

/// A 403 that `denial` explains.
fn forbidden(denial: Denial) -> Head {
    Head::Forbidden {
        readings: Readings::default(),
        denial,
    }
}

/// A 403 that denies the organization's sign-ins.
fn entitlement() -> Head {
    forbidden(Denial::Entitlement {
        detail: Text::new("OAuth authentication is currently not allowed for this organization."),
    })
}

/// A refusal of the account with `code`.
fn refusal(code: RefusalCode) -> AccountRefusal {
    let message = Text::new("Your account is on hold. See https://claude.ai/restricted").unwrap();
    let link = Link::new("https://claude.ai/restricted").ok();
    // Only a verification hold names where to verify.
    let verify = (code == RefusalCode::VerificationRequired)
        .then(|| Link::new("https://claude.ai/settings/verify").unwrap());
    AccountRefusal::new(code, message, link, verify)
}

/// "Usage credits are required" for `model`'s family, for `reason`.
fn credits(model: Option<Family>, reason: CreditsReason) -> Head {
    Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: model.map(crate::support::model),
            reason,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    }
}

/// The error a refusal with `code` puts its account in, as rule E builds it.
fn refused(code: RefusalCode, since: Time) -> Health {
    let refusal = refusal(code);
    Health::Error(ErrorReason::new(
        ErrorCode::Refused(code),
        refusal.message().clone(),
        since,
        refusal.link().cloned(),
    ))
}

/// The six codes that refuse an account.
const REFUSALS: [RefusalCode; 6] = [
    RefusalCode::VerificationRequired,
    RefusalCode::AccountOnHold,
    RefusalCode::OrganizationOnHold,
    RefusalCode::OrganizationDisabled,
    RefusalCode::RestrictedRegimeEndpoint,
    RefusalCode::IpNotInAllowedRange,
];

/// ("an Anthropic response stamps only the shared windows it stated"): each
/// window takes its reading with the time it was stated and its reset when one
/// is stated. Nothing stated, a reset with no reading and a Fable reading leave
/// the shared readings and their stamps alone, and a reply that changes nothing
/// writes no record.
#[test]
fn readings_are_stored_as_stated() {
    let mut pool = pool(build_all(vec![account(1)]));
    let opus = request(Family::Opus, None);
    let five_hour_reset = NOW + 3 * HOUR;
    let stated = |used: Option<f64>, resets_at| Stated {
        used: used.map(crate::support::used),
        resets_at,
        rejected: None,
    };
    let first = Readings {
        five_hour: allowed(0.2, five_hour_reset),
        weekly: stated(Some(0.4), None),
        names_five_hour: true,
        ..Readings::default()
    };
    let stamped = |share, at| Some(Seen::new(used(share), at));
    let windows = |pool: &Pool| {
        let quota = get(pool, 1).quota();
        (*quota.five_hour(), *quota.weekly(), *quota.fable())
    };
    let (next, changes) = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(first),
        NOW,
    );
    let written = Record::Quota {
        account: id(1),
        quota: get(&pool, 1).quota().clone(),
    };
    let five_hour = Window::new(stamped(0.2, NOW), Some(five_hour_reset));
    let weekly = Window::new(stamped(0.4, NOW), None);
    let expected = (five_hour, weekly, Window::default());
    assert_eq!(
        (relays(&next), changes.records, windows(&pool)),
        (true, vec![written], expected)
    );

    let later = NOW + MINUTE;
    let weekly_reset = NOW + DAY;
    let replies = [
        Readings::default(),
        Readings {
            weekly: stated(None, Some(weekly_reset)),
            ..Readings::default()
        },
        Readings {
            fable: stated(Some(0.9), None),
            ..Readings::default()
        },
    ]
    .map(|readings| {
        hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            ok(readings),
            later,
        )
    });
    let weekly = Window::new(stamped(0.4, NOW), Some(weekly_reset));
    let fable = Window::new(stamped(0.9, later), None);
    let nothing = (true, Changes::default());
    let first = (relays(&replies[0].0), replies[0].1.clone());
    assert_eq!(
        (&first, windows(&pool)),
        (&nothing, (five_hour, weekly, fable))
    );

    // "A real 0% is an observation", and the window it did not state keeps
    // its old time.
    let zero = Readings {
        weekly: stated(Some(0.0), None),
        ..Readings::default()
    };
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(zero),
        later + MINUTE,
    );
    let quota = get(&pool, 1).quota().clone();
    // U2: a 5-hour window with no weekly one says the plan meters no shared
    // weekly window.
    let five_hour_only = Readings {
        five_hour: allowed(0.3, five_hour_reset),
        names_five_hour: true,
        ..Readings::default()
    };
    let at = later + 2 * MINUTE;
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(five_hour_only),
        at,
    );
    let readings = (
        quota.weekly().reading(),
        quota.five_hour().reading(),
        quota.weekly_stated(),
        get(&pool, 1).quota().weekly_stated(),
    );
    let expected = (
        stamped(0.0, later + MINUTE),
        stamped(0.2, NOW),
        Some(true),
        Some(false),
    );
    assert_eq!(readings, expected);
}

/// Rule U6 in its three forms. A Fable-cap reply says `rejected` overall while
/// the shared statuses say allowed: the rejection is the family's, so Fable is
/// barred by its own reading and Haiku still routes here. A rejection a shared
/// status confirms parks the account, and so does a bare one with no status per
/// window.
#[test]
fn a_fable_only_rejection_does_not_bar_the_account() {
    let reset = NOW + 3 * DAY;
    let fable_cap = Readings {
        five_hour: allowed(0.01, reset),
        weekly: allowed(0.52, reset),
        fable: rejected(1.01, reset),
        verdict: Some(Verdict::Rejected),
        names_five_hour: true,
        ..Readings::default()
    };
    let confirmed = Readings {
        five_hour: rejected(0.90, reset),
        ..fable_cap.clone()
    };
    let bare = Readings {
        verdict: Some(Verdict::Rejected),
        ..Readings::default()
    };
    let (fable, haiku) = (model(Family::Fable), model(Family::Haiku));
    let found = [fable_cap, confirmed, bare].map(|readings| {
        let saved = account(1)
            .reading(Bucket::FiveHour, 0.1, NOW)
            .reading(Bucket::Weekly, 0.2, NOW)
            .resets(Bucket::Weekly, reset);
        let mut pool = pool(build_all(vec![saved]));
        let opus = request(Family::Opus, None);
        let _ = hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            ok(readings),
            NOW,
        );
        let verdict = get(&pool, 1).quota().verdict().map(|seen| seen.value());
        let reasons = (
            why(&pool, 1, Some(&fable), None, NOW),
            why(&pool, 1, Some(&haiku), None, NOW),
        );
        (verdict, reasons)
    });
    let upstream = Some(Reason::UpstreamRejected);
    let expected = [
        (Some(Verdict::Allowed), (Some(Reason::Quota), None)),
        (Some(Verdict::Rejected), (Some(Reason::Quota), upstream)),
        (Some(Verdict::Rejected), (upstream, upstream)),
    ];
    assert_eq!(found, expected);
}

/// Rule U3. Only a served reply that states the weekly window and names the
/// 5-hour one in no header says the plan meters no 5-hour window, and it leaves
/// the old reading to its reset. A partial header set, a reply with no weekly
/// reading and a refusal of any kind leave the fact as it was. A 5-hour reading
/// on any reply, a refusal included, says the window is there.
#[test]
fn the_five_hour_window_is_marked_absent_only_by_a_served_reply_that_names_it_nowhere() {
    let week = NOW + 3 * DAY;
    let weekly_only = Readings {
        weekly: allowed(0.4, week),
        verdict: Some(Verdict::Allowed),
        ..Readings::default()
    };
    let opus = request(Family::Opus, None);

    // A stale session reading stays, and still gates until its reset.
    let saved = account(1)
        .reading(Bucket::FiveHour, 0.99, NOW - MINUTE)
        .resets(Bucket::FiveHour, NOW + HOUR)
        .five_hour_stated(Some(true));
    let mut stale = pool(build_all(vec![saved]));
    let _ = hear(
        &mut stale,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(weekly_only.clone()),
        NOW,
    );
    let quota = get(&stale, 1).quota();
    let gating = (
        quota.five_hour_stated(),
        quota.five_hour().reading().is_some(),
        why(&stale, 1, None, None, NOW),
    );
    assert_eq!(gating, (Some(false), true, Some(Reason::Quota)));

    // Each case: the fact before, the replies, and the fact after.
    let mut cases: Vec<(Option<bool>, Vec<Head>, Option<bool>)> = vec![
        (None, vec![ok(weekly_only.clone())], Some(false)),
        (
            None,
            vec![ok(weekly_only.clone()), ok(headroom(0.4, week))],
            Some(true),
        ),
    ];
    // Each names the 5-hour window without a reading: no evidence it is gone.
    let status_only = Stated {
        rejected: Some(false),
        ..Stated::default()
    };
    let reset_only = Stated {
        resets_at: Some(NOW + HOUR),
        ..Stated::default()
    };
    for five_hour in [status_only, reset_only, Stated::default()] {
        let partial = Readings {
            five_hour,
            names_five_hour: true,
            ..weekly_only.clone()
        };
        cases.push((None, vec![ok(partial)], None));
    }
    // No shared weekly reading: the fact stays, whatever it was.
    let no_weekly = [
        Readings::default(),
        Readings {
            fable: allowed(0.5, NOW + DAY),
            ..Readings::default()
        },
        Readings {
            weekly: Stated {
                resets_at: Some(NOW + DAY),
                ..Stated::default()
            },
            ..Readings::default()
        },
        Readings {
            verdict: Some(Verdict::Allowed),
            ..Readings::default()
        },
    ];
    for (readings, start) in no_weekly.into_iter().flat_map(|readings| {
        [None, Some(true), Some(false)].map(move |start| (readings.clone(), start))
    }) {
        cases.push((start, vec![ok(readings)], start));
    }
    // A refusal is no evidence about the plan's shape, but a 5-hour reading
    // on one still says the window is there.
    let rejection = Readings {
        weekly: rejected(1.0, week),
        verdict: Some(Verdict::Rejected),
        ..Readings::default()
    };
    let refusals = [
        limited(rejection.clone(), Some(60)),
        ok(Readings {
            verdict: Some(Verdict::Rejected),
            ..weekly_only.clone()
        }),
        ok(Readings {
            weekly: rejected(0.4, week),
            ..weekly_only.clone()
        }),
        limited(weekly_only.clone(), Some(1)),
        Head::Answered {
            status: 529,
            readings: weekly_only,
        },
    ];
    for (head, start) in refusals
        .iter()
        .flat_map(|head| [None, Some(true)].map(|start| (head.clone(), start)))
    {
        cases.push((start, vec![head], start));
    }
    let metered = Readings {
        five_hour: Stated {
            used: Some(used(0.3)),
            ..Stated::default()
        },
        names_five_hour: true,
        ..rejection.clone()
    };
    cases.push((Some(false), vec![limited(metered, Some(60))], Some(true)));

    let wrong: Vec<_> = cases
        .into_iter()
        .filter(|(start, heads, after)| {
            let saved = account(1).five_hour_stated(*start);
            let mut pool = pool(build_all(vec![saved, account(2)]));
            for head in heads {
                let _ = hear(
                    &mut pool,
                    &opus,
                    &mut Attempt::new(&Settings::default()),
                    1,
                    head.clone(),
                    NOW,
                );
            }
            get(&pool, 1).quota().five_hour_stated() != *after
        })
        .collect();
    assert!(wrong.is_empty(), "judged wrongly: {wrong:?}");

    let mut refused = pool(build_all(vec![account(1), account(2)]));
    let head = limited(rejection, Some(60));
    let _ = hear(
        &mut refused,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        head,
        NOW,
    );
    let landed = get(&refused, 1).quota().weekly().reading();
    let landed = landed.map(|seen| seen.value());
    assert_eq!(landed, Some(used(1.0)), "the weekly reading still lands");
}

/// Rule U5, with and section 4.10: an account picked while its weekly reset was
/// unknown re-ranks the pool once, on the first reply that states the reset,
/// and once the re-rank is spent a later reset arms nothing again. The re-rank
/// is read only on the current account, so a pool on `a` with the same accounts
/// shows it: `b`'s reset is unknown and ranks first, so a re-rank moves to `b`.
#[test]
fn the_first_weekly_reset_arms_one_rerank() {
    let mut pool = pool(build_all(vec![account(1), account(2)]));
    let opus = request(Family::Opus, None);
    let reranks = |pool: &Pool| {
        let mut on_a = pool_on(Settings::default(), auto(1), pool.accounts().to_vec());
        let fresh = &mut Attempt::new(&Settings::default());
        choose(&mut on_a, &opus, fresh, NOW + SECOND) == Some((2, How::Moved))
    };
    assert_eq!(current(&pool), auto(1));
    let no_reset = Readings {
        weekly: Stated {
            used: Some(used(0.2)),
            ..Stated::default()
        },
        ..Readings::default()
    };
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(no_reset),
        NOW,
    );
    assert!(!reranks(&pool));
    let reset = headroom(0.2, NOW + 2 * DAY);
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(reset.clone()),
        NOW,
    );
    assert!(reranks(&pool));

    // The next walk spends it and moves to `b`, whose reset is unknown.
    let moved = choose(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        NOW + SECOND,
    );
    assert_eq!((moved, reranks(&pool)), (Some((2, How::Moved)), false));
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        ok(reset),
        NOW + SECOND,
    );
    assert!(!reranks(&pool));
}

/// Section 4.4, with ("a quota-rejection 429 rotates to the next account") and
/// ("a quota-rejection 429 still rotates as before"). The refused 5-hour window
/// rests `a` for its `retry-after`, the request is sent again, and the pool
/// moves to `c`.
#[test]
fn a_quota_refusal_rests_the_account_and_resends() {
    let mut pool = on_a(trio());
    let opus = request(Family::Opus, None);
    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );
    let (next, changes) = hear(
        &mut pool,
        &opus,
        &mut attempt,
        1,
        five_hour_refused(Some(60)),
        NOW,
    );
    let a = get(&pool, 1);
    let until = NOW + MINUTE;
    assert_eq!(next, AGAIN);
    assert_eq!(*a.health(), Health::Resting { until, since: NOW });
    assert_eq!(a.quota().verdict(), Some(Seen::new(Verdict::Rejected, NOW)));
    let expected = Changes {
        records: vec![
            Record::Quota {
                account: id(1),
                quota: a.quota().clone(),
            },
            rests(a),
        ],
        events: vec![Event::Resting {
            account: id(1),
            until,
        }],
        unblocked: Unblocked::default(),
    };
    assert_eq!(changes, expected);

    let later = NOW + 10 * MILLISECOND;
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, later);
    let tried = PassedOver {
        account: id(1),
        why: Why::Tried(TriedWhy::Quota),
    };
    assert_eq!(served(&decision), Some((3, How::Moved)));
    assert_eq!(
        (decision.passed_over.first(), current(&pool)),
        (Some(&tried), auto(3))
    );
    let (next, _) = hear(
        &mut pool,
        &opus,
        &mut attempt,
        3,
        ok(headroom(0.2, NOW + 4 * DAY)),
        later,
    );
    assert!(relays(&next), "{next:?}");
}

/// ("negative Retry-After is clamped and still terminates"): a rest is
/// `retry-after` cut to 1 to 3600 seconds, and 60 seconds when there is none.
#[test]
fn the_rest_is_clamped_and_a_missing_retry_after_is_sixty() {
    let cases = [
        (Some(-5), SECOND),
        (Some(0), SECOND),
        (Some(1), SECOND),
        (Some(9999), HOUR),
        (Some(3600), HOUR),
        (None, MINUTE),
        (Some(120), 2 * MINUTE),
    ];
    for (retry_after, rest) in cases {
        let mut pool = on_a(trio());
        let head = five_hour_refused(retry_after);
        let _ = hear(
            &mut pool,
            &request(Family::Opus, None),
            &mut Attempt::new(&Settings::default()),
            1,
            head,
            NOW,
        );
        let resting = Health::Resting {
            until: NOW + rest,
            since: NOW,
        };
        assert_eq!(
            *get(&pool, 1).health(),
            resting,
            "retry-after {retry_after:?}"
        );
    }
}

/// And run 2's second part: a 429 that refuses Fable's window alone sets no
/// rest, stores the shared verdict as allowed, and moves this Fable request off
/// the account. Fable stays barred by its own reading, and the next Opus
/// request is served by the account.
#[test]
fn a_fable_refusal_sets_no_rest() {
    let mut pool = on_a(vec![weekly(1, 2 * DAY)]);
    let fable = request(Family::Fable, None);
    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        choose(&mut pool, &fable, &mut attempt, NOW),
        Some((1, How::Current))
    );
    let refusal = Readings {
        fable: rejected(1.01, NOW + 3 * DAY),
        verdict: Some(Verdict::Rejected),
        ..headroom(0.2, NOW + 2 * DAY)
    };
    let (next, changes) = hear(
        &mut pool,
        &fable,
        &mut attempt,
        1,
        limited(refusal, Some(60)),
        NOW,
    );
    let a = get(&pool, 1);
    assert_eq!((next, a.health()), (AGAIN, &Health::Ok));
    assert_eq!(
        a.quota().verdict().map(|seen| seen.value()),
        Some(Verdict::Allowed)
    );
    assert!(changes.events.is_empty(), "no rest: {changes:?}");
    assert_eq!(choose(&mut pool, &fable, &mut attempt, NOW), None);

    let opus = request(Family::Opus, None);
    let later = NOW + SECOND;
    assert_eq!(
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            later
        ),
        Some((1, How::Current))
    );
    assert_eq!(
        why(&pool, 1, Some(&model(Family::Fable)), None, later),
        Some(Reason::Quota)
    );
}

/// "an explicit no-retry 429 relays untouched and does not pause unrelated
/// traffic", "explicit no-retry takes precedence over retry-after", and "a
/// quota rejection still switches accounts when it says x-should-retry: false".
/// The providers crate gives a 429 that refused a window as a limit whatever
/// `x-should-retry` says, so the last case reaches `learn` as one.
#[test]
fn a_429_marked_not_retryable_is_relayed_and_teaches_nothing() {
    let mut pool = on_a(trio());
    let before = pool.clone();
    let opus = request(Family::Opus, None);
    let mut attempt = Attempt::new(&Settings::default());
    let relayed = hear(&mut pool, &opus, &mut attempt, 1, no_retry(), NOW);
    assert_eq!((relays(&relayed.0), relayed.1), (true, Changes::default()));
    assert_eq!(pool, before, "no reading, no pause, no rest");
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );

    let mut pool = on_a(trio());
    let mut attempt = Attempt::new(&Settings::default());
    let spent = limited(five_hour_spent(), Some(60));
    let (next, _) = hear(&mut pool, &opus, &mut attempt, 1, spent, NOW);
    let resting = matches!(get(&pool, 1).health(), Health::Resting { .. });
    assert_eq!((next, resting), (AGAIN, true));
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((3, How::Moved))
    );
}

/// "pauseAccount pauses without throttling", "pauseAccount extends an existing
/// pause, never shortens it" and "pauseAccount arms the ramp at pause-end so
/// held requests release staggered". The pause is the `retry-after`, at most a
/// minute, and the account stays available throughout.
#[test]
fn a_per_minute_limit_pauses_and_never_rests() {
    // Three more requests are out on `a` when the first 429 comes back.
    let mut pool = settled(vec![weekly(1, 2 * DAY)]);
    let opus = request(Family::Opus, None);
    let [second, third, fourth] = out(&mut pool, &opus, 1, NOW);
    let pace = |pool: &Pool| {
        let a = get(pool, 1);
        (a.pace().paused_until(), a.pace().ramp_from())
    };
    let (next, changes) = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        per_minute(30),
        NOW,
    );
    let until = NOW + 30 * SECOND;
    let paused = Event::Paused {
        account: id(1),
        until,
    };
    assert_eq!(
        next,
        Next::Choose {
            after: Some(30 * SECOND)
        }
    );
    assert_eq!(changes.events, vec![paused]);
    assert_eq!(pace(&pool), (Some(until), Some(until)));
    assert_eq!(
        (get(&pool, 1).health(), why(&pool, 1, None, None, NOW)),
        (&Health::Ok, None)
    );

    // Shorter: kept, and nothing to report. Longer: extended. Over a minute:
    // a minute.
    let later = NOW + SECOND;
    let mut fresh = Attempt::new(&Settings::default());
    let (_, changes) = learned(
        &mut pool,
        &opus,
        &mut fresh,
        reply(second, per_minute(5)),
        later,
    );
    assert_eq!(
        (pace(&pool), changes.events),
        ((Some(until), Some(until)), Vec::new())
    );
    let mut fresh = Attempt::new(&Settings::default());
    let _ = learned(
        &mut pool,
        &opus,
        &mut fresh,
        reply(third, per_minute(50)),
        later,
    );
    let extended = later + 50 * SECOND;
    assert_eq!(pace(&pool), (Some(extended), Some(extended)));
    let mut fresh = Attempt::new(&Settings::default());
    let longest = reply(fourth, per_minute(120));
    let _ = learned(&mut pool, &opus, &mut fresh, longest, later + 2 * SECOND);
    let capped = later + 62 * SECOND;
    assert_eq!(pace(&pool), (Some(capped), Some(capped)));
    let last = later + 2 * SECOND;
    assert_eq!(
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            last
        ),
        Some((1, How::Current))
    );

    // With the ramp off the pause arms no ramp.
    let off =
        tug_domain::Ramp::new(false, 1.0, 1.0, Duration::from_millis(250), 30 * SECOND).unwrap();
    let settings = Settings::default().with_ramp(off);
    let mut pool = pool_on(settings, auto(1), build_all(vec![weekly(1, 2 * DAY)]));
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        per_minute(30),
        NOW,
    );
    assert_eq!(pace(&pool), (Some(until), None));
}

/// Section 4.5, with ("a rate-limit hop serves the request from the sibling and
/// leaves the cursor where it was") and ("a rate-limit 429 fails over once to
/// an idle sibling"), and run 3's first part.
#[test]
fn a_per_minute_limit_detours_once_and_leaves_the_pool_alone() {
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let opus = request(Family::Opus, None);
    let key = CursorKey::of(Some(&model(Family::Opus)), None);
    let memory = |pool: &Pool| pool.standing(tug_domain::Provider::Anthropic).served(key);
    let mut attempt = Attempt::new(&Settings::default());
    let first = choose(&mut pool, &opus, &mut attempt, NOW);
    assert_eq!(
        (first, memory(&pool)),
        (Some((1, How::Current)), Some(id(1)))
    );

    let (next, changes) = hear(&mut pool, &opus, &mut attempt, 1, per_minute(1), NOW);
    let until = NOW + SECOND;
    let pace = *get(&pool, 1).pace();
    let paused = Event::Paused {
        account: id(1),
        until,
    };
    let found = (next, changes.events, pace.paused_until(), pace.ramp_from());
    assert_eq!(found, (AGAIN, vec![paused], Some(until), Some(until)));

    let (decision, changes) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = PassedOver {
        account: id(1),
        why: Why::Tried(TriedWhy::RateLimited),
    };
    let detour = (served(&decision), decision.passed_over, changes);
    let expected = (Some((2, How::Detour)), vec![tried], Changes::default());
    assert_eq!(detour, expected);
    let reply = ok(headroom(0.2, NOW + 6 * DAY));
    let found = (
        current(&pool),
        memory(&pool),
        relays(&hear(&mut pool, &opus, &mut attempt, 2, reply, NOW).0),
        // "A pause is not a reason": the next request goes to `a`.
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            NOW,
        ),
    );
    let expected = (auto(1), Some(id(1)), true, Some((1, How::Current)));
    assert_eq!(found, expected);
}

/// ("a rate-limit hop never lands on an account the request already tried", "a
/// 5xx hop never lands on an account the request already tried") and ("a 5xx
/// hop picked again never lands on an account inside its 429 pause"). The best
/// detour is refused while it is paused, even with another account free: the
/// rule takes `pickAlternate`'s answer or nothing.
#[test]
fn a_detour_never_lands_on_a_paused_or_tried_account() {
    let fleet = || vec![weekly(1, 2 * DAY), weekly(2, 4 * DAY), weekly(3, 6 * DAY)];
    let opus = request(Family::Opus, None);

    // A 5xx on `a` detours to `b`, and a per-minute 429 on `b` detours on,
    // past `a`, which this request tried, to `c`.
    let mut pool = on_a(fleet());
    let mut attempt = Attempt::new(&Settings::default());
    let _ = choose(&mut pool, &opus, &mut attempt, NOW);
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, status(529), NOW).0,
        AGAIN
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((2, How::Detour))
    );
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 2, per_minute(30), NOW).0,
        AGAIN
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((3, How::Detour))
    );

    // One request leaves `a` and `b` paused while another is out on `a`. A
    // 5xx on `a` for that one does not detour: `b` ranks first and is paused.
    let mut pool = settled(fleet());
    let mut first = Attempt::new(&Settings::default());
    let mut next = Attempt::new(&Settings::default());
    let _ = choose(&mut pool, &opus, &mut first, NOW);
    let _ = choose(&mut pool, &opus, &mut next, NOW);
    let other = sent(&mut pool, &opus, &mut next, 1, NOW);
    let _ = hear(&mut pool, &opus, &mut first, 1, per_minute(30), NOW);
    assert_eq!(
        choose(&mut pool, &opus, &mut first, NOW),
        Some((2, How::Detour))
    );
    let waits = hear(&mut pool, &opus, &mut first, 2, per_minute(30), NOW).0;
    assert_eq!(
        waits,
        Next::Choose {
            after: Some(30 * SECOND)
        }
    );
    let later = NOW + SECOND;
    let failed = reply(other, status(529));
    assert!(relays(
        &learned(&mut pool, &opus, &mut next, failed, later).0
    ));
    // A pause is not a reason: a new request still goes to `a`.
    assert_eq!(
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            later
        ),
        Some((1, How::Current))
    );
}

/// ("a rate-limit 429 rotates at most once, never into a carousel", "long
/// upstream Retry-After is surfaced without sleeping in client request") and
/// run 3's second part. A limit inside a minute is waited out on the account; a
/// longer one goes to the client after the one detour, with its `retry-after`
/// cut to 300; and out of resends it goes to the client too.
#[test]
fn a_second_limit_waits_when_short_and_answers_when_long() {
    let opus = request(Family::Opus, None);
    let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let short = hear(&mut alone, &opus, &mut attempt, 1, per_minute(5), NOW).0;
    assert_eq!(
        short,
        Next::Choose {
            after: Some(5 * SECOND)
        }
    );
    let out = hear(
        &mut alone,
        &opus,
        &mut attempt,
        1,
        per_minute(5),
        NOW + 5 * SECOND,
    )
    .0;
    assert_eq!(out, Next::Answer(Reply::RateLimited { retry_after: 5 }));
    let edge = [60, 61].map(|seconds| {
        let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
        hear(
            &mut alone,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            per_minute(seconds),
            NOW,
        )
        .0
    });
    let waited = Next::Choose {
        after: Some(MINUTE),
    };
    let answered = Next::Answer(Reply::RateLimited { retry_after: 61 });
    assert_eq!(
        edge,
        [waited, answered],
        "a minute is waited out, and no more"
    );

    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let mut calls = vec![choose(&mut pool, &opus, &mut attempt, NOW)];
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, per_minute(300), NOW).0,
        AGAIN
    );
    calls.push(choose(&mut pool, &opus, &mut attempt, NOW));
    let long = hear(&mut pool, &opus, &mut attempt, 2, per_minute(9999), NOW).0;
    assert_eq!(calls, [Some((1, How::Current)), Some((2, How::Detour))]);
    assert_eq!(long, Next::Answer(Reply::RateLimited { retry_after: 300 }));
    let limit = NOW + MINUTE;
    let paused = [1, 2].map(|number| get(&pool, number).pace().paused_until());
    assert_eq!(
        paused,
        [Some(limit), Some(limit)],
        "each pause is cut to a minute"
    );
}

/// "a headerless 429 that survives the hop is retried exactly once, then goes
/// back to the client", "with no sibling, a headerless 429 gets one short retry
/// and then reaches the client", and "a request that reaches both retry sites
/// still waits only once". It pauses nothing, and its answer carries no
/// `retry-after`.
#[test]
fn a_bare_429_detours_retries_once_and_then_answers() {
    let opus = request(Family::Opus, None);
    let answer = || {
        Next::Answer(Reply::BareRateLimit {
            message: Text::new("Upstream refused this model."),
        })
    };
    let retry = || Next::Choose {
        after: Some(2 * SECOND),
    };
    let later = NOW + 2 * SECOND;

    // Detour, then once more on the account the detour reached.
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let steps = (
        choose(&mut pool, &opus, &mut attempt, NOW),
        hear(&mut pool, &opus, &mut attempt, 1, bare(), NOW).0,
        choose(&mut pool, &opus, &mut attempt, NOW),
        hear(&mut pool, &opus, &mut attempt, 2, bare(), NOW).0,
        choose(&mut pool, &opus, &mut attempt, later),
        hear(&mut pool, &opus, &mut attempt, 2, bare(), later).0,
    );
    let expected = (
        Some((1, How::Current)),
        AGAIN,
        Some((2, How::Detour)),
        retry(),
        Some((2, How::SameAccount)),
        answer(),
    );
    assert_eq!(steps, expected);
    let paused = [1, 2].map(|number| get(&pool, number).pace().paused_until());
    assert_eq!((paused, current(&pool)), ([None, None], auto(1)));

    // No sibling: one retry by choosing again, then the client.
    let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let steps = (
        hear(&mut alone, &opus, &mut attempt, 1, bare(), NOW).0,
        choose(&mut alone, &opus, &mut attempt, later),
        hear(&mut alone, &opus, &mut attempt, 1, bare(), later).0,
    );
    assert_eq!(steps, (retry(), Some((1, How::Current)), answer()));

    // `b` is paused at first, so the retry is spent on `a`; the detour that
    // follows does not earn a second wait.
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        2,
        per_minute(1),
        NOW,
    );
    let mut attempt = Attempt::new(&Settings::default());
    let steps = (
        hear(&mut pool, &opus, &mut attempt, 1, bare(), NOW).0,
        choose(&mut pool, &opus, &mut attempt, later),
        hear(&mut pool, &opus, &mut attempt, 1, bare(), later).0,
        choose(&mut pool, &opus, &mut attempt, later),
        hear(&mut pool, &opus, &mut attempt, 2, bare(), later).0,
    );
    let expected = (
        retry(),
        Some((1, How::Current)),
        AGAIN,
        Some((2, How::Detour)),
        answer(),
    );
    assert_eq!(steps, expected);
}

/// ("an upstream 529 fails over instead of reaching the client", "a
/// provider-wide 529 stops after one hop and reaches the client") and ("a 5xx
/// hop leaves the cursor where it was"). The 5xx detour has a flag of its own,
/// so one request can take it and the per-minute detour.
#[test]
fn a_5xx_detours_once_and_is_then_relayed() {
    let opus = request(Family::Opus, None);
    let mut pool = on_a(trio());
    let mut attempt = Attempt::new(&Settings::default());
    let _ = choose(&mut pool, &opus, &mut attempt, NOW);
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, status(529), NOW).0,
        AGAIN
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((3, How::Detour))
    );
    assert!(relays(
        &hear(&mut pool, &opus, &mut attempt, 3, status(503), NOW).0
    ));
    assert_eq!(current(&pool), auto(1));

    let mut pool = on_a(trio());
    let mut attempt = Attempt::new(&Settings::default());
    let _ = hear(&mut pool, &opus, &mut attempt, 1, status(529), NOW);
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((3, How::Detour))
    );
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 3, per_minute(30), NOW).0,
        AGAIN
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((2, How::Detour))
    );

    // Under 500 is relayed as it came: a 404 for a thread held elsewhere, an
    // ordinary 400.
    for code in [400, 404, 499] {
        let mut pool = on_a(trio());
        assert!(relays(
            &hear(
                &mut pool,
                &opus,
                &mut Attempt::new(&Settings::default()),
                1,
                status(code),
                NOW
            )
            .0
        ));
    }
}

/// "a refusal reported inside a 200 stream hops once to a sibling", "a refusal
/// every account shares is relayed after exactly one hop", and with no sibling
/// the head that was read is relayed.
#[test]
fn a_failed_stream_head_detours_once() {
    let opus = request(Family::Opus, None);
    let failed = || Head::StreamFailed {
        readings: Readings::default(),
    };
    let mut pool = on_a(trio());
    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, failed(), NOW).0,
        AGAIN
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((3, How::Detour))
    );
    assert!(relays(
        &hear(&mut pool, &opus, &mut attempt, 3, failed(), NOW).0
    ));
    assert_eq!(current(&pool), auto(1));

    let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
    assert!(relays(
        &hear(
            &mut alone,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            failed(),
            NOW
        )
        .0
    ));
}

/// "401 forces a token refresh and retries the same account", "a 401 that
/// survives the forced refresh is the last send to that account in the
/// request", and "persistent 401 terminates instead of looping" with the
/// account still in rotation.
#[test]
fn a_401_renews_once_then_skips_the_account() {
    let opus = request(Family::Opus, None);
    let unauthorized = || Head::Unauthorized {
        readings: Readings::default(),
        renewable: true,
    };
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let renew = Next::Renew { account: id(1) };
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, unauthorized(), NOW).0,
        renew
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, unauthorized(), NOW).0,
        AGAIN
    );
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = Why::Tried(TriedWhy::Refused(RefusedHow::Status401));
    assert_eq!(served(&decision), Some((2, How::Moved)));
    assert_eq!(
        decision.passed_over,
        vec![PassedOver {
            account: id(1),
            why: tried
        }]
    );
    assert_eq!(
        (get(&pool, 1).health(), why(&pool, 1, None, None, NOW)),
        (&Health::Ok, None)
    );

    // One account: one renewal, then the pool's answer.
    let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        hear(&mut alone, &opus, &mut attempt, 1, unauthorized(), NOW).0,
        renew
    );
    assert_eq!(
        hear(&mut alone, &opus, &mut attempt, 1, unauthorized(), NOW).0,
        AGAIN
    );
    assert_eq!(choose(&mut alone, &opus, &mut attempt, NOW), None);
}

/// ("401 forces a token refresh and retries the same account": "if the refresh
/// is itself rejected... the retry's status check rotates to another account")
/// and: a 401 whose forced renewal is refused costs one resend, the 401's,
/// where the forced refresh puts the account in error and the next selection
/// skips it at no cost. Two dead logins before a healthy account leave the
/// request served on the third, and two dead logins alone get the pool's 429,
/// which names both.
#[test]
fn a_renewal_a_401_forced_costs_no_second_resend() {
    let opus = request(Family::Opus, None);
    let unauthorized = || Head::Unauthorized {
        readings: Readings::default(),
        renewable: true,
    };
    let refused = || NotRenewed::GrantRefused {
        detail: Text::new("invalid_grant").unwrap(),
    };
    // Each dead login answers 401, and its forced renewal is refused.
    let run = |accounts: Vec<Saving>| {
        let mut pool = on_a(accounts);
        let mut attempt = Attempt::new(&Settings::default());
        let mut steps = Vec::new();
        for _ in 0..12 {
            let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
            let Some((number, _)) = served(&decision) else {
                return (steps, decision.answer, pool);
            };
            if number == 3 {
                let (next, _) = hear(&mut pool, &opus, &mut attempt, 3, status(200), NOW);
                steps.push((3, relays(&next)));
                return (steps, decision.answer, pool);
            }
            let (next, _) = hear(&mut pool, &opus, &mut attempt, number, unauthorized(), NOW);
            let renew = Next::Renew {
                account: id(number),
            };
            assert_eq!(next, renew);
            let failed = Outcome::NotRenewed {
                account: id(number),
                cause: refused(),
            };
            let (next, _) = learned(&mut pool, &opus, &mut attempt, failed, NOW);
            steps.push((number, next == AGAIN));
        }
        panic!("the request never ended: {steps:?}");
    };
    let dead = |number| weekly(number, 2 * DAY);
    let (steps, _, _) = run(vec![dead(1), dead(2), weekly(3, 4 * DAY)]);
    assert_eq!(steps, [(1, true), (2, true), (3, true)]);

    let (steps, answer, pool) = run(vec![dead(1), dead(2)]);
    assert_eq!(steps, [(1, true), (2, true)]);
    let Answer::Refuse(Reply::Exhausted(exhausted)) = answer else {
        panic!("not the pool's 429: {answer:?}");
    };
    let names: Vec<_> = [1, 2].map(|n| get(&pool, n).name().clone()).to_vec();
    assert_eq!(exhausted.need_login.first, names);
}

/// ("an OAuth account with no refresh token is handled the same way": it fails
/// over and leaves rotation) and: a 401 on a login that cannot be renewed puts
/// the account in error, and keeps an error already there.
#[test]
fn a_401_on_a_login_that_cannot_renew_is_an_error() {
    let opus = request(Family::Opus, None);
    let dead = || Head::Unauthorized {
        readings: Readings::default(),
        renewable: false,
    };
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let (next, changes) = hear(&mut pool, &opus, &mut attempt, 1, dead(), NOW);
    let a = get(&pool, 1);
    let Health::Error(reason) = a.health() else {
        panic!("not in error: {:?}", a.health());
    };
    assert_eq!(
        (next, reason.code(), reason.since()),
        (AGAIN, ErrorCode::CredentialRejected, NOW)
    );
    let errored = Event::Errored {
        account: id(1),
        code: ErrorCode::CredentialRejected,
    };
    assert_eq!(
        changes,
        Changes {
            records: vec![rests(a)],
            events: vec![errored],
            unblocked: Unblocked::default(),
        }
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((2, How::Moved))
    );
    assert_eq!(why(&pool, 1, None, None, NOW), Some(Reason::Error));

    // A login whose renewal was refused while a request was out keeps that
    // error when the request's 401 comes back.
    let renewal = ErrorReason::new(
        ErrorCode::RefreshRejected,
        Text::new("dead").unwrap(),
        NOW,
        None,
    );
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, DAY)]);
    let [late] = out(&mut pool, &opus, 1, NOW);
    let grant = NotRenewed::GrantRefused {
        detail: Text::new("dead").unwrap(),
    };
    let refused = Outcome::NotRenewed {
        account: id(1),
        cause: grant,
    };
    let mut fresh = Attempt::new(&Settings::default());
    let _ = learned(&mut pool, &opus, &mut fresh, refused, NOW);
    let mut fresh = Attempt::new(&Settings::default());
    let (_, changes) = learned(
        &mut pool,
        &opus,
        &mut fresh,
        reply(late, dead()),
        NOW + SECOND,
    );
    assert_eq!(
        (get(&pool, 1).health(), changes),
        (&Health::Error(renewal), Changes::default())
    );
}

/// And the dead-token guard: a refused grant is one piece of news, which the
/// core reports from the refresh and again from each request that waited on it.
/// The first report puts the account in error; each later one, from a request
/// or from outside one, changes nothing, records nothing and sends no event,
/// and the error keeps its first time. A request that reports it still moves on
/// from the account. The same holds for a grant refused with an appeal link.
#[test]
fn a_refused_grant_told_again_changes_nothing() {
    let opus = request(Family::Opus, None);
    let grant = || NotRenewed::GrantRefused {
        detail: Text::new("invalid_grant").unwrap(),
    };
    let appeal = Link::new("https://example.com/appeal").unwrap();
    let held = || NotRenewed::OnHold {
        appeal: appeal.clone(),
    };
    for cause in [grant(), held()] {
        let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
        let first = tug_domain::login_lost(&mut pool, id(1), &cause, NOW);
        assert_eq!(first.events.len(), 1, "{cause:?}: {first:?}");
        let health = get(&pool, 1).health().clone();
        let after = pool.clone();

        let again = tug_domain::login_lost(&mut pool, id(1), &cause, NOW + SECOND);
        assert_eq!(again, Changes::default(), "{cause:?}");
        let mut waited = Attempt::new(&Settings::default());
        let told = Outcome::NotRenewed {
            account: id(1),
            cause: cause.clone(),
        };
        let (next, changes) = learned(&mut pool, &opus, &mut waited, told, NOW + 2 * SECOND);
        assert_eq!((next, changes), (AGAIN, Changes::default()), "{cause:?}");
        assert_eq!(get(&pool, 1).health(), &health, "{cause:?}");
        assert_eq!(pool, after, "{cause:?}");

        let (decision, _) = decide(&mut pool, &opus, &mut waited, NOW + 2 * SECOND);
        assert_eq!(served(&decision), Some((2, How::Moved)), "{cause:?}");
    }
}

/// A login lost outside any request: at start, for an account with no
/// credential on file, or when the refresh task meets a refused grant. It is
/// rule E alone: the account goes into error at once, with the record and the
/// event a request's report would make, and drops a quota rest; nothing is
/// chosen and the current account stays until a request moves it. A grant
/// refused with an appeal link refuses the account itself. A renewal held for
/// now, an account refused already and an account the pool no longer has change
/// nothing.
#[test]
fn a_login_lost_outside_a_request_puts_the_account_in_error() {
    let grant = NotRenewed::GrantRefused {
        detail: Text::new("no credential on file").unwrap(),
    };
    let resting = Health::Resting {
        until: NOW + HOUR,
        since: NOW,
    };
    let mut pool = on_a(vec![weekly(1, 2 * DAY).health(resting), weekly(2, DAY)]);
    let changes = tug_domain::login_lost(&mut pool, id(1), &grant, NOW + SECOND);
    let a = get(&pool, 1);
    let reason = ErrorReason::new(
        ErrorCode::RefreshRejected,
        Text::new("no credential on file").unwrap(),
        NOW + SECOND,
        None,
    );
    assert_eq!(a.health(), &Health::Error(reason));
    let errored = Event::Errored {
        account: id(1),
        code: ErrorCode::RefreshRejected,
    };
    assert_eq!(
        changes,
        Changes {
            records: vec![rests(a)],
            events: vec![errored],
            unblocked: Unblocked::default(),
        }
    );
    assert_eq!(current(&pool), auto(1));
    assert_eq!(why(&pool, 1, None, None, NOW + SECOND), Some(Reason::Error));

    let appeal = Link::new("https://example.com/appeal").unwrap();
    let on_hold = NotRenewed::OnHold {
        appeal: appeal.clone(),
    };
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, DAY)]);
    let _ = tug_domain::login_lost(&mut pool, id(1), &on_hold, NOW);
    let Health::Error(reason) = get(&pool, 1).health() else {
        panic!("not in error: {:?}", get(&pool, 1).health());
    };
    assert_eq!(
        (reason.code(), reason.link()),
        (
            ErrorCode::Refused(RefusalCode::AccountOnHold),
            Some(&appeal)
        )
    );

    let held = NotRenewed::Held {
        until: Some(NOW + MINUTE),
        status: Some(429),
    };
    let refused = account(1).health(crate::support::error());
    for (accounts, cause, number) in [
        (vec![weekly(1, 2 * DAY)], held, 1),
        (vec![refused], grant.clone(), 1),
        (vec![weekly(1, 2 * DAY)], grant, 9),
    ] {
        let mut pool = on_a(accounts);
        let before = pool.clone();
        let changes = tug_domain::login_lost(&mut pool, id(number), &cause, NOW);
        assert_eq!((changes, &pool), (Changes::default(), &before), "{cause:?}");
    }
}

/// ("a 403 fails over to another account", "a generic 403 stays request-local
/// even if its message mentions the entitlement code"): the account is skipped
/// for this request alone.
#[test]
fn a_plain_403_marks_nothing_and_moves_on() {
    let opus = request(Family::Opus, None);
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let (next, changes) = hear(
        &mut pool,
        &opus,
        &mut attempt,
        1,
        forbidden(Denial::Plain),
        NOW,
    );
    assert_eq!((next, changes), (AGAIN, Changes::default()));
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = Why::Tried(TriedWhy::Refused(RefusedHow::Status403));
    assert_eq!(served(&decision), Some((2, How::Moved)));
    assert_eq!(
        decision.passed_over,
        vec![PassedOver {
            account: id(1),
            why: tried
        }]
    );
    let a = get(&pool, 1);
    assert_eq!(
        (a.health(), a.entitlement(), why(&pool, 1, None, None, NOW)),
        (&Health::Ok, None, None)
    );
}

/// "consecutive entitlement denials lengthen the cooldown up to an hour", "a
/// denial for a request sent before the last one was counted does not count
/// again", "a denial for a request sent during a live cooldown counts as the
/// next one", and "an entitlement denial stays in status past its cooldown";
/// for the reason.
#[test]
fn the_entitlement_ladder_is_5_15_and_60_minutes() {
    let opus = request(Family::Opus, None);
    let pair = || on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let state = |pool: &Pool| {
        let record = get(pool, 1).entitlement().cloned();
        record.map(|e| (e.until(), e.count()))
    };
    let mut pool = pair();
    let mut now = NOW;
    let ladder = [(1, 5), (2, 15), (3, 60), (4, 60)].map(|(count, wait)| {
        let (next, changes) = hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            entitlement(),
            now,
        );
        let until = now + wait * MINUTE;
        let denied = Event::EntitlementDenied {
            account: id(1),
            until,
            count,
        };
        let cooling = why(&pool, 1, None, None, now);
        now = until;
        let _ = advance(&mut pool, now);
        let found = (next, changes.events, state(&pool), cooling);
        let lapsed = Some((None, count));
        let expected = (AGAIN, vec![denied], lapsed, Some(Reason::Entitlement));
        found == expected
    });
    assert_eq!(ladder, [true; 4]);
    let record = get(&pool, 1).entitlement().cloned().unwrap();
    let detail = Text::new("OAuth authentication is currently not allowed for this organization.");
    let kept = (
        record.since(),
        record.detail().cloned(),
        why(&pool, 1, None, None, now),
    );
    assert_eq!(kept, (NOW, detail, None));

    // Requests already out when a denial was counted bring the same news.
    let mut pool = settled(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let [first, second] = out(&mut pool, &opus, 1, NOW);
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        entitlement(),
        NOW + STEP,
    );
    let late = [(first, NOW + SECOND), (second, NOW + 5 * MINUTE)];
    let news = late.map(|(sent, at)| {
        let late = Outcome::Head {
            sent,
            head: entitlement(),
        };
        let (next, changes) = learned(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            late,
            at,
        );
        (
            next,
            changes.events,
            get(&pool, 1).entitlement().map(|e| e.count()),
        )
    });
    assert_eq!(
        news,
        [(AGAIN, Vec::new(), Some(1)), (AGAIN, Vec::new(), Some(1))]
    );

    // One sent during a live cooldown, which only a request with no resend
    // left is, counts, from when it landed, and extends the cooldown.
    let mut pool = pair();
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        entitlement(),
        NOW,
    );
    let mut last = out_of_resends(&mut pool, &opus, NOW + MINUTE);
    let _ = hear(&mut pool, &opus, &mut last, 1, entitlement(), NOW + MINUTE);
    assert_eq!(state(&pool), Some((Some(NOW + 16 * MINUTE), 2)));

    // A cooldown the store kept, longer than the next step, is not shortened.
    let kept = weekly(1, 2 * DAY).entitlement(NOW + 2 * HOUR);
    let mut pool = on_a(vec![kept, weekly(2, 6 * DAY)]);
    let mut last = out_of_resends(&mut pool, &opus, NOW + MINUTE);
    let _ = hear(&mut pool, &opus, &mut last, 1, entitlement(), NOW + MINUTE);
    assert_eq!(state(&pool), Some((Some(NOW + 2 * HOUR), 2)));
}

/// "a 400 / 403 <code> takes the account out of rotation and the request fails
/// over", "a rejected refresh token does not hide the refusal", and "a 429 that
/// lands after the refusal does not turn it into a hold that lapses". A second
/// refusal keeps the first.
#[test]
fn an_account_refusal_is_an_error_a_dead_token_cannot_overwrite() {
    let opus = request(Family::Opus, None);
    for code in REFUSALS {
        let heads = [
            Head::AccountRefused {
                readings: Readings::default(),
                refusal: refusal(code),
            },
            forbidden(Denial::Account(refusal(code))),
        ];
        for (index, head) in heads.into_iter().enumerate() {
            // Three more requests are out on `a` when the refusal comes back.
            let mut pool = settled(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
            let late: [Sent; 3] = out(&mut pool, &opus, 1, NOW);
            let mut attempt = Attempt::new(&Settings::default());
            let (next, changes) = hear(&mut pool, &opus, &mut attempt, 1, head, NOW);
            let errored = Event::Errored {
                account: id(1),
                code: ErrorCode::Refused(code),
            };
            assert_eq!((next, changes.events), (AGAIN, vec![errored]));
            assert_eq!(*get(&pool, 1).health(), refused(code, NOW));
            let verification = index == 1 && code == RefusalCode::VerificationRequired;
            let how = RefusedHow::Account {
                verify_at: verification
                    .then(|| Link::new("https://claude.ai/settings/verify").unwrap()),
                verification,
            };
            let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
            let tried = PassedOver {
                account: id(1),
                why: Why::Tried(TriedWhy::Refused(how)),
            };
            assert_eq!(
                (served(&decision), decision.passed_over),
                (Some((2, How::Moved)), vec![tried])
            );

            // Later news of a dead token, a second refusal and a refused
            // window change nothing.
            let later = NOW + SECOND;
            let grant = NotRenewed::GrantRefused {
                detail: Text::new("invalid_grant").unwrap(),
            };
            let dead = Outcome::NotRenewed {
                account: id(1),
                cause: grant,
            };
            let _ = learned(
                &mut pool,
                &opus,
                &mut Attempt::new(&Settings::default()),
                dead,
                later,
            );
            let dead_token = Head::Unauthorized {
                readings: Readings::default(),
                renewable: false,
            };
            let other = forbidden(Denial::Account(refusal(RefusalCode::AccountOnHold)));
            let heads = [dead_token, other, five_hour_refused(Some(60))];
            for (sent, head) in late.into_iter().zip(heads) {
                let mut fresh = Attempt::new(&Settings::default());
                let _ = learned(&mut pool, &opus, &mut fresh, reply(sent, head), later);
            }
            assert_eq!(*get(&pool, 1).health(), refused(code, NOW));
        }
    }
}

/// "a scope 403 goes out on the client credential and leaves the pool where it
/// was", and "with no client bearer a scope 403 fails over as before".
#[test]
fn a_scope_denial_on_a_get_goes_to_the_client_credential() {
    let opus = request(Family::Opus, None);
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let before = pool.clone();
    let mut attempt = Attempt::new(&Settings::default());
    let scope = |client_credential| forbidden(Denial::Scope { client_credential });
    let relayed = hear(&mut pool, &opus, &mut attempt, 1, scope(true), NOW);
    assert_eq!(
        (relayed, &pool),
        ((Next::RelayOnClientCredential, Changes::default()), &before)
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );

    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, scope(false), NOW).0,
        AGAIN
    );
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = Why::Tried(TriedWhy::Refused(RefusedHow::Status403));
    assert_eq!(decision.passed_over.first().map(|p| &p.why), Some(&tried));
}

/// "HTTP 400 / 402 billing refusal fails over... across requests" and "billing
/// cooldown expires and a replenished account can serve again". A reply under
/// 400 on a completion path ends the cooldown early; a side endpoint, a 400 and
/// a 429 do not.
#[test]
fn a_billing_refusal_cools_for_five_minutes() {
    let opus = request(Family::Opus, None);
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let (next, changes) = hear(&mut pool, &opus, &mut attempt, 1, Head::BillingRefused, NOW);
    let until = NOW + 5 * MINUTE;
    let a = get(&pool, 1);
    let refused = Event::BillingRefused {
        account: id(1),
        until,
    };
    assert_eq!((next, a.billing_until()), (AGAIN, Some(until)));
    assert_eq!(
        changes,
        Changes {
            records: vec![rests(a)],
            events: vec![refused],
            unblocked: Unblocked::default(),
        }
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((2, How::Moved))
    );
    assert_eq!(
        why(&pool, 1, None, None, until - MILLISECOND),
        Some(Reason::Billing)
    );
    let _ = advance(&mut pool, until);
    assert_eq!(
        (
            get(&pool, 1).billing_until(),
            why(&pool, 1, None, None, until)
        ),
        (None, None)
    );

    // A second refusal, to a request that was out at the first, starts the
    // five minutes again.
    let mut pool = settled(vec![weekly(1, 2 * DAY)]);
    let [late] = out(&mut pool, &opus, 1, NOW);
    let first = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        Head::BillingRefused,
        NOW,
    );
    let mut fresh = Attempt::new(&Settings::default());
    let second = reply(late, Head::BillingRefused);
    let _ = learned(&mut pool, &opus, &mut fresh, second, NOW + MINUTE);
    assert_eq!(first.0, AGAIN);
    assert_eq!(get(&pool, 1).billing_until(), Some(NOW + 6 * MINUTE));

    let side = Request {
        completion: false,
        ..opus.clone()
    };
    let cases = [
        (&opus, ok(Readings::default()), None),
        (
            &opus,
            Head::Answered {
                status: 302,
                readings: Readings::default(),
            },
            None,
        ),
        (
            &opus,
            Head::StreamFailed {
                readings: Readings::default(),
            },
            None,
        ),
        (&side, ok(Readings::default()), Some(until)),
        (&opus, status(400), Some(until)),
        (&opus, per_minute(1), Some(until)),
    ];
    // Each reply comes to a request that was out when billing was refused.
    for (request, head, left) in cases {
        let mut pool = settled(vec![weekly(1, 2 * DAY), weekly(2, DAY)]);
        let [late] = out(&mut pool, request, 1, NOW);
        let refused = Head::BillingRefused;
        let _ = hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            refused,
            NOW,
        );
        let mut fresh = Attempt::new(&Settings::default());
        let _ = learned(
            &mut pool,
            request,
            &mut fresh,
            reply(late, head.clone()),
            NOW,
        );
        assert_eq!(get(&pool, 1).billing_until(), left, "{head:?}");
    }
}

/// "Fable refused for usage credits is served by another account", "a later
/// Fable request skips the refusing account, and Opus still uses it", and "a
/// Fable advisor refusal fails over without barring the executor model". A plan
/// without the family is held a day, a spent allowance an hour, and a refusal
/// that names no model holds the request's.
#[test]
fn usage_credits_hold_the_family_alone() {
    let (fable, opus) = (request(Family::Fable, None), request(Family::Opus, None));
    let (fable_model, opus_model) = (model(Family::Fable), model(Family::Opus));
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let refusal = credits(Some(Family::Fable), CreditsReason::NotInPlan);
    let (next, changes) = hear(&mut pool, &fable, &mut attempt, 1, refusal, NOW);
    let a = get(&pool, 1);
    let hold = a.credits().first().cloned().unwrap();
    let held = Event::CreditsHeld {
        account: id(1),
        key: hold.key().clone(),
        until: NOW + DAY,
    };
    let found = (
        next,
        changes.events,
        hold.until(),
        hold.count(),
        a.pace().paused_until(),
    );
    assert_eq!(found, (AGAIN, vec![held], Some(NOW + DAY), 1, None));
    let found = (
        choose(&mut pool, &fable, &mut attempt, NOW),
        why(&pool, 1, Some(&fable_model), None, NOW),
        why(&pool, 1, Some(&opus_model), None, NOW),
    );
    assert_eq!(
        found,
        (Some((2, How::Moved)), Some(Reason::CreditsRequired), None)
    );

    // With `b` resting, Opus goes back to `a`, and Fable has nowhere to go.
    let mut attempt = Attempt::new(&Settings::default());
    let _ = hear(
        &mut pool,
        &opus,
        &mut attempt,
        2,
        five_hour_refused(Some(600)),
        NOW,
    );
    let found = (
        choose(&mut pool, &opus, &mut attempt, NOW),
        choose(
            &mut pool,
            &fable,
            &mut Attempt::new(&Settings::default()),
            NOW,
        ),
    );
    assert_eq!(found, (Some((1, How::Moved)), None));

    // A refusal that names the advisor holds the advisor's family.
    let advised = request(Family::Opus, Some(Family::Fable));
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let refusal = credits(Some(Family::Fable), CreditsReason::NotInPlan);
    let _ = hear(&mut pool, &advised, &mut attempt, 1, refusal, NOW);
    let found = (
        why(&pool, 1, Some(&opus_model), None, NOW),
        why(&pool, 1, Some(&opus_model), Some(&fable_model), NOW),
        choose(&mut pool, &advised, &mut attempt, NOW),
    );
    let expected = (None, Some(Reason::CreditsRequired), Some((2, How::Moved)));
    assert_eq!(found, expected);

    // A spent allowance is held an hour; a refusal that names no model holds
    // the request's; another extends the hold and counts it.
    // Two more requests are out on `a` when the first refusal comes back.
    let mut pool = settled(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let [second, third] = out(&mut pool, &opus, 1, NOW);
    let spent = credits(None, CreditsReason::AllowanceSpent);
    let _ = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        spent,
        NOW,
    );
    let hold = get(&pool, 1).credits().first().cloned().unwrap();
    let first = (hold.key().family(), hold.until());
    let again = reply(second, credits(None, CreditsReason::NotInPlan));
    let mut fresh = Attempt::new(&Settings::default());
    let _ = learned(&mut pool, &opus, &mut fresh, again, NOW + MINUTE);
    let hold = get(&pool, 1).credits().first().cloned().unwrap();
    let second = (hold.until(), hold.count(), hold.since(), hold.reason());
    let shorter = reply(third, credits(None, CreditsReason::AllowanceSpent));
    let mut fresh = Attempt::new(&Settings::default());
    let _ = learned(&mut pool, &opus, &mut fresh, shorter, NOW + HOUR);
    let third = get(&pool, 1).credits().first().map(|hold| hold.until());
    let expected = (
        (Family::Opus, Some(NOW + HOUR)),
        (Some(NOW + MINUTE + DAY), 2, NOW, CreditsReason::NotInPlan),
        Some(Some(NOW + MINUTE + DAY)),
    );
    assert_eq!((first, second, third), expected, "never shortened");
}

/// ("the fast-mode refusal is relayed as before and holds no family") and: a
/// refusal of an option of the request goes to the client as it came, and
/// nothing is marked or held.
#[test]
fn a_request_scoped_credits_refusal_is_relayed_and_holds_nothing() {
    let opus = request(Family::Opus, None);
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let before = pool.clone();
    let mut attempt = Attempt::new(&Settings::default());
    let head = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Request,
    };
    let relayed = hear(&mut pool, &opus, &mut attempt, 1, head, NOW);
    assert_eq!(
        ((relays(&relayed.0), relayed.1), &pool),
        ((true, Changes::default()), &before)
    );
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );
}

/// The rule of: an account keeps at most 32 holds. A refusal under a new key
/// makes room by dropping the oldest hold for a model of no known family, never
/// a family's hold; a refusal under a key already held drops nothing.
#[test]
fn the_33rd_hold_drops_the_oldest_unknown_model() {
    let other = |n: u32| {
        Model::new(
            ModelId::new(&format!("claude-new-{n}")).unwrap(),
            Family::Other,
        )
    };
    let until = NOW + DAY;
    let mut saving = account(1).hold(Family::Fable, CreditsReason::NotInPlan, until);
    for n in 1..=31 {
        saving = saving.hold_for(&other(n), CreditsReason::NotInPlan, until);
    }
    let mut pool = on_a(vec![saving, weekly(2, DAY)]);
    let held = |pool: &Pool| {
        get(pool, 1)
            .credits()
            .iter()
            .map(|hold| hold.model().clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(held(&pool).len(), 32);

    let named = |n: u32| Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: Some(other(n)),
            reason: CreditsReason::AllowanceSpent,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    };
    let opus = request(Family::Opus, None);
    let (_, changes) = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        named(5),
        NOW,
    );
    assert_eq!(held(&pool).len(), 32);
    assert!(
        !changes
            .events
            .iter()
            .any(|event| matches!(event, Event::CreditsHoldEnded { .. }))
    );

    let (_, changes) = hear(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        1,
        named(32),
        NOW,
    );
    let dropped = Event::CreditsHoldEnded {
        account: id(1),
        key: tug_domain::CreditsKey::for_model(&other(1)),
        removed: true,
    };
    let models = held(&pool);
    assert_eq!(changes.events.first(), Some(&dropped));
    assert_eq!(models.len(), 32);
    assert_eq!(models.first(), Some(model(Family::Fable).id()));
    assert!(!models.contains(other(1).id()) && models.contains(other(2).id()));
    assert_eq!(models.last(), Some(other(32).id()));
}

/// ("a served Fable request on the account clears its refusal", "a completion
/// dispatched before the refusal does not clear its hold") and ("an entitlement
/// denial stays in status... until a later request is served"). The epochs
/// taken when each request went out decide: a completion clears only what was
/// armed before it was sent, and a 403 from before a clear counts nothing.
#[test]
fn a_completion_clears_only_what_was_armed_before_it_was_sent() {
    let (opus, fable) = (request(Family::Opus, None), request(Family::Fable, None));
    let done = |pool: &mut Pool, request: &Request, receipt| {
        learned(
            pool,
            request,
            &mut Attempt::new(&Settings::default()),
            Outcome::Completed { receipt },
            NOW + MINUTE,
        )
    };

    let fresh = || Attempt::new(&Settings::default());
    let mut pool = settled(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let [early, before_clear] = out(&mut pool, &opus, 1, NOW);
    let _ = hear(&mut pool, &opus, &mut fresh(), 1, entitlement(), NOW + STEP);
    let early = relayed(&mut pool, &opus, early, NOW + STEP);
    assert_eq!(
        done(&mut pool, &opus, early),
        (Next::Done, Changes::default())
    );
    assert_eq!(get(&pool, 1).entitlement().map(|e| e.count()), Some(1));
    // Sent during the cooldown, which only a request with no resend left is.
    let mut last = out_of_resends(&mut pool, &opus, NOW + MINUTE);
    let after = sent(&mut pool, &opus, &mut last, 1, NOW + MINUTE);
    let after = relayed(&mut pool, &opus, after, NOW + MINUTE);
    let (next, changes) = done(&mut pool, &opus, after);
    let a = get(&pool, 1);
    let cleared = Changes {
        records: vec![rests(a)],
        events: vec![Event::EntitlementCleared { account: id(1) }],
        unblocked: Unblocked::SHARED,
    };
    assert_eq!(
        (next, changes, a.entitlement()),
        (Next::Done, cleared, None)
    );
    let late = Outcome::Head {
        sent: before_clear,
        head: entitlement(),
    };
    let _ = learned(
        &mut pool,
        &opus,
        &mut Attempt::new(&Settings::default()),
        late,
        NOW + 2 * MINUTE,
    );
    assert_eq!(
        get(&pool, 1).entitlement(),
        None,
        "a 403 from before the clear"
    );

    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let early = sent(&mut pool, &fable, &mut fresh(), 1, NOW);
    let _ = hear(
        &mut pool,
        &fable,
        &mut fresh(),
        1,
        credits(Some(Family::Fable), CreditsReason::NotInPlan),
        NOW + STEP,
    );
    let key = get(&pool, 1)
        .credits()
        .first()
        .map(|hold| hold.key().clone())
        .unwrap();
    let early = relayed(&mut pool, &fable, early, NOW + STEP);
    assert_eq!(
        done(&mut pool, &fable, early),
        (Next::Done, Changes::default())
    );
    // A request for another family goes out to the account meanwhile.
    let after = sent(&mut pool, &opus, &mut fresh(), 1, NOW + MINUTE);
    let after = relayed(&mut pool, &opus, after, NOW + MINUTE);
    assert_eq!(
        done(&mut pool, &opus, after),
        (Next::Done, Changes::default())
    );
    let (_, changes) = done(&mut pool, &fable, after);
    let ended = Event::CreditsHoldEnded {
        account: id(1),
        key,
        removed: true,
    };
    assert_eq!(
        (changes.events, get(&pool, 1).credits()),
        (vec![ended], &[][..])
    );

    // A hold the store kept carries no epoch, and any completion clears it.
    let held = weekly(1, 2 * DAY).hold(Family::Fable, CreditsReason::AllowanceSpent, NOW + HOUR);
    let mut pool = on_a(vec![held]);
    let restored = sent(&mut pool, &opus, &mut fresh(), 1, NOW);
    let restored = relayed(&mut pool, &opus, restored, NOW);
    let _ = done(&mut pool, &fable, restored);
    assert!(get(&pool, 1).credits().is_empty());
}

/// "a non-429 response clears the hold and returns the account to rotation",
/// and "a probe that 429s again re-arms the hold and pushes the next probe out
/// a full floor". The refusals that come before the 429 line, and a call with
/// no head, prove nothing.
#[test]
fn any_reply_but_a_429_ends_a_rest() {
    let opus = request(Family::Opus, None);
    let resting = Health::Resting {
        until: NOW + HOUR,
        since: NOW,
    };
    let ends = [
        ok(Readings::default()),
        status(529),
        status(404),
        Head::Unauthorized {
            readings: Readings::default(),
            renewable: true,
        },
        forbidden(Denial::Plain),
        Head::StreamFailed {
            readings: Readings::default(),
        },
    ];
    for head in ends {
        let mut pool = on_a(vec![
            weekly(1, 2 * DAY).health(resting.clone()),
            weekly(2, DAY),
        ]);
        let (_, changes) = hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            head.clone(),
            NOW + SECOND,
        );
        let ended = Event::RestEnded {
            account: id(1),
            how: RestEndedHow::Replied,
        };
        assert_eq!(
            (get(&pool, 1).health(), changes.events.first()),
            (&Health::Ok, Some(&ended)),
            "{head:?}"
        );
        assert!(changes.records.contains(&rests(get(&pool, 1))));
    }
    let keeps = [
        per_minute(1),
        Head::CreditsRequired {
            forbidden: false,
            scope: CreditsScope::Request,
        },
        Head::BillingRefused,
        Head::TransportFailed { transient: false },
        Head::TransportFailed { transient: true },
    ];
    for head in keeps {
        let mut pool = on_a(vec![
            weekly(1, 2 * DAY).health(resting.clone()),
            weekly(2, DAY),
        ]);
        let _ = hear(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            head.clone(),
            NOW + SECOND,
        );
        assert_eq!(get(&pool, 1).health(), &resting, "{head:?}");
    }

    // The recheck after the floor is refused again 30 seconds later: the rest
    // starts again from then, and so does the floor.
    let mut pool = on_a(vec![weekly(1, 2 * DAY).health(resting)]);
    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW + MINUTE),
        Some((1, How::Recheck))
    );
    let refused_at = NOW + 90 * SECOND;
    let _ = hear(
        &mut pool,
        &opus,
        &mut attempt,
        1,
        five_hour_refused(Some(3600)),
        refused_at,
    );
    let again = Health::Resting {
        until: refused_at + HOUR,
        since: refused_at,
    };
    assert_eq!(get(&pool, 1).health(), &again);
    assert_eq!(
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            NOW + 2 * MINUTE
        ),
        None
    );
    let floor = refused_at + MINUTE;
    assert_eq!(
        choose(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            floor
        ),
        Some((1, How::Recheck))
    );
}

/// ("an expired token that could not be renewed is not sent upstream; the
/// client is told, not given a 401", "with another account to serve, the
/// request fails over to it") and. While a resend is left the request chooses
/// again; with none, the pool's 503 waits for the longest hold, rounded up, or
/// 30 seconds.
#[test]
fn a_token_that_could_not_be_renewed_is_never_sent() {
    let opus = request(Family::Opus, None);
    let held = |until| Outcome::NotRenewed {
        account: id(1),
        cause: NotRenewed::Held {
            until,
            status: None,
        },
    };
    let grant = || Outcome::NotRenewed {
        account: id(1),
        cause: NotRenewed::GrantRefused {
            detail: Text::new("invalid_grant").unwrap(),
        },
    };
    let retry_at = Some(NOW + 45 * SECOND);
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let next = learned(&mut pool, &opus, &mut attempt, held(retry_at), NOW);
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = PassedOver {
        account: id(1),
        why: Why::Tried(TriedWhy::Unrenewed { retry_at }),
    };
    let found = (next, served(&decision), decision.passed_over);
    let expected = (
        (AGAIN, Changes::default()),
        Some((2, How::Moved)),
        vec![tried],
    );
    assert_eq!(found, expected);

    // With the one resend spent on a per-minute limit, the 503: for a hold
    // with a time, a hold already over, none, and a refused grant.
    let name = get(&pool, 1).name().clone();
    let for_now = RenewalFailed::Held { status: None };
    let dead = RenewalFailed::SignIn {
        detail: Text::new("invalid_grant").unwrap(),
    };
    let cases = [
        (
            held(Some(NOW + 45 * SECOND + 500 * MILLISECOND)),
            41,
            for_now.clone(),
        ),
        (held(Some(NOW + 5 * SECOND)), 30, for_now.clone()),
        (held(None), 30, for_now),
        (grant(), 30, dead),
    ];
    let found = cases.map(|(outcome, retry_after, failed)| {
        let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
        let mut attempt = Attempt::new(&Settings::default());
        let _ = hear(&mut alone, &opus, &mut attempt, 1, per_minute(5), NOW);
        let (next, _) = learned(&mut alone, &opus, &mut attempt, outcome, NOW + 5 * SECOND);
        let account = UnrenewedAccount {
            name: name.clone(),
            failed,
        };
        let reply = Reply::Unrenewed {
            retry_after,
            accounts: vec![account],
        };
        next == Next::Answer(reply)
    });
    assert_eq!(found, [true; 4]);

    // A refused grant puts the account in error and moves on.
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let next = learned(&mut pool, &opus, &mut attempt, grant(), NOW).0;
    let code = match get(&pool, 1).health() {
        Health::Error(reason) => Some(reason.code()),
        Health::Ok | Health::Resting { .. } => None,
    };
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = PassedOver {
        account: id(1),
        why: Why::Tried(TriedWhy::Errored),
    };
    let found = (next, code, served(&decision), decision.passed_over);
    let expected = (
        AGAIN,
        Some(ErrorCode::RefreshRejected),
        Some((2, How::Moved)),
        vec![tried],
    );
    assert_eq!(found, expected);
}

/// ("a DNS resolution failure on the upstream host is treated as transient
/// (connection reset, not a 502 body)") and: a transient failure cuts the
/// client's connection; any other skips the account for this request alone, and
/// with no resend left it is the 502.
#[test]
fn a_transport_failure_moves_on_or_cuts() {
    let opus = request(Family::Opus, None);
    let failed = |transient| Head::TransportFailed { transient };
    let mut pool = on_a(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let before = pool.clone();
    let mut attempt = Attempt::new(&Settings::default());
    let cut = hear(&mut pool, &opus, &mut attempt, 1, failed(true), NOW);
    assert_eq!((cut, &pool), ((Next::Cut, Changes::default()), &before));
    assert_eq!(
        choose(&mut pool, &opus, &mut attempt, NOW),
        Some((1, How::Current))
    );

    let mut attempt = Attempt::new(&Settings::default());
    assert_eq!(
        hear(&mut pool, &opus, &mut attempt, 1, failed(false), NOW).0,
        AGAIN
    );
    let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW);
    let tried = PassedOver {
        account: id(1),
        why: Why::Tried(TriedWhy::Transport),
    };
    assert_eq!(
        (served(&decision), decision.passed_over),
        (Some((2, How::Moved)), vec![tried])
    );
    assert_eq!(
        get(&pool, 1).health(),
        &Health::Ok,
        "a thrown error is no proof against the account"
    );

    let mut alone = on_a(vec![weekly(1, 2 * DAY)]);
    let mut attempt = Attempt::new(&Settings::default());
    let _ = hear(&mut alone, &opus, &mut attempt, 1, per_minute(5), NOW);
    let last = hear(
        &mut alone,
        &opus,
        &mut attempt,
        1,
        failed(false),
        NOW + 5 * SECOND,
    )
    .0;
    assert_eq!(last, Next::Answer(Reply::UpstreamFailed));
}

/// ("a removed account no longer names the account that took its index") and
/// ("a refusal that lands after its account was removed leaves the others
/// alone"): a reply from an account that has left the pool is acted on for the
/// request and writes nothing to the pool. A 401 from it renews nothing: the
/// request chooses again of a removed account does nothing
/// (`ensureTokenFresh(-1)`).
#[test]
fn a_removed_accounts_reply_teaches_nothing() {
    let opus = request(Family::Opus, None);
    let mut full = settled(vec![weekly(1, 2 * DAY), weekly(2, 6 * DAY)]);
    let left = pool_on(
        Settings::default(),
        auto(2),
        build_all(vec![weekly(2, 6 * DAY)]),
    );
    let unauthorized = |renewable| Head::Unauthorized {
        readings: Readings::default(),
        renewable,
    };
    let heads = [
        (ok(headroom(0.99, NOW + DAY)), None),
        (five_hour_refused(Some(60)), Some(AGAIN)),
        (entitlement(), Some(AGAIN)),
        (
            forbidden(Denial::Account(refusal(RefusalCode::AccountOnHold))),
            Some(AGAIN),
        ),
        (unauthorized(false), Some(AGAIN)),
        (unauthorized(true), Some(AGAIN)),
        (
            credits(Some(Family::Fable), CreditsReason::NotInPlan),
            Some(AGAIN),
        ),
        (Head::BillingRefused, Some(AGAIN)),
        (per_minute(30), Some(AGAIN)),
    ];
    let mut receipt = None;
    for (head, expected) in heads {
        let gone = sent(
            &mut full,
            &opus,
            &mut Attempt::new(&Settings::default()),
            1,
            NOW,
        );
        let mut pool = left.clone();
        let outcome = Outcome::Head {
            sent: gone,
            head: head.clone(),
        };
        let (next, changes) = learned(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            outcome,
            NOW,
        );
        let said = if let Next::Relay(kept) = next {
            receipt = Some(kept);
            None
        } else {
            Some(next)
        };
        assert_eq!(
            (said, changes, &pool),
            (expected, Changes::default(), &left),
            "{head:?}"
        );
    }
    let mut pool = left.clone();
    let grant = NotRenewed::GrantRefused {
        detail: Text::new("invalid_grant").unwrap(),
    };
    let outcomes = [
        Outcome::Completed {
            receipt: receipt.unwrap(),
        },
        Outcome::NotRenewed {
            account: id(1),
            cause: grant,
        },
    ];
    for outcome in outcomes {
        let _ = learned(
            &mut pool,
            &opus,
            &mut Attempt::new(&Settings::default()),
            outcome,
            NOW,
        );
    }
    assert_eq!(pool, left);
}
