//! Pooled request execution state machine ([`Flight`]), leases, and completion reporting.
//!
//! The proxy drives each pooled request through a [`Flight`] without calling
//! `tug-domain` directly:
//!
//! 1. Call [`Flight::next`] until it yields a [`Lease`] or a pool-generated [`Step`].
//! 2. Send the request upstream with the lease and report the response head via
//!    [`Flight::head`].
//! 3. Record the terminal outcome with [`Flight::end`] and drop the flight to
//!    commit final accounting and release any remaining slot or hold permit.

mod history;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tug_config::EventLogging;
use tug_domain::{
    Account, AccountId, Admit, Answer, Attempt, AuthKind, Bucket, ConversationDigest, Family, Head,
    How, MessageId, Model, Next, Outcome, Pool, PoolQuotaReadings, Provider, RateLimit, Receipt,
    Reply, Request, Role, Sent, SessionId, Text, Thread, Time, WaitKind, advance, close, decide,
    decide_compact_before_switch, fresh_weekly_observations, has_detour, learn, note_context,
    note_message, pool_quota_readings, release, resettable_accounts,
};
use tug_providers::{
    AccessToken, AccountUuid, BackendQuotaWindows, OrgUuid, PathClass, RequestFacts, RewriteConfig,
    StreamFailure, Usage,
};

use crate::client_usage::RequestAttribution;
use crate::core::{Changed, Core, State, WakeScope};
use crate::credit::credit_eligible;
use crate::event::{Event, SharedStr};
use crate::launch::LaunchId;
use crate::login::{Check, Credential, Forced, Renewal, check, forced};
use crate::net::Origin;
use crate::wait::{retry_after, take_permit, wait};

/// What a pooled client request says about itself, as the core opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Opening {
    pub(crate) provider: Provider,
    pub(crate) session: Option<SessionId>,
    pub(crate) thread: Thread,
    /// The message a continue follows, which the thread moves on from.
    pub(crate) follows: Option<MessageId>,
    pub(crate) digest: Option<ConversationDigest>,
    pub(crate) model: Option<Model>,
    pub(crate) advisor: Option<Model>,
    pub(crate) role: Role,
    pub(crate) effort: Option<Text>,
    pub(crate) request_id: Option<Text>,
    pub(crate) method: Option<Text>,
    pub(crate) path: Option<Text>,
    pub(crate) completion: bool,
    pub(crate) telemetry: bool,
}

impl Opening {
    /// What `facts` say, for a request of `class` on `provider`. A continue
    /// whose message ID is no ID cannot be traced, and is filed under its
    /// session alone, with no digest, as the domain's `open` asks.
    pub(crate) fn of(
        provider: Provider,
        facts: &RequestFacts,
        class: PathClass,
        request_id: Option<Text>,
        method: Option<Text>,
        path: Option<Text>,
    ) -> Opening {
        let (thread, follows) = match facts.thread() {
            tug_providers::Thread::None => (Thread::None, None),
            tug_providers::Thread::Create => (Thread::Create, None),
            tug_providers::Thread::Continue(Some(id)) => {
                (Thread::Continue(id.clone()), Some(id.clone()))
            }
            tug_providers::Thread::Continue(None) => (Thread::None, None),
        };
        Opening {
            provider,
            session: facts.session().cloned(),
            thread,
            follows,
            digest: facts.digest(),
            model: facts.model().cloned(),
            advisor: facts.advisor().cloned(),
            role: facts.role().to_domain(),
            effort: facts.effort().cloned(),
            request_id,
            method,
            path,
            completion: class == PathClass::Completion,
            telemetry: class == PathClass::Telemetry,
        }
    }
}

/// One pooled client request, from [`Core::open`] until it is dropped. It
/// holds the request as the domain reads it, what the request has learned,
/// its conversation, its slot while one is out, and its hold permit while
/// it is held. Its `Drop` makes the one final report.
pub struct Flight {
    core: Core,
    ticket: Ticket,
    /// This request's scoped pool availability counter, as last seen.
    pool_seen: watch::Receiver<u64>,
    /// A hold permit, from the request's first hold until it is served.
    permit: Option<OwnedSemaphorePermit>,
    end: Option<End>,
}

impl fmt::Debug for Flight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Flight")
            .field("slot", &self.ticket.sent.as_ref().map(Sent::account))
            .field("held", &self.permit.is_some())
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

/// What the flight carries between holds of the lock.
#[derive(Debug)]
struct Ticket {
    /// Server-assigned monotonic ID for pairing activity start/finish events.
    flight_id: u64,
    /// The request as the domain reads it, with its conversation's key.
    request: Request,
    attempt: Attempt,
    follows: Option<MessageId>,
    traces: bool,
    /// The session record this request counts on, `None` for none and for a
    /// telemetry batch the activity hides.
    session: Option<SessionId>,
    /// Reasoning effort label extracted from `output_config.effort`, if any.
    effort: Option<Text>,
    /// Correlation request ID for decision and usage history rows.
    request_id: Option<Text>,
    /// HTTP method (`POST`, `GET`, ...), for activity events.
    method: Option<Text>,
    /// Sanitized path shape (`tug_providers::path_shape`), for activity events.
    path: Option<Text>,
    /// When the flight opened, for activity duration reporting.
    started_at: Time,
    /// Whether the most recent routing decision came from a pin or reservation.
    pinned: bool,
    /// Whether the most recent routing decision was a credits recheck probe.
    credits_recheck: bool,
    /// Whether dry-pool automatic reset redemption has already been attempted
    /// once for this flight.
    redeem_tried: bool,
    /// True for telemetry batches hidden by `proxy.event_logging = "hide"`,
    /// excluded from `decisions`, `usage_ledger`, and session counts.
    hidden_telemetry: bool,
    /// True when a pooled WebSocket turn ended in a planned `previous_response_not_found`
    /// account handoff, skipping `usage_ledger` and starvation penalties.
    handoff: bool,
    /// True once the request was redirected to the client's own credential
    /// (`After::OnClientCredential`), excluded from `usage_ledger`.
    client_credential: bool,
    /// Most recent account admitted for this flight (for `usage_ledger`
    /// attribution even on client abort or cut stream).
    last_account: Option<AccountId>,
    /// Account currently counted in `state.open_requests` for this flight.
    counted_open: Option<AccountId>,
    phase: Phase,
    /// A wait `head` asked for before the next choice.
    pause: Option<Duration>,
    /// The renewal a 401 forced, for this account, whose token the request
    /// carried, before the next choice.
    renew: Option<(AccountId, AccessToken)>,
    /// The accounts whose refresh this attempt has waited for. It waits for one
    /// refresh of each at most, and the mark is cleared when the request goes
    /// out, so the next attempt checks the token afresh at the top of every
    /// attempt.
    waited: Vec<AccountId>,
    /// The slot, from `Step::Send` until the head is reported.
    sent: Option<Sent>,
    /// What a relayed reply's request carried, for its completion.
    receipt: Option<Receipt>,
    /// Named client key and custom usage dimensions for this request.
    attribution: RequestAttribution,
    /// Whether this flight has switched onto `sx.org` after a non-quota 429.
    use_sx: bool,
    /// Model name actually sent upstream after `accounts.<name>.model_map`
    /// rewriting (used for named client-key weekly USD caps).
    sent_model: Option<String>,
}

/// Where the next hold of the lock starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// With a choice of account.
    Choose,
    /// With the token check and the admission of the account chosen, after
    /// a wait for a slot on it.
    Admit(AccountId),
}

/// What [`Flight::next`] says to do.
#[derive(Debug)]
pub enum Step {
    /// Send the request on this account.
    Send(Lease),
    /// Answer the client with the pool's own reply.
    Answer(Reply),
    /// As many requests are held already as `pool.max_held` allowed at the
    /// server's start, 256 by default: answer 503 with this `retry-after`,
    /// in seconds.
    HeldFull {
        /// Seconds until the hold would have looked again, at least 1.
        retry_after: u32,
    },
}

/// The account a request goes out on, with the token to send. It cannot be
/// cloned, so each `Step::Send` is reported once, by [`Flight::head`]. Its
/// `Debug` prints the account alone.
pub struct Lease {
    account: AccountId,
    provider: Provider,
    auth_kind: AuthKind,
    token: AccessToken,
    uuid: Option<AccountUuid>,
    codex_account_id: Option<AccountUuid>,
    renewable: bool,
    use_sx: bool,
    custom_origin: Option<Origin>,
    base_path: String,
    effective_upstream: Option<String>,
    has_account_upstream: bool,
    account_message_threads: bool,
    fleet_message_threads: bool,
    model_map: BTreeMap<String, String>,
    strip_request_fields: Vec<String>,
}

impl Lease {
    /// The account's token and custom-upstream rewrite settings as they are at
    /// the moment the request is admitted, so a request that waited for a slot
    /// goes out with the newest token and config.
    fn of(
        state: &State,
        account: AccountId,
        provider: Provider,
        auth_kind: AuthKind,
        credential: &Credential,
        use_sx: bool,
        global_upstream: Option<&tug_config::UpstreamUrl>,
    ) -> Lease {
        let found = state.pool.account(account);
        let acct_cfg = found.map(|a| state.file.config().account(a.name()));
        let acct_upstream = acct_cfg
            .as_ref()
            .and_then(tug_config::AccountConfig::upstream);
        let has_account_upstream = acct_upstream.is_some();
        let custom_origin = acct_upstream.and_then(|u| Origin::try_from(&u.origin_uri()).ok());
        let global_for_provider = (provider == Provider::Anthropic)
            .then_some(global_upstream)
            .flatten();
        let base_path = acct_upstream
            .map(tug_config::UpstreamUrl::base_path)
            .or_else(|| global_for_provider.map(tug_config::UpstreamUrl::base_path))
            .unwrap_or("")
            .to_owned();
        let effective_upstream = acct_upstream
            .map(|u| u.as_str().to_owned())
            .or_else(|| global_for_provider.map(|u| u.as_str().to_owned()));
        let direct_oauth = auth_kind == AuthKind::OAuth && !has_account_upstream;
        let model_map = acct_cfg
            .as_ref()
            .map(|c| c.model_map().clone())
            .unwrap_or_default();
        let strip_request_fields = acct_cfg
            .as_ref()
            .map(|c| c.strip_request_fields().to_vec())
            .unwrap_or_default();
        let account_message_threads = acct_cfg
            .as_ref()
            .is_some_and(tug_config::AccountConfig::message_threads);
        let fleet_message_threads = state.file.config().proxy().message_threads();
        Lease {
            account,
            provider,
            auth_kind,
            token: credential.access().clone(),
            uuid: direct_oauth
                .then(|| credential.identity().account().cloned())
                .flatten(),
            codex_account_id: direct_oauth
                .then(|| credential.identity().codex_account_id().cloned())
                .flatten(),
            renewable: direct_oauth && credential.refresh().is_some(),
            use_sx,
            custom_origin,
            base_path,
            effective_upstream,
            has_account_upstream,
            account_message_threads,
            fleet_message_threads,
            model_map,
            strip_request_fields,
        }
    }

    /// The account.
    #[must_use]
    pub fn account(&self) -> AccountId {
        self.account
    }

    /// The provider this lease targets.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// Whether this lease authenticates with OAuth or an API key.
    #[must_use]
    pub fn auth_kind(&self) -> AuthKind {
        self.auth_kind
    }

    /// The token to send.
    #[must_use]
    pub fn token(&self) -> &AccessToken {
        &self.token
    }

    /// The Anthropic account UUID, which goes into the body's metadata.
    #[must_use]
    pub fn uuid(&self) -> Option<&AccountUuid> {
        self.uuid.as_ref()
    }

    /// The Codex account ID, sent in the provider's account-ID header.
    #[must_use]
    pub fn codex_account_id(&self) -> Option<&AccountUuid> {
        self.codex_account_id.as_ref()
    }

    /// The wire account identifier for this lease's provider (`uuid` for
    /// Anthropic, `codex_account_id` for Codex).
    #[must_use]
    pub fn wire_account_id(&self) -> Option<&AccountUuid> {
        match self.provider {
            Provider::Anthropic => self.uuid.as_ref(),
            Provider::Codex => self.codex_account_id.as_ref(),
        }
    }

    /// Whether the account holds a refresh token, which a 401 can force.
    #[must_use]
    pub fn renewable(&self) -> bool {
        self.renewable
    }

    /// Whether this attempt should route through `sx.org` when the account
    /// has no per-account routing proxy of its own.
    #[must_use]
    pub fn use_sx(&self) -> bool {
        self.use_sx
    }

    /// Custom per-account upstream origin (`accounts.<name>.upstream`), or
    /// `None` to use the provider's default origin.
    #[must_use]
    pub fn custom_origin(&self) -> Option<&Origin> {
        self.custom_origin.as_ref()
    }

    /// Optional base path prefix from `accounts.<name>.upstream` or
    /// `proxy.upstream` (`""` when unset or root).
    #[must_use]
    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    /// Effective upstream URL (`accounts.<name>.upstream`, else `proxy.upstream`
    /// for Anthropic), or `None` when using the provider's default host.
    #[must_use]
    pub fn effective_upstream(&self) -> Option<&str> {
        self.effective_upstream.as_deref()
    }

    /// Whether the account itself configured `accounts.<name>.upstream`.
    #[must_use]
    pub fn has_account_upstream(&self) -> bool {
        self.has_account_upstream
    }

    /// Whether this lease targets direct Anthropic with an API key (not a
    /// custom upstream).
    #[must_use]
    pub fn is_direct_api_key(&self) -> bool {
        self.provider == Provider::Anthropic
            && self.auth_kind == AuthKind::ApiKey
            && !self.has_account_upstream
    }

    /// Account-level `message_threads` setting.
    #[must_use]
    pub fn account_message_threads(&self) -> bool {
        self.account_message_threads
    }

    /// Fleet-wide `proxy.message_threads` setting.
    #[must_use]
    pub fn fleet_message_threads(&self) -> bool {
        self.fleet_message_threads
    }

    /// Per-account request body rewrite rules (`model_map` and
    /// `strip_request_fields`).
    #[must_use]
    pub fn rewrite_config(&self) -> RewriteConfig<'_> {
        RewriteConfig {
            model_map: &self.model_map,
            strip_request_fields: &self.strip_request_fields,
        }
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

/// What to do once a head was reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    /// Relay the upstream reply to the client.
    Relay,
    /// Call [`Flight::next`] again.
    Again,
    /// Answer the client with the pool's own reply.
    Answer(Reply),
    /// Send the request once more on the client's own bearer, and relay
    /// whatever comes.
    OnClientCredential,
    /// End the client's request with no reply, so that it retries.
    Cut,
    /// Nothing more.
    Done,
}

/// Terminal outcome of a pooled request, recorded via [`Flight::end`].
///
/// If [`Flight::end`] is called multiple times, the first stored outcome wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// A reply reached the client whole.
    Completed {
        /// Its status.
        status: StatusCode,
        /// The tokens it reported.
        usage: Option<Usage>,
    },
    /// The client got a refusal, the upstream's or the pool's, before any
    /// reply's head.
    Refused {
        /// Its status.
        status: StatusCode,
        /// Sanitized upstream `error.type` / `error.code` (at most 32 ASCII
        /// chars), when parsed from the refused error body.
        error_type: Option<Text>,
    },
    /// The reply's head went to the client, and its stream reported a
    /// failure.
    FailedInStream {
        /// The failure.
        failure: StreamFailure,
        /// The tokens reported before it.
        usage: Option<Usage>,
    },
    /// The client left.
    ClientLeft {
        /// The tokens reported before it left.
        usage: Option<Usage>,
    },
    /// The upstream dropped or went silent after the head.
    UpstreamDropped {
        /// The tokens reported before it dropped.
        usage: Option<Usage>,
    },
}

impl End {
    /// Whether the request delivered a 2xx reply whole, which reports a
    /// completion.
    fn delivered(&self) -> bool {
        match self {
            End::Completed { status, .. } => status.is_success(),
            End::Refused { .. }
            | End::FailedInStream { .. }
            | End::ClientLeft { .. }
            | End::UpstreamDropped { .. } => false,
        }
    }

    /// The tokens the reply reported, which count however it ended.
    fn usage(&self) -> Option<&Usage> {
        match self {
            End::Completed { usage, .. }
            | End::FailedInStream { usage, .. }
            | End::ClientLeft { usage }
            | End::UpstreamDropped { usage } => usage.as_ref(),
            End::Refused { .. } => None,
        }
    }

    /// Outcome for starved-conversation tracking: `Some(true)` resets `starved
    /// = 0`, `Some(false)` increments `starved += 1`, and `None` leaves
    /// `starved` unchanged (client disconnect).
    fn starvation_outcome(&self) -> Option<bool> {
        match self {
            End::Completed { status, .. } => Some(
                status.is_success()
                    || (status.is_client_error()
                        && *status != StatusCode::UNAUTHORIZED
                        && *status != StatusCode::TOO_MANY_REQUESTS),
            ),
            End::Refused { .. } | End::FailedInStream { .. } | End::UpstreamDropped { .. } => {
                Some(false)
            }
            End::ClientLeft { .. } => None,
        }
    }

    /// Whether this completion may book prepaid local API credit (`< 400`
    /// response head).
    fn credit_bookable(&self) -> bool {
        match self {
            End::Completed { status, .. } => status.as_u16() < 400,
            End::FailedInStream { usage, .. }
            | End::ClientLeft { usage }
            | End::UpstreamDropped { usage } => usage.is_some(),
            End::Refused { .. } => false,
        }
    }

    /// The sanitized error type reported on a refusal, if any.
    pub(crate) fn error_type(&self) -> Option<&Text> {
        match self {
            End::Refused { error_type, .. } => error_type.as_ref(),
            End::Completed { .. }
            | End::FailedInStream { .. }
            | End::ClientLeft { .. }
            | End::UpstreamDropped { .. } => None,
        }
    }
}

/// What one hold of the lock in [`Flight::next`] decided.
enum Turn {
    Step(Step),
    /// Hold the lock again at once.
    Again,
    /// Wait for a hold: until then, or until the pool changes.
    Hold(Time),
    /// Wait once, at most 15 seconds, to the end.
    Inline(Time),
    /// Wait for a slot on an account: until then, or until that account's slot
    /// channel wakes or closes.
    Admit {
        until: Time,
        slot: watch::Receiver<u64>,
    },
    /// Wait for a refresh to end, after starting it when it is given.
    Renewal {
        ended: watch::Receiver<bool>,
        start: Option<Renewal>,
    },
    /// Attempt one dry-pool automatic reset/credit redemption outside the lock,
    /// then choose again.
    Redeem {
        provider: Provider,
        model: Option<Model>,
        candidates: Vec<AccountId>,
    },
    /// A state the code holds to be a bug: log it once the lock is let go,
    /// since a log write is I/O, and answer the pool's 502.
    Fault(Fault),
}

/// What a [`Turn::Fault`] found.
#[derive(Debug)]
enum Fault {
    /// An account was admitted whose login is gone.
    AdmittedWithoutLogin(AccountId),
    /// `learn` answered a renewal that failed with neither a choice nor an
    /// answer.
    RenewalOutOfTurn(Next),
}

impl Fault {
    fn log(&self) {
        match self {
            Fault::AdmittedWithoutLogin(account) => {
                tracing::error!(%account, "an account was admitted with no login");
            }
            Fault::RenewalOutOfTurn(next) => {
                let kind = match next {
                    Next::Choose { .. } => "choose",
                    Next::Answer(_) => "answer",
                    Next::Relay(_) => "relay",
                    Next::Done => "done",
                    Next::Renew { .. } => "renew",
                    Next::RelayOnClientCredential => "relay_on_client_credential",
                    Next::Cut => "cut",
                };
                tracing::error!(kind, "a renewal that failed was answered out of turn");
            }
        }
    }
}

/// What a choice of account answered.
enum Chosen {
    Serve(AccountId),
    Hold(Time),
    Inline(Time),
    Refuse(Reply),
    Redeem(Vec<AccountId>),
}

impl Core {
    /// Opens one pooled client request of `class`, from `launch`, as `facts`
    /// describe it. It never waits: one hold of the lock files the request
    /// under its conversation and counts it on its session.
    #[must_use]
    pub fn open(&self, facts: &RequestFacts, class: PathClass, launch: Option<LaunchId>) -> Flight {
        self.open_with_request_id(facts, class, launch, None)
    }

    /// [`Core::open`], carrying the proxy's correlation `request_id` for
    /// persisted decision and usage history rows.
    #[must_use]
    pub fn open_with_request_id(
        &self,
        facts: &RequestFacts,
        class: PathClass,
        launch: Option<LaunchId>,
        request_id: Option<Text>,
    ) -> Flight {
        self.open_request(
            Provider::Anthropic,
            facts,
            class,
            launch,
            request_id,
            None,
            None,
        )
    }

    /// Opens one pooled client request for `provider` carrying correlation and
    /// sanitized request metadata (`method`, `path_shape`) for structured
    /// activity events.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn open_request(
        &self,
        provider: Provider,
        facts: &RequestFacts,
        class: PathClass,
        launch: Option<LaunchId>,
        request_id: Option<Text>,
        method: Option<Text>,
        path: Option<Text>,
    ) -> Flight {
        self.open_with(
            Opening::of(provider, facts, class, request_id, method, path),
            launch,
        )
    }

    /// [`Core::open`], from what the request says.
    pub(crate) fn open_with(&self, opening: Opening, launch: Option<LaunchId>) -> Flight {
        let Opening {
            provider,
            session,
            thread,
            follows,
            digest,
            model,
            advisor,
            role,
            effort,
            request_id,
            method,
            path,
            completion,
            telemetry,
        } = opening;
        let (attempt, key, session, first, profile, hidden_telemetry, started_at) =
            self.with(|state, changed, now| {
                let key = session.as_ref().map(|session| {
                    tug_domain::open(&mut state.pool, session, &thread, digest, now)
                });
                let attempt = Attempt::new(state.pool.settings());
                // A telemetry batch the activity hides is routed as any other
                // request and left out of its session's counts and history.
                let hide = state.file.config().proxy().event_logging() == EventLogging::Hide;
                let hidden_telemetry = telemetry && hide;
                let session = session.filter(|_| !hidden_telemetry);
                // A new session copies its launch's folder and process info so
                // it keeps them after the launch has ended.
                let launches = &state.launches;
                let profile = launch.and_then(|id| launches.profile(id));
                let launch_meta = launch.map(|id| (id, launches.process(id)));
                let folder = || launch.and_then(|launch| launches.cwd(launch));
                let ended = |launch| !launches.has(launch);
                let first = session.as_ref().is_some_and(|id| {
                    state.sessions.opened(
                        id,
                        provider,
                        launch_meta,
                        folder,
                        model.as_ref(),
                        now,
                        ended,
                    )
                });
                if let Some(id) = session.as_ref().filter(|_| first) {
                    if let Some(save) = state.sessions.to_save(id) {
                        changed.save_session(save);
                    }
                    let session = id.clone();
                    changed.event(Event::SessionSeen { session, launch });
                }
                state.in_flight = state.in_flight.saturating_add(1);
                (attempt, key, session, first, profile, hidden_telemetry, now)
            });
        // A new session's title is looked for at once, not at the title
        // job's next pass.
        if first {
            self.inner().titles.notify_one();
        }
        let traces = key.is_some() && matches!(thread, Thread::Create | Thread::Continue(_));
        let request = Request {
            provider,
            model,
            advisor,
            conversation: key,
            launch,
            profile,
            role,
            completion,
        };
        let scope = if is_fable(request.model.as_ref(), request.advisor.as_ref()) {
            WakeScope::Fable
        } else {
            WakeScope::Shared
        };
        let pool_seen = self.changes(request.provider, scope);
        let flight_id = self
            .inner()
            .next_flight_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ticket = Ticket {
            flight_id,
            request,
            attempt,
            follows,
            traces,
            session,
            effort,
            request_id,
            method,
            path,
            started_at,
            pinned: false,
            credits_recheck: false,
            redeem_tried: false,
            hidden_telemetry,
            handoff: false,
            client_credential: false,
            last_account: None,
            counted_open: None,
            phase: Phase::Choose,
            pause: None,
            renew: None,
            waited: Vec::new(),
            sent: None,
            receipt: None,
            attribution: RequestAttribution::default(),
            use_sx: false,
            sent_model: None,
        };
        Flight {
            pool_seen,
            core: self.clone(),
            ticket,
            permit: None,
            end: None,
        }
    }
}

impl Flight {
    /// Chooses an account, checks its token and takes a slot on it, waiting
    /// as long as the pool says: a hold until an account comes free, one
    /// short wait, a wait for a slot, a pause a head asked for, or a refresh
    /// of the account's token. Each wait ends early when the pool changes,
    /// apart from the short wait and the pause, which run to their end. It
    /// awaits timers, the pool's change counter and the end of a refresh,
    /// and nothing else, and holds no lock and no slot while it waits, so
    /// dropping it at any await is a client that left. A refresh it started
    /// goes on in its own task.
    pub async fn next(&mut self) -> Step {
        loop {
            if let Some(after) = self.ticket.pause.take() {
                let now = &self.core.inner().now;
                wait(now, now() + after, None).await;
            }
            let Flight {
                core,
                ticket,
                pool_seen,
                permit,
                ..
            } = self;
            let held = &core.inner().held;
            let global_upstream = core.inner().started.proxy().upstream();
            let turn = core.with_seen(pool_seen, |state, changed, now| {
                ticket.turn(state, changed, now, held, permit, global_upstream)
            });
            let now = &self.core.inner().now;
            match turn {
                Turn::Step(step) => return step,
                Turn::Fault(fault) => {
                    fault.log();
                    return Step::Answer(Reply::UpstreamFailed);
                }
                Turn::Again => {}
                Turn::Hold(until) => {
                    wait(now, until, Some(&mut self.pool_seen)).await;
                }
                Turn::Admit { until, mut slot } => {
                    wait(now, until, Some(&mut slot)).await;
                }
                Turn::Inline(until) => wait(now, until, None).await,
                Turn::Renewal { mut ended, start } => {
                    if let Some(renewal) = start {
                        self.core.renew(renewal);
                    }
                    // A refresh whose task ended without a word has ended
                    // too: the check looks again either way.
                    let _ = ended.wait_for(|ended| *ended).await;
                }
                Turn::Redeem {
                    provider,
                    model,
                    candidates,
                } => {
                    let _ = self
                        .core
                        .maybe_redeem_for_pool(provider, model.as_ref(), candidates)
                        .await;
                }
            }
        }
    }

    /// Evaluates `pool.compact_before_switch` before any upstream request is
    /// sent. Returns `true` when the proxy should answer locally with a
    /// synthetic `400 invalid_request_error` ("prompt is too long") and records
    /// the ask in `compact_asks` before returning.
    #[must_use]
    pub fn check_compact_before_switch(&self, body_bytes: usize) -> bool {
        if !self.core.compact_before_switch_enabled()
            || self.ticket.request.provider != Provider::Anthropic
        {
            return false;
        }
        let (Some(session), Some(conv)) = (&self.ticket.session, &self.ticket.request.conversation)
        else {
            return false;
        };
        let asked = self.core.with(|state, changed, now| {
            changed.absorb(advance(&mut state.pool, now));
            let settings = state.pool.settings().compact_before_switch();
            if !settings.enabled() || body_bytes < settings.min_body_bytes() {
                return None;
            }
            if state.pool.is_hard_pinned(&self.ticket.request, now) {
                return None;
            }
            let account = state.pool.conversation_host(
                conv,
                self.ticket.request.model.as_ref(),
                self.ticket.request.advisor.as_ref(),
                Provider::Anthropic,
                now,
            )?;
            let account_id = account.id();
            let windows =
                state
                    .pool
                    .switch_windows(account, self.ticket.request.model.as_ref(), now);
            let pin_key = conv.to_string();
            let decision = decide_compact_before_switch(
                &settings,
                body_bytes,
                Some(&pin_key),
                Some(session.as_str()),
                &windows,
                &state.compact_asks,
                now,
            );
            if !decision.ask {
                return None;
            }
            state.compact_asks.record(
                pin_key,
                session.as_str().to_owned(),
                body_bytes,
                settings.cooldown(),
                now,
            );
            Some((account_id, decision.window))
        });
        if let Some((account_id, window)) = asked {
            let bucket = window.map(|w| w.bucket);
            let utilization = window.and_then(|w| w.utilization);
            let threshold = window.map(|w| w.threshold);
            tracing::info!(
                account = %account_id,
                ?bucket,
                ?utilization,
                ?threshold,
                body_bytes,
                "asked session to compact before account switches; answered 400 locally"
            );
            return true;
        }
        false
    }

    /// Computes pool-wide quota header readings for an unpinned `< 400` reply
    /// when `proxy.pool_quota_headers` is enabled and another account can
    /// serve.
    #[must_use]
    pub fn pool_quota_readings(&self, account: AccountId) -> Option<PoolQuotaReadings> {
        if !self.core.pool_quota_headers() || self.ticket.pinned || self.ticket.credits_recheck {
            return None;
        }
        let req = &self.ticket.request;
        self.core.with(|state, _, now| {
            pool_quota_readings(
                &state.pool,
                account,
                req.provider,
                req.model.as_ref(),
                req.advisor.as_ref(),
                now,
            )
        })
    }

    /// Records the model name actually sent upstream after `model_map`
    /// rewriting (used for named client-key weekly USD limits).
    pub fn note_sent_model(&mut self, model: String) {
        self.ticket.sent_model = Some(model);
    }

    /// Whether another eligible, untried account targets a different upstream
    /// host than `current`, turning host-level transport errors into failovers.
    #[must_use]
    pub fn has_other_host_available(&self, current: AccountId) -> bool {
        let req = &self.ticket.request;
        let default_host = self.core.net().origin_for(req.provider).host();
        let tried = self.ticket.attempt.tried_accounts();
        self.core.with(|state, _, now| {
            state.pool.has_other_host_available(
                current,
                req.provider,
                default_host,
                req.model.as_ref(),
                &tried,
                now,
            )
        })
    }

    /// Structured third-party backend quota windows for `account` when
    /// `proxy.synthesize_quota_headers` is enabled.
    #[must_use]
    pub fn synthesized_quota_windows(&self, account: AccountId) -> Option<BackendQuotaWindows> {
        if !self.core.synthesize_quota_headers() {
            return None;
        }
        self.core.with(|state, _, _| {
            state
                .backend_quotas
                .get(&account)
                .and_then(|reading| reading.windows)
        })
    }

    /// Captures organization and workspace IDs observed on a direct Anthropic
    /// API-key response, synchronizing pool metadata and persisting the
    /// updated credential in the background only when either field changed.
    pub fn observe_api_identity(
        &self,
        account: AccountId,
        org: Option<OrgUuid>,
        workspace_id: Option<Text>,
    ) {
        let changed = self.core.with(|state, _, _| {
            if !state.pool.account(account).is_some_and(credit_eligible) {
                return false;
            }
            let updated = state
                .logins
                .get_mut(&account)
                .is_some_and(|login| login.update_response_identity(org, workspace_id));
            if updated {
                state.sync_account_metadata(account);
            }
            updated
        });
        if changed {
            self.core.inner().credit_wake.notify_one();
            let core = self.core.clone();
            self.core.inner().tasks.spawn(async move {
                core.save_unsaved().await;
            });
        }
    }

    /// Whether a stream from the account the request went out on is worth
    /// reading the head of: a failure there would send the request to another
    /// account rather than to the client. The pool is brought up to now first.
    #[must_use]
    pub fn has_detour(&self) -> bool {
        let Some(account) = self.ticket.sent.as_ref().map(Sent::account) else {
            return false;
        };
        let ticket = &self.ticket;
        self.core.with(|state, changed, now| {
            changed.absorb(advance(&mut state.pool, now));
            has_detour(&state.pool, &ticket.request, &ticket.attempt, account, now)
        })
    }

    /// Reports the head of the reply to the request that went out with
    /// `lease`, or how the call failed with none, and says what to do. It
    /// gives the slot back and stores what the head taught.
    pub fn head(&mut self, lease: Lease, head: Head) -> After {
        let Some(sent) = self.ticket.sent.take() else {
            tracing::warn!(account = %lease.account, "a head was reported with no request out");
            return After::Done;
        };
        let carried = lease.token;
        let Flight { core, ticket, .. } = self;
        core.with(|state, changed, now| {
            let account = sent.account();
            let readings = match &head {
                Head::Answered { readings, .. }
                | Head::RateLimited(RateLimit::Limited { readings, .. })
                | Head::Unauthorized { readings, .. }
                | Head::Forbidden { readings, .. }
                | Head::AccountRefused { readings, .. }
                | Head::ModelUnsupported { readings, .. }
                | Head::StreamFailed { readings } => Some(readings.clone()),
                Head::RateLimited(RateLimit::NotRetryable | RateLimit::Bare { .. })
                | Head::CreditsRequired { .. }
                | Head::BillingRefused
                | Head::TransportFailed { .. }
                | Head::RoutingFailed => None,
            };
            let routed = state
                .pool
                .account(account)
                .is_some_and(Account::has_routing);
            let sx = core.net().sx();
            if let Head::RateLimited(RateLimit::Limited {
                readings: rl_readings,
                retry_after,
            }) = &head
                && !routed
                && !is_quota_rejection(rl_readings)
            {
                let secs = retry_after.unwrap_or(60).clamp(1, 300) as u64;
                sx.note_rate_limited(secs);
            }
            ticket
                .attempt
                .set_fresh_egress_available(!routed && !ticket.use_sx && sx.use_on_429());
            let cap_before = state.pool.concurrency().learned_cap(account);
            let outcome = Outcome::Head { sent, head };
            let (next, changes) = learn(
                &mut state.pool,
                &ticket.request,
                &mut ticket.attempt,
                outcome,
                now,
            );
            if ticket.attempt.take_switched_to_fresh_egress() {
                ticket.use_sx = true;
                tracing::info!(
                    %account,
                    "429 on account; retrying via sx.org (fresh egress IP)"
                );
            }
            changed.absorb(changes);
            maybe_save_conc_cap(&state.pool, changed, account, cap_before);
            if let (Some(readings), Some(found)) = (readings.as_ref(), state.pool.account(account))
                && found.is_subscription()
            {
                let obs = fresh_weekly_observations(found.provider(), readings, found.quota());
                state.observe_weekly(changed, account, &obs, now);
            }
            // The head freed the slot on this account.
            changed.slot(account);
            let after = ticket.follow(next, carried);
            match &after {
                After::Again | After::Answer(_) | After::OnClientCredential => {
                    if let Some(prev) = ticket.counted_open.take() {
                        state.end_open(prev, now);
                    }
                    ticket.last_account = None;
                    if matches!(after, After::OnClientCredential) {
                        ticket.client_credential = true;
                    }
                }
                After::Relay | After::Cut | After::Done => {}
            }
            after
        })
    }

    /// Pre-selects `account` as a single-request detour for this flight's first
    /// routing choice (still subject to live rules, pins, and admission).
    pub fn direct_detour(&mut self, account: AccountId) {
        self.ticket.attempt.direct_detour(account);
    }

    /// Marks this flight as a planned transport handoff (such as a pooled
    /// Codex WebSocket `previous_response_not_found` account switch) so settling
    /// releases all slots and open counters without incrementing starvation or
    /// writing a phantom unserved row to `usage_ledger`.
    pub fn end_handoff(&mut self) {
        self.ticket.handoff = true;
        self.end(End::ClientLeft { usage: None });
    }

    /// Gives back the slot of the request that was to go out with `lease` and
    /// never did, because the proxy's own queue for the upstream was full. That
    /// is the proxy's saturation and says nothing of the account: nothing is
    /// learned, nothing is resent, and the client gets a 503.
    pub fn unsent(&mut self, lease: Lease) {
        drop(lease);
        let Some(sent) = self.ticket.sent.take() else {
            return;
        };
        let Flight { core, ticket, .. } = self;
        core.with(|state, changed, now| {
            let account = sent.account();
            release(&mut state.pool, sent);
            if let Some(prev) = ticket.counted_open.take() {
                state.end_open(prev, now);
            }
            ticket.last_account = None;
            changed.slot(account);
        });
    }

    /// The provider this flight routes on.
    #[must_use]
    pub fn provider(&self) -> Provider {
        self.ticket.request.provider
    }

    /// The model this flight requested, when known.
    #[must_use]
    pub fn model(&self) -> Option<&Model> {
        self.ticket.request.model.as_ref()
    }

    /// Whether the request takes part in a message thread the pool can
    /// trace: it has a conversation, and starts a thread or continues one.
    #[must_use]
    pub fn traces_thread(&self) -> bool {
        self.ticket.traces
    }

    /// Notes that the reply produced `message`, so that a continue naming it is
    /// filed under this request's conversation.
    pub fn note_message(&self, message: &MessageId) {
        let Some(key) = &self.ticket.request.conversation else {
            return;
        };
        let follows = self.ticket.follows.as_ref();
        self.core.with(|state, _, now| {
            note_message(&mut state.pool, key, message.clone(), follows, now);
        });
    }

    /// Stores how the request ended. The first end stored wins. It takes no
    /// lock: the report is made when the flight is dropped.
    pub fn end(&mut self, end: End) {
        if self.end.is_none() {
            self.end = Some(end);
        }
    }

    /// Attaches named client-key and custom usage-dimension attribution to this
    /// flight and increments the request counter (`requests = 1`) once.
    pub fn record_attribution(&mut self, attr: RequestAttribution) {
        if attr.is_empty() {
            return;
        }
        self.core.with(|state, _, now| {
            state.attribution.record_request(&attr, now);
        });
        self.ticket.attribution = attr;
    }
}

/// The one final report, in one hold of the lock: a slot still out goes
/// back, a 2xx completion delivered whole clears what was refused before it
/// was sent, the conversation closes, the session counts the end and its
/// tokens, and the hold permit goes back. A flight dropped with no end
/// stored is a client that left, with no tokens read.
impl Drop for Flight {
    fn drop(&mut self) {
        let end = self.end.take().unwrap_or(End::ClientLeft { usage: None });
        let Flight {
            core,
            ticket,
            permit,
            ..
        } = self;
        core.with(|state, changed, now| ticket.settle(state, changed, now, &end));
        drop(permit.take());
    }
}

impl Ticket {
    /// One hold of the lock in [`Flight::next`].
    fn turn(
        &mut self,
        state: &mut State,
        changed: &mut Changed,
        now: Time,
        held: &Arc<Semaphore>,
        permit: &mut Option<OwnedSemaphorePermit>,
        global_upstream: Option<&tug_config::UpstreamUrl>,
    ) -> Turn {
        if let Some((account, carried)) = self.renew.take() {
            return self.force(state, changed, now, account, carried);
        }
        let account = match self.phase {
            Phase::Admit(account) => account,
            Phase::Choose => match self.choose(state, changed, now) {
                Chosen::Serve(account) => account,
                Chosen::Hold(until) if take_permit(held, permit) => return Turn::Hold(until),
                Chosen::Hold(until) => {
                    let retry_after = retry_after(until, now);
                    return Turn::Step(Step::HeldFull { retry_after });
                }
                Chosen::Inline(until) => return Turn::Inline(until),
                Chosen::Refuse(reply) => return Turn::Step(Step::Answer(reply)),
                Chosen::Redeem(candidates) => {
                    return Turn::Redeem {
                        provider: self.request.provider,
                        model: self.request.model.clone(),
                        candidates,
                    };
                }
            },
        };
        self.admit(state, changed, now, account, permit, global_upstream)
    }

    /// `decide`, with its decision kept as the session's last and persisted to
    /// the batched decision trail.
    fn choose(&mut self, state: &mut State, changed: &mut Changed, now: Time) -> Chosen {
        let previous = self.session.as_ref().and_then(|s| {
            state
                .sessions
                .last_account_for(s, self.request.model.as_ref())
        });
        let (decision, changes) = decide(&mut state.pool, &self.request, &mut self.attempt, now);
        changed.absorb(changes);
        if let Some(candidates) = self.maybe_intercept_dry_pool(&state.pool, &decision.answer, now)
        {
            self.attempt.cancel_pending_wait();
            self.redeem_tried = true;
            return Chosen::Redeem(candidates);
        }
        if !self.hidden_telemetry
            && let Some(save) = history::decision_save(
                now,
                self.request_id.as_ref().map(Text::as_str),
                &self.request,
                &decision,
                previous,
            )
        {
            changed.save_decision(save);
        }
        let chosen = match &decision.answer {
            Answer::Serve(serve) => {
                self.pinned = matches!(serve.how, How::Pinned | How::Reserved);
                self.credits_recheck = serve.how == How::CreditsRecheck;
                Chosen::Serve(serve.account)
            }
            Answer::Wait {
                until,
                kind: WaitKind::Hold,
            } => Chosen::Hold(*until),
            Answer::Wait {
                until,
                kind: WaitKind::Inline,
            } => Chosen::Inline(*until),
            Answer::Refuse(reply) => Chosen::Refuse(reply.clone()),
        };
        if let Some(session) = &self.session {
            state.sessions.decided(session, decision, now);
        }
        chosen
    }

    fn maybe_intercept_dry_pool(
        &self,
        pool: &Pool,
        answer: &Answer,
        now: Time,
    ) -> Option<Vec<AccountId>> {
        if self.redeem_tried
            || self.attempt.credits_rechecked()
            || !pool.settings().auto_redeem_resets()
        {
            return None;
        }
        let dry_pool = matches!(
            answer,
            Answer::Wait { .. } | Answer::Refuse(Reply::Exhausted(_))
        );
        if !dry_pool {
            return None;
        }
        let tried = self.attempt.tried_accounts();
        let candidates = resettable_accounts(pool, &self.request, &tried, now);
        (!candidates.is_empty()).then_some(candidates)
    }

    /// The token check, then `admit`, in the same hold of the lock, so the
    /// token checked is the token sent. A refresh the check asks for is waited
    /// for outside the lock, and the check runs again after it. An account that
    /// left the pool meanwhile goes to `admit` as it is, which sends the
    /// request back to choose at no cost.
    fn admit(
        &mut self,
        state: &mut State,
        changed: &mut Changed,
        now: Time,
        account: AccountId,
        permit: &mut Option<OwnedSemaphorePermit>,
        global_upstream: Option<&tug_config::UpstreamUrl>,
    ) -> Turn {
        if let Some(turn) = self.check_admit_token(state, changed, now, account) {
            return turn;
        }
        let account_auth_kind = state
            .pool
            .account(account)
            .map_or(AuthKind::OAuth, Account::auth_kind);
        let (admitted, changes) = tug_domain::admit(
            &mut state.pool,
            &self.request,
            &mut self.attempt,
            account,
            now,
        );
        changed.absorb(changes);
        match admitted {
            Admit::Go(sent) => {
                let sent_account = sent.account();
                track_open(
                    &mut state.open_requests,
                    &mut state.outside_spend,
                    &mut self.counted_open,
                    sent_account,
                    now,
                );
                self.last_account = Some(sent_account);
                self.record_placement(&mut state.sessions, sent_account, now);
                // A slot whose head was never reported goes back rather than
                // leak: each lease is meant to be reported once.
                if let Some(earlier) = self.sent.replace(sent) {
                    let earlier_account = earlier.account();
                    release(&mut state.pool, earlier);
                    changed.slot(earlier_account);
                }
                self.phase = Phase::Choose;
                // A request that is served is no longer held.
                *permit = None;
                // One refresh for one attempt: this one goes out.
                self.waited.clear();
                // `Admit::Go` comes only for an account of the pool, whose
                // login the check has just read.
                let Some(login) = state.logins.get(&account) else {
                    return Turn::Fault(Fault::AdmittedWithoutLogin(account));
                };
                if !self.hidden_telemetry {
                    changed.event(Event::RequestStarted {
                        flight_id: self.flight_id,
                        provider: self.request.provider,
                        account: sent_account,
                        session: self.session.as_ref().map(|s| SharedStr::new(s.as_str())),
                        model: self
                            .request
                            .model
                            .as_ref()
                            .map(|m| SharedStr::new(m.id().as_str())),
                        effort: self.effort.as_ref().map(|e| SharedStr::new(e.as_str())),
                        method: self.method.as_ref().map(|m| SharedStr::new(m.as_str())),
                        path: self.path.as_ref().map(|p| SharedStr::new(p.as_str())),
                        pinned: self.pinned,
                    });
                }
                Turn::Step(Step::Send(Lease::of(
                    state,
                    account,
                    self.request.provider,
                    account_auth_kind,
                    login.credential(),
                    self.use_sx,
                    global_upstream,
                )))
            }
            Admit::Wait { until } => {
                let slot = state.slot_receiver(account);
                self.phase = Phase::Admit(account);
                Turn::Admit { until, slot }
            }
            Admit::Choose => {
                self.phase = Phase::Choose;
                Turn::Again
            }
        }
    }

    fn check_admit_token(
        &mut self,
        state: &mut State,
        changed: &mut Changed,
        now: Time,
        account: AccountId,
    ) -> Option<Turn> {
        let State { pool, logins, .. } = state;
        let found = pool.account(account)?;
        let account_provider = found.provider();
        let has_custom_upstream = found.has_custom_upstream();
        let routing_cooling = found
            .routing_failed_until()
            .is_some_and(|until| now < until);
        if has_custom_upstream {
            if !logins.contains_key(&account) {
                return Some(self.not_renewed(pool, changed, now, account, held()));
            }
            if !self.pinned && routing_cooling {
                return Some(self.not_renewed(
                    pool,
                    changed,
                    now,
                    account,
                    tug_domain::NotRenewed::RoutingFailed,
                ));
            }
            return None;
        }
        let waited = self.waited.contains(&account);
        match check(logins.get(&account), now, waited) {
            Check::Ready => {
                // Refresh may have found the account's routing proxy down even
                // while the current access token has time left; move on now
                // unless pinned.
                if !self.pinned && routing_cooling {
                    return Some(self.not_renewed(
                        pool,
                        changed,
                        now,
                        account,
                        tug_domain::NotRenewed::RoutingFailed,
                    ));
                }
                None
            }
            Check::Failed(cause) => {
                let cause = if routing_cooling {
                    tug_domain::NotRenewed::RoutingFailed
                } else {
                    cause
                };
                Some(self.not_renewed(pool, changed, now, account, cause))
            }
            Check::Wait(ended) => Some(self.wait_renewal(account, ended, None)),
            Check::Renew => {
                let Some((renewal, ended)) = logins
                    .get_mut(&account)
                    .and_then(|login| login.begin(account, account_provider))
                else {
                    return Some(self.not_renewed(pool, changed, now, account, held()));
                };
                Some(self.wait_renewal(account, ended, Some(renewal)))
            }
        }
    }

    /// Waits for the refresh of `account`'s token behind `ended`, starting it
    /// first when this request is the one to: then the token check of the
    /// account runs again, as of a request that has waited.
    fn wait_renewal(
        &mut self,
        account: AccountId,
        ended: watch::Receiver<bool>,
        start: Option<Renewal>,
    ) -> Turn {
        self.phase = Phase::Admit(account);
        if !self.waited.contains(&account) {
            self.waited.push(account);
        }
        Turn::Renewal { ended, start }
    }

    /// Resolves a forced renewal triggered by an upstream `401` on `account`.
    ///
    /// If another request already rotated the token, returns `Turn::Again` to
    /// pick up the fresh token. If refresh failed permanently or is held, feeds
    /// the refusal back into `tug-domain`. Otherwise starts or joins the
    /// in-flight refresh task and re-checks once it finishes.
    fn force(
        &mut self,
        state: &mut State,
        changed: &mut Changed,
        now: Time,
        account: AccountId,
        carried: AccessToken,
    ) -> Turn {
        let State { pool, logins, .. } = state;
        let waited = self.waited.contains(&account);
        self.phase = Phase::Choose;
        let account_provider = pool
            .account(account)
            .map_or(self.request.provider, Account::provider);
        let account_auth_kind = pool
            .account(account)
            .map_or(AuthKind::OAuth, Account::auth_kind);
        let has_custom_upstream = pool
            .account(account)
            .is_some_and(Account::has_custom_upstream);
        if account_auth_kind == AuthKind::ApiKey || has_custom_upstream {
            return Turn::Again;
        }
        let (ended, start) = match forced(logins.get(&account), &carried, now, waited) {
            Forced::Done => return Turn::Again,
            Forced::Failed(cause) => return self.not_renewed(pool, changed, now, account, cause),
            Forced::Wait(ended) => (ended, None),
            Forced::Renew => match logins
                .get_mut(&account)
                .and_then(|login| login.begin_forced(account, account_provider))
            {
                Some((renewal, ended)) => (ended, Some(renewal)),
                None => return self.not_renewed(pool, changed, now, account, held()),
            },
        };
        // The forced renewal looks again once the refresh has ended.
        self.renew = Some((account, carried));
        if !waited {
            self.waited.push(account);
        }
        Turn::Renewal { ended, start }
    }

    /// An account whose token cannot go out: the domain marks it for this
    /// request, or puts it in error, and says whether to choose again or
    /// answer.
    fn not_renewed(
        &mut self,
        pool: &mut Pool,
        changed: &mut Changed,
        now: Time,
        account: AccountId,
        cause: tug_domain::NotRenewed,
    ) -> Turn {
        self.phase = Phase::Choose;
        let outcome = Outcome::NotRenewed { account, cause };
        let (next, changes) = learn(pool, &self.request, &mut self.attempt, outcome, now);
        changed.absorb(changes);
        match next {
            Next::Choose { after } => {
                self.pause = after;
                Turn::Again
            }
            Next::Answer(reply) => Turn::Step(Step::Answer(reply)),
            // `learn` answers a renewal that failed with one of the two
            // above. Anything else is a bug, and the client gets the pool's
            // 502 rather than a loop.
            Next::Relay(_)
            | Next::Done
            | Next::Renew { .. }
            | Next::RelayOnClientCredential
            | Next::Cut => Turn::Fault(Fault::RenewalOutOfTurn(next)),
        }
    }

    /// What a head's `Next` means for the proxy. `carried` is the token the
    /// request went out with, which a forced renewal compares.
    fn follow(&mut self, next: Next, carried: AccessToken) -> After {
        match next {
            Next::Relay(receipt) => {
                self.receipt = Some(receipt);
                After::Relay
            }
            Next::Done => After::Done,
            Next::Choose { after } => {
                self.pause = after;
                After::Again
            }
            // `next` forces the renewal, then chooses again.
            Next::Renew { account } => {
                self.renew = Some((account, carried));
                After::Again
            }
            Next::RelayOnClientCredential => After::OnClientCredential,
            Next::Cut => After::Cut,
            Next::Answer(reply) => After::Answer(reply),
        }
    }

    /// Records that this request's model was routed to or completed on
    /// `account` at `at`.
    fn record_placement(
        &self,
        sessions: &mut crate::session::Sessions,
        account: AccountId,
        at: Time,
    ) {
        if let (Some(session), Some(model)) = (&self.session, self.request.model.as_ref()) {
            sessions.placed(session, model, account, at);
        }
    }

    /// The final report, in one hold of the lock.
    fn settle(&mut self, state: &mut State, changed: &mut Changed, now: Time, end: &End) {
        state.in_flight = state.in_flight.saturating_sub(1);
        if let Some(prev) = self.counted_open.take() {
            state.end_open(prev, now);
        }
        if let Some(sent) = self.sent.take() {
            let account = sent.account();
            release(&mut state.pool, sent);
            changed.slot(account);
        }
        let mut served_account = self.last_account;
        if let Some(receipt) = self.receipt.take() {
            served_account = Some(receipt.account());
            self.record_placement(&mut state.sessions, receipt.account(), now);
            if self.request.completion && end.delivered() {
                let acct = receipt.account();
                let cap_before = state.pool.concurrency().learned_cap(acct);
                let outcome = Outcome::Completed { receipt };
                let (_, changes) = learn(
                    &mut state.pool,
                    &self.request,
                    &mut self.attempt,
                    outcome,
                    now,
                );
                changed.absorb(changes);
                maybe_save_conc_cap(&state.pool, changed, acct, cap_before);
            }
        }
        if let Some(key) = &self.request.conversation {
            record_prompt_context(
                &mut state.pool,
                key,
                self.request.model.as_ref(),
                end.usage(),
                now,
            );
            close(&mut state.pool, key, now);
        }
        if let Some(session) = &self.session {
            let model = self.request.model.as_ref();
            state.sessions.ended(session, now, model, end.usage());
            if self.request.completion
                && let Some(usable) = end.starvation_outcome()
            {
                state.sessions.record_outcome(session, usable, now);
            }
            if let Some(save) = state.sessions.to_save(session) {
                changed.save_session(save);
            }
        }
        if !self.hidden_telemetry
            && let (Some(account), Some(model)) = (served_account, self.request.model.as_ref())
        {
            state.record_recent_model(account, model, now);
        }
        self.record_credit_usage(state, changed, served_account, end, now);
        let client_limit_micro = self.record_client_attribution(state, end.usage(), now);
        self.record_finish(changed, now, served_account, end, client_limit_micro);
    }

    fn record_credit_usage(
        &self,
        state: &mut State,
        changed: &mut Changed,
        served_account: Option<AccountId>,
        end: &End,
        now: Time,
    ) {
        if self.client_credential || !end.credit_bookable() {
            return;
        }
        let (Some(account), Some(usage)) = (served_account, end.usage()) else {
            return;
        };
        let Some(found) = state.pool.account(account).filter(|a| credit_eligible(a)) else {
            return;
        };
        let Some(cfg) = state.file.config().account(found.name()).credit().cloned() else {
            return;
        };
        let model = self.request.model.as_ref().map(|m| m.id().as_str());
        if let Some(body) = state
            .credits
            .record_usage(account, &cfg, model, usage, now.as_millis())
        {
            changed.save_credit_ledger(account, Some(body));
        }
    }

    fn record_client_attribution(
        &self,
        state: &mut State,
        usage: Option<&Usage>,
        now: Time,
    ) -> Option<u64> {
        let usage = usage?;
        if !self.attribution.is_empty() {
            state
                .attribution
                .record_tokens(&self.attribution, usage.input(), usage.output(), now);
        }
        let client = self.attribution.client_key.as_deref()?;
        let model = self
            .sent_model
            .as_deref()
            .or_else(|| self.request.model.as_ref().map(|m| m.id().as_str()))
            .unwrap_or("");
        let lc = tug_providers::limit_cost_micro(model, usage);
        state.weekly_limiter.book(client, lc.micro_usd, now);
        (lc.micro_usd > 0).then_some(lc.micro_usd)
    }

    fn record_finish(
        &self,
        changed: &mut Changed,
        now: Time,
        served_account: Option<AccountId>,
        end: &End,
        client_limit_micro: Option<u64>,
    ) {
        if self.hidden_telemetry || self.handoff {
            return;
        }
        let duration_ms = u64::try_from((now - self.started_at).as_millis()).unwrap_or(0);
        let (usage_save, usage_event, finished_event) = history::usage_record(
            now,
            self.flight_id,
            self.request_id.as_ref().map(Text::as_str),
            &self.request,
            self.effort.as_ref(),
            self.method.as_ref(),
            self.path.as_ref(),
            self.pinned,
            served_account,
            end,
            duration_ms,
            self.attribution.client_key.as_deref(),
            client_limit_micro,
        );
        changed.event(finished_event);
        if !self.client_credential {
            changed.save_usage(usage_save);
            changed.event(usage_event);
        }
    }
}

fn record_prompt_context(
    pool: &mut Pool,
    key: &tug_domain::ConversationKey,
    model: Option<&Model>,
    usage: Option<&Usage>,
    now: Time,
) {
    let Some(usage) = usage else {
        return;
    };
    let context = usage
        .input()
        .saturating_add(usage.cache_read())
        .saturating_add(usage.cache_creation());
    if context == 0 {
        return;
    }
    let bucket = model.map_or(Bucket::Weekly, |m| m.family().weekly_bucket());
    note_context(pool, key, bucket, context, now);
}

fn maybe_save_conc_cap(
    pool: &Pool,
    changed: &mut Changed,
    account: AccountId,
    before: Option<f64>,
) {
    if let Some(cap) = pool.concurrency().learned_cap(account)
        && before.map(f64::to_bits) != Some(cap.to_bits())
    {
        changed.save_conc_cap(account, cap);
    }
}

fn track_open(
    open_requests: &mut std::collections::HashMap<AccountId, u32>,
    outside_spend: &mut tug_domain::OutsideSpendTracker,
    counted: &mut Option<AccountId>,
    next: AccountId,
    now: Time,
) {
    if *counted == Some(next) {
        return;
    }
    if let Some(prev) = counted.replace(next) {
        if let Some(entry) = open_requests.get_mut(&prev) {
            *entry = entry.saturating_sub(1);
            if *entry == 0 {
                open_requests.remove(&prev);
            }
        }
        outside_spend.end_activity(prev, now);
    }
    let entry = open_requests.entry(next).or_insert(0);
    *entry = entry.saturating_add(1);
    outside_spend.begin_activity(next);
}

/// Whether `model` or `advisor` belongs to the Fable family, so held waits
/// watch the Fable-scoped wakeup channel.
fn is_fable(model: Option<&Model>, advisor: Option<&Model>) -> bool {
    model.is_some_and(|model| model.family() == Family::Fable)
        || advisor.is_some_and(|model| model.family() == Family::Fable)
}

/// Whether a 429's quota readings state a rejected window, so `sx.org` is
/// neither armed nor invoked on quota rejections.
fn is_quota_rejection(readings: &tug_domain::Readings) -> bool {
    readings.five_hour.rejected == Some(true)
        || readings.weekly.rejected == Some(true)
        || readings.fable.rejected == Some(true)
        || readings
            .codex
            .as_deref()
            .is_some_and(|codex| codex.family_rejected)
}

/// A renewal that could not start, for a login that holds no refresh token
/// any more: held, with nothing known.
fn held() -> tug_domain::NotRenewed {
    tug_domain::NotRenewed::Held {
        until: None,
        status: None,
    }
}

#[cfg(test)]
mod tests;
