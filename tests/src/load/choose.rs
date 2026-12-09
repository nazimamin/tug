//! In-process benchmark for `tug_domain::decide`.
//!
//! Times individual routing calls on a pool of 20 accounts with quota readings
//! and 200 active rules (100 standing, 20 profile, 25 launch, 50 session pins,
//! and 5 exclusive reservations) across three pool states:
//!
//! - Current account serving directly.
//! - Current account over threshold, forcing pool ranking and a switch.
//! - Every account spent, forcing a full pool walk and refusal.
//!
//! Uses a direct timing loop so per-call latency percentiles can be collected
//! without an external benchmark harness.

use std::hint::black_box;
use std::time::{Duration, Instant};

use tug_domain::{
    Account, AccountChoice, AccountId, AccountName, AccountSettings, Attempt, Bucket, ConfigRules,
    Current, Family, Health, LaunchId, Model, ModelChoice, ModelId, ModelPattern, NewAccount, Plan,
    Pool, ProfileName, Provider, Quota, Request, Reservation, ReserveOthers, Restored, Rule,
    RuleEnd, RuleId, RuleName, RuleScope, Saved, Seen, SessionId, Settings, Time, Used, When,
    Window, decide,
};

use super::{ACCOUNTS, Choose, Spread};
use crate::error::{Error, invalid};

/// The moment the pools start at, as the domain's tests start theirs.
const START: Time = Time::from_millis(1_800_000_000_000);
/// The time between the pool's start and a choice.
const STEP: Duration = Duration::from_millis(1);
/// Total active rules loaded into the 20-account benchmark pool.
const RULES: usize = 200;

/// A state of the pool the row times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The current account serves.
    Serving,
    /// The current account is over its threshold, so the pool is ranked
    /// and moves to another.
    Ranking,
    /// Every account is spent, and the recheck that one request a minute
    /// takes has gone out, so the pool refuses.
    Spent,
}

/// Times `calls` choices for an Opus request after `warm` untimed ones, in
/// each state of the pool.
pub(super) fn measure(warm: usize, calls: usize) -> Result<Choose, Error> {
    let request = request()?;
    let timed = |state| {
        let (pool, now) = pool(state)?;
        time(&pool, now, &request, warm, calls)
    };
    Ok(Choose {
        serving: timed(State::Serving)?,
        ranking: timed(State::Ranking)?,
        spent: timed(State::Spent)?,
        accounts: usize::try_from(ACCOUNTS).unwrap_or(usize::MAX),
        rules: RULES,
    })
}

/// Each choice is made on a copy of `pool` at `now`, so that every call is
/// the same choice: a choice commits what it changes, and the next would
/// meet another state. The copy is made before the clock starts.
fn time(
    pool: &Pool,
    now: Time,
    request: &Request,
    warm: usize,
    calls: usize,
) -> Result<Spread, Error> {
    let mut times = Vec::with_capacity(calls);
    for call in 0..warm + calls {
        let mut copy = pool.clone();
        let mut attempt = Attempt::new(copy.settings());
        let started = Instant::now();
        let decided = decide(&mut copy, request, &mut attempt, now);
        let took = started.elapsed();
        // The pool records state changes in memory, while persistence is
        // outside the decision timing scope.
        drop(black_box(decided));
        if call >= warm {
            times.push(took);
        }
    }
    Spread::of(times, "the chooser")
}

/// An Opus request, which every state is timed with.
fn request() -> Result<Request, Error> {
    let model = ModelId::new("claude-opus-5")
        .ok_or_else(|| invalid("the chooser's model", "it is no model ID"))?;
    Ok(Request {
        provider: Provider::Anthropic,
        model: Some(Model::new(model, Family::Opus)),
        advisor: None,
        conversation: None,
        launch: None,
        profile: None,
        role: tug_domain::Role::Main,
        completion: true,
    })
}

/// The pool in `state`, with account 1 as its current account, and the
/// moment its choices are made at.
fn pool(state: State) -> Result<(Pool, Time), Error> {
    let readings = |number: u64| match state {
        State::Serving => (number * 4 % 90, number * 7 % 80),
        State::Ranking if number == 1 => (99, number * 7 % 80),
        State::Ranking => (number * 4 % 90, number * 7 % 80),
        State::Spent => (100, 100),
    };
    let accounts = (1..=ACCOUNTS)
        .map(|number| {
            let (five_hour, weekly) = readings(number);
            account(number, five_hour, weekly)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let current = [
        Restored::new(Current::Auto(AccountId::from(1))),
        Restored::default(),
    ];
    let (saved_rules, config_rules) = bench_rules()?;
    let (mut pool, _) = Pool::new_with_rules(
        Settings::default(),
        accounts,
        current,
        saved_rules,
        config_rules,
        Vec::new(),
        START,
    )
    .map_err(|error| invalid("the chooser's pool", error.to_string()))?;
    let now = START + STEP;
    match state {
        State::Serving | State::Ranking => Ok((pool, now)),
        State::Spent => {
            // The first request when every account is spent triggers the
            // per-minute recheck and is served. Subsequent requests within the
            // same minute are refused.
            let mut attempt = Attempt::new(pool.settings());
            drop(decide(&mut pool, &request()?, &mut attempt, now));
            Ok((pool, now + STEP))
        }
    }
}

/// Builds 200 rules exercising every scope in `rules::resolve`:
/// 100 standing (95 non-matching model globs, 3 `model.never` blocks, 2
/// `*opus*` bucket overrides), 20 profile rules, 25 launch rules, 50 session
/// pin rules, and 5 active exclusive `*opus*` reservations on accounts 16..=20.
fn bench_rules() -> Result<(Vec<Rule>, ConfigRules), Error> {
    let standing = standing_rules()?;
    let profiles = profile_rules()?;
    let saved = saved_rules()?;
    Ok((saved, ConfigRules { standing, profiles }))
}

fn standing_rules() -> Result<Vec<Rule>, Error> {
    let mut standing = Vec::with_capacity(100);
    for i in 0..95_u64 {
        let acct = AccountId::from((i % ACCOUNTS) + 1);
        standing.push(Rule {
            id: rule_id(&format!("standing:route-{i}"))?,
            scope: RuleScope::Standing(rule_name(&format!("route-{i}"))?),
            when: When {
                provider: Some(Provider::Anthropic),
                models: vec![pattern(&format!("*bench-route-{i}*"))?],
            },
            accounts: Some(AccountChoice::Only(vec![acct])),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: i,
        });
    }
    for i in 0..3_u64 {
        standing.push(Rule {
            id: rule_id(&format!("standing:block-{i}"))?,
            scope: RuleScope::Standing(rule_name(&format!("block-{i}"))?),
            when: When::default(),
            accounts: None,
            model: Some(ModelChoice::Never(vec![pattern(&format!(
                "*blocked-{i}*"
            ))?])),
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: 95 + i,
        });
    }
    for i in 0..2_u64 {
        standing.push(Rule {
            id: rule_id(&format!("standing:opus-bucket-{i}"))?,
            scope: RuleScope::Standing(rule_name(&format!("opus-bucket-{i}"))?),
            when: When {
                provider: Some(Provider::Anthropic),
                models: vec![pattern("*opus*")?],
            },
            accounts: None,
            model: None,
            reserve: None,
            bucket: Some(Bucket::Weekly),
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: 98 + i,
        });
    }
    Ok(standing)
}

fn profile_rules() -> Result<Vec<Rule>, Error> {
    let mut profiles = Vec::with_capacity(20);
    for i in 0..20_u64 {
        let acct = AccountId::from((i % ACCOUNTS) + 1);
        profiles.push(Rule {
            id: rule_id(&format!("profile:p-{i}"))?,
            scope: RuleScope::Profile(
                ProfileName::new(&format!("p-{i}"))
                    .map_err(|e| invalid("bench profile", e.to_string()))?,
            ),
            when: When::default(),
            accounts: Some(AccountChoice::Prefer(vec![acct])),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: i,
        });
    }
    Ok(profiles)
}

fn saved_rules() -> Result<Vec<Rule>, Error> {
    let mut saved = Vec::with_capacity(80);
    for i in 0..25_u64 {
        let acct = AccountId::from((i % ACCOUNTS) + 1);
        saved.push(Rule {
            id: rule_id(&format!("launch-rule-{i}"))?,
            scope: RuleScope::Launch(LaunchId::from(1000 + i)),
            when: When::default(),
            accounts: Some(AccountChoice::Prefer(vec![acct])),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::SessionEnd,
            created_at: START,
            last_seen_at: START,
            order: i,
        });
    }
    for i in 0..50_u64 {
        let acct = AccountId::from((i % ACCOUNTS) + 1);
        saved.push(Rule {
            id: rule_id(&format!("session-rule-{i}"))?,
            scope: RuleScope::Session(
                SessionId::try_from(format!("bench-session-{i}").as_str())
                    .map_err(|e| invalid("bench session", e.to_string()))?,
            ),
            when: When::default(),
            accounts: Some(AccountChoice::Prefer(vec![acct])),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: 25 + i,
        });
    }
    for i in 0..5_u64 {
        let acct = AccountId::from(16 + i);
        let pat = pattern("*opus*")?;
        saved.push(Rule {
            id: rule_id(&format!("reserve-rule-{i}"))?,
            scope: RuleScope::Session(
                SessionId::try_from(format!("bench-holder-{i}").as_str())
                    .map_err(|e| invalid("bench holder", e.to_string()))?,
            ),
            when: When {
                provider: None,
                models: vec![pat.clone()],
            },
            accounts: Some(AccountChoice::Only(vec![acct])),
            model: None,
            reserve: Some(Reservation {
                account: acct,
                models: vec![pat],
                others: ReserveOthers::Never,
                permanent: true,
            }),
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: START,
            last_seen_at: START,
            order: 75 + i,
        });
    }
    Ok(saved)
}

fn rule_id(raw: &str) -> Result<RuleId, Error> {
    RuleId::try_from(raw).map_err(|e| invalid("bench rule id", e.to_string()))
}

fn rule_name(raw: &str) -> Result<RuleName, Error> {
    RuleName::new(raw).map_err(|e| invalid("bench rule name", e.to_string()))
}

fn pattern(raw: &str) -> Result<ModelPattern, Error> {
    ModelPattern::new(raw).map_err(|e| invalid("bench pattern", e.to_string()))
}

/// Account `number`, with its 5-hour and weekly windows used to the
/// percentages given, and no rest, refusal or hold.
fn account(number: u64, five_hour: u64, weekly: u64) -> Result<Account, Error> {
    let name = AccountName::new(&format!("bench-{number}"))
        .map_err(|error| invalid("an account name", error.to_string()))?;
    let new = NewAccount::new(
        AccountId::from(number),
        Provider::Anthropic,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    let used = |percent: u64| {
        Used::new(f64::from(u32::try_from(percent).unwrap_or(0)) / 100.0)
            .map_err(|error| invalid("a reading", error.to_string()))
    };
    let window = |percent: u64, hours: u64| -> Result<Window, Error> {
        let reading = Seen::new(used(percent)?, START);
        let resets = START + Duration::from_secs(hours * 3600);
        Ok(Window::new(Some(reading), Some(resets)))
    };
    let quota = Quota::default()
        .with_five_hour(window(five_hour, 3)?)
        .with_weekly(window(weekly, 72)?)
        .with_five_hour_stated(Some(true))
        .with_weekly_stated(Some(true));
    let saved = Saved::new(quota, Health::default(), None, None, Vec::new());
    Ok(Account::restore(new, false, saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_domain::{Answer, How, Serve};

    #[test]
    fn the_chooser_is_timed_for_every_call_in_each_state() {
        let choose = measure(10, 100).unwrap();
        for spread in [choose.serving, choose.ranking, choose.spent] {
            assert_eq!(spread.samples, 100);
            assert!(spread.p99_ns >= spread.median_ns && spread.median_ns > 0);
        }
        assert_eq!((choose.accounts, choose.rules), (20, 200));
    }

    /// Verifies that each benchmark pool state produces its expected routing
    /// outcome on every repeated call: serving on current, moving to another
    /// account, or refusing once the per-minute recheck is consumed.
    #[test]
    fn each_state_of_the_pool_gives_the_answer_it_is_named_for() {
        let request = request().unwrap();
        let answer = |state| {
            let (pool, now) = pool(state).unwrap();
            let answers: Vec<Answer> = (0..3)
                .map(|_| {
                    let mut copy = pool.clone();
                    let mut attempt = Attempt::new(copy.settings());
                    decide(&mut copy, &request, &mut attempt, now).0.answer
                })
                .collect();
            assert!(
                answers.windows(2).all(|two| two[0] == two[1]),
                "{answers:?}"
            );
            answers[0].clone()
        };
        let one = AccountId::from(1);
        assert_eq!(
            answer(State::Serving),
            Answer::Serve(Serve {
                account: one,
                how: How::Current
            })
        );
        match answer(State::Ranking) {
            Answer::Serve(serve) => {
                assert_eq!(serve.how, How::Moved);
                assert_ne!(serve.account, one);
            }
            other @ (Answer::Wait { .. } | Answer::Refuse(_)) => panic!("{other:?}"),
        }
        assert!(
            matches!(answer(State::Spent), Answer::Refuse(_)),
            "{:?}",
            answer(State::Spent)
        );
    }
}
