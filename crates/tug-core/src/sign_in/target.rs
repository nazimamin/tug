//! Target account matching and name generation for OAuth sign-in upserts.

use std::collections::HashSet;

use tug_domain::{AccountId, AccountName, Plan, Provider, Text};
use tug_providers::Identity;

/// One account of the pool as a sign-in compares it: its ID, its name, and
/// the identity its credential on file states, when it has one.
#[derive(Debug, Clone, Copy)]
pub(super) struct OnFile<'a> {
    pub(super) id: AccountId,
    pub(super) name: &'a AccountName,
    pub(super) identity: Option<&'a Identity>,
}

/// Finds the existing account in `accounts` that a sign-in with `identity` and
/// `name` should update, or returns `None` to add a new account.
///
/// Matches in priority order over `accounts` in pool order:
///
/// 1. Exact account UUID and matching organization (or matching Codex account ID).
/// 2. Same account identity via [`Identity::same_account`], including an
///    existing account whose credential never recorded an organization.
/// 3. Fallback by matching `name` when neither side's identity contradicts it.
pub(super) fn find(
    accounts: &[OnFile<'_>],
    name: &AccountName,
    identity: &Identity,
) -> Option<AccountId> {
    let first = |pass: &dyn Fn(&OnFile<'_>, &Identity) -> bool| {
        let none = Identity::default();
        accounts
            .iter()
            .find(|account| pass(account, account.identity.unwrap_or(&none)))
            .map(|account| account.id)
    };
    let uuid = identity.account();
    let exact = |_: &OnFile<'_>, on_file: &Identity| {
        if identity.codex_account_id().is_some() {
            return on_file.same_account(identity) == Some(true);
        }
        uuid.is_some() && on_file.account() == uuid && on_file.same_org(identity) == Some(true)
    };
    let same = |_: &OnFile<'_>, on_file: &Identity| on_file.same_account(identity) == Some(true);
    let named = |account: &OnFile<'_>, on_file: &Identity| {
        on_file
            .same_account(identity)
            .unwrap_or(account.name == name)
    };
    first(&exact)
        .or_else(|| first(&same))
        .or_else(|| first(&named))
}

/// Whether an account of `accounts` has the account UUID of `identity` under
/// another organization: the person signs in to a second organization.
pub(super) fn second_organization(accounts: &[OnFile<'_>], identity: &Identity) -> bool {
    identity.account().is_some()
        && accounts.iter().any(|account| {
            account.identity.is_some_and(|on_file| {
                on_file.account() == identity.account()
                    && on_file.same_account(identity) == Some(false)
            })
        })
}

/// Chooses the name for a newly added account of `provider`.
///
/// - Anthropic: uses `given`, else the profile email, else the lowest unused
///   `account-<n>` via [`numbered`].
/// - Codex: uses `given`, else the `id_token` email (disambiguated as
///   `<email> (<plan>)` or `<email> (<n>)` across the pool's global namespace),
///   else the lowest unused `codex-<n>`.
///
/// # Errors
///
/// Returns `tug_domain::Error` only if a generated fallback name is rejected.
pub(super) fn new_name_for_provider<'a>(
    provider: Provider,
    given: Option<&AccountName>,
    email: Option<&Text>,
    plan: &Plan,
    names: impl Iterator<Item = &'a AccountName>,
) -> Result<AccountName, tug_domain::Error> {
    if let Some(name) = given {
        return Ok(name.clone());
    }
    match provider {
        Provider::Anthropic => new_name(None, email, names),
        Provider::Codex => {
            let taken: HashSet<&str> = names.map(AccountName::as_str).collect();
            if let Some(base) = email.and_then(|email| AccountName::new(email.as_str()).ok()) {
                return Ok(disambiguate_codex_name(&base, plan, &taken));
            }
            numbered_prefix("codex-", &taken)
        }
    }
}

/// Disambiguates an unnamed Codex account's base name against `taken` using
/// `<base> (<plan>)`, then `<base> (2)`, `<base> (3)`....
fn disambiguate_codex_name(base: &AccountName, plan: &Plan, taken: &HashSet<&str>) -> AccountName {
    if !taken.contains(base.as_str()) {
        return base.clone();
    }
    if let Some(plan_type) = plan.codex_plan_type().map(Text::as_str)
        && is_safe_plan_label(plan_type)
        && let Ok(candidate) = AccountName::new(&format!("{base} ({plan_type})"))
        && !taken.contains(candidate.as_str())
    {
        return candidate;
    }
    for n in 2_u64.. {
        let formatted = format!("{base} ({n})");
        if let Ok(candidate) = AccountName::new(&formatted) {
            if !taken.contains(candidate.as_str()) {
                return candidate;
            }
        } else {
            return numbered_prefix("codex-", taken).unwrap_or_else(|_| base.clone());
        }
    }
    base.clone()
}

/// Validates plan labels (1 to 32 ASCII word or hyphen characters) before
/// appending them to disambiguated Codex account names.
fn is_safe_plan_label(raw: &str) -> bool {
    (1..=32).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(super) fn new_name<'a>(
    given: Option<&AccountName>,
    email: Option<&Text>,
    names: impl Iterator<Item = &'a AccountName>,
) -> Result<AccountName, tug_domain::Error> {
    if let Some(name) = given {
        return Ok(name.clone());
    }
    if let Some(name) = email.and_then(|email| AccountName::new(email.as_str()).ok()) {
        return Ok(name);
    }
    numbered(names)
}

/// Returns the lowest unused `account-<n>` name starting at 1.
///
/// # Errors
///
/// Returns `tug_domain::Error` only if the generated name fails validation.
pub(super) fn numbered<'a>(
    names: impl Iterator<Item = &'a AccountName>,
) -> Result<AccountName, tug_domain::Error> {
    let taken: HashSet<&str> = names.map(AccountName::as_str).collect();
    numbered_prefix("account-", &taken)
}

fn numbered_prefix(prefix: &str, taken: &HashSet<&str>) -> Result<AccountName, tug_domain::Error> {
    let free = (1_u64..)
        .map(|number| format!("{prefix}{number}"))
        .find(|name| !taken.contains(name.as_str()))
        .unwrap_or_default();
    AccountName::new(&free)
}

/// Formats a disambiguated name `<name> (<organization>)` for a second
/// organization under the same email.
///
/// Uses the organization display name, else the first 8 characters of its UUID,
/// else `org`. Returns `name` unchanged if the combined string would exceed the
/// maximum account name length.
pub(super) fn with_organization(name: &AccountName, identity: &Identity) -> AccountName {
    let uuid = identity
        .org()
        .map(|org| org.as_str().chars().take(8).collect::<String>());
    let label = identity
        .org_name()
        .map(|org_name| org_name.as_str().to_owned())
        .or(uuid)
        .unwrap_or_else(|| "org".to_owned());
    AccountName::new(&format!("{name} ({label})")).unwrap_or_else(|_| name.clone())
}

#[cfg(test)]
mod tests {
    use tug_providers::{AccountUuid, OrgUuid};

    use super::*;

    fn identity(account: Option<&str>, org: Option<&str>, org_name: Option<&str>) -> Identity {
        Identity::new(
            account.map(|raw| AccountUuid::try_from(raw).unwrap()),
            org.map(|raw| OrgUuid::try_from(raw).unwrap()),
            org_name.and_then(Text::new),
        )
    }

    /// An account on file: its name and, when given, its credential's
    /// identity.
    type Row = (&'static str, Option<Identity>);

    /// A case: its line, the accounts on file, the name and identity a
    /// sign-in brings, and the place of the account it finds.
    type Case = (
        &'static str,
        Vec<Row>,
        &'static str,
        Identity,
        Option<usize>,
    );

    fn found(rows: &[Row], name: &str, incoming: &Identity) -> Option<usize> {
        let names: Vec<AccountName> = rows
            .iter()
            .map(|(name, _)| AccountName::new(name).unwrap())
            .collect();
        let accounts: Vec<OnFile<'_>> = rows
            .iter()
            .zip(&names)
            .enumerate()
            .map(|(at, ((_, identity), name))| OnFile {
                id: AccountId::from(u64::try_from(at).unwrap()),
                name,
                identity: identity.as_ref(),
            })
            .collect();
        let name = AccountName::new(name).unwrap();
        find(&accounts, &name, incoming).map(|id| usize::try_from(u64::from(id)).unwrap())
    }

    /// Verifies identity-first and name-fallback matching across single-org,
    /// multi-org, missing-identity, and conflicting-identity account lists.
    #[test]
    fn a_sign_in_matches_existing_account_or_adds_new() {
        let u1_personal = identity(Some("u1"), Some("o-personal"), Some("Personal"));
        let u1_acme = identity(Some("u1"), Some("o-acme"), Some("Acme"));
        let u1_acme_id = identity(Some("u1"), Some("o-acme"), None);
        let u1_personal_id = identity(Some("u1"), Some("o-personal"), None);
        let u1_o1 = identity(Some("u1"), Some("o1"), None);
        let u1_o2 = identity(Some("u1"), Some("o2"), None);
        let u1 = identity(Some("u1"), None, None);
        let u2_o2 = identity(Some("u2"), Some("o2"), None);
        let none = Identity::default();
        let a = "a@example.com";
        let cases: [Case; 12] = [
            (
                "a second organization of one person is a new account",
                vec![(a, Some(u1_personal.clone()))],
                a,
                u1_acme.clone(),
                None,
            ),
            (
                "the same account and organization is found in place",
                vec![
                    ("a@example.com (Personal)", Some(u1_personal_id.clone())),
                    ("a@example.com (Acme)", Some(u1_acme_id.clone())),
                ],
                a,
                u1_acme_id.clone(),
                Some(1),
            ),
            (
                "an account with no organization takes it",
                vec![(a, Some(u1.clone()))],
                a,
                u1_acme_id.clone(),
                Some(0),
            ),
            (
                "the name decides when neither side has a UUID",
                vec![(a, None)],
                a,
                none.clone(),
                Some(0),
            ),
            (
                "another person of the same name is a new account",
                vec![("shared", Some(u1_o1.clone()))],
                "shared",
                u2_o2.clone(),
                None,
            ),
            (
                "a UUID found wins over an earlier namesake",
                vec![(a, None), (a, Some(u1_o1.clone()))],
                a,
                u1_o1.clone(),
                Some(1),
            ),
            (
                "a namesake with nothing against it is taken",
                vec![(a, None)],
                a,
                u1_o1.clone(),
                Some(0),
            ),
            (
                "a UUID found does not cross organizations",
                vec![(a, Some(u1_personal_id)), (a, Some(u1_acme_id.clone()))],
                a,
                u1_acme_id.clone(),
                Some(1),
            ),
            (
                "the organization found wins over an earlier account with none",
                vec![(a, Some(u1.clone())), (a, Some(u1_o2.clone()))],
                a,
                u1_o2.clone(),
                Some(1),
            ),
            (
                "the same by the organization's name",
                vec![
                    (a, Some(u1.clone())),
                    (a, Some(identity(Some("u1"), None, Some("Acme")))),
                ],
                a,
                identity(Some("u1"), None, Some("Acme")),
                Some(1),
            ),
            (
                "with no account of the organization, one with none takes it",
                vec![
                    (a, Some(u1)),
                    (a, Some(identity(Some("u1"), Some("o-other"), None))),
                ],
                a,
                u1_o2.clone(),
                Some(0),
            ),
            (
                "a new account is added",
                vec![(a, Some(u1_o1.clone()))],
                "b@example.com",
                u2_o2.clone(),
                None,
            ),
        ];
        for (case, rows, name, incoming, expected) in cases {
            assert_eq!(found(&rows, name, &incoming), expected, "{case}");
        }
    }
}
