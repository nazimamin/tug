//! Local fake provider servers and test utilities for Tug.
//!
//! This crate is test-only support code. It must never become a normal
//! dependency of a crate that Tug ships, and none of its servers open outbound
//! connections to real providers.
//!
//! # Fake servers
//!
//! - [`FakeAnthropic`]: loopback stand-in for the Anthropic Messages, OAuth
//!   token, profile, and usage endpoints. Start it with
//!   accounts, configure quotas, script per-request [`Rule`]s, point the proxy
//!   at [`FakeAnthropic::base_url`], and inspect [`FakeAnthropic::requests`].
//! - [`FakeCodex`]: loopback stand-in for ChatGPT Codex endpoints and OAuth
//!   token refresh, paired with [`codex_id_token`] for synthetic JWTs.
//! - [`FakeCallback`]: loopback stand-in for `callback.net` OAuth2 and
//!   credential-sync endpoints.
//! - `Server` (behind the optional `server` feature): runs `tug serve` in the
//!   test process against an isolated temporary directory and exposes its
//!   control API through `tug-client`.
//!
//! # Example
//!
//! ```no_run
//! # async fn example() -> Result<(), tug_testkit::Error> {
//! use tug_testkit::{Account, FakeAnthropic, Quota, Reply, Rule, Usage, Window};
//!
//! let a = Account::new("a");
//! let fake = FakeAnthropic::start(vec![a.clone(), Account::new("b")]).await?;
//! let weekly = Usage { utilization: 0.4, resets_at: 1_800_000_000 };
//! fake.set_quota(&a.id, Quota { weekly: Some(weekly), ..Quota::default() })?;
//! // The next request for `a` is refused as a spent weekly window. From then
//! // on `a` reads weekly utilization 1 resetting at 1_800_000_000, and every
//! // request on it gets the same refusal until the test sets its quota again.
//! fake.script(Rule::for_account(&a.id, Reply::WindowSpent {
//!     window: Window::Weekly,
//!     retry_after: 60,
//!     resets_at: 1_800_000_000,
//! }));
//! // ... send traffic through the program under test ...
//! let served_by: Vec<_> = fake.requests().into_iter().map(|r| r.account).collect();
//! # Ok(())
//! # }
//! ```
//!
//! # Scripting and timing controls
//!
//! Beyond quota headers, [`FakeAnthropic`] supports scripting 401 and account
//! refusals ([`Reply::Unauthorized`], [`Reply::Refused`]), access-token
//! revocation ([`FakeAnthropic::revoke_access_token`]), token-refresh replies
//! and gates ([`FakeAnthropic::script_token`], [`FakeAnthropic::hold_token`]),
//! profile errors and gates ([`FakeAnthropic::script_profile`],
//! [`FakeAnthropic::hold_profile`]), and response delays or gates
//! ([`Rule::delayed`], [`Rule::held_by`], [`Rule::paused_after`]).
//!
//! Streamed replies can stall ([`Reply::StallStream`]), drop mid-body
//! ([`Reply::CutStream`]), stream indefinitely to test back-pressure
//! ([`Reply::Endless`] with [`FakeAnthropic::streamed`]), emit timestamped
//! pings ([`Reply::Pings`]), or send custom chunks and headers
//! ([`Reply::Frames`], [`Reply::Json`], [`Rule::with_header`]).
//!
//! Every [`RecordedRequest`] timestamps head arrival, full arrival, and reply
//! header dispatch relative to [`FakeAnthropic::started`]. Use
//! [`FakeAnthropic::connections`] to inspect active sockets,
//! [`FakeAnthropic::take_requests`] to drain large request logs,
//! [`FakeAnthropic::authorize`] to simulate browser OAuth approval, and
//! [`FakeAnthropic::start_with_clock`] to advance quota window resets with a
//! [`Clock`].
//!
//! For test determinism, [`Gate`] synchronizes concurrent requests,
//! [`clock_held`] pauses Tokio auto-advance during loopback I/O, and
//! [`LogCapture`] / [`LogLines`] capture thread-local `tracing` output.
//!
//! Note that the real Anthropic API emits additional rate-limit headers
//! (`allowed_warning`, `-representative-claim`, `-reset`,
//! `-fallback-percentage`, `-7d-surpassed-threshold`, and `-overage-*`,
//! captured in `fixtures/anthropic/live-subscription-turn.json`) that Tug does
//! not route on and [`FakeAnthropic`] does not model by default.

mod account;
mod callback;
mod clock;
mod codex;
mod error;
mod gate;
mod log;
mod paused;
mod profile;
mod record;
mod script;
#[cfg(feature = "server")]
mod serve;
mod server;
mod sign_in;
mod state;
mod wire;

pub use account::{Account, AccountId, Quota, Tokens, Usage, Window};
pub use callback::{CallbackRecorded, CallbackRow, FakeCallback};
pub use clock::{Clock, TestClock};
pub use codex::{
    CodexAccount, CodexHeaders, CodexRecorded, CodexReply, CodexWsRecorded, CodexWsTurn, FakeCodex,
    codex_id_token,
};
pub use error::Error;
pub use gate::Gate;
pub use log::{LogCapture, LogLines};
pub use paused::clock_held;
pub use profile::{Plan, Profile};
pub use record::{AGENT_HEADER, RecordedRequest, SESSION_HEADER};
pub use script::{ErrorType, ProfileReply, Refusal, Reply, Rule, TokenReply};
#[cfg(feature = "server")]
pub use serve::{Options, Server};
pub use server::{Connections, FakeAnthropic};
pub use sign_in::Authorization;

/// Collects all data frames from an incoming HTTP body, ignoring frame errors.
pub(crate) async fn read_body(mut body: hyper::body::Incoming) -> Vec<u8> {
    use hyper::body::Body as _;
    let mut out = Vec::new();
    while let Some(frame) =
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
    {
        if let Ok(frame) = frame
            && let Ok(data) = frame.into_data()
        {
            out.extend_from_slice(&data);
        }
    }
    out
}
