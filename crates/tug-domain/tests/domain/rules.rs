//! Domain tests: pins (`B1..B4`, `B6`, `B7`, `B9`, `B10`), reservations
//! (`C1..C4`, `C6`, `C7`, permanent reservations, reload preemption), model
//! holds & blocklists (`E1`, `E2`, `E4..E7`), cordon & release (`G3`),
//! `F-34(c)` credits-recheck bounce fix, and property invariants.

use std::time::Duration;

use tug_domain::{
    AccountChoice, AccountSettings, Admit, AdvisorEligibility, Answer, Attempt, Bucket, Command,
    ConfigRules, CreditsReason, Error, ErrorCode, ErrorReason, Event, ExhaustedCode, Family,
    Health, How, LaunchId, Model, ModelChoice, ModelId, ModelPattern, OnUnavailable, Pool,
    ProfileName, Provider, Reason, Record, Reload, Reply, Request, Reservation, ReserveOthers,
    Restored, Role, Rule, RuleEnd, RuleEndReason, RuleId, RuleName, RuleScope, SessionId, Settings,
    Text, Thread, Time, When, active_reservations, admit, advance, apply, cordon_remaining, decide,
    eligibility, find_family_block, next_for, open, prepare, why_not,
};

use super::support::{
    DAY, HOUR, NOW, SECOND, account, auto, build_all, current, id, model, pool_on, served, weekly,
};

fn sid(raw: &str) -> SessionId {
    SessionId::try_from(raw).unwrap()
}

fn rid(raw: &str) -> RuleId {
    RuleId::try_from(raw).unwrap()
}

fn rname(raw: &str) -> RuleName {
    RuleName::new(raw).unwrap()
}

fn pname(raw: &str) -> ProfileName {
    ProfileName::new(raw).unwrap()
}

fn pat(raw: &str) -> ModelPattern {
    ModelPattern::new(raw).unwrap()
}

fn base_rule(id_str: &str, scope: RuleScope, at: Time) -> Rule {
    Rule {
        id: rid(id_str),
        scope,
        when: When::default(),
        accounts: None,
        model: None,
        reserve: None,
        bucket: None,
        color: None,
        on_unavailable: None,
        ends: RuleEnd::Cleared,
        created_at: at,
        last_seen_at: at,
        order: 0,
    }
}

struct ReqSpec<'a> {
    session: Option<&'a str>,
    launch: Option<LaunchId>,
    profile: Option<&'a str>,
    family: Family,
    advisor: Option<Family>,
    role: Role,
}

fn req_for(pool: &mut Pool, spec: ReqSpec<'_>, now: Time) -> Request {
    let conversation = spec
        .session
        .map(|s| open(pool, &sid(s), &Thread::None, None, now));
    Request {
        provider: Provider::Anthropic,
        model: Some(model(spec.family)),
        advisor: spec.advisor.map(model),
        conversation,
        launch: spec.launch,
        profile: spec.profile.map(pname),
        role: spec.role,
        completion: true,
    }
}

fn main_req(pool: &mut Pool, session: &str, family: Family, now: Time) -> Request {
    req_for(
        pool,
        ReqSpec {
            session: Some(session),
            launch: None,
            profile: None,
            family,
            advisor: None,
            role: Role::Main,
        },
        now,
    )
}

fn run_decide(pool: &mut Pool, request: &Request, now: Time) -> Answer {
    let mut attempt = Attempt::new(pool.settings());
    let (decision, _) = decide(pool, request, &mut attempt, now);
    decision.answer
}

fn served_for(pool: &mut Pool, request: &Request, now: Time) -> Option<(u64, How)> {
    let mut attempt = Attempt::new(pool.settings());
    let (decision, _) = decide(pool, request, &mut attempt, now);
    served(&decision)
}

fn two_account_pool() -> Pool {
    pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY), weekly(2, 0.2, 5 * DAY)]),
    )
}

fn add_pin(pool: &mut Pool, rule_id: &str, session: &str, choice: AccountChoice, at: Time) {
    let mut pin = base_rule(rule_id, RuleScope::Session(sid(session)), at);
    pin.accounts = Some(choice);
    let _ = apply(pool, &Command::AddRule(pin), at).unwrap();
}

fn add_reservation(pool: &mut Pool, rule_id: &str, session: &str, res: Reservation, at: Time) {
    let mut rule = base_rule(rule_id, RuleScope::Session(sid(session)), at);
    rule.reserve = Some(res);
    let _ = apply(pool, &Command::AddRule(rule), at).unwrap();
}

fn res(
    account: u64,
    models: Vec<ModelPattern>,
    others: ReserveOthers,
    permanent: bool,
) -> Reservation {
    Reservation {
        account: id(account),
        models,
        others,
        permanent,
    }
}

/// Scenario B1: session hard pin holds one session on its pinned account,
/// bypasses disabled / entitlement / credits / resting / threshold, refuses
/// errored (502) and removed (404), and never leaks to other sessions.
#[test]
fn b1_session_hard_pin_bypasses_soft_blocks_and_isolates_sessions() {
    let mut pool = two_account_pool();
    add_pin(
        &mut pool,
        "pin-s1",
        "s1",
        AccountChoice::Only(vec![id(2)]),
        NOW,
    );

    let r1 = main_req(&mut pool, "s1", Family::Opus, NOW + SECOND);
    let r2 = main_req(&mut pool, "s2", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool, &r1, NOW + SECOND),
        Some((2, How::Pinned))
    );
    assert_eq!(
        served_for(&mut pool, &r2, NOW + SECOND),
        Some((1, How::Current))
    );
    assert_eq!(current(&pool), auto(1));

    let _ = apply(
        &mut pool,
        &Command::Disable { account: id(2) },
        NOW + 2 * SECOND,
    )
    .unwrap();
    let r1b = main_req(&mut pool, "s1", Family::Opus, NOW + 3 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r1b, NOW + 3 * SECOND),
        Some((2, How::Pinned))
    );

    let _ = apply(
        &mut pool,
        &Command::Remove { account: id(2) },
        NOW + 4 * SECOND,
    )
    .unwrap();
    let rg = main_req(&mut pool, "s1", Family::Opus, NOW + 5 * SECOND);
    assert_eq!(
        run_decide(&mut pool, &rg, NOW + 5 * SECOND),
        Answer::Refuse(Reply::PinnedAccountGone {
            rule: rid("pin-s1"),
        })
    );
}

#[test]
fn b1_hard_pin_bypasses_soft_holds_and_refuses_errored_with_502() {
    let blocked = account(2)
        .disabled()
        .reading(Bucket::Weekly, 0.99, NOW)
        .resets(Bucket::Weekly, NOW + HOUR)
        .health(Health::Resting {
            until: NOW + HOUR,
            since: NOW,
        })
        .entitlement(NOW + HOUR)
        .hold(Family::Opus, CreditsReason::AllowanceSpent, NOW + HOUR);
    let mut pool_blocked = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY), blocked]),
    );
    add_pin(
        &mut pool_blocked,
        "pin-s1",
        "s1",
        AccountChoice::Only(vec![id(2)]),
        NOW,
    );
    let rb = main_req(&mut pool_blocked, "s1", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool_blocked, &rb, NOW + SECOND),
        Some((2, How::Pinned))
    );

    let err_acc = account(2).health(Health::Error(ErrorReason::new(
        ErrorCode::RefreshRejected,
        Text::new("token revoked").unwrap(),
        NOW,
        None,
    )));
    let mut pool_err = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY), err_acc]),
    );
    add_pin(
        &mut pool_err,
        "pin-s1",
        "s1",
        AccountChoice::Only(vec![id(2)]),
        NOW,
    );
    let re = main_req(&mut pool_err, "s1", Family::Opus, NOW + SECOND);
    assert!(matches!(
        run_decide(&mut pool_err, &re, NOW + SECOND),
        Answer::Refuse(Reply::PinnedAccountError { account, .. }) if account == id(2)
    ));
}

/// Scenario B2: soft pin prefers account while available, falls back to pool
/// by default, refuses immediately on `on_unavailable = Fail`, and waits on
/// `on_unavailable = Wait`.
#[test]
fn b2_session_soft_pin_and_on_unavailable_policies() {
    let mut pool = two_account_pool();
    add_pin(
        &mut pool,
        "soft-s1",
        "s1",
        AccountChoice::Prefer(vec![id(2)]),
        NOW,
    );

    let r = main_req(&mut pool, "s1", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool, &r, NOW + SECOND),
        Some((2, How::Pinned))
    );

    let _ = apply(
        &mut pool,
        &Command::Disable { account: id(2) },
        NOW + 2 * SECOND,
    )
    .unwrap();
    let r2 = main_req(&mut pool, "s1", Family::Opus, NOW + 3 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r2, NOW + 3 * SECOND),
        Some((1, How::Current))
    );

    let mut soft_fail = base_rule(
        "soft-s1-fail",
        RuleScope::Session(sid("s1")),
        NOW + 4 * SECOND,
    );
    soft_fail.accounts = Some(AccountChoice::Prefer(vec![id(2)]));
    soft_fail.on_unavailable = Some(OnUnavailable::Fail);
    let _ = apply(&mut pool, &Command::AddRule(soft_fail), NOW + 4 * SECOND).unwrap();
    let r3 = main_req(&mut pool, "s1", Family::Opus, NOW + 5 * SECOND);
    assert!(matches!(
        run_decide(&mut pool, &r3, NOW + 5 * SECOND),
        Answer::Refuse(Reply::RuleUnavailable { rule, .. }) if rule == rid("soft-s1-fail")
    ));

    let resting_2 = account(2).health(Health::Resting {
        until: NOW + 10 * SECOND,
        since: NOW,
    });
    let mut wait_pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY), resting_2]),
    );
    let mut soft_wait = base_rule("soft-wait", RuleScope::Session(sid("s1")), NOW);
    soft_wait.accounts = Some(AccountChoice::Prefer(vec![id(2)]));
    soft_wait.on_unavailable = Some(OnUnavailable::Wait);
    let _ = apply(&mut wait_pool, &Command::AddRule(soft_wait), NOW).unwrap();
    let rw = main_req(&mut wait_pool, "s1", Family::Opus, NOW + SECOND);
    assert!(matches!(
        run_decide(&mut wait_pool, &rw, NOW + SECOND),
        Answer::Wait { .. }
    ));
}

/// Scenarios B3 and B4: model-scoped pin and multi-account ordered pin.
#[test]
fn b3_b4_model_scoped_and_multi_account_pins() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            weekly(1, 0.2, 2 * DAY),
            weekly(2, 0.2, 5 * DAY).disabled(),
            weekly(3, 0.2, 6 * DAY),
        ]),
    );
    let mut fable_pin = base_rule("fable-pin", RuleScope::Session(sid("s1")), NOW);
    fable_pin.when.models = vec![pat("*fable*")];
    fable_pin.accounts = Some(AccountChoice::Prefer(vec![id(2), id(3)]));
    let _ = apply(&mut pool, &Command::AddRule(fable_pin), NOW).unwrap();

    let rf = main_req(&mut pool, "s1", Family::Fable, NOW + SECOND);
    let ro = main_req(&mut pool, "s1", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool, &rf, NOW + SECOND),
        Some((3, How::Pinned))
    );
    assert_eq!(
        served_for(&mut pool, &ro, NOW + SECOND),
        Some((1, How::Current))
    );
}

/// Scenario B6: session rule overrides launch rule, and a higher-scope `Prefer`
/// is kept in the allowed set when a lower scope sets `Only`.
#[test]
fn b6_session_rule_overrides_launch_rule_and_prefer_widens_lower_only() {
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![
            weekly(1, 0.2, 2 * DAY),
            weekly(2, 0.2, 5 * DAY),
            weekly(3, 0.2, 6 * DAY),
        ]),
    );
    let lid = LaunchId::from(42);
    let mut launch_rule = base_rule("launch-42", RuleScope::Launch(lid), NOW);
    launch_rule.accounts = Some(AccountChoice::Only(vec![id(2)]));
    let _ = apply(
        &mut pool,
        &Command::LaunchStarted {
            launch: lid,
            profile: None,
            rule: Some(launch_rule),
            at: NOW,
        },
        NOW,
    )
    .unwrap();

    let launch_req = |p: &mut Pool, at: Time| {
        req_for(
            p,
            ReqSpec {
                session: Some("s1"),
                launch: Some(lid),
                profile: None,
                family: Family::Opus,
                advisor: None,
                role: Role::Main,
            },
            at,
        )
    };
    let r_launch = launch_req(&mut pool, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool, &r_launch, NOW + SECOND),
        Some((2, How::Pinned))
    );

    add_pin(
        &mut pool,
        "sess-soft",
        "s1",
        AccountChoice::Prefer(vec![id(3)]),
        NOW + 2 * SECOND,
    );
    let r_sess = launch_req(&mut pool, NOW + 3 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_sess, NOW + 3 * SECOND),
        Some((3, How::Pinned))
    );

    let _ = apply(
        &mut pool,
        &Command::Disable { account: id(3) },
        NOW + 4 * SECOND,
    )
    .unwrap();
    let r_fallback = launch_req(&mut pool, NOW + 5 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_fallback, NOW + 5 * SECOND),
        Some((2, How::Pinned))
    );

    add_pin(
        &mut pool,
        "sess-hard",
        "s1",
        AccountChoice::Only(vec![id(1)]),
        NOW + 6 * SECOND,
    );
    let r_hard = launch_req(&mut pool, NOW + 7 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_hard, NOW + 7 * SECOND),
        Some((1, How::Pinned))
    );
}

/// Scenarios B7, B9, B10: profile activation on launch, timed rule expiry,
/// and standing rule route + weekly bucket override.
#[test]
fn b7_b9_b10_profile_timed_expiry_and_standing_route_bucket_override() {
    let mut prof = base_rule(
        "profile:fable-team",
        RuleScope::Profile(pname("fable-team")),
        NOW,
    );
    prof.reserve = Some(Reservation {
        account: id(2),
        models: vec![pat("*fable*")],
        others: ReserveOthers::Never,
        permanent: false,
    });
    let mut standing = base_rule(
        "standing:sonnet-on-2",
        RuleScope::Standing(rname("sonnet-on-2")),
        NOW,
    );
    standing.when.models = vec![pat("*sonnet*")];
    standing.accounts = Some(AccountChoice::Only(vec![id(2)]));
    standing.bucket = Some(Bucket::Fable);

    let acc2 = weekly(2, 0.2, 5 * DAY)
        .reading(Bucket::Fable, 0.99, NOW)
        .resets(Bucket::Fable, NOW + HOUR);
    let (mut pool, _) = Pool::new_with_rules(
        Settings::default(),
        build_all(vec![weekly(1, 0.2, 2 * DAY), acc2]),
        [Restored::default(); Provider::COUNT],
        Vec::new(),
        ConfigRules {
            standing: vec![standing],
            profiles: vec![prof],
        },
        Vec::new(),
        NOW,
    )
    .unwrap();

    assert!(active_reservations(&pool, NOW + SECOND).is_empty());

    let lid = LaunchId::from(7);
    let _ = apply(
        &mut pool,
        &Command::LaunchStarted {
            launch: lid,
            profile: Some(pname("fable-team")),
            rule: None,
            at: NOW + 2 * SECOND,
        },
        NOW + 2 * SECOND,
    )
    .unwrap();
    assert_eq!(active_reservations(&pool, NOW + 3 * SECOND).len(), 1);

    let sonnet = model(Family::Sonnet);
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            Some(&sonnet),
            None,
            NOW + 3 * SECOND
        ),
        Some(Reason::Route)
    );
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(2)).unwrap(),
            Some(&sonnet),
            None,
            NOW + 3 * SECOND
        ),
        Some(Reason::Quota)
    );

    let _ = apply(
        &mut pool,
        &Command::LaunchEnded {
            launch: lid,
            at: NOW + 4 * SECOND,
        },
        NOW + 4 * SECOND,
    )
    .unwrap();
    assert!(active_reservations(&pool, NOW + 5 * SECOND).is_empty());

    let mut timed = base_rule("timed-pin", RuleScope::Session(sid("s1")), NOW + 5 * SECOND);
    timed.accounts = Some(AccountChoice::Only(vec![id(2)]));
    timed.ends = RuleEnd::At(NOW + 10 * SECOND);
    let _ = apply(&mut pool, &Command::AddRule(timed), NOW + 5 * SECOND).unwrap();
    let r_before = main_req(&mut pool, "s1", Family::Opus, NOW + 6 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_before, NOW + 6 * SECOND),
        Some((2, How::Pinned))
    );

    let ch = advance(&mut pool, NOW + 10 * SECOND);
    assert!(ch.events.iter().any(|e| matches!(
        e,
        Event::RuleEnded { id, reason: RuleEndReason::Expired } if *id == rid("timed-pin")
    )));
    let r_after = main_req(&mut pool, "s1", Family::Opus, NOW + 11 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_after, NOW + 11 * SECOND),
        Some((1, How::Current))
    );
}

/// Scenario C1: whole-account exclusive reservation excludes outsiders.
#[test]
fn c1_whole_account_exclusive_reservation_refuses_outsider() {
    let mut single = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY)]),
    );
    add_reservation(
        &mut single,
        "res-s1",
        "s1",
        res(1, Vec::new(), ReserveOthers::Never, false),
        NOW,
    );

    let r1 = main_req(&mut single, "s1", Family::Opus, NOW + SECOND);
    let r2 = main_req(&mut single, "s2", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut single, &r1, NOW + SECOND),
        Some((1, How::Reserved))
    );
    assert!(matches!(
        run_decide(&mut single, &r2, NOW + SECOND),
        Answer::Refuse(Reply::Reserved { account, rule, .. }) if account == id(1) && rule == rid("res-s1")
    ));
}

/// Scenario C2: model-scoped exclusive reservation (`*fable*`) leaves Opus
/// available to outsiders and obeys `advisor_eligibility` (`Strict` vs `Prefer`).
#[test]
fn c2_model_scoped_reservation_and_advisor_eligibility() {
    let mut pool = two_account_pool();
    add_reservation(
        &mut pool,
        "res-fable",
        "s1",
        res(1, vec![pat("*fable*")], ReserveOthers::Never, false),
        NOW,
    );

    let s2_opus = main_req(&mut pool, "s2", Family::Opus, NOW + SECOND);
    let s2_fable = main_req(&mut pool, "s2", Family::Fable, NOW + SECOND);
    let s2_adv = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s2"),
            launch: None,
            profile: None,
            family: Family::Opus,
            advisor: Some(Family::Fable),
            role: Role::Main,
        },
        NOW + SECOND,
    );
    assert_eq!(
        served_for(&mut pool, &s2_opus, NOW + SECOND),
        Some((1, How::Current))
    );
    assert_eq!(
        served_for(&mut pool, &s2_fable, NOW + SECOND),
        Some((2, How::Diverted))
    );
    assert_eq!(
        served_for(&mut pool, &s2_adv, NOW + SECOND),
        Some((2, How::Diverted))
    );

    let mut prefer_pool = pool_on(
        Settings::default().with_advisor(AdvisorEligibility::Prefer),
        auto(1),
        build_all(vec![weekly(1, 0.2, 2 * DAY)]),
    );
    add_reservation(
        &mut prefer_pool,
        "res-fable",
        "s1",
        res(1, vec![pat("*fable*")], ReserveOthers::Never, false),
        NOW,
    );
    let r_pref = req_for(
        &mut prefer_pool,
        ReqSpec {
            session: Some("s2"),
            launch: None,
            profile: None,
            family: Family::Opus,
            advisor: Some(Family::Fable),
            role: Role::Main,
        },
        NOW + SECOND,
    );
    assert_eq!(
        served_for(&mut prefer_pool, &r_pref, NOW + SECOND),
        Some((1, How::Current))
    );
}

/// Scenario C3: overflow reservation lets outsiders use the account only as a
/// last resort without moving `Standing::current`.
#[test]
fn c3_overflow_reservation_is_last_resort_for_outsiders() {
    let mut ov_pool = two_account_pool();
    add_reservation(
        &mut ov_pool,
        "res-ov",
        "s1",
        res(1, Vec::new(), ReserveOthers::Overflow, false),
        NOW,
    );
    let o_s1 = main_req(&mut ov_pool, "s1", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut ov_pool, &o_s1, NOW + SECOND),
        Some((1, How::Reserved))
    );
    let o_s2 = main_req(&mut ov_pool, "s2", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut ov_pool, &o_s2, NOW + SECOND),
        Some((2, How::Diverted))
    );

    let _ = apply(
        &mut ov_pool,
        &Command::Disable { account: id(2) },
        NOW + 2 * SECOND,
    )
    .unwrap();
    let cur_before = current(&ov_pool);
    let o_s2_ov = main_req(&mut ov_pool, "s2", Family::Opus, NOW + 3 * SECOND);
    assert_eq!(
        served_for(&mut ov_pool, &o_s2_ov, NOW + 3 * SECOND),
        Some((1, How::Overflow))
    );
    assert_eq!(current(&ov_pool), cur_before);
}

/// Scenario C4: reservation overlap checks (disjoint models allowed on same
/// account, overlapping patterns or known models refused, unseen model goes to
/// older reservation, profile reservation preempts saved hard pin on reload).
#[test]
fn c4_overlap_disjoint_models_older_wins_unseen_and_reload_preemption() {
    let mut pool = two_account_pool();
    pool.seed_known_models([
        ModelId::new("claude-fable-5").unwrap(),
        ModelId::new("claude-opus-5").unwrap(),
    ]);

    add_reservation(
        &mut pool,
        "res-fable",
        "s1",
        res(1, vec![pat("*fable*")], ReserveOthers::Never, false),
        NOW,
    );

    let mut r_dup = base_rule("res-dup", RuleScope::Session(sid("s2")), NOW + SECOND);
    r_dup.reserve = Some(res(1, vec![pat("*fable*")], ReserveOthers::Never, false));
    assert!(matches!(
        apply(&mut pool, &Command::AddRule(r_dup), NOW + SECOND),
        Err(Error::RuleOverlap { account, .. }) if account == id(1)
    ));

    add_reservation(
        &mut pool,
        "res-opus",
        "s2",
        res(1, vec![pat("*opus*")], ReserveOthers::Never, false),
        NOW + 2 * SECOND,
    );

    let hybrid = Model::new(ModelId::new("claude-fable-opus-9").unwrap(), Family::Other);
    let conv_s1 = open(&mut pool, &sid("s1"), &Thread::None, None, NOW + 3 * SECOND);
    let conv_s2 = open(&mut pool, &sid("s2"), &Thread::None, None, NOW + 3 * SECOND);
    let req_s1 = Request {
        provider: Provider::Anthropic,
        model: Some(hybrid.clone()),
        advisor: None,
        conversation: Some(conv_s1),
        launch: None,
        profile: None,
        role: Role::Main,
        completion: true,
    };
    let req_s2 = Request {
        provider: Provider::Anthropic,
        model: Some(hybrid),
        advisor: None,
        conversation: Some(conv_s2),
        launch: None,
        profile: None,
        role: Role::Main,
        completion: true,
    };
    assert_eq!(
        served_for(&mut pool, &req_s1, NOW + 3 * SECOND),
        Some((1, How::Reserved))
    );
    assert_eq!(
        served_for(&mut pool, &req_s2, NOW + 3 * SECOND),
        Some((2, How::Diverted))
    );

    add_pin(
        &mut pool,
        "pin-s3",
        "s3",
        AccountChoice::Only(vec![id(2)]),
        NOW + 4 * SECOND,
    );
    let mut prof_res = base_rule(
        "profile:boss",
        RuleScope::Profile(pname("boss")),
        NOW + 5 * SECOND,
    );
    prof_res.reserve = Some(Reservation {
        account: id(2),
        models: Vec::new(),
        others: ReserveOthers::Never,
        permanent: true,
    });
    let reload = Reload::new(&pool, Settings::default(), |_| AccountSettings::default())
        .with_rules(ConfigRules {
            standing: Vec::new(),
            profiles: vec![prof_res],
        });
    let ch = apply(&mut pool, &Command::Reload(reload), NOW + 5 * SECOND).unwrap();
    assert!(ch.events.iter().any(|e| matches!(
        e,
        Event::RuleEnded { id, reason: RuleEndReason::PreemptedByConfig } if *id == rid("pin-s3")
    )));
    assert!(pool.rules().get(&rid("pin-s3")).is_none());
}

/// Scenarios C6 and C7: non-permanent reservation idle/session-end release
/// (keeping pin) and 7-day cleanup vs permanent reservation surviving all of
/// them until explicit removal.
#[test]
fn c6_c7_reservation_lifetimes_idle_exit_cleanup_and_permanent() {
    let mut pool = two_account_pool();

    let mut r_temp = base_rule("temp-s1", RuleScope::Session(sid("s1")), NOW);
    r_temp.accounts = Some(AccountChoice::Prefer(vec![id(1)]));
    r_temp.reserve = Some(Reservation {
        account: id(1),
        models: vec![pat("*fable*")],
        others: ReserveOthers::Never,
        permanent: false,
    });
    let _ = apply(&mut pool, &Command::AddRule(r_temp), NOW).unwrap();
    add_reservation(
        &mut pool,
        "perm-s2",
        "s2",
        res(2, Vec::new(), ReserveOthers::Never, true),
        NOW,
    );

    let after_2h = NOW + Duration::from_secs(7200);
    let ch_2h = advance(&mut pool, after_2h);
    assert!(ch_2h.events.iter().any(|e| matches!(
        e,
        Event::ReservationReleased { id, reason: RuleEndReason::Idle, .. } if *id == rid("temp-s1")
    )));
    let kept = pool
        .rules()
        .get(&rid("temp-s1"))
        .expect("pin kept after idle release");
    assert!(kept.reserve.is_none());
    assert!(kept.accounts.is_some());
    assert!(pool.rules().get(&rid("perm-s2")).unwrap().reserve.is_some());

    let _ = apply(
        &mut pool,
        &Command::SessionEnded {
            session: sid("s2"),
            at: after_2h + SECOND,
        },
        after_2h + SECOND,
    )
    .unwrap();
    assert!(pool.rules().get(&rid("perm-s2")).is_some());

    let after_7d = NOW + 7 * DAY;
    let ch_7d = advance(&mut pool, after_7d);
    assert!(ch_7d.events.iter().any(|e| matches!(
        e,
        Event::RuleEnded { id, reason: RuleEndReason::Idle } if *id == rid("temp-s1")
    )));
    assert!(pool.rules().get(&rid("temp-s1")).is_none());
    assert!(pool.rules().get(&rid("perm-s2")).is_some());

    let _ = apply(
        &mut pool,
        &Command::Unreserve {
            account: id(2),
            holder: None,
            models: Vec::new(),
            at: after_7d + SECOND,
        },
        after_7d + SECOND,
    )
    .unwrap();
    assert!(pool.rules().get(&rid("perm-s2")).is_none());
}

/// Scenarios E1, E4, E5: `model.only` applies to main task only (subagents
/// exempt), session overrides launch, and `ClearModelHold` clears only holds.
#[test]
fn e1_e4_e5_model_holds_subagent_exemption_and_clear() {
    let mut pool = two_account_pool();
    let lid = LaunchId::from(9);
    let mut launch_hold = base_rule("launch-hold", RuleScope::Launch(lid), NOW);
    launch_hold.model = Some(ModelChoice::Only(vec![pat("*opus*")]));
    let _ = apply(
        &mut pool,
        &Command::LaunchStarted {
            launch: lid,
            profile: None,
            rule: Some(launch_hold),
            at: NOW,
        },
        NOW,
    )
    .unwrap();

    let main_fable = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s1"),
            launch: Some(lid),
            profile: None,
            family: Family::Fable,
            advisor: None,
            role: Role::Main,
        },
        NOW + SECOND,
    );
    let sub_haiku = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s1"),
            launch: Some(lid),
            profile: None,
            family: Family::Haiku,
            advisor: None,
            role: Role::Subagent,
        },
        NOW + SECOND,
    );
    assert!(matches!(
        run_decide(&mut pool, &main_fable, NOW + SECOND),
        Answer::Refuse(Reply::ModelHeld { rule, .. }) if rule == rid("launch-hold")
    ));
    assert_eq!(
        served_for(&mut pool, &sub_haiku, NOW + SECOND),
        Some((1, How::Current))
    );

    let mut sess_hold = base_rule("sess-hold", RuleScope::Session(sid("s1")), NOW + 2 * SECOND);
    sess_hold.model = Some(ModelChoice::Only(vec![pat("*fable*")]));
    let _ = apply(&mut pool, &Command::AddRule(sess_hold), NOW + 2 * SECOND).unwrap();
    let main_fable2 = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s1"),
            launch: Some(lid),
            profile: None,
            family: Family::Fable,
            advisor: None,
            role: Role::Main,
        },
        NOW + 3 * SECOND,
    );
    assert_eq!(
        served_for(&mut pool, &main_fable2, NOW + 3 * SECOND),
        Some((1, How::Current))
    );

    let _ = apply(
        &mut pool,
        &Command::ClearModelHold {
            session: sid("s1"),
            at: NOW + 4 * SECOND,
        },
        NOW + 4 * SECOND,
    )
    .unwrap();
    assert!(pool.rules().get(&rid("sess-hold")).is_none());
}

/// Scenarios E2, E6, E7: `model.never` blocks main, subagent, and advisor even
/// on hard pins; `find_family_block` detects blocked families.
#[test]
fn e2_e6_e7_model_never_blocks_all_roles_and_advisor() {
    let mut pool = two_account_pool();
    let mut pin_and_never = base_rule("pin-s2", RuleScope::Session(sid("s2")), NOW);
    pin_and_never.accounts = Some(AccountChoice::Only(vec![id(2)]));
    pin_and_never.model = Some(ModelChoice::Never(vec![pat("*fable*")]));
    let _ = apply(&mut pool, &Command::AddRule(pin_and_never), NOW).unwrap();

    let s2_sub = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s2"),
            launch: None,
            profile: None,
            family: Family::Fable,
            advisor: None,
            role: Role::Subagent,
        },
        NOW + SECOND,
    );
    let s2_adv = req_for(
        &mut pool,
        ReqSpec {
            session: Some("s2"),
            launch: None,
            profile: None,
            family: Family::Opus,
            advisor: Some(Family::Fable),
            role: Role::Main,
        },
        NOW + SECOND,
    );
    assert!(matches!(
        run_decide(&mut pool, &s2_sub, NOW + SECOND),
        Answer::Refuse(Reply::ModelBlocked { .. })
    ));
    assert!(matches!(
        run_decide(&mut pool, &s2_adv, NOW + SECOND),
        Answer::Refuse(Reply::ModelBlocked { .. })
    ));

    let samples = [model(Family::Fable), model(Family::Opus)];
    assert_eq!(
        find_family_block(&[pat("*fable*")], Family::Fable, &samples),
        Some(&pat("*fable*"))
    );
    assert_eq!(
        find_family_block(&[pat("*fable*")], Family::Opus, &samples),
        None
    );
}

fn setup_cordoned_pool(cordon_at: Time) -> Pool {
    let mut pool = two_account_pool();
    add_pin(
        &mut pool,
        "pre-pin",
        "s2",
        AccountChoice::Prefer(vec![id(1)]),
        NOW,
    );
    let r_s1 = main_req(&mut pool, "s1", Family::Opus, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool, &r_s1, NOW + SECOND),
        Some((1, How::Current))
    );

    let cordon_cmd = Command::Cordon {
        account: id(1),
        at: cordon_at,
    };
    assert_eq!(
        prepare(&pool, &cordon_cmd).unwrap(),
        vec![Record::Cordoned {
            account: id(1),
            since: Some(cordon_at),
        }]
    );
    let ch = apply(&mut pool, &cordon_cmd, cordon_at).unwrap();
    assert!(ch.events.contains(&Event::Cordoned { account: id(1) }));
    pool
}

/// Scenario G3 (part 1): cordon keeps existing conversations and pre-cordon
/// pins while blocking new work and new pins.
#[test]
fn g3_cordon_keeps_existing_work_and_blocks_new() {
    let cordon_at = NOW + 5 * SECOND;
    let mut pool = setup_cordoned_pool(cordon_at);

    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            None,
            None,
            cordon_at + SECOND
        ),
        Some(Reason::Cordoned)
    );
    assert!(matches!(
        eligibility(&pool, pool.account(id(1)).unwrap(), cordon_at + SECOND),
        tug_domain::Eligibility::Cannot(Reason::Cordoned)
    ));
    assert_eq!(cordon_remaining(&pool, id(1), 0, cordon_at + SECOND), 1);
    assert_eq!(cordon_remaining(&pool, id(1), 3, cordon_at + SECOND), 3);

    let r_s1_next = main_req(&mut pool, "s1", Family::Opus, cordon_at + 2 * SECOND);
    let r_s2 = main_req(&mut pool, "s2", Family::Opus, cordon_at + 2 * SECOND);
    let r_s3 = main_req(&mut pool, "s3", Family::Opus, cordon_at + 2 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_s1_next, cordon_at + 2 * SECOND),
        Some((1, How::CordonedKeep))
    );
    assert_eq!(
        served_for(&mut pool, &r_s2, cordon_at + 2 * SECOND),
        Some((1, How::Pinned))
    );
    assert_eq!(
        served_for(&mut pool, &r_s3, cordon_at + 2 * SECOND),
        Some((2, How::Moved))
    );

    let mut post_pin = base_rule(
        "post-pin",
        RuleScope::Session(sid("s3")),
        cordon_at + 3 * SECOND,
    );
    post_pin.accounts = Some(AccountChoice::Prefer(vec![id(1)]));
    assert_eq!(
        apply(
            &mut pool,
            &Command::AddRule(post_pin),
            cordon_at + 3 * SECOND
        ),
        Err(Error::AccountCordoned(id(1)))
    );
}

/// Scenario G3 (part 2): `release` clears placements while preserving manual
/// pins.
#[test]
fn g3_release_clears_placements_but_keeps_manual_pins() {
    let cordon_at = NOW + 5 * SECOND;
    let mut pool = setup_cordoned_pool(cordon_at);
    let r_s2 = main_req(&mut pool, "s2", Family::Opus, cordon_at + SECOND);
    assert_eq!(
        served_for(&mut pool, &r_s2, cordon_at + SECOND),
        Some((1, How::Pinned))
    );
    assert_eq!(cordon_remaining(&pool, id(1), 0, cordon_at + SECOND), 2);

    let rel_ch = apply(
        &mut pool,
        &Command::Release { account: id(1) },
        cordon_at + 2 * SECOND,
    )
    .unwrap();
    assert!(rel_ch.events.contains(&Event::Released {
        account: id(1),
        conversations: 2,
    }));
    assert_eq!(cordon_remaining(&pool, id(1), 0, cordon_at + 2 * SECOND), 0);

    let r_s1_after = main_req(&mut pool, "s1", Family::Opus, cordon_at + 3 * SECOND);
    let r_s2_after = main_req(&mut pool, "s2", Family::Opus, cordon_at + 3 * SECOND);
    assert_eq!(
        served_for(&mut pool, &r_s1_after, cordon_at + 3 * SECOND),
        Some((2, How::Moved))
    );
    assert_eq!(
        served_for(&mut pool, &r_s2_after, cordon_at + 3 * SECOND),
        Some((1, How::Pinned))
    );
}

/// Scenario G3 (part 3): all-cordoned exhaustion reports cordoned count, and
/// `uncordon` restores the account to service.
#[test]
fn g3_all_cordoned_exhaustion_and_uncordon() {
    let cordon_at = NOW + 5 * SECOND;
    let mut pool = setup_cordoned_pool(cordon_at);
    let _ = apply(
        &mut pool,
        &Command::Cordon {
            account: id(2),
            at: cordon_at + SECOND,
        },
        cordon_at + SECOND,
    )
    .unwrap();

    let r_s4 = main_req(&mut pool, "s4", Family::Opus, cordon_at + 2 * SECOND);
    let Answer::Refuse(Reply::Exhausted(ex)) = run_decide(&mut pool, &r_s4, cordon_at + 2 * SECOND)
    else {
        panic!("expected all-cordoned exhaustion");
    };
    assert_eq!(ex.code, ExhaustedCode::NoEligibleAccount);
    assert_eq!(ex.cordoned, 2);
    assert!(ex.to_string().contains("cordoned"), "got: {ex}");
    assert!(ex.to_string().contains("uncordon"), "got: {ex}");

    let _ = apply(
        &mut pool,
        &Command::Uncordon { account: id(1) },
        cordon_at + 3 * SECOND,
    )
    .unwrap();
    assert_eq!(next_for(&pool, &r_s4, cordon_at + 4 * SECOND), Some(id(1)));
}

/// F-34(c) regression test: when `decide` returns a credits recheck and `admit`
/// bounces it (`Admit::Choose`) before sending upstream, `attempt.credits` is
/// reset back to `No` so the next `decide` does not think the recheck was spent.
#[test]
fn f34c_admit_bounced_credits_recheck_does_not_burn_attempt() {
    let held_1 = account(1).hold(Family::Fable, CreditsReason::AllowanceSpent, NOW + HOUR);
    let held_2 = account(2).hold(Family::Fable, CreditsReason::AllowanceSpent, NOW + HOUR);
    let mut pool = pool_on(
        Settings::default(),
        auto(1),
        build_all(vec![held_1, held_2]),
    );
    let req = main_req(&mut pool, "s1", Family::Fable, NOW + SECOND);
    let mut attempt = Attempt::new(pool.settings());

    let (d1, _) = decide(&mut pool, &req, &mut attempt, NOW + SECOND);
    assert_eq!(served(&d1), Some((1, How::CreditsRecheck)));

    let _ = apply(
        &mut pool,
        &Command::Disable { account: id(1) },
        NOW + 2 * SECOND,
    )
    .unwrap();
    let (admitted, _) = admit(&mut pool, &req, &mut attempt, id(1), NOW + 2 * SECOND);
    assert!(matches!(admitted, Admit::Choose));

    let (d2, _) = decide(&mut pool, &req, &mut attempt, NOW + 2 * SECOND);
    assert_eq!(served(&d2), Some((2, How::CreditsRecheck)));
}

fn check_outsider_invariants(case: u32, pool: &mut Pool, fam: Family, role: Role, t: Time) {
    let r_out = req_for(
        pool,
        ReqSpec {
            session: Some("s_other"),
            launch: None,
            profile: None,
            family: fam,
            advisor: None,
            role,
        },
        t,
    );
    let mut clone_a = pool.clone();
    let mut clone_b = pool.clone();
    let mut att_a = Attempt::new(clone_a.settings());
    let mut att_b = Attempt::new(clone_b.settings());
    let (d_a, ch_a) = decide(&mut clone_a, &r_out, &mut att_a, t);
    let (d_b, ch_b) = decide(&mut clone_b, &r_out, &mut att_b, t);
    assert_eq!(d_a, d_b, "determinism failed on case {case}");
    assert_eq!(ch_a, ch_b, "changes determinism failed on case {case}");
    let Answer::Serve(serve) = d_a.answer else {
        return;
    };
    assert_ne!(serve.account, id(1), "exclusive leak on case {case}");
    if serve.account == id(2) {
        assert!(matches!(serve.how, How::Overflow | How::Recheck));
        for free_id in [id(3), id(4)] {
            let free_acc = pool.account(free_id).unwrap();
            assert!(why_not(pool, free_acc, Some(&model(fam)), None, t).is_some());
        }
    }
}

fn check_pinned_invariants(case: u32, pool: &mut Pool, fam: Family, role: Role, t: Time) {
    let r_pin = req_for(
        pool,
        ReqSpec {
            session: Some("s_pin"),
            launch: None,
            profile: None,
            family: fam,
            advisor: None,
            role,
        },
        t,
    );
    let ans = run_decide(pool, &r_pin, t);
    if fam == Family::Haiku {
        assert!(matches!(ans, Answer::Refuse(Reply::ModelBlocked { .. })));
    } else if role == Role::Main && fam != Family::Opus {
        assert!(matches!(ans, Answer::Refuse(Reply::ModelHeld { .. })));
    } else if let Answer::Serve(serve) = ans {
        assert_eq!(serve.account, id(3), "hard pin leaked on case {case}");
    }
}

/// Property test: across 120 seeded combinations of accounts, hard pins,
/// exclusive/overflow reservations, and model holds/blocks:
/// 1. Hard pin never serves outside its `only` list.
/// 2. Exclusive reservation never serves an outsider on the reserved account.
/// 3. Overflow reservation serves an outsider only when no primary account is available.
/// 4. `model.never` blocks all roles; `model.only` blocks non-matching main and allows subagent.
/// 5. Determinism: identical inputs always produce identical decisions.
#[test]
fn rule_invariants_hold_across_seeded_cases() {
    let families = [Family::Fable, Family::Opus, Family::Sonnet, Family::Haiku];
    let mut state: u64 = 0x5eed_cafe_1234_5678;
    let mut next_u64 = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        state
    };

    for case in 0..120u32 {
        let mut accounts = Vec::new();
        for n in 1..=4u32 {
            let mut a = weekly(u64::from(n), 0.2, DAY * (n + 1));
            if next_u64().is_multiple_of(5) {
                a = a.disabled();
            }
            if next_u64().is_multiple_of(6) {
                a = a
                    .reading(Bucket::Weekly, 0.99, NOW)
                    .resets(Bucket::Weekly, NOW + HOUR);
            }
            accounts.push(a);
        }
        let mut pool = pool_on(Settings::default(), auto(1), build_all(accounts));
        add_reservation(
            &mut pool,
            "ex-1",
            "s_owner",
            res(1, Vec::new(), ReserveOthers::Never, true),
            NOW,
        );
        add_reservation(
            &mut pool,
            "ov-2",
            "s_ov",
            res(2, Vec::new(), ReserveOthers::Overflow, true),
            NOW,
        );

        let mut pin = base_rule("pin-3", RuleScope::Session(sid("s_pin")), NOW);
        pin.accounts = Some(AccountChoice::Only(vec![id(3)]));
        pin.model = Some(ModelChoice::Only(vec![pat("*opus*")]));
        let _ = apply(&mut pool, &Command::AddRule(pin), NOW).unwrap();

        let mut never = base_rule("never-haiku", RuleScope::Session(sid("s_pin")), NOW);
        never.model = Some(ModelChoice::Never(vec![pat("*haiku*")]));
        let _ = apply(&mut pool, &Command::AddRule(never), NOW).unwrap();

        let fam = families[(next_u64() as usize) % families.len()];
        let role = if next_u64().is_multiple_of(2) {
            Role::Main
        } else {
            Role::Subagent
        };
        let t = NOW + SECOND * (case + 1);
        check_outsider_invariants(case, &mut pool, fam, role, t);
        check_pinned_invariants(case, &mut pool, fam, role, t);
    }
}

#[test]
fn review_regressions_overlap_startup_preemption_and_in_place_updates() {
    let mut pool = two_account_pool();
    // Add a non-permanent profile reservation (dormant while no launch holds it).
    let mut prof = base_rule("profile:fable", RuleScope::Profile(pname("fable")), NOW);
    prof.reserve = Some(res(1, vec![pat("*fable*")], ReserveOthers::Never, false));
    let reload = Reload::new(&pool, Settings::default(), |_| AccountSettings::default())
        .with_rules(ConfigRules {
            standing: Vec::new(),
            profiles: vec![prof.clone()],
        });
    let _ = apply(&mut pool, &Command::Reload(reload), NOW).unwrap();

    // Session s1 takes a reservation on the same scope while profile is dormant.
    add_reservation(
        &mut pool,
        "s1-res",
        "s1",
        res(1, vec![pat("*fable*")], ReserveOthers::Never, false),
        NOW + SECOND,
    );
    // Activating the dormant profile via LaunchStarted (with rule: None) must be refused.
    let err = apply(
        &mut pool,
        &Command::LaunchStarted {
            launch: LaunchId::from(77),
            profile: Some(pname("fable")),
            rule: None,
            at: NOW + 2 * SECOND,
        },
        NOW + 2 * SECOND,
    )
    .unwrap_err();
    assert!(matches!(err, Error::RuleOverlap { .. }), "got {err:?}");

    // Duplicate RuleId in the same session on a different model slot is refused.
    let mut dup = base_rule("s1-res", RuleScope::Session(sid("s1")), NOW + 3 * SECOND);
    dup.when.models = vec![pat("*opus*")];
    dup.accounts = Some(AccountChoice::Prefer(vec![id(2)]));
    assert!(matches!(
        apply(&mut pool, &Command::AddRule(dup), NOW + 3 * SECOND),
        Err(Error::DuplicateRule(_))
    ));

    // Sibling rules in the same session survive in-place unpin, and unpin clears on_unavailable.
    let mut pin_with_res = base_rule("s1-both", RuleScope::Session(sid("s1")), NOW + 4 * SECOND);
    pin_with_res.when.models = vec![pat("*opus*")];
    pin_with_res.accounts = Some(AccountChoice::Only(vec![id(2)]));
    pin_with_res.reserve = Some(res(2, vec![pat("*opus*")], ReserveOthers::Never, false));
    pin_with_res.on_unavailable = Some(OnUnavailable::Wait);
    let _ = apply(&mut pool, &Command::AddRule(pin_with_res), NOW + 4 * SECOND).unwrap();
    let _ = apply(
        &mut pool,
        &Command::Unpin {
            session: sid("s1"),
            launch: None,
            models: Vec::new(),
            at: NOW + 5 * SECOND,
        },
        NOW + 5 * SECOND,
    )
    .unwrap();
    assert!(pool.rules().get(&rid("s1-res")).is_some());
    let kept = pool.rules().get(&rid("s1-both")).unwrap();
    assert_eq!(
        (
            kept.accounts.is_none(),
            kept.on_unavailable.is_none(),
            kept.reserve.is_some()
        ),
        (true, true, true)
    );
}

#[test]
fn review_regressions_prepare_at_and_startup_preemption() {
    let mut pool = two_account_pool();
    add_reservation(
        &mut pool,
        "s1-res",
        "s1",
        res(1, vec![pat("*fable*")], ReserveOthers::Never, false),
        NOW + SECOND,
    );
    let mut pin_with_res = base_rule("s1-both", RuleScope::Session(sid("s1")), NOW + 4 * SECOND);
    pin_with_res.when.models = vec![pat("*opus*")];
    pin_with_res.reserve = Some(res(2, vec![pat("*opus*")], ReserveOthers::Never, false));
    let _ = apply(&mut pool, &Command::AddRule(pin_with_res), NOW + 4 * SECOND).unwrap();

    // prepare_at returns acknowledged RuleRemoved for Command::Remove and Command::Reload.
    let remove_recs =
        tug_domain::prepare_at(&pool, &Command::Remove { account: id(2) }, NOW + 6 * SECOND)
            .unwrap();
    assert!(
        remove_recs
            .iter()
            .any(|r| matches!(r, Record::RuleRemoved { id, .. } if *id == rid("s1-both"))),
        "expected RuleRemoved for s1-both, got {remove_recs:?}"
    );

    let mut perm_prof = base_rule(
        "profile:boss",
        RuleScope::Profile(pname("boss")),
        NOW + 6 * SECOND,
    );
    perm_prof.reserve = Some(res(1, Vec::new(), ReserveOthers::Never, true));
    let reload_preempt = Reload::new(&pool, Settings::default(), |_| AccountSettings::default())
        .with_rules(ConfigRules {
            standing: Vec::new(),
            profiles: vec![perm_prof.clone()],
        });
    let reload_recs =
        tug_domain::prepare_at(&pool, &Command::Reload(reload_preempt), NOW + 6 * SECOND).unwrap();
    assert!(
        reload_recs
            .iter()
            .any(|r| matches!(r, Record::RuleRemoved { id, .. } if *id == rid("s1-res"))),
        "expected RuleRemoved for s1-res on reload, got {reload_recs:?}"
    );

    // Startup Pool::new_with_rules preempts conflicting saved reservations against permanent profiles.
    let mut saved_conflict = base_rule("saved-conflict", RuleScope::Session(sid("s9")), NOW);
    saved_conflict.reserve = Some(res(1, vec![pat("*fable*")], ReserveOthers::Never, false));
    let (booted, startup) = Pool::new_with_rules(
        Settings::default(),
        build_all(vec![weekly(1, 0.2, DAY * 2), weekly(2, 0.2, DAY * 3)]),
        [
            tug_domain::Restored::new(auto(1)),
            tug_domain::Restored::default(),
        ],
        vec![saved_conflict],
        ConfigRules {
            standing: Vec::new(),
            profiles: vec![perm_prof],
        },
        Vec::new(),
        NOW + 7 * SECOND,
    )
    .unwrap();
    assert!(booted.rules().get(&rid("saved-conflict")).is_none());
    assert!(
        startup
            .records
            .iter()
            .any(|r| matches!(r, Record::RuleRemoved { id, .. } if *id == rid("saved-conflict")))
    );
}

#[test]
fn review_regressions_wildcard_cordon_reservation_and_same_rule_only() {
    let mut pool = two_account_pool();
    // Wildcard ["*"] reservation blocks model: None outsider requests.
    add_reservation(
        &mut pool,
        "star-res",
        "s1",
        res(1, vec![pat("*")], ReserveOthers::Never, true),
        NOW,
    );
    let mut untyped = main_req(&mut pool, "s2", Family::Opus, NOW + SECOND);
    untyped.model = None;
    assert_eq!(
        served_for(&mut pool, &untyped, NOW + SECOND),
        Some((2, How::Moved))
    );

    // Standing Prefer must NOT bypass cordon for a new conversation.
    let mut standing_pref = base_rule("standing:pref-2", RuleScope::Standing(rname("pref-2")), NOW);
    standing_pref.accounts = Some(AccountChoice::Prefer(vec![id(2)]));
    let reload = Reload::new(&pool, Settings::default(), |_| AccountSettings::default())
        .with_rules(ConfigRules {
            standing: vec![standing_pref],
            profiles: Vec::new(),
        });
    let _ = apply(&mut pool, &Command::Reload(reload), NOW + 2 * SECOND).unwrap();
    let _ = apply(
        &mut pool,
        &Command::Cordon {
            account: id(2),
            at: NOW + 3 * SECOND,
        },
        NOW + 3 * SECOND,
    )
    .unwrap();
    let r_s3 = main_req(&mut pool, "s3", Family::Opus, NOW + 4 * SECOND);
    // Account 1 is reserved by s1, account 2 is cordoned; standing Prefer must not bypass cordon!
    assert!(matches!(
        run_decide(&mut pool, &r_s3, NOW + 4 * SECOND),
        Answer::Refuse(_)
    ));

    // Same-rule Only([1]) + reserve = 2 must not let 2 escape Only([1]).
    let mut pool2 = two_account_pool();
    let _ = apply(
        &mut pool2,
        &Command::Disable { account: id(1) },
        NOW + SECOND,
    )
    .unwrap();
    let mut combined = base_rule("only1-res2", RuleScope::Session(sid("s1")), NOW);
    combined.accounts = Some(AccountChoice::Only(vec![id(1)]));
    combined.reserve = Some(res(2, Vec::new(), ReserveOthers::Never, true));
    let _ = apply(&mut pool2, &Command::AddRule(combined), NOW).unwrap();
    let r_s1 = main_req(&mut pool2, "s1", Family::Opus, NOW + 2 * SECOND);
    // Hard pin Only([1]) bypasses disabled on account 1, and must never pick account 2.
    assert_eq!(
        served_for(&mut pool2, &r_s1, NOW + 2 * SECOND),
        Some((1, How::Pinned))
    );

    // switch_on_session_reset must not move an outsider onto an exclusively reserved account.
    let settings = Settings::default().with_switch_on_session_reset(true);
    let a1 = weekly(1, 0.2, DAY * 2)
        .reading(Bucket::FiveHour, 0.1, NOW)
        .resets(Bucket::FiveHour, NOW + HOUR);
    let a2 = weekly(2, 0.2, DAY * 5)
        .reading(Bucket::FiveHour, 0.1, NOW)
        .resets(Bucket::FiveHour, NOW + HOUR);
    let mut pool3 = pool_on(settings, auto(2), build_all(vec![a1, a2]));
    add_reservation(
        &mut pool3,
        "res-a1",
        "s_owner",
        res(1, Vec::new(), ReserveOthers::Never, true),
        NOW,
    );
    let r_out = main_req(&mut pool3, "s_out", Family::Opus, NOW + 2 * HOUR + SECOND);
    assert_eq!(
        served_for(&mut pool3, &r_out, NOW + 2 * HOUR + SECOND),
        Some((2, How::Current))
    );
}

#[test]
fn review_regressions_walk_priority_credits_recheck_and_wait_bounds() {
    // 0-survivor standing Only refuses immediately with RuleUnavailable.
    let mut pool = two_account_pool();
    let mut empty_only = base_rule("standing:gone", RuleScope::Standing(rname("gone")), NOW);
    empty_only.accounts = Some(AccountChoice::Only(vec![id(999)]));
    let reload = Reload::new(&pool, Settings::default(), |_| AccountSettings::default())
        .with_rules(ConfigRules {
            standing: vec![empty_only],
            profiles: Vec::new(),
        });
    let _ = apply(&mut pool, &Command::Reload(reload), NOW).unwrap();
    let req = main_req(&mut pool, "s1", Family::Opus, NOW + SECOND);
    assert!(matches!(
        run_decide(&mut pool, &req, NOW + SECOND),
        Answer::Refuse(Reply::RuleUnavailable { .. })
    ));

    // credits_recheck prefers non-overflow accounts ahead of overflow-reserved accounts.
    let h1 = account(1).hold(Family::Fable, CreditsReason::AllowanceSpent, NOW + HOUR);
    let h2 = account(2).hold(Family::Fable, CreditsReason::AllowanceSpent, NOW + HOUR);
    let mut pool_c = pool_on(Settings::default(), auto(1), build_all(vec![h1, h2]));
    add_reservation(
        &mut pool_c,
        "ov-1",
        "s_owner",
        res(1, Vec::new(), ReserveOthers::Overflow, true),
        NOW,
    );
    let r_out = main_req(&mut pool_c, "s_out", Family::Fable, NOW + SECOND);
    assert_eq!(
        served_for(&mut pool_c, &r_out, NOW + SECOND),
        Some((2, How::CreditsRecheck))
    );

    // touch_holder persists RuleSaved once per 60s epoch bucket across activity.
    let mut pool_t = two_account_pool();
    add_reservation(
        &mut pool_t,
        "r-touch",
        "s1",
        res(1, Vec::new(), ReserveOthers::Never, false),
        NOW,
    );
    let req1 = main_req(&mut pool_t, "s1", Family::Opus, NOW + 65 * SECOND);
    let mut att1 = Attempt::new(pool_t.settings());
    let (_, ch1) = decide(&mut pool_t, &req1, &mut att1, NOW + 65 * SECOND);
    assert!(
        ch1.records
            .iter()
            .any(|r| matches!(r, Record::RuleSaved(rule) if rule.id == rid("r-touch"))),
        "expected RuleSaved on new minute bucket"
    );
    let req2 = main_req(&mut pool_t, "s1", Family::Opus, NOW + 70 * SECOND);
    let mut att2 = Attempt::new(pool_t.settings());
    let (_, ch2) = decide(&mut pool_t, &req2, &mut att2, NOW + 70 * SECOND);
    assert!(
        !ch2.records
            .iter()
            .any(|r| matches!(r, Record::RuleSaved(rule) if rule.id == rid("r-touch"))),
        "should not re-emit RuleSaved within same minute bucket"
    );

    // Timed reservation expiry emits Event::ReservationReleased, and a combined
    // rule past both 2h and 7d expires completely in a single advance().
    let mut timed = base_rule("r-timed", RuleScope::Session(sid("s1")), NOW);
    timed.reserve = Some(res(2, Vec::new(), ReserveOthers::Never, false));
    timed.ends = RuleEnd::At(NOW + 10 * SECOND);
    let _ = apply(&mut pool_t, &Command::AddRule(timed), NOW).unwrap();
    let ch_exp = advance(&mut pool_t, NOW + 11 * SECOND);
    assert!(ch_exp.events.iter().any(|e| matches!(
        e,
        Event::ReservationReleased { id, reason: RuleEndReason::Expired, .. }
            if *id == rid("r-timed")
    )));

    let mut both = base_rule("r-both-idle", RuleScope::Session(sid("s8")), NOW);
    both.accounts = Some(AccountChoice::Prefer(vec![id(2)]));
    both.reserve = Some(res(2, vec![pat("*sonnet*")], ReserveOthers::Never, false));
    let _ = apply(&mut pool_t, &Command::AddRule(both), NOW).unwrap();
    let ch_7d = advance(&mut pool_t, NOW + 8 * DAY);
    assert!(pool_t.rules().get(&rid("r-both-idle")).is_none());
    assert!(ch_7d.events.iter().any(|e| matches!(
        e,
        Event::ReservationReleased { id, reason: RuleEndReason::Idle, .. }
            if *id == rid("r-both-idle")
    )));
}
