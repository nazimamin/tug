//! Startup recovery for orphaned credentials renewed during an interrupted import.
//!
//! When an import renews an expired external login, the provider retires the
//! old refresh token, making the newly returned pair the only working copy.
//! The import writes that pair to `credentials.json` under its prospective
//! account ID before reading the profile. If the server terminates before the
//! account record is written, startup adopts the orphaned copy into the pool
//! so the login is not lost.

use tug_domain::AccountName;

use super::target;
use crate::login::Credential;

/// Picks an [`AccountName`] for adopting an orphaned renewed-import credential
/// at startup, or returns `None` if it should be ignored.
///
/// Returns `None` when:
///
/// - `copy` does not carry the renewed-import marker (`!copy.awaits_account()`).
/// - An existing account in `accounts` already holds the same access or refresh
///   token (meaning the import finished saving onto that account and only
///   cleanup of the temporary copy was interrupted).
///
/// Otherwise returns the requested import name if free, or the lowest unused
/// `account-<n>` name. `accounts` lists every account already known to the
/// store (plus any earlier adopted accounts) along with its readable
/// credential, if any.
#[must_use]
pub fn adopted_name(
    copy: &Credential,
    accounts: &[(&AccountName, Option<&Credential>)],
) -> Option<AccountName> {
    if !copy.awaits_account() {
        return None;
    }
    let holds_the_tokens = |held: &Credential| {
        held.access() == copy.access()
            || (held.refresh().is_some() && held.refresh() == copy.refresh())
    };
    if accounts
        .iter()
        .any(|(_, held)| held.is_some_and(holds_the_tokens))
    {
        return None;
    }
    let names = || accounts.iter().map(|(name, _)| *name);
    let given = copy
        .import_name()
        .filter(|given| names().all(|name| name != *given));
    match given {
        Some(given) => Some(given.clone()),
        None => target::numbered(names()).ok(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tug_domain::Time;

    use super::*;

    fn stored(access: &str, refresh: &str, body: &serde_json::Value) -> Credential {
        Credential::from_stored(access, Some(refresh), Time::from_millis(0), 1, body).unwrap()
    }

    fn name(text: &str) -> AccountName {
        AccountName::new(text).unwrap()
    }

    /// An import's copy is added under its name when that is free, else
    /// under the first free `account-<n>`. A credential that is no import's
    /// copy, and a copy whose tokens an account holds, are left out.
    #[test]
    fn a_copy_with_no_account_is_added_under_its_name_or_a_free_one() {
        let copy = |given: Option<&str>| {
            stored(
                "access-new",
                "refresh-new",
                &json!({ "source": "import", "renewed_import": { "name": given } }),
            )
        };
        let (work, one, three) = (name("work"), name("account-1"), name("account-3"));
        let other = stored("access-other", "refresh-other", &json!({}));
        let none: [(&AccountName, Option<&Credential>); 0] = [];
        assert_eq!(adopted_name(&copy(Some("work")), &none), Some(work.clone()));
        assert_eq!(adopted_name(&copy(None), &none), Some(one.clone()));
        let taken = [(&work, Some(&other)), (&one, None), (&three, None)];
        assert_eq!(
            adopted_name(&copy(Some("work")), &taken),
            Some(name("account-2"))
        );
        assert_eq!(adopted_name(&copy(Some("a\u{7}b")), &none), Some(one));

        let plain = stored("access-new", "refresh-new", &json!({ "source": "import" }));
        assert_eq!(adopted_name(&plain, &none), None);
        let same_refresh = stored("access-later", "refresh-new", &json!({}));
        let same_access = stored("access-new", "refresh-later", &json!({}));
        for held in [&same_refresh, &same_access] {
            assert_eq!(adopted_name(&copy(None), &[(&work, Some(held))]), None);
        }
    }
}
