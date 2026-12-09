//! Stateful property tests covering newer domain subsystems: multi-provider
//! pools (`Anthropic` + `Codex`), `AuthKind::ApiKey` accounts, `allowed_models`
//! filters, `max_usage` and `max_spend` hard caps, account cordoning, saved
//! routing rules (`RuleSaved` / `RuleRemoved`), and session distribution with
//! AIMD concurrency learning.
//!
//! Runs deterministic seeded sequences through the public `tug_domain` surface,
//! verifying cross-feature invariants at every step and checking generator
//! reachability floors so silent test drift fails immediately. Replay any
//! failing seed with `TUG_EXTENDED_SEED=<seed>`.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use tug_domain::{
    Account, AccountCaps, AccountChoice, AccountId, AccountName, AccountSettings,
    AccountThresholds, AdaptiveConfig, AdaptiveScoring, Admit, Answer, Attempt, AuthKind, Cap,
    CapOverrides, Changes, Command, Current, DistributionMode, Error, Family, Head, Health, How,
    MaxSpend, Model, ModelId, ModelPattern, NewAccount, Next, OnUnavailable, Outcome, Plan, Pool,
    Provider, Quota, Ramp, RateLimit, Readings, Receipt, Record, Reply, Request, Restored, Role,
    Rule, RuleEnd, RuleEndReason, RuleId, RuleScope, Saved, Seen, Sent, SessionId, Settings, Spend,
    Stated, Text, Thread, Time, Used, Verdict, WaitKind, When, Window, admit, advance, apply,
    close, decide, learn, next_for, open, prepare, release, spend_cap_reached,
};

use crate::properties::{Report, assert_floors, assert_holds, run_report};
use crate::sequence::{Fault, Found, Reach, Store, compare_pools};
use crate::support::{DAY, HOUR, MINUTE, NOW, Seeded, id, model};
use crate::values::{plus, random_head, random_model, random_readings, random_used};

/// How many deterministic multi-provider sequences run per test execution.
const SEQUENCES: u64 = 800;
/// Steps per sequence.
const STEPS: usize = 200;
/// One in this many sequences runs twice from scratch to verify determinism.
const TWICE_EVERY: u64 = 10;
/// Concurrent open request slots per sequence.
const SLOTS: usize = 5;
const SEED_ENV: &str = "TUG_EXTENDED_SEED";

#[derive(Debug)]
enum Stage {
    Decide,
    Waiting { until: Time, kind: WaitKind },
    Chosen { account: AccountId },
    AdmitWait { account: AccountId, until: Time },
    Out { sent: Sent },
    Relayed { receipt: Receipt },
}

#[derive(Debug)]
struct Open {
    request: Request,
    attempt: Attempt,
    stage: Stage,
}

fn known_models() -> Vec<ModelId> {
    [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-4-5",
        "claude-fable-5",
        "gpt-5.4",
        "gpt-5.3-codex",
    ]
    .into_iter()
    .map(|raw| ModelId::new(raw).unwrap())
    .collect()
}

fn codex_model(rng: &mut Seeded) -> Model {
    let raw = if rng.chance(50) {
        "gpt-5.4"
    } else {
        "gpt-5.3-codex"
    };
    Model::new(ModelId::new(raw).unwrap(), Family::Other)
}

fn pattern(raw: &str) -> ModelPattern {
    ModelPattern::new(raw).unwrap()
}

fn session_id(index: u64) -> SessionId {
    SessionId::try_from(format!("sess-{index}").as_str()).unwrap()
}

fn random_adaptive(rng: &mut Seeded) -> AdaptiveConfig {
    let min_cap: f64 = rng.pick(&[1.0_f64, 1.5, 2.0]);
    let max_cap: f64 = rng.pick(&[4.0_f64, 8.0, 16.0, 64.0]);
    let initial = rng
        .pick(&[min_cap, (min_cap + max_cap) * 0.5, max_cap])
        .clamp(min_cap, max_cap);
    let scoring = if rng.chance(50) {
        AdaptiveScoring::Burndown
    } else {
        AdaptiveScoring::Pressure
    };
    let config = AdaptiveConfig {
        min_conc_cap: min_cap,
        max_conc_cap: max_cap,
        initial_conc_cap: initial,
        conc_backoff: rng.pick(&[0.3, 0.5, 0.8]),
        conc_backoff_to: rng.pick(&[0.5, 0.75, 0.9]),
        conc_growth: rng.pick(&[0.05, 0.2, 0.5]),
        scoring,
        pressure_five_hour: rng.chance(50),
        five_hour_soft_margin: rng.pick(&[0.0, 0.05, 0.15]),
        ..AdaptiveConfig::default()
    };
    config.validate().unwrap();
    config
}

fn random_extended_settings(rng: &mut Seeded) -> Settings {
    let distribute = match rng.below(4) {
        0 => DistributionMode::Off,
        1 => DistributionMode::Even,
        2 => DistributionMode::Load,
        _ => DistributionMode::Adaptive,
    };
    let ramp = if rng.chance(50) {
        Ramp::default()
    } else {
        Ramp::new(
            false,
            1.0,
            1.0,
            Duration::from_millis(250),
            Duration::from_secs(30),
        )
        .unwrap()
    };
    Settings::default()
        .with_distribute(distribute)
        .with_adaptive(random_adaptive(rng))
        .with_ramp(ramp)
        .with_hold_seconds(rng.pick(&[0, 5, 15]))
        .with_prefer_soonest_weekly_reset(rng.chance(50))
}

fn random_acct_settings(rng: &mut Seeded, provider: Provider, auth: AuthKind) -> AccountSettings {
    let priority = rng.pick(&[0, 0, 0, 1, 2]);
    let mut settings = AccountSettings::new(priority, AccountThresholds::Inherit);
    if rng.chance(30) {
        let patterns = match provider {
            Provider::Anthropic => match rng.below(3) {
                0 => vec![pattern("claude-opus-*")],
                1 => vec![pattern("claude-sonnet-*"), pattern("claude-haiku-*")],
                _ => vec![pattern("claude-fable-*")],
            },
            Provider::Codex => vec![pattern(if rng.chance(50) {
                "gpt-5.4"
            } else {
                "gpt-5.3-codex"
            })],
        };
        settings = settings.with_allowed_models(patterns);
    }
    if provider == Provider::Anthropic && auth == AuthKind::OAuth && rng.chance(30) {
        let cap = Cap::new(rng.pick(&[0.0, 0.6, 0.85])).unwrap();
        settings = settings.with_max_usage(AccountCaps::Some(CapOverrides::new(
            None,
            Some(cap),
            None,
            None,
            None,
        )));
    }
    if provider == Provider::Anthropic && auth == AuthKind::OAuth && rng.chance(35) {
        settings = settings
            .with_max_spend(Some(MaxSpend::new(50.0).unwrap()))
            .with_allow_extra_usage(rng.chance(50));
    }
    settings
}

fn random_initial_quota(rng: &mut Seeded, provider: Provider, now: Time) -> Quota {
    let used = random_used(rng, false);
    let mut quota = Quota::default()
        .with_five_hour(Window::new(
            Some(Seen::new(used, now)),
            Some(now + 4 * HOUR),
        ))
        .with_weekly(Window::new(
            Some(Seen::new(rng.pick(&[Used::new(0.1).unwrap(), used]), now)),
            Some(now + 4 * DAY),
        ));
    if provider == Provider::Anthropic && rng.chance(35) {
        let used_minor = rng.pick(&[0, 2_500, 5_000, 6_500]);
        quota = quota.with_spend(Some(Spend {
            enabled: true,
            used_minor: Some(used_minor),
            limit_minor: Some(10_000),
            currency: Some(Text::new("USD").unwrap()),
            exponent: Some(2),
            user_disabled: false,
            disabled_reason: None,
        }));
    }
    quota
}

struct Sequence {
    pool: Pool,
    now: Time,
    step: usize,
    slots: Vec<Option<Open>>,
    next_account: u64,
    next_rule: u64,
    open_go: HashMap<AccountId, u32>,
    store: Store,
    config: HashMap<AccountName, AccountSettings>,
    faults: Vec<Fault>,
    reach: Reach,
    trace: Option<Vec<String>>,
}

impl Sequence {
    fn start(rng: &mut Seeded, traced: bool) -> Sequence {
        let now = NOW;
        let settings = random_extended_settings(rng);
        let mut config = HashMap::new();
        let mut accounts = Vec::new();
        let specs = [
            (1, Provider::Anthropic, AuthKind::OAuth),
            (2, Provider::Anthropic, AuthKind::OAuth),
            (3, Provider::Anthropic, AuthKind::ApiKey),
            (4, Provider::Codex, AuthKind::OAuth),
            (5, Provider::Codex, AuthKind::OAuth),
        ];
        for (n, provider, auth) in specs {
            let name = AccountName::new(&format!("acct-{n}")).unwrap();
            let acct_settings = random_acct_settings(rng, provider, auth);
            config.insert(name.clone(), acct_settings.clone());
            let new = NewAccount::new(id(n), provider, name, acct_settings, Plan::default())
                .with_auth_kind(auth);
            let quota = random_initial_quota(rng, provider, now);
            let saved = Saved::new(quota, Health::Ok, None, None, Vec::new());
            accounts.push(Account::restore(new, false, saved));
        }
        let store = Store::new(&accounts, [Current::None; Provider::COUNT]);
        let (pool, changes) = Pool::new_with_rules(
            settings,
            accounts,
            [Restored::default(); Provider::COUNT],
            Vec::new(),
            Default::default(),
            known_models(),
            now,
        )
        .unwrap();
        let mut seq = Sequence {
            pool,
            now,
            step: 0,
            slots: (0..SLOTS).map(|_| None).collect(),
            next_account: 6,
            next_rule: 1,
            open_go: HashMap::new(),
            store,
            config,
            faults: Vec::new(),
            reach: Reach::new(),
            trace: traced.then(Vec::new),
        };
        seq.keep(&changes);
        seq
    }

    fn fault(&mut self, property: &'static str, detail: String) {
        if self
            .faults
            .iter()
            .filter(|f| f.property == property)
            .count()
            < 3
        {
            self.faults.push(Fault {
                property,
                step: self.step,
                detail,
            });
        }
    }

    fn count(&mut self, state: &'static str) {
        *self.reach.entry(state).or_default() += 1;
    }

    fn note(&mut self, line: impl FnOnce() -> String) {
        if let Some(trace) = &mut self.trace {
            trace.push(line());
        }
    }

    fn keep(&mut self, changes: &Changes) {
        self.keep_records(&changes.records);
    }

    fn keep_records(&mut self, records: &[Record]) {
        for record in records {
            if let Err(why) = self.store.write(record) {
                self.fault("rebuild", why);
            }
            match record {
                Record::RuleSaved(_) => self.count("rule saved"),
                Record::RuleRemoved { reason, .. } => {
                    self.count("rule removed");
                    if matches!(reason, RuleEndReason::Expired) {
                        self.count("rule expired");
                    }
                }
                Record::Cordoned { since: Some(_), .. } => self.count("account cordoned"),
                Record::Cordoned { since: None, .. } => self.count("account uncordoned"),
                Record::Added(_)
                | Record::Removed(_)
                | Record::Renamed { .. }
                | Record::Disabled { .. }
                | Record::Plan { .. }
                | Record::SubscriptionLost { .. }
                | Record::Quota { .. }
                | Record::Rests { .. }
                | Record::Current { .. } => {}
            }
        }
    }

    fn op(&mut self, rng: &mut Seeded, own: &mut Seeded) {
        let slot = usize::try_from(rng.below(SLOTS as u64)).unwrap();
        match rng.below(100) {
            0..=62 => self.request_step(slot, own),
            63..=67 => self.abandon(slot),
            68..=83 => self.command(own),
            84..=95 => self.tick(own),
            _ => self.bare_advance(),
        }
    }

    fn tick(&mut self, rng: &mut Seeded) {
        let delta = rng.pick(&[
            1_000,
            15_000,
            60_000,
            5 * 60_000,
            30 * 60_000,
            2 * 3_600_000,
            6 * 3_600_000,
        ]);
        self.now = plus(self.now, delta);
    }

    fn bare_advance(&mut self) {
        let changes = advance(&mut self.pool, self.now);
        self.keep(&changes);
        self.check_conc_cap_bounds();
    }

    fn open_request(&mut self, rng: &mut Seeded) -> Open {
        let provider = if rng.chance(40) {
            Provider::Codex
        } else {
            Provider::Anthropic
        };
        let req_model = match provider {
            Provider::Anthropic => random_model(rng).or_else(|| Some(model(Family::Opus))),
            Provider::Codex => Some(codex_model(rng)),
        };
        let conversation = rng.chance(80).then(|| {
            let sid = session_id(rng.below(6));
            open(&mut self.pool, &sid, &Thread::None, None, self.now)
        });
        let request = Request {
            provider,
            model: req_model,
            advisor: None,
            conversation,
            launch: None,
            profile: None,
            role: Role::Main,
            completion: true,
        };
        let attempt = Attempt::new(self.pool.settings());
        Open {
            request,
            attempt,
            stage: Stage::Decide,
        }
    }

    fn request_step(&mut self, slot: usize, rng: &mut Seeded) {
        let Some(mut open) = self.slots[slot].take() else {
            let created = self.open_request(rng);
            self.slots[slot] = Some(created);
            return;
        };
        let stage = open.stage;
        let next = match stage {
            Stage::Decide => self.step_decide(&mut open.request, &mut open.attempt),
            Stage::Waiting { until, kind } => {
                if self.now < until {
                    Some(Stage::Waiting { until, kind })
                } else {
                    self.step_decide(&mut open.request, &mut open.attempt)
                }
            }
            Stage::Chosen { account } => self.step_admit(&open.request, &mut open.attempt, account),
            Stage::AdmitWait { account, until } => {
                if self.now < until {
                    Some(Stage::AdmitWait { account, until })
                } else {
                    self.step_admit(&open.request, &mut open.attempt, account)
                }
            }
            Stage::Out { sent } => self.step_head(&open.request, &mut open.attempt, sent, rng),
            Stage::Relayed { receipt } => {
                let (_, changes) = learn(
                    &mut self.pool,
                    &open.request,
                    &mut open.attempt,
                    Outcome::Completed { receipt },
                    self.now,
                );
                self.keep(&changes);
                None
            }
        };
        if let Some(stage) = next {
            open.stage = stage;
            self.slots[slot] = Some(open);
        } else {
            self.close_conversation(&open.request);
        }
    }

    fn step_decide(&mut self, request: &mut Request, attempt: &mut Attempt) -> Option<Stage> {
        let preview = next_for(&self.pool, request, self.now);
        if let Some(preview_id) = preview
            && self
                .pool
                .account(preview_id)
                .is_none_or(|a| a.provider() != request.provider)
        {
            self.fault(
                "provider isolation",
                format!(
                    "next_for returned {preview_id} for {:?} request",
                    request.provider
                ),
            );
        }
        let (decision, changes) = decide(&mut self.pool, request, attempt, self.now);
        self.keep(&changes);
        self.note(|| format!("decide {:?} -> {:?}", request.provider, decision.answer));
        match decision.answer {
            Answer::Serve(serve) => {
                let directed = matches!(serve.how, How::Detour | How::SameAccount);
                if let Some(account) =
                    self.check_dispatch_invariants("served", request, serve.account, directed)
                {
                    if account.cordoned() && disallows_cordoned(serve.how) {
                        self.fault(
                            "cordon",
                            format!(
                                "served cordoned account {} via {:?}",
                                serve.account, serve.how
                            ),
                        );
                    }
                    self.record_serve_reach(&account, serve.how);
                }
                Some(Stage::Chosen {
                    account: serve.account,
                })
            }
            Answer::Wait { until, kind } => {
                if until <= self.now {
                    self.fault(
                        "waits",
                        format!("wait until {until:?} did not advance past {:?}", self.now),
                    );
                }
                Some(Stage::Waiting { until, kind })
            }
            Answer::Refuse(reply) => {
                self.record_refusal(&reply);
                None
            }
        }
    }

    fn check_dispatch_invariants(
        &mut self,
        verb: &str,
        request: &Request,
        account_id: AccountId,
        directed: bool,
    ) -> Option<Account> {
        let Some(account) = self.pool.account(account_id).cloned() else {
            self.fault(
                "provider isolation",
                format!("{verb} unknown account {account_id}"),
            );
            return None;
        };
        if account.provider() != request.provider {
            self.fault(
                "provider isolation",
                format!(
                    "{verb} {:?} account {account_id} for {:?} request",
                    account.provider(),
                    request.provider
                ),
            );
        }
        if !directed && !account.allows_model(request.model.as_ref()) {
            self.fault(
                "allowed models",
                format!(
                    "{verb} account {account_id} for disallowed model {:?}",
                    request.model
                ),
            );
        }
        if !directed && spend_cap_reached(&account) && !account_provably_free(&account) {
            self.fault(
                "spend cap",
                format!("{verb} account {account_id} despite binding spend cap"),
            );
        }
        Some(account)
    }

    fn record_serve_reach(&mut self, account: &Account, how: How) {
        match account.provider() {
            Provider::Anthropic => self.count("anthropic serve"),
            Provider::Codex => self.count("codex serve"),
        }
        if account.auth_kind() == AuthKind::ApiKey {
            self.count("api_key serve");
        }
        match how {
            How::Pinned => self.count("pinned serve"),
            How::Distributed | How::Untagged => self.count("distributed serve"),
            How::CordonedKeep => self.count("cordoned keep"),
            How::Current
            | How::Moved
            | How::Diverted
            | How::Detour
            | How::SameAccount
            | How::Recheck
            | How::CreditsRecheck
            | How::Reserved
            | How::Overflow
            | How::ExtraUsage
            | How::Draining
            | How::Reclaimed
            | How::Rollover => {}
        }
        let provider = account.provider();
        let mut saw_spend_cap = false;
        let mut saw_model_filter = false;
        for other in self.pool.accounts() {
            if other.provider() == provider && other.id() != account.id() {
                if spend_cap_reached(other) && !account_provably_free(other) {
                    saw_spend_cap = true;
                }
                if !other.allowed_models().is_empty() {
                    saw_model_filter = true;
                }
            }
        }
        if saw_spend_cap {
            self.count("spend cap active beside serve");
        }
        if saw_model_filter {
            self.count("allowed_models active beside serve");
        }
    }

    fn record_refusal(&mut self, reply: &Reply) {
        match reply {
            Reply::PinnedWrongProvider { .. } => self.count("pinned wrong provider"),
            Reply::RuleUnavailable { .. } => self.count("rule unavailable"),
            Reply::Exhausted(_)
            | Reply::Billing
            | Reply::ModelUnsupported { .. }
            | Reply::Refused { .. }
            | Reply::KeptCreditsRefusal
            | Reply::Unrenewed { .. }
            | Reply::RateLimited { .. }
            | Reply::BareRateLimit { .. }
            | Reply::UpstreamFailed
            | Reply::ModelBlocked { .. }
            | Reply::ModelHeld { .. }
            | Reply::Reserved { .. }
            | Reply::PinnedAccountGone { .. }
            | Reply::PinnedAccountError { .. } => {}
        }
    }

    fn step_admit(
        &mut self,
        request: &Request,
        attempt: &mut Attempt,
        account: AccountId,
    ) -> Option<Stage> {
        let (admit_result, changes) = admit(&mut self.pool, request, attempt, account, self.now);
        self.keep(&changes);
        match admit_result {
            Admit::Go(sent) => {
                let _ = self.check_dispatch_invariants("admitted", request, sent.account(), false);
                *self.open_go.entry(sent.account()).or_default() += 1;
                Some(Stage::Out { sent })
            }
            Admit::Wait { until } => {
                if until <= self.now {
                    self.fault("waits", format!("admit wait {until:?} <= {:?}", self.now));
                }
                Some(Stage::AdmitWait { account, until })
            }
            Admit::Choose => Some(Stage::Decide),
        }
    }

    fn step_head(
        &mut self,
        request: &Request,
        attempt: &mut Attempt,
        sent: Sent,
        rng: &mut Seeded,
    ) -> Option<Stage> {
        let account_id = sent.account();
        self.dec_go(account_id);
        let cap_before = self.pool.concurrency().cap(account_id);
        let head = build_head(rng, self.now, request, &self.pool, account_id);
        let (next, changes) = learn(
            &mut self.pool,
            request,
            attempt,
            Outcome::Head { sent, head },
            self.now,
        );
        self.keep(&changes);
        let cap_after = self.pool.concurrency().cap(account_id);
        if cap_after < cap_before {
            self.count("conc_cap backoff");
        } else if cap_after > cap_before {
            self.count("conc_cap growth");
        }
        self.check_conc_cap_bounds();
        match next {
            Next::Relay(receipt) => Some(Stage::Relayed { receipt }),
            Next::Choose { .. } => Some(Stage::Decide),
            Next::Renew { .. }
            | Next::RelayOnClientCredential
            | Next::Cut
            | Next::Done
            | Next::Answer(_) => None,
        }
    }

    fn command(&mut self, rng: &mut Seeded) {
        let Some(cmd) = self.random_command(rng) else {
            return;
        };
        let copy = self.pool.clone();
        let prepared = prepare(&self.pool, &cmd);
        let applied = apply(&mut self.pool, &cmd, self.now);
        match (prepared, applied) {
            (Ok(acknowledged), Ok(changes)) => {
                self.keep_records(&acknowledged);
                self.keep(&changes);
                self.compare_with_store();
            }
            (Err(_), Err(a_err)) => {
                if self.pool != copy {
                    self.fault("commands", format!("refused command {cmd:?} mutated pool"));
                }
                if matches!(a_err, Error::AccountCordoned(_)) {
                    self.count("cordoned pin refused");
                }
            }
            (p, a) => {
                self.fault(
                    "commands",
                    format!("prepare={p:?} disagreed with apply={a:?} for {cmd:?}"),
                );
            }
        }
    }

    fn random_command(&mut self, rng: &mut Seeded) -> Option<Command> {
        let ids: Vec<AccountId> = self.pool.accounts().iter().map(Account::id).collect();
        if ids.is_empty() {
            return None;
        }
        let target = rng.pick(&ids);
        match rng.below(10) {
            0..=2 => Some(self.random_add_rule(rng, target)),
            3 => self.random_remove_rule(rng),
            4 => Some(Command::Cordon {
                account: target,
                at: self.now,
            }),
            5 => Some(Command::Uncordon { account: target }),
            6 => Some(Command::Release { account: target }),
            7 => Some(Command::Switch { account: target }),
            8 => Some(if rng.chance(50) {
                Command::Disable { account: target }
            } else {
                Command::Enable { account: target }
            }),
            _ => Some(self.random_add_account(rng)),
        }
    }

    fn random_add_rule(&mut self, rng: &mut Seeded, target: AccountId) -> Command {
        let rule_id = RuleId::try_from(format!("r-{}", self.next_rule).as_str()).unwrap();
        self.next_rule += 1;
        let sid = session_id(rng.below(6));
        let ends = match rng.below(3) {
            0 => RuleEnd::At(self.now + 30 * MINUTE),
            1 => RuleEnd::At(self.now + 2 * HOUR),
            _ => RuleEnd::Cleared,
        };
        let on_unavailable = if rng.chance(55) {
            Some(OnUnavailable::Fail)
        } else {
            Some(OnUnavailable::Wait)
        };
        Command::AddRule(Rule {
            id: rule_id,
            scope: RuleScope::Session(sid),
            when: When::default(),
            accounts: Some(AccountChoice::Only(vec![target])),
            model: None,
            reserve: None,
            bucket: None,
            color: None,
            on_unavailable,
            ends,
            created_at: self.now,
            last_seen_at: self.now,
            order: self.next_rule,
        })
    }

    fn random_remove_rule(&self, rng: &mut Seeded) -> Option<Command> {
        let rule_ids: Vec<RuleId> = self.store.rules().keys().cloned().collect();
        if rule_ids.is_empty() {
            return None;
        }
        let chosen = rng.pick(&rule_ids);
        Some(Command::RemoveRule {
            id: chosen,
            at: self.now,
            reason: RuleEndReason::Removed,
        })
    }

    fn random_add_account(&mut self, rng: &mut Seeded) -> Command {
        let n = self.next_account;
        self.next_account += 1;
        let (provider, auth) = match rng.below(3) {
            0 => (Provider::Anthropic, AuthKind::OAuth),
            1 => (Provider::Anthropic, AuthKind::ApiKey),
            _ => (Provider::Codex, AuthKind::OAuth),
        };
        let name = AccountName::new(&format!("acct-{n}")).unwrap();
        let settings = random_acct_settings(rng, provider, auth);
        self.config.insert(name.clone(), settings.clone());
        let new =
            NewAccount::new(id(n), provider, name, settings, Plan::default()).with_auth_kind(auth);
        Command::Add(new)
    }

    fn abandon(&mut self, slot: usize) {
        let Some(open) = self.slots[slot].take() else {
            return;
        };
        if let Stage::Out { sent } = open.stage {
            self.dec_go(sent.account());
            release(&mut self.pool, sent);
        }
        self.close_conversation(&open.request);
    }

    fn dec_go(&mut self, account: AccountId) {
        if let Some(count) = self.open_go.get_mut(&account) {
            *count = count.saturating_sub(1);
        }
    }

    fn close_conversation(&mut self, request: &Request) {
        if let Some(key) = &request.conversation {
            close(&mut self.pool, key, self.now);
        }
    }

    fn after_each_step(&mut self) {
        self.check_provider_currents();
        self.check_conc_cap_bounds();
        let mut wrong = Vec::new();
        for account in self.pool.accounts() {
            let expected = self.open_go.get(&account.id()).copied().unwrap_or(0);
            if account.pace().waiting() != expected {
                wrong.push(format!(
                    "account {} waiting {} != open {expected}",
                    account.id(),
                    account.pace().waiting()
                ));
            }
        }
        for detail in wrong {
            self.fault("slots", detail);
        }
    }

    fn check_provider_currents(&mut self) {
        let mut issues = Vec::new();
        for provider in Provider::ALL {
            let current = self.pool.current(provider);
            let named = match current {
                Current::None => None,
                Current::Auto(account_id) | Current::Chosen(account_id) => Some(account_id),
            };
            if let Some(account_id) = named {
                match self.pool.account(account_id) {
                    None => issues.push(format!(
                        "{provider:?} current {account_id} missing from pool"
                    )),
                    Some(acct) if acct.provider() != provider => issues.push(format!(
                        "{provider:?} current {account_id} belongs to {:?}",
                        acct.provider()
                    )),
                    Some(_) => {}
                }
            }
        }
        for detail in issues {
            self.fault("provider isolation", detail);
        }
    }

    fn check_conc_cap_bounds(&mut self) {
        let adaptive = *self.pool.settings().adaptive();
        let mut issues = Vec::new();
        for account in self.pool.accounts() {
            let cap = self.pool.concurrency().cap(account.id());
            if !cap.is_finite() || cap < adaptive.min_conc_cap || cap > adaptive.max_conc_cap {
                issues.push(format!(
                    "account {} conc_cap {cap} outside [{}, {}]",
                    account.id(),
                    adaptive.min_conc_cap,
                    adaptive.max_conc_cap
                ));
            }
        }
        for detail in issues {
            self.fault("conc cap bounds", detail);
        }
    }

    fn drain(&mut self) {
        for slot in 0..SLOTS {
            self.abandon(slot);
        }
        let leaked_slots = self.pool.accounts().iter().any(|a| a.pace().waiting() != 0);
        let leaked_convs = self
            .pool
            .conversations()
            .iter()
            .any(|(_, c)| c.in_flight() != 0);
        if leaked_slots || leaked_convs {
            self.fault(
                "slots",
                "in-flight slots or conversations leaked after drain".to_owned(),
            );
        }
    }

    fn compare_with_store(&mut self) {
        let now = self.now;
        let mut live = self.pool.clone();
        let _ = advance(&mut live, now);
        let config = &self.config;
        let rebuilt = self.store.rebuild_with_rules(
            *self.pool.settings(),
            |name| config.get(name).cloned().unwrap_or_default(),
            known_models(),
            now,
        );
        self.count("store rebuild compared");
        if !self.store.rules().is_empty() {
            self.count("store rebuild with active rules");
        }
        for diff in compare_pools(&live, &rebuilt, now, true) {
            self.fault("rebuild", diff);
        }
    }
}

fn account_provably_free(account: &Account) -> bool {
    let q = account.quota();
    if q.verdict().is_some_and(|v| v.value() == Verdict::Rejected) {
        return false;
    }
    let five_ok = match q.five_hour().reading() {
        Some(seen) => seen.value().value() < 1.0,
        None => q.five_hour_stated() == Some(false),
    };
    let week_ok = match q.weekly().reading() {
        Some(seen) => seen.value().value() < 1.0,
        None => q.weekly_stated() == Some(false),
    };
    five_ok && week_ok
}

fn disallows_cordoned(how: How) -> bool {
    matches!(
        how,
        How::Current
            | How::Moved
            | How::Diverted
            | How::Distributed
            | How::Untagged
            | How::ExtraUsage
            | How::Recheck
            | How::CreditsRecheck
            | How::Rollover
            | How::Reclaimed
    )
}

fn build_head(
    rng: &mut Seeded,
    now: Time,
    request: &Request,
    pool: &Pool,
    account_id: AccountId,
) -> Head {
    let provider = pool
        .account(account_id)
        .map_or(request.provider, Account::provider);
    if provider == Provider::Codex && rng.chance(70) {
        let readings = Readings {
            five_hour: Stated {
                used: Some(random_used(rng, false)),
                resets_at: Some(now + 4 * HOUR),
                rejected: None,
            },
            weekly: Stated {
                used: Some(random_used(rng, false)),
                resets_at: Some(now + 4 * DAY),
                rejected: None,
            },
            ..Readings::default()
        };
        return if rng.chance(25) {
            Head::RateLimited(RateLimit::Bare { message: None })
        } else {
            Head::Answered {
                status: 200,
                readings,
            }
        };
    }
    // Emit frequent 200s and bare 429s so AIMD concurrency backoff and growth
    // are both heavily exercised alongside general Anthropic outcomes.
    match rng.below(10) {
        0..=4 => Head::Answered {
            status: 200,
            readings: random_readings(rng, now, false),
        },
        5 | 6 => Head::RateLimited(RateLimit::Bare {
            message: Some(Text::new("rate limited").unwrap()),
        }),
        7 => Head::RateLimited(RateLimit::Limited {
            readings: Readings {
                five_hour: Stated {
                    used: Some(Used::new(1.0).unwrap()),
                    resets_at: Some(now + HOUR),
                    rejected: Some(true),
                },
                verdict: Some(Verdict::Rejected),
                ..Readings::default()
            },
            retry_after: Some(60),
        }),
        _ => random_head(rng, now, request, false),
    }
}

fn run_seed(seed: u64, traced: bool) -> Found {
    let mut rng = Seeded::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xE703_7ED1_A0B4_28DB);
    let mut seq = Sequence::start(&mut rng, traced);
    for step in 0..STEPS {
        seq.step = step;
        let mut own = Seeded::new(rng.next());
        seq.op(&mut rng, &mut own);
        seq.after_each_step();
    }
    seq.step = STEPS;
    seq.drain();
    seq.compare_with_store();
    Found {
        faults: seq.faults,
        reach: seq.reach,
        trace: seq.trace.unwrap_or_default(),
        pool: seq.pool,
    }
}

fn report() -> &'static Report {
    static REPORT: OnceLock<Report> = OnceLock::new();
    REPORT.get_or_init(|| run_report(SEED_ENV, SEQUENCES, TWICE_EVERY, run_seed))
}

fn holds(property: &str) {
    assert_holds(report(), property, SEED_ENV);
}

#[test]
fn extended_no_input_panics() {
    holds("no panic");
}

#[test]
fn extended_same_inputs_give_same_decision() {
    holds("same inputs");
}

#[test]
fn extended_providers_stay_strictly_isolated() {
    holds("provider isolation");
}

#[test]
fn extended_allowed_models_never_bypassed() {
    holds("allowed models");
}

#[test]
fn extended_spend_cap_blocks_non_free_serves() {
    holds("spend cap");
}

#[test]
fn extended_cordoned_accounts_never_take_new_work() {
    holds("cordon");
}

#[test]
fn extended_concurrency_caps_stay_within_bounds() {
    holds("conc cap bounds");
}

#[test]
fn extended_slots_and_conversations_return_cleanly() {
    holds("slots");
}

#[test]
fn extended_records_including_rules_and_cordon_rebuild_pool() {
    holds("rebuild");
}

#[test]
fn extended_refused_commands_change_nothing() {
    holds("commands");
}

#[test]
fn extended_waits_always_advance() {
    holds("waits");
}

/// Reachability floors ensuring the extended property suite exercises every
/// covered feature rather than passing vacuously.
const FLOORS: [(&str, u64); 15] = [
    ("anthropic serve", 5_000),
    ("codex serve", 3_000),
    ("api_key serve", 500),
    ("pinned serve", 500),
    ("distributed serve", 1_000),
    ("pinned wrong provider", 200),
    ("rule unavailable", 200),
    ("rule saved", 2_000),
    ("rule removed", 500),
    ("account cordoned", 500),
    ("account uncordoned", 200),
    ("cordoned pin refused", 200),
    ("conc_cap backoff", 100),
    ("conc_cap growth", 1_000),
    ("store rebuild with active rules", 2_000),
];

#[test]
fn extended_sequences_reach_all_new_features() {
    assert_floors(report(), SEQUENCES, &FLOORS);
}
