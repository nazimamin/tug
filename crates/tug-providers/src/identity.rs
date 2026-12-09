//! Who an account is to Anthropic, and how two sign-ins are told to be the
//! same account.
//!
//! An account is a person's account UUID within one organization: one email can
//! hold a Pro seat in a company's organization and a Max plan in a personal
//! one, each with its own token and quota.

use std::fmt;

use tug_domain::Text;

use crate::error::Error;

/// The longest ID taken from a profile.
const ID_MAX: usize = 128;

/// The lengths of the hyphen-separated groups of a UUID.
const UUID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

/// Whether `text` is a UUID in shape: groups of eight, four, four, four and
/// twelve hexadecimal digits, in either case, with a hyphen between each.
pub(crate) fn is_uuid(text: &[u8]) -> bool {
    let mut groups = text.split(|&b| b == b'-');
    UUID_GROUPS.iter().all(|&length| {
        groups
            .next()
            .is_some_and(|group| group.len() == length && group.iter().all(u8::is_ascii_hexdigit))
    }) && groups.next().is_none()
}

/// A person's Anthropic account UUID, as the profile's `account.uuid` gives
/// it. Claude Code also writes it into a request's `metadata.user_id`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountUuid(Box<str>);

/// An organization's UUID, as the profile's `organization.uuid` gives it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OrgUuid(Box<str>);

/// Checks the shape both IDs share: 1 to 128 letters, digits, dots,
/// underscores or hyphens. A UUID fits, and so does nothing that could
/// break a log line or a request body.
fn checked(raw: &str) -> Result<Box<str>, Error> {
    let shaped = raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !shaped || raw.is_empty() || raw.len() > ID_MAX {
        return Err(Error::InvalidId);
    }
    Ok(raw.into())
}

impl AccountUuid {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for AccountUuid {
    type Error = Error;

    /// # Errors
    ///
    /// [`Error::InvalidId`] when `raw` is not 1 to 128 letters, digits, dots,
    /// underscores or hyphens.
    fn try_from(raw: &str) -> Result<AccountUuid, Error> {
        checked(raw).map(AccountUuid)
    }
}

impl fmt::Display for AccountUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl OrgUuid {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for OrgUuid {
    type Error = Error;

    /// # Errors
    ///
    /// [`Error::InvalidId`] when `raw` is not 1 to 128 letters, digits, dots,
    /// underscores or hyphens.
    fn try_from(raw: &str) -> Result<OrgUuid, Error> {
        checked(raw).map(OrgUuid)
    }
}

impl fmt::Display for OrgUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validates an Anthropic workspace ID (such as `wrkspc_...`): 1 to 128 ASCII
/// letters, digits, dots, underscores, or hyphens.
#[must_use]
pub fn parse_workspace_id(raw: &str) -> Option<Text> {
    checked(raw).ok().and_then(|s| Text::new(&s))
}

/// Provider-level identity fields for an account.
///
/// Any field may be absent for accounts stored before organization metadata
/// existed or signed in when the profile endpoint could not be read.
/// Anthropic accounts carry `account`, `org`, `org_name`, and `workspace_id`
/// (captured from API responses). Codex accounts carry `codex_account_id`
/// (`chatgpt_account_id`, sent in `ChatGPT-Account-Id`) and `codex_user_id`
/// (`chatgpt_user_id` or `user_id`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Identity {
    account: Option<AccountUuid>,
    org: Option<OrgUuid>,
    org_name: Option<Text>,
    workspace_id: Option<Text>,
    codex_account_id: Option<AccountUuid>,
    codex_user_id: Option<AccountUuid>,
}

impl Identity {
    /// An Anthropic account identity with these fields.
    #[must_use]
    pub fn new(
        account: Option<AccountUuid>,
        org: Option<OrgUuid>,
        org_name: Option<Text>,
    ) -> Identity {
        Identity {
            account,
            org,
            org_name,
            workspace_id: None,
            codex_account_id: None,
            codex_user_id: None,
        }
    }

    /// A Codex account identity from its ChatGPT account ID and user ID.
    #[must_use]
    pub fn codex(account_id: Option<AccountUuid>, user_id: Option<AccountUuid>) -> Identity {
        Identity {
            account: None,
            org: None,
            org_name: None,
            workspace_id: None,
            codex_account_id: account_id,
            codex_user_id: user_id,
        }
    }

    /// Attaches an Anthropic workspace ID (for example `wrkspc_...`).
    #[must_use]
    pub fn with_workspace_id(mut self, workspace_id: Option<Text>) -> Identity {
        self.workspace_id = workspace_id;
        self
    }

    /// Merges organization and workspace IDs observed on an Anthropic API
    /// response. Returns `true` when either field changed.
    pub fn merge_response_identity(
        &mut self,
        org: Option<OrgUuid>,
        workspace_id: Option<Text>,
    ) -> bool {
        let mut changed = false;
        if let Some(org) = org
            && self.org.as_ref() != Some(&org)
        {
            self.org = Some(org);
            changed = true;
        }
        if let Some(ws) = workspace_id
            && self.workspace_id.as_ref() != Some(&ws)
        {
            self.workspace_id = Some(ws);
            changed = true;
        }
        changed
    }

    /// The person's Anthropic account UUID.
    #[must_use]
    pub fn account(&self) -> Option<&AccountUuid> {
        self.account.as_ref()
    }

    /// The Anthropic organization's UUID.
    #[must_use]
    pub fn org(&self) -> Option<&OrgUuid> {
        self.org.as_ref()
    }

    /// The Anthropic organization's name.
    #[must_use]
    pub fn org_name(&self) -> Option<&Text> {
        self.org_name.as_ref()
    }

    /// The Anthropic workspace ID observed on direct API responses (for
    /// example `wrkspc_...`).
    #[must_use]
    pub fn workspace_id(&self) -> Option<&Text> {
        self.workspace_id.as_ref()
    }

    /// The ChatGPT account ID (`chatgpt_account_id`), presented in the
    /// `ChatGPT-Account-Id` header on pooled Codex requests.
    #[must_use]
    pub fn codex_account_id(&self) -> Option<&AccountUuid> {
        self.codex_account_id.as_ref()
    }

    /// The ChatGPT user ID (`chatgpt_user_id || user_id`) distinguishing
    /// separate members within one ChatGPT workspace.
    #[must_use]
    pub fn codex_user_id(&self) -> Option<&AccountUuid> {
        self.codex_user_id.as_ref()
    }

    /// Whether the two name one organization, or `None` when they have no field
    /// in common to compare. The UUIDs decide when both have one, else the
    /// names when both have one: a UUID against a name is no evidence either
    /// way.
    #[must_use]
    pub fn same_org(&self, other: &Identity) -> Option<bool> {
        match (&self.org, &other.org, &self.org_name, &other.org_name) {
            (Some(a), Some(b), _, _) => Some(a == b),
            (_, _, Some(a), Some(b)) => Some(a == b),
            (_, _, _, _) => None,
        }
    }

    /// Returns whether `self` and `other` represent the same account, or `None`
    /// when neither provider's identifying IDs are present on both sides.
    ///
    /// For Codex, both sides must share `codex_account_id` and not disagree on
    /// `codex_user_id`. For Anthropic, both account UUIDs must match and their
    /// organizations must not conflict (`same_org(other) != Some(false)`).
    #[must_use]
    pub fn same_account(&self, other: &Identity) -> Option<bool> {
        if let (Some(a), Some(b)) = (&self.codex_account_id, &other.codex_account_id) {
            let user_differs = match (&self.codex_user_id, &other.codex_user_id) {
                (Some(u1), Some(u2)) => u1 != u2,
                _ => false,
            };
            return Some(a == b && !user_differs);
        }
        let (a, b) = (self.account.as_ref()?, other.account.as_ref()?);
        Some(a == b && self.same_org(other) != Some(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(account: Option<&str>, org: Option<&str>, org_name: Option<&str>) -> Identity {
        Identity::new(
            account.map(|raw| AccountUuid::try_from(raw).unwrap()),
            org.map(|raw| OrgUuid::try_from(raw).unwrap()),
            org_name.and_then(Text::new),
        )
    }

    #[test]
    fn two_sign_ins_match_as_one_account() {
        // Account matching cases.
        let p1o1 = id(Some("p1"), Some("o1"), None);
        assert_eq!(
            p1o1.same_account(&id(Some("p1"), Some("o1"), None)),
            Some(true)
        );
        assert_eq!(
            p1o1.same_account(&id(Some("p1"), Some("o2"), None)),
            Some(false)
        );
        assert_eq!(
            p1o1.same_account(&id(Some("p2"), Some("o1"), None)),
            Some(false)
        );
        // A legacy entry with no organization matches a fresh sign-in.
        assert_eq!(id(Some("p1"), None, None).same_account(&p1o1), Some(true));
        // The organization's name decides when a UUID is missing.
        let acme = id(Some("p1"), None, Some("Acme"));
        assert_eq!(
            acme.same_account(&id(Some("p1"), None, Some("Personal"))),
            Some(false)
        );
        assert_eq!(
            acme.same_account(&id(Some("p1"), None, Some("Acme"))),
            Some(true)
        );
        // With no account UUID only the names can tell.
        assert_eq!(id(None, Some("o1"), None).same_account(&p1o1), None);
    }

    #[test]
    fn organizations_compare_field_by_field() {
        // SameOrg: a UUID against a name is no evidence.
        assert_eq!(
            id(None, Some("o1"), None).same_org(&id(None, None, Some("Acme"))),
            None
        );
        assert_eq!(
            id(None, Some("o1"), Some("A")).same_org(&id(None, Some("o1"), Some("B"))),
            Some(true)
        );
        assert_eq!(
            id(None, None, Some("A")).same_org(&id(None, Some("o2"), Some("A"))),
            Some(true)
        );
    }

    #[test]
    fn a_uuid_is_told_by_its_shape() {
        for good in [
            "4c39e915-eb47-450d-9bf4-4cbbcd049a08",
            "4C39E915-EB47-450D-9BF4-4CBBCD049A08",
        ] {
            assert!(is_uuid(good.as_bytes()), "{good}");
        }
        for bad in [
            "",
            "4c39e915-eb47-450d-9bf4-4cbbcd049a0",
            "4c39e915-eb47-450d-9bf4-4cbbcd049a088",
            "4c39e915eb47-450d-9bf4-4cbbcd049a08x",
            "4c39e915-eb47-450d-9bf4-4cbbcd049a0g",
            "4c39e915-eb47-450d-9bf4-4cbbcd049a08-",
            r#""},"model":"claude-haiku-4-5","p":"P"#,
        ] {
            assert!(!is_uuid(bad.as_bytes()), "{bad}");
        }
    }

    #[test]
    fn an_id_is_refused_unless_it_is_plain() {
        assert!(AccountUuid::try_from("4c39e915-eb47-450d-9bf4-4cbbcd049a08").is_ok());
        assert!(AccountUuid::try_from("account-ada").is_ok());
        for bad in ["", "a b", "a/b", "\u{1b}[2J", &"a".repeat(129)] {
            assert_eq!(AccountUuid::try_from(bad), Err(Error::InvalidId), "{bad}");
            assert_eq!(OrgUuid::try_from(bad), Err(Error::InvalidId), "{bad}");
        }
    }
}
