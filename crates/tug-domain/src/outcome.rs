//! What the core reports to [`learn`](fn@crate::learn): how one attempt of a
//! request ended, as far as the pool has to know it.

use crate::account::{CreditsReason, RefusalCode};
use crate::id::{AccountId, Link, ModelId, Text};
use crate::model::Model;
use crate::quota::Readings;
use crate::time::Time;

/// How one attempt of a request ended. It has three shapes, by when it
/// happens.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The account's token could not be renewed, so nothing was sent: an
    /// expired token before the request went out, or the renewal that
    /// [`Next::Renew`](crate::Next::Renew) forced after a 401.
    NotRenewed {
        /// The account.
        account: AccountId,
        /// Why it was not renewed.
        cause: NotRenewed,
    },
    /// The upstream call answered with a head, or ended without one. It gives
    /// back the slot the request was sent with, which it takes by value, so
    /// one slot is given back once.
    Head {
        /// The slot [`admit`](fn@crate::admit) gave the request.
        sent: Sent,
        /// What came back.
        head: Head,
    },
    /// A 2xx reply on a completion path reached the client whole, with no
    /// failure inside its stream.
    Completed {
        /// What [`Next::Relay`](crate::Next::Relay) handed back for the
        /// relayed reply.
        receipt: Receipt,
    },
}

/// Why a token could not be renewed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NotRenewed {
    /// The provider refused the grant itself: the login is dead.
    GrantRefused {
        /// The provider's reason.
        detail: Text,
    },
    /// The provider refused the grant and put the account on hold, naming where
    /// to see why or appeal. A new sign-in cannot repair that, so the account
    /// is refused, as a refusal in a reply refuses it.
    OnHold {
        /// Where the provider says to appeal.
        appeal: Link,
    },
    /// Any other failed refresh, which a later one may get past: the token
    /// endpoint asked to wait or failed for now, or did not answer.
    Held {
        /// When a renewal may be tried again, when known.
        until: Option<Time>,
        /// The token endpoint's status, when it answered.
        status: Option<u16>,
    },
    /// The account's per-account routing proxy could not be reached during
    /// token refresh. Arms the 30-second routing cooldown without marking the
    /// account in error.
    RoutingFailed,
}

/// The slot [`admit`](fn@crate::admit) gives a request on its account, from
/// [`Admit::Go`](crate::Admit::Go) until the request's head is reported.
///
/// It is given back exactly once: by one [`Outcome::Head`] to
/// [`learn`](fn@crate::learn), with the reply's head or with
/// [`Head::TransportFailed`] when the call ended with none, or by
/// [`release`](fn@crate::release) when the request has nothing to report,
/// because it was never sent or its client left before the head. It is
/// neither `Copy` nor `Clone`, so it can be given back only once:
///
/// ```compile_fail,E0382
/// # use tug_domain::{Attempt, Head, Outcome, Pool, Request, Sent, Time, learn};
/// fn twice(pool: &mut Pool, request: &Request, attempt: &mut Attempt, sent: Sent, now: Time) {
///     let first = Outcome::Head { sent, head: Head::BillingRefused };
///     let _ = learn(pool, request, attempt, first, now);
///     let again = Outcome::Head { sent, head: Head::BillingRefused };
///     let _ = learn(pool, request, attempt, again, now);
/// }
/// ```
///
/// A slot that is dropped instead is never given back: the account admits one
/// request fewer during a ramp until the pool restarts.
#[must_use = "the slot is held until `learn` takes it back with the head, or `release` gives it \
              back"]
#[derive(Debug, PartialEq, Eq)]
pub struct Sent {
    pub(crate) receipt: Receipt,
}

impl Sent {
    /// The account the request went to.
    #[must_use]
    pub fn account(&self) -> AccountId {
        self.receipt.account
    }
}

/// What a request carried when it went out: the account, and the account's
/// refusal epochs at that moment, so that a late reply cannot clear, or count
/// again, a refusal that came after the request was sent.
/// [`Next::Relay`](crate::Next::Relay) hands it back with the reply it relays,
/// and [`Outcome::Completed`] reports it when that reply reached the client
/// whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Receipt {
    pub(crate) account: AccountId,
    pub(crate) entitlement_epoch: u32,
    pub(crate) credits_epoch: u32,
    pub(crate) model_denial_epoch: u32,
    /// Pre-release adaptive load (`active_sessions + waiting`) captured at
    /// admission for `ConcurrencyLearner`.
    pub(crate) admitted_load: u32,
}

impl Receipt {
    /// The account the request went to.
    #[must_use]
    pub fn account(self) -> AccountId {
        self.account
    }
}

/// Classified head of an upstream reply, or transport failure before a head
/// arrived.
///
/// Upstream replies are classified by checking usage-credits refusals first,
/// then billing refusals, and finally HTTP status and body details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    /// Any reply the variants below do not name, such as a 200, a 404, an
    /// ordinary 400 or a 5xx.
    Answered {
        /// The status.
        status: u16,
        /// What its quota headers stated.
        readings: Readings,
    },
    /// A 429.
    RateLimited(RateLimit),
    /// A 401.
    Unauthorized {
        /// What its quota headers stated.
        readings: Readings,
        /// Whether the account has a refresh token a forced refresh can use.
        renewable: bool,
    },
    /// A 403.
    Forbidden {
        /// What its quota headers stated.
        readings: Readings,
        /// What the body says the 403 is about.
        denial: Denial,
    },
    /// A 400 whose body refuses the account itself.
    AccountRefused {
        /// What its quota headers stated.
        readings: Readings,
        /// The refusal.
        refusal: AccountRefusal,
    },
    /// A Codex 400 whose body says this account's ChatGPT plan does not serve
    /// the requested model.
    ModelUnsupported {
        /// What its quota headers stated.
        readings: Readings,
        /// The exact model ID refused (matched against `request.model`).
        model: ModelId,
        /// Upstream's cleaned error message, when available.
        detail: Option<Text>,
    },
    /// A 400, 402, 403, or 429 whose body reports that usage credits are
    /// required.
    ///
    /// Carries no quota readings because usage-credits refusals are handled
    /// before quota headers are stored.
    CreditsRequired {
        /// Whether the status was 403.
        forbidden: bool,
        /// What the refusal is about.
        scope: CreditsScope,
    },
    /// A 400 or 402 whose body is a billing error. It carries no readings.
    BillingRefused,
    /// A 200 stream whose first decisive event is a provider failure, read
    /// before anything reached the client.
    StreamFailed {
        /// What its quota headers stated.
        readings: Readings,
    },
    /// No head arrived: the call failed. A client that went away before the
    /// head has nothing to report, and its slot goes back through
    /// [`release`](fn@crate::release).
    TransportFailed {
        /// Whether the failure is one that another account would meet too,
        /// such as a stale socket or a name that did not resolve.
        transient: bool,
    },
    /// The account's per-account egress routing proxy failed to open the tunnel
    /// or complete TLS over it. Never transient: arms a 30-second routing
    /// cooldown and fails over.
    RoutingFailed,
}

/// Classification of an HTTP 429 rate-limit response.
///
/// Classification checks rejected quota windows first (keeping any spent window
/// on the account quota path regardless of `x-should-retry`), then
/// `x-should-retry: false`, then bare 429s carrying neither `retry-after` nor
/// rate-limit headers, and treats all remaining 429s as account rate limits.
///
/// A request-scoped 429 carries neither quota readings nor a wait duration, so
/// a bare 429 cannot be constructed with a `retry_after` field:
///
/// ```compile_fail,E0559
/// # use tug_domain::RateLimit;
/// let _ = RateLimit::Bare { message: None, retry_after: Some(5) };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimit {
    /// Account-scoped rate limit.
    ///
    /// When `readings` report a rejected window, the limit is treated as a
    /// spent quota window. Otherwise it is treated as a per-minute limit.
    Limited {
        /// What its quota headers stated.
        readings: Readings,
        /// The `retry-after` header as a whole number of seconds, or `None`
        /// when absent or unparsable.
        retry_after: Option<i64>,
    },
    /// Non-retryable 429 (`x-should-retry: false`) that rejected no quota
    /// window.
    ///
    /// Treated as request-scoped: relayed untouched to the client without
    /// storing its headers as an account-wide quota verdict.
    NotRetryable,
    /// Request-scoped 429 with no `retry-after` and no rate-limit headers.
    Bare {
        /// The provider's message.
        message: Option<Text>,
    },
}

/// What a 403 is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denial {
    /// The account's credential was refused for this request.
    Plain,
    /// The token's scopes do not reach the endpoint.
    Scope {
        /// Whether the request is a GET whose client sent its own bearer
        /// token, which may then be sent on that token.
        client_credential: bool,
    },
    /// The organization does not allow OAuth sign-ins.
    Entitlement {
        /// The provider's message.
        detail: Option<Text>,
    },
    /// The provider refused the account itself.
    Account(AccountRefusal),
}

/// A refusal of the account itself, from the code in a 400 or a 403.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AccountRefusal {
    code: RefusalCode,
    message: Text,
    link: Option<Link>,
    verify_at: Option<Link>,
}

impl AccountRefusal {
    /// The refusal `code` with the provider's `message`. `link` is the first of
    /// the provider's own links in the message, and `verify_at` the address a
    /// verification hold names.
    #[must_use]
    pub fn new(
        code: RefusalCode,
        message: Text,
        link: Option<Link>,
        verify_at: Option<Link>,
    ) -> AccountRefusal {
        AccountRefusal {
            code,
            message,
            link,
            verify_at,
        }
    }

    /// Why the provider refused the account.
    #[must_use]
    pub fn code(&self) -> RefusalCode {
        self.code
    }

    /// The provider's message.
    #[must_use]
    pub fn message(&self) -> &Text {
        &self.message
    }

    /// Where the message asks the operator to act.
    #[must_use]
    pub fn link(&self) -> Option<&Link> {
        self.link.as_ref()
    }

    /// Where a verification hold asks the operator to verify the account.
    #[must_use]
    pub fn verify_at(&self) -> Option<&Link> {
        self.verify_at.as_ref()
    }
}

/// What a usage-credits refusal is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditsScope {
    /// The account's plan does not serve a model family.
    Family {
        /// The model the refusal names, when it names one.
        model: Option<Model>,
        /// Why the plan refused.
        reason: CreditsReason,
        /// The provider's message.
        detail: Text,
    },
    /// An option of this request, such as fast mode, needs credits. Another
    /// account would answer the same.
    Request,
}
