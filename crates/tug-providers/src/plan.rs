//! Provider subscription plan names and relative quota weights.
//!
//! Maps provider plan strings and rate-limit tiers into display labels and
//! weights relative to a Claude Pro account.

use tug_domain::{Plan, Text};

/// The organization's type of a Claude Max plan, as the profile writes it.
const MAX_ORGANIZATION: &str = "claude_max";
/// The organization's type of a Claude Pro plan.
const PRO_ORGANIZATION: &str = "claude_pro";

/// The name a person knows a plan by, `Claude Max` or `Claude Pro`, from a
/// profile's organization type and its Max and Pro flags, Max first, as `tug
/// accounts` names it. The type is compared as the provider writes it. `None`
/// for every other plan, and for a profile that stated none of the three: the
/// command line says what it says of those itself.
#[must_use]
pub fn subscription_name(
    organization_type: Option<&str>,
    max: Option<bool>,
    pro: Option<bool>,
) -> Option<&'static str> {
    if max == Some(true) || organization_type == Some(MAX_ORGANIZATION) {
        Some("Claude Max")
    } else if pro == Some(true) || organization_type == Some(PRO_ORGANIZATION) {
        Some("Claude Pro")
    } else {
        None
    }
}

/// Returns the relative quota weight of `plan` compared to a Claude Pro
/// account (weight `1`): `20` for Max 20x / Ultra, `5` for Max 5x, `1` for
/// Pro, or `None` for an unrecognized plan.
///
/// A rate-limit tier containing `20x`, `x20`, or `ultra` weighs `20`, as does
/// the seat tier `team_tier_2`. Ultra is the renamed Max 20x tier with the
/// same weekly allowance. A rate-limit tier containing `5x` or `x5` weighs
/// `5`, as does `team_tier_1`. The seat tier `team_standard`, the rate-limit
/// tier `default_claude_ai`, the organization type `claude_pro`, and the Pro
/// flag weigh `1`. Tier strings match case-insensitively, while
/// `organization_type` matches exact provider casing.
#[must_use]
pub fn plan_weight(plan: &Plan) -> Option<u32> {
    let lower = |tier: Option<&Text>| tier.map(|tier| tier.as_str().to_lowercase());
    let rate = lower(plan.rate_limit_tier()).unwrap_or_default();
    let seat = lower(plan.seat_tier()).unwrap_or_default();
    let names = |words: &[&str]| words.iter().any(|word| rate.contains(word));
    if names(&["20x", "x20", "ultra"]) || seat == "team_tier_2" {
        Some(20)
    } else if names(&["5x", "x5"]) || seat == "team_tier_1" {
        Some(5)
    } else if seat == "team_standard"
        || rate == "default_claude_ai"
        || plan.organization_type().map(Text::as_str) == Some(PRO_ORGANIZATION)
        || plan.pro() == Some(true)
    {
        Some(1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(rate_limit_tier: Option<&str>, seat_tier: Option<&str>) -> Plan {
        Plan::new(
            None,
            rate_limit_tier.and_then(Text::new),
            seat_tier.and_then(Text::new),
            None,
            None,
        )
    }

    /// "quota summary classifies supported subscription and Team seat tiers",
    /// "an Ultra rate-limit tier weighs what Max 20x does".
    #[test]
    fn a_plan_weighs_1_5_or_20_or_is_unknown() {
        let pro = Plan::new(
            Text::new("claude_pro"),
            Text::new("default_claude_ai"),
            None,
            None,
            None,
        );
        assert_eq!(plan_weight(&pro), Some(1));
        let cases = [
            (Some("default_claude_max_x5"), None, Some(5)),
            (Some("default_claude_max_20x"), None, Some(20)),
            (Some("default_raven"), Some("team_standard"), Some(1)),
            (Some("default_raven"), Some("team_tier_1"), Some(5)),
            (Some("default_raven"), Some("team_tier_2"), Some(20)),
            (Some("default_heron"), Some("team_tier_9"), None),
            (Some("default_claude_ultra"), None, Some(20)),
            (Some("DEFAULT_CLAUDE_ULTRA"), None, Some(20)),
            (Some("default_claude_max_5x"), None, Some(5)),
            // The two tiers are read in any case, and 20 is read before 5.
            (None, Some("TEAM_TIER_2"), Some(20)),
            (Some("DEFAULT_CLAUDE_AI"), None, Some(1)),
            (Some("default_claude_max_5x"), Some("team_tier_2"), Some(20)),
            (None, None, None),
        ];
        for (rate_limit_tier, seat_tier, weight) in cases {
            let plan = plan(rate_limit_tier, seat_tier);
            assert_eq!(
                plan_weight(&plan),
                weight,
                "{rate_limit_tier:?} {seat_tier:?}"
            );
        }
        // The organization type and the Pro flag each make a plan Pro, the
        // type only as the provider writes it.
        let flags = |organization_type: Option<&str>, pro| {
            Plan::new(organization_type.and_then(Text::new), None, None, None, pro)
        };
        assert_eq!(plan_weight(&flags(Some("claude_pro"), None)), Some(1));
        assert_eq!(plan_weight(&flags(Some("CLAUDE_PRO"), None)), None);
        assert_eq!(plan_weight(&flags(None, Some(true))), Some(1));
        assert_eq!(plan_weight(&flags(None, Some(false))), None);
    }

    /// A profile's Max flag resolves to Claude Max and its Pro flag to Claude
    /// Pro, with Max taking precedence. The organization type resolves the
    /// same way using exact provider casing, and unknown plans return `None`.
    #[test]
    fn a_plan_is_claude_max_or_claude_pro_by_its_flags_or_its_organizations_type() {
        let cases = [
            ((None, Some(true), None), Some("Claude Max")),
            ((None, Some(true), Some(true)), Some("Claude Max")),
            ((None, None, Some(true)), Some("Claude Pro")),
            ((Some("claude_max"), None, None), Some("Claude Max")),
            (
                (Some("claude_pro"), Some(false), Some(false)),
                Some("Claude Pro"),
            ),
            (
                (Some("claude_max"), Some(false), Some(true)),
                Some("Claude Max"),
            ),
            ((Some("CLAUDE_MAX"), None, None), None),
            ((Some("claude_enterprise"), Some(false), Some(false)), None),
            ((None, None, None), None),
        ];
        for ((organization_type, max, pro), name) in cases {
            assert_eq!(
                subscription_name(organization_type, max, pro),
                name,
                "{organization_type:?} {max:?} {pro:?}"
            );
        }
    }
}
