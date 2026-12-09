//! One client request as the domain sees it, and what the request has learned
//! on its way from its first choice of account to its last.

use std::time::Duration;

use crate::id::{AccountId, ConversationKey, LaunchId, Link, ProfileName, SessionId};
use crate::model::{Model, Provider};
use crate::outcome::NotRenewed;
use crate::rollover::ObservedGeneration;
use crate::settings::Settings;
use crate::time::Time;

/// The role a request plays inside its client session. The providers crate
/// distinguishes subagent requests from main-task requests when reading client
/// traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Role {
    /// The session's main task (subject to `model.only` and `model.never`).
    #[default]
    Main,
    /// A subagent spawned inside the session (exempt from `model.only`, still
    /// subject to `model.never`).
    Subagent,
}

/// What the core read from one client request. It is built once and does not
/// change when the request is sent again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Request {
    /// Whose accounts may serve it.
    pub provider: Provider,
    /// The model it names, when it names one.
    pub model: Option<Model>,
    /// The advisor tool's model, when the body declares one.
    pub advisor: Option<Model>,
    /// The conversation it belongs to, when it has a session.
    pub conversation: Option<ConversationKey>,
    /// Whether its path is a completion path.
    pub completion: bool,
    /// The launch this request arrived under, when `tug claude` or `tug env`
    /// registered one.
    pub launch: Option<LaunchId>,
    /// The named profile the launch started with, when it named one.
    pub profile: Option<ProfileName>,
    /// The role this request plays inside its session.
    pub role: Role,
}

impl Request {
    /// A bare request on `provider` with no model, session, launch, or profile,
    /// and [`Role::Main`].
    #[must_use]
    pub fn new(provider: Provider) -> Request {
        Request {
            provider,
            model: None,
            advisor: None,
            conversation: None,
            completion: false,
            launch: None,
            profile: None,
            role: Role::Main,
        }
    }

    /// The client session ID, when the request carried one.
    #[must_use]
    pub fn session(&self) -> Option<&SessionId> {
        self.conversation.as_ref().map(ConversationKey::session)
    }
}

/// What one client request carries from its first choice of account to its
/// last: above all, the accounts it may not be sent to again.
///
/// The core creates one for each client request and passes it to each call
/// for that request. It never changes it itself: the domain's functions do.
/// The lists are empty until something fails, so a request that is served at
/// once allocates nothing here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The accounts this request may not be sent to again, each at most once.
    pub(crate) tried: Vec<Tried>,
    /// The accounts that answered this request "usage credits required".
    pub(crate) credits_refused: Vec<AccountId>,
    /// The accounts that had their one forced refresh after a 401.
    pub(crate) reauthed: Vec<AccountId>,
    /// Why the last renewal of each account's token failed in this request, as
    /// the core reported it: what the pool's answers say about it.
    pub(crate) renewals: Vec<(AccountId, NotRenewed)>,
    /// Number of retries spent on this request.
    pub(crate) resends: u32,
    /// Pre-selected account for the next `decide` call (e.g. a detour or
    /// same-account retry).
    pub(crate) directed: Option<Directed>,
    /// Whether this request is, or was, a usage-credits recheck probe.
    pub(crate) credits: CreditsRecheck,
    /// Whether the caller retained an upstream usage-credits refusal body to
    /// relay if no account can serve.
    pub(crate) kept_credits_refusal: bool,
    /// Whether the single detour after a per-minute rate limit has been spent.
    pub(crate) rate_hop_used: bool,
    /// Whether the single detour after a 5xx server error has been spent.
    pub(crate) server_hop_used: bool,
    /// Whether the single detour after a failed stream head has been spent.
    pub(crate) stream_hop_used: bool,
    /// Whether the single retry of a bare 429 has been spent.
    pub(crate) bare_retry_used: bool,
    /// The one short wait of a request no account can serve is spent.
    pub(crate) inline_wait_used: bool,
    /// How long the request may wait in holds in all: whole seconds, as the
    /// settings hold it.
    pub(crate) hold: Duration,
    /// How long it has waited in them so far.
    pub(crate) held: Duration,
    /// The wait a `Decision::Wait` began, which the next `decide` ends.
    pub(crate) waiting: Option<Waiting>,
    /// Accounts this request deliberately moved off via rollover preemption so
    /// failover hops never hand the request back to them.
    pub(crate) rolled_off: Vec<AccountId>,
    /// Observation generation captured before the selection walk and checked on
    /// `< 400` reply confirmation.
    pub(crate) carried_gen: Option<ObservedGeneration>,
    /// Set by the core before `learn` when an unrouted account can retry a
    /// non-quota 429 on a fresh egress IP (such as `sx.org` in `429` mode).
    pub(crate) fresh_egress_available: bool,
    /// Set by `learn` when it chose an immediate fresh-egress retry on the
    /// same account so the core flips the flight onto that egress path.
    pub(crate) switched_to_fresh_egress: bool,
}

impl Attempt {
    /// Creates a fresh attempt with no accounts tried and the hold budget from
    /// [`Settings::hold`].
    #[must_use]
    pub fn new(settings: &Settings) -> Attempt {
        Attempt {
            tried: Vec::new(),
            credits_refused: Vec::new(),
            reauthed: Vec::new(),
            renewals: Vec::new(),
            resends: 0,
            directed: None,
            credits: CreditsRecheck::No,
            kept_credits_refusal: false,
            rate_hop_used: false,
            server_hop_used: false,
            stream_hop_used: false,
            bare_retry_used: false,
            inline_wait_used: false,
            hold: settings.hold(),
            held: Duration::ZERO,
            waiting: None,
            rolled_off: Vec::new(),
            carried_gen: None,
            fresh_egress_available: false,
            switched_to_fresh_egress: false,
        }
    }

    /// Announces whether the current head may switch to a fresh egress IP (such
    /// as `sx.org` in `429` mode) if a non-quota 429 does not detour to an idle
    /// sibling.
    pub fn set_fresh_egress_available(&mut self, available: bool) {
        self.fresh_egress_available = available;
        self.switched_to_fresh_egress = false;
    }

    /// Whether the most recent `learn` call chose an immediate fresh-egress
    /// retry on the same account.
    #[must_use]
    pub fn take_switched_to_fresh_egress(&mut self) -> bool {
        let switched = self.switched_to_fresh_egress;
        self.switched_to_fresh_egress = false;
        self.fresh_egress_available = false;
        switched
    }

    /// Accounts this request has already tried (excluded from dry-pool
    /// auto-redeem candidates).
    #[must_use]
    pub fn tried_accounts(&self) -> Vec<AccountId> {
        self.tried.iter().map(|t| t.account).collect()
    }

    /// Whether this request has already started or completed a usage-credits
    /// recheck.
    #[must_use]
    pub fn credits_rechecked(&self) -> bool {
        self.credits != CreditsRecheck::No
    }

    /// Cancels a pending wait that [`decide`](crate::decide()) just recorded so
    /// dry-pool automatic reset redemption can run before holding or waiting
    /// without charging redeem latency against the hold budget or spending the
    /// one inline wait.
    pub fn cancel_pending_wait(&mut self) {
        if let Some(waiting) = self.waiting.take()
            && waiting.kind == WaitKind::Inline
        {
            self.inline_wait_used = false;
        }
    }

    /// Marks `account` as deliberately moved off by rollover preemption.
    pub(crate) fn mark_rolled_off(&mut self, account: AccountId) {
        if !self.rolled_off.contains(&account) {
            self.rolled_off.push(account);
        }
    }

    /// Whether `account` was moved off by rollover preemption on this request.
    pub(crate) fn is_rolled_off(&self, account: AccountId) -> bool {
        self.rolled_off.contains(&account)
    }

    /// Why this request may not be sent to `account` again, when it may not.
    pub(crate) fn tried(&self, account: AccountId) -> Option<&TriedWhy> {
        self.tried
            .iter()
            .find(|tried| tried.account == account)
            .map(|tried| &tried.why)
    }

    /// Why the last renewal of `account`'s token in this request failed, when
    /// one did.
    pub(crate) fn renewal(&self, account: AccountId) -> Option<&NotRenewed> {
        self.renewals
            .iter()
            .find(|(renewed, _)| *renewed == account)
            .map(|(_, cause)| cause)
    }

    /// Notes that a renewal of `account`'s token failed for `cause`, in place
    /// of an earlier failure of the same account.
    pub(crate) fn note_renewal(&mut self, account: AccountId, cause: &NotRenewed) {
        match self
            .renewals
            .iter_mut()
            .find(|(renewed, _)| *renewed == account)
        {
            Some((_, kept)) => kept.clone_from(cause),
            None => self.renewals.push((account, cause.clone())),
        }
    }

    /// Whether this is the request's first choice: it has tried no account.
    pub(crate) fn is_first(&self) -> bool {
        self.tried.is_empty()
    }

    /// Records `account` as tried for `why` if it has not already been marked.
    pub(crate) fn mark(&mut self, account: AccountId, why: TriedWhy) {
        if self.tried(account).is_none() {
            self.tried.push(Tried { account, why });
        }
    }

    /// Pre-selects `account` as a single-request detour for the next
    /// [`decide`](fn@crate::decide) call (still subject to live rules and
    /// admission).
    pub fn direct_detour(&mut self, account: AccountId) {
        self.directed = Some(Directed {
            account,
            how: DirectedHow::Detour,
        });
    }

    /// Returns whether this attempt has retry budget remaining, bounded by the
    /// current pool account count.
    pub(crate) fn resend_left(&self, accounts: usize) -> bool {
        usize::try_from(self.resends).is_ok_and(|resends| resends < accounts)
    }

    /// Consumes one retry from the attempt's budget.
    pub(crate) fn spend(&mut self) {
        self.resends = self.resends.saturating_add(1);
    }

    /// Returns whether this attempt is currently running a usage-credits
    /// recheck probe.
    pub(crate) fn rechecks_credits(&self) -> bool {
        self.credits == CreditsRecheck::Out
    }

    /// Clears transient tried-account failures before choosing again after a
    /// hold or inline wait.
    ///
    /// Accounts that refused the request, failed token renewal, or rejected the
    /// model as unsupported remain marked because waiting does not resolve
    /// those errors. Accounts in `credits_refused` stay tracked while their
    /// usage-credits holds remain active.
    pub(crate) fn forget_recoverable(&mut self) {
        self.tried.retain(|tried| match tried.why {
            TriedWhy::Refused(_) | TriedWhy::Unrenewed { .. } | TriedWhy::ModelUnsupported => true,
            TriedWhy::Quota
            | TriedWhy::FableQuota
            | TriedWhy::CodexFamilyQuota
            | TriedWhy::RateLimited
            | TriedWhy::ServerError
            | TriedWhy::StreamFailed
            | TriedWhy::Transport
            | TriedWhy::Removed
            | TriedWhy::Changed
            | TriedWhy::Billing
            | TriedWhy::Credits
            | TriedWhy::Errored => false,
        });
    }
}

/// State of a request's single usage-credits recheck probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreditsRecheck {
    /// The request has not been sent as a recheck.
    No,
    /// This attempt is rechecking the oldest usage-credits hold.
    Out,
    /// The recheck completed, so any further failure falls through to the
    /// pool's final refusal reply.
    Spent,
}

/// Active wait state recorded by a `Wait` decision and settled on the next
/// `decide` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) since: Time,
    pub(crate) kind: WaitKind,
}

/// Kind of wait returned when no account can serve immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaitKind {
    /// Hold wait bounded by the request's hold budget.
    ///
    /// The caller wakes at `until` or sooner if pool capacity unblocks, then
    /// calls `decide` again with retries restored. Each wait charges elapsed
    /// time against the hold budget.
    Hold,
    /// One-shot short wait of at most 15 seconds.
    ///
    /// The caller must sleep through `until`, because waking early leaves no
    /// inline wait remaining and causes an immediate 429 refusal.
    Inline,
}

/// Account pre-selected for the next `decide` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Directed {
    pub(crate) account: AccountId,
    pub(crate) how: DirectedHow,
}

/// Why the next `decide` call is directed to a specific account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectedHow {
    /// Single-request detour around an account that failed this request.
    Detour,
    /// Single retry of a bare 429 on the same account.
    SameAccount,
}

/// An account a request may not be sent to again, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tried {
    pub(crate) account: AccountId,
    pub(crate) why: TriedWhy,
}

/// Why a request may not be sent to an account again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TriedWhy {
    /// A 429 refused its 5-hour or shared weekly window.
    Quota,
    /// A 429 refused its Fable window alone.
    FableQuota,
    /// A Codex 429 refused a named model-family weekly bucket alone.
    CodexFamilyQuota,
    /// A Codex 400 refused the requested model as unsupported on its ChatGPT
    /// plan.
    ModelUnsupported,
    /// A per-minute limit sent the request around it.
    RateLimited,
    /// A 5xx sent the request around it.
    ServerError,
    /// Its stream failed before anything reached the client.
    StreamFailed,
    /// The call failed before a reply arrived.
    Transport,
    /// It was removed while the request waited.
    Removed,
    /// It could no longer serve when the request's turn came.
    Changed,
    /// Its billing was refused.
    Billing,
    /// Its plan wants usage credits for the request's model.
    Credits,
    /// Its login could not be renewed and it went into error.
    Errored,
    /// Its expired token could not be renewed for now.
    Unrenewed {
        /// When the renewal may be tried again, when known.
        retry_at: Option<Time>,
    },
    /// The provider refused the request on it.
    Refused(RefusedHow),
}

/// How the provider refused a request on an account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RefusedHow {
    /// A 401 on a login that had already been renewed once.
    Status401,
    /// A plain 403.
    Status403,
    /// A 403 that denied the organization's sign-ins.
    Entitlement,
    /// A 400 or a 403 that refused the account itself.
    Account {
        /// Where the provider asks the operator to verify the account.
        verify_at: Option<Link>,
        /// Whether the refusal asks for verification.
        verification: bool,
    },
}
