//! Slice 4's commands and views: `prepare` and `apply`, and the views of the
//! status reply (sections 3.7 and 3.9 of the design note).

use std::time::Duration;

use tug_domain::{
    AccountName, AccountSettings, AccountThresholds, AdvisorEligibility, Attempt, Bucket, Changes,
    Command, Current, Eligibility, Error, Event, Family, Head, Health, How, MoveWhy, NewAccount,
    Next, Outcome, Plan, Pool, Provider, Ramp, Readings, Reason, Record, Reload, RestartSetting,
    Settings, Text, Thread, Thresholds, Unblocked, apply, decide, eligibility, has_detour, learn,
    open, prepare,
};

use crate::support::{
    DAY, HOUR, NOW, SECOND, Saving, account, auto, build_all, chosen, current, error, fresh, get,
    hear, id, per_minute, pool_on, ratio, request, rests, sent, served, settings,
};

/// A pool of `accounts` on account 1 with the default settings.
fn on_1(accounts: Vec<Saving>) -> Pool {
    pool_on(Settings::default(), auto(1), build_all(accounts))
}

/// What `apply` changed, which must succeed.
fn applied(pool: &mut Pool, command: Command) -> Changes {
    apply(pool, &command, NOW).unwrap()
}

/// ("enabling an errored account clears the error so it is retried", "disabling
/// does NOT clobber an error state", "re- enabling brings the account back into
/// rotation"), and 's difference: enabling ends an error also on an account
/// that was never disabled. It ends a billing cooldown, and no quota rest,
/// entitlement record or usage-credits hold.
#[test]
fn enable_always_clears_an_error() {
    let lapsed = NOW - HOUR;
    let errored = account(1)
        .health(error())
        .billing_until(NOW + HOUR)
        .entitlement(lapsed)
        .hold(
            Family::Fable,
            tug_domain::CreditsReason::NotInPlan,
            NOW + HOUR,
        );
    let rest = Health::Resting {
        until: NOW + HOUR,
        since: NOW,
    };
    let accounts = vec![
        errored,
        account(2).health(rest.clone()),
        account(3).disabled().health(error()),
    ];
    let mut pool = on_1(accounts);
    // And of the review: the end of the error is on disk before the caller
    // hears of it, so `prepare` names the record that `apply` then makes.
    let prepared = prepare(&pool, &Command::Enable { account: id(1) });
    let changes = applied(&mut pool, Command::Enable { account: id(1) });
    assert_eq!(prepared, Ok(changes.records.clone()));
    let a = get(&pool, 1);
    let found = (
        a.health(),
        a.billing_until(),
        a.entitlement().is_some(),
        a.credits().len(),
    );
    assert_eq!(found, (&Health::Ok, None, true, 1));
    let recovered = Changes {
        records: vec![rests(a)],
        events: vec![Event::Recovered { account: id(1) }],
        unblocked: Unblocked::SHARED,
    };
    assert_eq!(changes, recovered);

    let changes = applied(&mut pool, Command::Enable { account: id(2) });
    assert_eq!(
        (get(&pool, 2).health(), changes),
        (&rest, Changes::default())
    );

    let record = Record::Disabled {
        account: id(3),
        disabled: false,
    };
    let prepared = prepare(&pool, &Command::Enable { account: id(3) });
    let changes = applied(&mut pool, Command::Enable { account: id(3) });
    assert_eq!(
        prepared,
        Ok([vec![record], changes.records.clone()].concat())
    );
    let events = vec![
        Event::Enabled { account: id(3) },
        Event::Recovered { account: id(3) },
    ];
    assert_eq!((changes.events, get(&pool, 3).disabled()), (events, false));
    let opus = request(Family::Opus, None);
    let a_out = applied(&mut pool, Command::Disable { account: id(1) });
    assert_eq!(a_out.events, [Event::Disabled { account: id(1) }]);
    assert_eq!(
        served(&decide(&mut pool, &opus, &mut fresh(), NOW).0),
        Some((3, How::Moved))
    );

    // Disabling leaves an error where it is.
    let mut pool = on_1(vec![account(1), account(2).health(error())]);
    let _ = applied(&mut pool, Command::Disable { account: id(2) });
    assert_eq!(get(&pool, 2).health(), &error());
}

/// The config file owns each account's priority and thresholds, and nothing
/// else keeps them. A reload sets every account's from the file, and an account
/// the file no longer lists goes back to the defaults, priority 0: "deleting
/// the key returns the account to the default tier instead of leaving it at the
/// priority it last held". A priority that changed says so, and nothing is
/// recorded for the store. A reload is built from the pool, asking the config
/// for each account by name, so none is left out, and one built before the pool
/// gained or lost an account is refused.
#[test]
fn the_config_file_owns_every_priority() {
    let mut pool = on_1(vec![account(1), account(2).priority(-1), account(3)]);
    let file = |name: &AccountName| match name.as_str() {
        "account-1" => AccountSettings::new(5, AccountThresholds::All(ratio(0.8))),
        "account-3" => AccountSettings::new(0, AccountThresholds::Inherit),
        _ => AccountSettings::default(),
    };
    let reload = Reload::new(&pool, *pool.settings(), file);
    let command = Command::Reload(reload);
    assert_eq!(prepare(&pool, &command), Ok(Vec::new()));
    let changes = applied(&mut pool, command);
    let changed = |number| Event::PriorityChanged {
        account: id(number),
    };
    assert_eq!(
        (changes.records, changes.events),
        (Vec::new(), vec![changed(1), changed(2)])
    );
    let settings: Vec<_> = pool
        .accounts()
        .iter()
        .map(|account| (account.priority(), account.thresholds()))
        .collect();
    let inherit = AccountThresholds::Inherit;
    let expected = [
        (5, AccountThresholds::All(ratio(0.8))),
        (0, inherit),
        (0, inherit),
    ];
    assert_eq!(settings, expected);

    // A reload built before an account was added, or removed, is refused,
    // and changes nothing.
    let before_add = Reload::new(&pool, *pool.settings(), file);
    let added = NewAccount::new(
        id(4),
        Provider::Anthropic,
        AccountName::new("account-4").unwrap(),
        AccountSettings::default(),
        Plan::default(),
    );
    let mut grown = pool.clone();
    let _ = applied(&mut grown, Command::Add(added));
    let stale = Command::Reload(before_add);
    let kept = grown.clone();
    let refused = (prepare(&grown, &stale), apply(&mut grown, &stale, NOW));
    let missing = Error::MissingSettings(id(4));
    assert_eq!(refused, (Err(missing.clone()), Err(missing)));
    assert_eq!(grown, kept);
    let mut shrunk = pool.clone();
    let _ = applied(&mut shrunk, Command::Remove { account: id(3) });
    let unknown = Error::UnknownAccount(id(3));
    assert_eq!(prepare(&shrunk, &stale), Err(unknown));
}

/// ("a removed account no longer names the account that took its index"): no
/// record of change names an account after the `Removed` that `prepare`
/// returned for it, even when what lapses on it would otherwise be recorded as
/// the pool is brought up to the time.
#[test]
fn nothing_is_recorded_for_an_account_after_its_removal() {
    let end = NOW + HOUR;
    let resting = Health::Resting {
        until: end,
        since: NOW,
    };
    let spent = account(2)
        .health(resting)
        .reading(Bucket::FiveHour, 0.99, NOW)
        .resets(Bucket::FiveHour, end);
    let mut pool = on_1(vec![account(1), spent]);
    let remove = Command::Remove { account: id(2) };
    assert_eq!(prepare(&pool, &remove), Ok(vec![Record::Removed(id(2))]));
    let changes = apply(&mut pool, &remove, end + HOUR).unwrap();
    let named: Vec<_> = changes
        .records
        .iter()
        .filter(|record| match record {
            Record::Quota { account, .. } | Record::Rests { account, .. } => *account == id(2),
            Record::Added(_)
            | Record::Removed(_)
            | Record::Renamed { .. }
            | Record::Disabled { .. }
            | Record::Cordoned { .. }
            | Record::Plan { .. }
            | Record::SubscriptionLost { .. }
            | Record::Current { .. }
            | Record::RuleSaved(_)
            | Record::RuleRemoved { .. } => false,
        })
        .collect();
    assert_eq!(named, Vec::<&Record>::new());
    assert_eq!(changes.events, [Event::Removed { account: id(2) }]);
}

/// ("rename refuses a name another account answers to, without touching the
/// config") and ("renameAccount refuses a name that would reach another
/// account, and changes nothing").
#[test]
fn rename_refuses_a_name_that_is_taken() {
    let mut pool = on_1(vec![account(1), account(2)]);
    let name = |text: &str| AccountName::new(text).unwrap();
    let rename = |to: &str| Command::Rename {
        account: id(2),
        name: name(to),
    };
    let before = pool.clone();
    let taken = (
        prepare(&pool, &rename("account-1")),
        apply(&mut pool, &rename("account-1"), NOW),
    );
    assert_eq!(
        (taken, &pool),
        ((Err(Error::NameTaken), Err(Error::NameTaken)), &before)
    );

    assert_eq!(prepare(&pool, &rename("account-2")), Ok(Vec::new()));
    let record = Record::Renamed {
        account: id(2),
        name: name("work"),
    };
    assert_eq!(prepare(&pool, &rename("work")), Ok(vec![record]));
    let changes = applied(&mut pool, rename("work"));
    let found = (changes.events, get(&pool, 2).name().as_str());
    assert_eq!(found, (vec![Event::Renamed { account: id(2) }], "work"));
}

/// ("an account removed on disk is dropped from the running fleet on reload"),
/// and 's difference: removing the current account leaves the provider with
/// none, and the next request picks by rank, with no ramp since no account came
/// before it (design note open point 2). The diversion memory and the
/// conversations' placements forget the account.
#[test]
fn removing_the_current_account_leaves_none_and_the_next_request_picks() {
    let weekly = |number: u64, days: u32| {
        account(number)
            .reading(Bucket::Weekly, 0.2, NOW)
            .resets(Bucket::Weekly, NOW + days * DAY)
    };
    let mut pool = on_1(vec![weekly(1, 2), weekly(2, 6), weekly(3, 4)]);
    let key = open(
        &mut pool,
        &tug_domain::SessionId::try_from("s").unwrap(),
        &Thread::None,
        None,
        NOW,
    );
    let opus = tug_domain::Request {
        conversation: Some(key.clone()),
        ..request(Family::Opus, None)
    };
    assert_eq!(
        served(&decide(&mut pool, &opus, &mut fresh(), NOW).0),
        Some((1, How::Current))
    );
    let memory = tug_domain::CursorKey::of(opus.model.as_ref(), None);

    let command = Command::Remove { account: id(1) };
    assert_eq!(prepare(&pool, &command), Ok(vec![Record::Removed(id(1))]));
    let changes = applied(&mut pool, command);
    let none = Record::Current {
        provider: Provider::Anthropic,
        current: Current::None,
    };
    assert_eq!(
        changes,
        Changes {
            records: vec![none],
            events: vec![Event::Removed { account: id(1) }],
            unblocked: Unblocked::default(),
        }
    );
    let standing = pool.standing(Provider::Anthropic);
    let placement = pool
        .conversations()
        .get(&key)
        .unwrap()
        .placement(Bucket::Weekly)
        .copied();
    let forgotten = (
        current(&pool),
        standing.served(memory),
        placement,
        pool.account(id(1)).is_none(),
    );
    assert_eq!(forgotten, (Current::None, None, None, true));

    let later = NOW + 40 * SECOND;
    let (decision, changes) = decide(&mut pool, &opus, &mut fresh(), later);
    let moved = Event::Moved {
        provider: Provider::Anthropic,
        from: None,
        to: id(3),
        why: MoveWhy::Rotation,
    };
    let found = (
        served(&decision),
        changes.events,
        current(&pool),
        get(&pool, 3).pace().ramp_from(),
    );
    assert_eq!(found, (Some((3, How::Moved)), vec![moved], auto(3), None));

    // Removing another account leaves the current one.
    let _ = applied(&mut pool, Command::Remove { account: id(2) });
    assert_eq!((current(&pool), pool.accounts().len()), (auto(3), 1));
}

/// The rule: a reload applies the thresholds, the advisor rule and the two
/// switches, and every account's priority and thresholds. The hold and the ramp
/// keep the values the pool started with, and the reload says that each that
/// changed needs a restart.
#[test]
fn a_reload_keeps_hold_and_ramp_and_says_so() {
    let mut pool = on_1(vec![account(1), account(2)]);
    let started = *pool.settings();
    let off = Ramp::new(false, 1.0, 1.0, Duration::from_millis(250), 30 * SECOND).unwrap();
    let lower = Thresholds::new(ratio(0.9), None, None, None, None);
    let new = Settings::default()
        .with_thresholds(lower)
        .with_advisor(AdvisorEligibility::Prefer)
        .with_prefer_soonest_weekly_reset(true)
        .with_switch_on_session_reset(false)
        .with_hold_seconds(30)
        .with_ramp(off);
    let own = AccountSettings::new(5, AccountThresholds::All(ratio(0.8)));
    let file = |name: &AccountName| {
        if name.as_str() == "account-2" {
            own.clone()
        } else {
            AccountSettings::default()
        }
    };
    let command = Command::Reload(Reload::new(&pool, new, file));
    assert_eq!(prepare(&pool, &command), Ok(Vec::new()));
    let changes = applied(&mut pool, command);
    let restart = |setting| Event::RestartNeeded { setting };
    let events = [
        restart(RestartSetting::Hold),
        restart(RestartSetting::Ramp),
        Event::PriorityChanged { account: id(2) },
    ];
    assert_eq!(changes.events, events);
    let now = *pool.settings();
    let kept = (now.hold(), *now.ramp());
    let taken = (
        *now.thresholds(),
        now.advisor(),
        now.prefer_soonest_weekly_reset(),
        now.switch_on_session_reset(),
    );
    assert_eq!(kept, (started.hold(), *started.ramp()));
    assert_eq!(taken, (lower, AdvisorEligibility::Prefer, true, false));
    let b = get(&pool, 2);
    assert_eq!(
        (b.priority(), b.thresholds()),
        (5, AccountThresholds::All(ratio(0.8)))
    );

    let same = Reload::new(&pool, Settings::default(), file);
    assert_eq!(applied(&mut pool, Command::Reload(same)).events, []);
}

/// ("a reload with a new access token still brings the account back") and
/// ("plan metadata from a profile and a config reload clears family holds", "an
/// unchanged disk plan does not overwrite a probed tier or clear its family
/// hold"): a new sign-in ends any error, and a plan that changed, by a tier it
/// reports or by the plan the Max and Pro flags name, drops the usage-credits
/// holds.
#[test]
fn a_new_sign_in_clears_the_error_and_a_plan_change_clears_the_holds() {
    let held = account(1).health(error()).hold(
        Family::Fable,
        tug_domain::CreditsReason::NotInPlan,
        NOW + DAY,
    );
    let rest = Health::Resting {
        until: NOW + DAY,
        since: NOW,
    };
    let mut pool = on_1(vec![held, account(2).health(rest.clone())]);
    let sign_in = |plan: Plan| Command::SignedIn {
        account: id(1),
        plan,
    };
    // And of the review: what a sign-in changes is on disk before its caller
    // hears of it, so `prepare` names every record `apply` then makes.
    let applied = |pool: &mut Pool, command: Command| {
        let prepared = prepare(pool, &command);
        let changes = applied(pool, command);
        assert_eq!(prepared, Ok(changes.records.clone()));
        changes
    };
    let seat = |tier: &str| Plan::new(None, None, Text::new(tier), None, None);
    let flags = |max, pro| Plan::new(None, None, None, max, pro);
    let holds = |pool: &Pool| get(pool, 1).credits().len();

    let changes = applied(&mut pool, sign_in(Plan::default()));
    let unchanged = (get(&pool, 1).health(), holds(&pool), changes.events);
    assert_eq!(
        unchanged,
        (&Health::Ok, 1, vec![Event::Recovered { account: id(1) }])
    );

    let changes = applied(&mut pool, sign_in(seat("old")));
    let plan = Record::Plan {
        account: id(1),
        plan: seat("old"),
    };
    assert_eq!((holds(&pool), changes.records.first()), (0, Some(&plan)));

    let fable = request(Family::Fable, None);
    let refusal = || Head::CreditsRequired {
        forbidden: false,
        scope: tug_domain::CreditsScope::Family {
            model: None,
            reason: tug_domain::CreditsReason::NotInPlan,
            detail: Text::new("Usage credits are required for this model.").unwrap(),
        },
    };
    let rearm = |pool: &mut Pool, at| {
        let _ = hear(pool, &fable, &mut fresh(), 1, refusal(), at);
    };
    rearm(&mut pool, NOW);
    let changes = applied(&mut pool, sign_in(seat("old")));
    assert_eq!((holds(&pool), changes), (1, Changes::default()));
    for (step, plan) in [flags(Some(true), None), flags(Some(false), Some(false))]
        .into_iter()
        .enumerate()
    {
        if step > 0 {
            rearm(&mut pool, NOW);
        }
        let changes = applied(&mut pool, sign_in(plan));
        let removed = changes
            .events
            .iter()
            .any(|event| matches!(event, Event::CreditsHoldEnded { removed: true, .. }));
        assert_eq!((holds(&pool), removed), (0, true), "step {step}");
    }

    let _ = applied(
        &mut pool,
        Command::SignedIn {
            account: id(2),
            plan: Plan::default(),
        },
    );
    assert_eq!(
        get(&pool, 2).health(),
        &rest,
        "a sign-in ends no quota rest"
    );
}

/// The rule (section 3.7): `prepare` changes nothing, names the
/// acknowledged record each command needs on disk first, and refuses what
/// `apply` would refuse, which then also changes nothing.
#[test]
fn prepare_changes_nothing_and_names_the_record() {
    let pool = on_1(vec![account(1), account(2).disabled()]);
    let name = |text: &str| AccountName::new(text).unwrap();
    let new = |number: u64, text: &str| {
        NewAccount::new(
            id(number),
            Provider::Anthropic,
            name(text),
            AccountSettings::default(),
            Plan::default(),
        )
    };
    let cases = [
        (
            Command::Switch { account: id(2) },
            Ok(vec![Record::Current {
                provider: Provider::Anthropic,
                current: Current::Chosen(id(2)),
            }]),
        ),
        (
            Command::Enable { account: id(2) },
            Ok(vec![Record::Disabled {
                account: id(2),
                disabled: false,
            }]),
        ),
        (
            Command::Disable { account: id(1) },
            Ok(vec![Record::Disabled {
                account: id(1),
                disabled: true,
            }]),
        ),
        (Command::Disable { account: id(2) }, Ok(Vec::new())),
        (
            Command::Rename {
                account: id(1),
                name: name("work"),
            },
            Ok(vec![Record::Renamed {
                account: id(1),
                name: name("work"),
            }]),
        ),
        (
            Command::Remove { account: id(2) },
            Ok(vec![Record::Removed(id(2))]),
        ),
        (
            Command::Reload(Reload::new(&pool, Settings::default(), |_| {
                AccountSettings::default()
            })),
            Ok(Vec::new()),
        ),
        (
            Command::Add(new(3, "new")),
            Ok(vec![Record::Added(new(3, "new"))]),
        ),
        (
            Command::SignedIn {
                account: id(1),
                plan: Plan::default(),
            },
            Ok(Vec::new()),
        ),
        (
            Command::Switch { account: id(9) },
            Err(Error::UnknownAccount(id(9))),
        ),
        (
            Command::Add(new(2, "new")),
            Err(Error::DuplicateAccount(id(2))),
        ),
        (Command::Add(new(3, "account-1")), Err(Error::NameTaken)),
    ];
    for (command, expected) in cases {
        let found = prepare(&pool, &command);
        assert_eq!(found, expected, "{command:?}");
        let mut applying = pool.clone();
        let result = apply(&mut applying, &command, NOW);
        if expected.is_err() {
            assert_eq!(
                (result.map(|_| ()), &applying),
                (expected.map(|_| ()), &pool),
                "{command:?}"
            );
        }
    }
}

/// "switching to a disabled account succeeds but reports it as ineligible",
/// "switching to a usable account reports it as eligible", "a manual switch
/// takes priority over automatic ranking and reports eligibility", "switching
/// to the highest-priority account is eligible" and "accounts at the same
/// priority do not preempt each other"; and the sooner reset of
/// `prefer_soonest_weekly_reset`.
#[test]
fn eligibility_after_a_switch() {
    let mut pool = on_1(vec![
        account(1).priority(-1),
        account(2),
        account(3),
        account(4).disabled(),
    ]);
    let changes = applied(&mut pool, Command::Switch { account: id(4) });
    let moved = Event::Moved {
        provider: Provider::Anthropic,
        from: Some(id(1)),
        to: id(4),
        why: MoveWhy::Switch,
    };
    let record = Record::Current {
        provider: Provider::Anthropic,
        current: chosen(4),
    };
    let switched = Changes {
        records: vec![record],
        events: vec![Event::Switched { account: id(4) }, moved],
        unblocked: Unblocked::SHARED,
    };
    assert_eq!(changes, switched);
    let of = |pool: &Pool, number: u64| eligibility(pool, get(pool, number), NOW);
    assert_eq!(of(&pool, 4), Eligibility::Cannot(Reason::Disabled));

    let changes = applied(&mut pool, Command::Switch { account: id(2) });
    assert!(
        changes
            .events
            .contains(&Event::ChoiceReleased { account: id(4) })
    );
    let found = [2, 3, 1].map(|number| of(&pool, number));
    let expected = [
        Eligibility::Eligible,
        Eligibility::OutrankedByPriority(id(1)),
        Eligibility::Eligible,
    ];
    assert_eq!(found, expected);
    let opus = request(Family::Opus, None);
    assert_eq!(
        served(&decide(&mut pool, &opus, &mut fresh(), NOW).0),
        Some((2, How::Current))
    );

    let weekly = |number: u64, days: u32| {
        account(number)
            .reading(Bucket::Weekly, 0.2, NOW)
            .resets(Bucket::Weekly, NOW + days * DAY)
    };
    let sooner = settings(AdvisorEligibility::Strict, true, true);
    let pool = pool_on(sooner, auto(1), build_all(vec![weekly(1, 6), weekly(2, 2)]));
    assert_eq!(of(&pool, 1), Eligibility::OutrankedByReset(id(2)));
    let pool = pool_on(
        sooner,
        chosen(1),
        build_all(vec![weekly(1, 6), weekly(2, 2)]),
    );
    assert_eq!(of(&pool, 1), Eligibility::Eligible);
}

/// And the rule: the proxy reads a stream's head exactly when `learn` would act
/// on a failure there, which `has_detour` says: once a request, never on a
/// credits recheck, while a resend is left and another account outside its
/// pause can take it.
#[test]
fn has_detour_says_whether_a_failed_stream_would_detour() {
    let opus = request(Family::Opus, None);
    let failed = || Head::StreamFailed {
        readings: Readings::default(),
    };
    let detours = |pool: &mut Pool, attempt: &mut Attempt| {
        let says = has_detour(pool, &opus, attempt, id(1), NOW);
        let out = sent(pool, &opus, attempt, 1, NOW);
        let next = learn(
            pool,
            &opus,
            attempt,
            Outcome::Head {
                sent: out,
                head: failed(),
            },
            NOW,
        )
        .0;
        (says, next == Next::Choose { after: None })
    };
    let mut pair = on_1(vec![account(1), account(2)]);
    assert_eq!(detours(&mut pair.clone(), &mut fresh()), (true, true));
    let mut attempt = fresh();
    let _ = detours(&mut pair, &mut attempt);
    let _ = decide(&mut pair, &opus, &mut attempt, NOW);
    let mut again = attempt.clone();
    let second = has_detour(&pair, &opus, &again, id(2), NOW);
    let out = sent(&mut pair, &opus, &mut again, 2, NOW);
    let next = learn(
        &mut pair,
        &opus,
        &mut again,
        Outcome::Head {
            sent: out,
            head: failed(),
        },
        NOW,
    )
    .0;
    assert_eq!(
        (second, matches!(next, Next::Relay(_))),
        (false, true),
        "the one detour is spent"
    );

    let mut alone = on_1(vec![account(1)]);
    assert_eq!(detours(&mut alone, &mut fresh()), (false, false));
    let mut paused = on_1(vec![account(1), account(2)]);
    let _ = hear(&mut paused, &opus, &mut fresh(), 2, per_minute(30), NOW);
    assert_eq!(detours(&mut paused, &mut fresh()), (false, false));
}
