//! Tests of the flight, on Tokio's paused clock with no socket. A test plays
//! the proxy: it calls `next`, answers each `Step::Send` with `head`, stores an
//! end, drops the flight, and moves the clock.

use std::num::NonZeroU32;

use bytes::Bytes;
use http::HeaderMap;
use tokio::sync::mpsc;
use tug_domain::{ConversationDigest, ConversationKey, Entitlement, Exhausted, Readings};
use tug_providers::read_request;

use super::*;
use crate::testing::{
    DAY, HOUR, SECOND, START, Setup, a_week, ask, bench, credential, fable, five_hour_free, fresh,
    id, lease, refused_until, restored, served, session, settle, spawn_into, spawn_next, spent,
};

/// A hold of ten minutes.
const HOLD_10_MINUTES: &str = "[pool]\nhold_seconds = 600\n";
/// Storm ramp configured to stay at concurrency 1 for 10 seconds per step.
const SLOW_RAMP: &str = "[pool.storm_ramp]\nstep_ms = 10000\nwindow_ms = 60000\n";
/// No storm control.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";
/// The most requests held at once when `pool.max_held` is not set.
const MAX_HELD: usize = 256;

/// The time the paused clock has run since `began`.
fn since(began: tokio::time::Instant) -> Duration {
    began.elapsed()
}

/// The conversation of `key` as the pool keeps it: its requests open now.
fn open_in(core: &Core, key: &ConversationKey) -> Option<u32> {
    core.with(|state, _, _| {
        state
            .pool
            .conversations()
            .get(key)
            .map(tug_domain::Conversation::in_flight)
    })
}

/// The requests waiting for their head on account `number`.
fn slots(core: &Core, number: u64) -> u32 {
    core.with(|state, _, _| {
        state
            .pool
            .account(id(number))
            .map_or(0, |account| account.pace().waiting())
    })
}

/// The session `text`'s requests open now.
fn session_open(core: &Core, text: &str) -> Option<u32> {
    core.with(|state, _, _| state.sessions.in_flight(&session(text)))
}

/// The hold permits free.
fn permits(core: &Core) -> usize {
    core.inner().held.available_permits()
}

/// A held request against an exhausted account probes at most once per minute
/// until reset, releases its hold permit on each send, and serves at reset.
#[tokio::test(start_paused = true)]
async fn a_held_request_sends_one_recheck_a_minute_and_is_served_at_the_reset() {
    let reset = START + 330 * SECOND;
    let bench = bench(HOLD_10_MINUTES, vec![spent(1, reset)]);
    let began = tokio::time::Instant::now();
    let mut flight = bench.open(ask(Some("held")));
    let mut sends = Vec::new();
    loop {
        let sent = lease(flight.next().await);
        sends.push(since(began).as_secs());
        let now = bench.now();
        // A request that goes out is no longer held.
        assert_eq!(permits(&bench.core), MAX_HELD);
        if now < reset {
            assert_eq!(flight.head(sent, refused_until(reset, now)), After::Again);
        } else {
            assert_eq!(flight.head(sent, served()), After::Relay);
            break;
        }
    }
    assert_eq!(sends, [0, 60, 120, 180, 240, 300, 330]);
    assert_eq!(permits(&bench.core), MAX_HELD);
}

/// A held request wakes immediately when another reply reports free capacity
/// rather than waiting for the next periodic recheck interval.
#[tokio::test(start_paused = true)]
async fn a_held_request_wakes_when_another_reply_frees_an_account() {
    let reset = START + 2 * HOUR;
    let bench = bench(
        HOLD_10_MINUTES,
        vec![spent(1, reset), spent(2, reset + HOUR)],
    );
    let began = tokio::time::Instant::now();
    let mut recheck = bench.open(ask(None));
    let out = lease(recheck.next().await);
    let held = spawn_next(bench.open(ask(None)));
    settle().await;
    assert_eq!(permits(&bench.core), MAX_HELD - 1);
    tokio::time::sleep(5 * SECOND).await;
    assert!(!held.is_finished());

    let account = out.account();
    assert_eq!(recheck.head(out, five_hour_free(reset)), After::Relay);
    let (_flight, step, at) = held.await.unwrap();
    assert_eq!(lease(step).account(), account);
    assert_eq!(at - began, 5 * SECOND);
}

/// A held request whose hold budget expires returns the pool's 429 after a
/// bounded number of upstream probes.
#[tokio::test(start_paused = true)]
async fn a_hold_past_its_budget_gets_the_pools_429() {
    let bench = bench("[pool]\nhold_seconds = 6\n", vec![fresh(1), fresh(2)]);
    let began = tokio::time::Instant::now();
    let mut flight = bench.open(ask(None));
    let mut calls = 0;
    let reply = loop {
        match flight.next().await {
            Step::Send(sent) => {
                calls += 1;
                let now = bench.now();
                let _ = flight.head(sent, refused_until(now + SECOND, now));
            }
            Step::Answer(reply) => break reply,
            Step::HeldFull { .. } => panic!("refused as full"),
        }
    };
    assert!(
        matches!(reply, Reply::Exhausted(Exhausted { .. })),
        "{reply:?}"
    );
    assert!(calls <= 20, "{calls} upstream calls");
    assert!(since(began) >= 6 * SECOND, "{:?}", since(began));
}

/// With 256 requests already held, the 257th is refused with `HeldFull` and a
/// `retry_after` matching the next check. Dropping or serving a held request
/// immediately returns its permit.
#[tokio::test(start_paused = true)]
async fn the_257th_held_request_is_refused() {
    let reset = START + 2 * HOUR;
    let config = format!("{HOLD_10_MINUTES}{NO_RAMP}");
    let bench = bench(&config, vec![spent(1, reset)]);
    let mut recheck = bench.open(ask(None));
    let out = lease(recheck.next().await);
    let mut held: Vec<_> = (0..MAX_HELD)
        .map(|_| spawn_next(bench.open(ask(None))))
        .collect();
    settle().await;
    assert_eq!(permits(&bench.core), 0);

    let mut refused = bench.open(ask(None));
    match refused.next().await {
        Step::HeldFull { retry_after } => assert_eq!(retry_after, 60),
        step @ (Step::Send(_) | Step::Answer(_)) => panic!("not refused: {step:?}"),
    }
    let dropped = held.pop().unwrap();
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    assert_eq!(permits(&bench.core), 1);
    held.push(spawn_next(bench.open(ask(None))));
    settle().await;
    assert_eq!(permits(&bench.core), 0);

    assert_eq!(recheck.head(out, five_hour_free(reset)), After::Relay);
    let mut flights = Vec::new();
    for task in held {
        let (flight, step, _) = task.await.unwrap();
        let _sent = lease(step);
        flights.push(flight);
    }
    assert_eq!(permits(&bench.core), MAX_HELD);
}

/// Dropping a flight during a hold, inline wait, slot wait, or active lease
/// settles exactly once, releasing conversation, session, slot, and permit
/// accounting without affecting sibling requests on the same session.
#[tokio::test(start_paused = true)]
async fn dropping_a_flight_at_each_await_reports_once() {
    let key = ConversationKey::new(session("s"), None);
    let reset = START + 2 * HOUR;
    let cases = [
        (
            "a hold",
            format!("{HOLD_10_MINUTES}{NO_RAMP}"),
            spent(1, reset),
        ),
        (
            "the short wait",
            NO_RAMP.to_owned(),
            spent(1, START + 10 * SECOND),
        ),
        ("a wait for a slot", SLOW_RAMP.to_owned(), fresh(1)),
        ("a slot out", NO_RAMP.to_owned(), fresh(1)),
    ];
    for (case, config, account) in cases {
        let bench = Setup::new(&config, vec![account]).on(1).start();
        let mut first = bench.open(ask(Some("s")));
        let out = lease(first.next().await);
        let mut second = bench.open(ask(Some("s")));
        if case == "a slot out" {
            let _sent = lease(second.next().await);
            assert_eq!(slots(&bench.core, 1), 2, "{case}");
            drop(second);
        } else {
            let task = spawn_next(second);
            settle().await;
            assert!(!task.is_finished(), "{case}: not waiting");
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled(), "{case}");
        }
        let counts = (
            open_in(&bench.core, &key),
            session_open(&bench.core, "s"),
            slots(&bench.core, 1),
            permits(&bench.core),
        );
        assert_eq!(counts, (Some(1), Some(1), 1, MAX_HELD), "{case}");

        drop(out);
        drop(first);
        let counts = (
            open_in(&bench.core, &key),
            session_open(&bench.core, "s"),
            slots(&bench.core, 1),
        );
        assert_eq!(counts, (Some(0), Some(0), 0), "{case}");
    }
}

/// Ten concurrent requests after a pool move ramp onto the new account one at
/// a time. Each waiter is admitted as soon as a head frees a slot, even when
/// the head carries no quota readings.
#[tokio::test(start_paused = true)]
async fn ten_requests_at_a_move_are_admitted_one_at_a_time() {
    let bench = Setup::new(SLOW_RAMP, vec![spent(1, START + 2 * HOUR), fresh(2)])
        .on(1)
        .start();
    let began = tokio::time::Instant::now();
    let (to, mut from) = mpsc::unbounded_channel();
    for _ in 0..10 {
        spawn_into(bench.open(ask(None)), to.clone());
    }
    let mut sends = Vec::new();
    for _ in 0..10 {
        let (mut flight, step, at) = from.recv().await.unwrap();
        let sent = lease(step);
        assert_eq!(sent.account(), id(2));
        sends.push((at - began).as_secs());
        settle().await;
        assert!(from.is_empty(), "two out at once at {:?}", at - began);
        tokio::time::sleep(SECOND).await;
        let head = crate::testing::ok(Readings::default());
        assert_eq!(flight.head(sent, head), After::Relay);
    }
    assert_eq!(sends, (0..10).collect::<Vec<u64>>());
}

/// A 2xx completion delivered in full clears a prior entitlement denial on the
/// serving account, while redirects, refusals, stream failures, aborts, and
/// non-completion 2xx replies leave it in place.
#[tokio::test(start_paused = true)]
async fn a_completed_reply_clears_what_was_refused_before_it_was_sent() {
    let ok = StatusCode::OK;
    let ends = [
        (
            true,
            End::Completed {
                status: ok,
                usage: None,
            },
            true,
        ),
        (
            true,
            End::Completed {
                status: StatusCode::FOUND,
                usage: None,
            },
            false,
        ),
        (
            true,
            End::Refused {
                status: StatusCode::FORBIDDEN,
                error_type: None,
            },
            false,
        ),
        (
            true,
            End::FailedInStream {
                failure: StreamFailure::Overloaded,
                usage: None,
            },
            false,
        ),
        (true, End::ClientLeft { usage: None }, false),
        (true, End::UpstreamDropped { usage: None }, false),
        (
            false,
            End::Completed {
                status: ok,
                usage: None,
            },
            false,
        ),
    ];
    for (completion, end, clears) in ends {
        let lapsed = Entitlement::new(None, None, START - HOUR, NonZeroU32::MIN);
        let bench = bench("", vec![restored(1, a_week(), Some(lapsed))]);
        let (_, mut events) = bench.core.subscribe();
        let mut flight = bench.open(Opening {
            completion,
            ..ask(None)
        });
        let sent = lease(flight.next().await);
        assert_eq!(flight.head(sent, served()), After::Relay);
        flight.end(end.clone());
        drop(flight);
        let kept = bench.core.with(|state, _, _| {
            state
                .pool
                .account(id(1))
                .and_then(|account| account.entitlement().cloned())
        });
        assert_eq!(
            kept.is_none(),
            clears,
            "{end:?} on a completion: {completion}"
        );
        let cleared = std::iter::from_fn(|| events.try_recv().ok()).any(|stamped| {
            stamped.event == Event::Pool(tug_domain::Event::EntitlementCleared { account: id(1) })
        });
        assert_eq!(cleared, clears, "{end:?}");
    }
}

/// A thread continuation joins the conversation that produced its referenced
/// message within the same session only. Unknown message IDs or IDs from other
/// sessions fall back to the session key alone.
#[tokio::test(start_paused = true)]
async fn a_continue_is_filed_under_the_conversation_that_made_its_message() {
    let bench = bench("", vec![fresh(1)]);
    let digest = ConversationDigest::try_from("ToaaeKA535i2BmzYEKr5r1").unwrap();
    let message = MessageId::try_from("msg_1").unwrap();
    let create = Opening {
        thread: Thread::Create,
        digest: Some(digest),
        ..ask(Some("s"))
    };
    let mut made = bench.open(create);
    assert!(made.traces_thread());
    let sent = lease(made.next().await);
    assert_eq!(made.head(sent, served()), After::Relay);
    made.note_message(&message);
    made.end(End::Completed {
        status: StatusCode::OK,
        usage: None,
    });
    drop(made);

    let continues = |text: &str, id: &str| {
        let follows = MessageId::try_from(id).unwrap();
        Opening {
            thread: Thread::Continue(follows.clone()),
            follows: Some(follows),
            ..ask(Some(text))
        }
    };
    let filed = |opening: Opening| {
        let flight = bench.open(opening);
        (
            flight.ticket.request.conversation.clone(),
            flight.traces_thread(),
        )
    };
    let in_s = |digest| Some(ConversationKey::new(session("s"), digest));
    assert_eq!(filed(continues("s", "msg_1")), (in_s(Some(digest)), true));
    assert_eq!(
        filed(continues("s", "msg_from_before_a_restart")),
        (in_s(None), true)
    );
    let elsewhere = Some(ConversationKey::new(session("t"), None));
    assert_eq!(filed(continues("t", "msg_1")), (elsewhere, true));

    // The continue's own reply moves the thread on: the message it followed
    // is dropped, and the new one names the conversation.
    let mut next = bench.open(continues("s", "msg_1"));
    let sent = lease(next.next().await);
    assert_eq!(next.head(sent, served()), After::Relay);
    next.note_message(&MessageId::try_from("msg_2").unwrap());
    drop(next);
    assert_eq!(filed(continues("s", "msg_2")).0, in_s(Some(digest)));
    assert_eq!(filed(continues("s", "msg_1")).0, in_s(None));
    assert!(!filed(ask(Some("s"))).1);
    assert!(
        !filed(Opening {
            thread: Thread::Create,
            ..ask(None)
        })
        .1
    );
}

/// How the proxy's reading of a request becomes the flight's: the thread
/// field, and a continue whose message ID is no ID, which cannot be traced
/// and is opened as no thread with no digest.
#[test]
fn a_request_is_opened_as_its_facts_say() {
    let opening = |body: &str, class| {
        let facts =
            read_request(&HeaderMap::new(), &Bytes::copy_from_slice(body.as_bytes())).unwrap();
        Opening::of(Provider::Anthropic, &facts, class, None, None, None)
    };
    let create = opening(
        r#"{"model":"claude-fable-5","thread":{"type":"create"},"messages":[]}"#,
        PathClass::Completion,
    );
    assert_eq!(
        (
            create.thread,
            create.follows,
            create.model,
            create.completion
        ),
        (Thread::Create, None, Some(fable()), true)
    );
    let follows = MessageId::try_from("msg_1").unwrap();
    let continues = opening(
        r#"{"thread":{"type":"continue","previous_message_id":"msg_1"}}"#,
        PathClass::Telemetry,
    );
    assert_eq!(
        (
            continues.thread,
            continues.follows,
            continues.telemetry,
            continues.completion
        ),
        (
            Thread::Continue(follows.clone()),
            Some(follows),
            true,
            false
        )
    );
    let too_long = "m".repeat(200);
    let body = format!(r#"{{"thread":{{"type":"continue","previous_message_id":"{too_long}"}}}}"#);
    let untraced = opening(&body, PathClass::Pooled);
    assert_eq!((untraced.thread, untraced.follows), (Thread::None, None));
}

/// Under `event_logging = "hide"`, telemetry batches still route and track
/// conversations but are excluded from session counts and decision history.
/// Under `"show"`, they are counted normally.
#[tokio::test(start_paused = true)]
async fn a_telemetry_batch_the_activity_hides_is_routed_and_not_counted() {
    let key = ConversationKey::new(session("s"), None);
    let hide = (EventLogging::Hide, None, None);
    let serve = tug_domain::Serve {
        account: id(1),
        how: tug_domain::How::Current,
    };
    let show = (EventLogging::Show, Some(1_u64), Some(Answer::Serve(serve)));
    for (logging, counted, last) in [hide, show] {
        let word = if logging == EventLogging::Hide {
            "hide"
        } else {
            "show"
        };
        let config = format!("[proxy]\nevent_logging = \"{word}\"\n");
        let bench = bench(&config, vec![fresh(1)]);
        assert_eq!(bench.core.event_logging(), logging);
        let mut batch = bench.open(Opening {
            telemetry: true,
            completion: false,
            ..ask(Some("s"))
        });
        assert_eq!(lease(batch.next().await).account(), id(1));
        assert_eq!(open_in(&bench.core, &key), Some(1));
        let found = bench.core.with(|state, _, _| {
            let id = session("s");
            (state.sessions.requests(&id), state.sessions.last(&id))
        });
        assert_eq!(found, (counted, last), "{word}");
        drop(batch);
        assert_eq!(open_in(&bench.core, &key), Some(0));
    }
}

/// A lease carries what the proxy sends with: the account's token as it is
/// at the send, its UUID for the body's metadata, and whether a 401 on it
/// can force a renewal. The refresh of a token near its end, and an expired
/// one that could not be renewed, are tested in `login/renew/tests.rs`.
#[tokio::test(start_paused = true)]
async fn a_lease_carries_the_accounts_token_and_uuid() {
    let bench = bench("", vec![fresh(1)]);
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    assert_eq!(sent.token().expose(), "access-1");
    assert_eq!(
        sent.uuid().map(AccountUuid::as_str),
        Some("00000000-0000-0000-0000-000000000001")
    );
    assert!(sent.renewable());
}

/// A per-minute rate limit of at most 60 seconds pauses the sole account, and
/// the request sleeps out the full pause before retrying it.
#[tokio::test(start_paused = true)]
async fn a_per_minute_limit_is_slept_out_and_sent_again() {
    let bench = bench("", vec![fresh(1)]);
    let began = tokio::time::Instant::now();
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    let limited = Head::RateLimited(tug_domain::RateLimit::Limited {
        readings: Readings::default(),
        retry_after: Some(5),
    });
    assert_eq!(flight.head(sent, limited), After::Again);
    let again = lease(flight.next().await);
    assert_eq!((again.account(), since(began)), (id(1), 5 * SECOND));
}

/// A bare 429 with no headers sleeps the 2-second retry pause in full before
/// retrying the same account when no fallback exists.
#[tokio::test(start_paused = true)]
async fn a_bare_429_is_sent_again_after_two_seconds() {
    let bench = bench("", vec![fresh(1)]);
    let began = tokio::time::Instant::now();
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    let bare = Head::RateLimited(tug_domain::RateLimit::Bare { message: None });
    assert_eq!(flight.head(sent, bare), After::Again);
    let again = lease(flight.next().await);
    assert_eq!((again.account(), since(began)), (id(1), 2 * SECOND));
}

/// With hold disabled, an inline wait for a reset at most 15 seconds away runs
/// to completion without waking early on unrelated pool updates.
#[tokio::test(start_paused = true)]
async fn the_short_wait_runs_to_its_end() {
    let reset = START + 10 * SECOND;
    let bench = bench(NO_RAMP, vec![spent(1, reset)]);
    let began = tokio::time::Instant::now();
    let mut recheck = bench.open(ask(None));
    let out = lease(recheck.next().await);
    let waiting = spawn_next(bench.open(ask(None)));
    tokio::time::sleep(5 * SECOND).await;
    let now = bench.now();
    assert_eq!(recheck.head(out, refused_until(reset, now)), After::Again);
    drop(recheck);
    let (_flight, step, at) = waiting.await.unwrap();
    assert_eq!(lease(step).account(), id(1));
    assert_eq!(at - began, 10 * SECOND);
}

/// Stream head peeking is worthwhile only while a request is in flight and
/// another account could take over on failure.
#[tokio::test(start_paused = true)]
async fn a_stream_head_is_worth_reading_only_with_another_account_to_go_to() {
    for (accounts, detour) in [(vec![fresh(1), fresh(2)], true), (vec![fresh(1)], false)] {
        let bench = Setup::new("", accounts).on(1).start();
        let mut flight = bench.open(ask(None));
        assert!(!flight.has_detour());
        let _sent = lease(flight.next().await);
        assert_eq!(flight.has_detour(), detour);
    }
}

/// Held requests emitting request-local events (such as `RoutedWithoutAdvisor`)
/// do not wake one another.
#[tokio::test(start_paused = true)]
async fn two_held_requests_do_not_wake_each_other() {
    let bench = bench(HOLD_10_MINUTES, vec![spent(1, START + 2 * HOUR)]);
    let (_, mut events) = bench.core.subscribe();
    let mut recheck = bench.open(ask(None));
    let _out = lease(recheck.next().await);
    let with_advisor = || Opening {
        advisor: Some(fable()),
        ..ask(None)
    };
    let held = [
        spawn_next(bench.open(with_advisor())),
        spawn_next(bench.open(with_advisor())),
    ];
    settle().await;
    let routed = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|stamped| {
            matches!(
                stamped.event,
                Event::Pool(tug_domain::Event::RoutedWithoutAdvisor { served: false, .. })
            )
        })
        .count();
    assert_eq!(routed, 2);
    assert!(held.iter().all(|task| !task.is_finished()));
}

/// A request rejected by the proxy's own outbound queue releases its account
/// slot immediately without recording account failure or triggering rotation.
#[tokio::test(start_paused = true)]
async fn a_request_the_proxy_could_not_send_moves_no_account() {
    let mut bench = Setup::new(SLOW_RAMP, vec![fresh(1), fresh(2)])
        .on(1)
        .start();
    let _ = crate::testing::batched(&mut bench.saves);
    let began = tokio::time::Instant::now();
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    assert_eq!(slots(&bench.core, 1), 1);
    flight.unsent(sent);
    assert_eq!(slots(&bench.core, 1), 0);
    flight.end(End::Refused {
        status: StatusCode::SERVICE_UNAVAILABLE,
        error_type: None,
    });
    drop(flight);
    assert_eq!(crate::testing::batched(&mut bench.saves), []);
    let mut next = bench.open(ask(None));
    assert_eq!(lease(next.next().await).account(), id(1));
    assert_eq!(since(began), Duration::ZERO);
}

/// A lease prints its account and no token.
#[tokio::test(start_paused = true)]
async fn a_lease_and_a_flight_print_no_token() {
    let bench = bench("", vec![fresh(1)]);
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    let printed = format!("{sent:?} {flight:?}");
    assert!(
        !printed.contains("access-1") && !printed.contains("refresh-1"),
        "{printed}"
    );
    assert!(printed.contains("account: AccountId(1)"), "{printed}");
    let _ = DAY;
}

/// Tokens reported by an upstream reply count toward session totals regardless
/// of how the request ended (completed, client abort, upstream drop, or stream
/// failure), while refusals report none.
#[tokio::test(start_paused = true)]
async fn a_session_counts_the_tokens_every_end_reported() {
    let bench = bench(NO_RAMP, vec![fresh(1)]);
    let usage = |json: &[u8]| {
        let mut scanner = tug_providers::StreamScanner::json();
        scanner.feed(json);
        scanner.finish();
        scanner.usage()
    };
    let ends = [
        End::Completed {
            status: StatusCode::OK,
            usage: usage(br#"{"usage":{"input_tokens":5,"output_tokens":7}}"#),
        },
        End::ClientLeft {
            usage: usage(br#"{"usage":{"input_tokens":3}}"#),
        },
        End::UpstreamDropped {
            usage: usage(br#"{"usage":{"output_tokens":2}}"#),
        },
        End::FailedInStream {
            failure: StreamFailure::Overloaded,
            usage: usage(br#"{"usage":{"input_tokens":1}}"#),
        },
        End::Refused {
            status: StatusCode::TOO_MANY_REQUESTS,
            error_type: None,
        },
    ];
    for end in ends {
        let mut flight = bench.open(ask(Some("s")));
        let sent = lease(flight.next().await);
        assert_eq!(flight.head(sent, served()), After::Relay);
        flight.end(end);
        drop(flight);
    }
    let opus = crate::testing::opus();
    let tokens = bench
        .core
        .with(|state, _, _| state.sessions.tokens(&session("s"), opus.id()));
    assert_eq!(tokens, Some((9, 9)));
}

/// A proxy that asks for a second send without reporting the first one's
/// head gets one, and the first slot goes back rather than leaking: an
/// account keeps no slot that nothing will ever give back.
#[tokio::test(start_paused = true)]
async fn a_send_asked_for_again_gives_the_first_slot_back() {
    let bench = bench(NO_RAMP, vec![fresh(1)]);
    let mut flight = bench.open(ask(None));
    let _first = lease(flight.next().await);
    let _second = lease(flight.next().await);
    assert_eq!(slots(&bench.core, 1), 1);
    drop(flight);
    assert_eq!(slots(&bench.core, 1), 0);
}

/// An account removed while a request waited for its token's refresh sends the
/// request back to choose, with the account among those tried, and costs no
/// resend: nothing was sent.
#[tokio::test(start_paused = true)]
async fn an_account_removed_during_a_refresh_costs_no_resend() {
    let expiring = (
        id(1),
        crate::testing::credential_until(id(1), START + 4 * 60 * SECOND),
    );
    let bench = Setup::new(NO_RAMP, vec![fresh(1), fresh(2)])
        .on(1)
        .logins(vec![expiring, (id(2), credential(id(2)))])
        .start();
    // A refresh under way, which the test ends.
    let renewal = bench.core.with(|state, _, _| {
        let login = state.logins.get_mut(&id(1)).unwrap();
        login.begin(id(1), Provider::Anthropic).unwrap().0
    });
    let waiting = spawn_next(bench.open(ask(None)));
    settle().await;
    assert!(!waiting.is_finished());
    bench.core.with(|state, changed, now| {
        let remove = tug_domain::Command::Remove { account: id(1) };
        changed.absorb(tug_domain::apply(&mut state.pool, &remove, now).unwrap());
        state.logins.remove(&id(1));
    });
    renewal.done.send_replace(true);
    let (flight, step, _) = waiting.await.unwrap();
    assert_eq!(lease(step).account(), id(2));
    let attempt = format!("{:?}", flight.ticket.attempt);
    assert!(attempt.contains("resends: 0"), "{attempt}");
}

/// Deterministic zero-spurious-wakeups proof: 100 Fable requests held while
/// 50 Opus requests complete with quota-updating heads cause 0 wakeups on the
/// Fable pool channel AND 0 re-evaluations of `decide` on any held Fable
/// request. Then a Fable-only recovery wakes only the Fable scope and releases
/// all 100 held Fable requests immediately.
#[tokio::test(start_paused = true)]
async fn held_fable_requests_suffer_zero_spurious_wakeups_under_opus_traffic() {
    let reset = START + 300 * SECOND;
    let fable_spent = a_week().with_fable(crate::testing::window(0.99, reset));
    let config = format!("{HOLD_10_MINUTES}{NO_RAMP}");
    let bench = bench(&config, vec![restored(1, fable_spent, None)]);

    let ask_fable = |name: &str| Opening {
        model: Some(fable()),
        ..ask(Some(name))
    };

    // Fable's own bucket is spent, so all 100 Fable requests enter Hold at START.
    let mut held = Vec::with_capacity(100);
    for idx in 0..100 {
        held.push(spawn_next(bench.open(ask_fable(&format!("fable-{idx}")))));
    }
    settle().await;
    assert_eq!(permits(&bench.core), MAX_HELD - 100);

    let fable_wake = bench.core.changes(Provider::Anthropic, WakeScope::Fable);
    let shared_wake = bench.core.changes(Provider::Anthropic, WakeScope::Shared);
    let fable_before = *fable_wake.borrow();
    let shared_before = *shared_wake.borrow();

    // Advance clock 5s (well inside the 300s reset) so any spurious `decide()`
    // re-run on a held Fable session would stamp `START + 5s`.
    tokio::time::sleep(5 * SECOND).await;

    for idx in 0..50 {
        let mut opus_flight = bench.open(ask(Some("opus")));
        let sent = lease(opus_flight.next().await);
        let used = 0.20 + f64::from(idx) * 0.001;
        let head = crate::testing::ok(Readings {
            five_hour: crate::testing::stated(used, START + HOUR),
            weekly: crate::testing::stated(used, START + 6 * DAY),
            ..Readings::default()
        });
        assert_eq!(opus_flight.head(sent, head), After::Relay);
        opus_flight.end(End::Completed {
            status: StatusCode::OK,
            usage: None,
        });
        drop(opus_flight);
    }
    settle().await;

    assert_eq!(
        *fable_wake.borrow(),
        fable_before,
        "Opus quota updates must not bump the Fable pool wake channel"
    );
    assert_eq!(
        *shared_wake.borrow(),
        shared_before,
        "Opus quota updates must not bump the Shared pool wake channel"
    );
    assert!(
        held.iter().all(|task| !task.is_finished()),
        "all 100 Fable requests remain held"
    );
    bench.core.with(|state, _, _| {
        for idx in 0..100 {
            let sid = session(&format!("fable-{idx}"));
            let decided_at = state
                .sessions
                .live(START + 5 * SECOND)
                .find(|(id, _)| *id == &sid)
                .and_then(|(_, rec)| rec.last().map(|(at, _)| *at));
            assert_eq!(
                decided_at,
                Some(START),
                "held Fable request fable-{idx} must not have re-run decide()"
            );
        }
    });

    // Now a reply reports Fable back below threshold: ONLY Fable wakes,
    // Shared stays silent, and all 100 held Fable requests serve immediately.
    let mut recover = bench.open(ask(Some("opus")));
    let sent = lease(recover.next().await);
    let fable_free = crate::testing::ok(Readings {
        fable: crate::testing::stated(0.1, reset),
        ..Readings::default()
    });
    let at_recovery = tokio::time::Instant::now();
    assert_eq!(recover.head(sent, fable_free), After::Relay);
    assert_eq!(*fable_wake.borrow(), fable_before + 1);
    assert_eq!(
        *shared_wake.borrow(),
        shared_before,
        "Fable-only unblocking must not wake Shared waiters"
    );
    let mut served_flights = Vec::with_capacity(100);
    for task in held {
        let (flight, step, at) = task.await.unwrap();
        assert_eq!(lease(step).account(), id(1));
        assert_eq!(at, at_recovery);
        served_flights.push(flight);
    }
    assert_eq!(permits(&bench.core), MAX_HELD);
    drop(served_flights);
    drop(recover);
}

/// Removing an account wakes a request waiting in storm-ramp admission on
/// that account's per-account slot channel immediately (via closed channel)
/// instead of sleeping until the ramp window expires.
#[tokio::test(start_paused = true)]
async fn removing_an_account_immediately_wakes_requests_waiting_on_its_slot() {
    let bench = Setup::new(SLOW_RAMP, vec![fresh(1), fresh(2)])
        .on(1)
        .start();
    let mut first = bench.open(ask(None));
    let _holding_slot = lease(first.next().await);
    let began = tokio::time::Instant::now();
    let waiting = spawn_next(bench.open(ask(None)));
    settle().await;
    assert!(!waiting.is_finished(), "waiting on account 1's ramp slot");

    bench.core.with(|state, changed, now| {
        let remove = tug_domain::Command::Remove { account: id(1) };
        changed.absorb(tug_domain::apply(&mut state.pool, &remove, now).unwrap());
        state.logins.remove(&id(1));
    });
    let (_flight, step, at) = waiting.await.unwrap();
    assert_eq!(lease(step).account(), id(2));
    assert_eq!(
        at - began,
        Duration::ZERO,
        "woke immediately on closed slot channel without waiting 10s"
    );
}

/// A pooled request redirected onto the client's own credential
/// (`After::OnClientCredential`) stays excluded from `usage_ledger` and
/// `UsageRecorded`, while still closing its `RequestStarted` with a matching
/// `RequestFinished` so event-stream consumers never keep a stuck spinner.
#[tokio::test(start_paused = true)]
async fn client_credential_redirect_still_pairs_request_started_with_request_finished() {
    let bench = Setup::new(NO_RAMP, vec![fresh(1)]).on(1).start();
    let (_, mut events) = bench.core.subscribe();
    let mut flight = bench.open(Opening {
        method: Some(tug_domain::Text::new("GET").unwrap()),
        path: Some(tug_domain::Text::new("/api/oauth/test").unwrap()),
        ..ask(None)
    });
    let sent = lease(flight.next().await);
    assert_eq!(
        flight.head(
            sent,
            Head::Forbidden {
                denial: tug_domain::Denial::Scope {
                    client_credential: true,
                },
                readings: Readings::default(),
            }
        ),
        After::OnClientCredential
    );
    flight.end(End::Completed {
        status: http::StatusCode::OK,
        usage: None,
    });
    drop(flight);

    let mut received = Vec::new();
    while let Ok(stamped) = events.try_recv() {
        received.push(stamped.event.clone());
    }
    let started_id = received.iter().find_map(|e| {
        if let crate::event::Event::RequestStarted { flight_id, .. } = e {
            Some(*flight_id)
        } else {
            None
        }
    });
    let finished = received.iter().find_map(|e| {
        if let crate::event::Event::RequestFinished {
            flight_id,
            account,
            status,
            ..
        } = e
        {
            Some((*flight_id, *account, *status))
        } else {
            None
        }
    });
    assert!(started_id.is_some());
    assert_eq!(finished, Some((started_id.unwrap(), None, 200)));
    assert!(
        !received
            .iter()
            .any(|e| matches!(e, crate::event::Event::UsageRecorded { .. })),
        "client-credential redirect must not emit UsageRecorded"
    );
}
