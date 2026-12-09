//! Synthetic account identity and subscription plan payloads for OAuth profile endpoints.

use crate::error::Error;

/// The domains RFC 2606 reserves for examples. A profile's email must be on
/// one, so that no real address reaches a test or a fixture.
const EXAMPLE_DOMAINS: [&str; 3] = ["example.com", "example.net", "example.org"];

/// Claude subscription tier reported by a [`Profile`].
///
/// Serialized into `account.has_claude_max` and `account.has_claude_pro`.
///
/// ```
/// use tug_testkit::{Plan, Profile};
///
/// let pro = Profile::new("account-bo", "bo@example.net", "org-2", "Bo's")?.with_plan(Plan::Pro);
/// # Ok::<(), tug_testkit::Error>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Plan {
    /// Max subscription (`has_claude_max: true`, `has_claude_pro: false`).
    Max,
    /// Pro subscription (`has_claude_max: false`, `has_claude_pro: true`).
    Pro,
}

/// Account identity and organization metadata returned by `GET /api/oauth/profile`.
///
/// Also populates the account and organization objects on OAuth sign-in token
/// responses. Optional fields left unset are omitted from the JSON payload.
///
/// ```
/// use tug_testkit::{Plan, Profile};
///
/// let profile = Profile::new("account-ada", "ada@example.com", "org-1", "Acme")?
///     .with_display_name("Ada")
///     .with_plan(Plan::Max)
///     .with_rate_limit_tier("default_raven");
/// # Ok::<(), tug_testkit::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    account_uuid: String,
    email: String,
    display_name: Option<String>,
    plan: Option<Plan>,
    organization_uuid: String,
    organization_name: String,
    organization_type: Option<String>,
    rate_limit_tier: Option<String>,
    seat_tier: Option<String>,
}

impl Profile {
    /// Creates a profile with required account, email, and organization fields.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidProfile`] when an ID or organization name is
    /// empty, or when `email` is outside the RFC 2606 example domains
    /// (`example.com`, `example.net`, `example.org`).
    pub fn new(
        account_uuid: &str,
        email: &str,
        organization_uuid: &str,
        organization_name: &str,
    ) -> Result<Profile, Error> {
        let named: [(&'static str, &str); 3] = [
            ("account_uuid", account_uuid),
            ("organization_uuid", organization_uuid),
            ("organization_name", organization_name),
        ];
        if let Some(&(field, _)) = named.iter().find(|(_, value)| value.is_empty()) {
            return Err(Error::InvalidProfile { field });
        }
        let domain = email.rsplit_once('@').map(|(_, domain)| domain);
        if !domain.is_some_and(|domain| EXAMPLE_DOMAINS.contains(&domain)) {
            return Err(Error::InvalidProfile { field: "email" });
        }
        Ok(Profile {
            account_uuid: account_uuid.to_owned(),
            email: email.to_owned(),
            display_name: None,
            plan: None,
            organization_uuid: organization_uuid.to_owned(),
            organization_name: organization_name.to_owned(),
            organization_type: None,
            rate_limit_tier: None,
            seat_tier: None,
        })
    }

    /// Sets `account.display_name`.
    #[must_use]
    pub fn with_display_name(mut self, name: &str) -> Profile {
        self.display_name = Some(name.to_owned());
        self
    }

    /// Sets `account.has_claude_max` and `account.has_claude_pro`.
    #[must_use]
    pub fn with_plan(mut self, plan: Plan) -> Profile {
        self.plan = Some(plan);
        self
    }

    /// Sets `organization.organization_type`, such as `claude_team`.
    #[must_use]
    pub fn with_organization_type(mut self, kind: &str) -> Profile {
        self.organization_type = Some(kind.to_owned());
        self
    }

    /// Sets `organization.rate_limit_tier`, such as `default_raven`.
    #[must_use]
    pub fn with_rate_limit_tier(mut self, tier: &str) -> Profile {
        self.rate_limit_tier = Some(tier.to_owned());
        self
    }

    /// Sets `organization.seat_tier`, such as `team_standard`.
    #[must_use]
    pub fn with_seat_tier(mut self, tier: &str) -> Profile {
        self.seat_tier = Some(tier.to_owned());
        self
    }

    pub(crate) fn account_uuid(&self) -> &str {
        &self.account_uuid
    }

    pub(crate) fn email(&self) -> &str {
        &self.email
    }

    pub(crate) fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    pub(crate) fn plan(&self) -> Option<Plan> {
        self.plan
    }

    pub(crate) fn organization_uuid(&self) -> &str {
        &self.organization_uuid
    }

    pub(crate) fn organization_name(&self) -> &str {
        &self.organization_name
    }

    pub(crate) fn organization_type(&self) -> Option<&str> {
        self.organization_type.as_deref()
    }

    pub(crate) fn rate_limit_tier(&self) -> Option<&str> {
        self.rate_limit_tier.as_deref()
    }

    pub(crate) fn seat_tier(&self) -> Option<&str> {
        self.seat_tier.as_deref()
    }
}
