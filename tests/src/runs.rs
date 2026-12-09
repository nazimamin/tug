//! Twelve scripted routing scenario plans verified against golden fixtures.
//!
//! Each scenario documents what behavior it verifies, whether its parts start
//! cold or seeded, and how much real time it waits.
//!
//! Seeded parts start with initial quota readings as if each account had
//! answered one minute earlier, avoiding the cold-start probe walk over unknown
//! accounts so the scenario isolates one rule. Only run 1 starts cold to cover
//! the initial walk itself.
//!
//! All timestamps are offsets in seconds from each part's start. Parts that
//! wait for a window reset place an [`Action::NoLaterThan`] guard beforehand so
//! a slow machine fails fast instead of recording skewed results.

use crate::config::{Ramp, Settings, StormRamp, Threshold};
use crate::error::Error;
use crate::plan::{
    AccountPlan, Action, DAY, HOUR, MINUTE, Part, Plan, QuotaPlan, ReplyPlan, SeedReading, Target,
    WindowName,
};
use crate::script::Request;

/// The model every run sends unless it needs a Fable one.
pub const OPUS: &str = "claude-opus-5";
/// The Fable model. Tug reads a model's family from its name.
pub const FABLE: &str = "claude-fable-5";

/// The session most runs send on.
const SESSION: &str = "session-1";

/// A Max plan's picture: the 5-hour window lightly used and resetting in
/// three hours, and the weekly window at `weekly`, resetting `resets_in`
/// seconds after the start.
fn healthy(weekly: f64, resets_in: i64) -> QuotaPlan {
    QuotaPlan::new()
        .five_hour(0.05, 3 * HOUR)
        .weekly(weekly, resets_in)
}

fn send(model: &str) -> Action {
    Action::Send(Request::new(SESSION, model))
}

fn opus() -> Action {
    send(OPUS)
}

fn fable() -> Action {
    send(FABLE)
}

fn set(account: &str, quota: QuotaPlan) -> Action {
    Action::SetQuota {
        account: account.to_owned(),
        quota,
    }
}

fn answer(account: &str, reply: ReplyPlan) -> Action {
    Action::Answer {
        to: Target::Account(account.to_owned()),
        reply,
        delay_ms: None,
    }
}

fn spent(window: WindowName, retry_after: u64, resets_in: i64) -> ReplyPlan {
    ReplyPlan::WindowSpent {
        window,
        retry_after,
        resets_in,
    }
}

/// Two accounts the proxy knows, `a` first in config order and so current at
/// the start, its weekly window resetting before `b`'s.
fn pair() -> Vec<AccountPlan> {
    vec![
        AccountPlan::known("a", healthy(0.2, 2 * DAY)),
        AccountPlan::known("b", healthy(0.2, 6 * DAY)),
    ]
}

/// Run 1: rotates off an account once its weekly usage crosses the switch threshold.
///
/// Three cold-start accounts have weekly windows resetting in 2, 6, and 4 days.
/// Two sessions alternate requests. The first three requests walk the pool in
/// config order to learn initial quotas, and after six requests `a` reports
/// 99% weekly utilization (above the 0.98 threshold), moving traffic to `c`.
/// No real-time wait.
pub fn run_01_rotation() -> Result<Plan, Error> {
    let quota = |weekly: f64, days: i64| healthy(weekly, days * DAY);
    let turns =
        || ["session-1", "session-2"].map(|session| Action::Send(Request::new(session, OPUS)));
    let accounts = ["a", "b", "c"].map(AccountPlan::new).to_vec();
    let part = Part::new("pool-wide-threshold", accounts)
        .settings(Settings::new().switch_threshold(Threshold::uniform(0.98)?))
        .then([
            set("a", quota(0.2, 2)),
            set("b", quota(0.2, 6)),
            set("c", quota(0.2, 4)),
        ])
        .then((0..3).flat_map(|_| turns()))
        .then([set("a", quota(0.99, 2))])
        .then((0..3).flat_map(|_| turns()))
        .then([Action::ReadCurrentAccount]);
    Plan::new("run-01-rotation", "Rotation at the threshold")?.part(part)
}

/// Run 2: resends quota refusals on another account and isolates Fable-only refusals.
///
/// - Part 1: `a` refuses an Opus request with a spent 5-hour window, resending
///   to `b`, where the pool stays.
/// - Part 2: `a` refuses a Fable request with a spent Fable window, resending
///   to `b` and moving the active account to `b`. When `b` later crosses its
///   threshold, Opus returns to `a` because the spent Fable window only blocks
///   Fable requests.
///
/// Each `retry-after` is shorter than the window's reset time so the cooldown
/// expires before the window resets. Seeded with no real-time wait.
pub fn run_02_quota_refusal() -> Result<Plan, Error> {
    let five_hour = Part::new("five-hour-refusal", pair()).then([
        answer("a", spent(WindowName::FiveHour, 60, HOUR)),
        opus(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let fable_only = Part::new("fable-only-refusal", pair()).then([
        answer("a", spent(WindowName::FableWeekly, 60, 3 * DAY)),
        fable(),
        opus(),
        fable(),
        Action::ReadCurrentAccount,
        set("b", healthy(0.99, 6 * DAY)),
        opus(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    Plan::new(
        "run-02-quota-refusal",
        "A quota refusal resent; a Fable-only refusal",
    )?
    .part(five_hour)?
    .part(fable_only)
}

/// Run 3: handles per-minute 429 rate limits via single-hop failover and inline waits.
///
/// - Part 1: `a` returns a per-minute 429 with `retry-after: 1`. The request
///   hops once to `b`, and the next request waits out `a`'s 1-second cooldown
///   and succeeds on `a`.
/// - Part 2: both accounts return `retry-after: 300`. The request makes two
///   upstream attempts and returns 429 to the client.
///
/// Seeded, with roughly 1 second of real-time waiting.
pub fn run_03_per_minute_limit() -> Result<Plan, Error> {
    let hop_then_wait = Part::new("hop-then-wait", pair()).then([
        answer("a", ReplyPlan::RateLimited { retry_after: 1 }),
        opus(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let fleet_wide = Part::new("fleet-wide-limit", pair()).then([
        answer("a", ReplyPlan::RateLimited { retry_after: 300 }),
        answer("b", ReplyPlan::RateLimited { retry_after: 300 }),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    Plan::new("run-03-per-minute-limit", "A per-minute limit")?
        .part(hop_then_wait)?
        .part(fleet_wide)
}

/// Run 4: enforces account priority tiers and returns once a higher-priority tier recovers.
///
/// `b` has priority 0 and `a` has priority 1 even though `a`'s weekly window
/// resets sooner. When `b` hits 99% of its 5-hour window, traffic moves to `a`
/// and returns to `b` after `b`'s window resets.
///
/// Disables `switchOnSessionReset` to isolate priority-tier return from
/// session-reset return (run 6). Seeded, with roughly 4 seconds of waiting.
pub fn run_04_priority_tiers() -> Result<Plan, Error> {
    let accounts = vec![
        AccountPlan::known("a", healthy(0.2, 2 * DAY)).priority(1),
        AccountPlan::known("b", healthy(0.2, 6 * DAY)).priority(0),
    ];
    let part = Part::new("priority", accounts)
        .settings(Settings::new().switch_on_session_reset(false))
        .then([
            opus(),
            set(
                "b",
                QuotaPlan::new().five_hour(0.99, 3).weekly(0.2, 6 * DAY),
            ),
            opus(),
            opus(),
            Action::NoLaterThan { at: 2 },
            Action::WaitUntil { at: 4 },
            opus(),
            Action::ReadCurrentAccount,
        ]);
    Plan::new("run-04-priority-tiers", "Priority tiers")?.part(part)
}

/// Run 5: selects the soonest weekly reset as a tiebreak and optional standing preference.
///
/// Configures `late` (10% weekly, 150h reset), `soon` (50%, 10h), and `mid`
/// (20%, 60h) in that order. Initial selection chooses `soon` by soonest reset.
/// A plain 403 on `soon` fails over to `mid` while leaving `soon` eligible.
///
/// - Part 1 (`preferSoonestWeeklyReset = false`): pool stays on `mid`.
/// - Part 2 (`preferSoonestWeeklyReset = true`): next request returns to `soon`.
///
/// Seeded with no real-time wait.
pub fn run_05_soonest_weekly_reset() -> Result<Plan, Error> {
    let fleet = || {
        vec![
            AccountPlan::known("late", healthy(0.1, 150 * HOUR)),
            AccountPlan::known("soon", healthy(0.5, 10 * HOUR)),
            AccountPlan::known("mid", healthy(0.2, 60 * HOUR)),
        ]
    };
    let steps = || {
        [
            opus(),
            answer("soon", ReplyPlan::NotAllowed),
            opus(),
            opus(),
            opus(),
            Action::ReadCurrentAccount,
        ]
    };
    let off = Part::new("preference-off", fleet()).then(steps());
    let on = Part::new("preference-on", fleet())
        .settings(Settings::new().prefer_soonest_weekly_reset(true))
        .then(steps());
    Plan::new("run-05-soonest-weekly-reset", "The soonest weekly reset")?
        .part(off)?
        .part(on)
}

/// Run 6: returns to an account with a sooner weekly reset after its 5-hour window resets.
///
/// `a` (weekly reset in 6h) crosses 99% on its 5-hour window (resetting at 3s),
/// moving traffic to `b` (weekly reset in 58h). Once `a`'s 5-hour window
/// resets, traffic returns to `a` when `switchOnSessionReset` is enabled and
/// stays on `b` when disabled.
///
/// Seeded, with roughly 4 seconds of real-time waiting per part.
pub fn run_06_session_reset() -> Result<Plan, Error> {
    let accounts = || {
        vec![
            AccountPlan::known(
                "a",
                QuotaPlan::new()
                    .five_hour(0.2, 3 * HOUR)
                    .weekly(0.5, 6 * HOUR),
            ),
            AccountPlan::known(
                "b",
                QuotaPlan::new()
                    .five_hour(0.2, 3 * HOUR)
                    .weekly(0.3, 58 * HOUR),
            ),
        ]
    };
    let steps = || {
        [
            opus(),
            set(
                "a",
                QuotaPlan::new().five_hour(0.99, 3).weekly(0.5, 6 * HOUR),
            ),
            opus(),
            opus(),
            Action::NoLaterThan { at: 2 },
            Action::WaitUntil { at: 4 },
            opus(),
            opus(),
            Action::ReadCurrentAccount,
        ]
    };
    let on = Part::new("switch-on-session-reset", accounts()).then(steps());
    let off = Part::new("switch-off", accounts())
        .settings(Settings::new().switch_on_session_reset(false))
        .then(steps());
    Plan::new(
        "run-06-session-reset",
        "A 5-hour reset with a sooner deadline",
    )?
    .part(on)?
    .part(off)
}

/// Run 7: rechecks and holds requests when every account is exhausted.
///
/// - Part 1 (`holdSeconds: 10`): both accounts are at 99% of their 5-hour
///   windows with `a` resetting at 6s. The request probes `a`, receives a spent
///   429, holds until reset, and succeeds on `a`.
/// - Part 2 (`holdSeconds: 2`): both windows reset hours away. After the probe
///   fails and the hold expires, the pool returns 429 naming `a`'s reset time.
///
/// Seeded, with roughly 6 seconds of waiting in part 1 and 2 seconds in part 2.
pub fn run_07_every_account_spent() -> Result<Plan, Error> {
    let spent_pair = |a_resets_in: i64, b_resets_in: i64| {
        vec![
            AccountPlan::known(
                "a",
                QuotaPlan::new()
                    .five_hour(0.99, a_resets_in)
                    .weekly(0.2, 2 * DAY),
            ),
            AccountPlan::known(
                "b",
                QuotaPlan::new()
                    .five_hour(0.99, b_resets_in)
                    .weekly(0.2, 6 * DAY),
            ),
        ]
    };
    let hold = Part::new("hold-until-reset", spent_pair(6, HOUR))
        .settings(Settings::new().hold_seconds(10))
        .then([
            Action::NoLaterThan { at: 2 },
            answer("a", spent(WindowName::FiveHour, 4, 6)),
            opus(),
            Action::ReadCurrentAccount,
        ]);
    let refuse = Part::new("hold-runs-out", spent_pair(HOUR, 2 * HOUR))
        .settings(Settings::new().hold_seconds(2))
        .then([
            answer("a", spent(WindowName::FiveHour, 60, HOUR)),
            opus(),
            Action::ReadCurrentAccount,
        ]);
    Plan::new("run-07-every-account-spent", "Every account spent")?
        .part(hold)?
        .part(refuse)
}

/// Run 8: verifies proactive token refresh, 401 recovery, refused refresh, and 403 failover.
///
/// Runs four seeded parts on fresh credentials (because each refresh suppresses
/// forced refreshes on that account for 10 seconds):
///
/// 1. Proactive refresh when a token is within 2 minutes of expiry.
/// 2. Forced refresh and retry on the same account after a 401 on a revoked token.
/// 3. Failover to `b` and erroring out `a` when that forced refresh is refused.
/// 4. Plain 403 failover to `b`, and pool 502 when every account returns 403.
///
/// No real-time wait.
pub fn run_08_token_refresh() -> Result<Plan, Error> {
    let expiring = vec![
        AccountPlan::known("a", healthy(0.2, 2 * DAY)).token_expires_in(2 * MINUTE),
        AccountPlan::known("b", healthy(0.2, 6 * DAY)),
    ];
    let refresh = Part::new("refresh-before-expiry", expiring).then([opus(), opus()]);
    let repaired = Part::new("401-repaired", pair()).then([
        Action::RevokeAccessToken {
            account: "a".to_owned(),
        },
        opus(),
    ]);
    let refused = Part::new("401-refresh-refused", pair()).then([
        Action::RevokeAccessToken {
            account: "a".to_owned(),
        },
        Action::RefuseRefresh {
            account: "a".to_owned(),
        },
        opus(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let not_allowed = Action::Answer {
        to: Target::Next,
        reply: ReplyPlan::NotAllowed,
        delay_ms: None,
    };
    let forbidden = Part::new("403", pair()).then([
        answer("a", ReplyPlan::NotAllowed),
        opus(),
        not_allowed.clone(),
        not_allowed,
        opus(),
    ]);
    Plan::new("run-08-token-refresh", "Token refresh, a 401 and a 403")?
        .part(refresh)?
        .part(repaired)?
        .part(refused)?
        .part(forbidden)
}

/// Run 9: limits concurrency via storm-ramp pacing when sessions move to a new account.
///
/// `a` crosses 99% on its 5-hour window, then four sessions send concurrent
/// requests. The first moves the pool to `b`, starting a storm ramp while each
/// reply on `b` delays headers by 400 ms.
///
/// - Part 1: ramp configured with `startConc = 1` and 60s step/window caps
///   concurrency at 1 in-flight request waiting for headers on `b`.
/// - Part 2: storm control disabled, so all four requests wait on `b` at once.
///
/// Concurrency bounds are compared rather than exact ordering because timer
/// order across concurrent sessions is non-deterministic. Seeded, with roughly
/// 2 seconds of real-time waiting.
pub fn run_09_storm_control() -> Result<Plan, Error> {
    let held = Action::Answer {
        to: Target::Account("b".to_owned()),
        reply: ReplyPlan::Text,
        delay_ms: Some(400),
    };
    let batch: Vec<Request> = ["storm-1", "storm-2", "storm-3", "storm-4"]
        .into_iter()
        .map(|session| Request::new(session, OPUS))
        .collect();
    let steps = || {
        [
            opus(),
            set(
                "a",
                QuotaPlan::new()
                    .five_hour(0.99, 3 * HOUR)
                    .weekly(0.2, 2 * DAY),
            ),
            opus(),
            held.clone(),
            held.clone(),
            held.clone(),
            held.clone(),
            Action::SendAtOnce(batch.clone()),
            Action::ReadCurrentAccount,
        ]
    };
    let cap_of_one = Ramp::new()
        .start_conc(1)
        .step_conc(1)
        .step_ms(60_000)
        .window_ms(60_000)
        .poll_ms(5);
    let paced = Part::new("ramp-of-one", pair())
        .settings(Settings::new().storm_ramp(StormRamp::paced(cap_of_one)?))
        .then(steps());
    let unpaced = Part::new("storm-control-off", pair())
        .settings(Settings::new().storm_ramp(StormRamp::off()))
        .then(steps());
    Plan::new("run-09-storm-control", "Storm control")?
        .part(paced)?
        .part(unpaced)
}

/// Run 10: forwards message-thread `continue` requests after a pool switch.
///
/// A thread `create` succeeds on `a`, then `a` crosses 99% weekly and the pool
/// moves to `b`. The subsequent `continue` reaches `b`, which returns 404
/// `thread_not_found`, and re-opening the conversation as a `create` succeeds
/// on `b`.
///
/// Enables `messageThreads` and starts seeded with no real-time wait.
pub fn run_10_thread_continue() -> Result<Plan, Error> {
    let thread = || Request::new(SESSION, OPUS);
    let part = Part::new("continue-after-move", pair())
        .settings(Settings::new().message_threads(true))
        .then([
            Action::Send(thread().thread_create()),
            set("a", healthy(0.99, 2 * DAY)),
            Action::Send(thread()),
            Action::Send(thread().thread_continue(1)),
            Action::Send(thread().thread_create()),
            Action::ReadCurrentAccount,
        ]);
    Plan::new("run-10-thread-continue", "A thread continue after a move")?.part(part)
}

/// Run 11, strict advisor eligibility.
///
/// Part one: `a` starts with its Fable window read spent a minute ago, so a
/// Fable request goes to `b`, a plain Opus request stays on `a`, and an Opus
/// request with a Fable advisor goes to `b`, which can serve both models,
/// while the pool stays on `a`. Part two: both accounts start with their
/// Fable windows spent, so no account can serve the advisor, and the advisor
/// request is chosen on its own model: `a`, the current account.
///
/// The spent Fable readings are seeded, not brought in by a refusal, because
/// the resend after a Fable refusal moves the whole pool (run 2), which would
/// leave nothing on `a` to compare with. Seeded for that reason and so that
/// `a` is current. No real wait. The readings stay fresh for the run's few
/// seconds (30 minutes by default), so this run does not share a start with
/// run 12.
pub fn run_11_advisor_eligibility() -> Result<Plan, Error> {
    let advised = || Action::Send(Request::new(SESSION, OPUS).with_advisor(FABLE));
    let fable_spent = SeedReading::new(WindowName::FableWeekly, 1.01, 3 * DAY, -MINUTE);
    let strict = Part::new(
        "advisor-narrows",
        vec![
            AccountPlan::known("a", healthy(0.2, 2 * DAY)).seeded(fable_spent),
            AccountPlan::known("b", healthy(0.2, 6 * DAY)),
        ],
    )
    .then([
        fable(),
        opus(),
        advised(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let degraded = Part::new(
        "no-account-serves-the-advisor",
        vec![
            AccountPlan::known("a", healthy(0.2, 2 * DAY)).seeded(fable_spent),
            AccountPlan::known("b", healthy(0.2, 6 * DAY)).seeded(fable_spent),
        ],
    )
    .then([advised(), opus(), Action::ReadCurrentAccount]);
    Plan::new("run-11-advisor-eligibility", "Strict advisor eligibility")?
        .part(strict)?
        .part(degraded)
}

/// Run 12: clears and revalidates a stale spent Fable quota reading after 30 minutes.
///
/// `a` starts with a seeded 101% Fable reading (resetting in 7 days) while the
/// fake now reports 30%.
///
/// - Part 1 (1 minute old): reading is fresh, so Fable routes to `b` while Opus
///   stays on `a`.
/// - Part 2 (31 minutes old): reading is stale and cleared on the first Fable
///   request, which `a` serves.
/// - Part 3 (31 minutes old, still refused): `a` refuses again, failing over to
///   `b` and moving the whole pool (including Opus) to `b` as in run 2.
///
/// Seeded so the 31-minute reading age requires no real-time wait.
pub fn run_12_stale_fable_reading() -> Result<Plan, Error> {
    let accounts = |seen_in: i64| {
        let fake = healthy(0.2, 2 * DAY).fable_weekly(0.3, 7 * DAY);
        vec![
            AccountPlan::known("a", healthy(0.2, 2 * DAY))
                .reporting(fake)
                .seeded(SeedReading::new(
                    WindowName::FableWeekly,
                    1.01,
                    7 * DAY,
                    seen_in,
                )),
            AccountPlan::known("b", healthy(0.2, 6 * DAY))
                .reporting(healthy(0.2, 6 * DAY).fable_weekly(0.3, 7 * DAY)),
        ]
    };
    let fresh = Part::new("fresh-reading", accounts(-MINUTE)).then([
        fable(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let stale_served = Part::new("stale-reading-served", accounts(-31 * MINUTE)).then([
        fable(),
        fable(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    let stale_refused = Part::new("stale-reading-refused", accounts(-31 * MINUTE)).then([
        answer("a", spent(WindowName::FableWeekly, 60, 7 * DAY)),
        fable(),
        fable(),
        opus(),
        Action::ReadCurrentAccount,
    ]);
    Plan::new("run-12-stale-fable-reading", "A stale Fable reading")?
        .part(fresh)?
        .part(stale_served)?
        .part(stale_refused)
}

/// Every run, in order.
pub fn all() -> Result<Vec<Plan>, Error> {
    Ok(vec![
        run_01_rotation()?,
        run_02_quota_refusal()?,
        run_03_per_minute_limit()?,
        run_04_priority_tiers()?,
        run_05_soonest_weekly_reset()?,
        run_06_session_reset()?,
        run_07_every_account_spent()?,
        run_08_token_refresh()?,
        run_09_storm_control()?,
        run_10_thread_continue()?,
        run_11_advisor_eligibility()?,
        run_12_stale_fable_reading()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_run_is_a_valid_plan_with_a_unique_name() {
        let plans = all().unwrap();
        let mut names: Vec<&str> = plans.iter().map(|plan| plan.run().as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 12);
        for plan in &plans {
            let text = serde_json::to_string(plan).unwrap();
            let read: Plan = serde_json::from_str(&text).unwrap();
            assert_eq!(&read, plan);
        }
    }
}
