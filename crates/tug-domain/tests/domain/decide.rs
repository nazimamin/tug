//! `decide` and the start of the pool: which account serves each request, and
//! what that choice changes.
//!
//! Unless a test says otherwise, account 1 is `a`, 2 is `b` and 3 is `c`, in
//! config order, and every request is a first attempt.

use std::time::Duration;

use tug_domain::{
    Account, AdvisorEligibility, Answer, Attempt, Bucket, Changes, CreditsReason, Current,
    CursorKey, Event, Exhausted, ExhaustedCode, Family, Head, Health, How, MoveWhy, Named, Next,
    PassedOver, Pool, Provider, Readings, Reason, Record, Reply, Settings, Time, TriedWhy,
    Unblocked, Verdict, Why, advance, decide,
};

use crate::support::{
    DAY, HOUR, MILLISECOND, MINUTE, NOW, SECOND, Saving, account, allowed, ask, auto, before,
    build_all, chosen, current, error, five_hour_refused, get, headroom, hear, id, limited, model,
    ok, per_minute, pool, pool_on, rejected, request, serve, served, settings, start_on, weekly,
    why,
};

const ANTHROPIC: Provider = Provider::Anthropic;
const STRICT: AdvisorEligibility = AdvisorEligibility::Strict;
const PREFER: AdvisorEligibility = AdvisorEligibility::Prefer;

/// The accounts of section 4 of the design note: weekly windows at 0.2 that
/// reset in 2, 6 and 4 days, with `first` in place of `a`.
fn trio(first: Saving) -> Vec<Account> {
    build_all(vec![
        first,
        weekly(2, 0.2, 6 * DAY),
        weekly(3, 0.2, 4 * DAY),
    ])
}

/// `a` of section 4, with its Fable window at 0.99 until `resets`.
fn fable_spent(resets: Time) -> Saving {
    weekly(1, 0.2, 2 * DAY)
        .reading(Bucket::Fable, 0.99, NOW)
        .resets(Bucket::Fable, resets)
}

/// Why the pool moved, when it moved.
fn move_why(changes: &Changes) -> Option<MoveWhy> {
    changes.events.iter().find_map(|event| {
        if let Event::Moved { why, .. } = event {
            Some(*why)
        } else {
            None
        }
    })
}

/// The cursor key of a request of `family` with `advisor`.
fn key(family: Family, advisor: Option<Family>) -> CursorKey {
    CursorKey::of(Some(&model(family)), advisor.map(model).as_ref())
}

/// Its `selectActiveAccount` cases: the start takes the lowest priority number,
/// then the soonest weekly reset, and skips an account over its threshold; with
/// nobody able to serve it stays on the first account. A current account the
/// store kept is kept with its mark, and one the pool no longer has is replaced
/// by rank.
#[test]
fn the_start_takes_the_best_tier_then_the_soonest_reset() {
    let three = || {
        vec![
            weekly(1, 0.5, 5 * DAY),
            weekly(2, 0.5, DAY),
            weekly(3, 0.5, 3 * DAY),
        ]
    };
    let tiers = vec![weekly(1, 0.5, 5 * DAY), weekly(2, 0.5, DAY).priority(1)];
    let skip = vec![weekly(1, 0.99, DAY), weekly(2, 0.1, 5 * DAY)];
    let nobody = vec![weekly(1, 0.99, DAY), weekly(2, 0.1, 5 * DAY).disabled()];
    let cases = [
        (three(), Current::None, auto(2)),
        (tiers, Current::None, auto(1)),
        (skip, Current::None, auto(2)),
        (nobody, Current::None, auto(1)),
        (three(), auto(1), auto(1)),
        (three(), chosen(3), chosen(3)),
        (three(), auto(9), auto(2)),
    ];
    let (found, expected): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|(accounts, kept, expected)| {
            let pool = pool_on(Settings::default(), kept, build_all(accounts));
            (current(&pool), expected)
        })
        .unzip();
    assert_eq!(found, expected);

    // What a start says and where it starts a ramp: a ranked start says so
    // and ramps; a kept account ramps and needs no record; the fallback
    // to the first account is recorded and does not ramp.
    let starts = [
        (three(), Current::None),
        (three(), auto(1)),
        (vec![weekly(1, 0.99, DAY)], Current::None),
    ]
    .map(|(accounts, kept)| {
        let (pool, changes) = start_on(Settings::default(), kept, build_all(accounts));
        let ramps: Vec<_> = pool
            .accounts()
            .iter()
            .map(|a| a.pace().ramp_from())
            .collect();
        (changes, ramps)
    });
    let record = |number| Record::Current {
        provider: ANTHROPIC,
        current: auto(number),
    };
    let ranked = Changes {
        records: vec![record(2)],
        events: vec![Event::Moved {
            provider: ANTHROPIC,
            from: None,
            to: id(2),
            why: MoveWhy::Start,
        }],
        unblocked: Unblocked::default(),
    };
    let first = Changes {
        records: vec![record(1)],
        events: Vec::new(),
        unblocked: Unblocked::default(),
    };
    let expected = [
        (ranked, vec![None, Some(NOW), None]),
        (Changes::default(), vec![Some(NOW), None, None]),
        (first, vec![None]),
    ];
    assert_eq!(starts, expected);
}

/// "getActiveAccount stays sticky within the same priority tier (no thrash)"
/// and "all-equal priority leaves getActiveAccount on the healthy current
/// account".
#[test]
fn the_current_account_keeps_the_traffic_within_a_tier() {
    // b's weekly window resets sooner, and a is current.
    let accounts = build_all(vec![weekly(1, 0.2, 5 * DAY), weekly(2, 0.2, DAY)]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let turns: Vec<_> = (1..=3u32)
        .map(|turn| {
            let (decision, changes) = ask(&mut pool, Family::Opus, None, NOW + turn * SECOND);
            (served(&decision), changes)
        })
        .collect();
    assert_eq!(
        turns,
        vec![(Some((1, How::Current)), Changes::default()); 3]
    );

    // No reset known anywhere, and the third account current.
    let unknown = build_all(vec![account(1), account(2), account(3)]);
    let mut pool = pool_on(Settings::default(), auto(3), unknown);
    let third = serve(&mut pool, Family::Opus, None, NOW + SECOND);
    assert_eq!((third, current(&pool)), (Some((3, How::Current)), auto(3)));
}

/// "getActiveAccount preempts a healthy current account for a higher-priority
/// one". A higher number never takes over.
#[test]
fn a_lower_priority_number_takes_over() {
    let fleet = |a: i32, b: i32| {
        build_all(vec![
            weekly(1, 0.2, 5 * DAY).priority(a),
            weekly(2, 0.2, DAY).priority(b),
        ])
    };
    let now = NOW + SECOND;
    let mut pool = pool_on(Settings::default(), auto(2), fleet(0, 1));
    let (decision, changes) = ask(&mut pool, Family::Opus, None, now);
    let moved = Changes {
        records: vec![Record::Current {
            provider: ANTHROPIC,
            current: auto(1),
        }],
        events: vec![Event::Moved {
            provider: ANTHROPIC,
            from: Some(id(2)),
            to: id(1),
            why: MoveWhy::Priority,
        }],
        unblocked: Unblocked::default(),
    };
    let ramp = get(&pool, 1).pace().ramp_from();
    let found = (served(&decision), changes, current(&pool), ramp);
    assert_eq!(found, (Some((1, How::Moved)), moved, auto(1), Some(now)));

    let mut stays = pool_on(Settings::default(), auto(1), fleet(0, 1));
    let kept = serve(&mut stays, Family::Opus, None, now);
    assert_eq!(kept, Some((1, How::Current)));
}

/// "selection spends the account whose GOVERNING weekly resets soonest". `a`'s
/// shared weekly window resets first and `b`'s Fable window does; the current
/// account `c` can serve nothing.
#[test]
fn rotation_takes_the_soonest_governing_reset() {
    let (soon, later) = (NOW + HOUR, NOW + 10 * HOUR);
    let fleet = || {
        build_all(vec![
            weekly(1, 0.3, HOUR)
                .reading(Bucket::Fable, 0.3, NOW)
                .resets(Bucket::Fable, later),
            account(2)
                .reading(Bucket::Weekly, 0.3, NOW)
                .resets(Bucket::Weekly, later)
                .reading(Bucket::Fable, 0.3, NOW)
                .resets(Bucket::Fable, soon),
            account(3)
                .reading(Bucket::FiveHour, 0.99, NOW)
                .resets(Bucket::FiveHour, soon),
        ])
    };
    let picks = [Family::Opus, Family::Fable].map(|family| {
        let mut pool = pool_on(Settings::default(), auto(3), fleet());
        serve(&mut pool, family, None, NOW + SECOND)
    });
    assert_eq!(picks, [Some((1, How::Moved)), Some((2, How::Moved))]);
}

/// With the setting on, an account of the current account's priority whose
/// weekly window resets more than a minute sooner takes the traffic. Exactly a
/// minute, an unknown reset on either side, a worse tier and the setting off
/// move nothing.
#[test]
fn a_sooner_reset_takes_over_only_past_the_margin() {
    let late = NOW + 150 * HOUR;
    let elsewhere = NOW + 10 * HOUR;
    // (setting on, `late`'s reset known, the other's reset, its priority)
    let cases = [
        (true, true, Some(before(late, 61 * SECOND)), 0),
        (true, true, Some(before(late, 60 * SECOND)), 0),
        (true, true, Some(before(late, 59 * SECOND)), 0),
        (true, true, None, 0),
        (true, true, Some(elsewhere), 5),
        (true, false, Some(elsewhere), 0),
        (false, true, Some(elsewhere), 0),
    ];
    let found = cases.map(|(prefer, known, reset, priority)| {
        let mut current_one = account(1).reading(Bucket::Weekly, 0.1, NOW);
        if known {
            current_one = current_one.resets(Bucket::Weekly, late);
        }
        let mut other = account(2)
            .priority(priority)
            .reading(Bucket::Weekly, 0.5, NOW);
        if let Some(reset) = reset {
            other = other.resets(Bucket::Weekly, reset);
        }
        let accounts = build_all(vec![current_one, other]);
        let mut pool = pool_on(settings(STRICT, prefer, true), auto(1), accounts);
        let (decision, changes) = ask(&mut pool, Family::Opus, None, NOW + SECOND);
        (served(&decision), move_why(&changes))
    });
    let stays = (Some((1, How::Current)), None);
    let moves = (Some((2, How::Moved)), Some(MoveWhy::SoonerReset));
    assert_eq!(found, [moves, stays, stays, stays, stays, stays, stays]);
}

/// The accounts of section 4.7 and: `a`'s 5-hour window, at 0.99, resets a
/// minute after `NOW`, and its weekly window resets in `a_weekly`. `b`, current
/// in the tests, resets in 58 hours.
fn reset_fleet(a_weekly: Duration, a_priority: i32) -> Vec<Account> {
    build_all(vec![
        weekly(1, 0.5, a_weekly)
            .priority(a_priority)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, NOW + MINUTE),
        weekly(2, 0.1, 58 * HOUR)
            .reading(Bucket::FiveHour, 0.2, NOW)
            .resets(Bucket::FiveHour, NOW + 4 * HOUR),
    ])
}

/// Whether account 1's 5-hour reset is still to be acted on: a pool on `b`,
/// with the switch at a reset on and these accounts, moves to `a` at its
/// next request. Only a walk spends the reset, so the copy shows what the
/// pool itself would do.
fn reset_unspent(pool: &Pool, at: Time) -> bool {
    let accounts = pool.accounts().to_vec();
    let mut on_b = pool_on(Settings::default(), auto(2), accounts);
    serve(&mut on_b, Family::Opus, None, at) == Some((1, How::Current))
}

/// Section 4.7, and ("default: the reset still moves traffic to the sooner
/// weekly"). No move to a later or an equal deadline, or to a worse tier.
#[test]
fn a_five_hour_reset_moves_the_pool_to_a_sooner_deadline() {
    let at = NOW + MINUTE;
    let mut pool = pool_on(Settings::default(), auto(2), reset_fleet(6 * HOUR, 0));
    let (decision, changes) = ask(&mut pool, Family::Opus, None, at);
    let a = get(&pool, 1);
    let expected = Changes {
        records: vec![
            Record::Quota {
                account: id(1),
                quota: a.quota().clone(),
            },
            Record::Current {
                provider: ANTHROPIC,
                current: auto(1),
            },
        ],
        events: vec![
            Event::WindowReset {
                account: id(1),
                bucket: Bucket::FiveHour,
            },
            Event::Moved {
                provider: ANTHROPIC,
                from: Some(id(2)),
                to: id(1),
                why: MoveWhy::FiveHourReset,
            },
        ],
        unblocked: Unblocked::SHARED,
    };
    let state = (
        current(&pool),
        reset_unspent(&pool, at),
        a.pace().ramp_from(),
    );
    let found = (served(&decision), changes, state);
    let moved = (auto(1), false, Some(at));
    assert_eq!(found, (Some((1, How::Current)), expected, moved));

    let stays = [(70 * HOUR, 0), (58 * HOUR, 0), (6 * HOUR, 1)].map(|(weekly, priority)| {
        let mut pool = pool_on(Settings::default(), auto(2), reset_fleet(weekly, priority));
        (serve(&mut pool, Family::Opus, None, at), current(&pool))
    });
    assert_eq!(stays, [(Some((2, How::Current)), auto(2)); 3]);

    // When `c`'s window resets too, the sooner weekly reset wins, and the first
    // in config order on a tie.
    let two_resets = |c_weekly: Duration| {
        let mut accounts = reset_fleet(6 * HOUR, 0);
        let c = weekly(3, 0.5, c_weekly)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, NOW + MINUTE);
        accounts.push(c.build());
        let mut pool = pool_on(Settings::default(), auto(2), accounts);
        serve(&mut pool, Family::Opus, None, at)
    };
    let picks = [two_resets(6 * HOUR), two_resets(5 * HOUR)];
    assert_eq!(picks, [Some((1, How::Current)), Some((3, How::Current))]);
}

/// "off: a healthy current account keeps the traffic" and "a reset seen while
/// off is not replayed when it is turned back on". The setting is turned on by
/// starting a pool on the same accounts with it on, as a reload leaves them;
/// the control shows that a flag that was not spent survives that path and
/// moves the pool.
#[test]
fn a_reset_seen_while_off_is_spent() {
    let at = NOW + MINUTE;
    let (off, on) = (
        settings(STRICT, false, false),
        settings(STRICT, false, true),
    );
    let mut pool = pool_on(off, auto(2), reset_fleet(6 * HOUR, 0));
    let kept = serve(&mut pool, Family::Opus, None, at);
    let spent = (kept, current(&pool), reset_unspent(&pool, at));
    let mut turned_on = pool_on(on, current(&pool), pool.accounts().to_vec());
    let later = serve(&mut turned_on, Family::Opus, None, at + SECOND);

    let mut unspent = pool_on(off, auto(2), reset_fleet(6 * HOUR, 0));
    let _ = advance(&mut unspent, at);
    let mut control = pool_on(on, auto(2), unspent.accounts().to_vec());
    let moves = serve(&mut control, Family::Opus, None, at + SECOND);

    let found = (spent, later, moves);
    let stays = Some((2, How::Current));
    assert_eq!(
        found,
        ((stays, auto(2), false), stays, Some((1, How::Current)))
    );
}

/// ("a status poll before the next request does not consume the reset";
/// "repeated polling does not wear the event down"; "the reset is consumed
/// once") and ("reading status never moves the current account").
#[test]
fn a_read_does_not_spend_the_reset() {
    let at = NOW + MINUTE;
    let mut pool = pool_on(Settings::default(), auto(2), reset_fleet(6 * HOUR, 0));
    let opus = model(Family::Opus);
    for poll in 0..12u32 {
        let now = at + poll * SECOND;
        let _ = advance(&mut pool, now);
        let _ = [1, 2].map(|number| why(&pool, number, Some(&opus), None, now));
    }
    let flag = |pool: &Pool| reset_unspent(pool, at + 12 * SECOND);
    let after_reads = (current(&pool), flag(&pool));
    let decided = serve(&mut pool, Family::Opus, None, at + 12 * SECOND);
    let after_request = (current(&pool), flag(&pool));
    let found = (after_reads, decided, after_request);
    let expected = ((auto(2), true), Some((1, How::Current)), (auto(1), false));
    assert_eq!(found, expected);
}

/// Section 4.3, first three rows, and ("a Fable-only exclusion diverts Fable
/// and leaves the current account for everything else").
#[test]
fn fable_is_diverted_and_opus_stays() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        trio(fable_spent(NOW + 7 * DAY)),
    );
    let calls = [Family::Opus, Family::Fable, Family::Opus, Family::Fable];
    let turns: Vec<_> = calls
        .into_iter()
        .zip(1u32..)
        .map(|(family, turn)| {
            let (decision, changes) = ask(&mut pool, family, None, NOW + turn * SECOND);
            (served(&decision), changes.events, current(&pool))
        })
        .collect();
    let diverted = Event::Diverted {
        key: key(Family::Fable, None),
        to: id(3),
        around: id(1),
    };
    let expected = vec![
        (Some((1, How::Current)), Vec::new(), auto(1)),
        (Some((3, How::Diverted)), vec![diverted], auto(1)),
        (Some((1, How::Current)), Vec::new(), auto(1)),
        (Some((3, How::Diverted)), Vec::new(), auto(1)),
    ];
    assert_eq!(turns, expected);
}

/// "the diverted family stays put, and returns once the current account can
/// serve it again". `a`'s Fable reading ends at its window's reset, and in the
/// second case 30 minutes after it was stated; the memory of the diversion then
/// names `a`.
#[test]
fn the_diverted_family_returns() {
    let cases = [
        (NOW + 10 * MINUTE, NOW + 10 * MINUTE),
        (NOW + 7 * DAY, NOW + 30 * MINUTE),
    ];
    let found = cases.map(|(resets, later)| {
        let mut pool = pool_on(Settings::default(), auto(1), trio(fable_spent(resets)));
        let diverted = serve(&mut pool, Family::Fable, None, NOW + SECOND);
        let back = serve(&mut pool, Family::Fable, None, later);
        let memory = pool.standing(ANTHROPIC).served(key(Family::Fable, None));
        (diverted, back, memory, current(&pool))
    });
    let expected = (
        Some((3, How::Diverted)),
        Some((1, How::Current)),
        Some(id(1)),
        auto(1),
    );
    assert_eq!(found, [expected; 2]);
}

/// "a diversion is logged as one, once, and never as a global switch", and "the
/// diversion paces the burst onto b once; a repeat does not re-arm it".
#[test]
fn a_diversion_ramps_and_reports_once() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        trio(fable_spent(NOW + 7 * DAY)),
    );
    let (first, second) = (NOW + SECOND, NOW + 2 * SECOND);
    let (decision, changes) = ask(&mut pool, Family::Fable, None, first);
    let (_, again) = ask(&mut pool, Family::Fable, None, second);
    let diverted = Changes {
        records: Vec::new(),
        events: vec![Event::Diverted {
            key: key(Family::Fable, None),
            to: id(3),
            around: id(1),
        }],
        unblocked: Unblocked::default(),
    };
    let passed_over = vec![
        PassedOver {
            account: id(1),
            why: Why::Cannot(Reason::Quota),
        },
        PassedOver {
            account: id(2),
            why: Why::Ranked,
        },
    ];
    let ramp = get(&pool, 3).pace().ramp_from();
    let found = (decision.passed_over, changes, again, ramp);
    assert_eq!(
        found,
        (passed_over, diverted, Changes::default(), Some(first))
    );
}

/// "a diverted family yields to a higher-priority account that becomes
/// available". `c`'s 5-hour window resets, and with it `c` outranks `b`, where
/// Fable was diverted.
#[test]
fn a_diverted_family_yields_to_a_better_tier() {
    let accounts = build_all(vec![
        weekly(1, 0.6, 4 * HOUR)
            .priority(1)
            .reading(Bucket::Fable, 0.99, NOW),
        weekly(2, 0.1, 100 * HOUR).priority(1),
        weekly(3, 0.1, 50 * HOUR)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, NOW + 10 * MINUTE),
    ]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let diverted = serve(&mut pool, Family::Fable, None, NOW + SECOND);
    let (decision, changes) = ask(&mut pool, Family::Fable, None, NOW + 10 * MINUTE);
    let yielded = Event::Diverted {
        key: key(Family::Fable, None),
        to: id(3),
        around: id(1),
    };
    let found = (diverted, served(&decision), changes.events, current(&pool));
    let windows = Event::WindowReset {
        account: id(3),
        bucket: Bucket::FiveHour,
    };
    let expected = (
        Some((2, How::Diverted)),
        Some((3, How::Diverted)),
        vec![windows, yielded],
        auto(1),
    );
    assert_eq!(found, expected);
}

/// "advisor requests keep their own cursor, so interleaving with plain requests
/// does not thrash". One diversion is reported, `b` ramps once, and the
/// narrowing is reported once.
#[test]
fn advisor_requests_keep_their_own_memory() {
    let accounts = build_all(vec![fable_spent(NOW + 7 * DAY), weekly(2, 0.2, 6 * DAY)]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let plain = serve(&mut pool, Family::Opus, None, NOW + SECOND);
    let mut turns = Vec::new();
    let mut events = Vec::new();
    // Within the ramp's 30 seconds, so a second ramp would show.
    for turn in 1..=3u32 {
        let at = NOW + 2 * turn * SECOND;
        for (advisor, now) in [(Some(Family::Fable), at), (None, at + SECOND)] {
            let (decision, changes) = ask(&mut pool, Family::Opus, advisor, now);
            turns.push(served(&decision));
            events.extend(changes.events);
        }
    }
    let reported = vec![
        Event::NarrowingChanged {
            provider: ANTHROPIC,
        },
        Event::Diverted {
            key: key(Family::Opus, Some(Family::Fable)),
            to: id(2),
            around: id(1),
        },
    ];
    let state = (current(&pool), get(&pool, 2).pace().ramp_from());
    let found = (plain, turns, events, state);
    let alternate = [Some((2, How::Diverted)), Some((1, How::Current))].repeat(3);
    let expected = (
        Some((1, How::Current)),
        alternate,
        reported,
        (auto(1), Some(NOW + 2 * SECOND)),
    );
    assert_eq!(found, expected);
}

/// ("manual selection takes precedence over an available higher-priority
/// account"; "a request after a session reset keeps the manual choice") and
/// ("on: a manual switch holds against a sooner reset").
#[test]
fn a_switch_holds_against_priority_and_reset() {
    let tiers = build_all(vec![
        weekly(1, 0.2, 2 * DAY),
        weekly(2, 0.2, 6 * DAY).priority(10),
    ]);
    let sooner = build_all(vec![weekly(1, 0.5, 10 * HOUR), weekly(2, 0.1, 150 * HOUR)]);
    let cases = [
        (Settings::default(), tiers),
        (settings(STRICT, true, true), sooner),
        (Settings::default(), reset_fleet(6 * HOUR, 0)),
    ];
    let now = NOW + MINUTE;
    let found: Vec<_> = cases
        .into_iter()
        .map(|(settings, accounts)| {
            let mut pool = pool_on(settings, chosen(2), accounts);
            let turns: Vec<_> = (1..=3u32)
                .map(|turn| serve(&mut pool, Family::Opus, None, now + turn * SECOND))
                .collect();
            (turns, current(&pool))
        })
        .collect();
    let held = (vec![Some((2, How::Current)); 3], chosen(2));
    assert_eq!(found, vec![held; 3]);
}

/// "manual selection does not bypass" disabled, error, five-hour quota and
/// weekly quota, here one case for each reason. A block of every request moves
/// the pool and releases the choice. A block of this request alone diverts it,
/// and the choice holds.
#[test]
fn a_switch_does_not_make_an_unavailable_account_serve() {
    type Block = fn(Saving) -> Saving;
    let rows: [(Reason, Block, Family, Option<Family>); 11] = [
        (Reason::Disabled, Saving::disabled, Family::Opus, None),
        (
            Reason::Entitlement,
            |b| b.entitlement(NOW + HOUR),
            Family::Opus,
            None,
        ),
        (
            Reason::CreditsRequired,
            |b| b.hold(Family::Opus, CreditsReason::NotInPlan, NOW + HOUR),
            Family::Opus,
            None,
        ),
        (
            Reason::Billing,
            |b| b.billing_until(NOW + HOUR),
            Family::Opus,
            None,
        ),
        (
            Reason::Resting,
            |b| {
                b.health(Health::Resting {
                    until: NOW + HOUR,
                    since: NOW,
                })
            },
            Family::Opus,
            None,
        ),
        (Reason::Error, |b| b.health(error()), Family::Opus, None),
        (
            Reason::Quota,
            |b| b.reading(Bucket::FiveHour, 0.99, NOW),
            Family::Opus,
            None,
        ),
        (
            Reason::Quota,
            |b| b.reading(Bucket::Weekly, 0.99, NOW),
            Family::Opus,
            None,
        ),
        (
            Reason::Quota,
            |b| b.reading(Bucket::Fable, 0.99, NOW),
            Family::Fable,
            None,
        ),
        (
            Reason::UpstreamRejected,
            |b| b.verdict(Verdict::Rejected, NOW),
            Family::Opus,
            None,
        ),
        (
            Reason::AdvisorQuota,
            |b| b.reading(Bucket::Fable, 0.99, NOW),
            Family::Opus,
            Some(Family::Fable),
        ),
    ];
    let found: Vec<_> = rows
        .iter()
        .map(|&(_, block, family, advisor)| {
            let b = block(weekly(2, 0.2, 6 * DAY).priority(10));
            let accounts = build_all(vec![weekly(1, 0.2, 2 * DAY), b]);
            let mut pool = pool_on(Settings::default(), chosen(2), accounts);
            let (decision, changes) = ask(&mut pool, family, advisor, NOW + SECOND);
            let released = changes
                .events
                .contains(&Event::ChoiceReleased { account: id(2) });
            (
                served(&decision),
                decision.passed_over,
                current(&pool),
                released,
            )
        })
        .collect();
    let expected: Vec<_> = rows
        .iter()
        .map(|&(reason, _, family, advisor)| {
            let scoped =
                family == Family::Fable || advisor.is_some() || reason == Reason::CreditsRequired;
            let (how, after) = if scoped {
                (How::Diverted, chosen(2))
            } else {
                (How::Moved, auto(1))
            };
            let b = PassedOver {
                account: id(2),
                why: Why::Cannot(reason),
            };
            (Some((1, how)), vec![b], after, !scoped)
        })
        .collect();
    assert_eq!(found, expected);
}

/// "when every account is over threshold, getActiveAccount probes instead of
/// refusing", to the least used, and only within the best tier. The pool moves
/// to it.
#[test]
fn the_recheck_goes_to_the_least_used_account_of_the_best_tier() {
    let accounts = build_all(vec![
        weekly(1, 0.99, HOUR),
        weekly(2, 0.985, HOUR),
        weekly(3, 0.981, HOUR).priority(1),
    ]);
    let mut pool = pool_on(Settings::default(), Current::None, accounts);
    let now = NOW + SECOND;
    let (decision, changes) = ask(&mut pool, Family::Opus, None, now);
    let events = vec![
        Event::Moved {
            provider: ANTHROPIC,
            from: Some(id(1)),
            to: id(2),
            why: MoveWhy::Recheck,
        },
        Event::RecheckSent {
            account: id(2),
            resting: false,
        },
    ];
    let ramp = get(&pool, 2).pace().ramp_from();
    // The next recheck may go out a minute later, and not a millisecond
    // sooner.
    let next_recheck = [before(now + MINUTE, MILLISECOND), now + MINUTE].map(|at| {
        let mut later = pool.clone();
        served(&ask(&mut later, Family::Opus, None, at).0)
    });
    let found = (
        served(&decision),
        changes.events,
        current(&pool),
        next_recheck,
        ramp,
    );
    let expected = (
        Some((2, How::Recheck)),
        events,
        auto(2),
        [None, Some((2, How::Recheck))],
        Some(now),
    );
    assert_eq!(found, expected);
}

/// ("within the floor, a rate-limit hold is respected verbatim"; "after the
/// floor, a throttled account becomes a revalidation probe target") and
/// ("disabled accounts are never used as a probe target"). An account whose own
/// Fable bucket is spent takes no Fable recheck, and may take an Opus one.
#[test]
fn a_resting_account_is_rechecked_only_after_its_floor() {
    let resting = |number| {
        account(number).health(Health::Resting {
            until: NOW + HOUR,
            since: NOW,
        })
    };
    let floor = |now: Time| {
        let mut pool = pool(build_all(vec![resting(1), resting(2)]));
        let (decision, changes) = ask(&mut pool, Family::Opus, None, now);
        (served(&decision), changes.events)
    };
    let sent = vec![Event::RecheckSent {
        account: id(1),
        resting: true,
    }];
    let floors = (floor(NOW + 59 * SECOND), floor(NOW + MINUTE));
    let expected = ((None, Vec::new()), (Some((1, How::Recheck)), sent));
    assert_eq!(floors, expected);

    let over = |number| weekly(number, 0.99, HOUR);
    let mut disabled = pool(build_all(vec![over(1).disabled(), over(2).disabled()]));
    let spent = || {
        build_all(vec![
            over(1).reading(Bucket::Fable, 0.99, NOW),
            over(2).reading(Bucket::Fable, 0.5, NOW),
        ])
    };
    let picks = [
        serve(&mut disabled, Family::Opus, None, NOW + SECOND),
        serve(&mut pool(spent()), Family::Fable, None, NOW + SECOND),
        serve(&mut pool(spent()), Family::Opus, None, NOW + SECOND),
    ];
    assert_eq!(
        picks,
        [None, Some((2, How::Recheck)), Some((1, How::Recheck))]
    );
}

/// ("strict mode still pins an advisor request to the advisor-eligible
/// account") and ("an advisor request skips accounts whose advisor family
/// bucket is spent"). The proxy's cases narrow by a route; here `a` and `c`
/// have spent Fable.
#[test]
fn strict_confines_to_accounts_that_serve_the_advisor() {
    let accounts = build_all(vec![
        fable_spent(NOW + 7 * DAY),
        weekly(2, 0.2, 6 * DAY),
        weekly(3, 0.2, 4 * DAY).reading(Bucket::Fable, 0.99, NOW),
    ]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let advised: Vec<_> = (1..=5u32)
        .map(|turn| {
            serve(
                &mut pool,
                Family::Opus,
                Some(Family::Fable),
                NOW + turn * SECOND,
            )
        })
        .collect();
    let plain = serve(&mut pool, Family::Opus, None, NOW + 6 * SECOND);
    let found = (advised, plain, current(&pool));
    let expected = (
        vec![Some((2, How::Diverted)); 5],
        Some((1, How::Current)),
        auto(1),
    );
    assert_eq!(found, expected);
}

/// Section 4.9, last row, ("no eligible account still degrades to the request
/// model"; "the degrade line does not claim a route when the request model
/// finds no account either") and ("selection degrades to executor-only when no
/// account can serve the advisor model").
#[test]
fn strict_falls_back_to_the_model_alone() {
    let spent = |health: Health| {
        build_all(vec![
            fable_spent(NOW + 7 * DAY).health(health.clone()),
            weekly(2, 0.2, 6 * DAY)
                .reading(Bucket::Fable, 0.99, NOW)
                .health(health),
        ])
    };
    let routed = |served| Event::RoutedWithoutAdvisor {
        model: model(Family::Fable).id().clone(),
        served,
    };
    let pair = key(Family::Opus, Some(Family::Fable));

    let mut pool = pool_on(Settings::default(), auto(1), spent(Health::Ok));
    let (decision, changes) = ask(&mut pool, Family::Opus, Some(Family::Fable), NOW + SECOND);
    let standing = pool.standing(ANTHROPIC);
    let fallback = (
        served(&decision),
        changes.events,
        standing.served(pair),
        standing.narrowing().is_some(),
    );
    let expected = (
        Some((1, How::Current)),
        vec![routed(true)],
        Some(id(1)),
        false,
    );
    assert_eq!(fallback, expected);

    let resting = Health::Resting {
        until: NOW + HOUR,
        since: NOW,
    };
    let mut nobody = pool_on(Settings::default(), auto(1), spent(resting));
    let (decision, changes) = ask(&mut nobody, Family::Opus, Some(Family::Fable), NOW + SECOND);
    assert_eq!(
        (served(&decision), changes.events),
        (None, vec![routed(false)])
    );
}

/// ("the counts leave out accounts that cannot serve the request itself";
/// "status reports the mode and the last narrowing"): `c` is disabled, so the
/// Fable advisor is served by 1 of 2. A request that only `a` can serve, and
/// not with the advisor, finds no account eligible and leaves the record as it
/// was; an advisor that every account serves clears it.
#[test]
fn the_narrowing_counts_only_accounts_that_serve_the_request() {
    let accounts = build_all(vec![
        fable_spent(NOW + 7 * DAY),
        weekly(2, 0.2, 6 * DAY).hold(Family::Haiku, CreditsReason::NotInPlan, NOW + DAY),
        weekly(3, 0.2, 4 * DAY)
            .reading(Bucket::Fable, 0.99, NOW)
            .disabled(),
    ]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let narrowing = |pool: &Pool| {
        pool.standing(ANTHROPIC)
            .narrowing()
            .map(|n| (n.model().clone(), n.eligible(), n.of(), n.at()))
    };
    let first = NOW + SECOND;
    let _ = ask(&mut pool, Family::Opus, Some(Family::Fable), first);
    let counted = narrowing(&pool);
    let haiku = serve(
        &mut pool,
        Family::Haiku,
        Some(Family::Fable),
        first + SECOND,
    );
    let left = narrowing(&pool);
    let _ = ask(
        &mut pool,
        Family::Opus,
        Some(Family::Other),
        first + 2 * SECOND,
    );
    let found = (counted, haiku, left, narrowing(&pool));
    let record = Some((model(Family::Fable).id().clone(), 1, 2, first));
    let expected = (record.clone(), Some((1, How::Current)), record, None);
    assert_eq!(found, expected);
}

/// "prefer mode routes a narrowed advisor request like a plain one", with the
/// narrowing still recorded, and "prefer mode keeps the advisor model where it
/// narrows nothing".
#[test]
fn prefer_drops_an_advisor_that_narrows() {
    let prefer = settings(PREFER, false, true);
    let narrowed = build_all(vec![
        fable_spent(NOW + 7 * DAY),
        weekly(2, 0.2, 6 * DAY),
        weekly(3, 0.2, 4 * DAY).reading(Bucket::Fable, 0.99, NOW),
    ]);
    let (plain_key, pair) = (
        key(Family::Opus, None),
        key(Family::Opus, Some(Family::Fable)),
    );
    let mut pool = pool_on(prefer, auto(1), narrowed);
    let advised = serve(&mut pool, Family::Opus, Some(Family::Fable), NOW + SECOND);
    let plain = serve(&mut pool, Family::Opus, None, NOW + 2 * SECOND);
    let standing = pool.standing(ANTHROPIC);
    let memory = (standing.served(plain_key), standing.served(pair));
    let counts = standing.narrowing().map(|n| (n.eligible(), n.of()));
    let found = (advised, plain, memory, counts);
    let current_one = Some((1, How::Current));
    let expected = (current_one, current_one, (Some(id(1)), None), Some((1, 3)));
    assert_eq!(found, expected);

    let whole = trio(weekly(1, 0.2, 2 * DAY));
    let mut pool = pool_on(prefer, auto(1), whole);
    let advised = serve(&mut pool, Family::Opus, Some(Family::Fable), NOW + SECOND);
    let memory = pool.standing(ANTHROPIC).served(pair);
    assert_eq!((advised, memory), (current_one, Some(id(1))));
}

/// ("a Fable advisor refusal fails over without barring the executor model")
/// and: an account held for the advisor's family is left out of both passes, so
/// the pool moves off it, also when no account can serve the advisor. It still
/// serves the model with no advisor.
#[test]
fn an_advisor_credits_hold_excludes_the_account_from_both_passes() {
    let fleet = || {
        build_all(vec![
            weekly(1, 0.2, 2 * DAY).hold(Family::Fable, CreditsReason::NotInPlan, NOW + DAY),
            weekly(2, 0.2, 6 * DAY).reading(Bucket::Fable, 0.99, NOW),
        ])
    };
    let cases = [
        (STRICT, Some(Family::Fable)),
        (PREFER, Some(Family::Fable)),
        (STRICT, None),
    ];
    let found = cases.map(|(rule, advisor)| {
        let mut pool = pool_on(settings(rule, false, true), auto(1), fleet());
        let (decision, _) = ask(&mut pool, Family::Opus, advisor, NOW + SECOND);
        (served(&decision), decision.passed_over, current(&pool))
    });
    let held = vec![PassedOver {
        account: id(1),
        why: Why::Cannot(Reason::CreditsRequired),
    }];
    let ranked = vec![PassedOver {
        account: id(2),
        why: Why::Ranked,
    }];
    let moved = (Some((2, How::Moved)), held, auto(2));
    let expected = [
        moved.clone(),
        moved,
        (Some((1, How::Current)), ranked, auto(1)),
    ];
    assert_eq!(found, expected);
}

/// ("the soonest-reset fallback never resurrects a disabled account", "an
/// errored account", "an account in an `F-34(b)` fix (settled): when every
/// account is over its weekly threshold, a readingless passed 5-hour reset on
/// `x` is cleared by `advance` and does NOT falsely revive `x` while its weekly
/// window still gates it. Instead the recheck goes to the least-used usable
/// account (and blocked accounts are still skipped).
#[test]
fn a_readingless_stale_reset_does_not_revive_a_weekly_capped_account() {
    type Block = fn(Saving) -> Saving;
    let blocks: [Block; 6] = [
        |x| x,
        Saving::disabled,
        |x| x.health(error()),
        |x| x.entitlement(NOW + HOUR),
        |x| x.billing_until(NOW + HOUR),
        |x| x.hold(Family::Opus, CreditsReason::AllowanceSpent, NOW + HOUR),
    ];
    let found = blocks.map(|block| {
        let busy = weekly(1, 0.999, HOUR);
        let x = block(weekly(2, 0.99, HOUR).resets(Bucket::FiveHour, before(NOW, MINUTE)));
        let mut pool = pool_on(Settings::default(), auto(1), build_all(vec![busy, x]));
        let (decision, changes) = ask(&mut pool, Family::Opus, None, NOW + SECOND);
        assert_eq!(
            pool.account(id(2))
                .expect("account 2")
                .quota()
                .five_hour()
                .resets_at(),
            None,
            "stale readingless 5h reset must be cleared"
        );
        (served(&decision), move_why(&changes))
    });
    let skipped = (Some((1, How::Recheck)), None);
    let rechecked_x = (Some((2, How::Recheck)), Some(MoveWhy::Recheck));
    assert_eq!(
        found,
        [rechecked_x, skipped, skipped, skipped, skipped, skipped]
    );
}

/// "disabling the active account rotates away from it" and "all accounts
/// disabled → no account available", which is the pool's 429 with no eligible
/// account.
#[test]
fn disabling_the_current_account_rotates_away() {
    let accounts = build_all(vec![account(1).disabled(), account(2)]);
    let mut pool = pool_on(Settings::default(), auto(1), accounts);
    let rotated = (
        serve(&mut pool, Family::Opus, None, NOW + SECOND),
        current(&pool),
    );

    let mut none = pool_on(
        Settings::default(),
        Current::None,
        build_all(vec![account(1).disabled(), account(2).disabled()]),
    );
    let (decision, _) = ask(&mut none, Family::Opus, None, NOW + SECOND);
    let exhausted = Exhausted {
        model: Some(model(Family::Opus).id().clone()),
        code: ExhaustedCode::NoEligibleAccount,
        retry_after: 60,
        resets_at: None,
        eligible: 0,
        disabled: 2,
        cordoned: 0,
        need_login: Named::default(),
        refused: Named::default(),
        routing_down: Named::default(),
    };
    let found = (rotated, decision.answer, current(&none));
    let refused = Answer::Refuse(Reply::Exhausted(exhausted));
    assert_eq!(found, ((Some((2, How::Moved)), auto(2)), refused, auto(1)));
}

/// The rotation table of, which `fixtures/runs/run-01-rotation.json` records,
/// as section 4.10 walks it, with ("default priority (all 0) preserves the
/// existing selection"). Three accounts start with nothing known; each reply
/// states the serving account's weekly window, resetting in 2, 6 and 4 days,
/// and the reply to request 7 states `a` at 0.99. Requests are 10 ms apart.
#[test]
fn a_cold_start_tries_each_account_once() {
    let resets = [2 * DAY, 6 * DAY, 4 * DAY];
    let mut pool = pool(build_all(vec![account(1), account(2), account(3)]));
    let opus = request(Family::Opus, None);
    let mut rows = Vec::new();
    for turn in 1..=12u32 {
        let now = NOW + turn * 10 * MILLISECOND;
        let mut attempt = Attempt::new(&Settings::default());
        let row = served(&decide(&mut pool, &opus, &mut attempt, now).0);
        if let Some((number, _)) = row {
            let share = if turn == 7 { 0.99 } else { 0.2 };
            let index = usize::try_from(number - 1).unwrap();
            let reply = ok(headroom(share, NOW + resets[index]));
            let _ = hear(&mut pool, &opus, &mut attempt, number, reply, now);
        }
        rows.push(row);
    }
    let (current, moved) = (How::Current, How::Moved);
    let expected = [
        (1, current),
        (2, moved),
        (3, moved),
        (1, moved),
        (1, current),
        (1, current),
        (1, current),
        (3, moved),
        (3, current),
        (3, current),
        (3, current),
        (3, current),
    ]
    .map(Some);
    assert_eq!(rows, expected);
}

/// What a 429 for a spent Fable window states, with the shared windows
/// allowed.
fn fable_refusal() -> Head {
    let readings = Readings {
        fable: rejected(1.01, NOW + 7 * DAY),
        verdict: Some(Verdict::Rejected),
        ..headroom(0.2, NOW + 2 * DAY)
    };
    limited(readings, Some(60))
}

/// ("getActiveAccount(exclude) fails over to another account"), section 4.4,
/// design note 8.2 point 3, and run 2: a request a refusal sent off the current
/// account chooses again without it, and the pool moves, also when only `a`'s
/// Fable window was refused. The same spent Fable window, learned from a served
/// reply, only diverts Fable.
#[test]
fn a_tried_current_account_moves_the_pool() {
    let cases = [
        (Family::Fable, fable_refusal()),
        (Family::Opus, five_hour_refused(Some(60))),
    ];
    let found = cases.map(|(family, refusal)| {
        let mut pool = pool_on(Settings::default(), auto(1), trio(weekly(1, 0.2, 2 * DAY)));
        let request = request(family, None);
        let mut attempt = Attempt::new(&Settings::default());
        let first = served(&decide(&mut pool, &request, &mut attempt, NOW).0);
        let _ = hear(&mut pool, &request, &mut attempt, 1, refusal, NOW);
        let (decision, changes) = decide(&mut pool, &request, &mut attempt, NOW + SECOND);
        (first, served(&decision), current(&pool), move_why(&changes))
    });
    let moved = (
        Some((1, How::Current)),
        Some((3, How::Moved)),
        auto(3),
        Some(MoveWhy::Rotation),
    );
    assert_eq!(found, [moved; 2]);
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        trio(fable_spent(NOW + 7 * DAY)),
    );
    let diverted = serve(&mut pool, Family::Fable, None, NOW + SECOND);
    assert_eq!(
        (diverted, current(&pool)),
        (Some((3, How::Diverted)), auto(1))
    );

    // Two Fable requests go out on `a`. The reply to the first states its Fable
    // window spent, and a third request is diverted to `c`. When `a` refuses
    // the second a minute later, the pool moves to `c`, where Fable already
    // goes, so no new ramp starts; the diversion's own ramp has lapsed by then.
    let mut pool = pool_on(Settings::default(), auto(1), trio(weekly(1, 0.2, 2 * DAY)));
    let fable = request(Family::Fable, None);
    let (mut answered, mut refused) = (
        Attempt::new(&Settings::default()),
        Attempt::new(&Settings::default()),
    );
    let start = NOW + SECOND;
    for attempt in [&mut answered, &mut refused] {
        let first = served(&decide(&mut pool, &fable, attempt, start).0);
        assert_eq!(first, Some((1, How::Current)));
    }
    let spent = Readings {
        fable: allowed(0.99, NOW + 7 * DAY),
        ..headroom(0.2, NOW + 2 * DAY)
    };
    let _ = hear(&mut pool, &fable, &mut answered, 1, ok(spent), start);
    let third = serve(&mut pool, Family::Fable, None, start);
    let ramped = get(&pool, 3).pace().ramp_from();
    let later = start + MINUTE;
    let _ = hear(&mut pool, &fable, &mut refused, 1, fable_refusal(), later);
    let (decision, _) = decide(&mut pool, &fable, &mut refused, later);
    let after = get(&pool, 3).pace().ramp_from();
    let found = (third, ramped, served(&decision), after);
    let expected = (
        Some((3, How::Diverted)),
        Some(start),
        Some((3, How::Moved)),
        None,
    );
    assert_eq!(found, expected);
}

/// The rule of C2,: "a retry's exclusions shrink both sets, so its counts
/// describe that request and not the fleet". A request sent again after a
/// refusal leaves the narrowing its first choice recorded.
#[test]
fn a_retry_leaves_the_narrowing_alone() {
    let mut pool = pool_on(Settings::default(), auto(1), trio(fable_spent(NOW + DAY)));
    let advised = request(Family::Opus, Some(Family::Fable));
    let counts = |pool: &Pool| {
        let narrowing = pool.standing(ANTHROPIC).narrowing();
        narrowing.map(|n| (n.eligible(), n.of(), n.at()))
    };
    let mut attempt = Attempt::new(&Settings::default());
    let first = NOW + SECOND;
    let chosen = served(&decide(&mut pool, &advised, &mut attempt, first).0);
    assert_eq!(
        (chosen, counts(&pool)),
        (Some((3, How::Diverted)), Some((2, 3, first)))
    );
    let _ = hear(
        &mut pool,
        &advised,
        &mut attempt,
        3,
        five_hour_refused(Some(60)),
        first,
    );
    let retry = first + SECOND;
    let again = served(&decide(&mut pool, &advised, &mut attempt, retry).0);
    assert_eq!(
        (again, counts(&pool)),
        (Some((2, How::Diverted)), Some((2, 3, first)))
    );
}

/// ("probing is throttled to one account per probe interval") and ("probing
/// stays rate-limited to one per probe interval"): inside a minute nobody gets
/// the recheck, for another model or for the request whose recheck was refused.
#[test]
fn one_recheck_a_minute_for_every_model() {
    let over = |number| weekly(number, 0.99, HOUR);
    let mut pool = pool(build_all(vec![over(1), over(2)]));
    let opus = request(Family::Opus, None);
    let mut refused = Attempt::new(&Settings::default());
    let first = served(&decide(&mut pool, &opus, &mut refused, NOW).0);
    let _ = hear(
        &mut pool,
        &opus,
        &mut refused,
        1,
        five_hour_refused(Some(30)),
        NOW,
    );
    let found = [
        first,
        serve(&mut pool, Family::Fable, None, NOW + 59 * SECOND),
        served(&decide(&mut pool, &opus, &mut refused, NOW + 59 * SECOND).0),
        served(&decide(&mut pool, &opus, &mut refused, NOW + MINUTE).0),
        serve(&mut pool, Family::Fable, None, NOW + MINUTE),
    ];
    let recheck = |number| Some((number, How::Recheck));
    assert_eq!(found, [recheck(1), None, None, recheck(2), None]);
}

/// The rule of step 10: every account of the provider but the one that
/// serves appears once, in config order: as tried, with the first reason it
/// cannot serve, or as ranked. A refusal names every account.
#[test]
fn passed_over_names_every_other_account_once() {
    let opus = request(Family::Opus, None);
    let entry = |number, why| PassedOver {
        account: id(number),
        why,
    };
    let refused_then = |accounts: Vec<Saving>| {
        let mut pool = pool_on(Settings::default(), auto(1), build_all(accounts));
        let mut attempt = Attempt::new(&Settings::default());
        let _ = decide(&mut pool, &opus, &mut attempt, NOW);
        let _ = hear(
            &mut pool,
            &opus,
            &mut attempt,
            1,
            five_hour_refused(Some(60)),
            NOW,
        );
        let (decision, _) = decide(&mut pool, &opus, &mut attempt, NOW + SECOND);
        (served(&decision), decision.passed_over)
    };
    let quota = || Why::Tried(TriedWhy::Quota);
    let five = vec![
        account(1),
        account(2).disabled(),
        account(3),
        account(4),
        weekly(5, 0.99, HOUR),
    ];
    let served_by_c = vec![
        entry(1, quota()),
        entry(2, Why::Cannot(Reason::Disabled)),
        entry(4, Why::Ranked),
        entry(5, Why::Cannot(Reason::Quota)),
    ];
    assert_eq!(refused_then(five), (Some((3, How::Moved)), served_by_c));

    let resting = Health::Resting {
        until: NOW + HOUR,
        since: NOW,
    };
    let three = vec![
        account(1),
        account(2).disabled(),
        account(3).health(resting),
    ];
    let everyone = vec![
        entry(1, quota()),
        entry(2, Why::Cannot(Reason::Disabled)),
        entry(3, Why::Cannot(Reason::Resting)),
    ];
    assert_eq!(refused_then(three), (None, everyone));
}

/// One way a `switch` choice meets a request: the accounts as saved, the
/// request's model and advisor, and a reply `b` gives first, when it gives
/// one.
type SwitchCase = (
    fn(Saving, Saving) -> [Saving; 2],
    Family,
    Option<Family>,
    Option<Head>,
);

/// Section 4.8, both halves, and ("request exclusions rotate away and release
/// the manual priority preference"; "a walk that lands on the manual account
/// again keeps the choice"; "learning quota does not undo a healthy manual
/// priority preference"). `a` has the lower priority number and `b` is chosen.
/// The choice ends when the pool moves off `b`, and in no other way: a
/// diversion, a recheck that lands on `b`, a re-rank and a restart keep it.
#[test]
fn a_switch_ends_in_each_listed_way_and_in_no_other() {
    let fleet = || {
        (
            weekly(1, 0.2, 2 * DAY),
            weekly(2, 0.2, 6 * DAY).priority(10),
        )
    };
    let cases: [SwitchCase; 8] = [
        (
            |a, b| [a, b],
            Family::Opus,
            None,
            Some(five_hour_refused(Some(60))),
        ),
        (|a, b| [a, b.disabled()], Family::Opus, None, None),
        (
            |a, b| {
                [
                    a,
                    b.hold(Family::Fable, CreditsReason::NotInPlan, NOW + DAY),
                ]
            },
            Family::Opus,
            Some(Family::Fable),
            None,
        ),
        (
            |a, b| {
                let over = |saving: Saving, share| {
                    saving
                        .reading(Bucket::Weekly, share, NOW)
                        .resets(Bucket::Weekly, NOW + HOUR)
                };
                [over(a, 0.985), over(b, 0.99)]
            },
            Family::Opus,
            None,
            None,
        ),
        (
            |a, b| {
                let stale = a
                    .reading(Bucket::Weekly, 0.99, NOW)
                    .resets(Bucket::Weekly, NOW + HOUR)
                    .resets(Bucket::FiveHour, before(NOW, MINUTE));
                let spent = b
                    .reading(Bucket::Weekly, 0.99, NOW)
                    .resets(Bucket::Weekly, NOW + HOUR);
                [stale, spent]
            },
            Family::Opus,
            None,
            None,
        ),
        (
            |a, b| {
                let spent = b
                    .reading(Bucket::Fable, 0.99, NOW)
                    .resets(Bucket::Fable, NOW + DAY);
                [a, spent]
            },
            Family::Fable,
            None,
            None,
        ),
        (
            |a, b| {
                let spent = b
                    .reading(Bucket::Weekly, 0.99, NOW)
                    .resets(Bucket::Weekly, NOW + HOUR);
                [a.disabled(), spent]
            },
            Family::Opus,
            None,
            None,
        ),
        (
            |a, _| [a, account(2).priority(10)],
            Family::Opus,
            None,
            Some(ok(headroom(0.2, NOW + 6 * DAY))),
        ),
    ];
    let found = cases.map(|(shape, family, advisor, first_reply)| {
        let (a, b) = fleet();
        let accounts = build_all(shape(a, b).into());
        let mut pool = pool_on(Settings::default(), chosen(2), accounts);
        let request = request(family, advisor);
        let mut attempt = Attempt::new(&Settings::default());
        let now = NOW + SECOND;
        if let Some(reply) = first_reply {
            let first = served(&decide(&mut pool, &request, &mut attempt, now).0);
            assert_eq!(first, Some((2, How::Current)));
            let _ = hear(&mut pool, &request, &mut attempt, 2, reply, now);
        }
        let (decision, changes) = decide(&mut pool, &request, &mut attempt, now);
        let released = changes
            .events
            .contains(&Event::ChoiceReleased { account: id(2) });
        (served(&decision), current(&pool), released)
    });
    let ends = |how| (Some((1, how)), auto(1), true);
    let holds = |served| (Some(served), chosen(2), false);
    let expected = [
        ends(How::Moved),
        ends(How::Moved),
        ends(How::Moved),
        ends(How::Recheck),
        // F-34(b) fix: a readingless stale 5h reset does not falsely revive `a`;
        // `a` (better priority) takes the recheck and still ends the switch.
        ends(How::Recheck),
        holds((1, How::Diverted)),
        holds((2, How::Recheck)),
        holds((2, How::Current)),
    ];
    let (a, b) = fleet();
    let restarted = pool_on(Settings::default(), chosen(2), build_all(vec![a, b]));
    assert_eq!((found, current(&restarted)), (expected, chosen(2)));
}

/// Rule H, which the detours of `learn` call, with ("a failover hop reads the
/// advisor model the way selection did"). A 5xx from `a` states its Fable
/// window spent. Off `a`, `Strict` may only detour to `b`, the one account that
/// serves the advisor, and from `b` nowhere. `Prefer` sets the advisor aside as
/// soon as fewer accounts serve it than the request, none at all included: then
/// `c`, whose unknown weekly reset ranks first, takes the detour. No detour
/// moves the pool.
#[test]
fn a_detour_reads_the_advisor_as_selection_did() {
    let advised = request(Family::Opus, Some(Family::Fable));
    let spent = || Head::Answered {
        status: 529,
        readings: Readings {
            fable: allowed(0.99, NOW + DAY),
            ..Readings::default()
        },
    };
    let fable_spent = |number| {
        account(number)
            .reading(Bucket::Fable, 0.99, NOW)
            .resets(Bucket::Fable, NOW + DAY)
    };
    let fleet = |b: Saving| build_all(vec![account(1), b, fable_spent(3)]);
    let serves_both = || weekly(2, 0.2, DAY);

    // `a` serves the pair at first, so every case starts there.
    let detours = |rule, accounts| {
        let mut pool = pool_on(settings(rule, false, true), auto(1), accounts);
        let mut attempt = Attempt::new(&Settings::default());
        let first = served(&decide(&mut pool, &advised, &mut attempt, NOW).0);
        assert_eq!(first, Some((1, How::Current)));
        let next = hear(&mut pool, &advised, &mut attempt, 1, spent(), NOW).0;
        let detour = served(&decide(&mut pool, &advised, &mut attempt, NOW).0);
        (pool, attempt, next, detour)
    };

    let (mut pool, mut attempt, next, detour) = detours(STRICT, fleet(serves_both()));
    assert_eq!(
        (next, detour),
        (Next::Choose { after: None }, Some((2, How::Detour)))
    );
    let stays = hear(&mut pool, &advised, &mut attempt, 2, per_minute(1), NOW).0;
    assert_eq!(
        stays,
        Next::Choose {
            after: Some(SECOND)
        }
    );

    let (mut pool, mut attempt, _, detour) = detours(PREFER, fleet(serves_both()));
    assert_eq!(detour, Some((3, How::Detour)));
    let _ = hear(&mut pool, &advised, &mut attempt, 3, per_minute(1), NOW);
    let onward = served(&decide(&mut pool, &advised, &mut attempt, NOW).0);
    assert_eq!((onward, current(&pool)), (Some((2, How::Detour)), auto(1)));

    // Upstream cb5ee71 (#775): when NO account in the fleet can serve the
    // advisor, `Strict` sets the advisor aside on a failover hop as initial
    // selection does, detouring to `c` instead of relaying the 529.
    let none = || fleet(fable_spent(2).resets(Bucket::Weekly, NOW + DAY));
    let (_, _, next, strict_detour) = detours(STRICT, none());
    assert_eq!(
        (next, strict_detour),
        (Next::Choose { after: None }, Some((3, How::Detour)))
    );
    let (_, _, _, detour) = detours(PREFER, none());
    assert_eq!(detour, Some((3, How::Detour)));
}
