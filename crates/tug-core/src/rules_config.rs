//! Translates configuration rules (`[profiles.*]`, `[[rules]]`, and deprecated
//! `[accounts.*] models = [...]`) into domain [`ConfigRules`] bound to the
//! pool's current account IDs.

use tug_config::{AccountChoiceConfig, Config, ProfileConfig, ProfileUntil, StandingRuleConfig};
use tug_domain::{
    Account, AccountChoice, AccountId, AccountName, ConfigRules, ModelPattern, Reservation, Rule,
    RuleEnd, RuleId, RuleName, RuleScope, Time, When,
};

/// Translates `config` into [`ConfigRules`] resolved against `accounts`.
/// Unknown account names are skipped and logged by count without naming the
/// account (an account name may be an email address).
pub(crate) fn from_config(config: &Config, accounts: &[Account], now: Time) -> ConfigRules {
    let mut standing = Vec::new();
    for (idx, cfg) in config.rules().iter().enumerate() {
        if let Some(rule) = translate_standing(cfg, idx, accounts, now) {
            standing.push(rule);
        }
    }
    append_deprecated_account_models(config, accounts, now, &mut standing);
    let mut profiles = Vec::new();
    for (idx, cfg) in config.profiles().iter().enumerate() {
        if let Some(rule) = translate_profile(cfg, idx, accounts, now) {
            profiles.push(rule);
        }
    }
    ConfigRules { standing, profiles }
}

/// Logs one warning when any `[accounts.<name>]` table sets the deprecated
/// `models` key. Never prints account names to the log (an account name may be
/// an email address).
pub(crate) fn log_deprecations(config: &Config) {
    let count = config
        .accounts()
        .iter()
        .filter(|a| !a.models().is_empty())
        .count();
    if count > 0 {
        tracing::warn!(
            accounts = count,
            "deprecated `accounts.<name>.models` is configured; migrate to `[[rules]]` with `when.models` and `accounts.only`"
        );
    }
}

fn translate_standing(
    cfg: &StandingRuleConfig,
    idx: usize,
    accounts: &[Account],
    now: Time,
) -> Option<Rule> {
    let id = stable_id("standing", idx + 1)?;
    let (choice, missing) = resolve_choice(cfg.accounts.as_ref(), accounts);
    if missing > 0 {
        tracing::warn!(
            rule = %id,
            missing,
            "a standing rule references account names not in the pool"
        );
    }
    Some(Rule {
        id,
        scope: RuleScope::Standing(cfg.name.clone()),
        when: When {
            provider: cfg.when.provider,
            models: cfg.when.models.clone(),
        },
        accounts: choice,
        model: cfg.model.clone(),
        reserve: None,
        bucket: cfg.bucket,
        on_unavailable: cfg.on_unavailable,
        color: cfg.color.map(tug_config::RouteColor::to_domain),
        ends: RuleEnd::Cleared,
        created_at: now,
        last_seen_at: now,
        order: 0,
    })
}

fn translate_profile(
    cfg: &ProfileConfig,
    idx: usize,
    accounts: &[Account],
    now: Time,
) -> Option<Rule> {
    let id = profile_rule_id(&cfg.name, idx + 1)?;
    let (choice, missing) = resolve_choice(cfg.accounts.as_ref(), accounts);
    if missing > 0 {
        tracing::warn!(
            profile = %cfg.name,
            missing,
            "a profile references account names not in the pool"
        );
    }
    let reserve = cfg.reserve.as_ref().and_then(|res| {
        let Some(account) = lookup_account(accounts, &res.account) else {
            tracing::warn!(
                profile = %cfg.name,
                "a profile reservation references an account not in the pool and is inactive"
            );
            return None;
        };
        Some(Reservation {
            account,
            models: res.models.clone(),
            others: res.others,
            permanent: res.permanent,
        })
    });
    let ends = if let Some(dur) = cfg.duration {
        RuleEnd::At(now + dur)
    } else {
        match cfg.until.unwrap_or(ProfileUntil::Exit) {
            ProfileUntil::Exit => RuleEnd::SessionEnd,
            ProfileUntil::Cleared => RuleEnd::Cleared,
        }
    };
    Some(Rule {
        id,
        scope: RuleScope::Profile(cfg.name.clone()),
        when: When {
            provider: cfg.when.provider,
            models: cfg.when.models.clone(),
        },
        accounts: choice,
        model: cfg.model.clone(),
        reserve,
        bucket: None,
        on_unavailable: cfg.on_unavailable,
        color: None,
        ends,
        created_at: now,
        last_seen_at: now,
        order: 0,
    })
}

/// Synthesizes standing rules from deprecated `[accounts.<name>] models =
/// [...]` entries, placed after explicit `[[rules]]` so explicit routes always
/// win.
fn append_deprecated_account_models(
    config: &Config,
    accounts: &[Account],
    now: Time,
    standing: &mut Vec<Rule>,
) {
    let mut grouped: Vec<(ModelPattern, Vec<AccountId>)> = Vec::new();
    for cfg in config.accounts() {
        if cfg.models().is_empty() {
            continue;
        }
        let Some(account_id) = lookup_account(accounts, cfg.name()) else {
            continue;
        };
        for pattern in cfg.models() {
            add_deprecated_pattern(&mut grouped, pattern, account_id);
        }
    }
    for (idx, (pattern, owners)) in grouped.into_iter().enumerate() {
        let Some(id) = stable_id("deprecated", idx + 1) else {
            continue;
        };
        let Ok(name) = RuleName::new(&format!("deprecated-models-{}", idx + 1)) else {
            continue;
        };
        standing.push(Rule {
            id,
            scope: RuleScope::Standing(name),
            when: When {
                provider: None,
                models: vec![pattern],
            },
            accounts: Some(AccountChoice::Only(owners)),
            model: None,
            reserve: None,
            bucket: None,
            on_unavailable: None,
            color: None,
            ends: RuleEnd::Cleared,
            created_at: now,
            last_seen_at: now,
            order: 0,
        });
    }
}

fn add_deprecated_pattern(
    grouped: &mut Vec<(ModelPattern, Vec<AccountId>)>,
    pattern: &ModelPattern,
    account_id: AccountId,
) {
    if let Some((_, owners)) = grouped
        .iter_mut()
        .find(|(existing, _)| existing.as_str().eq_ignore_ascii_case(pattern.as_str()))
    {
        if !owners.contains(&account_id) {
            owners.push(account_id);
        }
    } else {
        grouped.push((pattern.clone(), vec![account_id]));
    }
}

fn resolve_choice(
    choice: Option<&AccountChoiceConfig>,
    accounts: &[Account],
) -> (Option<AccountChoice>, usize) {
    let Some(choice) = choice else {
        return (None, 0);
    };
    let (ids, missing) = resolve_names(choice.accounts(), accounts);
    let resolved = match choice {
        AccountChoiceConfig::Only(_) => Some(AccountChoice::Only(ids)),
        AccountChoiceConfig::Prefer(_) if ids.is_empty() => None,
        AccountChoiceConfig::Prefer(_) => Some(AccountChoice::Prefer(ids)),
    };
    (resolved, missing)
}

fn resolve_names(names: &[AccountName], accounts: &[Account]) -> (Vec<AccountId>, usize) {
    let mut ids = Vec::with_capacity(names.len());
    let mut missing = 0;
    for name in names {
        if let Some(id) = lookup_account(accounts, name) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        } else {
            missing += 1;
        }
    }
    (ids, missing)
}

fn lookup_account(accounts: &[Account], name: &AccountName) -> Option<AccountId> {
    accounts.iter().find(|a| a.name() == name).map(Account::id)
}

fn stable_id(prefix: &str, ordinal: usize) -> Option<RuleId> {
    RuleId::try_from(format!("{prefix}:{ordinal}").as_str()).ok()
}

fn profile_rule_id(name: &tug_domain::ProfileName, ordinal: usize) -> Option<RuleId> {
    let candidate = format!("profile:{name}");
    RuleId::try_from(candidate.as_str())
        .ok()
        .or_else(|| stable_id("profile", ordinal))
}
