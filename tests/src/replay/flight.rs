//! Stepwise state machine driving one client request through `tug-domain`.
//!
//! Splits the core request lifecycle into discrete steps so concurrent requests
//! can interleave on a shared synthetic clock: `open` registers the
//! conversation, `decide` selects an account, the token step refreshes expiring
//! credentials, `admit` acquires a storm-ramp slot, `learn` ingests the
//! recorded upstream head and completion, and `close` releases conversation
//! state.

use std::time::Duration;

use tug_domain::{
    AccountId, Admit, Answer, Attempt, ConversationKey, MessageId, Next, NotRenewed, Outcome, Pool,
    Provider, Receipt, Reply, Request, Sent, SessionId, Text, Thread, Time, WaitKind, admit, close,
    decide, learn, note_message, open,
};
use tug_testkit::AccountId as Named;

use crate::client::Ending;
use crate::error::{Error, invalid};
use crate::fixture::{FakeAnswer, SavedLine};
use crate::replay::provider;
use crate::replay::start::{Start, Store, model};
use crate::replay::tokens::Tokens;
use crate::replay::{Divergence, Halt};
use crate::script;
use crate::table::{Call, Endpoint, Exchange, RequestMeta, Row, Shape};

/// Synthetic duration of one upstream HTTP call on the replay clock.
const CALL: Duration = Duration::from_millis(10);

/// What every request of a part shares: the pool, the clock, and what stands
/// in for the core around the domain.
#[derive(Debug)]
pub(crate) struct World {
    pub(crate) pool: Pool,
    pub(crate) clock: Time,
    pub(crate) t0: Time,
    pub(crate) start: Start,
    pub(crate) store: Store,
    pub(crate) tokens: Tokens,
    /// Whether the last step changed the pool, which wakes the requests that
    /// wait on a change.
    pub(crate) changed: bool,
}

impl World {
    /// Saves `changes` in the store, and notes that the pool changed when
    /// they say so.
    fn keep(&mut self, changes: tug_domain::Changes) -> Result<(), Error> {
        if !changes.records.is_empty() || !changes.events.is_empty() {
            self.changed = true;
        }
        self.store.apply(&changes.records)
    }
}

/// Where a request is in the loop.
#[derive(Debug)]
enum Stage {
    /// Call `decide`.
    Choose,
    /// The token step on `account`: a refresh when the token is near its
    /// end, or a forced one after a 401.
    Token { account: AccountId, forced: bool },
    /// The refresh's reply has come back.
    Renewed {
        account: AccountId,
        forced: bool,
        renewed: bool,
    },
    /// Call `admit` on `account`.
    Admit { account: AccountId },
    /// The upstream call `call` went out with `sent`, and its head comes
    /// back when the request is next ready.
    Upstream { sent: Sent, call: usize },
    /// The client has its answer.
    Over(Answered),
}

/// What the client got.
#[derive(Debug)]
enum Answered {
    /// Upstream's reply, as it came.
    Relayed { status: u16 },
    /// The pool's own reply.
    Pool(Reply),
}

/// One request on its way.
#[derive(Debug)]
pub(crate) struct Flight<'f> {
    number: usize,
    asked: &'f script::Request,
    line: &'f SavedLine,
    request: Request,
    key: ConversationKey,
    attempt: Attempt,
    calls: Vec<Call>,
    stage: Stage,
    ready: Time,
    /// Whether the wait it is in ends early when the pool changes.
    wakes: bool,
}

impl<'f> Flight<'f> {
    /// Request `number` of the part, `asked` as the script sent it, opened at
    /// the world's clock. `line` is what the recorded table recorded for it,
    /// whose answers the request's calls are fed.
    pub(crate) fn open(
        world: &mut World,
        number: usize,
        asked: &'f script::Request,
        line: &'f SavedLine,
    ) -> Result<Flight<'f>, Error> {
        let (thread, advisor) = match asked.shape() {
            Shape::Plain => (Thread::None, None),
            Shape::Advisor { model: advisor } => (Thread::None, Some(model(advisor)?)),
            Shape::ThreadCreate => (Thread::Create, None),
            Shape::ThreadContinue { follows } => (Thread::Continue(message(*follows)?), None),
        };
        let session = SessionId::try_from(asked.session())
            .map_err(|error| invalid("a session", error.to_string()))?;
        // The digest of the opening message only groups a session's
        // conversations for the session list, and the harness sends one
        // conversation in each session, so none is computed here.
        let key = open(&mut world.pool, &session, &thread, None, world.clock);
        let request = Request {
            provider: Provider::Anthropic,
            model: Some(model(asked.model())?),
            advisor,
            conversation: Some(key.clone()),
            launch: None,
            profile: None,
            role: tug_domain::Role::Main,
            completion: true,
        };
        Ok(Flight {
            number,
            asked,
            line,
            request,
            key,
            attempt: Attempt::new(world.pool.settings()),
            calls: Vec::new(),
            stage: Stage::Choose,
            ready: world.clock,
            wakes: false,
        })
    }

    /// When the request is next ready, or `None` once it is over.
    pub(crate) fn ready(&self) -> Option<Time> {
        match self.stage {
            Stage::Over(_) => None,
            Stage::Choose
            | Stage::Token { .. }
            | Stage::Renewed { .. }
            | Stage::Admit { .. }
            | Stage::Upstream { .. } => Some(self.ready),
        }
    }

    /// Ends a wait that a change to the pool ends, at `now`.
    pub(crate) fn wake(&mut self, now: Time) {
        if self.wakes && self.ready > now {
            self.ready = now;
            self.wakes = false;
        }
    }

    /// The account whose head this request waits for, while its call is out.
    pub(crate) fn waiting_on(&self) -> Option<AccountId> {
        match &self.stage {
            Stage::Upstream { sent, .. } => Some(sent.account()),
            Stage::Choose
            | Stage::Token { .. }
            | Stage::Renewed { .. }
            | Stage::Admit { .. }
            | Stage::Over(_) => None,
        }
    }

    /// Takes the next step at the world's clock.
    pub(crate) fn step(&mut self, world: &mut World) -> Result<(), Halt> {
        let now = world.clock;
        // Each handler sets the next stage. Taking ownership moves any in-flight
        // `Sent` token cleanly into the response-head handler.
        match std::mem::replace(&mut self.stage, Stage::Choose) {
            Stage::Choose => self.choose(world, now),
            Stage::Token { account, forced } => self.token(world, account, forced, now),
            Stage::Renewed {
                account,
                forced,
                renewed,
            } => self.renewed(world, account, forced, renewed, now),
            Stage::Admit { account } => self.admit(world, account, now),
            Stage::Upstream { sent, call } => self.head(world, sent, call, now),
            Stage::Over(answered) => {
                self.stage = Stage::Over(answered);
                Ok(())
            }
        }
    }

    /// Goes on to `stage` at `now`.
    fn go(&mut self, stage: Stage, now: Time) {
        self.stage = stage;
        self.ready = now;
        self.wakes = false;
    }

    /// Waits for `until` before `stage`, or less when `wakes` and the pool
    /// changes first.
    fn sleep(&mut self, stage: Stage, until: Time, wakes: bool) {
        self.stage = stage;
        self.ready = until;
        self.wakes = wakes;
    }

    /// Runs `decide` on the pool.
    ///
    /// Hold waits wake early when the pool changes, while inline cooldown waits
    /// run to completion so the request does not re-enter without a remaining
    /// inline retry budget.
    fn choose(&mut self, world: &mut World, now: Time) -> Result<(), Halt> {
        let (decision, changes) = decide(&mut world.pool, &self.request, &mut self.attempt, now);
        world.keep(changes)?;
        match decision.answer {
            Answer::Serve(serve) => {
                let token = Stage::Token {
                    account: serve.account,
                    forced: false,
                };
                self.go(token, now);
            }
            Answer::Wait { until, kind } => {
                let wakes = match kind {
                    WaitKind::Hold => true,
                    WaitKind::Inline => false,
                };
                self.sleep(Stage::Choose, until, wakes);
            }
            Answer::Refuse(reply) => self.finish(world, Answered::Pool(reply), now),
        }
        Ok(())
    }

    /// The token step: the core refreshes a token with under five minutes
    /// left before the call, and forces one after a 401. A token that is
    /// fine goes straight to `admit`.
    fn token(
        &mut self,
        world: &mut World,
        account: AccountId,
        forced: bool,
        now: Time,
    ) -> Result<(), Halt> {
        if !forced && !world.tokens.due(account, now) {
            self.go(Stage::Admit { account }, now);
            return Ok(());
        }
        let renewed = world.tokens.refresh(account, now);
        let status = if renewed { 200 } else { 400 };
        self.call(world, Endpoint::Token, account, Some(status))?;
        let stage = Stage::Renewed {
            account,
            forced,
            renewed,
        };
        self.sleep(stage, now + CALL, false);
        Ok(())
    }

    /// After a refresh: on to `admit`, or after a forced one back to
    /// `decide`. A refused grant is `learn(NotRenewed)`.
    fn renewed(
        &mut self,
        world: &mut World,
        account: AccountId,
        forced: bool,
        renewed: bool,
        now: Time,
    ) -> Result<(), Halt> {
        if renewed {
            let next = if forced {
                Stage::Choose
            } else {
                Stage::Admit { account }
            };
            self.go(next, now);
            return Ok(());
        }
        // The fake refuses grants with `invalid_grant`. Its error text does not
        // affect routing decisions.
        let detail = Text::new("invalid_grant").ok_or_else(|| invalid("a detail", "empty"))?;
        let cause = NotRenewed::GrantRefused { detail };
        let outcome = Outcome::NotRenewed { account, cause };
        let (next, changes) = learn(
            &mut world.pool,
            &self.request,
            &mut self.attempt,
            outcome,
            now,
        );
        world.keep(changes)?;
        self.follow(world, next, None, now)
    }

    /// `admit`. A wait for a slot ends early when the pool changes, such as
    /// when another request's head frees one.
    fn admit(&mut self, world: &mut World, account: AccountId, now: Time) -> Result<(), Halt> {
        let (admitted, changes) = admit(
            &mut world.pool,
            &self.request,
            &mut self.attempt,
            account,
            now,
        );
        world.keep(changes)?;
        match admitted {
            Admit::Go(sent) => {
                let call = self.call(world, Endpoint::Messages, account, None)?;
                self.sleep(Stage::Upstream { sent, call }, now + CALL, false);
            }
            Admit::Wait { until } => self.sleep(Stage::Admit { account }, until, true),
            Admit::Choose => self.go(Stage::Choose, now),
        }
        Ok(())
    }

    /// The head of call `call` has come back: `learn` reads the recorded
    /// answer as the head, which gives back the call's slot.
    fn head(&mut self, world: &mut World, sent: Sent, call: usize, now: Time) -> Result<(), Halt> {
        let answer = self.answer(call)?;
        let status = answer.status();
        let head = provider::head(answer, world.t0)?;
        let outcome = Outcome::Head { sent, head };
        let (next, changes) = learn(
            &mut world.pool,
            &self.request,
            &mut self.attempt,
            outcome,
            now,
        );
        world.keep(changes)?;
        // The head frees the request's slot.
        world.changed = true;
        self.follow(world, next, status, now)
    }

    /// What `learn` said to do next. `status` is that of the reply, when the
    /// outcome was a head.
    fn follow(
        &mut self,
        world: &mut World,
        next: Next,
        status: Option<u16>,
        now: Time,
    ) -> Result<(), Halt> {
        match next {
            Next::Relay(receipt) => self.relay(world, receipt, status, now)?,
            Next::Choose { after } => {
                let until = now + after.unwrap_or_default();
                self.sleep(Stage::Choose, until, false);
            }
            Next::Renew { account } => {
                let token = Stage::Token {
                    account,
                    forced: true,
                };
                self.go(token, now);
            }
            Next::Answer(reply) => self.finish(world, Answered::Pool(reply), now),
            Next::Done | Next::RelayOnClientCredential | Next::Cut => {
                return Err(Halt::from(Error::Script {
                    detail: format!(
                        "request {} gets {next:?}, a step the twelve runs never take and the \
                         replay does not model",
                        self.number
                    ),
                }));
            }
        }
        Ok(())
    }

    /// Upstream's reply goes to the client. A whole 2xx is reported as
    /// `Completed`, with the receipt the relay handed back, and a thread's
    /// reply files the message it produced, so a `continue` naming it finds
    /// its conversation.
    fn relay(
        &mut self,
        world: &mut World,
        receipt: Receipt,
        status: Option<u16>,
        now: Time,
    ) -> Result<(), Halt> {
        let Some(status) = status else {
            return Err(Halt::from(Error::Script {
                detail: format!("request {} relays a reply it never got", self.number),
            }));
        };
        if (200..300).contains(&status) {
            let outcome = Outcome::Completed { receipt };
            let (_, changes) = learn(
                &mut world.pool,
                &self.request,
                &mut self.attempt,
                outcome,
                now,
            );
            world.keep(changes)?;
            self.note_thread(world, now)?;
        }
        self.finish(world, Answered::Relayed { status }, now);
        Ok(())
    }

    /// Files the message a thread request's reply produced, after the one a
    /// `continue` followed.
    fn note_thread(&self, world: &mut World, now: Time) -> Result<(), Error> {
        let follows = match self.asked.shape() {
            Shape::Plain | Shape::Advisor { .. } => return Ok(()),
            Shape::ThreadCreate => None,
            Shape::ThreadContinue { follows } => Some(message(*follows)?),
        };
        let produced = message(self.number)?;
        note_message(&mut world.pool, &self.key, produced, follows.as_ref(), now);
        Ok(())
    }

    /// The request is answered: its conversation is closed.
    fn finish(&mut self, world: &mut World, answered: Answered, now: Time) {
        close(&mut world.pool, &self.key, now);
        self.go(Stage::Over(answered), now);
    }

    /// The recorded answer to call `call`.
    fn answer(&self, call: usize) -> Result<&'f FakeAnswer, Error> {
        self.line.answers().get(call).ok_or_else(|| Error::Script {
            detail: format!(
                "request {} has no recorded answer {}",
                self.number,
                call + 1
            ),
        })
    }

    /// The request's next call goes to `endpoint` on `account`. The recorded
    /// call at the same place must be the same one, or the table has no answer
    /// to feed it and the replay parts here. The status is `status` for a
    /// refresh, which the replay models, and the recorded answer's for a
    /// message.
    fn call(
        &mut self,
        world: &World,
        endpoint: Endpoint,
        account: AccountId,
        status: Option<u16>,
    ) -> Result<usize, Halt> {
        let index = self.calls.len();
        let name = world.start.name(account)?;
        let recorded = self.exchange()?.calls().get(index);
        let same = recorded.is_some_and(|call| {
            *call.endpoint() == endpoint && call.account().map(Named::as_str) == Some(name)
        });
        if !same {
            return Err(Halt::Diverged(self.divergence(index, &endpoint, name)?));
        }
        let status = match status {
            Some(status) => Some(status),
            None => self.answer(index)?.status(),
        };
        self.calls
            .push(Call::new(endpoint, Some(Named::new(name)), status));
        Ok(index)
    }

    /// The recorded row for this request.
    fn exchange(&self) -> Result<&'f Exchange, Error> {
        match self.line.row() {
            Row::Request(exchange) => Ok(exchange),
            Row::CurrentAccount { .. } => Err(Error::Script {
                detail: format!("the table's line for request {} is no request", self.number),
            }),
        }
    }

    /// Where the domain's call `index` diverges from the recorded table.
    fn divergence(
        &self,
        index: usize,
        endpoint: &Endpoint,
        name: &str,
    ) -> Result<Divergence, Error> {
        let exchange = self.exchange()?;
        let expected = match exchange.calls().get(index) {
            Some(call) => {
                let what = described_call(call.endpoint(), call.account().map(Named::as_str));
                let status = call
                    .status()
                    .map_or_else(|| "no head".to_owned(), |status| status.to_string());
                format!("{what}, which answered {status}")
            }
            None => format!(
                "made no call {} and answered the client {}",
                index + 1,
                exchange.status()
            ),
        };
        Ok(Divergence {
            request: self.number,
            call: index + 1,
            expected,
            domain: described_call(endpoint, Some(name)),
        })
    }

    /// The row the request makes, once it is over, with resets counted from
    /// `t0`.
    pub(crate) fn into_row(self, t0: Time) -> Result<Row, Error> {
        let Stage::Over(answered) = &self.stage else {
            return Err(Error::Script {
                detail: format!("request {} never got an answer", self.number),
            });
        };
        let (status, ending, error) = match answered {
            Answered::Relayed { status } => {
                let ending = if (200..300).contains(status) {
                    Ending::MessageStop
                } else {
                    Ending::Neither
                };
                (*status, ending, provider::relayed_error(*status)?)
            }
            Answered::Pool(reply) => {
                let (status, error) = provider::pool_reply(reply, t0)?;
                (status, Ending::Neither, Some(error))
            }
        };
        let meta = RequestMeta {
            number: self.number,
            session: self.asked.session(),
            model: self.asked.model(),
            shape: self.asked.shape(),
        };
        let exchange = Exchange::replayed(&meta, status, ending, self.calls, error);
        Ok(Row::Request(exchange))
    }
}

/// Formats one upstream call as a readable phrase for divergence reports.
fn described_call(endpoint: &Endpoint, account: Option<&str>) -> String {
    let account = account.unwrap_or("an unknown account");
    match endpoint {
        Endpoint::Messages => format!("sent it to `{account}`"),
        Endpoint::Token => format!("refreshed `{account}`'s token"),
        Endpoint::Other { method, path } => format!("called {method} {path} on `{account}`"),
    }
}

/// Builds the synthetic message ID produced for request `number` during replay.
fn message(number: usize) -> Result<MessageId, Error> {
    MessageId::try_from(format!("msg_{number}").as_str())
        .map_err(|error| invalid("a message ID", error.to_string()))
}
