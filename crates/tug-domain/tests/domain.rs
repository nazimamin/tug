//! The domain's behavior, driven through its public surface with the time
//! passed in.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "domain/support.rs"]
mod support;

#[path = "domain/decide.rs"]
mod decide;

#[path = "domain/learn.rs"]
mod learn;

#[path = "domain/walks.rs"]
mod walks;

#[path = "domain/conversations.rs"]
mod conversations;

#[path = "domain/commands.rs"]
mod commands;

#[path = "domain/unblocked.rs"]
mod unblocked;

#[path = "domain/scenarios.rs"]
mod scenarios;

#[path = "domain/codex.rs"]
mod codex;

#[path = "domain/api_key.rs"]
mod api_key;

#[path = "domain/routing.rs"]
mod routing;

#[path = "domain/values.rs"]
mod values;

#[path = "domain/sequence.rs"]
mod sequence;

#[path = "domain/properties.rs"]
mod properties;

#[path = "domain/extended_properties.rs"]
mod extended_properties;

#[path = "domain/rules.rs"]
mod rules;

#[path = "domain/part_a.rs"]
mod part_a;

#[path = "domain/part_b.rs"]
mod part_b;

#[path = "domain/part_c.rs"]
mod part_c;

#[path = "domain/part_d.rs"]
mod part_d;

use tug_domain::{
    AccountName, AccountThresholds, Bucket, Changes, ConversationDigest, CreditsReason, Error,
    Event, Family, Health, How, Link, MessageId, ModelId, Overrides, Pool, Provider, Quota, Ratio,
    Reason, Record, RestEndedHow, Seen, SessionId, Settings, Text, Thresholds, Time, Unblocked,
    Used, Verdict, Window, advance,
};

use support::{
    DAY, HOUR, MILLISECOND, MINUTE, NOW, SECOND, account, auto, before, error, get, id, model,
    pool, pool_on, pool_with, ratio, rests, serve, start, why,
};

/// Whether account 1 holds a 5-hour reset that no walk has acted on yet.
/// Only a walk reads it: beside a current account 2 whose weekly window
/// resets later, the next request at `at` moves the pool to account 1
/// (section 4.7), which needs account 1 to know its own weekly reset.
fn reset_seen(pool: &Pool, at: Time) -> bool {
    let mut accounts = pool.accounts().to_vec();
    accounts.push(account(2).resets(Bucket::Weekly, NOW + 3 * DAY).build());
    let mut on_b = pool_on(Settings::default(), auto(2), accounts);
    serve(&mut on_b, Family::Opus, None, at) == Some((1, How::Current))
}

/// And. An account's own number wins for every bucket; its table wins for the
/// buckets it lists, then its own default; and the pool's table comes after
/// that, then the pool's default. Each reading sits exactly at, or just under,
/// the threshold that should judge it, which also pins the `>=`.
#[test]
fn threshold_follows_the_account_then_the_pool() {
    let pool_table = Thresholds::new(ratio(0.98), None, Some(ratio(0.9)), None, None);
    let all = AccountThresholds::All(ratio(0.5));
    let listed = |default| {
        AccountThresholds::Some(Overrides::new(default, None, None, Some(ratio(0.8)), None))
    };
    let fable_only = listed(None);
    let with_default = listed(Some(ratio(0.5)));
    let inherit = AccountThresholds::Inherit;
    let (fable, opus) = (model(Family::Fable), model(Family::Opus));
    let cases = [
        // One number for the account covers every bucket, over the pool's table.
        (all, Bucket::FiveHour, 0.5, &opus, true),
        (all, Bucket::FiveHour, 0.49, &opus, false),
        (all, Bucket::Weekly, 0.5, &opus, true),
        (all, Bucket::Fable, 0.5, &fable, true),
        // A table with no default overrides only the buckets it lists...
        (fable_only, Bucket::Fable, 0.8, &fable, true),
        (fable_only, Bucket::Fable, 0.79, &fable, false),
        // ...and the others take the pool's table, then the pool's default.
        (fable_only, Bucket::Weekly, 0.9, &opus, true),
        (fable_only, Bucket::Weekly, 0.89, &opus, false),
        (fable_only, Bucket::FiveHour, 0.98, &opus, true),
        (fable_only, Bucket::FiveHour, 0.97, &opus, false),
        // A table's own default covers what it does not list, before the pool.
        (with_default, Bucket::Weekly, 0.5, &opus, true),
        (with_default, Bucket::Fable, 0.79, &fable, false),
        // With nothing of its own the pool's table applies, then its default.
        (inherit, Bucket::Weekly, 0.9, &opus, true),
        (inherit, Bucket::Weekly, 0.89, &opus, false),
        (inherit, Bucket::FiveHour, 0.98, &opus, true),
        (inherit, Bucket::FiveHour, 0.97, &opus, false),
    ];
    let wrong: Vec<_> = cases
        .iter()
        .filter(|(own, bucket, used, request, gates)| {
            let saved = account(1).thresholds(*own).reading(*bucket, *used, NOW);
            let pool = pool_with(pool_table, vec![saved.build()]);
            let expected = gates.then_some(Reason::Quota);
            why(&pool, 1, Some(request), None, NOW) != expected
        })
        .collect();
    assert!(wrong.is_empty(), "judged wrongly: {wrong:?}");
}

/// The status screen shows an account's threshold only where it differs from
/// the pool's, and names a bucket's own entry apart from the default it falls
/// back to. So each table tells its own entry for a bucket from its default: an
/// entry equal to the default is still the file's own, and a bucket with none
/// has none.
#[test]
fn the_thresholds_tell_an_own_entry_from_the_default() {
    let buckets = [
        Bucket::FiveHour,
        Bucket::Weekly,
        Bucket::Fable,
        Bucket::Sonnet,
    ];
    let pool = Thresholds::new(ratio(0.95), Some(ratio(0.95)), None, Some(ratio(0.8)), None);
    assert_eq!(pool.default_ratio(), ratio(0.95));
    assert_eq!(
        buckets.map(|bucket| pool.own(bucket)),
        [Some(ratio(0.95)), None, Some(ratio(0.8)), None]
    );
    // What a bucket is judged by is unchanged: its own, else the default.
    assert_eq!(
        buckets.map(|bucket| pool.for_bucket(bucket)),
        [ratio(0.95), ratio(0.95), ratio(0.8), ratio(0.95)]
    );
    let defaults = Thresholds::default();
    assert_eq!(defaults.default_ratio(), ratio(0.98));
    assert_eq!(buckets.map(|bucket| defaults.own(bucket)), [None; 4]);

    let no_default = Overrides::new(None, None, Some(ratio(0.7)), None, Some(ratio(0.6)));
    assert_eq!(no_default.default_ratio(), None);
    assert_eq!(
        buckets.map(|bucket| no_default.own(bucket)),
        [None, Some(ratio(0.7)), None, Some(ratio(0.6))]
    );
    // A table's default is not an entry of any bucket, and no entry is its
    // default.
    let with_default = Overrides::new(Some(ratio(0.85)), None, None, Some(ratio(0.75)), None);
    assert_eq!(with_default.default_ratio(), Some(ratio(0.85)));
    assert_eq!(
        buckets.map(|bucket| with_default.own(bucket)),
        [None, None, Some(ratio(0.75)), None]
    );
}

/// ("nothing over threshold returns null") and ("both unreported: the answer is
/// null, not zero"; "family reported, shared unreported: the family figure
/// stands alone").
#[test]
fn an_unknown_reading_never_gates() {
    let (fable, opus) = (model(Family::Fable), model(Family::Opus));
    // The lowest threshold there is, so any known reading above zero gates.
    let lowest = AccountThresholds::All(Ratio::new(f64::MIN_POSITIVE).unwrap());
    let unknown = pool(vec![account(1).thresholds(lowest).build()]);
    let zero = pool(vec![
        account(1)
            .thresholds(lowest)
            .reading(Bucket::FiveHour, 0.0, NOW)
            .reading(Bucket::Weekly, 0.0, NOW)
            .reading(Bucket::Fable, 0.0, NOW)
            .build(),
    ]);
    let requests = [None, Some(&opus), Some(&fable)];
    let gated: Vec<_> = [&unknown, &zero]
        .iter()
        .flat_map(|pool| requests.map(|request| why(pool, 1, request, Some(&fable), NOW)))
        .flatten()
        .collect();
    assert_eq!(gated, [], "an unknown reading, or a known zero, gated");

    // An unknown shared reading neither floors a known Fable reading to zero
    // nor erases it.
    let fable_alone = pool(vec![account(1).reading(Bucket::Fable, 0.99, NOW).build()]);
    let answers = [&fable, &opus].map(|request| why(&fable_alone, 1, Some(request), None, NOW));
    assert_eq!(answers, [Some(Reason::Quota), None]);
}

/// "the shared 5h bucket still gates every model", and one just under its
/// threshold gates none.
#[test]
fn the_five_hour_window_gates_every_model() {
    let families = [
        Family::Fable,
        Family::Sonnet,
        Family::Opus,
        Family::Haiku,
        Family::Other,
    ];
    let requests: Vec<_> = families
        .into_iter()
        .map(|family| Some(model(family)))
        .collect();
    let answers = |reading: f64| {
        let pool = pool(vec![
            account(1).reading(Bucket::FiveHour, reading, NOW).build(),
        ]);
        let mut all: Vec<_> = requests
            .iter()
            .map(|r| why(&pool, 1, r.as_ref(), None, NOW))
            .collect();
        all.push(why(&pool, 1, None, None, NOW));
        all
    };
    assert_eq!(answers(0.98), [Some(Reason::Quota); 6]);
    assert_eq!(answers(0.97), [None; 6]);
}

/// The matrix of issue #175, and ("a spent Fable weekly bucket bars only
/// Fable"; "a spent family bucket with no shared-weekly value falls back to the
/// shared weekly").
#[test]
fn fable_is_gated_by_the_fuller_of_its_bucket_and_the_shared_one() {
    let requests = [Family::Fable, Family::Opus, Family::Sonnet].map(model);
    let answers = |shared: f64, fable: Option<f64>| {
        let mut saved = account(1).reading(Bucket::Weekly, shared, NOW);
        if let Some(fable) = fable {
            saved = saved.reading(Bucket::Fable, fable, NOW);
        }
        let pool = pool(vec![saved.build()]);
        requests
            .each_ref()
            .map(|request| why(&pool, 1, Some(request), None, NOW))
    };
    let quota = Some(Reason::Quota);
    // Shared over, Fable under: Fable is barred with every other model.
    assert_eq!(answers(1.0, Some(0.2)), [quota; 3]);
    // Shared over, Fable unknown: the shared reading answers alone.
    assert_eq!(answers(1.0, None), [quota; 3]);
    // Fable over, shared under: Fable alone is barred.
    assert_eq!(answers(0.2, Some(0.99)), [quota, None, None]);
    // Both under: every model is served.
    assert_eq!(answers(0.3, Some(0.2)), [None; 3]);
}

/// ("a family weekly bucket is named for the model it governs"), with
/// per-bucket thresholds: the governing reading is the higher of Fable's and
/// the shared one, and Fable's own threshold judges it, also when the shared
/// reading is the higher.
#[test]
fn the_family_threshold_judges_the_maximum() {
    let (fable, opus) = (model(Family::Fable), model(Family::Opus));
    let shared_is_higher = || {
        account(1)
            .reading(Bucket::Weekly, 0.85, NOW)
            .reading(Bucket::Fable, 0.1, NOW)
            .build()
    };
    let answers = |thresholds| {
        let pool = pool_with(thresholds, vec![shared_is_higher()]);
        [&fable, &opus].map(|request| why(&pool, 1, Some(request), None, NOW))
    };
    // 0.85 is over Fable's 0.8 and under the shared 0.98: only Fable is barred.
    let fable_lower = Thresholds::new(ratio(0.98), None, None, Some(ratio(0.8)), None);
    assert_eq!(answers(fable_lower), [Some(Reason::Quota), None]);
    // 0.85 is over the shared 0.7, which bars Opus, but Fable is judged by its
    // own 0.9 and is served.
    let fable_higher = Thresholds::new(ratio(0.98), None, Some(ratio(0.7)), Some(ratio(0.9)), None);
    assert_eq!(answers(fable_higher), [None, Some(Reason::Quota)]);
}

/// And, for the order of `unavailableReason`: an account with every block gives
/// each reason in turn as the blocks are taken away, first to last.
#[test]
fn reasons_come_in_the_fixed_order() {
    type Block = fn(support::Saving) -> support::Saving;
    // In the order of the reasons. A rest and an error cannot be built
    // together, so the blocks are put on last to first and the rest covers
    // the error until it is taken away.
    let blocks: [(Reason, Block); 9] = [
        (Reason::Disabled, |a| a.disabled()),
        (Reason::Entitlement, |a| a.entitlement(NOW + HOUR)),
        // The advisor's family: the advisor's hold counts as the model's.
        (Reason::CreditsRequired, |a| {
            a.hold(Family::Fable, CreditsReason::NotInPlan, NOW + HOUR)
        }),
        (Reason::Billing, |a| a.billing_until(NOW + HOUR)),
        (Reason::Resting, |a| {
            a.health(Health::Resting {
                until: NOW + HOUR,
                since: NOW,
            })
        }),
        (Reason::Error, |a| a.health(error())),
        (Reason::Quota, |a| a.reading(Bucket::FiveHour, 0.99, NOW)),
        (Reason::UpstreamRejected, |a| {
            a.verdict(Verdict::Rejected, NOW)
        }),
        (Reason::AdvisorQuota, |a| {
            a.reading(Bucket::Fable, 0.99, NOW)
        }),
    ];
    let (opus, fable) = (model(Family::Opus), model(Family::Fable));
    let found: Vec<_> = (0..=blocks.len())
        .map(|first| {
            let kept = blocks.iter().skip(first).rev();
            let saved = kept.fold(account(1), |saved, (_, block)| block(saved));
            why(
                &pool(vec![saved.build()]),
                1,
                Some(&opus),
                Some(&fable),
                NOW,
            )
        })
        .collect();
    let mut expected: Vec<_> = blocks.iter().map(|(reason, _)| Some(*reason)).collect();
    expected.push(None);
    assert_eq!(found, expected);
}

/// ("an advisor request skips accounts whose advisor family bucket is spent")
/// and: the advisor is judged by its family bucket alone, after the shared
/// buckets were judged for the model.
#[test]
fn advisor_quota_reads_the_family_bucket_alone() {
    let [fable, opus, haiku, sonnet] =
        [Family::Fable, Family::Opus, Family::Haiku, Family::Sonnet].map(model);
    let spent_fable = pool(vec![
        account(1)
            .reading(Bucket::Fable, 0.999, NOW)
            .resets(Bucket::Fable, NOW + HOUR)
            .build(),
    ]);
    let advisors = [None, Some(&fable), Some(&sonnet)];
    let answers = advisors.map(|advisor| why(&spent_fable, 1, Some(&opus), advisor, NOW));
    assert_eq!(answers, [None, Some(Reason::AdvisorQuota), None]);

    // A spent shared bucket bars the model first: never `AdvisorQuota`.
    let spent_shared = pool(vec![
        account(1)
            .reading(Bucket::Weekly, 0.99, NOW)
            .reading(Bucket::Fable, 0.2, NOW)
            .build(),
    ]);
    let answers = [&opus, &haiku].map(|m| why(&spent_shared, 1, Some(m), Some(&fable), NOW));
    assert_eq!(answers, [Some(Reason::Quota); 2]);

    // The advisor's bucket is not judged on the maximum: the shared 0.95 is
    // over Fable's 0.9, but Fable's own 0.5 is under it.
    let fable_at_90 = Thresholds::new(ratio(0.98), None, None, Some(ratio(0.9)), None);
    let shared_high =
        account(1)
            .reading(Bucket::Weekly, 0.95, NOW)
            .reading(Bucket::Fable, 0.5, NOW);
    let pool = pool_with(fable_at_90, vec![shared_high.build()]);
    assert_eq!(why(&pool, 1, Some(&opus), Some(&fable), NOW), None);
}

/// ("a restored window whose reset already passed is cleared on first use") and
/// ("a window that resets drops its stamp with its value"). The shared windows
/// take the verdict with them, and Fable's leaves it.
#[test]
fn a_window_is_cleared_at_its_reset_and_not_before() {
    let reset = NOW + 10 * MINUTE;
    let reading = Seen::new(Used::new(0.4).unwrap(), NOW);
    let rejected = Seen::new(Verdict::Rejected, NOW);
    for bucket in [Bucket::FiveHour, Bucket::Weekly, Bucket::Fable] {
        let mut pool = pool(vec![
            account(1)
                .reading(bucket, 0.4, NOW)
                .resets(bucket, reset)
                .verdict(Verdict::Rejected, NOW)
                .build(),
        ]);
        let window = |pool: &Pool| *window_of(get(pool, 1).quota(), bucket);
        let early = advance(&mut pool, before(reset, MILLISECOND));
        let kept = (early, window(&pool));
        let at_reset = advance(&mut pool, reset);
        let quota = get(&pool, 1).quota().clone();
        let shared = bucket != Bucket::Fable;
        let events = if shared {
            vec![Event::WindowReset {
                account: id(1),
                bucket,
            }]
        } else {
            Vec::new()
        };
        let cleared = Changes {
            records: vec![Record::Quota {
                account: id(1),
                quota: quota.clone(),
            }],
            events,
            unblocked: if shared {
                Unblocked::SHARED
            } else {
                Unblocked::FABLE
            },
        };
        assert_eq!(
            kept,
            (Changes::default(), Window::new(Some(reading), Some(reset)))
        );
        assert_eq!((at_reset, window(&pool)), (cleared, Window::default()));
        let verdict = (!shared).then_some(rejected);
        assert_eq!(quota.verdict(), verdict, "{bucket:?}");
    }
}

/// The window of `quota` that `bucket` names.
fn window_of(quota: &Quota, bucket: Bucket) -> &Window {
    match bucket {
        Bucket::FiveHour => quota.five_hour(),
        Bucket::Weekly => quota.weekly(),
        Bucket::Fable => quota.fable(),
        Bucket::Sonnet | Bucket::Tokens | Bucket::Requests => {
            panic!("bucket {bucket:?} has no Window in this helper")
        }
    }
}

/// ("a status poll before the next request does not consume the reset";
/// "repeated polling does not wear the event down") and ("getStatus does not
/// report a window whose reset has passed"). The reset raises the flag once,
/// clears a verdict that was still fresh, and nothing but a walk spends the
/// flag.
#[test]
fn a_five_hour_reset_raises_the_flag_and_clears_the_verdict() {
    let reset = NOW + 10 * MINUTE;
    let mut pool = pool(vec![
        account(1)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, reset)
            .resets(Bucket::Weekly, NOW + 2 * DAY)
            .verdict(Verdict::Rejected, NOW)
            .build(),
    ]);
    assert!(!reset_seen(&pool, NOW));

    let changes = advance(&mut pool, reset);
    let reset_event = Event::WindowReset {
        account: id(1),
        bucket: Bucket::FiveHour,
    };
    let quota = get(&pool, 1).quota();
    let state = (
        reset_seen(&pool, reset),
        quota.verdict(),
        *quota.five_hour(),
    );
    assert_eq!(state, (true, None, Window::default()));
    assert_eq!(changes.events, [reset_event]);
    assert_eq!(why(&pool, 1, None, None, reset), None);

    // Reads later on, however many, add nothing and leave the flag.
    let later: Vec<_> = [reset, reset + SECOND, reset + HOUR, reset + DAY]
        .into_iter()
        .map(|now| (advance(&mut pool, now), reset_seen(&pool, now)))
        .collect();
    assert_eq!(later, vec![(Changes::default(), true); 4]);

    // F-34(b) fix: once the readingless weekly reset passes, `advance` clears
    // the stale timestamp without emitting a WindowReset.
    let stale_cleared = advance(&mut pool, NOW + 2 * DAY);
    assert_eq!(stale_cleared.events, []);
    assert_eq!(get(&pool, 1).quota().weekly().resets_at(), None);
}

/// Its three sweep cases (map row 26, rule 6). On a plan that meters no 5-hour
/// window, a reading with no reset is cleared at once with no flag and the
/// verdict left; one with a reset ahead stays and gates; one whose reset passes
/// raises the flag only if it was gating, by the account's own threshold.
#[test]
fn a_plan_with_no_five_hour_window_sweeps_by_its_own_rules() {
    let rejected = Seen::new(Verdict::Rejected, NOW);
    let idle = |stated| {
        account(1)
            .five_hour_stated(stated)
            .reading(Bucket::FiveHour, 0.0, NOW)
            .resets(Bucket::Weekly, NOW + DAY)
            .verdict(Verdict::Rejected, NOW)
            .build()
    };
    let (swept, changes) = start(vec![idle(Some(false))]);
    let quota = get(&swept, 1).quota();
    // The verdict bars the account until it goes stale.
    let state = (
        *quota.five_hour(),
        quota.verdict(),
        reset_seen(&swept, NOW + 30 * MINUTE),
    );
    assert_eq!(state, (Window::default(), Some(rejected), false));
    assert_eq!(changes.events, []);
    // On a plan that meters the window, or one not yet known, it stays.
    let kept = [None, Some(true)].map(|stated| {
        let pool = pool(vec![idle(stated)]);
        get(&pool, 1).quota().five_hour().reading().is_some()
    });
    assert_eq!(kept, [true, true]);

    let unmetered = |used: f64, own: AccountThresholds| {
        account(1)
            .thresholds(own)
            .five_hour_stated(Some(false))
            .reading(Bucket::FiveHour, used, NOW)
            .resets(Bucket::FiveHour, NOW + HOUR)
            .resets(Bucket::Weekly, NOW + DAY)
            .build()
    };
    let inherit = AccountThresholds::Inherit;
    let ahead = pool(vec![unmetered(0.99, inherit)]);
    assert_eq!(why(&ahead, 1, None, None, NOW), Some(Reason::Quota));
    let raised = [
        (0.99, inherit),
        (0.5, inherit),
        (0.7, AccountThresholds::All(ratio(0.6))),
    ]
    .map(|(used, own)| {
        let mut pool = pool(vec![unmetered(used, own)]);
        let _ = advance(&mut pool, NOW + HOUR);
        let reading = get(&pool, 1).quota().five_hour().reading();
        (reading, reset_seen(&pool, NOW + HOUR))
    });
    assert_eq!(raised, [(None, true), (None, false), (None, true)]);
}

/// "a fresh spent Fable reading still bars Fable", "a spent Fable reading past
/// the staleness floor is cleared and Fable routes again", "revalidation falls
/// back to the shared weekly bucket, which still gates", "a family reading with
/// headroom is left alone however old it is".
#[test]
fn a_stale_spent_fable_reading_is_cleared() {
    let (fable, opus) = (model(Family::Fable), model(Family::Opus));
    let stale = NOW + 30 * MINUTE;
    let spent = |used: f64, shared: f64| {
        pool(vec![
            account(1)
                .reading(Bucket::Weekly, shared, NOW)
                .reading(Bucket::Fable, used, NOW)
                .resets(Bucket::Fable, NOW + 7 * DAY)
                .build(),
        ])
    };
    let mut pool = spent(0.98, 0.2);
    let fresh = before(stale, MILLISECOND);
    let early = advance(&mut pool, fresh);
    let bars = [&fable, &opus].map(|m| why(&pool, 1, Some(m), None, fresh));
    assert_eq!(
        (early, bars),
        (Changes::default(), [Some(Reason::Quota), None])
    );

    let changes = advance(&mut pool, stale);
    let stale_event = Event::ReadingStale {
        account: id(1),
        bucket: Bucket::Fable,
    };
    assert_eq!(changes.events, [stale_event]);
    assert_eq!(*get(&pool, 1).quota().fable(), Window::default());
    assert_eq!(why(&pool, 1, Some(&fable), None, stale), None);

    // With the Fable reading gone the shared one gates alone, and still bars.
    let mut shared_spent = spent(0.98, 0.99);
    let _ = advance(&mut shared_spent, stale);
    assert_eq!(
        why(&shared_spent, 1, Some(&fable), None, stale),
        Some(Reason::Quota)
    );

    // A reading with headroom gates nothing and is kept however old it is.
    let mut headroom = spent(0.5, 0.2);
    let _ = advance(&mut headroom, NOW + 6 * DAY);
    let used = get(&headroom, 1)
        .quota()
        .fable()
        .reading()
        .map(|r| r.value());
    assert_eq!(used, Some(Used::new(0.5).unwrap()));
}

/// The rule,: the overall verdict, whatever it says, is dropped 30 minutes
/// after it was stated, and from then on the readings decide.
#[test]
fn a_verdict_goes_stale_after_thirty_minutes() {
    let stale = NOW + 30 * MINUTE;
    let fresh = before(stale, MILLISECOND);
    let mut rejected = pool(vec![account(1).verdict(Verdict::Rejected, NOW).build()]);
    let early = advance(&mut rejected, fresh);
    let bars = why(&rejected, 1, None, None, fresh);
    assert_eq!(
        (early, bars),
        (Changes::default(), Some(Reason::UpstreamRejected))
    );

    let changes = advance(&mut rejected, stale);
    let state = (
        get(&rejected, 1).quota().verdict(),
        why(&rejected, 1, None, None, stale),
    );
    assert_eq!(state, (None, None));
    assert_eq!(changes.events, [Event::VerdictStale { account: id(1) }]);

    // Only `rejected` bars, and every verdict goes stale alike.
    let others = [Verdict::Allowed, Verdict::AllowedWarning, Verdict::Unknown].map(|verdict| {
        let mut pool = pool(vec![account(1).verdict(verdict, NOW).build()]);
        let bars = why(&pool, 1, None, None, NOW);
        let _ = advance(&mut pool, stale);
        (bars, get(&pool, 1).quota().verdict())
    });
    assert_eq!(others, [(None, None); 3]);
}

/// ("natural hold expiry still clears state fully"), ("an entitlement denial
/// makes an account unavailable until its cooldown expires"; "an entitlement
/// denial stays in status past its cooldown") and (a hold lapses and its record
/// stays). Each block lapses at its `until`: a read compares with the time and
/// needs no `advance`, and `advance` then clears the end and keeps the two
/// records.
#[test]
fn each_rest_ends_at_its_time_and_keeps_its_record() {
    let end = NOW + HOUR;
    let fable = model(Family::Fable);
    let mut pool = pool(vec![
        account(1)
            .health(Health::Resting {
                until: end,
                since: NOW,
            })
            .build(),
        account(2).entitlement(end).build(),
        account(3).billing_until(end).build(),
        account(4)
            .hold(Family::Fable, CreditsReason::NotInPlan, end)
            .build(),
    ]);
    let ids = [1, 2, 3, 4];
    let reasons = |pool: &Pool, now| ids.map(|n| why(pool, n, Some(&fable), None, now));
    let before_end = before(end, MILLISECOND);
    let blocked = [
        Some(Reason::Resting),
        Some(Reason::Entitlement),
        Some(Reason::Billing),
        Some(Reason::CreditsRequired),
    ];
    assert_eq!(reasons(&pool, before_end), blocked);
    assert_eq!(reasons(&pool, end), [None; 4]);
    assert_eq!(advance(&mut pool, before_end), Changes::default());

    let changes = advance(&mut pool, end);
    let entitlement = get(&pool, 2).entitlement().unwrap();
    let hold = &get(&pool, 4).credits()[0];
    let left = (
        get(&pool, 1).health().clone(),
        (entitlement.until(), entitlement.count()),
        get(&pool, 3).billing_until(),
        (hold.until(), hold.count()),
    );
    assert_eq!(left, (Health::Ok, (None, 1), None, (None, 1)));
    let events = vec![
        Event::RestEnded {
            account: id(1),
            how: RestEndedHow::Expired,
        },
        Event::CreditsHoldEnded {
            account: id(4),
            key: hold.key().clone(),
            removed: false,
        },
    ];
    let rests = ids.map(|n| rests(get(&pool, n)));
    assert_eq!(
        changes,
        Changes {
            records: rests.to_vec(),
            events,
            unblocked: Unblocked::SHARED,
        }
    );
}

/// The rule: `advance` changes nothing when it runs again at the same time.
#[test]
fn advance_twice_is_advance_once() {
    let due = NOW + HOUR;
    let mut pool = pool(vec![
        account(1)
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, due)
            .reading(Bucket::Weekly, 0.5, NOW)
            .resets(Bucket::Weekly, due)
            .reading(Bucket::Fable, 0.99, NOW)
            .verdict(Verdict::Rejected, NOW)
            .build(),
        account(2)
            .five_hour_stated(Some(false))
            .reading(Bucket::FiveHour, 0.99, NOW)
            .resets(Bucket::FiveHour, due)
            .health(Health::Resting {
                until: due,
                since: NOW,
            })
            .entitlement(due)
            .billing_until(due)
            .hold(Family::Fable, CreditsReason::AllowanceSpent, due)
            .build(),
    ]);
    let first = advance(&mut pool, due);
    assert_ne!(first, Changes::default());
    let once = pool.clone();
    assert_eq!(advance(&mut pool, due), Changes::default());
    assert_eq!(pool, once);
}

/// ("clientSessionId: shape"), with the other text that enters the domain: a
/// session ID with a control byte, a name with an escape sequence and a `NaN`
/// reading are refused, and a provider's message is made safe.
#[test]
fn text_from_outside_is_checked_where_it_enters() {
    let uuid = "3f2c8a51-0d5b-4c7e-9a1f-6b8e2d4c7a90";
    let long_id = "x".repeat(128);
    let too_long = "x".repeat(129);
    let accepted =
        [uuid, "sess_1.a-b", long_id.as_str()].map(|raw| SessionId::try_from(raw).is_ok());
    assert_eq!(accepted, [true; 3]);
    let refused = ["", "a/b", "a\u{85}b", "a\u{1}b", too_long.as_str()].map(SessionId::try_from);
    assert_eq!(refused, [const { Err(Error::InvalidSessionId) }; 5]);

    let names = [
        "a\u{1b}[2Jb",
        "a\nb",
        "a\u{9b}b",
        "",
        "   ",
        too_long.as_str(),
    ]
    .map(AccountName::new);
    assert_eq!(names, [const { Err(Error::InvalidName) }; 6]);
    assert_eq!(
        AccountName::new("  work  ").map(|n| n.to_string()),
        Ok("work".to_owned())
    );

    let readings = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY].map(Used::new);
    assert_eq!(readings, [const { Err(Error::InvalidReading) }; 3]);
    assert!(Used::new(1.01).is_ok(), "a reading may pass 1.0");
    let ratios = [f64::NAN, 0.0, -0.5, 1.01, 98.0].map(Ratio::new);
    assert_eq!(ratios, [const { Err(Error::InvalidRatio) }; 5]);

    // A provider's message loses its escape sequences, control and bidi
    // characters, and is cut to 200 characters.
    let cleaned = Text::new("a\u{1b}[31mred\u{1b}[0m\r\nline\u{202e}x\u{1b}]");
    let long = Text::new(&"t".repeat(250)).map(|t| t.as_str().len());
    let long_spaced = Text::new(&"t ".repeat(150)).map(|t| t.as_str().len());
    let model_id = ModelId::new("claude-opus-5\u{0}\t").map(|m| m.to_string());
    let texts = (
        cleaned.map(|t| t.to_string()),
        long,
        long_spaced,
        Text::new(" \u{1b}[2J\n"),
        model_id,
    );
    let expected = (
        Some("a red line x ]".to_owned()),
        Some(200),
        Some(199),
        None,
        Some("claude-opus-5".to_owned()),
    );
    assert_eq!(texts, expected);

    let others = (
        MessageId::try_from(long_id.as_str()).is_ok(),
        MessageId::try_from(too_long.as_str()),
        ConversationDigest::try_from("abcdefghijklmnopqrstu_").is_ok(),
        ConversationDigest::try_from("abcdefghijklmnopqrstu+"),
        Link::new("https://claude.ai/verify").is_ok(),
        Link::new("http://claude.ai/verify"),
        Link::new("https://claude.ai/a b"),
    );
    let refusals = (
        true,
        Err(Error::InvalidMessageId),
        true,
        Err(Error::InvalidDigest),
        true,
        Err(Error::InvalidLink),
        Err(Error::InvalidLink),
    );
    assert_eq!(others, refusals);
}

/// And of the review: a name of digits alone, which the command line reads as
/// an account's ID, is refused's rename refuses it; so is a name that the text
/// cleaner would change, so that a name on the screen is always one a command
/// takes: a format, private-use or bidi character, or a run of white space.
#[test]
fn an_accounts_name_is_one_a_command_takes() {
    let refused = [
        "1795858200001",
        "007",
        "rtl\u{202e}evil",
        "a\u{200b}b",
        "\u{e000}x",
        "a\u{2066}b",
        "a  b",
        "a\u{a0}b",
    ]
    .map(AccountName::new);
    assert_eq!(refused, [const { Err(Error::InvalidName) }; 8]);
    let kept = ["a1", "1 2", "work 2", "ada@example.com (Acme)"].map(AccountName::new);
    assert!(kept.iter().all(Result::is_ok), "{kept:?}");

    // A name, often an email address, prints as `[redacted]`, so that no
    // `Debug` of an account or a view of one holds it.
    let name = AccountName::new("ada@example.com").unwrap();
    assert_eq!(format!("{name:?}"), "AccountName([redacted])");
    assert_eq!(name.to_string(), "ada@example.com");

    // A name a file of Tug's holds already, from before these rules, is
    // still read, so that its account keeps working.
    let on_file = ["1795858200001", "rtl\u{202e}evil", "a  b"].map(AccountName::on_file);
    assert!(on_file.iter().all(Result::is_ok), "{on_file:?}");
    assert_eq!(AccountName::on_file("a\nb"), Err(Error::InvalidName));
}

/// ("a refusal survives a restart") and the rule: a saved hold comes back cut
/// to one hold of its reason from the start, so an edited store cannot bar a
/// family for longer, and the cut is saved.
#[test]
fn a_restored_hold_is_cut_to_one_hold_length() {
    let year = 365 * DAY;
    let (pool, changes) = start(vec![
        account(1)
            .hold(Family::Fable, CreditsReason::NotInPlan, NOW + year)
            .hold(Family::Opus, CreditsReason::AllowanceSpent, NOW + year)
            .hold(Family::Haiku, CreditsReason::NotInPlan, NOW + HOUR)
            .build(),
    ]);
    let ends: Vec<_> = get(&pool, 1)
        .credits()
        .iter()
        .map(|hold| hold.until())
        .collect();
    assert_eq!(ends, [Some(NOW + DAY), Some(NOW + HOUR), Some(NOW + HOUR)]);
    let [fable, sonnet] = [Family::Fable, Family::Sonnet].map(model);
    let bars = [&fable, &sonnet].map(|m| why(&pool, 1, Some(m), None, NOW));
    assert_eq!(bars, [Some(Reason::CreditsRequired), None]);
    // The start then places the pool on the account, which is saved too.
    let placed = Record::Current {
        provider: Provider::Anthropic,
        current: auto(1),
    };
    assert_eq!(changes.records, [rests(get(&pool, 1)), placed]);
}
