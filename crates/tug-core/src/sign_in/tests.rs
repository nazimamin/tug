//! Tests of sign-in, on Tokio's paused clock, against the fake provider's token
//! endpoint and profile on loopback. The fake approves each sign-in where a
//! browser would (`FakeAnthropic::authorize`), and a test visits the listener
//! with a plain HTTP request to the port it was given. The clock is frozen
//! while the sockets work and moved by the test.

mod codex;
mod import;

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Uri};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};
use tug_domain::{Account, AccountId, Health, NotRenewed, Readings, Record, Text, login_lost};
use tug_providers::PasteRefusal;
use tug_testkit::{FakeAnthropic, LogLines, Plan, Profile, ProfileReply};

use super::*;
use crate::event::{Event, Stamped};
use crate::login::{Credential, Source};
use crate::net::{Chunks, Origin, Outgoing};
use crate::save::Save;
use crate::testing::{
    Bench, Disk, Frozen, MINUTE, SECOND, START, Setup, advance_until, ask, freeze, id, lease, ok,
    real_pause, within,
};

/// No storm control: a frozen clock would hold a ramp's steps for good.
const NO_RAMP: &str = "[pool.storm_ramp]\nenabled = false\n";

/// The profile the fake gives its account `name`.
pub(super) fn profile_of(name: &str) -> Profile {
    Profile::new(
        &format!("account-{name}"),
        &format!("{name}@example.com"),
        &format!("org-{name}"),
        &format!("Org {name}"),
    )
    .unwrap()
    .with_plan(Plan::Max)
}

/// A core whose token endpoint and profile are the fake's, with the fake's
/// accounts each given its profile, the clock frozen, every event the core
/// sends from its start, and its saves answered by a stand-in for the store
/// unless the test holds them itself.
pub(super) struct Signing {
    pub(super) bench: Bench,
    pub(super) fake: FakeAnthropic,
    pub(super) events: broadcast::Receiver<Arc<Stamped>>,
    pub(super) disk: Option<Disk>,
    _frozen: Frozen,
}

/// The fake's accounts, and what the test sets on the core it starts.
pub(super) async fn signing(fake: &[&str], setup: impl FnOnce(Setup) -> Setup) -> Signing {
    signing_with(fake, Vec::new(), setup).await
}

/// [`signing`], with `accounts` in the pool from the start.
pub(super) async fn signing_with(
    fake: &[&str],
    accounts: Vec<Account>,
    setup: impl FnOnce(Setup) -> Setup,
) -> Signing {
    let frozen = freeze();
    let fake = with_profiles(fake).await;
    let mut at = signing_on(fake, accounts, setup, frozen);
    at.disk = Some(at.bench.disk());
    at
}

/// [`signing_with`], with the saves left for the test to answer.
pub(super) async fn holding(
    fake: &[&str],
    accounts: Vec<Account>,
    setup: impl FnOnce(Setup) -> Setup,
) -> Signing {
    let frozen = freeze();
    let fake = with_profiles(fake).await;
    signing_on(fake, accounts, setup, frozen)
}

/// A fake with the accounts `names`, each given its profile.
pub(super) async fn with_profiles(names: &[&str]) -> FakeAnthropic {
    let accounts = names.iter().map(|name| tug_testkit::Account::new(name));
    let fake = FakeAnthropic::start(accounts.collect()).await.unwrap();
    for name in names {
        fake.set_profile(&(*name).into(), profile_of(name)).unwrap();
    }
    fake
}

/// A core on `fake`, with its saves left for the test to answer.
pub(super) fn signing_on(
    fake: FakeAnthropic,
    accounts: Vec<Account>,
    setup: impl FnOnce(Setup) -> Setup,
    frozen: Frozen,
) -> Signing {
    let base: Uri = fake.base_url().parse().unwrap();
    let endpoint = format!("{}/v1/oauth/token", fake.base_url());
    let defaults = Setup::new(NO_RAMP, accounts)
        .token_endpoint(endpoint.parse().unwrap())
        .profile_url(tug_providers::profile_url(&base))
        .upstream(Origin::try_from(&base).unwrap());
    let bench = setup(defaults).start();
    let (_, events) = bench.core.subscribe();
    Signing {
        bench,
        fake,
        events,
        disk: None,
        _frozen: frozen,
    }
}

impl Signing {
    /// Starts a browser sign-in, under `name` when given.
    pub(super) async fn browser(&self, name: Option<&str>) -> Started {
        let new = NewSignIn {
            provider: Provider::Anthropic,
            name: name.map(|name| AccountName::new(name).unwrap()),
            method: Method::Browser,
        };
        within(self.bench.core.start_sign_in(new)).await.unwrap()
    }

    /// How sign-in `id` stands now.
    pub(super) fn view(&self, id: SignInId) -> SignInView {
        self.bench.core.sign_in(id).unwrap()
    }

    /// How sign-in `id` ended, once it has, with the clock moved on a tenth
    /// of a second at a time meanwhile.
    pub(super) async fn ended(&self, id: SignInId) -> SignInView {
        let core = self.bench.core.clone();
        advance_until(SECOND / 10, || {
            core.sign_in(id).is_some_and(|view| {
                matches!(
                    view.stage,
                    Stage::SignedIn(_) | Stage::Failed(_) | Stage::Cancelled
                )
            })
        })
        .await;
        self.view(id)
    }

    /// The account a sign-in saved.
    pub(super) async fn signed_in(&self, id: SignInId) -> SignedIn {
        match self.ended(id).await.stage {
            Stage::SignedIn(signed) => *signed,
            other @ (Stage::Waiting { .. }
            | Stage::Finishing(_)
            | Stage::Failed(_)
            | Stage::Cancelled) => panic!("not signed in: {other:?}"),
        }
    }

    /// Why a sign-in failed.
    pub(super) async fn failed(&self, id: SignInId) -> Failure {
        match self.ended(id).await.stage {
            Stage::Failed(failure) => failure,
            other @ (Stage::Waiting { .. }
            | Stage::Finishing(_)
            | Stage::SignedIn(_)
            | Stage::Cancelled) => panic!("not failed: {other:?}"),
        }
    }

    /// Every event sent so far that the test has not read.
    pub(super) fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .map(|stamped| stamped.event.clone())
            .collect()
    }

    /// The requests the fake heard on `path`.
    pub(super) fn heard(&self, path: &str) -> Vec<tug_testkit::RecordedRequest> {
        self.fake
            .requests()
            .into_iter()
            .filter(|request| request.path == path)
            .collect()
    }

    /// The bearer of each profile read the fake heard, in order.
    pub(super) fn profile_bearers(&self) -> Vec<String> {
        self.heard("/api/oauth/profile")
            .iter()
            .filter_map(|request| {
                request
                    .headers
                    .iter()
                    .find(|(name, _)| name == "authorization")
                    .map(|(_, value)| value.trim_start_matches("Bearer ").to_owned())
            })
            .collect()
    }

    /// The refresh token of each refresh the fake heard, in order.
    pub(super) fn refreshes(&self) -> Vec<String> {
        self.heard("/v1/oauth/token")
            .iter()
            .filter_map(|request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
                let token = body.get("refresh_token")?.as_str()?;
                Some(token.to_owned())
            })
            .collect()
    }

    /// The access token the fake's account `name` holds now.
    pub(super) fn access_of(&self, name: &str) -> String {
        self.fake.tokens(&name.into()).unwrap().access
    }

    /// Sends one model request as the pool chooses it, through the core's
    /// connector to the fake, and reports its head. Says which account
    /// served it and the reply's status.
    async fn serve_one(&self) -> (AccountId, u16) {
        let mut flight = self.bench.open(ask(None));
        let lease = lease(within(flight.next()).await);
        let account = lease.account();
        let bearer = format!("Bearer {}", lease.token().expose());
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_str(&bearer).unwrap());
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let body = br#"{"model":"claude-opus-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        let outgoing = Outgoing {
            method: http::Method::POST,
            target: "/v1/messages".parse().unwrap(),
            headers,
            body: Chunks::from(Bytes::from_static(body)),
        };
        let reply = within(
            self.bench
                .core
                .net()
                .send(crate::net::Lane::Account(account), outgoing),
        )
        .await
        .unwrap();
        let status = reply.status.as_u16();
        drop(reply);
        let _ = flight.head(lease, ok(Readings::default()));
        (account, status)
    }
}

/// The port of a browser sign-in's listener, from its browser link's
/// redirect, `http://localhost:<port>/callback`.
pub(super) fn port(started: &Started) -> u16 {
    let link = started.links.as_ref().unwrap().browser().unwrap();
    let (_, rest) = link
        .split_once("redirect_uri=http%3A%2F%2Flocalhost%3A")
        .unwrap();
    rest.split('%').next().unwrap().parse().unwrap()
}

/// The state both links of a sign-in carry.
pub(super) fn state(started: &Started) -> String {
    let link = started.links.as_ref().unwrap().manual();
    let (_, rest) = link.split_once("&state=").unwrap();
    rest.split('&').next().unwrap().to_owned()
}

/// The path and query of a loopback address.
pub(super) fn target(address: &str) -> String {
    address[address.find("/callback").unwrap()..].to_owned()
}

/// Sends `request` as it is to the listener on `port`, and reads its whole
/// answer.
pub(super) async fn send(port: u16, request: &str) -> String {
    within(async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        String::from_utf8(answer).unwrap()
    })
    .await
}

/// A `GET` of `target` on the listener on `port`: the answer's status and
/// the whole answer.
pub(super) async fn visit(port: u16, target: &str) -> (u16, String) {
    let request = format!("GET {target} HTTP/1.1\r\nhost: localhost:{port}\r\n\r\n");
    let answer = send(port, &request).await;
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    (status, answer)
}

/// Waits until nothing listens on `port` any more.
pub(super) async fn closes(port: u16) {
    for _ in 0..200 {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
        {
            return;
        }
        real_pause().await;
    }
    panic!("the listener on port {port} never closed");
}

/// Whether the listener on `port` takes a connection now.
async fn open(port: u16) -> bool {
    TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .is_ok()
}

/// `SignInEnded` for `id`, as it is sent.
fn ended_as(id: SignInId, outcome: SignInEnd) -> Event {
    Event::SignInEnded {
        sign_in: id,
        outcome,
    }
}

/// Both authorization URLs share one PKCE challenge and state. Returning via
/// the loopback callback redirects to the success page, exchanges the code
/// under the loopback redirect URI, adds the account named after its email,
/// and immediately serves traffic.
#[tokio::test(start_paused = true)]
async fn a_sign_in_by_the_browsers_return_adds_an_account_that_serves_a_request() {
    let mut at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    assert_eq!(
        started.view.stage,
        Stage::Waiting {
            gives_up_at: START + 2 * MINUTE
        }
    );
    let links = started.links.clone().unwrap();
    let manual = links.manual();
    assert!(manual.starts_with(tug_providers::AUTHORIZE_URL));
    let manual_redirect = tug_providers::MANUAL_REDIRECT
        .replace(':', "%3A")
        .replace('/', "%2F");
    assert!(manual.contains(&format!("redirect_uri={manual_redirect}&")));
    assert_eq!(state(&started).len(), 43, "32 random bytes in base64url");
    let challenge = |link: &str| link.split_once("code_challenge=").unwrap().1[..43].to_owned();
    assert_eq!(challenge(manual), challenge(links.browser().unwrap()));
    assert_eq!(
        at.events(),
        [Event::SignInStarted {
            sign_in: started.id
        }]
    );

    let approved = at
        .fake
        .authorize(&"c".into(), links.browser().unwrap())
        .unwrap();
    let port = port(&started);
    let (status, answer) = visit(port, &target(&approved.callback_url())).await;
    assert_eq!(status, 302);
    assert!(
        answer.contains(&format!(
            "location: {}\r\n",
            tug_providers::CALLBACK_SUCCESS
        )),
        "{answer}"
    );
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(signed.unidentified, None);
    let account = signed.account.account().id();
    assert_eq!(signed.account.account().name().as_str(), "c@example.com");
    assert_eq!(signed.account.source(), Some(Source::Login));
    let (identity, email) = signed.account.identity().unwrap();
    assert_eq!(identity.account().unwrap().as_str(), "account-c");
    assert_eq!(identity.org_name().map(Text::as_str), Some("Org c"));
    assert_eq!(email.map(Text::as_str), Some("c@example.com"));
    assert_eq!(signed.account.account().plan().max(), Some(true));
    assert!(signed.account.login().unwrap().renewable());
    closes(port).await;
    let ended = at.events();
    assert!(ended.contains(&Event::Pool(tug_domain::Event::Added { account })));
    assert_eq!(
        ended.last(),
        Some(&ended_as(started.id, SignInEnd::SignedIn))
    );

    let (served_by, status) = at.serve_one().await;
    assert_eq!((served_by, status), (account, 200));
    let served = at.heard("/v1/messages");
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].account, Some("c".into()));
}

/// Submitting a pasted code while the callback listener is waiting ends the
/// wait, closes the listener, and exchanges under the manual redirect URI.
#[tokio::test(start_paused = true)]
async fn a_pasted_code_wins_and_the_listener_closes() {
    let at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    let port = port(&started);
    assert!(open(port).await);
    let links = started.links.clone().unwrap();
    let approved = at.fake.authorize(&"c".into(), links.manual()).unwrap();
    let view = at
        .bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    assert_eq!(view.stage, Stage::Finishing(SignInStep::Exchanging));
    closes(port).await;
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    let exchanged: serde_json::Value =
        serde_json::from_slice(&at.heard("/v1/oauth/token")[0].body).unwrap();
    assert_eq!(exchanged["redirect_uri"], tug_providers::MANUAL_REDIRECT);
}

/// The loopback address pasted whole, with its scheme or without it, is
/// exchanged under the loopback redirect it was issued for.
#[tokio::test(start_paused = true)]
async fn a_pasted_loopback_address_is_exchanged_under_the_loopback() {
    let at = signing(&["c", "d"], |setup| setup).await;
    for (name, keep_scheme) in [("c", true), ("d", false)] {
        let started = at.browser(None).await;
        let browser = started.links.as_ref().unwrap().browser().unwrap();
        let approved = at.fake.authorize(&name.into(), browser).unwrap();
        let address = approved.callback_url();
        let pasted = if keep_scheme {
            address.clone()
        } else {
            address.trim_start_matches("http://").to_owned()
        };
        at.bench.core.submit_code(started.id, &pasted).unwrap();
        let signed = at.signed_in(started.id).await;
        assert_eq!(
            signed.account.account().name().as_str(),
            format!("{name}@example.com")
        );
        let exchanges = at.heard("/v1/oauth/token");
        let body: serde_json::Value =
            serde_json::from_slice(&exchanges.last().unwrap().body).unwrap();
        let redirect = format!("http://localhost:{}/callback", port(&started));
        assert_eq!(body["redirect_uri"], redirect.as_str(), "{pasted}");
    }
}

/// Unusable pastes return `Error::Paste` while keeping the sign-in waiting,
/// blank input is a no-op, and a valid paste submitted afterward succeeds.
#[tokio::test(start_paused = true)]
async fn a_wrong_paste_is_refused_and_the_sign_in_keeps_waiting() {
    let at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    let links = started.links.clone().unwrap();
    let loopback = format!("http://localhost:{}/callback", port(&started));
    let refused = [
        (links.manual().to_owned(), PasteRefusal::AuthorizeLink),
        ("ac#another-state".to_owned(), PasteRefusal::StateMismatch),
        ("ac_123#".to_owned(), PasteRefusal::Partial),
        (format!("{loopback}?code=ac_123"), PasteRefusal::NoState),
    ];
    for (text, refusal) in refused {
        match at.bench.core.submit_code(started.id, &text) {
            Err(Error::Paste(found)) => assert_eq!(found, refusal, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        assert_eq!(at.view(started.id).stage, started.view.stage, "{text}");
    }
    let blank = at.bench.core.submit_code(started.id, "   ").unwrap();
    assert_eq!(blank.stage, started.view.stage);
    assert!(at.heard("/v1/oauth/token").is_empty());
    assert!(open(port(&started)).await);

    let approved = at.fake.authorize(&"c".into(), links.manual()).unwrap();
    at.bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    assert!(at.signed_in(started.id).await.added);
}

/// Whichever arrives first (callback or pasted code) settles the sign-in, and
/// any subsequent paste or cancel returns `Error::SignInNotWaiting`. Unknown
/// IDs return `Error::UnknownSignIn`.
#[tokio::test(start_paused = true)]
async fn the_first_answer_wins_and_a_second_is_not_waiting() {
    let at = signing(&["c", "d"], |setup| setup).await;
    let core = &at.bench.core;

    let started = at.browser(None).await;
    let links = started.links.clone().unwrap();
    let approved = at.fake.authorize(&"c".into(), links.manual()).unwrap();
    core.submit_code(started.id, &approved.pasted_code())
        .unwrap();
    let late = core.submit_code(started.id, &approved.pasted_code());
    assert!(matches!(late, Err(Error::SignInNotWaiting)), "{late:?}");
    let cancel = core.cancel_sign_in(started.id);
    assert!(matches!(cancel, Err(Error::SignInNotWaiting)), "{cancel:?}");
    assert!(at.signed_in(started.id).await.added);

    let started = at.browser(None).await;
    let browser = started.links.as_ref().unwrap().browser().unwrap();
    let approved = at.fake.authorize(&"d".into(), browser).unwrap();
    let (status, _) = visit(port(&started), &target(&approved.callback_url())).await;
    assert_eq!(status, 302);
    let paste = core.submit_code(started.id, &format!("ac#{}", state(&started)));
    assert!(matches!(paste, Err(Error::SignInNotWaiting)), "{paste:?}");
    assert!(at.signed_in(started.id).await.added);
    assert_eq!(
        at.heard("/v1/oauth/token").len(),
        2,
        "one exchange for each"
    );

    let unknown = SignInId::from(7);
    assert!(core.sign_in(unknown).is_none());
    let paste = core.submit_code(unknown, "ac");
    assert!(matches!(paste, Err(Error::UnknownSignIn(found)) if found == unknown));
    let cancel = core.cancel_sign_in(unknown);
    assert!(matches!(cancel, Err(Error::UnknownSignIn(found)) if found == unknown));
}

/// Stray callbacks (missing or mismatched state, unknown paths, or malformed
/// request lines) receive 400/404 responses without disturbing the active wait.
#[tokio::test(start_paused = true)]
async fn a_stray_request_to_the_listener_changes_nothing() {
    let at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    let port = port(&started);
    let mismatch = "<html><body><h2>Invalid request</h2><p>State mismatch. You can close this \
                    tab.</p></body></html>";
    for stray in [
        "/callback?error=access_denied",
        "/callback?error=access_denied&state=other",
        "/callback?code=abc&state=other",
        "/callback?code=abc",
    ] {
        let (status, answer) = visit(port, stray).await;
        assert_eq!(status, 400, "{stray}");
        assert!(answer.ends_with(mismatch), "{stray}: {answer}");
        assert!(answer.contains("content-type: text/html\r\n"), "{stray}");
    }
    let (status, answer) = visit(port, "/favicon.ico").await;
    assert_eq!(status, 404);
    assert!(answer.ends_with("\r\n\r\nNot found"), "{answer}");
    let state = state(&started);
    let (status, _) = visit(port, &format!("/callback?state={state}")).await;
    assert_eq!(
        status, 404,
        "the right state with neither a code nor an error"
    );
    for line in ["GET http://[::1 HTTP/1.0", "GET", "\u{1b}[2J"] {
        let answer = send(port, &format!("{line}\r\n\r\n")).await;
        assert!(
            answer.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{line:?}: {answer}"
        );
        assert!(
            answer.ends_with("\r\n\r\nBad request"),
            "{line:?}: {answer}"
        );
    }
    assert_eq!(at.view(started.id).stage, started.view.stage);
    assert!(at.heard("/v1/oauth/token").is_empty());

    let browser = started.links.as_ref().unwrap().browser().unwrap();
    let approved = at.fake.authorize(&"c".into(), browser).unwrap();
    let (status, _) = visit(port, &target(&approved.callback_url())).await;
    assert_eq!(status, 302);
    assert!(at.signed_in(started.id).await.added);
}

/// The callback listener binds loopback only, holding both IPv4 (`127.0.0.1`)
/// and IPv6 (`::1`) on the same port when IPv6 is available so another local
/// process cannot squat on the twin address.
#[tokio::test(start_paused = true)]
async fn the_listener_binds_the_loopback_alone_and_both_of_its_addresses() {
    let at = signing(&[], |setup| setup).await;
    let started = at.browser(None).await;
    let bound = at.bench.core.with(|state, _, _| {
        state.sign_ins.entries[&started.id]
            .waiting
            .as_ref()
            .unwrap()
            .address()
            .unwrap()
    });
    assert_eq!(bound.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(bound.port(), port(&started));
    assert!(open(bound.port()).await);
    if std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
        let v6 = TcpStream::connect((Ipv6Addr::LOCALHOST, bound.port())).await;
        assert!(v6.is_ok(), "nothing answers on ::1");
    }
}

/// A provider error callback with matching state terminates the sign-in,
/// sanitizes the error text, and closes the listener.
#[tokio::test(start_paused = true)]
async fn an_error_from_the_provider_ends_the_sign_in_in_plain_words() {
    let mut at = signing(&[], |setup| setup).await;
    let started = at.browser(None).await;
    let port = port(&started);
    let description = "%1B%5D52%3Bc%3BYXR0YWNr%07nope%1B%5B2J";
    let target = format!(
        "/callback?error=access_denied&error_description={description}&state={}",
        state(&started)
    );
    let (status, answer) = visit(port, &target).await;
    assert_eq!(status, 200);
    assert!(
        answer.contains("<h2>Authentication failed</h2>"),
        "{answer}"
    );
    let Failure::RefusedByProvider { error, description } = at.failed(started.id).await else {
        panic!("not refused by the provider");
    };
    assert_eq!(error.as_ref().map(Text::as_str), Some("access_denied"));
    let description = description.unwrap();
    assert!(
        !description.as_str().chars().any(char::is_control),
        "{description:?}"
    );
    assert!(description.as_str().contains("nope"));
    closes(port).await;
    assert!(at.heard("/v1/oauth/token").is_empty());
    let events = at.events();
    assert_eq!(
        events.last(),
        Some(&ended_as(started.id, SignInEnd::Failed))
    );
}

/// An unanswered browser sign-in times out after two minutes on the injected
/// clock and closes its loopback listener.
#[tokio::test(start_paused = true)]
async fn a_sign_in_nobody_answers_gives_up_after_two_minutes_and_closes_its_port() {
    let at = signing(&[], |setup| setup).await;
    let started = at.browser(None).await;
    let port = port(&started);
    for _ in 0..119 {
        tokio::time::advance(SECOND).await;
        real_pause().await;
    }
    assert_eq!(at.view(started.id).stage, started.view.stage);
    assert!(open(port).await);
    tokio::time::advance(SECOND).await;
    for _ in 0..10 {
        real_pause().await;
    }
    assert_eq!(
        at.view(started.id).stage,
        Stage::Failed(Failure::TimedOut),
        "at two minutes and not later"
    );
    closes(port).await;
}

/// Cancelling a waiting sign-in closes the listener immediately and never
/// contacts the token endpoint.
#[tokio::test(start_paused = true)]
async fn a_cancelled_sign_in_exchanges_nothing_and_closes_its_port() {
    let mut at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    let port = port(&started);
    let approved = at
        .fake
        .authorize(&"c".into(), started.links.as_ref().unwrap().manual())
        .unwrap();
    at.bench.core.cancel_sign_in(started.id).unwrap();
    assert_eq!(at.view(started.id).stage, Stage::Cancelled);
    closes(port).await;
    let late = at
        .bench
        .core
        .submit_code(started.id, &approved.pasted_code());
    assert!(matches!(late, Err(Error::SignInNotWaiting)), "{late:?}");
    let again = at.bench.core.cancel_sign_in(started.id);
    assert!(matches!(again, Err(Error::SignInNotWaiting)), "{again:?}");
    for _ in 0..10 {
        real_pause().await;
    }
    assert!(at.fake.requests().is_empty());
    let events = at.events();
    assert_eq!(
        events.last(),
        Some(&ended_as(started.id, SignInEnd::Cancelled))
    );
}

/// A refused authorization code fails with the HTTP status code alone, keeping
/// upstream response text out of views, events, and logs.
#[tokio::test(start_paused = true)]
async fn a_code_the_token_endpoint_refuses_fails_with_its_status_and_none_of_its_text() {
    let (_guard, lines) = LogLines::record();
    let mut at = signing(&["c"], |setup| setup).await;
    let started = at.browser(None).await;
    at.bench
        .core
        .submit_code(started.id, &format!("made-up-code#{}", state(&started)))
        .unwrap();
    let view = at.ended(started.id).await;
    assert_eq!(
        view.stage,
        Stage::Failed(Failure::CodeRefused { status: 400 })
    );
    let logged = lines.text();
    // The capture saw the failure's own line, so the search below read the
    // log and not an empty one.
    assert!(
        logged
            .lines()
            .any(|line| line.contains("a sign-in failed")
                && line.contains("failure=\"code_refused\"")),
        "the failure was logged: {logged}"
    );
    let shown = format!("{view:?} {:?} {logged}", at.events());
    for text in ["invalid_grant", "unknown or already exchanged"] {
        assert!(!shown.contains(text), "{text} in {shown}");
    }
    assert!(at.heard("/v1/oauth/token")[0].account.is_none());
}

/// A `401` from the profile endpoint fails the sign-in with `TokenRejected`
/// even when an explicit account name is supplied, writing nothing to disk.
#[tokio::test(start_paused = true)]
async fn a_profile_that_rejects_the_token_fails_the_sign_in_even_when_named() {
    let nobody = FakeAnthropic::start(Vec::new()).await.unwrap();
    let profiles: Uri = nobody.base_url().parse().unwrap();
    let (account, credential) = c_on_file("work");
    let at = signing_with(&["c"], vec![account], |setup| {
        setup
            .profile_url(tug_providers::profile_url(&profiles))
            .logins(vec![(id(1), credential)])
    })
    .await;
    for name in [None, Some("work"), Some("other")] {
        let started = at.browser(name).await;
        let manual = started.links.as_ref().unwrap().manual();
        let approved = at.fake.authorize(&"c".into(), manual).unwrap();
        at.bench
            .core
            .submit_code(started.id, &approved.pasted_code())
            .unwrap();
        assert_eq!(
            at.failed(started.id).await,
            Failure::TokenRejected,
            "{name:?}"
        );
    }
    assert_eq!(nobody.requests().len(), 3);
    assert!(
        at.disk.as_ref().unwrap().kept().is_empty(),
        "something was written"
    );
    assert_eq!(
        at.in_use(),
        ("access-1".to_owned(), Text::new("c@example.com"))
    );
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// An unreadable profile (`5xx`, `404`, `403`) fails an unnamed sign-in as
/// `NotIdentified`, while an explicitly named sign-in succeeds with the failure
/// detail recorded in `unidentified`.
#[tokio::test(start_paused = true)]
async fn a_profile_that_cannot_be_read_needs_a_name() {
    let frozen = freeze();
    let fake = FakeAnthropic::start(vec![
        tug_testkit::Account::new("c"),
        tug_testkit::Account::new("unprofiled"),
    ])
    .await
    .unwrap();
    fake.set_profile(&"c".into(), profile_of("c")).unwrap();
    let mut at = signing_on(fake, Vec::new(), |setup| setup, frozen);
    at.disk = Some(at.bench.disk());
    let paste = |at: &Signing, started: &Started, name: &str| {
        let manual = started.links.as_ref().unwrap().manual().to_owned();
        let approved = at.fake.authorize(&name.into(), &manual).unwrap();
        at.bench
            .core
            .submit_code(started.id, &approved.pasted_code())
            .unwrap();
    };

    at.fake
        .script_profile(&"c".into(), ProfileReply::ServerError { status: 503 })
        .unwrap();
    let started = at.browser(None).await;
    paste(&at, &started, "c");
    let Failure::NotIdentified { detail } = at.failed(started.id).await else {
        panic!("not a failure to identify");
    };
    // Formats as `HTTP <status>: <body>` when the body carries no structured error message.
    assert_eq!(detail.as_ref().map(Text::as_str), Some("HTTP 503: {}"));

    let started = at.browser(None).await;
    paste(&at, &started, "unprofiled");
    let Failure::NotIdentified { detail } = at.failed(started.id).await else {
        panic!("not a failure to identify");
    };
    assert!(detail.unwrap().as_str().starts_with("HTTP 404"));
    assert!(at.bench.core.accounts().0.is_empty());

    at.fake
        .script_profile(&"c".into(), ProfileReply::Forbidden)
        .unwrap();
    let started = at.browser(Some("work")).await;
    paste(&at, &started, "c");
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(
        signed.unidentified.as_ref().map(Text::as_str),
        Some("HTTP 403: Request not allowed")
    );
    assert_eq!(signed.account.account().name().as_str(), "work");
    let (identity, email) = signed.account.identity().unwrap();
    assert_eq!(
        (identity, email),
        (&tug_providers::Identity::default(), None)
    );
}

/// Account 1 on file as the fake's account `c`, under its own name, with
/// the whole identity its profile gives, and tokens a day from the start.
fn c_on_file(name: &str) -> (Account, Credential) {
    let account = crate::testing::restored(1, crate::testing::a_week(), None);
    let account = rename(account, name);
    let body = json!({
        "account_uuid": "account-c",
        "org_uuid": "org-c",
        "org_name": "Org c",
        "email": "c@example.com",
    });
    let credential = Credential::from_stored(
        "access-1",
        Some("refresh-1"),
        START + 24 * 60 * MINUTE,
        1,
        &body,
    )
    .unwrap();
    (account, credential)
}

/// `account` under `name`.
fn rename(account: Account, name: &str) -> Account {
    let new = tug_domain::NewAccount::new(
        account.id(),
        account.provider(),
        AccountName::new(name).unwrap(),
        tug_domain::AccountSettings::default(),
        tug_domain::Plan::default(),
    );
    Account::restore(new, false, tug_domain::Saved::default())
}

/// The next save that waits for an answer, and the batched records sent
/// before it.
async fn next_save(saves: &mut mpsc::Receiver<Save>) -> (Vec<Record>, Save) {
    let mut batched = Vec::new();
    loop {
        match within(saves.recv()).await {
            Some(Save::Batched(record)) => batched.push(record),
            Some(save) => return (batched, save),
            None => panic!("the core stopped"),
        }
    }
}

/// Re-signing in to an existing account replaces its credentials in place
/// (preserving ID and name) and clears error health in crash-safe order: write
/// credentials first, commit the `SignedIn` recovery records second, then
/// publish in memory.
#[tokio::test(start_paused = true)]
async fn a_second_sign_in_replaces_an_accounts_tokens_and_ends_its_error() {
    let (account, credential) = c_on_file("work");
    let mut at = holding(&["c"], vec![account], |setup| {
        setup.logins(vec![(id(1), credential)])
    })
    .await;
    let refused = NotRenewed::GrantRefused {
        detail: Text::new("upstream rejected its refresh token (400)").unwrap(),
    };
    at.bench.core.with(|state, changed, now| {
        changed.absorb(login_lost(&mut state.pool, id(1), &refused, now));
    });
    while at.bench.saves.try_recv().is_ok() {}
    let health = |at: &Signing| {
        at.bench
            .core
            .with(|state, _, _| state.pool.account(id(1)).unwrap().health().clone())
    };
    assert!(matches!(health(&at), Health::Error(_)));
    let in_use = |at: &Signing| {
        at.bench.core.with(|state, _, _| {
            state.logins[&id(1)]
                .credential()
                .access()
                .expose()
                .to_owned()
        })
    };

    let started = at.browser(None).await;
    let manual = started.links.as_ref().unwrap().manual();
    let approved = at.fake.authorize(&"c".into(), manual).unwrap();
    at.bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    // Step 1 leaves nothing: the first thing saved is the credential.
    let (before, save) = next_save(&mut at.bench.saves).await;
    assert!(before.is_empty(), "{before:?}");
    let Save::Credential {
        account,
        credential,
        done,
    } = save
    else {
        panic!("not the credential: {save:?}");
    };
    assert_eq!(account, id(1));
    assert_eq!(credential.access().expose(), at.access_of("c"));
    assert_eq!(credential.source(), Some(Source::Login));
    // Step 2, the write out: the old tokens are in use and the error stands.
    for _ in 0..5 {
        real_pause().await;
    }
    assert_eq!(in_use(&at), "access-1");
    assert!(matches!(health(&at), Health::Error(_)));
    assert!(matches!(
        at.view(started.id).stage,
        Stage::Finishing(SignInStep::Saving)
    ));
    done.send(Ok(())).unwrap();
    // Step 3: the end of the error is saved, and the store's answer heard,
    // before the account takes it, so the caller never hears of a change a kill
    // can undo.
    let (before, save) = next_save(&mut at.bench.saves).await;
    assert!(before.is_empty(), "{before:?}");
    let Save::Records { records, done, .. } = save else {
        panic!("not the records: {save:?}");
    };
    assert!(
        records.iter().any(|record| matches!(
            record,
            Record::Rests { account, health: Health::Ok, .. } if *account == id(1)
        )),
        "{records:?}"
    );
    for _ in 0..5 {
        real_pause().await;
    }
    assert!(matches!(health(&at), Health::Error(_)));
    done.send(Ok(())).unwrap();
    // Step 4: the tokens in use and the error ended.
    let core = at.bench.core.clone();
    advance_until(SECOND / 10, || {
        while at.bench.saves.try_recv().is_ok() {}
        core.sign_in(started.id)
            .is_some_and(|view| matches!(view.stage, Stage::SignedIn(_)))
    })
    .await;
    assert_eq!(in_use(&at), at.access_of("c"));
    assert_eq!(health(&at), Health::Ok);
    let Stage::SignedIn(signed) = at.view(started.id).stage else {
        panic!("not signed in");
    };
    assert!(!signed.added);
    assert_eq!(signed.account.account().id(), id(1));
    assert_eq!(signed.account.account().name().as_str(), "work");
    assert_eq!(at.bench.core.accounts().0.len(), 1);
    let events = at.events();
    assert!(events.contains(&Event::LoginReplaced { account: id(1) }));
    assert!(events.contains(&Event::Pool(tug_domain::Event::Recovered {
        account: id(1)
    })));
}

impl Signing {
    /// A browser sign-in under `name` when given, approved as the fake's
    /// account `person` by a pasted code.
    async fn approved_as(&self, person: &str, name: Option<&str>) -> Started {
        let started = self.browser(name).await;
        let manual = started.links.as_ref().unwrap().manual();
        let approved = self.fake.authorize(&person.into(), manual).unwrap();
        self.bench
            .core
            .submit_code(started.id, &approved.pasted_code())
            .unwrap();
        started
    }

    /// An import under `name` of the tokens the fake's account `person`
    /// holds now, its access token expiring at `expires_at`.
    async fn import_of(&self, person: &str, name: &str, expires_at: Time) -> Started {
        let tokens = self.fake.tokens(&person.into()).unwrap();
        let imported =
            Imported::new(&tokens.access, Some(&tokens.refresh), expires_at, None).unwrap();
        let new = NewSignIn {
            provider: Provider::Anthropic,
            name: Some(AccountName::new(name).unwrap()),
            method: Method::Tokens(imported),
        };
        within(self.bench.core.start_sign_in(new)).await.unwrap()
    }

    /// The access token and the email address of account 1's login in
    /// memory.
    fn in_use(&self) -> (String, Option<Text>) {
        self.bench.core.with(|state, _, _| {
            let credential = state.logins[&id(1)].credential();
            (
                credential.access().expose().to_owned(),
                credential.email().cloned(),
            )
        })
    }
}

/// When the profile cannot be read during an explicitly named sign-in or
/// non-renewed import, the existing account with that name receives the new
/// tokens while preserving its stored identity and email, and `unidentified`
/// explains why the profile failed.
#[tokio::test(start_paused = true)]
async fn a_name_given_takes_over_the_account_of_that_name_when_the_profile_cannot_be_read() {
    let (account, credential) = c_on_file("work");
    let kept = credential.identity().clone();
    let at = signing_with(&["c", "d", "e"], vec![account], |setup| {
        setup.logins(vec![(id(1), credential)])
    })
    .await;
    let written = |at: &Signing| {
        let written = at.disk.as_ref().unwrap().credentials(id(1));
        written.last().unwrap().clone()
    };

    // Signed in as d, another person than the account's.
    at.fake
        .script_profile(&"d".into(), ProfileReply::ServerError { status: 503 })
        .unwrap();
    let started = at.approved_as("d", Some("work")).await;
    let signed = at.signed_in(started.id).await;
    assert!(!signed.added);
    assert_eq!(signed.account.account().id(), id(1));
    assert_eq!(signed.account.account().name().as_str(), "work");
    assert_eq!(
        signed.unidentified.as_ref().map(Text::as_str),
        Some("HTTP 503: {}")
    );
    let on_file = written(&at);
    assert_eq!(on_file.access().expose(), at.access_of("d"));
    assert_eq!(on_file.identity(), &kept);
    assert_eq!(on_file.email().map(Text::as_str), Some("c@example.com"));
    assert_eq!(at.in_use().0, at.access_of("d"));

    // An import of e's login that did not renew, with a profile that
    // answers 403.
    at.fake
        .script_profile(&"e".into(), ProfileReply::Forbidden)
        .unwrap();
    let started = at.import_of("e", "work", START + 48 * 60 * MINUTE).await;
    let signed = at.signed_in(started.id).await;
    assert!(!signed.added);
    assert_eq!(signed.account.account().id(), id(1));
    assert_eq!(
        signed.unidentified.as_ref().map(Text::as_str),
        Some("HTTP 403: Request not allowed")
    );
    let on_file = written(&at);
    assert_eq!(on_file.access().expose(), at.access_of("e"));
    assert_eq!(on_file.identity(), &kept);
    assert_eq!(on_file.email().map(Text::as_str), Some("c@example.com"));
    assert_eq!(at.in_use().0, at.access_of("e"));
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// When a readable profile identifies a different user than an existing account
/// holding the requested name, sign-in and non-renewed import fail with
/// `NameTaken` without modifying the existing account.
#[tokio::test(start_paused = true)]
async fn a_profile_that_names_another_person_leaves_the_account_of_the_name_given_alone() {
    let (account, credential) = c_on_file("work");
    let at = signing_with(&["d"], vec![account], |setup| {
        setup.logins(vec![(id(1), credential)])
    })
    .await;
    let started = at.approved_as("d", Some("work")).await;
    assert_eq!(at.failed(started.id).await, Failure::NameTaken);
    let started = at.import_of("d", "work", START + 48 * 60 * MINUTE).await;
    assert_eq!(at.failed(started.id).await, Failure::NameTaken);

    assert!(
        at.disk.as_ref().unwrap().kept().is_empty(),
        "something was written"
    );
    assert_eq!(
        at.in_use(),
        ("access-1".to_owned(), Text::new("c@example.com"))
    );
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// Signing in to a second organization under the same account UUID adds a new
/// disambiguated account (`<email> (<org>)`) while keeping the first account's
/// existing name unchanged.
#[tokio::test(start_paused = true)]
async fn a_second_organization_under_one_email_is_a_new_account_named_with_it() {
    let frozen = freeze();
    let fake = FakeAnthropic::start(vec![
        tug_testkit::Account::new("personal"),
        tug_testkit::Account::new("acme"),
    ])
    .await
    .unwrap();
    for (name, org, org_name) in [
        ("personal", "org-personal", "Personal"),
        ("acme", "org-acme", "Acme"),
    ] {
        let profile = Profile::new("account-ada", "ada@example.com", org, org_name).unwrap();
        fake.set_profile(&name.into(), profile).unwrap();
    }
    let mut at = signing_on(fake, Vec::new(), |setup| setup, frozen);
    at.disk = Some(at.bench.disk());
    let mut names = Vec::new();
    for name in ["personal", "acme"] {
        let started = at.browser(None).await;
        let manual = started.links.as_ref().unwrap().manual();
        let approved = at.fake.authorize(&name.into(), manual).unwrap();
        at.bench
            .core
            .submit_code(started.id, &approved.pasted_code())
            .unwrap();
        let signed = at.signed_in(started.id).await;
        assert!(signed.added, "{name}");
        names.push(signed.account.account().id());
    }
    let accounts = at.bench.core.accounts().0;
    let named: Vec<(AccountId, &str)> = accounts
        .iter()
        .map(|view| (view.account().id(), view.account().name().as_str()))
        .collect();
    assert_eq!(
        named,
        [
            (names[0], "ada@example.com"),
            (names[1], "ada@example.com (Acme)")
        ]
    );
}

/// Adding an account via sign-in persists the credential first, the account
/// record second, and exposes the account in memory only after both writes
/// are acknowledged.
#[tokio::test(start_paused = true)]
async fn the_credential_is_on_file_before_the_account_is_in_the_pool() {
    let mut at = holding(&["c"], Vec::new(), |setup| setup).await;
    let started = at.browser(None).await;
    let manual = started.links.as_ref().unwrap().manual();
    let approved = at.fake.authorize(&"c".into(), manual).unwrap();
    at.bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    let (_, save) = next_save(&mut at.bench.saves).await;
    let Save::Credential {
        account,
        credential,
        done,
    } = save
    else {
        panic!("the credential is written first: {save:?}");
    };
    assert_eq!(credential.access().expose(), at.access_of("c"));
    assert!(at.bench.core.accounts().0.is_empty());
    done.send(Ok(())).unwrap();
    let (_, save) = next_save(&mut at.bench.saves).await;
    let Save::Records { records, done, .. } = save else {
        panic!("the record is written second: {save:?}");
    };
    assert!(matches!(&records[..], [Record::Added(new)] if new.id() == account));
    assert!(at.bench.core.accounts().0.is_empty());
    done.send(Ok(())).unwrap();
    let signed = at.signed_in(started.id).await;
    assert_eq!(signed.account.account().id(), account);
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// The cap and the sweep: four sign-ins may be under way, a fifth is
/// refused until one ends, and one that ended is known for ten minutes and
/// then forgotten by the upkeep job.
#[tokio::test(start_paused = true)]
async fn a_fifth_sign_in_is_refused_and_a_finished_one_is_forgotten_after_ten_minutes() {
    let at = signing(&[], |setup| setup).await;
    let mut started = Vec::new();
    for _ in 0..4 {
        started.push(at.browser(None).await);
    }
    let fifth = NewSignIn {
        provider: Provider::Anthropic,
        name: None,
        method: Method::Browser,
    };
    let refused = within(at.bench.core.start_sign_in(fifth.clone())).await;
    assert!(matches!(refused, Err(Error::TooManySignIns)), "{refused:?}");
    at.bench.core.cancel_sign_in(started[0].id).unwrap();
    let fifth = within(at.bench.core.start_sign_in(fifth)).await.unwrap();
    let mut ids: Vec<SignInId> = started.iter().map(|started| started.id).collect();
    ids.push(fifth.id);
    ids.dedup();
    assert_eq!(ids.len(), 5, "each has an ID of its own");

    let cancelled = started[0].id;
    for _ in 0..19 {
        tokio::time::advance(30 * SECOND).await;
        real_pause().await;
    }
    tokio::time::advance(29 * SECOND).await;
    real_pause().await;
    assert_eq!(at.view(cancelled).stage, Stage::Cancelled, "known at 9:59");
    tokio::time::advance(31 * SECOND).await;
    for _ in 0..5 {
        real_pause().await;
    }
    assert!(
        at.bench.core.sign_in(cancelled).is_none(),
        "forgotten at 10:30"
    );
    assert_eq!(
        at.view(fifth.id).stage,
        Stage::Failed(Failure::TimedOut),
        "the others timed out at two minutes and are still known"
    );
}

/// Failing to bind the loopback callback listener rejects sign-in startup with
/// `Error::Listen` (reporting only the OS error kind and no address), leaves no
/// entry or event behind, and allows subsequent starts to bind normally.
#[tokio::test(start_paused = true)]
async fn a_sign_in_whose_listener_cannot_be_bound_is_refused_with_listen() {
    let mut at = signing(&[], |setup| setup).await;
    let new = NewSignIn {
        provider: Provider::Anthropic,
        name: None,
        method: Method::Browser,
    };
    crate::net::callback::FAIL_NEXT_BIND.set(Some(std::io::ErrorKind::AddrInUse));
    let refused = within(at.bench.core.start_sign_in(new.clone())).await;
    let Err(error) = refused else {
        panic!("started: {refused:?}");
    };
    assert!(
        matches!(error, Error::Listen(std::io::ErrorKind::AddrInUse)),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "a sign-in's loopback port could not be bound: address in use"
    );
    assert!(at.events().is_empty(), "nothing was started");
    assert!(at.bench.core.sign_in(SignInId::from(1)).is_none());

    let started = within(at.bench.core.start_sign_in(new)).await.unwrap();
    assert!(matches!(started.view.stage, Stage::Waiting { .. }));
}

/// The secrets of a sign-in: no event, no log line and no `Debug` of what
/// the core hands out holds a link, the state, the challenge, a code or a
/// token, and no event and no log line holds the email address, through a
/// sign-in by the browser's return and one by a paste.
#[tokio::test(start_paused = true)]
async fn no_event_and_no_log_line_holds_a_link_a_code_or_a_state() {
    let (_guard, lines) = LogLines::record();
    let mut at = signing(&["c", "d"], |setup| setup).await;
    let (mut secrets, mut emails, mut shown) = (Vec::new(), Vec::new(), Vec::new());
    for (name, by_paste) in [("c", false), ("d", true)] {
        let started = at.browser(None).await;
        let links = started.links.clone().unwrap();
        let browser = links.browser().unwrap();
        let approved = if by_paste {
            let approved = at.fake.authorize(&name.into(), links.manual()).unwrap();
            let view = at
                .bench
                .core
                .submit_code(started.id, &approved.pasted_code())
                .unwrap();
            shown.push(format!("{view:?}"));
            approved
        } else {
            let approved = at.fake.authorize(&name.into(), browser).unwrap();
            visit(port(&started), &target(&approved.callback_url())).await;
            approved
        };
        let signed = at.signed_in(started.id).await;
        shown.push(format!("{started:?} {signed:?} {links:?}"));
        let challenge = links.manual().split_once("code_challenge=").unwrap().1[..43].to_owned();
        secrets.extend([
            links.manual().to_owned(),
            browser.to_owned(),
            state(&started),
            challenge,
            approved.code().to_owned(),
            at.access_of(name),
            at.fake.tokens(&name.into()).unwrap().refresh,
        ]);
        emails.push(format!("{name}@example.com"));
    }
    let events: Vec<String> = at
        .events()
        .iter()
        .map(|event| format!("{event:?}"))
        .collect();
    assert!(events.len() > 4, "{events:?}");
    let logged = lines.text();
    assert!(
        logged.contains("changed"),
        "the events were logged: {logged}"
    );
    let told = format!("{} {logged}", events.join(" "));
    let everything = format!("{told} {}", shown.join(" "));
    for secret in &secrets {
        assert!(
            !everything.contains(secret.as_str()),
            "{secret} in {everything}"
        );
    }
    // An account named after its email address shows it in its own view,
    // and nowhere else.
    for email in &emails {
        assert!(!told.contains(email.as_str()), "{email} in {told}");
    }
}

#[tokio::test]
async fn long_lived_sign_in_skips_profile_scrubs_refresh_and_excludes_probe_resets_and_sync() {
    let at = signing(&["c"], |s| s).await;

    // Long-lived requires an explicit account name and Anthropic provider.
    let no_name = at
        .bench
        .core
        .start_sign_in(NewSignIn {
            provider: Provider::Anthropic,
            name: None,
            method: Method::LongLived,
        })
        .await;
    assert!(matches!(no_name, Err(Error::InvalidSignIn(_))));

    let codex_ll = at
        .bench
        .core
        .start_sign_in(NewSignIn {
            provider: Provider::Codex,
            name: Some(AccountName::new("cx-ll").unwrap()),
            method: Method::LongLived,
        })
        .await;
    assert!(matches!(codex_ll, Err(Error::InvalidSignIn(_))));

    let started = at
        .bench
        .core
        .start_sign_in(NewSignIn {
            provider: Provider::Anthropic,
            name: Some(AccountName::new("work-ll").unwrap()),
            method: Method::LongLived,
        })
        .await
        .unwrap();
    let links = started.links.as_ref().unwrap();
    assert!(
        links.browser().is_none(),
        "long-lived sign-in is paste-only and binds no loopback listener"
    );
    assert!(links.manual().contains("scope=user%3Ainference"));

    let approved = at.fake.authorize(&"c".into(), links.manual()).unwrap();
    at.bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert!(signed.unidentified.is_none());
    let login = signed.account.login().unwrap();
    assert!(login.long_lived());
    assert!(!login.renewable());

    // Identity came from the token response without touching /api/oauth/profile.
    let (identity, _) = signed.account.identity().unwrap();
    assert!(identity.account().is_some());
    assert!(identity.org().is_some());
    assert!(
        !at.fake
            .requests()
            .iter()
            .any(|req| req.path.contains("/api/oauth/profile")),
        "long-lived sign-in must never call /api/oauth/profile"
    );

    // Excluded from quota prober, banked resets, and callback.net sync pushes,
    // while preserving exact-key removal tombstoning when both UUIDs exist.
    let acct_id = signed.account.account().id();
    let probe = at.bench.core.probe_status().0;
    assert_eq!(probe.accounts[0].status, crate::ProbeState::NotApplicable);
    assert!(at.bench.core.resets_snapshot().0.accounts.is_empty());
    let read_res = at.bench.core.read_resets(acct_id).await.unwrap();
    assert!(
        read_res
            .details
            .as_ref()
            .and_then(|d| d.error.as_ref())
            .is_some_and(|e| e.as_str().contains("inference-only"))
    );
    let snap = at.bench.core.snapshot_sync_account(acct_id).unwrap();
    assert!(!snap.is_syncable());
    assert!(snap.sync_key().is_none());
    assert!(snap.removal_key().is_some());
}

#[tokio::test]
async fn paste_method_binds_no_listener_and_completes_on_pasted_code() {
    let at = signing(&["c"], |s| s).await;
    let started = at
        .bench
        .core
        .start_sign_in(NewSignIn {
            provider: Provider::Anthropic,
            name: Some(AccountName::new("remote-acct").unwrap()),
            method: Method::Paste,
        })
        .await
        .unwrap();
    let links = started.links.as_ref().unwrap();
    assert!(links.browser().is_none());
    let approved = at.fake.authorize(&"c".into(), links.manual()).unwrap();
    at.bench
        .core
        .submit_code(started.id, &approved.pasted_code())
        .unwrap();
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert!(signed.account.login().unwrap().renewable());
    assert!(!signed.account.login().unwrap().long_lived());
}
