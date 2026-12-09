//! The four scenarios of part A (section 7.1 of the design note), named for the
//! owner's scenarios. Each drives the loop of section 4 with a scripted
//! upstream and a clock the test moves.

use std::time::Duration;

use tug_domain::{
    Admit, Answer, Attempt, Bucket, ConversationKey, Event, ExhaustedCode, Family, Head, Outcome,
    Pool, Readings, Reply, Request, SessionId, Settings, Stated, Thread, Time, Verdict, WaitKind,
    admit, close, decide, learn, open,
};

use crate::support::{
    DAY, Ending, HOUR, NOW, SECOND, STEP, Upstream, allowed, auto, build_all, called, current,
    drive, five_hour_refused, get, id, ok, pool_on, served, weekly,
};

/// The setup of section 4: `a`, `b` and `c`, whose weekly windows reset in
/// 2, 6 and 4 days, on `a`, with a hold of `hold`.
fn section_four(hold: Duration) -> Pool {
    let hold = u32::try_from(hold.as_secs()).unwrap();
    let settings = Settings::default().with_hold_seconds(hold);
    pool_on(
        settings,
        auto(1),
        build_all(vec![
            weekly(1, 0.2, 2 * DAY),
            weekly(2, 0.2, 6 * DAY),
            weekly(3, 0.2, 4 * DAY),
        ]),
    )
}

/// When each account's weekly window resets.
fn weekly_reset(number: u64) -> Time {
    NOW + [2, 6, 4][usize::try_from(number - 1).unwrap()] * DAY
}

/// A served reply that states `account`'s weekly window at `weekly`, and
/// for a Fable request its Fable window at `fable`.
fn served_reply(number: u64, weekly: f64, fable: Option<f64>) -> Head {
    let fable = fable.map_or(Stated::default(), |used| {
        allowed(used, weekly_reset(number))
    });
    ok(Readings {
        five_hour: allowed(0.05, NOW + 3 * HOUR),
        weekly: allowed(weekly, weekly_reset(number)),
        fable,
        verdict: Some(Verdict::Allowed),
        names_five_hour: true,
        ..Readings::default()
    })
}

/// A request of `family` in the conversation `key`.
fn in_conversation(family: Family, key: &ConversationKey) -> Request {
    Request {
        conversation: Some(key.clone()),
        ..crate::support::request(family, None)
    }
}

/// The session of the scenarios.
fn session() -> SessionId {
    SessionId::try_from("session-1").unwrap()
}

/// One client request of the session, of `family`, opened and closed around
/// the loop, with `upstream` answering it.
fn send(
    pool: &mut Pool,
    family: Family,
    now: &mut Time,
    upstream: &mut dyn FnMut(u64, Time) -> Upstream,
) -> (crate::support::Run, ConversationKey) {
    let key = open(pool, &session(), &Thread::None, None, *now);
    let run = drive(pool, &in_conversation(family, &key), now, upstream);
    close(pool, &key, *now);
    (run, key)
}

/// A1. One session sends Opus requests. A reply states the current account
/// at 0.99, and the next request is served by another account. Later a
/// served account answers a 429 with a rejected 5-hour window, and the same
/// request is served by a third. Every request ends in a 200, and no reply
/// from the pool reaches the client.
#[test]
fn a1_a_session_keeps_being_served() {
    let mut pool = section_four(Duration::ZERO);
    let mut now = NOW;
    let mut endings = Vec::new();
    // What each request's upstream does: `a`'s second reply states 0.99,
    // and `c` refuses the fourth request's 5-hour window.
    for number in 1..=5 {
        let mut upstream = |account: u64, _: Time| {
            Upstream::Answers(match (number, account) {
                (2, 1) => served_reply(1, 0.99, None),
                (4, 3) => five_hour_refused(Some(60)),
                (_, account) => served_reply(account, 0.2, None),
            })
        };
        let (run, _) = send(&mut pool, Family::Opus, &mut now, &mut upstream);
        endings.push((called(&run), run.ending));
        now = now + SECOND;
    }
    let relayed = |calls: Vec<u64>, by: u64| (calls, Ending::Relayed(by));
    let expected = vec![
        relayed(vec![1], 1),
        relayed(vec![1], 1),
        relayed(vec![3], 3),
        relayed(vec![3, 2], 2),
        relayed(vec![2], 2),
    ];
    assert_eq!(endings, expected);
}

/// A2. One session alternates Fable and Opus. A served Fable reply states
/// the current account's Fable bucket over the threshold. From then on its
/// Fable requests are served by another account and its Opus requests by
/// the current one, `Pool::current` never changes, and the conversation's
/// placements name two accounts, one for each bucket.
#[test]
fn a2_fable_is_diverted_while_opus_stays() {
    let mut pool = section_four(Duration::ZERO);
    let mut now = NOW;
    let mut found = Vec::new();
    let mut key = None;
    for (turn, family) in [Family::Fable, Family::Opus]
        .repeat(3)
        .into_iter()
        .enumerate()
    {
        let fable = family == Family::Fable;
        let mut upstream = |account: u64, _: Time| {
            let spent = account == 1 && fable;
            let reading = fable.then_some(if spent { 0.99 } else { 0.2 });
            Upstream::Answers(served_reply(account, 0.2, reading))
        };
        let (run, opened) = send(&mut pool, family, &mut now, &mut upstream);
        found.push((turn, called(&run), current(&pool)));
        key = Some(opened);
        now = now + SECOND;
    }
    let expected: Vec<_> = [1, 1, 3, 1, 3, 1]
        .into_iter()
        .enumerate()
        .map(|(turn, by)| (turn, vec![by], auto(1)))
        .collect();
    assert_eq!(found, expected);
    let record = pool.conversations().get(&key.unwrap()).unwrap();
    let placed = [Bucket::Weekly, Bucket::Fable].map(|bucket| {
        record
            .placement(bucket)
            .map(|placed| u64::from(placed.account()))
    });
    assert_eq!(placed, [Some(1), Some(3)]);
}

/// A3. Every account's Fable bucket is over the threshold, the soonest
/// Fable reset two hours ahead. With `hold` 30 s a Fable request gets
/// `Wait` and, after 30 s on the test's clock, `Reply::Exhausted` whose
/// `retry_after` and `resets_at` are that reset. An Opus request in between
/// is served. A second run moves the clock past the reset during the hold
/// and the request is served.
#[test]
fn a3_spent_for_a_model_means_wait_then_a_refusal_that_names_the_reset() {
    let spent = |number: u64, reset: Time| {
        weekly(number, 0.2, 6 * DAY)
            .reading(Bucket::Fable, 0.99, NOW)
            .resets(Bucket::Fable, reset)
    };
    let hold = 30 * SECOND;
    let pool_with = |soonest: Time| {
        let hold = u32::try_from(hold.as_secs()).unwrap();
        let settings = Settings::default().with_hold_seconds(hold);
        pool_on(
            settings,
            auto(1),
            build_all(vec![spent(1, soonest), spent(2, NOW + 3 * HOUR)]),
        )
    };
    let fable = crate::support::request(Family::Fable, None);
    let opus = crate::support::request(Family::Opus, None);
    let reset = NOW + 2 * HOUR;
    let mut pool = pool_with(reset);
    let mut attempt = Attempt::new(pool.settings());
    let (first, _) = decide(&mut pool, &fable, &mut attempt, NOW);
    let wait = Answer::Wait {
        until: NOW + hold,
        kind: WaitKind::Hold,
    };
    assert_eq!(first.answer, wait);

    let mut now = NOW + 10 * SECOND;
    let mut serving = |account: u64, _: Time| Upstream::Answers(served_reply(account, 0.2, None));
    let between = drive(&mut pool, &opus, &mut now, &mut serving);
    assert_eq!(between.ending, Ending::Relayed(1));

    let (last, _) = decide(&mut pool, &fable, &mut attempt, NOW + hold);
    let Answer::Refuse(Reply::Exhausted(answer)) = last.answer else {
        panic!("not the pool's 429: {:?}", last.answer);
    };
    let left = u32::try_from((reset - (NOW + hold)).as_secs()).unwrap();
    let found = (answer.code, answer.retry_after, answer.resets_at);
    assert_eq!(found, (ExhaustedCode::PoolExhausted, left, Some(reset)));

    // The reset comes 20 s into the hold, and the request is served then.
    let soon = NOW + 20 * SECOND;
    let mut pool = pool_with(soon);
    let mut now = NOW;
    let run = drive(&mut pool, &fable, &mut now, &mut serving);
    assert_eq!(
        (run.calls, run.ending),
        (vec![(1, soon)], Ending::Relayed(1))
    );
}

/// Asks `admit` at `moment` for each of `waiting` on `c`, in order, moves those it
/// lets out to `admitted`, and returns those that still wait.
fn admit_all(
    pool: &mut Pool,
    request: &Request,
    waiting: Vec<Attempt>,
    moment: Time,
    admitted: &mut Vec<(Attempt, tug_domain::Sent)>,
) -> Vec<Attempt> {
    let mut still = Vec::new();
    for mut attempt in waiting {
        match admit(pool, request, &mut attempt, id(3), moment).0 {
            Admit::Go(sent) => admitted.push((attempt, sent)),
            Admit::Wait { .. } => still.push(attempt),
            Admit::Choose => panic!("sent back"),
        }
    }
    still
}

/// A4. Ten attempts call `decide` at the same `now`, just after a reply put
/// the current account over its threshold. All ten get the same new account
/// and `current` moves once. Ten `admit` calls at that `now` give one `Go`
/// and nine `Wait`. Stepping the clock 250 ms at a time admits one more each
/// step, and freeing a slot admits one at once.
#[test]
fn a4_ten_requests_at_a_move_get_one_account_one_at_a_time() {
    let mut pool = section_four(Duration::ZERO);
    let opus = crate::support::request(Family::Opus, None);
    let mut first = Attempt::new(&Settings::default());
    let _ = decide(&mut pool, &opus, &mut first, NOW);
    let _ = crate::support::hear(
        &mut pool,
        &opus,
        &mut first,
        1,
        served_reply(1, 0.99, None),
        NOW,
    );

    let at = NOW + SECOND;
    let mut attempts: Vec<Attempt> = (0..10)
        .map(|_| Attempt::new(&Settings::default()))
        .collect();
    let mut moves = 0;
    let mut chosen = Vec::new();
    for attempt in &mut attempts {
        let (decision, changes) = decide(&mut pool, &opus, attempt, at);
        moves += changes
            .events
            .iter()
            .filter(|event| matches!(event, Event::Moved { .. }))
            .count();
        chosen.push(served(&decision).map(|(account, _)| account));
    }
    assert_eq!(
        (chosen, moves, current(&pool)),
        (vec![Some(3); 10], 1, auto(3))
    );

    let mut admitted = Vec::new();
    let mut waiting = Vec::new();
    for mut attempt in attempts {
        match admit(&mut pool, &opus, &mut attempt, id(3), at).0 {
            Admit::Go(sent) => admitted.push((attempt, sent)),
            Admit::Wait { until } => waiting.push((attempt, until)),
            Admit::Choose => panic!("sent back"),
        }
    }
    let wakes: Vec<Time> = waiting.iter().map(|(_, until)| *until).collect();
    assert_eq!((admitted.len(), wakes), (1, vec![at + STEP; 9]));

    // Each step lets one more out, in the order they ask.
    let mut waiting: Vec<Attempt> = waiting.into_iter().map(|(attempt, _)| attempt).collect();
    let mut steps = Vec::new();
    for step in 1..=3 {
        let moment = at + step * STEP;
        let before = admitted.len();
        waiting = admit_all(&mut pool, &opus, waiting, moment, &mut admitted);
        steps.push(admitted.len() - before);
    }
    let pace = get(&pool, 3).pace().waiting();
    assert_eq!((steps, waiting.len(), pace), (vec![1, 1, 1], 6, 4));

    // A head that frees a slot admits one more at once.
    let moment = at + 3 * STEP;
    let (mut attempt, sent) = admitted.pop().unwrap();
    let head = served_reply(3, 0.2, None);
    let _ = learn(
        &mut pool,
        &opus,
        &mut attempt,
        Outcome::Head { sent, head },
        moment,
    );
    let freed = admit(&mut pool, &opus, &mut waiting[0], id(3), moment).0;
    assert!(matches!(freed, Admit::Go(_)), "{freed:?}");
}
