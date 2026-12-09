//! The property tests (section 7.2 of the design note), checked along
//! sequences: each seed drives one pool through hundreds of steps of
//! requests, outcomes of every class, commands and moves of the clock, with
//! several requests open at once and abandoned at any point (the
//! `sequence` module). Every property is checked at every step it speaks
//! about, and a failure names its seed and step, which `TUG_SEED=<seed>`
//! replays alone with the domain's answers printed. The states the
//! properties are about are counted, and a generator that stops reaching
//! them fails.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use crate::sequence::{Fault, Found, Reach, run};

/// How many sequences run, and how many steps each takes. One in five draws
/// its values at the edges.
const SEQUENCES: u64 = 2_000;
const STEPS: usize = 300;
/// One in this many sequences runs twice, to compare the two runs.
const TWICE_EVERY: u64 = 8;
const SEED_ENV: &str = "TUG_SEED";

/// What every sequence found, run once for all the tests in a property suite.
#[derive(Debug, Default)]
pub struct Report {
    pub faults: Vec<(u64, Fault)>,
    pub reach: Reach,
    pub seeds: u64,
}

/// Runs `sequences` deterministic seeds (or one seed named by `env_var`),
/// re-running every `twice_every` seed from scratch to verify determinism.
pub fn run_report(
    env_var: &str,
    sequences: u64,
    twice_every: u64,
    run_seed: impl Fn(u64, bool) -> Found,
) -> Report {
    let only = std::env::var(env_var)
        .ok()
        .and_then(|seed| seed.parse::<u64>().ok());
    let seeds: Vec<u64> = only.map_or_else(|| (0..sequences).collect(), |seed| vec![seed]);
    let mut report = Report::default();
    for seed in seeds {
        report.seeds += 1;
        run_one(seed, only.is_some(), twice_every, &run_seed, &mut report);
    }
    report
}

fn run_one(
    seed: u64,
    printed: bool,
    twice_every: u64,
    run_seed: &impl Fn(u64, bool) -> Found,
    report: &mut Report,
) {
    let twice = seed.is_multiple_of(twice_every);
    let first = catch_unwind(AssertUnwindSafe(|| run_seed(seed, twice || printed)));
    let Ok(found) = first else {
        let fault = Fault {
            property: "no panic",
            step: 0,
            detail: "the sequence panicked; replay it to see where".to_owned(),
        };
        report.faults.push((seed, fault));
        return;
    };
    if printed {
        found.trace.iter().for_each(|line| println!("{line}"));
    }
    if twice {
        let again = run_seed(seed, true);
        if again.trace != found.trace || again.pool != found.pool {
            let at = found
                .trace
                .iter()
                .zip(&again.trace)
                .position(|(a, b)| a != b);
            let fault = Fault {
                property: "same inputs",
                step: at.unwrap_or(found.trace.len()),
                detail: "two runs of one seed answered differently".to_owned(),
            };
            report.faults.push((seed, fault));
        }
    }
    for (state, count) in found.reach {
        *report.reach.entry(state).or_default() += count;
    }
    report
        .faults
        .extend(found.faults.into_iter().map(|fault| (seed, fault)));
}

/// Fails with the first fault of `property`, naming the seed to replay.
pub fn assert_holds(report: &Report, property: &str, env_var: &str) {
    let faults: Vec<_> = report
        .faults
        .iter()
        .filter(|(_, fault)| fault.property == property)
        .collect();
    if let Some((seed, fault)) = faults.first() {
        panic!(
            "{property} fails for seed {seed} at step {} (replay with {env_var}={seed}), {} \
             faults in all: {}",
            fault.step,
            faults.len(),
            fault.detail
        );
    }
}

/// Asserts every reachability floor when a full suite ran.
pub fn assert_floors(report: &Report, sequences: u64, floors: &[(&str, u64)]) {
    if report.seeds < sequences {
        return;
    }
    let shown: BTreeMap<_, _> = report.reach.iter().collect();
    println!("{shown:#?}");
    let short: Vec<_> = floors
        .iter()
        .filter(|(state, floor)| report.reach.get(state).copied().unwrap_or(0) < *floor)
        .collect();
    assert!(
        short.is_empty(),
        "below their floors: {short:?}; reached: {shown:#?}"
    );
}

fn report() -> &'static Report {
    static REPORT: OnceLock<Report> = OnceLock::new();
    REPORT.get_or_init(|| {
        run_report(SEED_ENV, SEQUENCES, TWICE_EVERY, |seed, traced| {
            run(seed, STEPS, seed % 5 == 4, traced)
        })
    })
}

fn holds(property: &str) {
    assert_holds(report(), property, SEED_ENV);
}

/// No input panics: no sequence, including those that draw moments near
/// the ends of time, waits and readings far out of range, and ramps and
/// holds of every length the types allow.
#[test]
fn no_input_panics() {
    holds("no panic");
}

/// Two runs of one seed, their pools built apart rather than cloned, give
/// the same answer at every step and end equal, so nothing the domain reads
/// depends on the order a map hands out its entries.
#[test]
fn the_same_inputs_give_the_same_decision() {
    holds("same inputs");
}

/// When `decide` serves a request on the current account, by a move, by a
/// diversion or as the recheck, the account holds no usage-credits hold for
/// the model's family that ends after the moment.
#[test]
fn no_account_is_chosen_for_a_model_its_plan_refuses() {
    holds("plan refuses");
}

/// When `decide` serves with `Current` or `Diverted`, the account can serve the
/// model; with `Moved` too, but for the last-resort pass, which serves an
/// account a reading blocks once a reset it waited for has passed (behavior).
/// The recheck goes only to an account that is enabled, not in error, in no
/// billing or entitlement cooldown, and past its rest's floor.
#[test]
fn an_account_at_rest_is_never_chosen_before_its_rest_ends() {
    holds("at rest");
}

/// The views leave the pool as it was.
#[test]
fn choose_changes_nothing() {
    holds("views");
}

/// `advance` twice at one moment is `advance` once, and the second reports
/// nothing; `advance` to one moment and then a later one leaves the accounts
/// and the standings as `advance` to the later one alone does.
#[test]
fn advance_is_idempotent_and_monotone() {
    holds("advance");
}

/// Outside a detour or a bare 429's resend, the account `decide` serves is
/// not one the request has tried.
#[test]
fn a_served_account_was_not_tried() {
    holds("not tried");
}

/// The view of where a first attempt goes names the account `decide` then
/// serves, and nobody when it serves nobody, whenever no recheck is
/// involved.
#[test]
fn next_for_agrees_with_decide() {
    holds("next for");
}

/// Every slot `admit` gives out is given back once, by the head or by
/// `release`, and every conversation a request opened is closed: after
/// each step each account counts exactly the requests out on it and each
/// conversation exactly its open requests, and once every request has ended
/// both are zero.
#[test]
fn every_slot_and_conversation_is_given_back() {
    holds("slots");
}

/// A decision names accounts of the pool alone: the one it serves, every
/// other once, and `Renew` and the current account never name an account
/// that has left.
#[test]
fn a_decision_never_names_a_removed_account() {
    holds("removed");
}

/// Only a walk moves the pool: `advance`, `admit`, `learn` and a
/// completion never move it, and neither does a detour, a bare 429's resend
/// or a usage-credits recheck.
#[test]
fn only_a_walk_moves_the_pool() {
    holds("pool moves");
}

/// A pool rebuilt from the records the pool emitted, with each account's
/// priority and thresholds from the config file, equals the live pool after
/// every command and at the end; a `Record::Current` comes exactly when the
/// current account changed; and no record names an account the store does
/// not have.
#[test]
fn the_records_rebuild_the_pool() {
    holds("rebuild");
}

/// A command `prepare` refuses, `apply` refuses too, and it changes nothing.
#[test]
fn a_refused_command_changes_nothing() {
    holds("commands");
}

/// A wait always ends ahead of the moment it was given, so a request told
/// to wait never asks again at the same moment for ever.
#[test]
fn every_wait_ends_ahead_of_where_it_began() {
    holds("waits");
}

/// The floors under the states the properties are about, each about half
/// of what the 2,000 sequences reach. A generator that stops reaching one of
/// them fails here rather than passing on nothing.
const FLOORS: [(&str, u64); 23] = [
    ("a diversion", 250),
    ("a diversion read from the memory", 60),
    ("a recheck", 3_000),
    ("no account while the recheck is throttled", 6_000),
    ("a usage-credits recheck", 50),
    ("a bare 429's resend", 600),
    ("a bare 429's resend on its account", 80),
    ("a hold", 12_000),
    ("an inline wait", 120),
    ("a request woken from a wait", 10_000),
    ("a request woken before its wait ended", 900),
    ("a choice beside a live rest", 2_800),
    ("a forced renewal that failed", 350),
    ("the pool's 402", 350),
    ("the pool's 502", 300),
    ("the pool's 503", 150),
    ("a kept usage-credits refusal", 180),
    ("a client that left with its request out", 2_500),
    ("a removal with a request out", 400),
    ("a completion", 4_000),
    ("a reload", 3_500),
    ("a view compared with decide", 14_000),
    ("a restart compared", 25_000),
];

#[test]
fn the_sequences_reach_the_states_that_matter() {
    assert_floors(report(), SEQUENCES, &FLOORS);
}
