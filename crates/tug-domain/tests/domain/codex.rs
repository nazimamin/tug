//! Multi-provider, Codex quota/model-denial, and Scenario D4 rule tests.

use std::time::Duration;

use tug_domain::{
    Account, AccountChoice, AccountName, AccountSettings, Admit, Answer, Attempt,
    CodexBucketReading, CodexReadings, Command, ConfigRules, ConversationKey, Current, Event,
    Family, Head, Health, How, Model, ModelChoice, ModelId, ModelPattern, MoveWhy, NewAccount,
    Next, OnUnavailable, Outcome, Plan, Pool, Provider, Quota, RateLimit, Readings, Reason, Record,
    Reply, Request, Reservation, ReserveOthers, Restored, Role, Rule, RuleColor, RuleEnd, RuleId,
    RuleName, RuleScope, Saved, Seen, Serve, SessionId, Settings, Stated, Text, Time, TriedWhy,
    Unblocked, When, Why, Window, admit, advance, apply, decide, learn, why_not,
};

use crate::support::{DAY, HOUR, MINUTE, NOW, SECOND, hear, id, used};

fn codex_model(raw: &str) -> Model {
    Model::new(ModelId::new(raw).unwrap(), Family::Other)
}

fn claude_model(raw: &str, family: Family) -> Model {
    Model::new(ModelId::new(raw).unwrap(), family)
}

fn acct(
    number: u64,
    provider: Provider,
    name: &str,
    weekly_reset: Option<Time>,
    plan: Plan,
) -> Account {
    let new = NewAccount::new(
        id(number),
        provider,
        AccountName::new(name).unwrap(),
        AccountSettings::default(),
        plan,
    );
    let quota = match weekly_reset {
        Some(at) => {
            Quota::default().with_weekly(Window::new(Some(Seen::new(used(0.2), NOW)), Some(at)))
        }
        None => Quota::default(),
    };
    let saved = Saved::new(quota, Health::Ok, None, None, Vec::new());
    Account::restore(new, false, saved)
}

fn codex_req(model: &str) -> Request {
    Request {
        provider: Provider::Codex,
        model: Some(codex_model(model)),
        advisor: None,
        conversation: None,
        completion: true,
        launch: None,
        profile: None,
        role: Role::Main,
    }
}

fn claude_req(model: &str, family: Family) -> Request {
    Request {
        provider: Provider::Anthropic,
        model: Some(claude_model(model, family)),
        advisor: None,
        conversation: None,
        completion: true,
        launch: None,
        profile: None,
        role: Role::Main,
    }
}

fn codex_rule(id_str: &str, scope: RuleScope, at: Time) -> Rule {
    Rule {
        id: RuleId::try_from(id_str).unwrap(),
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

fn decide_one(pool: &mut Pool, req: &Request, at: Time) -> (Answer, tug_domain::Changes) {
    let (dec, ch) = decide(pool, req, &mut Attempt::new(&Settings::default()), at);
    (dec.answer, ch)
}

fn mixed_pool() -> Pool {
    let accounts = vec![
        acct(
            1,
            Provider::Anthropic,
            "claude-a",
            Some(NOW + 2 * DAY),
            Plan::default(),
        ),
        acct(
            2,
            Provider::Anthropic,
            "claude-b",
            Some(NOW + 5 * DAY),
            Plan::default(),
        ),
        acct(
            3,
            Provider::Codex,
            "codex-a",
            Some(NOW + 4 * DAY),
            Plan::codex(Text::new("plus")),
        ),
        acct(
            4,
            Provider::Codex,
            "codex-b",
            Some(NOW + 6 * DAY),
            Plan::codex(Text::new("pro")),
        ),
    ];
    Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW - 30 * SECOND,
    )
    .unwrap()
    .0
}

/// Anthropic and Codex keep independent current cursors and manual switches
/// without crossing over.
#[test]
fn providers_keep_independent_cursors_and_switches() {
    let mut pool = mixed_pool();
    assert_eq!(
        (
            pool.current(Provider::Anthropic),
            pool.current(Provider::Codex)
        ),
        (Current::Auto(id(1)), Current::Auto(id(3)))
    );

    let _ = apply(&mut pool, &Command::Switch { account: id(4) }, NOW + SECOND).unwrap();
    assert_eq!(
        (
            pool.current(Provider::Anthropic),
            pool.current(Provider::Codex)
        ),
        (Current::Auto(id(1)), Current::Chosen(id(4)))
    );

    let mut attempt = Attempt::new(pool.settings());
    let req = codex_req("gpt-5.4");
    let (dec, _) = decide(&mut pool, &req, &mut attempt, NOW + 2 * SECOND);
    assert_eq!(
        dec.answer,
        Answer::Serve(Serve {
            account: id(4),
            how: How::Current
        })
    );

    let spent = Head::RateLimited(RateLimit::Limited {
        readings: Readings {
            five_hour: Stated {
                used: Some(used(1.0)),
                resets_at: Some(NOW + 5 * HOUR),
                rejected: Some(true),
            },
            ..Readings::default()
        },
        retry_after: Some(60),
    });
    let (next, _) = hear(
        &mut pool,
        &req,
        &mut attempt,
        id(4),
        spent,
        NOW + 2 * SECOND,
    );
    assert_eq!(next, Next::Choose { after: None });

    let (dec2, changes2) = decide(&mut pool, &req, &mut attempt, NOW + 3 * SECOND);
    assert_eq!(
        dec2.answer,
        Answer::Serve(Serve {
            account: id(3),
            how: How::Moved
        })
    );
    assert!(changes2.events.iter().any(|e| matches!(
        e,
        Event::Moved { provider: Provider::Codex, to, .. } if *to == id(3)
    )));
    assert_eq!(
        (
            pool.current(Provider::Anthropic),
            pool.current(Provider::Codex)
        ),
        (Current::Auto(id(1)), Current::Auto(id(3)))
    );
}

/// A 5-hour rollover on a sooner-resetting Anthropic account moves only
/// Anthropic, never Codex.
#[test]
fn five_hour_session_reset_moves_only_its_own_provider() {
    let mut pool = mixed_pool();
    let _ = apply(&mut pool, &Command::Switch { account: id(4) }, NOW + SECOND).unwrap();

    let five_h_reset = NOW + HOUR;
    let a1_five_h = Head::Answered {
        status: 200,
        readings: Readings {
            five_hour: Stated {
                used: Some(used(0.99)),
                resets_at: Some(five_h_reset),
                rejected: Some(false),
            },
            weekly: Stated {
                used: Some(used(0.2)),
                resets_at: Some(NOW + 2 * DAY),
                rejected: Some(false),
            },
            ..Readings::default()
        },
    };
    let creq = claude_req("claude-opus-5", Family::Opus);
    let _ = hear(
        &mut pool,
        &creq,
        &mut Attempt::new(&Settings::default()),
        id(1),
        a1_five_h,
        NOW + 4 * SECOND,
    );
    assert_eq!(
        decide_one(&mut pool, &creq, NOW + 5 * SECOND).0,
        Answer::Serve(Serve {
            account: id(2),
            how: How::Moved
        })
    );

    let (ans_reset, ch_reset) = decide_one(&mut pool, &creq, five_h_reset + SECOND);
    assert_eq!(
        ans_reset,
        Answer::Serve(Serve {
            account: id(1),
            how: How::Current
        })
    );
    assert!(ch_reset.events.iter().any(|e| matches!(
        e,
        Event::Moved { provider: Provider::Anthropic, to, why: MoveWhy::FiveHourReset, .. } if *to == id(1)
    )));
    assert_eq!(pool.current(Provider::Codex), Current::Chosen(id(4)));
}

/// Hard-pinning a session to an Anthropic account and sending a Codex request
/// answers 400 `PinnedWrongProvider` rather than `PinnedAccountGone` or routing
/// cross-provider.
#[test]
fn hard_pin_to_other_provider_returns_wrong_provider_reply() {
    let accounts = vec![
        acct(
            1,
            Provider::Anthropic,
            "claude-main",
            Some(NOW + 2 * DAY),
            Plan::default(),
        ),
        acct(
            2,
            Provider::Codex,
            "codex-main",
            Some(NOW + 3 * DAY),
            Plan::codex(Text::new("pro")),
        ),
    ];
    let (mut pool, _) = Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW - 30 * SECOND,
    )
    .unwrap();
    let sid = SessionId::try_from("sess-cross").unwrap();
    let mut pin = codex_rule("pin-claude", RuleScope::Session(sid.clone()), NOW);
    pin.accounts = Some(AccountChoice::Only(vec![id(1)]));
    let _ = apply(&mut pool, &Command::AddRule(pin), NOW).unwrap();

    let mut req = codex_req("gpt-5.4");
    req.conversation = Some(ConversationKey::new(sid, None));
    let (ans, _) = decide_one(&mut pool, &req, NOW + SECOND);
    let Answer::Refuse(reply) = ans else {
        panic!("expected PinnedWrongProvider, got {ans:?}");
    };
    assert_eq!(
        reply.to_string(),
        "Pinned account \"claude-main\" is a anthropic subscription and cannot serve a codex request."
    );
}

/// &: named buckets and active-limit LRU entries cap at 32 and record
/// `five_hour_stated = false`.
#[test]
fn codex_quota_buckets_and_limits_cap_at_thirty_two() {
    let accounts = vec![
        acct(
            1,
            Provider::Codex,
            "codex-1",
            None,
            Plan::codex(Text::new("plus")),
        ),
        acct(
            2,
            Provider::Codex,
            "codex-2",
            Some(NOW + 5 * DAY),
            Plan::codex(Text::new("pro")),
        ),
    ];
    let (mut pool, _) = Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW - 30 * SECOND,
    )
    .unwrap();

    for i in 0..34u32 {
        let ts = NOW + Duration::from_secs(u64::from(i) + 1);
        let req = codex_req(&format!("gpt-model-{i}"));
        let head = Head::Answered {
            status: 200,
            readings: Readings {
                weekly: Stated {
                    used: Some(used(0.3)),
                    resets_at: Some(NOW + 7 * DAY),
                    rejected: Some(false),
                },
                codex: Some(Box::new(CodexReadings {
                    buckets: vec![CodexBucketReading {
                        slug: Text::new(&format!("slug_{i}")).unwrap(),
                        name: Text::new(&format!("Family {i}")).unwrap(),
                        used: used(0.2),
                        resets_at: Some(NOW + 7 * DAY),
                    }],
                    active_limit: Text::new(&format!("limit_{i}")),
                    ..CodexReadings::default()
                })),
                ..Readings::default()
            },
        };
        let _ = hear(
            &mut pool,
            &req,
            &mut Attempt::new(&Settings::default()),
            id(1),
            head,
            ts,
        );
    }

    let q = pool.account(id(1)).unwrap().quota();
    assert_eq!(
        (
            q.codex_buckets().len(),
            q.codex_buckets()
                .iter()
                .any(|b| b.slug().as_str() == "slug_0"),
            q.codex_buckets()
                .iter()
                .any(|b| b.slug().as_str() == "slug_33"),
            q.codex_model_limits().len(),
            q.codex_model_limits()[0].model().as_str(),
            q.codex_model_limits()[31].model().as_str(),
            q.five_hour_stated(),
        ),
        (
            32,
            false,
            true,
            32,
            "gpt-model-2",
            "gpt-model-33",
            Some(false)
        )
    );
}

/// A named-family Codex 429 rotates this request without resting the whole
/// account.
#[test]
fn codex_named_family_429_rotates_without_resting_account() {
    let accounts = vec![
        acct(
            1,
            Provider::Codex,
            "codex-1",
            Some(NOW + 2 * DAY),
            Plan::codex(Text::new("plus")),
        ),
        acct(
            2,
            Provider::Codex,
            "codex-2",
            Some(NOW + 5 * DAY),
            Plan::codex(Text::new("pro")),
        ),
    ];
    let (mut pool, _) = Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW - 30 * SECOND,
    )
    .unwrap();

    let mut attempt = Attempt::new(pool.settings());
    let spark = codex_req("gpt-5.3-codex-spark");
    let family_429 = Head::RateLimited(RateLimit::Limited {
        readings: Readings {
            weekly: Stated {
                used: Some(used(0.3)),
                resets_at: Some(NOW + 7 * DAY),
                rejected: None,
            },
            codex: Some(Box::new(CodexReadings {
                buckets: vec![CodexBucketReading {
                    slug: Text::new("codex_other").unwrap(),
                    name: Text::new("GPT-5.3-Codex-Spark").unwrap(),
                    used: used(1.0),
                    resets_at: Some(NOW + 7 * DAY),
                }],
                family_rejected: true,
                ..CodexReadings::default()
            })),
            ..Readings::default()
        },
        retry_after: Some(120),
    });
    let (next, _) = hear(
        &mut pool,
        &spark,
        &mut attempt,
        id(1),
        family_429,
        NOW + MINUTE,
    );
    assert_eq!(next, Next::Choose { after: None });
    assert_eq!(*pool.account(id(1)).unwrap().health(), Health::Ok);
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            spark.model.as_ref(),
            None,
            NOW + MINUTE
        ),
        None
    );

    let (dec, _) = decide(&mut pool, &spark, &mut attempt, NOW + MINUTE);
    assert_eq!(
        dec.answer,
        Answer::Serve(Serve {
            account: id(2),
            how: How::Moved
        })
    );
    assert!(
        dec.passed_over
            .iter()
            .any(|p| p.account == id(1) && p.why == Why::Tried(TriedWhy::CodexFamilyQuota))
    );
}

fn denial_head(model: &Model) -> Head {
    Head::ModelUnsupported {
        readings: Readings::default(),
        model: model.id().clone(),
        detail: Text::new(
            "The 'gpt-5.4-pro' model is not supported when using Codex with a ChatGPT account.",
        ),
    }
}

fn codex_two_plan_pool() -> Pool {
    let accounts = vec![
        acct(
            1,
            Provider::Codex,
            "free-acct",
            Some(NOW + 2 * DAY),
            Plan::codex(Text::new("free")),
        ),
        acct(
            2,
            Provider::Codex,
            "pro-acct",
            Some(NOW + 5 * DAY),
            Plan::codex(Text::new("pro")),
        ),
    ];
    Pool::new(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        NOW - 30 * SECOND,
    )
    .unwrap()
    .0
}

/// Epoch guard against concurrent stale 400s, failover to sibling, and terminal
/// 400 when all accounts refuse the model.
#[test]
fn codex_model_unsupported_epoch_guard_and_terminal_400() {
    let mut pool = codex_two_plan_pool();
    let req = codex_req("gpt-5.4-pro");
    let model = req.model.clone().unwrap();

    let (Admit::Go(sent1), _) = admit(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(1),
        NOW,
    ) else {
        panic!("admit 1");
    };
    let (Admit::Go(sent2), _) = admit(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(1),
        NOW,
    ) else {
        panic!("admit 2");
    };

    let mut attempt = Attempt::new(pool.settings());
    let (next, ch) = learn(
        &mut pool,
        &req,
        &mut attempt,
        Outcome::Head {
            sent: sent1,
            head: denial_head(&model),
        },
        NOW,
    );
    assert_eq!(next, Next::Choose { after: None });
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            Some(&model),
            None,
            NOW + SECOND
        ),
        Some(Reason::ModelUnsupported)
    );
    assert!(ch.events.iter().any(|e| matches!(e, Event::ModelDenied { account, count: 1, until, .. } if *account == id(1) && *until == NOW + 5 * MINUTE)));

    // Stale in-flight 400 (sent under epoch 0) does not double-count; other models stay open.
    let (_, stale_ch) = learn(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        Outcome::Head {
            sent: sent2,
            head: denial_head(&model),
        },
        NOW + SECOND,
    );
    assert!(stale_ch.events.is_empty());
    assert_eq!(pool.account(id(1)).unwrap().model_denials()[0].count(), 1);
    assert_eq!(
        why_not(
            &pool,
            pool.account(id(1)).unwrap(),
            Some(&codex_model("gpt-5.4-mini")),
            None,
            NOW + SECOND
        ),
        None
    );

    // Failover to pro-acct; if it also refuses, pool returns terminal 400.
    let (dec, _) = decide(&mut pool, &req, &mut attempt, NOW + 2 * SECOND);
    assert_eq!(
        dec.answer,
        Answer::Serve(Serve {
            account: id(2),
            how: How::Moved
        })
    );
    let _ = hear(
        &mut pool,
        &req,
        &mut attempt,
        id(2),
        denial_head(&model),
        NOW + 2 * SECOND,
    );
    let (terminal, _) = decide(&mut pool, &req, &mut attempt, NOW + 3 * SECOND);
    let Answer::Refuse(reply) = terminal.answer else {
        panic!(
            "expected terminal ModelUnsupported 400, got {:?}",
            terminal.answer
        );
    };
    assert_eq!(
        reply.to_string(),
        "The 'gpt-5.4-pro' model is not supported when using Codex with a ChatGPT account."
    );
}

/// `[5m, 15m, 1h]` cooldown ladder, plan-type change clearing all denials, and
/// 2xx completion clearing one denial.
#[test]
fn codex_model_unsupported_ladder_plan_clear_and_2xx_clear() {
    let mut pool = codex_two_plan_pool();
    let req = codex_req("gpt-5.4-pro");
    let model = req.model.clone().unwrap();

    let _ = hear(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(1),
        denial_head(&model),
        NOW,
    );
    let t2 = NOW + 5 * MINUTE + SECOND;
    assert!(advance(&mut pool, t2).unblocked.shared());
    assert_eq!(
        pool.account(id(1)).unwrap().model_denials()[0].until(),
        None
    );

    let (_, ch2) = hear(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(1),
        denial_head(&model),
        t2,
    );
    assert!(ch2.events.iter().any(
        |e| matches!(e, Event::ModelDenied { count: 2, until, .. } if *until == t2 + 15 * MINUTE)
    ));

    let t3 = t2 + 15 * MINUTE + SECOND;
    let (_, ch3) = hear(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(1),
        denial_head(&model),
        t3,
    );
    assert!(
        ch3.events.iter().any(
            |e| matches!(e, Event::ModelDenied { count: 3, until, .. } if *until == t3 + HOUR)
        )
    );

    let upgrade_head = Head::Answered {
        status: 200,
        readings: Readings {
            codex: Some(Box::new(CodexReadings {
                plan_type: Text::new("pro"),
                ..CodexReadings::default()
            })),
            ..Readings::default()
        },
    };
    let (_, ch_plan) = hear(
        &mut pool,
        &codex_req("gpt-5.4-mini"),
        &mut Attempt::new(&Settings::default()),
        id(1),
        upgrade_head,
        t3 + SECOND,
    );
    assert_eq!(
        (
            pool.account(id(1)).unwrap().model_denials().is_empty(),
            ch_plan.unblocked,
            ch_plan.events.iter().any(|e| matches!(e, Event::ModelDenialsCleared { account } if *account == id(1))),
            ch_plan.records.iter().any(|r| matches!(r, Record::Plan { account, plan } if *account == id(1) && plan.codex_plan_type().map(Text::as_str) == Some("pro"))),
        ),
        (true, Unblocked::SHARED, true, true)
    );

    // 2xx completion clears a lapsed denial on pro-acct.
    let _ = hear(
        &mut pool,
        &req,
        &mut Attempt::new(&Settings::default()),
        id(2),
        denial_head(&model),
        t3,
    );
    let t4 = t3 + 5 * MINUTE + SECOND;
    let mut ok_attempt = Attempt::new(pool.settings());
    let (Next::Relay(receipt), _) = hear(
        &mut pool,
        &req,
        &mut ok_attempt,
        id(2),
        Head::Answered {
            status: 200,
            readings: Readings::default(),
        },
        t4,
    ) else {
        panic!("expected Relay");
    };
    let (_, ch_done) = learn(
        &mut pool,
        &req,
        &mut ok_attempt,
        Outcome::Completed { receipt },
        t4,
    );
    assert_eq!(
        (
            pool.account(id(2)).unwrap().model_denials().is_empty(),
            ch_done.events.iter().any(|e| matches!(e, Event::ModelDenialCleared { account, model: cleared } if *account == id(2) && cleared == model.id())),
        ),
        (true, true)
    );
}

fn scenario_d4_pool() -> Pool {
    let accounts = vec![
        acct(
            1,
            Provider::Anthropic,
            "claude-1",
            Some(NOW + 2 * DAY),
            Plan::default(),
        ),
        acct(
            2,
            Provider::Codex,
            "codex-1",
            Some(NOW + 2 * DAY),
            Plan::codex(Text::new("pro")),
        ),
        acct(
            3,
            Provider::Codex,
            "codex-2",
            Some(NOW + 4 * DAY),
            Plan::codex(Text::new("plus")),
        ),
        acct(
            4,
            Provider::Codex,
            "codex-3",
            Some(NOW + 6 * DAY),
            Plan::codex(Text::new("team")),
        ),
    ];
    let mut standing = codex_rule(
        "rule-codex-spark",
        RuleScope::Standing(RuleName::new("codex-spark").unwrap()),
        NOW,
    );
    standing.when = When {
        provider: Some(Provider::Codex),
        models: vec![ModelPattern::new("*spark*").unwrap()],
    };
    standing.accounts = Some(AccountChoice::Prefer(vec![id(4)]));
    standing.color = Some(RuleColor::Cyan);

    let mut block = codex_rule(
        "rule-codex-block",
        RuleScope::Standing(RuleName::new("block-legacy").unwrap()),
        NOW,
    );
    block.when = When {
        provider: Some(Provider::Codex),
        models: Vec::new(),
    };
    block.model = Some(ModelChoice::Never(vec![
        ModelPattern::new("*legacy*").unwrap(),
    ]));

    Pool::new_with_rules(
        Settings::default(),
        accounts,
        [Restored::default(); Provider::COUNT],
        Vec::new(),
        ConfigRules {
            standing: vec![standing, block],
            profiles: Vec::new(),
        },
        vec![
            ModelId::new("gpt-5.4").unwrap(),
            ModelId::new("gpt-5.3-codex-spark").unwrap(),
            ModelId::new("gpt-legacy-1").unwrap(),
        ],
        NOW,
    )
    .unwrap()
    .0
}

/// Scenario D4 part 1: standing rule with color and Codex-only blocklist work
/// on Codex while staying isolated from Anthropic.
#[test]
fn scenario_d4_standing_rules_and_blocklist_on_codex_isolated_from_anthropic() {
    let mut pool = scenario_d4_pool();
    assert_eq!(pool.rules().standing()[0].color, Some(RuleColor::Cyan));
    assert_eq!(
        decide_one(&mut pool, &codex_req("gpt-5.3-codex-spark"), NOW + SECOND).0,
        Answer::Serve(Serve {
            account: id(4),
            how: How::Pinned
        })
    );
    assert_eq!(pool.current(Provider::Codex), Current::Auto(id(2)));
    assert!(matches!(
        decide_one(&mut pool, &codex_req("gpt-legacy-1"), NOW + 2 * SECOND).0,
        Answer::Refuse(Reply::ModelBlocked { .. })
    ));
    assert_eq!(
        decide_one(
            &mut pool,
            &claude_req("claude-legacy-1", Family::Other),
            NOW + 2 * SECOND
        )
        .0,
        Answer::Serve(Serve {
            account: id(1),
            how: How::Current
        })
    );
}

/// Scenario D4 part 2: exclusive/overflow reservations, model holds (main vs
/// subagent), hard pin, cordon, and release on Codex.
#[test]
fn scenario_d4_reservations_holds_pins_cordon_and_release_on_codex() {
    let mut pool = scenario_d4_pool();
    let s1 = SessionId::try_from("codex-s1").unwrap();
    let s2 = SessionId::try_from("codex-s2").unwrap();
    let s3 = SessionId::try_from("codex-s3").unwrap();
    let s4 = SessionId::try_from("codex-s4").unwrap();

    let mut reserve_s1 = codex_rule("res-s1", RuleScope::Session(s1.clone()), NOW + 3 * SECOND);
    reserve_s1.reserve = Some(Reservation {
        account: id(2),
        models: Vec::new(),
        others: ReserveOthers::Never,
        permanent: false,
    });
    let _ = apply(&mut pool, &Command::AddRule(reserve_s1), NOW + 3 * SECOND).unwrap();

    let mut ovf_s2 = codex_rule("ovf-s2", RuleScope::Session(s2.clone()), NOW + 4 * SECOND);
    ovf_s2.reserve = Some(Reservation {
        account: id(3),
        models: Vec::new(),
        others: ReserveOthers::Overflow,
        permanent: false,
    });
    let _ = apply(&mut pool, &Command::AddRule(ovf_s2), NOW + 4 * SECOND).unwrap();

    let req = |sid: &SessionId| {
        let mut r = codex_req("gpt-5.4");
        r.conversation = Some(ConversationKey::new(sid.clone(), None));
        r
    };
    assert_eq!(
        (
            decide_one(&mut pool, &req(&s1), NOW + 5 * SECOND).0,
            decide_one(&mut pool, &req(&s2), NOW + 5 * SECOND).0,
            decide_one(&mut pool, &req(&s3), NOW + 5 * SECOND).0,
        ),
        (
            Answer::Serve(Serve {
                account: id(2),
                how: How::Reserved
            }),
            Answer::Serve(Serve {
                account: id(3),
                how: How::Reserved
            }),
            Answer::Serve(Serve {
                account: id(4),
                how: How::Diverted
            }),
        )
    );

    let _ = apply(
        &mut pool,
        &Command::Disable { account: id(4) },
        NOW + 6 * SECOND,
    )
    .unwrap();
    assert_eq!(
        decide_one(&mut pool, &req(&s3), NOW + 7 * SECOND).0,
        Answer::Serve(Serve {
            account: id(3),
            how: How::Overflow
        })
    );
    let _ = apply(
        &mut pool,
        &Command::Enable { account: id(4) },
        NOW + 8 * SECOND,
    )
    .unwrap();

    let mut hold_s3 = codex_rule("hold-s3", RuleScope::Session(s3.clone()), NOW + 9 * SECOND);
    hold_s3.model = Some(ModelChoice::Only(vec![
        ModelPattern::new("gpt-5.4-mini").unwrap(),
    ]));
    let _ = apply(&mut pool, &Command::AddRule(hold_s3), NOW + 9 * SECOND).unwrap();
    let mut sub = req(&s3);
    sub.role = Role::Subagent;
    assert_eq!(
        (
            matches!(
                decide_one(&mut pool, &req(&s3), NOW + 10 * SECOND).0,
                Answer::Refuse(Reply::ModelHeld { .. })
            ),
            matches!(
                decide_one(&mut pool, &sub, NOW + 10 * SECOND).0,
                Answer::Serve(_)
            ),
        ),
        (true, true)
    );

    let mut pin_s4 = codex_rule("pin-s4", RuleScope::Session(s4.clone()), NOW + 11 * SECOND);
    pin_s4.accounts = Some(AccountChoice::Only(vec![id(4)]));
    pin_s4.on_unavailable = Some(OnUnavailable::Fail);
    let _ = apply(&mut pool, &Command::AddRule(pin_s4), NOW + 11 * SECOND).unwrap();
    let _ = apply(
        &mut pool,
        &Command::Cordon {
            account: id(4),
            at: NOW + 12 * SECOND,
        },
        NOW + 12 * SECOND,
    )
    .unwrap();
    let pre_cordon = decide_one(&mut pool, &req(&s4), NOW + 13 * SECOND).0;
    let ch_rel = apply(
        &mut pool,
        &Command::Release { account: id(4) },
        NOW + 14 * SECOND,
    )
    .unwrap();
    assert_eq!(
        (
            pre_cordon,
            ch_rel.events.iter().any(
                |e| matches!(e, Event::Released { account, conversations: 2 } if *account == id(4))
            ),
            pool.current(Provider::Anthropic),
        ),
        (
            Answer::Serve(Serve {
                account: id(4),
                how: How::Pinned
            }),
            true,
            Current::Auto(id(1))
        )
    );
}
