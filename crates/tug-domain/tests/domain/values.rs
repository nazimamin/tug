//! Random values for the sequences of the property tests: what a pool
//! starts from, what a reply says, what a renewal answers and what the
//! operator commands. Every value is built through the crate's public
//! constructors, so each is one the core or the store could hand over. A
//! sequence drawn `extreme` also draws the values at the edges: moments near
//! the ends of time, waits and readings far out of range, and ramps and
//! holds of every length the types allow.

use std::num::NonZeroU32;
use std::time::Duration;

use tug_domain::{
    AccountRefusal, AccountSettings, AccountThresholds, AdvisorEligibility, CreditsHold,
    CreditsReason, CreditsScope, Denial, Entitlement, ErrorCode, ErrorReason, Family, Head, Health,
    Link, Model, ModelId, NotRenewed, Overrides, Plan, Quota, Ramp, RateLimit, Readings,
    RefusalCode, Request, Saved, Seen, Settings, Stated, Text, Thresholds, Time, Used, Verdict,
    Window,
};

use crate::support::{Seeded, model, ratio};

/// A moment `millis` after `now`, saturating at the ends of time.
pub fn plus(now: Time, millis: i64) -> Time {
    Time::from_millis(now.as_millis().saturating_add(millis))
}

/// A model of no known family, one of `count`.
pub fn other_model(rng: &mut Seeded, count: u64) -> Model {
    let id = ModelId::new(&format!("other-{}", rng.below(count))).unwrap();
    Model::new(id, Family::Other)
}

/// The model of a request, or none.
pub fn random_model(rng: &mut Seeded) -> Option<Model> {
    match rng.below(12) {
        0 => None,
        1..=3 => Some(model(Family::Fable)),
        4 => Some(model(Family::Sonnet)),
        5..=8 => Some(model(Family::Opus)),
        9 => Some(model(Family::Haiku)),
        _ => Some(other_model(rng, 40)),
    }
}

/// A reading, mostly near the default threshold.
pub fn random_used(rng: &mut Seeded, extreme: bool) -> Used {
    let mut values = vec![0.0, 0.1, 0.5, 0.9, 0.97, 0.98, 0.985, 0.99, 1.0, 1.2];
    if extreme {
        values.extend([f64::MAX, -1.0, 1e-300, f64::MIN]);
    }
    Used::new(rng.pick(&values)).unwrap()
}

/// A moment around `now`, or with `extreme` sometimes at an end of time.
pub fn random_time(rng: &mut Seeded, now: Time, extreme: bool) -> Time {
    let mut offsets: Vec<i64> = vec![
        -86_400_000,
        -3_600_000,
        -1000,
        -1,
        0,
        1,
        500,
        5_000,
        30_000,
        60_000,
        300_000,
        3_600_000,
        5 * 3_600_000,
        86_400_000,
        3 * 86_400_000,
        7 * 86_400_000,
    ];
    if extreme && rng.chance(15) {
        let ends = [i64::MAX, i64::MIN, 0, -1, i64::MAX - 1, i64::MIN + 1];
        return Time::from_millis(rng.pick(&ends));
    }
    if extreme {
        offsets.extend([i64::MAX / 2, i64::MIN / 2]);
    }
    plus(now, rng.pick(&offsets))
}

fn random_stated(rng: &mut Seeded, now: Time, extreme: bool) -> Stated {
    Stated {
        used: rng.chance(65).then(|| random_used(rng, extreme)),
        resets_at: rng.chance(65).then(|| random_time(rng, now, extreme)),
        rejected: rng.pick(&[None, None, Some(false), Some(false), Some(true)]),
    }
}

/// What a reply's quota headers state.
pub fn random_readings(rng: &mut Seeded, now: Time, extreme: bool) -> Readings {
    let mut window = |percent| {
        if rng.chance(percent) {
            random_stated(rng, now, extreme)
        } else {
            Stated::default()
        }
    };
    let (five_hour, weekly, fable) = (window(70), window(70), window(35));
    let verdicts = [
        None,
        None,
        Some(Verdict::Allowed),
        Some(Verdict::Allowed),
        Some(Verdict::AllowedWarning),
        Some(Verdict::Rejected),
        Some(Verdict::Unknown),
    ];
    Readings {
        five_hour,
        weekly,
        fable,
        verdict: rng.pick(&verdicts),
        names_five_hour: rng.chance(50),
        ..Readings::default()
    }
}

fn random_refusal(rng: &mut Seeded) -> AccountRefusal {
    let codes = [
        RefusalCode::VerificationRequired,
        RefusalCode::AccountOnHold,
        RefusalCode::OrganizationOnHold,
        RefusalCode::OrganizationDisabled,
        RefusalCode::RestrictedRegimeEndpoint,
        RefusalCode::IpNotInAllowedRange,
    ];
    AccountRefusal::new(
        rng.pick(&codes),
        Text::new("refused by upstream").unwrap(),
        rng.chance(50)
            .then(|| Link::new("https://claude.ai/appeal").unwrap()),
        rng.chance(50)
            .then(|| Link::new("https://claude.ai/verify").unwrap()),
    )
}

fn random_retry_after(rng: &mut Seeded, extreme: bool) -> Option<i64> {
    let mut values = vec![
        None,
        Some(1),
        Some(1),
        Some(2),
        Some(5),
        Some(30),
        Some(60),
        Some(61),
        Some(300),
        Some(301),
        Some(3600),
        Some(9999),
    ];
    if extreme {
        values.extend([Some(0), Some(-1), Some(-5), Some(i64::MIN), Some(i64::MAX)]);
    }
    rng.pick(&values)
}

fn random_limit(rng: &mut Seeded, now: Time, extreme: bool) -> RateLimit {
    match rng.below(10) {
        0 | 1 => RateLimit::Bare {
            message: rng
                .chance(50)
                .then(|| Text::new("too many requests").unwrap()),
        },
        2 => RateLimit::NotRetryable,
        _ => RateLimit::Limited {
            readings: random_readings(rng, now, extreme),
            retry_after: random_retry_after(rng, extreme),
        },
    }
}

fn random_denial(rng: &mut Seeded) -> Denial {
    match rng.below(5) {
        0 => Denial::Plain,
        1 => Denial::Scope {
            client_credential: true,
        },
        2 => Denial::Scope {
            client_credential: false,
        },
        3 => Denial::Entitlement {
            detail: rng
                .chance(50)
                .then(|| Text::new("org not allowed").unwrap()),
        },
        _ => Denial::Account(random_refusal(rng)),
    }
}

fn random_credits(rng: &mut Seeded, request: &Request) -> Head {
    let scope = if rng.chance(80) {
        let model = match rng.below(5) {
            0 => None,
            1 => request.model.clone(),
            2 => request.advisor.clone(),
            3 => Some(model(Family::Fable)),
            _ => Some(other_model(rng, 40)),
        };
        let reasons = [CreditsReason::NotInPlan, CreditsReason::AllowanceSpent];
        CreditsScope::Family {
            model,
            reason: rng.pick(&reasons),
            detail: Text::new("usage credits are required").unwrap(),
        }
    } else {
        CreditsScope::Request
    };
    Head::CreditsRequired {
        forbidden: rng.chance(30),
        scope,
    }
}

/// The head of a reply to `request`, or how its call ended without one.
pub fn random_head(rng: &mut Seeded, now: Time, request: &Request, extreme: bool) -> Head {
    let readings = random_readings(rng, now, extreme);
    match rng.below(100) {
        0..=39 => Head::Answered {
            status: rng.pick(&[200, 200, 200, 200, 201, 204, 400, 404, 500, 503, 529]),
            readings,
        },
        40..=59 => Head::RateLimited(random_limit(rng, now, extreme)),
        60..=66 => Head::Unauthorized {
            readings,
            renewable: rng.chance(70),
        },
        67..=74 => Head::Forbidden {
            readings,
            denial: random_denial(rng),
        },
        75..=78 => Head::AccountRefused {
            readings,
            refusal: random_refusal(rng),
        },
        79..=86 => random_credits(rng, request),
        87..=90 => Head::BillingRefused,
        91..=94 => Head::StreamFailed { readings },
        _ => Head::TransportFailed {
            transient: rng.chance(40),
        },
    }
}

/// Why the renewal of a token failed.
pub fn random_not_renewed(rng: &mut Seeded, now: Time) -> NotRenewed {
    match rng.below(4) {
        0 => NotRenewed::GrantRefused {
            detail: Text::new("invalid_grant").unwrap(),
        },
        1 => NotRenewed::OnHold {
            appeal: Link::new("https://claude.ai/appeal").unwrap(),
        },
        2 => NotRenewed::Held {
            until: None,
            status: rng.pick(&[None, Some(403), Some(500)]),
        },
        _ => NotRenewed::Held {
            until: Some(plus(now, rng.pick(&[-1000, 0, 500, 30_000, 120_000]))),
            status: Some(429),
        },
    }
}

/// An account's own settings, as the config file gives them.
pub fn random_account_settings(rng: &mut Seeded) -> AccountSettings {
    let thresholds = match rng.below(10) {
        0 => AccountThresholds::All(ratio(rng.pick(&[0.5, 0.9, 1.0]))),
        1 => AccountThresholds::Some(Overrides::new(
            rng.chance(50).then(|| ratio(0.9)),
            rng.chance(30).then(|| ratio(0.5)),
            rng.chance(30).then(|| ratio(0.95)),
            rng.chance(30).then(|| ratio(0.7)),
            None,
        )),
        _ => AccountThresholds::Inherit,
    };
    AccountSettings::new(rng.pick(&[0, 0, 0, 1, -1, 2]), thresholds)
}

fn random_ramp(rng: &mut Seeded, extreme: bool) -> Ramp {
    if !extreme || rng.chance(50) {
        if rng.chance(20) {
            let step = Duration::from_millis(250);
            return Ramp::new(false, 1.0, 1.0, step, Duration::from_secs(30)).unwrap();
        }
        return Ramp::default();
    }
    let start = rng.pick(&[1.0, 1e-300, 1e300, 0.5, 3.0, f64::MAX, f64::MIN_POSITIVE]);
    let step = rng.pick(&[1.0, 1e-300, 1e300, 0.25, f64::MAX, f64::MIN_POSITIVE]);
    let every = rng.pick(&[
        Duration::from_nanos(1),
        Duration::from_millis(250),
        Duration::from_secs(1),
        Duration::MAX,
        Duration::from_micros(1500),
    ]);
    let window = rng.pick(&[
        Duration::from_nanos(1),
        Duration::from_secs(30),
        Duration::MAX,
        Duration::from_millis(1),
        Duration::from_secs(86_400),
    ]);
    Ramp::new(rng.chance(85), start, step, every, window).unwrap()
}

/// The pool's settings, as the config file gives them.
pub fn random_settings(rng: &mut Seeded, extreme: bool) -> Settings {
    let thresholds = Thresholds::new(
        ratio(rng.pick(&[0.98, 0.98, 0.9, 0.5, 1.0])),
        rng.chance(20).then(|| ratio(0.9)),
        rng.chance(20).then(|| ratio(0.95)),
        rng.chance(20).then(|| ratio(0.8)),
        rng.chance(20).then(|| ratio(0.6)),
    );
    let mut holds = vec![0, 0, 2, 10, 600];
    if extreme {
        holds.extend([1, u32::MAX]);
    }
    let advisors = [
        AdvisorEligibility::Strict,
        AdvisorEligibility::Strict,
        AdvisorEligibility::Prefer,
    ];
    Settings::default()
        .with_thresholds(thresholds)
        .with_advisor(rng.pick(&advisors))
        .with_prefer_soonest_weekly_reset(rng.chance(40))
        .with_switch_on_session_reset(rng.chance(75))
        .with_hold_seconds(rng.pick(&holds))
        .with_ramp(random_ramp(rng, extreme))
}

fn random_window(rng: &mut Seeded, now: Time, extreme: bool) -> Window {
    let reading = rng.chance(60).then(|| {
        let at = plus(now, -i64::try_from(rng.below(3_600_000)).unwrap());
        Seen::new(random_used(rng, extreme), at)
    });
    let resets = rng.chance(70).then(|| random_time(rng, now, extreme));
    Window::new(reading, resets)
}

fn random_quota(rng: &mut Seeded, now: Time, extreme: bool) -> Quota {
    let fable = if rng.chance(40) {
        random_window(rng, now, extreme)
    } else {
        Window::default()
    };
    let verdicts = [
        Verdict::Allowed,
        Verdict::Rejected,
        Verdict::AllowedWarning,
        Verdict::Unknown,
    ];
    let verdict = rng.chance(30).then(|| {
        let at = plus(now, -i64::try_from(rng.below(3_600_000)).unwrap());
        Seen::new(rng.pick(&verdicts), at)
    });
    Quota::default()
        .with_five_hour(random_window(rng, now, extreme))
        .with_weekly(random_window(rng, now, extreme))
        .with_fable(fable)
        .with_verdict(verdict)
        .with_five_hour_stated(rng.pick(&[None, Some(true), Some(false)]))
        .with_weekly_stated(rng.pick(&[None, Some(true), Some(false)]))
}

fn random_health(rng: &mut Seeded, now: Time, extreme: bool) -> Health {
    match rng.below(10) {
        0 => Health::Resting {
            until: random_time(rng, now, extreme),
            since: plus(now, -i64::try_from(rng.below(120_000)).unwrap()),
        },
        1 => {
            let codes = [
                ErrorCode::RefreshRejected,
                ErrorCode::CredentialRejected,
                ErrorCode::Refused(RefusalCode::AccountOnHold),
            ];
            let detail = Text::new("saved error").unwrap();
            Health::Error(ErrorReason::new(
                rng.pick(&codes),
                detail,
                plus(now, -5000),
                None,
            ))
        }
        _ => Health::Ok,
    }
}

fn random_holds(rng: &mut Seeded, now: Time, extreme: bool, order: &mut u64) -> Vec<CreditsHold> {
    if !rng.chance(20) {
        return Vec::new();
    }
    let reasons = [CreditsReason::NotInPlan, CreditsReason::AllowanceSpent];
    (0..=rng.below(3))
        .map(|_| {
            let held = if rng.chance(60) {
                model(Family::Fable)
            } else {
                other_model(rng, 5)
            };
            *order += 1;
            CreditsHold::new(
                &held,
                rng.pick(&reasons),
                Text::new("credits"),
                plus(now, -1000),
                NonZeroU32::MIN,
                rng.chance(80).then(|| random_time(rng, now, extreme)),
                *order,
            )
        })
        .collect()
}

/// What the store kept for one account. `order` numbers the usage-credits
/// holds across the pool.
pub fn random_saved(rng: &mut Seeded, now: Time, extreme: bool, order: &mut u64) -> Saved {
    if rng.chance(35) {
        return Saved::default();
    }
    let quota = random_quota(rng, now, extreme);
    let health = random_health(rng, now, extreme);
    let entitlement = rng.chance(10).then(|| {
        let count = NonZeroU32::new(1 + u32::try_from(rng.below(3)).unwrap()).unwrap();
        let until = rng.chance(70).then(|| random_time(rng, now, extreme));
        Entitlement::new(until, Text::new("denied"), plus(now, -60_000), count)
    });
    let billing = rng.chance(10).then(|| random_time(rng, now, extreme));
    let credits = random_holds(rng, now, extreme, order);
    Saved::new(quota, health, entitlement, billing, credits)
}

/// A plan a new sign-in reports.
pub fn random_plan(rng: &mut Seeded) -> Plan {
    let text = |rng: &mut Seeded, percent, words: &[&str]| {
        rng.chance(percent)
            .then(|| Text::new(rng.pick(words)).unwrap())
    };
    Plan::new(
        text(rng, 40, &["team", "personal"]),
        text(rng, 40, &["tier-1", "tier-2"]),
        text(rng, 20, &["seat"]),
        rng.pick(&[None, Some(true), Some(false)]),
        rng.pick(&[None, Some(true), Some(false)]),
    )
}
