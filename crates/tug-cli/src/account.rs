//! Account selector resolver mapping user input (ID, name, or email plus
//! optional `--org`) to a single [`Account`] before invoking control API routes.

use tug_client::Client;
use tug_domain::AccountName;
use tug_protocol::{Account, Text};

use crate::exit::{Candidate, Error};

/// Resolves `query` among `accounts`, optionally narrowed by `org`.
///
/// 1. An all-digit query matching an account's numeric ID selects that account.
/// 2. Without `org`, exact name matches are tried first. If none match, the
///    query is matched against credential email addresses without ASCII case
///    sensitivity.
/// 3. With `org`, accounts matching by exact name or case-insensitive email
///    are filtered to those whose organization name equals `org` or whose
///    organization UUID starts with `org`.
///
/// List positions are never accepted.
///
/// # Errors
///
/// Returns [`Error::NoAccount`] when no account matches, or
/// [`Error::Ambiguous`] when more than one account matches.
pub(crate) fn resolve<'a>(
    accounts: &'a [Account],
    query: &str,
    org: Option<&str>,
) -> Result<&'a Account, Error> {
    if let Some(account) = by_id(accounts, query) {
        return Ok(account);
    }
    let named = |account: &&Account| account.name.as_str() == query;
    let mailed =
        |account: &&Account| email(account).is_some_and(|email| email.eq_ignore_ascii_case(query));
    let found: Vec<&Account> = match org {
        None => {
            let by_name: Vec<&Account> = accounts.iter().filter(named).collect();
            if by_name.is_empty() {
                accounts.iter().filter(mailed).collect()
            } else {
                by_name
            }
        }
        Some(org) => accounts
            .iter()
            .filter(|account| named(account) || mailed(account))
            .filter(|account| in_organization(account, org))
            .collect(),
    };
    match found.as_slice() {
        [account] => Ok(account),
        [] => Err(Error::NoAccount {
            query: Text::new(query),
            known: accounts
                .iter()
                .map(|account| account.name.clone())
                .collect(),
        }),
        several => Err(Error::Ambiguous {
            query: Text::new(query),
            accounts: several.iter().map(|account| candidate(account)).collect(),
        }),
    }
}

/// The account `query` names, from `GET /v1/accounts`.
///
/// # Errors
///
/// [`Error::Call`] when the list cannot be read, and the errors of
/// [`resolve`].
pub(crate) async fn find(
    client: &Client,
    query: &str,
    org: Option<&str>,
) -> Result<Account, Error> {
    let list = client.accounts().await?;
    resolve(&list.accounts, query, org).cloned()
}

/// `name`, given as an account's new name, checked as the server checks it, so
/// that a name no account may have is wrong usage before anything is sent or
/// read, with the server up and down alike.
///
/// # Errors
///
/// [`Error::InvalidName`] when no account may have the name.
pub(crate) fn new_name(name: &str) -> Result<AccountName, Error> {
    AccountName::new(name).map_err(|_| Error::InvalidName(Text::new(name)))
}

/// The account whose ID `query` is, when it is all digits.
fn by_id<'a>(accounts: &'a [Account], query: &str) -> Option<&'a Account> {
    let digits = !query.is_empty() && query.bytes().all(|byte| byte.is_ascii_digit());
    let id: u64 = query.parse().ok().filter(|_| digits)?;
    accounts.iter().find(|account| account.id == id)
}

/// The email address the account's credential holds.
fn email(account: &Account) -> Option<&str> {
    account.identity.as_ref()?.email.as_ref().map(Text::as_str)
}

fn in_organization(account: &Account, org: &str) -> bool {
    let Some(identity) = &account.identity else {
        return false;
    };
    let named = identity
        .org_name
        .as_ref()
        .is_some_and(|name| name.as_str() == org);
    let uuid = identity
        .org_uuid
        .as_ref()
        .is_some_and(|uuid| uuid.as_str().starts_with(org));
    named || uuid
}

fn candidate(account: &Account) -> Candidate {
    let identity = account.identity.as_ref();
    Candidate {
        name: account.name.clone(),
        organization: identity.and_then(|identity| {
            identity
                .org_name
                .clone()
                .or_else(|| identity.org_uuid.clone())
        }),
        id: account.id,
    }
}

#[cfg(test)]
pub(crate) fn stub_account(id: u64, name: &str, priority: i32) -> Account {
    Account {
        id,
        name: Text::new(name),
        provider: tug_protocol::Provider::Anthropic,
        auth_kind: tug_protocol::AuthKind::OAuth,
        priority,
        disabled: false,
        current: false,
        state: tug_protocol::AccountState::Ok,
        cannot_serve: None,
        quota: tug_protocol::Quota::default(),
        login: None,
        source: None,
        identity: None,
        plan: tug_protocol::Plan::default(),
        switch_threshold: None,
        entitlement: None,
        billing_until: None,
        credential_until: None,
        credential_rejections: 0,
        credits: Vec::new(),
        serves: Vec::new(),
        cordoned_at: None,
        cordon_remaining: 0,
        display_order: None,
        recent_models: Vec::new(),
        model_denials: Vec::new(),
        subscription_lost: None,
        outside_spend: std::collections::BTreeMap::new(),
        forecast: std::collections::BTreeMap::new(),
        ends_at: None,
        max_usage: None,
        max_spend: None,
        allow_extra_usage: false,
        prefer_extra_usage: false,
        on_extra_usage: false,
        fallback_tier: None,
        auto_redeem_reset: true,
        allowed_models: Vec::new(),
        routing: None,
        routing_failed_until: None,
        upstream: None,
        is_local_upstream: false,
        message_threads: false,
        credit: None,
        backend_quota: None,
        import_from: None,
    }
}

#[cfg(test)]
mod tests {
    use tug_protocol::Identity;

    use super::*;

    fn account(id: u64, name: &str, email: Option<&str>, org: (&str, &str)) -> Account {
        Account {
            identity: Some(Identity {
                email: email.map(Text::new),
                org_uuid: Some(Text::new(org.1)),
                org_name: Some(Text::new(org.0)),
                ..Identity::default()
            }),
            ..stub_account(id, name, 0)
        }
    }

    /// One person in two organizations, and a third account.
    fn pool() -> Vec<Account> {
        vec![
            account(
                1_795_858_200_001,
                "a@x.com (Acme)",
                Some("a@x.com"),
                ("Acme", "o-acme"),
            ),
            account(
                1_795_858_200_002,
                "a@x.com (Personal)",
                Some("a@x.com"),
                ("Personal", "o-pers"),
            ),
            account(
                1_795_858_200_003,
                "b@y.com",
                Some("b@y.com"),
                ("BizCo", "o-b"),
            ),
            account(
                1_795_858_200_004,
                "work",
                Some("ada@example.com"),
                ("Acme", "o-acme"),
            ),
            account(1_795_858_200_005, "1795858200004", None, ("Acme", "o-acme")),
        ]
    }

    /// What `resolve` answers, as the ID it found or the error's lines.
    fn answer(query: &str, org: Option<&str>) -> Result<u64, Vec<String>> {
        let accounts = pool();
        resolve(&accounts, query, org)
            .map(|account| account.id)
            .map_err(|error| {
                error
                    .lines()
                    .iter()
                    .map(|line| line.render(false))
                    .collect()
            })
    }

    #[test]
    fn an_account_is_named_by_its_id_its_name_or_its_email_address() {
        let cases = [
            // Rule 1: a numeric ID wins even if another account has that ID as its name.
            ("1795858200004", 1_795_858_200_004),
            // Exact account name match.
            ("a@x.com (Acme)", 1_795_858_200_001),
            // Unambiguous email address needs no `--org`.
            ("b@y.com", 1_795_858_200_003),
            ("ada@example.com", 1_795_858_200_004),
            // Email addresses match case-insensitively (ASCII).
            ("ADA@Example.COM", 1_795_858_200_004),
        ];
        for (query, id) in cases {
            assert_eq!(answer(query, None), Ok(id), "{query}");
        }
        // Unmatched queries list every known account. Account names are
        // case-sensitive, and digits that match no ID are treated as names
        // rather than list positions.
        let known = [
            "Known accounts:",
            "  a@x.com (Acme)",
            "  a@x.com (Personal)",
            "  b@y.com",
            "  work",
            "  1795858200004",
        ];
        for query in ["nobody@z.com", "WORK", "2"] {
            let refused = answer(query, None).unwrap_err();
            assert_eq!(refused[0], format!("tug: no account is named \"{query}\"."));
            assert_eq!(refused[1..], known, "{query}");
        }
    }

    #[test]
    fn an_email_in_two_organizations_is_refused_with_both_until_org_narrows_it() {
        // A bare email address present in multiple organizations is rejected
        // with all matching candidates listed.
        assert_eq!(
            answer("a@x.com", None),
            Err(vec![
                "tug: \"a@x.com\" names 2 accounts. Narrow it with --org <name or UUID>, or use \
                 an ID:"
                    .to_owned(),
                "  a@x.com (Acme)  (org: Acme, ID 1795858200001)".to_owned(),
                "  a@x.com (Personal)  (org: Personal, ID 1795858200002)".to_owned(),
            ])
        );
        let cases = [
            // Organization name, full UUID, or UUID prefix narrows the match.
            ("a@x.com", "Personal", Some(1_795_858_200_002)),
            ("a@x.com", "o-acme", Some(1_795_858_200_001)),
            ("a@x.com", "o-ac", Some(1_795_858_200_001)),
            ("A@X.com", "o-pe", Some(1_795_858_200_002)),
            // A name with `--org` must be in that organization too.
            ("work", "Acme", Some(1_795_858_200_004)),
            ("work", "BizCo", None),
            // The name of an organization is compared exactly.
            ("a@x.com", "acme", None),
        ];
        for (query, org, id) in cases {
            assert_eq!(answer(query, Some(org)).ok(), id, "{query} {org}");
        }
    }
}
