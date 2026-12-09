//! Round-trip persistence tests for every domain record kind.
//!
//! Exercises account ID stability across renames and removals, quota and plan
//! metadata survival, and full state reload through `tug-domain` constructors.

use std::collections::BTreeSet;
use std::path::Path;

use tug_domain::{
    AccountName, AccountRefusal, AccountSettings, AccountThresholds, Command, CreditsReason,
    CreditsScope, Current, Denial, Family, Head, Health, Link, NewAccount, NotRenewed, Plan,
    Provider, RateLimit, Ratio, Readings, Record, RefusalCode, Reload, Restored, Stated, Used,
    Verdict,
};

use crate::support::{
    DAY, Driver, HOUR, MINUTE, NOW, id, model, new_account, open, persisted, send_all, text,
};

/// The name of each kind of record, to check that the test met them all.
/// The match has no catch-all arm, so a new kind fails to build here until
/// the test makes the domain emit it.
fn kind(record: &Record) -> &'static str {
    match record {
        Record::Added(_) => "added",
        Record::Removed(_) => "removed",
        Record::Renamed { .. } => "renamed",
        Record::Disabled { .. } => "disabled",
        Record::Cordoned { .. } => "cordoned",
        Record::Plan { .. } => "plan",
        Record::Quota { .. } => "quota",
        Record::Rests { .. } => "rests",
        Record::Current { .. } => "current",
        Record::RuleSaved(_) => "rule_saved",
        Record::RuleRemoved { .. } => "rule_removed",
        Record::SubscriptionLost { .. } => "subscription_lost",
    }
}

const KINDS: [&str; 8] = [
    "added", "removed", "renamed", "disabled", "plan", "quota", "rests", "current",
];

/// Sends what the driver kept since the last check, as the core would,
/// stops the store, opens the folder again, and compares what it holds with
/// the live pool.
fn check(dir: &Path, driver: &mut Driver, seen: &mut BTreeSet<&'static str>) {
    let records = driver.take();
    seen.extend(records.iter().map(|(record, _)| kind(record)));
    let (_, store) = open(dir);
    send_all(&store, records);
    drop(store);

    let (snapshot, _store) = open(dir);
    let live = driver.pool.accounts();
    assert_eq!(snapshot.accounts.len(), live.len());
    for (kept, live) in snapshot.accounts.into_iter().zip(live) {
        // The core gives each account back its priority and thresholds from
        // the config.
        let settings = AccountSettings::new(live.priority(), live.thresholds());
        let restored = kept.restore(settings);
        assert_eq!(persisted(&restored), persisted(live));
    }
    let current = driver.pool.current(Provider::Anthropic);
    assert_eq!(
        snapshot.standings,
        [Restored::new(current), Restored::default()]
    );
}

fn stated(used: f64, resets_in: std::time::Duration, rejected: bool) -> Stated {
    Stated {
        used: Some(Used::new(used).unwrap()),
        resets_at: Some(NOW + resets_in),
        rejected: Some(rejected),
    }
}

fn answered(readings: Readings) -> Head {
    Head::Answered {
        status: 200,
        readings,
    }
}

fn credits(family: Family, reason: CreditsReason, forbidden: bool) -> Head {
    Head::CreditsRequired {
        forbidden,
        scope: CreditsScope::Family {
            model: Some(model(family)),
            reason,
            detail: text("usage credits are required for this model"),
        },
    }
}

fn entitlement(detail: Option<&str>) -> Head {
    Head::Forbidden {
        readings: Readings::default(),
        denial: Denial::Entitlement {
            detail: detail.map(text),
        },
    }
}

#[test]
fn every_record_the_domain_emits_comes_back_as_the_same_state() {
    let folder = crate::support::folder();
    let dir = folder.path();
    let mut driver = Driver::new();
    let mut seen = BTreeSet::new();

    accounts_and_readings(&mut driver);
    check(dir, &mut driver, &mut seen);
    assert_eq!(driver.pool.current(Provider::Anthropic), Current::None);

    rests_and_holds(&mut driver);
    check(dir, &mut driver, &mut seen);

    choices_and_refusals(&mut driver);
    check(dir, &mut driver, &mut seen);
    let chosen = Current::Chosen(id(2));
    assert_eq!(driver.pool.current(Provider::Anthropic), chosen);

    assert_eq!(seen, BTreeSet::from(KINDS));
}

/// Accounts, one with a plan, and one with a priority and thresholds of its
/// own, which the config keeps and the core gives back; readings of every
/// shape; and the commands that change what an account is. The pool ends
/// with no current account, because the one chosen was removed.
fn accounts_and_readings(driver: &mut Driver) {
    let plan = Plan::new(
        Some(text("claude_max")),
        Some(text("default_claude_max_20x")),
        None,
        Some(true),
        Some(false),
    );
    let all = AccountThresholds::All(Ratio::new(0.9).unwrap());
    let work = AccountName::new("work").unwrap();
    let own = AccountSettings::new(0, all);
    let first = NewAccount::new(id(1), Provider::Anthropic, work, own, plan);
    driver.command(&Command::Add(first));
    for (number, name) in [(2, "spare"), (3, "third"), (4, "gone"), (5, "fifth")] {
        driver.command(&Command::Add(new_account(number, name)));
    }
    // Every window read, a warning, and a plan with a 5-hour window.
    let every = Readings {
        five_hour: stated(0.3, 3 * HOUR, false),
        weekly: stated(0.6, 2 * DAY, false),
        fable: stated(0.7, 5 * DAY, false),
        verdict: Some(Verdict::AllowedWarning),
        names_five_hour: true,
        codex: None,
        api: None,
    };
    driver.hear(1, Family::Fable, answered(every));
    // A weekly window alone, so the plan has no 5-hour window, and a Fable
    // reset with no reading.
    let reset_only = Stated {
        used: None,
        resets_at: Some(NOW + 4 * DAY),
        rejected: None,
    };
    let weekly_alone = Readings {
        weekly: stated(0.1, 6 * DAY, false),
        fable: reset_only,
        ..Readings::default()
    };
    driver.hear(2, Family::Opus, answered(weekly_alone));
    // Account 4's reading is queued, then 4 is chosen and removed. The
    // removal reaches the disk ahead of the queued reading.
    let weekly = Readings {
        weekly: stated(0.5, DAY, false),
        ..Readings::default()
    };
    driver.hear(4, Family::Opus, answered(weekly));
    driver.command(&Command::Switch { account: id(4) });
    driver.command(&Command::Remove { account: id(4) });
    let name = AccountName::new("renamed").unwrap();
    driver.command(&Command::Rename {
        account: id(3),
        name,
    });
    driver.command(&Command::Disable { account: id(2) });
    // The file gives account 1 a priority of its own, which nothing saves.
    let file = |name: &AccountName| {
        let priority = if name.as_str() == "work" { -2 } else { 0 };
        AccountSettings::new(
            priority,
            if priority < 0 {
                all
            } else {
                AccountThresholds::Inherit
            },
        )
    };
    let settings = *driver.pool.settings();
    let reload = Reload::new(&driver.pool, settings, file);
    driver.command(&Command::Reload(reload));
}

/// A move by rank, two usage-credits holds, one by family and one by exact
/// model, a billing refusal, and an entitlement denial once the billing
/// cooldown is over. Then time passes, so the denial's cooldown and one
/// hold end while their records stay, and billing is refused again. A login
/// on hold, a rest after a 429, and a new plan follow.
fn rests_and_holds(driver: &mut Driver) {
    driver.decide(Family::Opus);
    let moved = driver.pool.current(Provider::Anthropic);
    assert!(matches!(moved, Current::Auto(_)), "{moved:?}");
    let not_in_plan = credits(Family::Fable, CreditsReason::NotInPlan, false);
    driver.hear(5, Family::Fable, not_in_plan);
    let spent = credits(Family::Other, CreditsReason::AllowanceSpent, true);
    driver.hear(5, Family::Other, spent);
    driver.hear(5, Family::Opus, Head::BillingRefused);
    driver.wait(6 * MINUTE);
    let denied = Some("OAuth sign-ins are not allowed for this organization");
    driver.hear(5, Family::Opus, entitlement(denied));
    driver.wait(2 * HOUR);
    driver.hear(5, Family::Opus, Head::BillingRefused);
    // A login on hold names where to appeal.
    let appeal = Link::new("https://claude.ai/restricted").unwrap();
    driver.not_renewed(3, NotRenewed::OnHold { appeal });
    // A 429 for the 5-hour window rests the account.
    let refused = Readings {
        five_hour: stated(1.0, 3 * HOUR, true),
        verdict: Some(Verdict::Rejected),
        names_five_hour: true,
        ..Readings::default()
    };
    let limited = RateLimit::Limited {
        readings: refused,
        retry_after: Some(600),
    };
    driver.hear(1, Family::Opus, Head::RateLimited(limited));
    // A new sign-in reports a new seat tier.
    let plan = Plan::new(None, None, Some(text("team_standard")), None, None);
    driver.command(&Command::SignedIn {
        account: id(1),
        plan,
    });
    rests_and_holds_were_reached(driver);
}

/// Verifies that the rest, error, entitlement, billing, and hold states
/// exercised by the second scenario were actually reached in the pool.
fn rests_and_holds_were_reached(driver: &Driver) {
    let account = |number| driver.pool.account(id(number)).unwrap();
    assert!(matches!(account(1).health(), Health::Resting { .. }));
    let appealed = matches!(account(3).health(), Health::Error(reason) if reason.link().is_some());
    assert!(appealed);
    let fifth = account(5);
    let lapsed = fifth
        .entitlement()
        .is_some_and(|denied| denied.until().is_none());
    assert!(lapsed);
    assert!(fifth.billing_until().is_some());
    let held: Vec<bool> = fifth
        .credits()
        .iter()
        .map(|hold| hold.until().is_some())
        .collect();
    assert_eq!(held, [true, false]);
}

/// The operator chooses an account that is disabled, a new account takes
/// the name of the removed one and nothing of it, and a refusal of another
/// new account puts it in error with no link.
fn choices_and_refusals(driver: &mut Driver) {
    driver.command(&Command::Switch { account: id(2) });
    driver.hear(2, Family::Opus, entitlement(None));
    driver.command(&Command::Add(new_account(6, "gone")));
    driver.command(&Command::Add(new_account(7, "refused")));
    let refusal = AccountRefusal::new(
        RefusalCode::OrganizationDisabled,
        text("This organization has been disabled."),
        None,
        None,
    );
    let readings = Readings::default();
    driver.hear(7, Family::Haiku, Head::AccountRefused { readings, refusal });

    let account = |number| driver.pool.account(id(number)).unwrap();
    let plain = matches!(account(7).health(), Health::Error(reason) if reason.link().is_none());
    assert!(plain);
    let cooling = account(2)
        .entitlement()
        .is_some_and(|denied| denied.until().is_some());
    assert!(cooling);
}
