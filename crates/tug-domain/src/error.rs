//! Domain validation and command error type.

use std::fmt;

use crate::id::{AccountId, RuleId};
use crate::rules::{ModelPattern, RuleHolder};

/// Errors returned by domain constructors, reloads, and pool commands.
///
/// Formatted messages identify accounts only by [`AccountId`] and never include
/// account names, secrets, or untrusted external text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Error {
    /// A command, or a reload's settings, names an account the pool does not
    /// have.
    UnknownAccount(AccountId),
    /// Two accounts would have this ID: two given to
    /// [`Pool::new`](crate::Pool::new), or an account added with the ID of
    /// one the pool has.
    DuplicateAccount(AccountId),
    /// Two accounts would have the same name.
    NameTaken,
    /// A reload gives no settings for this account of the pool: it was built
    /// before the account was added.
    MissingSettings(AccountId),
    /// A session ID that is not 1 to 128 letters, digits, dots, underscores
    /// or hyphens.
    InvalidSessionId,
    /// An account name with a character the text cleaner would change, or
    /// that is not 1 to 128 characters long once trimmed, or digits alone.
    InvalidName,
    /// A conversation digest that is not 22 base64url characters.
    InvalidDigest,
    /// A message ID that is not 1 to 128 characters long.
    InvalidMessageId,
    /// A link that is not an `https` address, is longer than 2,048
    /// characters, or holds a space or a control character.
    InvalidLink,
    /// A threshold that is not a number above 0 and at most 1.
    InvalidRatio,
    /// A usage cap (`max_usage`) that is not a finite number `>= 0`.
    InvalidCap,
    /// A monthly spend cap (`max_spend`) that is not a finite number `>= 0`.
    InvalidMaxSpend,
    /// Invalid `compact_before_switch` parameters (`margin` outside `(0, 1)`,
    /// or `min_body_bytes` / `cooldown_seconds` equal to `0`).
    InvalidCompactSettings,
    /// Invalid `pool.adaptive_distribution` setting.
    InvalidAdaptiveConfig(&'static str),
    /// Invalid `pool.expiry_routing` setting.
    InvalidExpiryRouting(&'static str),
    /// Invalid `pool.session_advice` setting.
    InvalidSessionAdvice(&'static str),
    /// Invalid Codex auto-redeem policy setting.
    InvalidRedeemPolicy(&'static str),
    /// A reading that is not a finite number.
    InvalidReading,
    /// A ramp whose start or step is not finite and above 0, or whose step
    /// time or window is zero.
    InvalidRamp,
    /// A rule ID that is not 1 to 128 ASCII letters, digits, dots,
    /// underscores, hyphens, or colons.
    InvalidRuleId,
    /// A rule name with a control/format/private-use character, repeated
    /// whitespace, or length outside 1 to 128 characters once trimmed.
    InvalidRuleName,
    /// A profile name that is not 1 to 128 ASCII letters, digits, dots,
    /// underscores, or hyphens.
    InvalidProfileName,
    /// A model pattern that is empty, longer than 128 characters, or holds a
    /// control, format, private-use, or whitespace character.
    InvalidModelPattern,
    /// A command names a rule ID the pool does not hold.
    UnknownRule(RuleId),
    /// A rule with this ID already exists.
    DuplicateRule(RuleId),
    /// A new pin or reservation targets an account that is cordoned.
    AccountCordoned(AccountId),
    /// A new reservation or hard pin overlaps an existing reservation held by
    /// another holder on the same account.
    RuleOverlap {
        /// The account whose claim overlaps.
        account: AccountId,
        /// Who holds the existing reservation.
        holder: RuleHolder,
        /// The reserved model patterns (empty means whole account).
        models: Vec<ModelPattern>,
    },
    /// A rule has an incompatible combination of settings (for example,
    /// `on_unavailable = pool` on an `only` rule, a standing reservation, an
    /// empty account list, or an account from another provider).
    IncompatibleRule(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnknownAccount(id) => write!(f, "the pool has no account with the ID {id}"),
            Error::DuplicateAccount(id) => write!(f, "two accounts have the ID {id}"),
            Error::NameTaken => f.write_str("another account already has that name"),
            Error::MissingSettings(id) => {
                write!(
                    f,
                    "the reload gives no settings for the account with the ID {id}"
                )
            }
            Error::InvalidSessionId => f.write_str(
                "a session ID must be 1 to 128 letters, digits, dots, underscores or hyphens",
            ),
            Error::InvalidName => f.write_str(
                "an account name must be 1 to 128 characters, not digits alone, with single \
                     spaces and no control, format or private-use character",
            ),
            Error::InvalidDigest => {
                f.write_str("a conversation digest must be 22 base64url characters")
            }
            Error::InvalidMessageId => f.write_str("a message ID must be 1 to 128 characters"),
            Error::InvalidLink => f.write_str(
                "a link must be an https address of at most 2048 characters \
                 with no space or control character",
            ),
            Error::InvalidRatio => {
                f.write_str("a threshold must be a number above 0 and at most 1")
            }
            Error::InvalidCap => f.write_str("a usage cap must be a finite number of 0 or more"),
            Error::InvalidMaxSpend => {
                f.write_str("a spend cap must be a finite number of 0 or more")
            }
            Error::InvalidCompactSettings => f.write_str(
                "compact_before_switch requires margin in (0, 1), min_body_bytes > 0, and cooldown_seconds > 0",
            ),
            Error::InvalidAdaptiveConfig(why) => {
                write!(f, "invalid adaptive_distribution setting: {why}")
            }
            Error::InvalidExpiryRouting(why) => {
                write!(f, "invalid expiry_routing setting: {why}")
            }
            Error::InvalidSessionAdvice(why) => {
                write!(f, "invalid session_advice setting: {why}")
            }
            Error::InvalidRedeemPolicy(why) => {
                write!(f, "invalid auto_redeem policy setting: {why}")
            }
            Error::InvalidReading => f.write_str("a reading must be a finite number"),
            Error::InvalidRamp => f.write_str(
                "a ramp's start and step must be finite and above 0, \
                 and its step time and window longer than zero",
            ),
            Error::InvalidRuleId => f.write_str(
                "a rule ID must be 1 to 128 ASCII letters, digits, dots, underscores, hyphens or colons",
            ),
            Error::InvalidRuleName => f.write_str(
                "a rule name must be 1 to 128 characters with single spaces and no control, format or private-use character",
            ),
            Error::InvalidProfileName => f.write_str(
                "a profile name must be 1 to 128 ASCII letters, digits, dots, underscores or hyphens",
            ),
            Error::InvalidModelPattern => f.write_str(
                "a model pattern must be 1 to 128 non-whitespace characters with no control, format or private-use character",
            ),
            Error::UnknownRule(id) => write!(f, "no rule has the ID {id}"),
            Error::DuplicateRule(id) => write!(f, "a rule with the ID {id} already exists"),
            Error::AccountCordoned(id) => {
                write!(f, "account {id} is cordoned and cannot take new pins or reservations")
            }
            Error::RuleOverlap {
                account,
                holder,
                models,
            } => {
                if models.is_empty() {
                    write!(
                        f,
                        "account {account} is already reserved by {holder} for all models"
                    )
                } else {
                    let list: Vec<&str> = models.iter().map(ModelPattern::as_str).collect();
                    write!(
                        f,
                        "account {account} is already reserved by {holder} for {}",
                        list.join(", ")
                    )
                }
            }
            Error::IncompatibleRule(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}
