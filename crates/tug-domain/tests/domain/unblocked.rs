//! `Changes::unblocked`: every unblocking transition (including the five that
//! emit no `Event`) reports its scope (`shared` vs `fable`), and routine
//! under-threshold or still-blocked updates leave `unblocked` clear.

use std::time::Duration;

use tug_domain::{
    AccountName, AccountSettings, AccountThresholds, AdvisorEligibility, Bucket, Command,
    CreditsReason, CreditsScope, Event, Family, Head, Health, NewAccount, Next, Outcome, Plan,
    Pool, Provider, Ramp, Readings, Record, Reload, Restored, Settings, Stated, Text, Thresholds,
    Unblocked, Verdict, advance, apply, learn,
};

use crate::support::{
    DAY, HOUR, MILLISECOND, MINUTE, NOW, SECOND, account, allowed, auto, before, build_all, error,
    five_hour_refused, fresh, get, headroom, hear, id, model, ok, out_of_resends, pool, pool_on,
    pool_with, ratio, request, sent,
};

const SHARED: Unblocked = Unblocked::SHARED;
const FABLE_ONLY: Unblocked = Unblocked::FABLE;
const NONE: Unblocked = Unblocked::NONE;

/// Silent transition 1: `advance` clearing an expired Fable window emits no
/// event, writes `Record::Quota`, and unblocks Fable only (not shared).
#[test]
fn silent_advance_fable_expiry_marks_fable_only() {
    let reset = NOW + 10 * MINUTE;
    let mut pool = pool(vec![
        account(1)
            .reading(Bucket::FiveHour, 0.2, NOW)
            .resets(Bucket::FiveHour, NOW + 5 * HOUR)
            .reading(Bucket::Weekly, 0.3, NOW)
            .resets(Bucket::Weekly, NOW + 7 * DAY)
            .reading(Bucket::Fable, 0.99, NOW)
            .resets(Bucket::Fable, reset)
            .build(),
    ]);

    let early = advance(&mut pool, before(reset, MILLISECOND)).unblocked;
    let at_reset = advance(&mut pool, reset);
    let again = advance(&mut pool, reset).unblocked;
    assert_eq!(
        (
            early,
            at_reset.events.is_empty(),
            matches!(at_reset.records.as_slice(), [Record::Quota { .. }]),
            at_reset.unblocked,
            again,
        ),
        (NONE, true, true, FABLE_ONLY, NONE)
    );
}

/// Silent transition 2: `advance` clearing an expired entitlement cooldown
/// emits no event, writes `Record::Rests`, and unblocks shared (+ Fable).
#[test]
fn silent_advance_entitlement_cooldown_expiry_marks_shared() {
    let until = NOW + 5 * MINUTE;
    let mut pool = pool(vec![account(1).entitlement(until).build()]);

    let early = advance(&mut pool, before(until, MILLISECOND)).unblocked;
    let at_end = advance(&mut pool, until);
    let again = advance(&mut pool, until).unblocked;
    assert_eq!(
        (
            early,
            at_end.events.is_empty(),
            matches!(at_end.records.as_slice(), [Record::Rests { .. }]),
            at_end.unblocked,
            again,
        ),
        (NONE, true, true, SHARED, NONE)
    );
}

/// Silent transition 3: `advance` clearing an expired billing cooldown emits
/// no event, writes `Record::Rests`, and unblocks shared (+ Fable).
#[test]
fn silent_advance_billing_cooldown_expiry_marks_shared() {
    let until = NOW + 5 * MINUTE;
    let mut pool = pool(vec![account(1).billing_until(until).build()]);

    let early = advance(&mut pool, before(until, MILLISECOND)).unblocked;
    let at_end = advance(&mut pool, until);
    let again = advance(&mut pool, until).unblocked;
    assert_eq!(
        (
            early,
            at_end.events.is_empty(),
            matches!(at_end.records.as_slice(), [Record::Rests { .. }]),
            at_end.unblocked,
            again,
        ),
        (NONE, true, true, SHARED, NONE)
    );
}

/// Non-silent `advance` transitions: shared 5h/weekly resets, rest expiry,
/// stale Fable vs stale verdicts, and Fable-only vs shared credits holds.
#[test]
fn advance_windows_rest_and_stale_readings_set_matching_scope() {
    let due = NOW + HOUR;
    let stale = NOW + 30 * MINUTE;

    let mut five_hour = pool(vec![
        account(1)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, due)
            .build(),
    ]);
    let mut weekly = pool(vec![
        account(1)
            .reading(Bucket::Weekly, 0.99, NOW)
            .resets(Bucket::Weekly, due)
            .build(),
    ]);
    let mut resting = pool(vec![
        account(1)
            .health(Health::Resting {
                until: due,
                since: NOW,
            })
            .build(),
    ]);
    let mut stale_fable = pool(vec![
        account(1)
            .reading(Bucket::Fable, 0.99, NOW)
            .resets(Bucket::Fable, NOW + 7 * DAY)
            .build(),
    ]);
    let mut stale_rejected = pool(vec![account(1).verdict(Verdict::Rejected, NOW).build()]);

    let got = [
        advance(&mut five_hour, due).unblocked,
        advance(&mut weekly, due).unblocked,
        advance(&mut resting, due).unblocked,
        advance(&mut stale_fable, stale).unblocked,
        advance(&mut stale_rejected, stale).unblocked,
    ];
    assert_eq!(got, [SHARED, SHARED, SHARED, FABLE_ONLY, SHARED]);

    let non_blocking = [Verdict::Allowed, Verdict::AllowedWarning, Verdict::Unknown].map(|v| {
        let mut p = pool(vec![account(1).verdict(v, NOW).build()]);
        let changes = advance(&mut p, stale);
        (changes.events, changes.unblocked)
    });
    assert_eq!(
        non_blocking,
        [
            (vec![Event::VerdictStale { account: id(1) }], NONE),
            (vec![Event::VerdictStale { account: id(1) }], NONE),
            (vec![Event::VerdictStale { account: id(1) }], NONE),
        ]
    );
}

/// `advance` credits hold expiry marks Fable-only for a Fable hold and shared
/// for every other family or exact-model hold.
#[test]
fn advance_credits_hold_expiry_separates_fable_from_shared() {
    let due = NOW + HOUR;
    let got = [
        Family::Fable,
        Family::Opus,
        Family::Sonnet,
        Family::Haiku,
        Family::Other,
    ]
    .map(|family| {
        let mut p = pool(vec![
            account(1)
                .hold(family, CreditsReason::AllowanceSpent, due)
                .build(),
        ]);
        advance(&mut p, due).unblocked
    });
    assert_eq!(got, [FABLE_ONLY, SHARED, SHARED, SHARED, SHARED]);
}

/// A plan with no 5-hour window clearing a stray 5-hour reading without a
/// reset marks shared only when that reading was actually gating.
#[test]
fn advance_unmetered_five_hour_stray_reading_unblocks_only_when_gating() {
    let run = |reading: f64| {
        let acct = account(1)
            .five_hour_stated(Some(false))
            .reading(Bucket::FiveHour, reading, NOW)
            .resets(Bucket::Weekly, NOW + DAY)
            .build();
        Pool::new(
            Settings::default(),
            vec![acct],
            [Restored::default(); Provider::COUNT],
            NOW,
        )
        .unwrap()
        .1
        .unblocked
    };
    assert_eq!((run(0.99), run(0.2)), (SHARED, NONE));
}

/// Silent transition 4 (shared): `learn` quota header updates dropping 5h,
/// weekly, or `Verdict::Rejected` below threshold emit no event and mark
/// shared (+ Fable), including with per-account thresholds.
#[test]
fn silent_learn_shared_quota_and_verdict_drops_mark_shared() {
    let opus = request(Family::Opus, None);
    let reply_at = NOW + SECOND;

    let run = |saving: crate::support::Saving, weekly: f64| {
        let mut p = pool_on(Settings::default(), auto(1), build_all(vec![saving]));
        let (_, changes) = hear(
            &mut p,
            &opus,
            &mut fresh(),
            1,
            ok(headroom(weekly, NOW + 7 * DAY)),
            reply_at,
        );
        (
            changes.events.is_empty(),
            matches!(changes.records.as_slice(), [Record::Quota { .. }]),
            changes.unblocked,
        )
    };

    let five_hour_drop = run(
        account(1)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, NOW + 5 * HOUR)
            .reading(Bucket::Weekly, 0.2, NOW)
            .resets(Bucket::Weekly, NOW + 7 * DAY),
        0.2,
    );
    let weekly_drop = run(
        account(1)
            .reading(Bucket::FiveHour, 0.1, NOW)
            .resets(Bucket::FiveHour, NOW + 5 * HOUR)
            .reading(Bucket::Weekly, 0.98, NOW)
            .resets(Bucket::Weekly, NOW + 7 * DAY),
        0.15,
    );
    let verdict_drop = run(
        account(1)
            .reading(Bucket::FiveHour, 0.2, NOW)
            .reading(Bucket::Weekly, 0.2, NOW)
            .verdict(Verdict::Rejected, NOW),
        0.2,
    );
    let custom_threshold_drop = run(
        account(1)
            .thresholds(AccountThresholds::All(ratio(0.8)))
            .reading(Bucket::Weekly, 0.85, NOW)
            .resets(Bucket::Weekly, NOW + 7 * DAY),
        0.7,
    );

    assert_eq!(
        [
            five_hour_drop,
            weekly_drop,
            verdict_drop,
            custom_threshold_drop
        ],
        [(true, true, SHARED); 4]
    );
}

/// Silent transition 4 (Fable-only and still-blocked guards): dropping only
/// Fable below threshold marks Fable-only; dropping one bucket while another
/// still gates leaves `unblocked` clear.
#[test]
fn silent_learn_fable_only_drop_and_still_blocked_guards() {
    let fable = request(Family::Fable, None);
    let opus = request(Family::Opus, None);
    let reply_at = NOW + SECOND;

    let mut fable_pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1)
                .reading(Bucket::FiveHour, 0.2, NOW)
                .resets(Bucket::FiveHour, NOW + 5 * HOUR)
                .reading(Bucket::Weekly, 0.3, NOW)
                .resets(Bucket::Weekly, NOW + 7 * DAY)
                .reading(Bucket::Fable, 0.99, NOW)
                .resets(Bucket::Fable, NOW + 7 * DAY),
        ]),
    );
    let fable_ok = Readings {
        fable: allowed(0.1, NOW + 7 * DAY),
        ..headroom(0.3, NOW + 7 * DAY)
    };
    let (_, fable_drop) = hear(
        &mut fable_pool,
        &fable,
        &mut fresh(),
        1,
        ok(fable_ok),
        reply_at,
    );

    // 5h drops 0.99 -> 0.10 while weekly stays 0.99: still blocked.
    let mut both_over = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1)
                .reading(Bucket::FiveHour, 0.99, NOW)
                .resets(Bucket::FiveHour, NOW + 5 * HOUR)
                .reading(Bucket::Weekly, 0.99, NOW)
                .resets(Bucket::Weekly, NOW + 7 * DAY),
        ]),
    );
    let (_, weekly_still_over) = hear(
        &mut both_over,
        &opus,
        &mut fresh(),
        1,
        ok(headroom(0.99, NOW + 7 * DAY)),
        reply_at,
    );

    // 5h drops 0.99 -> 0.10 while fresh Verdict::Rejected stays: still blocked.
    let mut verdict_kept = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1)
                .reading(Bucket::FiveHour, 0.99, NOW)
                .resets(Bucket::FiveHour, NOW + 5 * HOUR)
                .verdict(Verdict::Rejected, NOW),
        ]),
    );
    let no_verdict = Readings {
        five_hour: allowed(0.1, NOW + 5 * HOUR),
        weekly: Stated::default(),
        fable: Stated::default(),
        verdict: None,
        names_five_hour: true,
        ..Readings::default()
    };
    let (_, verdict_still_rejected) = hear(
        &mut verdict_kept,
        &opus,
        &mut fresh(),
        1,
        ok(no_verdict),
        reply_at,
    );

    // Fable drops 0.99 -> 0.10 while shared weekly stays 0.99: still blocked.
    let mut shared_over = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1)
                .reading(Bucket::Weekly, 0.99, NOW)
                .resets(Bucket::Weekly, NOW + 7 * DAY)
                .reading(Bucket::Fable, 0.99, NOW)
                .resets(Bucket::Fable, NOW + 7 * DAY),
        ]),
    );
    let fable_low_shared_high = Readings {
        fable: allowed(0.1, NOW + 7 * DAY),
        ..headroom(0.99, NOW + 7 * DAY)
    };
    let (_, shared_still_over) = hear(
        &mut shared_over,
        &fable,
        &mut fresh(),
        1,
        ok(fable_low_shared_high),
        reply_at,
    );

    // Advisor case: weekly between Fable threshold (0.80) and weekly threshold
    // (0.98), Fable own bucket drops 0.90 -> 0.50 (unblocks Fable advisor).
    let thresholds = Thresholds::new(ratio(0.98), None, None, Some(ratio(0.8)), None);
    let mut advisor_pool = pool_with(
        thresholds,
        build_all(vec![
            account(1)
                .reading(Bucket::Weekly, 0.85, NOW)
                .resets(Bucket::Weekly, NOW + 7 * DAY)
                .reading(Bucket::Fable, 0.9, NOW)
                .resets(Bucket::Fable, NOW + 7 * DAY),
        ]),
    );
    let advisor_readings = Readings {
        fable: allowed(0.5, NOW + 7 * DAY),
        ..headroom(0.85, NOW + 7 * DAY)
    };
    let (_, advisor_drop) = hear(
        &mut advisor_pool,
        &fable,
        &mut fresh(),
        1,
        ok(advisor_readings),
        reply_at,
    );

    assert_eq!(
        (
            fable_drop.events.is_empty(),
            matches!(fable_drop.records.as_slice(), [Record::Quota { .. }]),
            fable_drop.unblocked,
            weekly_still_over.unblocked,
            verdict_still_rejected.unblocked,
            shared_still_over.unblocked,
            advisor_drop.unblocked,
        ),
        (true, true, FABLE_ONLY, NONE, NONE, NONE, FABLE_ONLY)
    );
}

/// Routine under-threshold Opus quota replies, replies crossing over
/// threshold, and replies staying over threshold MUST leave `unblocked` clear
/// even though `Record::Quota` is written on each reply.
#[test]
fn routine_opus_quota_replies_leave_unblocked_default() {
    let opus = request(Family::Opus, None);
    let mut pool = pool_on(Settings::default(), auto(1), build_all(vec![account(1)]));

    let replies = [0.1, 0.25, 0.5, 0.97, 0.99, 0.98]
        .into_iter()
        .enumerate()
        .map(|(step, weekly)| {
            let at = NOW + u32::try_from(step + 1).unwrap() * SECOND;
            let (_, changes) = hear(
                &mut pool,
                &opus,
                &mut fresh(),
                1,
                ok(headroom(weekly, NOW + 7 * DAY)),
                at,
            );
            (
                matches!(changes.records.as_slice(), [Record::Quota { .. }]),
                changes.unblocked,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(replies, vec![(true, NONE); 6]);

    let (_, refused) = hear(
        &mut pool,
        &opus,
        &mut fresh(),
        1,
        five_hour_refused(Some(60)),
        NOW + 20 * SECOND,
    );
    assert_eq!(refused.unblocked, NONE);
}

/// Silent transition 5: a served completion (< 400) clearing `billing_until`
/// emits no event, writes `Record::Rests`, and marks shared (+ Fable). A
/// non-completion or 4xx leaves `billing_until` and `unblocked` clear.
#[test]
fn silent_learn_served_completion_clears_billing_cooldown() {
    let at = NOW + SECOND;
    let completion = request(Family::Opus, None);
    let non_completion = tug_domain::Request {
        completion: false,
        ..request(Family::Opus, None)
    };

    let mut pool = pool_on(Settings::default(), auto(1), build_all(vec![account(1)]));
    let (mut a_non, mut a_err, mut a_ok) = (fresh(), fresh(), fresh());
    let s_non = sent(&mut pool, &non_completion, &mut a_non, 1, NOW);
    let s_err = sent(
        &mut pool,
        &completion,
        &mut a_err,
        1,
        NOW + Duration::from_millis(250),
    );
    let s_ok = sent(
        &mut pool,
        &completion,
        &mut a_ok,
        1,
        NOW + Duration::from_millis(500),
    );

    let (_, billed) = hear(
        &mut pool,
        &completion,
        &mut fresh(),
        1,
        Head::BillingRefused,
        at,
    );
    let (_, non_comp) = learn(
        &mut pool,
        &non_completion,
        &mut a_non,
        Outcome::Head {
            sent: s_non,
            head: ok(Readings::default()),
        },
        at + SECOND,
    );
    let after_non_comp = get(&pool, 1).billing_until();
    let (_, err_comp) = learn(
        &mut pool,
        &completion,
        &mut a_err,
        Outcome::Head {
            sent: s_err,
            head: Head::Answered {
                status: 400,
                readings: Readings::default(),
            },
        },
        at + 2 * SECOND,
    );
    let after_err_comp = get(&pool, 1).billing_until();
    let (_, ok_comp) = learn(
        &mut pool,
        &completion,
        &mut a_ok,
        Outcome::Head {
            sent: s_ok,
            head: ok(Readings::default()),
        },
        at + 3 * SECOND,
    );

    let expected_until = Some(at + 5 * MINUTE);
    assert_eq!(
        (
            billed.unblocked,
            non_comp.unblocked,
            after_non_comp,
            err_comp.unblocked,
            after_err_comp,
            get(&pool, 1).billing_until(),
            ok_comp.events.is_empty(),
            matches!(ok_comp.records.as_slice(), [Record::Rests { .. }]),
            ok_comp.unblocked,
        ),
        (
            NONE,
            NONE,
            expected_until,
            NONE,
            expected_until,
            None,
            true,
            true,
            SHARED,
        )
    );
}

/// Non-429 reply ending a quota rest, and `Outcome::Completed` clearing active
/// vs already-lapsed entitlement and usage-credits holds.
#[test]
fn learn_rest_ended_and_completed_unblock_accurately() {
    let opus = request(Family::Opus, None);
    let fable = request(Family::Fable, None);

    let mut resting = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![account(1).health(Health::Resting {
            until: NOW + HOUR,
            since: NOW,
        })]),
    );
    let (_, rest_reply) = hear(
        &mut resting,
        &opus,
        &mut fresh(),
        1,
        ok(Readings::default()),
        NOW + SECOND,
    );

    let ent = |active: bool| {
        let mut p = pool_on(
            Settings::default(),
            auto(1),
            build_all(vec![account(1).entitlement(NOW + 5 * MINUTE)]),
        );
        let at = if active {
            NOW + MINUTE
        } else {
            NOW + 10 * MINUTE
        };
        if !active {
            let _ = advance(&mut p, at);
        }
        let mut attempt = out_of_resends(&mut p, &opus, at);
        let (next, _) = hear(&mut p, &opus, &mut attempt, 1, ok(Readings::default()), at);
        let Next::Relay(receipt) = next else {
            panic!("expected relay");
        };
        learn(
            &mut p,
            &opus,
            &mut attempt,
            Outcome::Completed { receipt },
            at,
        )
        .1
        .unblocked
    };

    let cred = |req: &tug_domain::Request, family: Family, active: bool| {
        let mut p = pool_on(
            Settings::default(),
            auto(1),
            build_all(vec![account(1).hold(
                family,
                CreditsReason::NotInPlan,
                NOW + DAY,
            )]),
        );
        let mut attempt = fresh();
        let at = if active { NOW + MINUTE } else { NOW + 2 * DAY };
        if !active {
            let _ = advance(&mut p, at);
        } else {
            let _ = tug_domain::decide(&mut p, req, &mut attempt, at);
        }
        let (next, _) = hear(&mut p, req, &mut attempt, 1, ok(Readings::default()), at);
        let Next::Relay(receipt) = next else {
            panic!("expected relay");
        };
        learn(
            &mut p,
            req,
            &mut attempt,
            Outcome::Completed { receipt },
            at,
        )
        .1
        .unblocked
    };

    assert_eq!(
        [
            rest_reply.unblocked,
            ent(true),
            ent(false),
            cred(&fable, Family::Fable, true),
            cred(&fable, Family::Fable, false),
            cred(&opus, Family::Opus, true),
        ],
        [SHARED, SHARED, NONE, FABLE_ONLY, NONE, SHARED]
    );
}

/// `apply`: `Add`, `Enable`, `Switch`, `Disable`, `Rename`, `Remove`.
#[test]
fn apply_account_commands_set_unblocked_accurately() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1),
            account(2).disabled(),
            account(3).billing_until(NOW + 5 * MINUTE),
            account(4).health(error()),
        ]),
    );
    let run = |pool: &mut Pool, cmd: Command| apply(pool, &cmd, NOW).unwrap();

    let new = NewAccount::new(
        id(5),
        Provider::Anthropic,
        AccountName::new("account-5").unwrap(),
        AccountSettings::default(),
        Plan::default(),
    );
    let added = run(&mut pool, Command::Add(new)).unblocked;
    let enabled_disabled = run(&mut pool, Command::Enable { account: id(2) }).unblocked;
    let enabled_billing = run(&mut pool, Command::Enable { account: id(3) });
    let enabled_errored = run(&mut pool, Command::Enable { account: id(4) }).unblocked;
    let enabled_noop = run(&mut pool, Command::Enable { account: id(1) }).unblocked;
    let switched = run(&mut pool, Command::Switch { account: id(2) }).unblocked;
    let disabled = run(&mut pool, Command::Disable { account: id(5) }).unblocked;
    let renamed = run(
        &mut pool,
        Command::Rename {
            account: id(5),
            name: AccountName::new("renamed-5").unwrap(),
        },
    )
    .unblocked;
    let removed = run(&mut pool, Command::Remove { account: id(5) }).unblocked;

    assert_eq!(
        (
            added,
            enabled_disabled,
            enabled_billing.events.is_empty(),
            enabled_billing.unblocked,
            enabled_errored,
            enabled_noop,
            switched,
            disabled,
            renamed,
            removed,
        ),
        (
            SHARED, SHARED, true, SHARED, SHARED, NONE, SHARED, NONE, NONE, NONE
        )
    );
}

/// `apply` `Reload`: marks shared when live settings, priority, or thresholds
/// change, and stays clear on a no-op or restart-only (hold/ramp) reload.
#[test]
fn apply_reload_sets_unblocked_only_on_live_changes() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![account(1), account(2)]),
    );
    let run = |pool: &mut Pool, reload: Reload| {
        apply(pool, &Command::Reload(reload), NOW)
            .unwrap()
            .unblocked
    };
    let default_own = |_: &AccountName| AccountSettings::default();

    let same = Reload::new(&pool, *pool.settings(), default_own);
    let got_same = run(&mut pool, same);

    let off = Ramp::new(false, 1.0, 1.0, Duration::from_millis(250), 30 * SECOND).unwrap();
    let restart_only = Reload::new(
        &pool,
        pool.settings().with_hold_seconds(30).with_ramp(off),
        default_own,
    );
    let got_restart_only = run(&mut pool, restart_only);

    let new_advisor = Reload::new(
        &pool,
        pool.settings().with_advisor(AdvisorEligibility::Prefer),
        default_own,
    );
    let got_advisor = run(&mut pool, new_advisor);

    let new_prio = Reload::new(&pool, *pool.settings(), |name| {
        let p = i32::from(name.as_str() == "account-2");
        AccountSettings::new(p, AccountThresholds::Inherit)
    });
    let got_prio = run(&mut pool, new_prio);

    let new_acct_thresh = Reload::new(&pool, *pool.settings(), |name| {
        let p = i32::from(name.as_str() == "account-2");
        let t = if name.as_str() == "account-1" {
            AccountThresholds::All(ratio(0.9))
        } else {
            AccountThresholds::Inherit
        };
        AccountSettings::new(p, t)
    });
    let got_thresh = run(&mut pool, new_acct_thresh);

    assert_eq!(
        [
            got_same,
            got_restart_only,
            got_advisor,
            got_prio,
            got_thresh
        ],
        [NONE, NONE, SHARED, SHARED, SHARED]
    );
}

/// `apply` `SignedIn`: recovering from error unblocks shared, a plan change
/// dropping a Fable-only hold unblocks Fable-only, dropping an Opus hold
/// unblocks shared, and an unchanged sign-in leaves `unblocked` clear.
#[test]
fn apply_signed_in_sets_unblocked_by_what_recovered() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            account(1)
                .health(error())
                .hold(Family::Fable, CreditsReason::NotInPlan, NOW + DAY),
            account(2).hold(Family::Opus, CreditsReason::NotInPlan, NOW + DAY),
        ]),
    );
    let seat = |tier: &str| Plan::new(None, None, Text::new(tier), None, None);
    let sign = |pool: &mut Pool, acct: u64, plan: Plan| {
        apply(
            pool,
            &Command::SignedIn {
                account: id(acct),
                plan,
            },
            NOW,
        )
        .unwrap()
        .unblocked
    };

    let recovered = sign(&mut pool, 1, Plan::default());
    let fable_cleared = sign(&mut pool, 1, seat("max"));
    let unchanged = sign(&mut pool, 1, seat("max"));
    let opus_cleared = sign(&mut pool, 2, seat("max"));

    let fable = request(Family::Fable, None);
    let refusal = Head::CreditsRequired {
        forbidden: false,
        scope: CreditsScope::Family {
            model: Some(model(Family::Fable)),
            reason: CreditsReason::NotInPlan,
            detail: Text::new("Usage credits are required.").unwrap(),
        },
    };
    let (_, held) = hear(&mut pool, &fable, &mut fresh(), 1, refusal, NOW + SECOND);

    assert_eq!(
        [
            recovered,
            fable_cleared,
            unchanged,
            opus_cleared,
            held.unblocked
        ],
        [SHARED, FABLE_ONLY, NONE, SHARED, NONE]
    );
}
