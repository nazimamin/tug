//! Comment-preserving TOML edits for `[profiles.*]` and `[[rules]]`, plus
//! propagating `Edit::RenameAccount` across profile and standing-rule account
//! references.

use toml_edit::{Array, ArrayOfTables, InlineTable, Item, Table, TableLike, Value};
use tug_domain::{
    AccountName, Bucket, ModelChoice, ModelPattern, OnUnavailable, ProfileName, Provider,
    ReserveOthers, RuleName,
};

use crate::error::{Error, KeyPath};
use crate::rules::{AccountChoiceConfig, ReservationConfig, StandingRuleConfig, WhenConfig};

use super::Spot;

/// Rewrites every reference to `from` inside `[profiles.*]` (`accounts.only`,
/// `accounts.prefer`, `reserve.account`) and `[[rules]]` (`accounts.only`,
/// `accounts.prefer`) to `to`, keeping comments and formatting intact.
pub(super) fn rename_in_rules_and_profiles(
    root: &mut dyn TableLike,
    from: &AccountName,
    to: &AccountName,
) {
    if from == to {
        return;
    }
    if let Some(profiles) = root.get_mut("profiles").and_then(Item::as_table_like_mut) {
        for (_, item) in profiles.iter_mut() {
            if let Some(profile) = item.as_table_like_mut() {
                rename_in_rule_table(profile, from.as_str(), to.as_str(), true);
            }
        }
    }
    match root.get_mut("rules") {
        Some(Item::ArrayOfTables(list)) => {
            for table in list.iter_mut() {
                rename_in_rule_table(table, from.as_str(), to.as_str(), false);
            }
        }
        Some(Item::Value(Value::Array(list))) => {
            for val in list.iter_mut() {
                if let Value::InlineTable(table) = val {
                    rename_in_rule_table(table, from.as_str(), to.as_str(), false);
                }
            }
        }
        Some(Item::None | Item::Table(_) | Item::Value(_)) | None => {}
    }
}

fn rename_in_rule_table(table: &mut dyn TableLike, from: &str, to: &str, has_reserve: bool) {
    if let Some(accounts) = table.get_mut("accounts").and_then(Item::as_table_like_mut) {
        for key in ["only", "prefer"] {
            if let Some(arr) = accounts.get_mut(key).and_then(Item::as_array_mut) {
                rename_in_string_array(arr, from, to);
            }
        }
    }
    if has_reserve
        && let Some(reserve) = table.get_mut("reserve").and_then(Item::as_table_like_mut)
        && let Some(val) = reserve.get_mut("account").and_then(Item::as_value_mut)
        && val.as_str() == Some(from)
    {
        replace_string(val, to);
    }
}

fn rename_in_string_array(arr: &mut Array, from: &str, to: &str) {
    for val in arr.iter_mut() {
        if val.as_str() == Some(from) {
            replace_string(val, to);
        }
    }
}

fn replace_string(old: &mut Value, next: &str) {
    let mut updated = Value::from(next);
    *updated.decor_mut() = old.decor().clone();
    *old = updated;
}

/// Inserts or replaces `reserve` inside `[profiles.<profile>]`, creating
/// `[profiles.<profile>]` when absent.
pub(super) fn upsert_profile_reservation(
    root: Spot<'_>,
    profile: &ProfileName,
    reservation: &ReservationConfig,
) -> Result<(), Error> {
    let profiles = root.child("profiles", &KeyPath::of("profiles", None))?;
    let key_path = KeyPath::of("profiles.*", Some(profile.as_str()));
    let mut prof = profiles.child(profile.as_str(), &key_path)?;
    prof.put("reserve", reservation_value(reservation));
    Ok(())
}

/// Removes `reserve` from `[profiles.<profile>]` when `models` is empty or
/// matches the reservation's models. Drops the profile table if it becomes
/// empty.
pub(super) fn remove_profile_reservation(
    root: &mut dyn TableLike,
    profile: &ProfileName,
    models: &[ModelPattern],
) {
    let Some(profiles) = root.get_mut("profiles").and_then(Item::as_table_like_mut) else {
        return;
    };
    let should_remove_profile = {
        let Some(prof) = profiles
            .get_mut(profile.as_str())
            .and_then(Item::as_table_like_mut)
        else {
            return;
        };
        if !models.is_empty() && !reservation_matches_filter(prof, models) {
            return;
        }
        prof.remove("reserve");
        prof.is_empty()
    };
    if should_remove_profile {
        profiles.remove(profile.as_str());
    }
}

fn reservation_matches_filter(prof: &dyn TableLike, filter: &[ModelPattern]) -> bool {
    let Some(res) = prof.get("reserve").and_then(Item::as_table_like) else {
        return false;
    };
    let res_models = res.get("models").and_then(Item::as_array);
    let fallback_models = prof
        .get("when")
        .and_then(Item::as_table_like)
        .and_then(|w| w.get("models"))
        .and_then(Item::as_array);
    let source = match res_models {
        Some(arr) if !arr.is_empty() => Some(arr),
        _ => fallback_models,
    };
    let patterns: Vec<ModelPattern> = source
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| ModelPattern::new(s).ok())
                .collect()
        })
        .unwrap_or_default();
    if patterns.is_empty() {
        return false;
    }
    filter.iter().all(|f| {
        patterns
            .iter()
            .any(|p| p.as_str().eq_ignore_ascii_case(f.as_str()))
    }) && patterns.iter().all(|p| {
        filter
            .iter()
            .any(|f| p.as_str().eq_ignore_ascii_case(f.as_str()))
    })
}

fn rule_entry_matches_name(table: &dyn TableLike, index: usize, target: &RuleName) -> bool {
    if let Some(raw) = table.get("name").and_then(Item::as_str) {
        return RuleName::new(raw).is_ok_and(|parsed| parsed == *target);
    }
    format!("route-{}", index + 1) == target.as_str()
}

/// Inserts or replaces a `[[rules]]` standing rule entry matching `rule.name`.
pub(super) fn upsert_standing_rule(root: &mut dyn TableLike, rule: &StandingRuleConfig) {
    match root.get_mut("rules") {
        Some(Item::ArrayOfTables(array)) => {
            let mut built = standing_rule_table(rule);
            for (index, existing) in array.iter_mut().enumerate() {
                if rule_entry_matches_name(existing, index, &rule.name) {
                    *built.decor_mut() = existing.decor().clone();
                    *existing = built;
                    return;
                }
            }
            array.push(built);
            return;
        }
        Some(Item::Value(Value::Array(array))) => {
            let built = standing_rule_inline_table(rule);
            for (index, val) in array.iter_mut().enumerate() {
                if let Value::InlineTable(existing) = val
                    && rule_entry_matches_name(existing, index, &rule.name)
                {
                    let mut next = Value::InlineTable(built);
                    *next.decor_mut() = val.decor().clone();
                    *val = next;
                    return;
                }
            }
            array.push(Value::InlineTable(built));
            return;
        }
        Some(Item::None | Item::Table(_) | Item::Value(_)) | None => {}
    }
    let mut array = ArrayOfTables::new();
    array.push(standing_rule_table(rule));
    root.insert("rules", Item::ArrayOfTables(array));
}

/// Removes a `[[rules]]` standing rule entry by name, or does nothing when absent.
pub(super) fn remove_standing_rule(root: &mut dyn TableLike, name: &RuleName) {
    let remove_whole = match root.get_mut("rules") {
        Some(Item::ArrayOfTables(array)) => {
            let mut index = 0usize;
            array.retain(|t| {
                let keep = !rule_entry_matches_name(t, index, name);
                index += 1;
                keep
            });
            array.is_empty()
        }
        Some(Item::Value(Value::Array(array))) => {
            let mut index = 0usize;
            array.retain(|v| {
                let keep = v
                    .as_inline_table()
                    .is_none_or(|t| !rule_entry_matches_name(t, index, name));
                index += 1;
                keep
            });
            array.is_empty()
        }
        Some(Item::None | Item::Table(_) | Item::Value(_)) | None => return,
    };
    if remove_whole {
        root.remove("rules");
    }
}

fn populate_standing_rule(t: &mut dyn TableLike, rule: &StandingRuleConfig) {
    t.insert("name", Item::Value(Value::from(rule.name.as_str())));
    if let Some(when_val) = when_value(&rule.when) {
        t.insert("when", Item::Value(when_val));
    }
    if let Some(accounts) = &rule.accounts {
        t.insert("accounts", Item::Value(account_choice_value(accounts)));
    }
    if let Some(model) = &rule.model {
        t.insert("model", Item::Value(model_choice_value(model)));
    }
    if let Some(bucket) = rule.bucket {
        t.insert("bucket", Item::Value(Value::from(bucket_word(bucket))));
    }
    if let Some(on_unavail) = rule.on_unavailable {
        t.insert(
            "on_unavailable",
            Item::Value(Value::from(on_unavailable_word(on_unavail))),
        );
    }
    if let Some(color) = rule.color {
        t.insert("color", Item::Value(Value::from(color.as_str())));
    }
}

fn standing_rule_inline_table(rule: &StandingRuleConfig) -> InlineTable {
    let mut t = InlineTable::new();
    populate_standing_rule(&mut t, rule);
    t.fmt();
    t
}

fn reservation_value(res: &ReservationConfig) -> Value {
    let mut tbl = InlineTable::new();
    tbl.insert("account", Value::from(res.account.as_str()));
    if !res.models.is_empty() {
        tbl.insert("models", patterns_array(&res.models));
    }
    if res.others != ReserveOthers::Never {
        tbl.insert("others", Value::from("overflow"));
    }
    if res.permanent {
        tbl.insert("permanent", Value::from(true));
    }
    tbl.fmt();
    Value::InlineTable(tbl)
}

fn standing_rule_table(rule: &StandingRuleConfig) -> Table {
    let mut t = Table::new();
    populate_standing_rule(&mut t, rule);
    t
}

fn when_value(when: &WhenConfig) -> Option<Value> {
    if when.provider.is_none() && when.models.is_empty() {
        return None;
    }
    let mut tbl = InlineTable::new();
    if let Some(provider) = when.provider {
        let word = match provider {
            Provider::Anthropic => "anthropic",
            Provider::Codex => "codex",
        };
        tbl.insert("provider", Value::from(word));
    }
    if !when.models.is_empty() {
        tbl.insert("models", patterns_array(&when.models));
    }
    tbl.fmt();
    Some(Value::InlineTable(tbl))
}

fn account_choice_value(choice: &AccountChoiceConfig) -> Value {
    let mut tbl = InlineTable::new();
    let (key, list) = match choice {
        AccountChoiceConfig::Prefer(list) => ("prefer", list),
        AccountChoiceConfig::Only(list) => ("only", list),
    };
    let mut arr = Array::new();
    for name in list {
        arr.push(name.as_str());
    }
    tbl.insert(key, Value::Array(arr));
    tbl.fmt();
    Value::InlineTable(tbl)
}

fn model_choice_value(choice: &ModelChoice) -> Value {
    let mut tbl = InlineTable::new();
    let (key, list) = match choice {
        ModelChoice::Only(list) => ("only", list),
        ModelChoice::Never(list) => ("never", list),
    };
    tbl.insert(key, patterns_array(list));
    tbl.fmt();
    Value::InlineTable(tbl)
}

fn patterns_array(list: &[ModelPattern]) -> Value {
    let mut arr = Array::new();
    for pat in list {
        arr.push(pat.as_str());
    }
    Value::Array(arr)
}

fn bucket_word(bucket: Bucket) -> &'static str {
    match bucket {
        Bucket::Fable => "unified7d_fable",
        Bucket::Sonnet => "unified7d_sonnet",
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => "unified7d",
    }
}

fn on_unavailable_word(policy: OnUnavailable) -> &'static str {
    match policy {
        OnUnavailable::Fail => "fail",
        OnUnavailable::Pool => "pool",
        OnUnavailable::Wait => "wait",
    }
}

#[cfg(test)]
mod tests {
    use tug_domain::{
        AccountName, Bucket, ModelPattern, ProfileName, Provider, ReserveOthers, RuleName,
    };

    use crate::{
        AccountChoiceConfig, Config, Edit, ReservationConfig, RouteColor, StandingRuleConfig,
        WhenConfig,
    };

    #[test]
    fn rename_account_propagates_through_profiles_and_standing_rules_keeping_comments() {
        let before = "\
# Keep this comment
[profiles.main]
accounts = { prefer = [\"old\", \"alt\"] } # keep inline
reserve = { account = \"old\", models = [\"*fable*\"], permanent = true }

[[rules]]
name = \"fable-route\"
when = { models = [\"*fable*\"] }
accounts = { only = [\"old\", \"alt\"] }
";
        let edit = Edit::RenameAccount {
            from: AccountName::new("old").unwrap(),
            to: AccountName::new("new-work").unwrap(),
        };
        let after = edit.apply(before).unwrap();
        assert!(after.contains("# Keep this comment"));
        assert!(after.contains("# keep inline"));
        let cfg: Config = after.parse().unwrap();
        let main = cfg.profile(&ProfileName::new("main").unwrap()).unwrap();
        assert_eq!(main.reserve.as_ref().unwrap().account.as_str(), "new-work");
        assert_eq!(
            main.accounts.as_ref().unwrap().accounts()[0].as_str(),
            "new-work"
        );
        assert_eq!(
            cfg.rules()[0].accounts.as_ref().unwrap().accounts()[0].as_str(),
            "new-work"
        );
    }

    #[test]
    fn upsert_and_remove_profile_reservation_and_standing_rule_keep_comments() {
        let before = "# Top comment\n[pool]\nswitch_threshold = 0.95\n";
        let profile = ProfileName::new("work-fable").unwrap();
        let res = ReservationConfig {
            account: AccountName::new("work").unwrap(),
            models: vec![ModelPattern::new("*fable*").unwrap()],
            others: ReserveOthers::Overflow,
            permanent: true,
        };
        let with_prof = Edit::UpsertProfileReservation {
            profile: profile.clone(),
            reservation: res,
        }
        .apply(before)
        .unwrap();
        assert!(with_prof.contains("# Top comment"));
        let parsed: Config = with_prof.parse().unwrap();
        assert!(
            parsed
                .profile(&profile)
                .unwrap()
                .reserve
                .as_ref()
                .unwrap()
                .permanent
        );

        let rule = StandingRuleConfig {
            name: RuleName::new("fable-route").unwrap(),
            when: WhenConfig {
                provider: Some(Provider::Anthropic),
                models: vec![ModelPattern::new("*fable*").unwrap()],
            },
            accounts: Some(AccountChoiceConfig::Only(vec![
                AccountName::new("work").unwrap(),
            ])),
            model: None,
            bucket: Some(Bucket::Fable),
            on_unavailable: None,
            color: Some(RouteColor::Blue),
        };
        let with_rule = Edit::UpsertStandingRule(rule).apply(&with_prof).unwrap();
        let parsed2: Config = with_rule.parse().unwrap();
        assert_eq!(parsed2.rules().len(), 1);
        assert_eq!(parsed2.rules()[0].bucket, Some(Bucket::Fable));

        // Remove profile reservation and standing rule cleanly.
        let without_prof = Edit::RemoveProfileReservation {
            profile: profile.clone(),
            models: vec![ModelPattern::new("*fable*").unwrap()],
        }
        .apply(&with_rule)
        .unwrap();
        assert!(
            without_prof
                .parse::<Config>()
                .unwrap()
                .profile(&profile)
                .is_none()
        );

        let without_rule = Edit::RemoveStandingRule(RuleName::new("fable-route").unwrap())
            .apply(&without_prof)
            .unwrap();
        assert!(without_rule.contains("# Top comment"));
        assert!(without_rule.parse::<Config>().unwrap().rules().is_empty());
    }

    #[test]
    fn inline_rules_array_unnamed_rules_and_when_model_inheritance() {
        // Inline `rules = [...]` preserves sibling rules and supports synthesized "route-1".
        let inline = "\
rules = [
  { accounts = { only = [\"work\"] } },
  { name = \"keep\", accounts = { only = [\"alt\"] } },
]
";
        let removed_first = Edit::RemoveStandingRule(RuleName::new("route-1").unwrap())
            .apply(inline)
            .unwrap();
        let cfg: Config = removed_first.parse().unwrap();
        assert_eq!(cfg.rules().len(), 1);
        assert_eq!(cfg.rules()[0].name.as_str(), "keep");

        // Profile reservation without explicit reserve.models inherits when.models symmetrically.
        let prof_doc = "\
[profiles.fable]
when = { models = [\"*fable*\"] }
reserve = { account = \"work\", others = \"never\" }
";
        let unchanged = Edit::RemoveProfileReservation {
            profile: ProfileName::new("fable").unwrap(),
            models: vec![ModelPattern::new("*opus*").unwrap()],
        }
        .apply(prof_doc)
        .unwrap();
        assert!(
            unchanged
                .parse::<Config>()
                .unwrap()
                .profile(&ProfileName::new("fable").unwrap())
                .unwrap()
                .reserve
                .is_some()
        );
        let cleared = Edit::RemoveProfileReservation {
            profile: ProfileName::new("fable").unwrap(),
            models: vec![ModelPattern::new("*FABLE*").unwrap()],
        }
        .apply(prof_doc)
        .unwrap();
        assert!(
            cleared
                .parse::<Config>()
                .unwrap()
                .profile(&ProfileName::new("fable").unwrap())
                .unwrap()
                .reserve
                .is_none()
        );

        // Renaming an account to its own name is a clean no-op.
        let before = "[accounts.work]\npriority = 1\n";
        let same = Edit::RenameAccount {
            from: AccountName::new("work").unwrap(),
            to: AccountName::new("work").unwrap(),
        }
        .apply(before)
        .unwrap();
        assert_eq!(same, before);
    }
}
