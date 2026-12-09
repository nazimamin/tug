//! Slice 4's conversation records (section 3.8 of the design note), ported
//! from, and.

use tug_domain::{
    Attempt, Bucket, ConversationDigest, ConversationKey, Family, Head, How, MessageId, Pool,
    Readings, SessionId, Settings, Thread, advance, close, decide, note_message, open,
};

use crate::support::{
    DAY, HOUR, MILLISECOND, NOW, SECOND, account, hear, model, pool, request, served,
};

fn session(name: &str) -> SessionId {
    SessionId::try_from(name).unwrap()
}

/// The digest numbered `number`.
fn digest(number: u32) -> ConversationDigest {
    ConversationDigest::try_from(format!("{number:0>22}").as_str()).unwrap()
}

fn message(name: &str) -> MessageId {
    MessageId::try_from(name).unwrap()
}

/// A pool of one account.
fn single() -> Pool {
    pool(vec![account(1).build()])
}

/// The key a request of `session` with `thread` and `digest` is filed
/// under at `now`, closed again at once.
fn filed(
    pool: &mut Pool,
    session: &SessionId,
    thread: &Thread,
    digest: Option<ConversationDigest>,
    now: tug_domain::Time,
) -> ConversationKey {
    let key = open(pool, session, thread, digest, now);
    close(pool, &key, now);
    key
}

/// "a session is forgotten after the known (1h) idle window", "a session idle
/// past the known window is forgotten by its own next request", "a session idle
/// exactly the known window keeps its pin on its next request", "an in-flight
/// session is never expired, even past the 1h known window" and "beginRequest
/// sweeps expired sessions on the same throttle as touch".
#[test]
fn a_conversation_is_forgotten_after_an_idle_hour() {
    let mut pool = single();
    let s = session("s1");
    let opus = |key: &ConversationKey| tug_domain::Request {
        conversation: Some(key.clone()),
        ..request(Family::Opus, None)
    };
    let key = open(&mut pool, &s, &Thread::None, Some(digest(1)), NOW);
    let _ = decide(
        &mut pool,
        &opus(&key),
        &mut Attempt::new(&Settings::default()),
        NOW,
    );
    close(&mut pool, &key, NOW);
    let placed = |pool: &Pool| {
        let record = pool.conversations().get(&key).unwrap();
        let placement = record
            .placement(Bucket::Weekly)
            .map(|placed| u64::from(placed.account()));
        (record.first_seen(), placement)
    };
    assert_eq!(placed(&pool), (NOW, Some(1)));

    // Idle exactly an hour, it is found with its placement.
    let again = filed(&mut pool, &s, &Thread::None, Some(digest(1)), NOW + HOUR);
    assert_eq!((again == key, placed(&pool)), (true, (NOW, Some(1))));
    // Idle an hour and a millisecond, its own next request starts afresh.
    let late = NOW + 2 * HOUR + MILLISECOND;
    let _ = filed(&mut pool, &s, &Thread::None, Some(digest(1)), late);
    assert_eq!(placed(&pool), (late, None));

    // A request in flight keeps it however long it runs; once it ends, the
    // hour runs, and the sweep forgets it.
    let mut pool = single();
    let streaming = open(&mut pool, &s, &Thread::None, None, NOW);
    let _ = advance(&mut pool, NOW + 3 * HOUR);
    assert!(pool.conversations().get(&streaming).is_some());
    close(&mut pool, &streaming, NOW + 3 * HOUR);
    let _ = advance(&mut pool, NOW + 4 * HOUR);
    assert!(
        pool.conversations().get(&streaming).is_some(),
        "an hour exactly"
    );
    // The next sweep is a minute after that one.
    let _ = advance(&mut pool, NOW + 4 * HOUR + 60 * SECOND);
    assert!(pool.conversations().get(&streaming).is_some());
    let _ = advance(&mut pool, NOW + 4 * HOUR + 61 * SECOND);
    assert!(pool.conversations().get(&streaming).is_none());
    // Another session's request sweeps it too, on the same throttle.
    let mut pool = single();
    let _ = filed(&mut pool, &s, &Thread::None, None, NOW);
    let _ = filed(
        &mut pool,
        &session("s2"),
        &Thread::None,
        None,
        NOW + HOUR + 2 * SECOND,
    );
    assert_eq!(pool.conversations().len(), 1);
}

/// "the session map is capped: a flood of unique ids evicts the idlest
/// sessions" and "the cap never evicts a session with a request in flight".
#[test]
fn the_cap_evicts_the_idlest_and_never_one_in_flight() {
    let mut pool = single();
    let mut now = NOW;
    for index in 0..10_000 {
        let _ = filed(
            &mut pool,
            &session(&format!("flood-{index}")),
            &Thread::None,
            None,
            now,
        );
        now = now + MILLISECOND;
    }
    assert_eq!(pool.conversations().len(), 10_000);
    let more = filed(&mut pool, &session("one-more"), &Thread::None, None, now);
    let known = |pool: &Pool, name: &str| {
        let key = ConversationKey::new(session(name), None);
        pool.conversations().get(&key).is_some()
    };
    let found = [
        known(&pool, "flood-0"),
        known(&pool, "flood-1"),
        known(&pool, "one-more"),
    ];
    assert_eq!(
        (pool.conversations().len(), found),
        (10_000, [false, true, true])
    );
    assert!(pool.conversations().get(&more).is_some());

    let mut pool = single();
    let streaming = open(&mut pool, &session("streaming"), &Thread::None, None, NOW);
    let mut now = NOW + MILLISECOND;
    for index in 0..10_000 {
        let _ = filed(
            &mut pool,
            &session(&format!("flood-{index}")),
            &Thread::None,
            None,
            now,
        );
        now = now + MILLISECOND;
    }
    let kept = pool.conversations().get(&streaming).is_some();
    assert_eq!((kept, pool.conversations().len()), (true, 10_000));
}

/// ("a threaded message leads back to the conversation that produced it", "a
/// thread followed turn by turn stays with its conversation", "threads sharing
/// one conversation each keep their place", "a message id from another client
/// session leads nowhere", "a forgotten conversation takes its threads with it
/// and is not resurrected") and ("a continue the proxy cannot place is filed
/// under its session alone").
#[test]
fn a_continue_is_filed_under_the_conversation_that_produced_its_message() {
    let mut pool = single();
    let s = session("S");
    let key = filed(&mut pool, &s, &Thread::Create, Some(digest(1)), NOW);
    note_message(&mut pool, &key, message("msg_1"), None, NOW);
    let unplaced = ConversationKey::new(s.clone(), None);
    let continued = |pool: &mut Pool, id: &str| {
        let thread = Thread::Continue(message(id));
        // The digest of a continue's own body is not used.
        filed(pool, &s, &thread, Some(digest(9)), NOW)
    };
    assert_eq!(continued(&mut pool, "msg_1"), key);
    assert_eq!(continued(&mut pool, "msg_unknown"), unplaced);

    // Turn by turn: a continue moves its thread to the new message.
    note_message(
        &mut pool,
        &key,
        message("msg_2"),
        Some(&message("msg_1")),
        NOW,
    );
    note_message(
        &mut pool,
        &key,
        message("msg_3"),
        Some(&message("msg_2")),
        NOW,
    );
    let turns = ["msg_3", "msg_1"].map(|id| continued(&mut pool, id));
    assert_eq!(turns, [key.clone(), unplaced.clone()]);

    // Two threads of one conversation: a parent and its fork.
    for (new, follows) in [
        ("parent1", None),
        ("fork1", None),
        ("parent2", Some("parent1")),
        ("fork2", Some("fork1")),
    ] {
        let follows = follows.map(message);
        note_message(&mut pool, &key, message(new), follows.as_ref(), NOW);
    }
    let threads = ["parent2", "fork2"].map(|id| continued(&mut pool, id));
    assert_eq!(threads, [key.clone(), key.clone()]);

    // The walk never leaves the session.
    let other = filed(
        &mut pool,
        &session("OTHER"),
        &Thread::Continue(message("fork2")),
        None,
        NOW,
    );
    assert_eq!(other, ConversationKey::new(session("OTHER"), None));

    // Forgotten after an idle hour, with its threads, and not brought back.
    let late = NOW + HOUR + SECOND;
    let thread = Thread::Continue(message("fork2"));
    let lost = filed(&mut pool, &s, &thread, None, late);
    assert_eq!((lost, pool.conversations().get(&key)), (unplaced, None));
    note_message(&mut pool, &key, message("msg_4"), None, late);
    assert_eq!(
        pool.conversations().get(&key),
        None,
        "a message creates no record"
    );
}

/// "a conversation holds a bounded number of thread messages, newest kept".
#[test]
fn threads_are_bounded_and_the_newest_are_kept() {
    let mut pool = single();
    let s = session("S");
    let key = filed(&mut pool, &s, &Thread::Create, Some(digest(1)), NOW);
    for index in 0..=32 {
        note_message(&mut pool, &key, message(&format!("msg_{index}")), None, NOW);
    }
    let owners = ["msg_0", "msg_1", "msg_32"].map(|id| {
        let thread = Thread::Continue(message(id));
        filed(&mut pool, &s, &thread, None, NOW).digest()
    });
    assert_eq!(owners, [None, Some(digest(1)), Some(digest(1))]);
}

/// ("with distribution off, conversations route exactly as before", "a request
/// that names no conversation still pins by session"): with spreading off a
/// conversation is placed where its requests go, each weekly bucket apart, and
/// a detour is placed too; closing the last open request stamps the newest
/// placement.
#[test]
fn a_served_attempt_records_its_placement_by_weekly_bucket() {
    let weekly = |number: u64, days: u32| {
        account(number)
            .reading(Bucket::Weekly, 0.2, NOW)
            .resets(Bucket::Weekly, NOW + days * DAY)
    };
    let fable_spent = weekly(1, 2).reading(Bucket::Fable, 0.99, NOW);
    let mut pool = pool(vec![
        fable_spent.build(),
        weekly(2, 6).build(),
        weekly(3, 4).build(),
    ]);
    let s = session("S");
    let key = open(&mut pool, &s, &Thread::None, None, NOW);
    let of = |family| tug_domain::Request {
        conversation: Some(key.clone()),
        ..request(family, None)
    };
    let (opus, fable) = (of(Family::Opus), of(Family::Fable));
    let fresh = || Attempt::new(&Settings::default());
    let first =
        [&opus, &fable].map(|request| served(&decide(&mut pool, request, &mut fresh(), NOW).0));
    assert_eq!(first, [Some((1, How::Current)), Some((3, How::Diverted))]);

    // A 5xx on `a` detours the next Opus request, and the detour is placed.
    let later = NOW + SECOND;
    let mut attempt = fresh();
    let _ = decide(&mut pool, &opus, &mut attempt, later);
    let failed = Head::Answered {
        status: 529,
        readings: Readings::default(),
    };
    let _ = hear(&mut pool, &opus, &mut attempt, 1, failed, later);
    let detour = served(&decide(&mut pool, &opus, &mut attempt, later).0);
    assert_eq!(detour, Some((3, How::Detour)));

    let record = pool.conversations().get(&key).unwrap();
    let placed = |bucket| {
        record
            .placement(bucket)
            .map(|placed| (u64::from(placed.account()), placed.at()))
    };
    let found = (
        record.attempts(),
        record.model(),
        placed(Bucket::Weekly),
        placed(Bucket::Fable),
        placed(Bucket::Sonnet),
    );
    let opus_model = model(Family::Opus);
    let expected = (
        4,
        Some(opus_model.id()),
        Some((3, later)),
        Some((3, NOW)),
        None,
    );
    assert_eq!(found, expected);

    let end = NOW + 2 * SECOND;
    close(&mut pool, &key, end);
    let record = pool.conversations().get(&key).unwrap();
    let stamps = [Bucket::Weekly, Bucket::Fable]
        .map(|bucket| record.placement(bucket).map(|placed| placed.at()));
    let ended = (
        record.in_flight(),
        record.last_seen(),
        stamps,
        record.is_active(end + 2 * 60 * SECOND),
    );
    assert_eq!(ended, (0, end, [Some(end), Some(NOW)], true));
    assert!(!record.is_active(end + 2 * 60 * SECOND + MILLISECOND));
}
