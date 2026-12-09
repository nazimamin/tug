//! What [`decide`](fn@crate::decide) and [`learn`](fn@crate::learn) answer
//! for one request, and the pool's own answers to a client with their
//! sentences.

use std::fmt;
use std::time::Duration;

use crate::account::ErrorCode;
use crate::id::{AccountId, AccountName, Link, ModelId, RuleId, Text};
use crate::model::Provider;
use crate::outcome::Receipt;
use crate::reason::Reason;
use crate::request::{RefusedHow, TriedWhy, WaitKind};
use crate::rules::{ModelPattern, RuleHolder};
use crate::settings::NAME_SHOWN;
use crate::time::Time;

/// What [`decide`](fn@crate::decide) answered for one request, and why every
/// other account of the request's provider did not serve it.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Serve on an account, or refuse.
    pub answer: Answer,
    /// One entry for each account of the request's provider that does not
    /// serve it, in config order.
    pub passed_over: Vec<PassedOver>,
    /// Rules that governed this decision, in evaluation order.
    pub applied_rules: Vec<RuleId>,
}

/// What to do with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Send it to this account.
    Serve(Serve),
    /// No account can serve it now: wait, as `kind` says, and call
    /// [`decide`](fn@crate::decide) again.
    Wait {
        /// When to choose again at the latest.
        until: Time,
        /// Which wait it is.
        kind: WaitKind,
    },
    /// Answer the client with the pool's own reply.
    Refuse(Reply),
}

/// The account that serves a request, and how it was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Serve {
    /// The account.
    pub account: AccountId,
    /// How it was reached.
    pub how: How,
}

/// How the account that serves a request was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum How {
    /// It is the current account, and the pool did not move to reach it.
    Current,
    /// The pool moved to it.
    Moved,
    /// The current account can serve other requests but not this one, so
    /// this kind of request goes around it and the pool stays.
    Diverted,
    /// No account can serve, and this one takes the recheck request, whose
    /// reply refreshes what the pool knows.
    Recheck,
    /// Single-request detour around an account that failed this request.
    ///
    /// Does not move the provider's current account cursor.
    Detour,
    /// The one resend of a 429 that carried no header, on the account that gave
    /// it.
    SameAccount,
    /// Every account holds the request's model family off for usage credits,
    /// and this one takes the recheck of the oldest hold, whose reply says
    /// whether the plan still refuses. The pool stays where it is.
    CreditsRecheck,
    /// Placed by an active hard or soft pin rule without moving the pool's
    /// current account.
    Pinned,
    /// Placed on an account reserved by this request's holder.
    Reserved,
    /// Placed on another holder's overflow-reserved account because no other
    /// account was available.
    Overflow,
    /// Kept on a cordoned account where this conversation was already placed.
    CordonedKeep,
    /// Placed past the switch threshold by the two-tier extra-usage fallback.
    ExtraUsage,
    /// Placed or kept by `pool.distribute_sessions` (`even`/`adaptive`/`load`).
    Distributed,
    /// Kept on an existing pin while draining after `distribute_sessions` was
    /// turned off.
    Draining,
    /// Spread across top-priority accounts via the untagged round-robin cursor.
    Untagged,
    /// Moved off an out-of-band pin onto a sooner-expiring account inside
    /// `expiry_routing.reclaim_hours`.
    Reclaimed,
    /// Moved because the pinned or current account's governing weekly window
    /// rolled over.
    Rollover,
}

/// An account that did not serve a request, and why.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PassedOver {
    /// The account.
    pub account: AccountId,
    /// Why it did not serve.
    pub why: Why,
}

/// Why an account did not serve a request.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Why {
    /// This request already failed on it.
    Tried(TriedWhy),
    /// It cannot serve this request, for the first reason of the fixed list.
    Cannot(Reason),
    /// It could serve, and the current account or a better-ranked one took
    /// the request.
    Ranked,
}

/// The pool's own answer to a client, when no account serves the request.
/// The providers crate turns it into the reply's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// No account can serve the request now: a 429 with `retry-after`.
    Exhausted(Exhausted),
    /// Every account the request could use is in its billing cooldown: a 402.
    Billing,
    /// Every eligible Codex account's ChatGPT plan refuses this model (HTTP 400).
    ///
    /// When the caller kept an upstream 400 body from this request, it relays
    /// that body. Otherwise it formats this reply's message.
    ModelUnsupported {
        /// The model refused across every eligible account.
        model: Option<ModelId>,
    },
    /// Every account the request could use refused it: a 502, never a 401 or a
    /// 403, because the client's own credential is fine and a reset will not
    /// help.
    Refused {
        /// Each refused account, in the order the request reached it.
        accounts: Vec<RefusedAccount>,
    },
    /// Every account holds the request's family for usage credits, and the core
    /// relays the refusal it kept from this request, with upstream's own status
    /// and body.
    KeptCreditsRefusal,
    /// Every account the request reached held an expired token that could not
    /// be renewed: a 503 with `retry-after`, and never a 401, because the
    /// client's own credential is fine.
    Unrenewed {
        /// Seconds until a renewal may be tried again: the longest wait among
        /// the accounts, rounded up, or 30 when none has a time.
        retry_after: u32,
        /// The accounts, in the order the request reached them.
        accounts: Vec<UnrenewedAccount>,
    },
    /// A per-minute limit the request does not wait out: a 429 with
    /// `retry-after`, so the client backs off.
    RateLimited {
        /// Seconds, at most 300.
        retry_after: u32,
    },
    /// Request-scoped 429 with no rate-limit headers.
    ///
    /// Sent without a `retry-after` header so the client is not told to wait
    /// for a nonexistent window.
    BareRateLimit {
        /// The provider's message.
        message: Option<Text>,
    },
    /// The upstream call failed and no account is left to resend it to: a 502.
    UpstreamFailed,
    /// Blocked by a `model.never` rule (main, subagent, or advisor): a 400
    /// `invalid_request_error` naming the model, pattern, and rule.
    ModelBlocked {
        /// The blocked model ID.
        model: ModelId,
        /// The pattern that matched.
        pattern: ModelPattern,
        /// The rule ID.
        rule: RuleId,
    },
    /// Refused by a `model.only` hold on the main task: a 400
    /// `invalid_request_error` naming the model, allowed patterns, and rule.
    ModelHeld {
        /// The requested model ID.
        model: ModelId,
        /// Allowed model patterns in the hold.
        allowed: Vec<ModelPattern>,
        /// The rule ID.
        rule: RuleId,
    },
    /// Every account left for this request is reserved exclusively by another
    /// holder: refused immediately naming the holder and `tug unreserve`.
    Reserved {
        /// The reserved account ID.
        account: AccountId,
        /// The reserved account name (for display to the local client).
        account_name: AccountName,
        /// Who holds the reservation.
        holder: RuleHolder,
        /// The rule ID.
        rule: RuleId,
        /// When the reservation ends, if timed.
        until: Option<Time>,
        /// The requested model, if any.
        model: Option<ModelId>,
    },
    /// A rule's `on_unavailable = fail` refused because none of its named
    /// accounts is available.
    RuleUnavailable {
        /// The rule ID.
        rule: RuleId,
        /// The named accounts (display names).
        accounts: Vec<AccountName>,
        /// The requested model, if any.
        model: Option<ModelId>,
    },
    /// Every account named by a hard pin has been removed from the pool: a 404
    /// naming the rule.
    PinnedAccountGone {
        /// The rule ID.
        rule: RuleId,
    },
    /// A hard-pinned account belongs to a different provider than the request:
    /// a 400 `invalid_request_error`.
    PinnedWrongProvider {
        /// The pinned account ID.
        account: AccountId,
        /// The pinned account's display name.
        account_name: AccountName,
        /// The provider the pinned subscription belongs to.
        account_provider: Provider,
        /// The provider the request targeted.
        request_provider: Provider,
        /// The rule ID.
        rule: RuleId,
    },
    /// A hard-pinned request's account is in [`Health::Error`](crate::Health::Error).
    ///
    /// Answered with HTTP 502 (never 401 or 403) so clients do not discard
    /// their own credentials.
    PinnedAccountError {
        /// The account ID.
        account: AccountId,
        /// The account's display name.
        account_name: AccountName,
        /// Error code on the account.
        code: ErrorCode,
        /// Cleaned error detail.
        detail: Text,
        /// Optional verification link.
        link: Option<Link>,
    },
}

/// What a request does next, once [`learn`](fn@crate::learn) has stored what
/// its last attempt taught.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The upstream reply goes to the client. When it is a 2xx completion
    /// that reaches the client whole, report
    /// [`Outcome::Completed`](crate::Outcome::Completed) with this receipt.
    Relay(Receipt),
    /// Nothing more to do.
    Done,
    /// Wait `after`, when given, then call [`decide`](fn@crate::decide)
    /// again.
    Choose {
        /// How long to wait first.
        after: Option<Duration>,
    },
    /// Force a refresh of this account's token, then call
    /// [`decide`](fn@crate::decide) again. When the refresh fails, report
    /// [`Outcome::NotRenewed`](crate::Outcome::NotRenewed) for the account
    /// first and follow what it says.
    Renew {
        /// The account.
        account: AccountId,
    },
    /// Send the request once more on the client's own bearer token.
    RelayOnClientCredential,
    /// Close the client's connection so that it retries: another account would
    /// not help.
    Cut,
    /// Answer the client with the pool's own reply.
    Answer(Reply),
}

/// One of the accounts that all refused a request, with what the pool's 502
/// says about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefusedAccount {
    /// The account's name.
    pub name: AccountName,
    /// How the provider refused the request on it.
    pub how: RefusedHow,
    /// The provider's own reason, when it refused the account itself and the
    /// account is in error over that.
    pub refused: Option<Text>,
    /// Why the last renewal of its token in this request failed, when one did.
    pub renewal: Option<RenewalFailed>,
}

/// One of the accounts whose expired token a request could not renew, with why,
/// as the pool's 503 names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnrenewedAccount {
    /// The account's name.
    pub name: AccountName,
    /// Why the last renewal of its token in this request failed.
    pub failed: RenewalFailed,
}

/// Why a renewal of an account's token failed, as the pool's answers word it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RenewalFailed {
    /// The provider refused the grant: the login is dead, and a new sign-in
    /// repairs it.
    SignIn {
        /// The provider's reason.
        detail: Text,
    },
    /// The provider refused the grant of an account it put on hold or
    /// refused itself, whose own words say what to do: a new sign-in does
    /// not help.
    Refused {
        /// The provider's reason.
        detail: Text,
    },
    /// The renewal failed for now, and a later one may go through.
    Held {
        /// The token endpoint's status, when it answered.
        status: Option<u16>,
    },
}

impl fmt::Display for RenewalFailed {
    /// The reason words a failure: the provider's own reason, or `Token refresh
    /// failed (<status>)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenewalFailed::SignIn { detail } | RenewalFailed::Refused { detail } => detail.fmt(f),
            RenewalFailed::Held {
                status: Some(status),
            } => {
                write!(f, "Token refresh failed ({status})")
            }
            RenewalFailed::Held { status: None } => f.write_str("Token refresh failed"),
        }
    }
}

/// Operator action hint for accounts that require a fresh OAuth sign-in.
const SIGN_IN_AGAIN: &str = "Re-add it with: tug login";

/// The facts of the pool's 429 when no account can serve a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exhausted {
    /// The model the request named.
    pub model: Option<ModelId>,
    /// Whether the pool ran out, or never had an account for the request.
    pub code: ExhaustedCode,
    /// Seconds until the request may be sent again, which is also the
    /// `retry-after` header.
    pub retry_after: u32,
    /// The reset that wait ends at, or `None` when no block has a clock.
    pub resets_at: Option<Time>,
    /// The accounts of the provider that are not disabled.
    pub eligible: u32,
    /// The accounts of the provider that are disabled.
    pub disabled: u32,
    /// The non-disabled accounts of the provider that are cordoned.
    pub cordoned: u32,
    /// The eligible accounts in error that need a new sign-in.
    pub need_login: Named,
    /// The eligible accounts in error because the provider refused them.
    pub refused: Named,
    /// The eligible non-error accounts whose per-account routing proxy is
    /// currently in its 30-second unreachable cooldown.
    pub routing_down: Named,
}

/// Why no account served: the machine-readable code of the pool's 429.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExhaustedCode {
    /// Accounts exist for the request and none can serve it now
    /// (`pool_exhausted`).
    PoolExhausted,
    /// Every account of the provider is disabled, or it has none
    /// (`no_eligible_account`).
    NoEligibleAccount,
}

/// Accounts named in a reply: the first few by name, and how many more there
/// are.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Named {
    /// The first names, in config order, at most three.
    pub first: Vec<AccountName>,
    /// How many accounts are left unnamed.
    pub more: u32,
}

impl Named {
    /// How many accounts it stands for, named or not.
    fn count(&self) -> u32 {
        u32::try_from(self.first.len())
            .unwrap_or(u32::MAX)
            .saturating_add(self.more)
    }
}

/// Formats the human-readable 429 message when no account can serve a request.
///
/// Reports the model (when named), separates disabled and cordoned accounts
/// from exhausted capacity, lists up to three accounts per operator-actionable
/// group (re-login, upstream refusal, unreachable routing proxy), and formats
/// the matching wait time.
impl fmt::Display for Exhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("No account can serve this request")?;
        if let Some(model) = &self.model {
            write!(f, " for {model}")?;
        }
        f.write_str(": ")?;
        if self.eligible == 0 {
            return match (self.disabled, self.cordoned) {
                (0, 0) => f.write_str(
                    "no configured account is eligible for it \u{2014} check which provider \
                     its accounts belong to.",
                ),
                (disabled, 0) => {
                    write!(f, "every account eligible for it is disabled ({disabled}).")
                }
                (0, cordoned) => write!(
                    f,
                    "every account eligible for it is cordoned ({cordoned}); \
                     run: tug accounts uncordon <account>."
                ),
                (disabled, cordoned) => write!(
                    f,
                    "every account eligible for it is disabled ({disabled}) or cordoned \
                     ({cordoned}); run: tug accounts uncordon <account>."
                ),
            };
        }
        let dead = self
            .need_login
            .count()
            .saturating_add(self.refused.count())
            .saturating_add(self.routing_down.count());
        if dead == 0 {
            let pool = Accounts(self.eligible);
            write!(f, "all {pool}")?;
            self.aside(f)?;
            f.write_str(" are at their quota or rate limit.")?;
            return self.when(f);
        }
        self.blockers(f)?;
        match self.eligible.saturating_sub(dead) {
            0 => {
                f.write_str(", and no other account is eligible for it.")?;
                self.aside(f)
            }
            1 => {
                f.write_str("; 1 account is at its quota or rate limit.")?;
                self.when(f)?;
                self.aside(f)
            }
            waiting => {
                write!(f, "; {waiting} accounts are at their quota or rate limit.")?;
                self.when(f)?;
                self.aside(f)
            }
        }
    }
}

impl Exhausted {
    /// The groups that need the operator: a new sign-in, a refusal to look
    /// into, then an unreachable routing proxy.
    fn blockers(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut wrote = false;
        let relogin = self.need_login.count();
        if relogin > 0 {
            let verb = if relogin == 1 { "needs" } else { "need" };
            write!(f, "{} {verb} re-login (run: tug login)", self.need_login)?;
            wrote = true;
        }
        let refused = self.refused.count();
        if refused > 0 {
            if wrote {
                f.write_str("; ")?;
            }
            let verb = if refused == 1 { "was" } else { "were" };
            write!(
                f,
                "{} {verb} refused by upstream (see: tug status)",
                self.refused
            )?;
            wrote = true;
        }
        let routing = self.routing_down.count();
        if routing > 0 {
            if wrote {
                f.write_str("; ")?;
            }
            let poss = if routing == 1 { "its" } else { "their" };
            write!(
                f,
                "{} cannot reach {poss} routing proxy (see: tug accounts routing <name>)",
                self.routing_down
            )?;
        }
        Ok(())
    }

    /// When the request is worth sending again, as a reset in words.
    fn when(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.retry_after {
            0 => f.write_str(" Retry shortly."),
            seconds => write!(f, " Quota resets in {}.", fmt_wait(seconds)),
        }
    }

    /// Formats disabled and cordoned account counts separately from exhausted
    /// capacity.
    fn aside(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.disabled, self.cordoned) {
            (0, 0) => Ok(()),
            (disabled, 0) => write!(f, " ({disabled} more disabled)"),
            (0, cordoned) => write!(f, " ({cordoned} more cordoned)"),
            (disabled, cordoned) => write!(f, " ({disabled} more disabled, {cordoned} cordoned)"),
        }
    }
}

/// `account "a"`, or `accounts "a", "b", "c" and 2 more`. Each name is cut to
/// 64 characters.
impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.count() == 1 {
            "account "
        } else {
            "accounts "
        })?;
        for (index, name) in self.first.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "\"{}\"", shown(name))?;
        }
        match self.more {
            0 => Ok(()),
            more => write!(f, " and {more} more"),
        }
    }
}

/// `1 account` or `N accounts`.
struct Accounts(u32);

impl fmt::Display for Accounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            1 => f.write_str("1 account"),
            count => write!(f, "{count} accounts"),
        }
    }
}

/// Formats the human-readable error message for each pool-generated [`Reply`].
impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reply::Exhausted(exhausted) => exhausted.fmt(f),
            Reply::Unrenewed { accounts, .. } => unrenewed(f, accounts),
            Reply::Billing => f.write_str(
                "Upstream billing refused every eligible account. Check billing or purchase \
                 credits; Tug retries after the billing cooldown.",
            ),
            Reply::ModelUnsupported { model } => {
                let shown_model = model.as_ref().map_or("unknown", |m| shown_str(m.as_str()));
                write!(
                    f,
                    "The '{shown_model}' model is not supported when using Codex with a ChatGPT account."
                )
            }
            Reply::Refused { accounts } => refused(f, accounts),
            // The core relays upstream's own body; this is what it said.
            Reply::KeptCreditsRefusal => f.write_str("Usage credits are required for this model."),
            Reply::RateLimited { retry_after } => {
                write!(f, "Rate limited; retry in {retry_after}s.")
            }
            Reply::BareRateLimit { message } => match message {
                Some(message) => message.fmt(f),
                None => {
                    f.write_str("Upstream refused this request (429) without rate-limit headers.")
                }
            },
            // Intentionally generic so internal transport details stay in logs.
            Reply::UpstreamFailed => f.write_str("Upstream error; see the proxy log"),
            Reply::ModelBlocked {
                model,
                pattern,
                rule,
            } => write!(
                f,
                "Model \"{model}\" is blocked by rule {rule} (matched \"{pattern}\")."
            ),
            Reply::ModelHeld {
                model,
                allowed,
                rule,
            } => {
                let list: Vec<&str> = allowed.iter().map(ModelPattern::as_str).collect();
                write!(
                    f,
                    "Model \"{model}\" is refused by model hold {rule} (allowed: {}).",
                    list.join(", ")
                )
            }
            Reply::Reserved {
                account_name,
                holder,
                until,
                model,
                ..
            } => {
                let name = shown(account_name);
                match model {
                    Some(m) => write!(f, "Account \"{name}\" is reserved for {m} by {holder}"),
                    None => write!(f, "Account \"{name}\" is reserved by {holder}"),
                }?;
                if let Some(at) = until {
                    write!(f, " until {}", at.as_millis())?;
                }
                write!(f, "; `tug unreserve {name}` ends it.")
            }
            Reply::RuleUnavailable {
                rule,
                accounts,
                model,
            } => {
                let names: Vec<String> = accounts
                    .iter()
                    .map(|n| format!("\"{}\"", shown(n)))
                    .collect();
                match model {
                    Some(m) => write!(
                        f,
                        "No account named by rule {rule} ({}) can serve {m} right now.",
                        names.join(", ")
                    ),
                    None => write!(
                        f,
                        "No account named by rule {rule} ({}) can serve right now.",
                        names.join(", ")
                    ),
                }
            }
            Reply::PinnedAccountGone { rule } => write!(
                f,
                "Pinned account for rule {rule} is no longer in the pool; `tug rules rm {rule}` clears it."
            ),
            Reply::PinnedWrongProvider {
                account_name,
                account_provider,
                request_provider,
                ..
            } => write!(
                f,
                "Pinned account \"{}\" is a {account_provider} subscription and cannot serve a \
                 {request_provider} request.",
                shown(account_name)
            ),
            Reply::PinnedAccountError {
                account_name,
                detail,
                link,
                ..
            } => {
                let name = shown(account_name);
                write!(f, "Pinned account \"{name}\" is in error: {detail}")?;
                if let Some(url) = link {
                    write!(f, " ({url})")?;
                }
                Ok(())
            }
        }
    }
}

/// The 503 when every account the request reached held an expired token that
/// could not be renewed: the names, why each renewal failed, and the advice to
/// sign in again when that repairs one of them, else to retry shortly.
fn unrenewed(f: &mut fmt::Formatter<'_>, accounts: &[UnrenewedAccount]) -> fmt::Result {
    f.write_str("No account served this request: the token of ")?;
    quoted(f, accounts.iter().map(|account| shown(&account.name)))?;
    f.write_str(" has expired and could not be renewed")?;
    for (index, account) in accounts.iter().enumerate() {
        f.write_str(if index == 0 { " (" } else { "; " })?;
        write!(f, "{}", account.failed)?;
    }
    if !accounts.is_empty() {
        f.write_str(")")?;
    }
    let sign_in = accounts
        .iter()
        .any(|account| matches!(account.failed, RenewalFailed::SignIn { .. }));
    if sign_in {
        write!(f, ". {SIGN_IN_AGAIN}")
    } else {
        f.write_str(". Retry shortly.")
    }
}

/// Formats the 502 message when every tried account refused the request.
///
/// Groups pure organization-entitlement denials into one message. Otherwise
/// joins each account's actionable reason (verification link, upstream account
/// refusal, renewal failure, or credential status with re-login guidance) and
/// capitalizes the combined message.
fn refused(f: &mut fmt::Formatter<'_>, accounts: &[RefusedAccount]) -> fmt::Result {
    let all_entitlement = !accounts.is_empty()
        && accounts
            .iter()
            .all(|account| account.how == RefusedHow::Entitlement);
    if all_entitlement {
        f.write_str(
            "No account served this request. Every account this request could use returned \
             OAuth entitlement denial (oauth_not_allowed_for_organization): ",
        )?;
        quoted(f, accounts.iter().map(|account| account.name.as_str()))?;
        return f.write_str(
            ". Tug temporarily removed them from automatic rotation; retry after the cooldown.",
        );
    }
    for (index, account) in accounts.iter().enumerate() {
        let part = Refusal(account).to_string();
        if index > 0 {
            f.write_str("; ")?;
            f.write_str(&part)?;
            continue;
        }
        // Capitalize the first character of the combined message.
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            write!(f, "{}{}", first.to_uppercase(), chars.as_str())?;
        }
    }
    Ok(())
}

/// Formats one refused account's clause in a 502 response.
struct Refusal<'a>(&'a RefusedAccount);

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RefusedAccount {
            name,
            how,
            refused,
            renewal,
        } = self.0;
        let status = match how {
            RefusedHow::Account {
                verification: true,
                verify_at,
            } => {
                write!(
                    f,
                    "upstream requires identity verification for account \"{name}\", whose \
                     credential itself is valid, so re-adding it will not help"
                )?;
                return match verify_at {
                    Some(link) => write!(f, " \u{2014} complete it at {link}"),
                    None => Ok(()),
                };
            }
            RefusedHow::Status401 => 401,
            RefusedHow::Status403 | RefusedHow::Entitlement | RefusedHow::Account { .. } => 403,
        };
        if let Some(detail) = refused {
            return write!(f, "upstream refused account \"{name}\": {detail}");
        }
        match renewal {
            Some(failed) => {
                write!(f, "the token of \"{name}\" could not be renewed: {failed}")?;
                match failed {
                    RenewalFailed::SignIn { .. } => write!(f, ". {SIGN_IN_AGAIN}"),
                    RenewalFailed::Refused { .. } | RenewalFailed::Held { .. } => Ok(()),
                }
            }
            None => write!(
                f,
                "upstream refused the credential for account \"{name}\" ({status}). Check the \
                 account, then re-add it with: tug login"
            ),
        }
    }
}

/// `names`, each in quotes, joined by commas.
fn quoted<'a>(f: &mut fmt::Formatter<'_>, names: impl Iterator<Item = &'a str>) -> fmt::Result {
    for (index, name) in names.enumerate() {
        if index > 0 {
            f.write_str(", ")?;
        }
        write!(f, "\"{name}\"")?;
    }
    Ok(())
}

/// Truncates `name` to at most [`NAME_SHOWN`] UTF-16 code units on a char
/// boundary.
fn shown(name: &AccountName) -> &str {
    shown_str(name.as_str())
}

fn shown_str(text: &str) -> &str {
    let mut units = 0;
    let end = text.char_indices().find_map(|(index, c)| {
        units += c.len_utf16();
        (units > NAME_SHOWN).then_some(index)
    });
    end.and_then(|end| text.get(..end)).unwrap_or(text)
}

/// Formats a wait duration in human-readable units, always rounding up to the
/// displayed unit so the text never promises capacity earlier than `retry-after`.
pub(crate) fn fmt_wait(seconds: u32) -> impl fmt::Display {
    Wait(seconds)
}

struct Wait(u32);

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.0;
        if seconds < 120 {
            return write!(f, "{seconds}s");
        }
        let minutes = seconds.div_ceil(60);
        if minutes < 60 {
            return write!(f, "{minutes}m");
        }
        if minutes < 24 * 60 {
            let (hours, rest) = (minutes / 60, minutes % 60);
            return match rest {
                0 => write!(f, "{hours}h"),
                rest => write!(f, "{hours}h {rest}m"),
            };
        }
        // Past one day, round remaining minutes up into whole hours.
        let hours = minutes.div_ceil(60);
        let (days, rest) = (hours / 24, hours % 24);
        match rest {
            0 => write!(f, "{days}d"),
            rest => write!(f, "{days}d {rest}h"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_is_written_as_a_person_says_it() {
        let cases = [
            (1, "1s"),
            (60, "60s"),
            (119, "119s"),
            (120, "2m"),
            (12 * 60, "12m"),
            (3600, "1h"),
            (3 * 3600 + 12 * 60, "3h 12m"),
            (24 * 3600, "1d"),
            (2 * 86400 + 3 * 3600, "2d 3h"),
            (259_200, "3d"),
            (121, "3m"),
            (3 * 3600 + 11 * 60 + 1, "3h 12m"),
            (2 * 86400 + 2 * 3600 + 60, "2d 3h"),
            (59 * 60 + 1, "1h"),
            (23 * 3600 + 59 * 60 + 1, "1d"),
        ];
        let wrong: Vec<_> = cases
            .iter()
            .map(|&(seconds, said)| (seconds, fmt_wait(seconds).to_string(), said))
            .filter(|(_, found, said)| found != said)
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}
