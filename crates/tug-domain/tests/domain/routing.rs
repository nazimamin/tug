//! Per-account egress routing cooldown, failover, clearing, and exhausted
//! message rules.

use tug_domain::{
    AccountSettings, Admit, Answer, Attempt, Command, Event, Family, Head, NotRenewed, Outcome,
    Readings, Reason, Reload, Reply, Request, RoutingTag, Settings, Text, admit, advance, apply,
    decide, learn, mark_routing_failed, why_not,
};

use super::support::{NOW, SECOND, account, id, pool, request};

fn tag(label: &str, fp: u64) -> RoutingTag {
    RoutingTag::new(Text::new(label).unwrap(), fp)
}

#[test]
fn routing_failure_arms_30s_cooldown_and_fails_over_without_erroring() {
    let mut p = pool(vec![account(1).build(), account(2).build()]);
    let req = request(Family::Opus, None);
    let mut attempt = Attempt::new(p.settings());

    let (first, _) = decide(&mut p, &req, &mut attempt, NOW);
    assert!(matches!(first.answer, Answer::Serve(s) if s.account == id(1)));
    let (Admit::Go(sent), _) = admit(&mut p, &req, &mut attempt, id(1), NOW) else {
        panic!("expected admit");
    };
    let (next, changes) = learn(
        &mut p,
        &req,
        &mut attempt,
        Outcome::Head {
            sent,
            head: Head::RoutingFailed,
        },
        NOW,
    );
    assert_eq!(next, tug_domain::Next::Choose { after: None });
    assert!(changes.events.contains(&Event::RoutingFailed {
        account: id(1),
        until: NOW + 30 * SECOND,
    }));
    assert_routing_cooldown_then_expiry(&mut p, &req, &mut attempt);
}

fn assert_routing_cooldown_then_expiry(
    p: &mut tug_domain::Pool,
    req: &Request,
    attempt: &mut Attempt,
) {
    let acc1 = p.account(id(1)).unwrap();
    assert_eq!(acc1.routing_failed_until(), Some(NOW + 30 * SECOND));
    assert_eq!(acc1.health(), &tug_domain::Health::Ok);
    assert_eq!(why_not(p, acc1, None, None, NOW), Some(Reason::Routing));

    // Next decide fails over to account 2.
    let (second, _) = decide(p, req, attempt, NOW);
    assert!(matches!(second.answer, Answer::Serve(s) if s.account == id(2)));

    // After 30s, advance clears the ephemeral cooldown.
    let _ = advance(p, NOW + 30 * SECOND);
    assert_eq!(p.account(id(1)).unwrap().routing_failed_until(), None);
    assert_eq!(
        why_not(p, p.account(id(1)).unwrap(), None, None, NOW + 30 * SECOND),
        None
    );
}

#[test]
fn sole_account_routing_down_reports_routing_proxy_in_exhausted_reply() {
    let mut p = pool(vec![account(1).build()]);
    let req = request(Family::Opus, None);
    let _ = mark_routing_failed(&mut p, id(1), NOW);

    let mut attempt = Attempt::new(p.settings());
    let (decision, _) = decide(&mut p, &req, &mut attempt, NOW);
    let Answer::Refuse(Reply::Exhausted(exhausted)) = decision.answer else {
        panic!("expected exhausted, got {:?}", decision.answer);
    };
    assert_eq!(exhausted.retry_after, 30);
    assert_eq!(exhausted.resets_at, Some(NOW + 30 * SECOND));
    let msg = exhausted.to_string();
    assert!(
        msg.contains("cannot reach its routing proxy (see: tug accounts routing <name>)"),
        "{msg}"
    );
    assert!(msg.contains("no other account is eligible for it"), "{msg}");
    assert!(!msg.contains("Quota resets in"), "{msg}");
}

#[test]
fn refresh_routing_failure_and_clearing_on_reply_and_reload() {
    let mut p = pool(vec![account(1).build(), account(2).build()]);
    let req = request(Family::Opus, None);
    let mut attempt = Attempt::new(p.settings());

    // Refresh hitting a down routing proxy arms the 30s cooldown and fails over.
    let (next, _) = learn(
        &mut p,
        &req,
        &mut attempt,
        Outcome::NotRenewed {
            account: id(1),
            cause: NotRenewed::RoutingFailed,
        },
        NOW,
    );
    assert_eq!(next, tug_domain::Next::Choose { after: None });
    assert_eq!(p.account(id(1)).unwrap().health(), &tug_domain::Health::Ok);
    assert_eq!(
        p.account(id(1)).unwrap().routing_failed_until(),
        Some(NOW + 30 * SECOND)
    );

    // Changing routing URL (even password-only fingerprint change) clears cooldown.
    let acct1_name = p.account(id(1)).unwrap().name().clone();
    let reload = Reload::new(&p, Settings::default(), |name| {
        if *name == acct1_name {
            AccountSettings::default().with_routing(Some(tag("http://u:***@proxy:8080", 42)))
        } else {
            AccountSettings::default()
        }
    });
    let _ = apply(&mut p, &Command::Reload(reload), NOW + SECOND).unwrap();
    assert_eq!(p.account(id(1)).unwrap().routing_failed_until(), None);
    assert_eq!(
        p.account(id(1)).unwrap().routing().map(|t| t.as_str()),
        Some("http://u:***@proxy:8080")
    );

    // Password-only change (same masked label, different fingerprint) also clears cooldown.
    let _ = mark_routing_failed(&mut p, id(1), NOW + 2 * SECOND);
    assert!(p.account(id(1)).unwrap().routing_failed_until().is_some());
    let reload_pw = Reload::new(&p, Settings::default(), |name| {
        if *name == acct1_name {
            AccountSettings::default().with_routing(Some(tag("http://u:***@proxy:8080", 99)))
        } else {
            AccountSettings::default()
        }
    });
    let _ = apply(&mut p, &Command::Reload(reload_pw), NOW + 3 * SECOND).unwrap();
    assert_eq!(p.account(id(1)).unwrap().routing_failed_until(), None);

    // Any HTTP reply clears an active routing cooldown.
    let _ = mark_routing_failed(&mut p, id(1), NOW + 4 * SECOND);
    let mut attempt2 = Attempt::new(p.settings());
    let (Admit::Go(sent), _) = admit(&mut p, &req, &mut attempt2, id(1), NOW + 4 * SECOND) else {
        panic!("expected admit");
    };
    let _ = learn(
        &mut p,
        &req,
        &mut attempt2,
        Outcome::Head {
            sent,
            head: Head::Answered {
                status: 400,
                readings: Readings::default(),
            },
        },
        NOW + 4 * SECOND,
    );
    assert_eq!(p.account(id(1)).unwrap().routing_failed_until(), None);
}
