//! What the fake remembers between requests, and how it answers each one.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;
use tokio::time::Instant;

use crate::account::{self, Account, AccountId, Quota, Tokens, Window};
use crate::clock::Clock;
use crate::error::Error;
use crate::gate::{Gate, Hold};
use crate::profile::Profile;
use crate::record::{RecordedRequest, Thread};
use crate::script::{Extras, Pause, ProfileReply, Reply, Rule, TokenReply};
use crate::sign_in::{Authorization, Exchange, PendingSignIn};
use crate::wire::{self, Ending, Outcome, ReplyContext};

/// What a request that no rule matches is told.
const DEFAULT_TEXT: &str = "ok";

/// The answer to one request, what its headers wait for first, and where its
/// body waits.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) outcome: Outcome,
    pub(crate) hold: Option<Hold>,
    pub(crate) pause: Option<Pause>,
}

impl Answer {
    fn now(outcome: Outcome) -> Answer {
        Answer {
            outcome,
            hold: None,
            pause: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct State {
    accounts: Vec<AccountState>,
    rules: VecDeque<Rule>,
    requests: Vec<RecordedRequest>,
    /// Number of requests drained via `take_requests`, used to index remaining records.
    taken: usize,
    /// Monotonic counter for synthetic `msg_` and `toolu_` IDs.
    replies: u64,
    /// Map from emitted message ID to the account that owns its thread.
    threads: HashMap<String, AccountId>,
    /// Approved OAuth sign-ins awaiting code exchange.
    sign_ins: Vec<PendingSignIn>,
    /// Monotonic counter for issued authorization codes.
    codes: u64,
    clock: Option<Clock>,
    /// Monotonic start instant anchoring all request timestamps.
    started: Instant,
}

fn check_quota(account: &AccountId, quota: &Quota) -> Result<(), Error> {
    match quota.spent_window() {
        Some(window) => Err(Error::SpentWindow {
            account: account.clone(),
            window,
        }),
        None => Ok(()),
    }
}

/// Mutable per-account state held inside [`State`].
#[derive(Debug)]
struct AccountState {
    id: AccountId,
    access_token: String,
    refresh_token: String,
    quota: Quota,
    /// Number of token rotations completed via refresh or sign-in.
    generation: u64,
    /// Windows currently marked spent by scripted [`Reply::WindowSpent`] replies.
    spent: Vec<SpentWindow>,
    /// Whether the current access token has been revoked.
    revoked: bool,
    /// Whether the current refresh token has been invalidated.
    refresh_refused: bool,
    /// Queued overrides for subsequent token refresh requests.
    token_replies: VecDeque<TokenAnswer>,
    profile: Option<Profile>,
    /// Queued overrides for subsequent profile requests.
    profile_replies: VecDeque<ProfileAnswer>,
    /// Optional custom JSON payload returned by `GET /api/oauth/usage`.
    usage: Option<Value>,
}

/// Scripted behavior for one `GET /api/oauth/profile` request.
#[derive(Debug)]
enum ProfileAnswer {
    /// Return this error reply instead of the profile.
    Reply(ProfileReply),
    /// Return the normal answer after `Gate` opens.
    Held(Gate),
}

/// Scripted behavior for one `POST /v1/oauth/token` refresh request.
#[derive(Debug)]
enum TokenAnswer {
    /// Return this error reply instead of granting new tokens.
    Reply(TokenReply),
    /// Rotate tokens immediately and hold the HTTP response until `Gate` opens.
    Held(Gate),
}

/// Spent quota window recorded so covered follow-up requests receive the same refusal.
#[derive(Debug, Clone, Copy)]
struct SpentWindow {
    window: Window,
    retry_after: u64,
    resets_at: u64,
}

impl AccountState {
    fn new(account: Account) -> AccountState {
        AccountState {
            id: account.id,
            access_token: account.access_token,
            refresh_token: account.refresh_token,
            quota: account.quota,
            generation: 0,
            spent: Vec::new(),
            revoked: false,
            refresh_refused: false,
            token_replies: VecDeque::new(),
            profile: None,
            profile_replies: VecDeque::new(),
            usage: None,
        }
    }

    /// Returns the refusal for covered spent windows, choosing the longest `retry_after`.
    fn refusal(&self, fable: bool) -> Option<Reply> {
        self.spent
            .iter()
            .filter(|spent| spent.window.covers(fable))
            .max_by_key(|spent| spent.retry_after)
            .map(|spent| Reply::WindowSpent {
                window: spent.window,
                retry_after: spent.retry_after,
                resets_at: spent.resets_at,
            })
    }

    /// Marks `spent` as exhausted and returns all spent windows covering this request.
    fn spend(&mut self, spent: SpentWindow, fable: bool) -> Vec<Window> {
        self.quota.spend(spent.window, spent.resets_at);
        self.spent.retain(|other| other.window != spent.window);
        self.spent.push(spent);
        Window::ALL
            .into_iter()
            .filter(|&window| {
                window == spent.window
                    || self
                        .spent
                        .iter()
                        .any(|s| s.window == window && window.covers(fable))
            })
            .collect()
    }

    /// Resets any window whose reset timestamp is at or before `now`.
    fn reset_passed(&mut self, now: u64) {
        let reset = self.quota.reset_passed(now);
        self.spent.retain(|spent| !reset.contains(&spent.window));
    }

    /// Rotates both tokens to the next generation and clears revocation flags.
    fn replace_tokens(&mut self) {
        self.generation += 1;
        self.access_token = account::access_token(self.id.as_str(), self.generation);
        self.refresh_token = account::refresh_token(self.id.as_str(), self.generation);
        self.revoked = false;
        self.refresh_refused = false;
    }
}

impl State {
    pub(crate) fn new(accounts: Vec<Account>, clock: Option<Clock>) -> Result<State, Error> {
        let mut stored: Vec<AccountState> = Vec::with_capacity(accounts.len());
        for account in accounts {
            if stored.iter().any(|other| other.id == account.id) {
                return Err(Error::DuplicateAccount(account.id));
            }
            let tokens = [&account.access_token, &account.refresh_token];
            let shared = stored.iter().any(|other| {
                tokens.contains(&&other.access_token) || tokens.contains(&&other.refresh_token)
            });
            if shared || account.access_token == account.refresh_token {
                return Err(Error::DuplicateToken(account.id));
            }
            check_quota(&account.id, &account.quota)?;
            stored.push(AccountState::new(account));
        }
        Ok(State {
            accounts: stored,
            rules: VecDeque::new(),
            requests: Vec::new(),
            taken: 0,
            replies: 0,
            threads: HashMap::new(),
            sign_ins: Vec::new(),
            codes: 0,
            clock,
            started: Instant::now(),
        })
    }

    fn account_mut(&mut self, id: &AccountId) -> Result<&mut AccountState, Error> {
        self.accounts
            .iter_mut()
            .find(|held| &held.id == id)
            .ok_or_else(|| Error::UnknownAccount(id.clone()))
    }

    /// Sets an account's quota, and ends every window a refusal spent.
    pub(crate) fn set_quota(&mut self, account: &AccountId, quota: Quota) -> Result<(), Error> {
        let held = self.account_mut(account)?;
        check_quota(account, &quota)?;
        held.quota = quota;
        held.spent.clear();
        Ok(())
    }

    pub(crate) fn tokens(&mut self, account: &AccountId) -> Result<Tokens, Error> {
        let held = self.account_mut(account)?;
        Ok(Tokens {
            access: held.access_token.clone(),
            refresh: held.refresh_token.clone(),
        })
    }

    pub(crate) fn revoke(&mut self, account: &AccountId) -> Result<(), Error> {
        self.account_mut(account)?.revoked = true;
        Ok(())
    }

    pub(crate) fn script_token(
        &mut self,
        account: &AccountId,
        reply: TokenReply,
    ) -> Result<(), Error> {
        let answer = TokenAnswer::Reply(reply);
        self.account_mut(account)?.token_replies.push_back(answer);
        Ok(())
    }

    pub(crate) fn hold_token(&mut self, account: &AccountId, gate: &Gate) -> Result<(), Error> {
        let answer = TokenAnswer::Held(gate.clone());
        self.account_mut(account)?.token_replies.push_back(answer);
        Ok(())
    }

    pub(crate) fn script_profile(
        &mut self,
        account: &AccountId,
        reply: ProfileReply,
    ) -> Result<(), Error> {
        let answer = ProfileAnswer::Reply(reply);
        self.account_mut(account)?.profile_replies.push_back(answer);
        Ok(())
    }

    pub(crate) fn hold_profile(&mut self, account: &AccountId, gate: &Gate) -> Result<(), Error> {
        let answer = ProfileAnswer::Held(gate.clone());
        self.account_mut(account)?.profile_replies.push_back(answer);
        Ok(())
    }

    pub(crate) fn set_profile(
        &mut self,
        account: &AccountId,
        profile: Profile,
    ) -> Result<(), Error> {
        self.account_mut(account)?.profile = Some(profile);
        Ok(())
    }

    pub(crate) fn set_usage(&mut self, account: &AccountId, usage: Value) -> Result<(), Error> {
        self.account_mut(account)?.usage = Some(usage);
        Ok(())
    }

    pub(crate) fn script(&mut self, rule: Rule) {
        self.rules.push_back(rule);
    }

    pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.clone()
    }

    pub(crate) fn take_requests(&mut self) -> Vec<RecordedRequest> {
        let taken = std::mem::take(&mut self.requests);
        self.taken += taken.len();
        taken
    }

    /// The zero of every time the fake records.
    pub(crate) fn started(&self) -> Instant {
        self.started
    }

    /// Approves a sign-in as `account` for the authorize URL `url`, under a
    /// new code.
    pub(crate) fn authorize(
        &mut self,
        account: &AccountId,
        url: &str,
    ) -> Result<Authorization, Error> {
        self.account_mut(account)?;
        let code = format!("fake-code-{}", self.codes + 1);
        let pending = PendingSignIn::approve(account.clone(), code, url)?;
        self.codes += 1;
        let authorization = pending.authorization();
        self.sign_ins.push(pending);
        Ok(authorization)
    }

    fn index_by_access_token(&self, request: &RecordedRequest) -> Option<usize> {
        let token = request.access_token()?;
        self.accounts
            .iter()
            .position(|held| held.access_token == token)
    }

    /// Records the request and decides the answer. Returns the request's
    /// number in the order received, to stamp when its headers go out.
    pub(crate) fn answer(&mut self, mut request: RecordedRequest) -> (Answer, usize) {
        request.arrive(self.started.elapsed());
        let answer = match (request.method.as_str(), request.path_only()) {
            ("POST", "/v1/messages") => self.messages(&mut request),
            ("POST", "/v1/oauth/token") => self.token(&mut request),
            ("GET", "/api/oauth/profile") => self.profile(&mut request),
            ("GET", "/api/oauth/usage") => self.usage(&mut request),
            (_, _) => {
                request.account = self
                    .index_by_access_token(&request)
                    .and_then(|index| self.accounts.get(index))
                    .map(|held| held.id.clone());
                Answer::now(Outcome::not_found())
            }
        };
        self.requests.push(request);
        (answer, self.taken + self.requests.len() - 1)
    }

    /// Stamps the time the headers of the request numbered `number` went
    /// out, unless a test has taken it away meanwhile.
    pub(crate) fn headers_sent(&mut self, number: usize) {
        let now = self.started.elapsed();
        let place = number.checked_sub(self.taken);
        if let Some(request) = place.and_then(|place| self.requests.get_mut(place)) {
            request.send_headers(now);
        }
    }

    fn messages(&mut self, request: &mut RecordedRequest) -> Answer {
        let now = self.clock.as_ref().map(Clock::now);
        let Some(index) = self.index_by_access_token(request) else {
            return Answer::now(Outcome::unauthorized());
        };
        let Some(held) = self.accounts.get_mut(index) else {
            return Answer::now(Outcome::unauthorized());
        };
        request.account = Some(held.id.clone());
        if held.revoked {
            return Answer::now(Outcome::revoked());
        }
        if let Some(now) = now {
            held.reset_passed(now);
        }
        // A spent window refuses before any rule is tried, as the real API
        // refuses every request a spent window covers.
        let fable = wire::is_fable(request.model());
        if let Some(refusal) = held.refusal(fable) {
            return self.reply(index, request, refusal, None, Extras::default());
        }
        if !self.may_continue(request, index) {
            return Answer::now(Outcome::thread_not_found());
        }
        let (reply, hold, extras) = self.next_reply(request);
        self.reply(index, request, reply, hold, extras)
    }

    /// Whether the account at `index` may answer the request: it is in no
    /// thread, it opens one, or it continues a thread whose previous message
    /// this account produced. Only the account that holds a thread can continue
    /// it.
    fn may_continue(&self, request: &RecordedRequest, index: usize) -> bool {
        let Some(Thread::Continue(previous)) = request.thread() else {
            return true;
        };
        let owner = previous
            .as_ref()
            .and_then(|previous| self.threads.get(previous));
        owner.is_some() && owner == self.accounts.get(index).map(|held| &held.id)
    }

    /// The reply of the first rule that matches, which is then used up, or
    /// the default text.
    fn next_reply(&mut self, request: &RecordedRequest) -> (Reply, Option<Hold>, Extras) {
        self.rules
            .iter()
            .position(|rule| rule.matches(request))
            .and_then(|index| self.rules.remove(index))
            .map_or_else(
                || {
                    (
                        Reply::Text(DEFAULT_TEXT.to_owned()),
                        None,
                        Extras::default(),
                    )
                },
                |rule| rule.into_parts(request),
            )
    }

    /// Sends `reply` for the account at `index`, and remembers what it changes:
    /// a spent window, and the message a thread continues from.
    fn reply(
        &mut self,
        index: usize,
        request: &RecordedRequest,
        reply: Reply,
        hold: Option<Hold>,
        extras: Extras,
    ) -> Answer {
        let Some(held) = self.accounts.get_mut(index) else {
            return Answer::now(Outcome::unauthorized());
        };
        let model = request.model();
        let fable = wire::is_fable(model);
        let rejected = match reply {
            Reply::WindowSpent {
                window,
                retry_after,
                resets_at,
            } => held.spend(
                SpentWindow {
                    window,
                    retry_after,
                    resets_at,
                },
                fable,
            ),
            Reply::Text(_)
            | Reply::ToolCall { .. }
            | Reply::RateLimited { .. }
            | Reply::NotRetryable
            | Reply::HeaderlessRateLimit
            | Reply::ServerError { .. }
            | Reply::StreamError { .. }
            | Reply::StallStream
            | Reply::CutStream
            | Reply::Endless
            | Reply::Pings { .. }
            | Reply::Frames { .. }
            | Reply::Json { .. }
            | Reply::Disconnect
            | Reply::Unauthorized
            | Reply::Refused(_) => Vec::new(),
        };
        self.replies += 1;
        let context = ReplyContext {
            quota: held.quota,
            rejected,
            model: model.map(str::to_owned),
            stream: request.wants_stream(),
            // Message and tool IDs are 1-based (`msg_1`, `toolu_1`, ...).
            message_id: format!("msg_{}", self.replies),
            tool_id: format!("toolu_{}", self.replies),
        };
        // Remember which account owns every message produced inside a thread.
        if reply.names_message() && request.thread().is_some() {
            self.threads
                .insert(context.message_id.clone(), held.id.clone());
        }
        let mut outcome = wire::reply(&reply, &context);
        if let Outcome::Send {
            headers,
            frames,
            ending,
            ..
        } = &mut outcome
        {
            headers.extend(extras.headers);
            if let Some(chunks) = extras.cut_after {
                frames.truncate(chunks);
                *ending = Ending::Cut;
            }
        }
        Answer {
            outcome,
            hold,
            pause: extras.pause,
        }
    }

    /// The token endpoint: a refresh, or the code exchange of a sign-in.
    fn token(&mut self, request: &mut RecordedRequest) -> Answer {
        let body = request.json().unwrap_or_default();
        match body.get("grant_type").and_then(Value::as_str) {
            Some("refresh_token") => self.refresh(request, &body),
            Some("authorization_code") => Answer::now(self.exchange(request, &body)),
            Some(_) | None => Answer::now(wire::token_malformed()),
        }
    }

    /// A known refresh token is exchanged for a new pair, and the old pair is
    /// forgotten, unless the test scripted another answer. A grant held at a
    /// gate replaces the pair before it waits, as the real endpoint has
    /// rotated the tokens by the time its reply is on the way.
    fn refresh(&mut self, request: &mut RecordedRequest, body: &Value) -> Answer {
        let Some(sent) = body.get("refresh_token").and_then(Value::as_str) else {
            return Answer::now(wire::token_malformed());
        };
        let Some(held) = self
            .accounts
            .iter_mut()
            .find(|held| held.refresh_token == sent)
        else {
            return Answer::now(wire::token_refused());
        };
        request.account = Some(held.id.clone());
        if held.refresh_refused {
            return Answer::now(wire::token_refused());
        }
        let gate = match held.token_replies.pop_front() {
            Some(TokenAnswer::Reply(TokenReply::Refused)) => {
                held.refresh_refused = true;
                return Answer::now(wire::token_refused());
            }
            Some(TokenAnswer::Reply(TokenReply::RateLimited { retry_after })) => {
                return Answer::now(wire::token_rate_limited(retry_after));
            }
            Some(TokenAnswer::Reply(TokenReply::ServerError { status })) => {
                return Answer::now(wire::token_server_error(status));
            }
            Some(TokenAnswer::Held(gate)) => Some(gate),
            None => None,
        };
        held.replace_tokens();
        Answer {
            outcome: wire::token_granted(&held.access_token, &held.refresh_token, None),
            hold: gate.map(Hold::Gate),
            pause: None,
        }
    }

    /// The code exchange of a sign-in the test approved. The code is spent by
    /// any exchange that names it, as an authorization code is good for one
    /// use (RFC 6749 section 4.1.2).
    fn exchange(&mut self, request: &mut RecordedRequest, body: &Value) -> Outcome {
        let Some(exchange) = Exchange::from_body(body) else {
            return wire::token_malformed();
        };
        let Some(at) = self
            .sign_ins
            .iter()
            .position(|pending| pending.code() == exchange.code)
        else {
            return wire::exchange_refused("code is unknown or already exchanged");
        };
        let pending = self.sign_ins.remove(at);
        request.account = Some(pending.account.clone());
        if let Err(why) = pending.check(&exchange) {
            return wire::exchange_refused(why);
        }
        let Ok(held) = self.account_mut(&pending.account) else {
            return wire::exchange_refused("code is unknown or already exchanged");
        };
        held.replace_tokens();
        let ttl = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .unwrap_or(28_800);
        wire::token_granted_with_ttl(
            &held.access_token,
            &held.refresh_token,
            held.profile.as_ref(),
            ttl,
        )
    }

    /// The profile of the account whose access token the request carries,
    /// or the failure the test scripted for it, held at a gate when the test
    /// said so.
    fn profile(&mut self, request: &mut RecordedRequest) -> Answer {
        let index = self.index_by_access_token(request);
        let Some(held) = index.and_then(|index| self.accounts.get_mut(index)) else {
            return Answer::now(wire::profile_unauthorized());
        };
        request.account = Some(held.id.clone());
        if held.revoked {
            return Answer::now(wire::profile_unauthorized());
        }
        let (scripted, gate) = match held.profile_replies.pop_front() {
            Some(ProfileAnswer::Reply(reply)) => (Some(reply), None),
            Some(ProfileAnswer::Held(gate)) => (None, Some(gate)),
            None => (None, None),
        };
        let outcome = match (scripted, &held.profile) {
            (Some(ProfileReply::Forbidden), _) => wire::profile_forbidden(),
            (Some(ProfileReply::ServerError { status }), _) => wire::profile_server_error(status),
            (None, Some(profile)) => wire::profile(profile),
            (None, None) => Outcome::not_found(),
        };
        Answer {
            outcome,
            hold: gate.map(Hold::Gate),
            pause: None,
        }
    }

    /// `GET /api/oauth/usage`: returns the scripted JSON payload for the account
    /// (or derives a default one from `held.quota`), rejecting unknown or revoked
    /// access tokens with 401.
    fn usage(&mut self, request: &mut RecordedRequest) -> Answer {
        let index = self.index_by_access_token(request);
        let Some(held) = index.and_then(|index| self.accounts.get(index)) else {
            return Answer::now(wire::profile_unauthorized());
        };
        request.account = Some(held.id.clone());
        if held.revoked {
            return Answer::now(wire::profile_unauthorized());
        }
        let body = if let Some(custom) = &held.usage {
            custom.to_string()
        } else {
            let mut map = serde_json::Map::new();
            if let Some(u) = held.quota.five_hour {
                map.insert(
                    "five_hour".to_owned(),
                    serde_json::json!({
                        "utilization": u.utilization * 100.0,
                        "resets_at": u.resets_at,
                    }),
                );
            }
            if let Some(u) = held.quota.weekly {
                map.insert(
                    "seven_day".to_owned(),
                    serde_json::json!({
                        "utilization": u.utilization * 100.0,
                        "resets_at": u.resets_at,
                    }),
                );
            }
            if let Some(u) = held.quota.fable_weekly {
                map.insert(
                    "seven_day_fable".to_owned(),
                    serde_json::json!({
                        "utilization": u.utilization * 100.0,
                        "resets_at": u.resets_at,
                    }),
                );
            }
            Value::Object(map).to_string()
        };
        Answer::now(Outcome::json_ok(body))
    }
}
