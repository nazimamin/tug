//! Scripted traffic runner executing [`Step`] lists against a proxy [`Route`].
//!
//! A [`Run`] plays client requests (sequentially or concurrently) and fake
//! upstream mutations against a proxy forwarding to a [`Bench`], recording one
//! [`Line`] per request or current-account query.
//!
//! Steps requiring direct proxy control ([`Step::Restart`] and
//! [`Step::ReadCurrentAccount`]) yield a [`Pause`] handled by
//! [`proxy::play`](crate::proxy::play).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tug_testkit::{AccountId, FakeAnthropic, Quota, Rule};

use crate::bench::{Bench, RecordedCall};
use crate::client::{self, Body, ClientRequest, Reply, Route};
use crate::error::Error;
use crate::table::{self, ExchangeSpan, Line, RequestMeta, Shape, Table};

/// Ordered sequence of script steps.
pub type Script = Vec<Step>;

/// Single action executed by a [`Run`].
#[derive(Clone, Debug)]
pub enum Step {
    /// Sends one client request and waits for its full response before continuing.
    Send(Request),
    /// Sends multiple client requests concurrently, recording rows in input order.
    ///
    /// Upstream calls are correlated via the harness request header, so only
    /// message calls are attributed per request (token refreshes lack the header).
    SendAtOnce(Vec<Request>),
    /// Sets the fake upstream quota reported for `account` on subsequent replies.
    SetQuota {
        /// Account whose quota is updated.
        account: AccountId,
        /// Replacement quota headers to report.
        quota: Quota,
    },
    /// Appends a scripted [`Rule`] to the fake upstream.
    Script(Rule),
    /// Runs an arbitrary callback against the fake upstream.
    OnFake(FakeCall),
    /// Sleeps for a fixed duration.
    Wait(Duration),
    /// Sleeps until the wall clock reaches `unix_secs` (immediate if already past).
    WaitUntil {
        /// Target Unix timestamp in seconds.
        unix_secs: u64,
    },
    /// Fails the run if the wall clock has already reached `unix_secs`.
    ///
    /// Guards timing-sensitive steps so a slow start fails instead of recording
    /// a different execution path.
    NoLaterThan {
        /// Deadline Unix timestamp in seconds.
        unix_secs: u64,
    },
    /// Gracefully stops and restarts the proxy on its existing state files.
    Restart,
    /// Queries the proxy's active account and records a [`Row::CurrentAccount`](crate::Row::CurrentAccount).
    ReadCurrentAccount,
}

/// One request of a script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    session: String,
    model: String,
    shape: Shape,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opening: Option<String>,
}

impl Request {
    /// A request on `session` for `model`, whose one user message is `the
    /// conversation of <session>`, so that each session is one conversation:
    /// Tug keys a conversation on how its requests start.
    pub fn new(session: &str, model: &str) -> Self {
        Self {
            session: session.to_owned(),
            model: model.to_owned(),
            shape: Shape::Plain,
            opening: None,
        }
    }

    /// The request with `text` as its user message in place of the default.
    #[must_use]
    pub fn opening(mut self, text: &str) -> Self {
        self.opening = Some(text.to_owned());
        self
    }

    /// The request with an advisor tool that names `model`.
    #[must_use]
    pub fn with_advisor(mut self, model: &str) -> Self {
        self.shape = Shape::Advisor {
            model: model.to_owned(),
        };
        self
    }

    /// The request as a message-thread `create`.
    #[must_use]
    pub fn thread_create(mut self) -> Self {
        self.shape = Shape::ThreadCreate;
        self
    }

    /// The request as a message-thread `continue` after the reply to the
    /// request numbered `follows` in this run, which must have carried a
    /// message ID.
    #[must_use]
    pub fn thread_continue(mut self, follows: usize) -> Self {
        self.shape = Shape::ThreadContinue { follows };
        self
    }

    /// The `x-claude-code-session-id` it carries.
    pub fn session(&self) -> &str {
        &self.session
    }

    /// The `model` its body names.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// What else its body asks for.
    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    fn text(&self) -> String {
        self.opening
            .clone()
            .unwrap_or_else(|| format!("the conversation of {}", self.session))
    }
}

/// What a [`FakeCall`] does with the fake.
type OnFakeFn = dyn Fn(&FakeAnthropic) -> Result<(), tug_testkit::Error> + Send + Sync;

/// A call on the fake, for [`Step::OnFake`].
#[derive(Clone)]
pub struct FakeCall {
    label: &'static str,
    call: Arc<OnFakeFn>,
}

impl FakeCall {
    /// `call`, named `label` where a script is printed.
    pub fn new(
        label: &'static str,
        call: impl Fn(&FakeAnthropic) -> Result<(), tug_testkit::Error> + Send + Sync + 'static,
    ) -> Self {
        Self {
            label,
            call: Arc::new(call),
        }
    }
}

impl fmt::Debug for FakeCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FakeCall").field(&self.label).finish()
    }
}

/// Why a run stopped playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Pause {
    /// Every step has been played.
    Finished,
    /// The next step is [`Step::Restart`]: the driver restarts the proxy and
    /// plays on.
    Restart,
    /// The next step is [`Step::ReadCurrentAccount`]: the driver reads the
    /// account and hands it to [`Run::record_current_account`].
    ReadCurrentAccount,
}

/// A script being played.
#[derive(Debug)]
pub struct Run<'s> {
    script: &'s [Step],
    next: usize,
    epoch: Instant,
    lines: Vec<Line>,
    batches: Vec<Vec<usize>>,
    requests: usize,
    message_ids: HashMap<usize, String>,
}

impl<'s> Run<'s> {
    /// A run of `script` that starts now. Every time in its table is counted
    /// from this moment.
    pub fn new(script: &'s [Step]) -> Self {
        Self {
            script,
            next: 0,
            epoch: Instant::now(),
            lines: Vec::new(),
            batches: Vec::new(),
            requests: 0,
            message_ids: HashMap::new(),
        }
    }

    /// Plays steps through the proxy at `route`, which forwards to `bench`,
    /// until the script ends or a step needs the proxy's own hands.
    pub async fn play(&mut self, route: &Route, bench: &Bench) -> Result<Pause, Error> {
        while let Some(step) = self.script.get(self.next) {
            self.next += 1;
            if let Some(pause) = self.step(step, route, bench).await? {
                return Ok(pause);
            }
        }
        Ok(Pause::Finished)
    }

    /// Records what the proxy named as its current account, after
    /// [`Pause::ReadCurrentAccount`].
    pub fn record_current_account(&mut self, account: Option<AccountId>) {
        let at = self.epoch.elapsed();
        self.lines.push(table::current_account_line(account, at));
    }

    /// The table so far.
    pub fn into_table(self) -> Table {
        Table::new(self.lines, self.batches)
    }

    async fn step(
        &mut self,
        step: &Step,
        route: &Route,
        bench: &Bench,
    ) -> Result<Option<Pause>, Error> {
        match step {
            Step::Send(request) => {
                let line = self.send(route, bench, request).await?;
                self.lines.push(line);
            }
            Step::SendAtOnce(requests) => {
                let lines = self.send_at_once(route, bench, requests).await?;
                self.lines.extend(lines);
            }
            Step::SetQuota { account, quota } => {
                bench
                    .fake()
                    .set_quota(account, *quota)
                    .map_err(Error::Fake)?;
            }
            Step::Script(rule) => bench.fake().script(rule.clone()),
            Step::OnFake(call) => (call.call)(bench.fake()).map_err(Error::Fake)?,
            Step::Wait(duration) => tokio::time::sleep(*duration).await,
            Step::WaitUntil { unix_secs } => wait_until(*unix_secs).await,
            Step::NoLaterThan { unix_secs } => no_later_than(*unix_secs)?,
            Step::Restart => return Ok(Some(Pause::Restart)),
            Step::ReadCurrentAccount => return Ok(Some(Pause::ReadCurrentAccount)),
        }
        Ok(None)
    }

    /// Numbers the next request and builds what the client sends.
    fn prepare(&mut self, request: &Request) -> Result<(usize, ClientRequest), Error> {
        self.requests += 1;
        let number = self.requests;
        let body = match &request.shape {
            Shape::Plain => Body::Plain {
                text: request.text(),
            },
            Shape::Advisor { model } => Body::Advisor {
                text: request.text(),
                model: model.clone(),
            },
            Shape::ThreadCreate => Body::ThreadCreate {
                text: request.text(),
            },
            Shape::ThreadContinue { follows } => Body::ThreadContinue {
                previous_message_id: self.message_ids.get(follows).cloned().ok_or_else(|| {
                    Error::Script {
                        detail: format!(
                            "request {number} continues the thread of request {follows}, \
                             whose reply carried no message ID"
                        ),
                    }
                })?,
            },
        };
        let client = ClientRequest::new(&request.session, &request.model, body).tagged(number);
        Ok((number, client))
    }

    /// One request alone. Every call the bench saw while it was out is its.
    async fn send(
        &mut self,
        route: &Route,
        bench: &Bench,
        request: &Request,
    ) -> Result<Line, Error> {
        let (number, client) = self.prepare(request)?;
        let before = bench.call_count();
        let sent = Instant::now();
        let reply = client::send_message(route, &client).await?;
        let finished = Instant::now();
        let calls = bench.calls_from(before);
        self.finish(number, request, &reply, &calls, sent, finished)
    }

    /// Several requests at once. Each one's calls are those that carried its
    /// number.
    async fn send_at_once(
        &mut self,
        route: &Route,
        bench: &Bench,
        requests: &[Request],
    ) -> Result<Vec<Line>, Error> {
        let before = bench.call_count();
        let mut prepared = Vec::with_capacity(requests.len());
        for request in requests {
            prepared.push(self.prepare(request)?);
        }
        self.batches
            .push(prepared.iter().map(|(number, _)| *number).collect());
        let mut running = JoinSet::new();
        for (number, client) in &prepared {
            let (number, client, route) = (*number, client.clone(), route.clone());
            running.spawn(async move {
                let sent = Instant::now();
                let reply = client::send_message(&route, &client).await;
                (number, sent, reply, Instant::now())
            });
        }
        let mut done = HashMap::new();
        while let Some(joined) = running.join_next().await {
            let (number, sent, reply, finished) = joined.map_err(|error| Error::Script {
                detail: format!("a request sent at once did not finish: {error}"),
            })?;
            done.insert(number, (sent, reply?, finished));
        }
        let calls = bench.calls_from(before);
        let mut lines = Vec::with_capacity(requests.len());
        for (request, (number, _)) in requests.iter().zip(&prepared) {
            let (sent, reply, finished) = done.remove(number).ok_or_else(|| Error::Script {
                detail: format!("request {number} sent at once has no reply"),
            })?;
            let own: Vec<RecordedCall> = calls
                .iter()
                .filter(|call| call.request() == Some(*number))
                .cloned()
                .collect();
            lines.push(self.finish(*number, request, &reply, &own, sent, finished)?);
        }
        Ok(lines)
    }

    fn finish(
        &mut self,
        number: usize,
        request: &Request,
        reply: &Reply,
        calls: &[RecordedCall],
        sent: Instant,
        finished: Instant,
    ) -> Result<Line, Error> {
        if let Some(id) = reply.message_id() {
            self.message_ids.insert(number, id);
        }
        let meta = RequestMeta {
            number,
            session: &request.session,
            model: &request.model,
            shape: &request.shape,
        };
        let span = ExchangeSpan {
            epoch: self.epoch,
            sent,
            finished,
        };
        table::request_line(&meta, reply, calls, span)
    }
}

/// Plays `script` from start to end through the proxy at `route`, which
/// forwards to `bench`. A script that restarts the proxy or reads its current
/// account is refused here: it is played by [`proxy::play`](crate::proxy::play).
pub async fn run(route: &Route, bench: &Bench, script: &[Step]) -> Result<Table, Error> {
    let mut run = Run::new(script);
    match run.play(route, bench).await? {
        Pause::Finished => Ok(run.into_table()),
        Pause::Restart | Pause::ReadCurrentAccount => Err(Error::Script {
            detail: "it takes a step only the proxy's own driver can take".to_owned(),
        }),
    }
}

fn no_later_than(unix_secs: u64) -> Result<(), Error> {
    let deadline = UNIX_EPOCH + Duration::from_secs(unix_secs);
    match SystemTime::now().duration_since(deadline) {
        Ok(late) => Err(Error::Script {
            detail: format!(
                "a step meant to run before a moment in the script ran {late:?} after it; \
                 the proxy or the machine was too slow, and the run would not record what \
                 its script describes"
            ),
        }),
        Err(_) => Ok(()),
    }
}

async fn wait_until(unix_secs: u64) {
    let target = UNIX_EPOCH + Duration::from_secs(unix_secs);
    if let Ok(left) = target.duration_since(SystemTime::now()) {
        tokio::time::sleep(left).await;
    }
}

/// Prints `table` for a reader.
pub fn print_table(table: &Table) {
    print!("{table}");
}
