//! `/v1/logins`: a sign-in the server runs, against the fake provider's
//! token endpoint and profile, with the fake approving each sign-in where a
//! browser would (`FakeAnthropic::authorize`). The core's clock stands at
//! [`NOW`], so no sign-in here gives up by itself, and Tokio's clock runs in
//! real time.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tug_client::Client;
use tug_protocol::{
    ErrorCode, NewCredential, NewSignIn, PastedCode, Secret, SignIn, SignInFailure, SignInMethod,
    SignInOutcome, SignInState, SignInStep, Source, Text,
};
use tug_providers::PasteRefusal;
use tug_testkit::{FakeAnthropic, LogLines, Plan, Profile};

use crate::bench::{Bench, NOW, PATIENCE, Raw, Setup, refused, request, wire};

const MINUTE: Duration = Duration::from_secs(60);

/// The profile the fake gives its account `name`.
fn profile_of(name: &str) -> Profile {
    Profile::new(
        &format!("account-{name}"),
        &format!("{name}@example.com"),
        &format!("org-{name}"),
        &format!("Org {name}"),
    )
    .unwrap()
    .with_plan(Plan::Max)
}

/// A fake with the accounts `names`, each with its profile, and a bench
/// whose token endpoint and profile are the fake's.
async fn signing(names: &[&str]) -> (Bench, FakeAnthropic) {
    let accounts = names.iter().map(|name| tug_testkit::Account::new(name));
    let fake = FakeAnthropic::start(accounts.collect()).await.unwrap();
    for name in names {
        fake.set_profile(&(*name).into(), profile_of(name)).unwrap();
    }
    let bench = Setup::new().upstream(&fake.base_url()).start().await;
    (bench, fake)
}

/// A browser sign-in, under `name` when given.
fn browser(name: Option<&str>) -> NewSignIn {
    NewSignIn {
        provider: None,
        name: name.map(str::to_owned),
        method: SignInMethod::Browser,
        routing: None,
    }
}

/// What a person pastes.
fn pasted(text: &str) -> PastedCode {
    PastedCode {
        text: Secret::new(text),
    }
}

/// The sign-in `id` once it has ended, read every 10 milliseconds.
async fn ended(client: &Client, id: u64) -> SignIn {
    let polled = async {
        loop {
            let sign_in = client.sign_in(id).await.unwrap();
            if !matches!(
                sign_in.state,
                SignInState::Waiting { .. } | SignInState::Finishing { .. }
            ) {
                return sign_in;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(PATIENCE, polled)
        .await
        .expect("the sign-in did not end")
}

/// The account a sign-in saved, and how.
fn signed_in(sign_in: SignIn) -> (tug_protocol::Account, SignInOutcome, Option<Text>) {
    match sign_in.state {
        SignInState::SignedIn {
            account,
            outcome,
            unidentified,
        } => (*account, outcome, unidentified),
        other @ (SignInState::Waiting { .. }
        | SignInState::Finishing { .. }
        | SignInState::Failed { .. }
        | SignInState::Cancelled
        | _) => panic!("not signed in: {other:?}"),
    }
}

/// A browser's `GET` of `address`, the loopback address the provider sends
/// it back to, `http://localhost:<port>/callback?...`. Gives the status of
/// the listener's answer.
async fn visit(address: &str) -> u16 {
    let rest = address.strip_prefix("http://localhost:").unwrap();
    let (port, _) = rest.split_once('/').unwrap();
    let target = &rest[port.len()..];
    let port: u16 = port.parse().unwrap();
    let answer = tokio::time::timeout(PATIENCE, async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nhost: localhost:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        String::from_utf8(answer).unwrap()
    })
    .await
    .unwrap();
    answer.split(' ').nth(1).unwrap().parse().unwrap()
}

/// The value of the query parameter `name` in `link`.
fn parameter<'l>(link: &'l str, name: &str) -> &'l str {
    let (_, rest) = link.split_once(&format!("{name}=")).unwrap();
    rest.split('&').next().unwrap()
}

/// The body of `reply` as JSON.
fn json_of(reply: &Raw) -> Value {
    serde_json::from_slice(&reply.body).unwrap()
}

#[tokio::test]
async fn a_sign_in_is_started_polled_answered_and_cancelled_through_the_api() {
    let (bench, fake) = signing(&["c", "d"]).await;
    let client = &bench.client;

    // By the browser's return: the reply of the start holds both links, a
    // poll reads the sign-in waiting, and the browser's visit to the
    // listener signs the account in.
    let reply = bench
        .raw(&request(
            "POST",
            "/v1/logins",
            Some(r#"{"method":"browser"}"#),
        ))
        .await;
    assert_eq!(reply.status, 201);
    let started: tug_protocol::SignInStarted = serde_json::from_slice(&reply.body).unwrap();
    let id = started.sign_in.id;
    let (url, browser_url) = (started.url.unwrap(), started.browser_url.unwrap());
    assert!(url.expose().starts_with(tug_providers::AUTHORIZE_URL));
    assert!(
        browser_url
            .expose()
            .starts_with(tug_providers::AUTHORIZE_URL)
    );
    let mut shown = json_of(&reply);
    shown["url"] = json!("<link>");
    shown["browser_url"] = json!("<link>");
    let waiting = json!({
        "id": id,
        "renewed": false,
        "state": "waiting",
        "gives_up_at": "2026-11-28T09:32:00.000Z",
    });
    assert_eq!(
        shown,
        json!({"sign_in": waiting, "url": "<link>", "browser_url": "<link>"})
    );
    let polled = bench
        .raw(&request("GET", &format!("/v1/logins/{id}"), None))
        .await;
    assert_eq!((polled.status, json_of(&polled)), (200, waiting));
    assert_eq!(
        client.sign_in(id).await.unwrap().state,
        SignInState::Waiting {
            gives_up_at: wire(NOW + 2 * MINUTE)
        }
    );
    let approved = fake.authorize(&"c".into(), browser_url.expose()).unwrap();
    assert_eq!(visit(&approved.callback_url()).await, 302);
    let signed = ended(client, id).await;
    assert!(!signed.renewed);
    let (account, outcome, unidentified) = signed_in(signed);
    assert_eq!((outcome, unidentified), (SignInOutcome::Added, None));
    assert_eq!(account.name.as_str(), "c@example.com");
    assert_eq!(account.source, Some(Source::Login));
    let identity = account.identity.as_ref().unwrap();
    assert_eq!(
        identity.email.as_ref().map(Text::as_str),
        Some("c@example.com")
    );
    assert_eq!(account.plan.max, Some(true));

    // By a pasted code, under a name: the reply of the paste says the code
    // is being exchanged.
    let started = client.start_sign_in(&browser(Some("work"))).await.unwrap();
    let id = started.sign_in.id;
    let manual = started.url.as_ref().unwrap().expose();
    let approved = fake.authorize(&"d".into(), manual).unwrap();
    let code = serde_json::to_string(&pasted(&approved.pasted_code())).unwrap();
    let path = format!("/v1/logins/{id}/code");
    let reply = bench.raw(&request("POST", &path, Some(&code))).await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        json_of(&reply),
        json!({"id": id, "renewed": false, "state": "finishing", "step": "exchanging"})
    );
    let (work, outcome, _) = signed_in(ended(client, id).await);
    assert_eq!(outcome, SignInOutcome::Added);
    assert_eq!(work.name.as_str(), "work");
    assert_eq!(
        work.identity.unwrap().email.as_ref().map(Text::as_str),
        Some("d@example.com")
    );

    // Cancelled: 204, and the sign-in reads cancelled.
    let started = client.start_sign_in(&browser(None)).await.unwrap();
    let id = started.sign_in.id;
    let path = format!("/v1/logins/{id}");
    let reply = bench.raw(&request("DELETE", &path, None)).await;
    assert_eq!(reply.status, 204);
    assert!(reply.body.is_empty());
    let polled = bench.raw(&request("GET", &path, None)).await;
    assert_eq!(
        json_of(&polled),
        json!({"id": id, "renewed": false, "state": "cancelled"})
    );

    let list = client.accounts().await.unwrap();
    let names: Vec<(u64, &str)> = list
        .accounts
        .iter()
        .map(|account| (account.id, account.name.as_str()))
        .collect();
    assert_eq!(names, [(account.id, "c@example.com"), (work.id, "work")]);
}

#[tokio::test]
async fn the_links_are_in_the_reply_that_starts_a_sign_in_and_in_no_other() {
    // Anyone holding a sign-in link while it waits can finish that sign-in as
    // another account, so links are returned only in the creation reply.
    let (_capture, lines) = LogLines::record();
    let (bench, fake) = signing(&["c", "d"]).await;
    let mut stream = UnixStream::connect(&bench.socket).await.unwrap();
    stream
        .write_all(b"GET /v1/events HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    let following = tokio::spawn(async move {
        let mut read = Vec::new();
        let _ = stream.read_to_end(&mut read).await;
        read
    });

    let browser = Some(r#"{"method":"browser"}"#);
    let mut replies: Vec<(String, Raw)> = Vec::new();
    // Each sign-in's start, and what may never leave it: its two links,
    // their state and challenge, the code the fake approved, and the
    // tokens the code was exchanged for.
    let mut starts: Vec<(usize, Vec<String>)> = Vec::new();
    for (name, by_paste) in [("c", false), ("d", true), ("cancelled", false)] {
        let reply = bench.raw(&request("POST", "/v1/logins", browser)).await;
        assert_eq!(reply.status, 201);
        let started: tug_protocol::SignInStarted = serde_json::from_slice(&reply.body).unwrap();
        let id = started.sign_in.id;
        let url = started.url.unwrap().expose().to_owned();
        let browser_url = started.browser_url.unwrap().expose().to_owned();
        let mut secrets = vec![
            url.clone(),
            browser_url.clone(),
            parameter(&url, "state").to_owned(),
            parameter(&url, "code_challenge").to_owned(),
        ];
        starts.push((replies.len(), secrets.clone()));
        replies.push(("POST /v1/logins".to_owned(), reply));
        let path = format!("/v1/logins/{id}");
        replies.push((
            format!("GET {path}"),
            bench.raw(&request("GET", &path, None)).await,
        ));
        if name == "cancelled" {
            let cancel = bench.raw(&request("DELETE", &path, None)).await;
            replies.push((format!("DELETE {path}"), cancel));
        } else if by_paste {
            let approved = fake.authorize(&name.into(), &url).unwrap();
            secrets.push(approved.code().to_owned());
            let code = serde_json::to_string(&pasted(&approved.pasted_code())).unwrap();
            let reply = bench
                .raw(&request("POST", &format!("{path}/code"), Some(&code)))
                .await;
            replies.push((format!("POST {path}/code"), reply));
        } else {
            let approved = fake.authorize(&name.into(), &browser_url).unwrap();
            secrets.push(approved.code().to_owned());
            assert_eq!(visit(&approved.callback_url()).await, 302);
        }
        let last = ended(&bench.client, id).await;
        replies.push((
            format!("GET {path}"),
            bench.raw(&request("GET", &path, None)).await,
        ));
        if name != "cancelled" {
            signed_in(last);
            let tokens = fake.tokens(&name.into()).unwrap();
            secrets.extend([tokens.access, tokens.refresh]);
        }
        let at = starts.len() - 1;
        starts[at].1 = secrets;
    }
    for path in ["/v1/accounts", "/v1/server", "/v1/sessions"] {
        replies.push((
            format!("GET {path}"),
            bench.raw(&request("GET", path, None)).await,
        ));
    }
    let statuses: Vec<u16> = replies.iter().map(|(_, reply)| reply.status).collect();
    assert_eq!(
        statuses,
        [
            201, 200, 200, 201, 200, 200, 200, 201, 200, 204, 200, 200, 200, 200
        ]
    );

    bench.stop().await;
    let read = tokio::time::timeout(PATIENCE, following)
        .await
        .unwrap()
        .unwrap();
    let events = String::from_utf8_lossy(&read).into_owned();
    for kind in ["sign_in.started", "sign_in.ended", "account.added"] {
        assert!(
            events.contains(&format!("event: {kind}\n")),
            "no {kind}: {events}"
        );
    }
    let logged = lines.text();
    assert!(
        logged.contains("a sign-in saved its account"),
        "the sign-ins were logged: {logged}"
    );

    for (start, secrets) in &starts {
        let (links, rest) = secrets.split_at(4);
        // The links, with their state and challenge, are in their start's
        // reply and in no other.
        for secret in links {
            for (index, (route, reply)) in replies.iter().enumerate() {
                let held = String::from_utf8_lossy(&reply.bytes).contains(secret.as_str());
                assert_eq!(held, index == *start, "{route} and {secret}");
            }
        }
        // The code and the tokens are in no reply at all.
        for secret in rest {
            for (route, reply) in &replies {
                let text = String::from_utf8_lossy(&reply.bytes);
                assert!(!text.contains(secret.as_str()), "{route} gave {secret}");
            }
        }
        for secret in secrets {
            assert!(
                !events.contains(secret.as_str()),
                "the stream gave {secret}"
            );
            assert!(!logged.contains(secret.as_str()), "the log gave {secret}");
        }
    }
    // The email addresses an account's name and identity hold reach neither
    // the stream nor the log.
    for email in ["c@example.com", "d@example.com"] {
        assert!(!events.contains(email), "the stream gave {email}");
        assert!(!logged.contains(email), "the log gave {email}");
    }
}

#[tokio::test]
async fn a_refused_paste_is_a_422_with_its_sentence_and_an_unknown_sign_in_a_404() {
    let (bench, _fake) = signing(&[]).await;
    let client = &bench.client;
    let started = client.start_sign_in(&browser(None)).await.unwrap();
    let id = started.sign_in.id;
    let link = started.url.as_ref().unwrap().expose().to_owned();
    let refusals = [
        ("ac#another-state".to_owned(), PasteRefusal::StateMismatch),
        (link, PasteRefusal::AuthorizeLink),
        ("ac_123#".to_owned(), PasteRefusal::Partial),
    ];
    for (text, refusal) in refusals {
        let problem = refused(client.submit_code(id, &pasted(&text)).await);
        assert_eq!(
            (problem.status, problem.code),
            (422, ErrorCode::PasteRefused)
        );
        assert_eq!(
            problem.title.as_str(),
            "the pasted text cannot be used; the detail says why"
        );
        // The refusal's own sentence, which the command line prints as it
        // is before it asks again.
        assert_eq!(
            problem.detail.as_ref().map(Text::as_str),
            Some(refusal.to_string().as_str())
        );
        // The sign-in goes on waiting.
        assert_eq!(client.sign_in(id).await.unwrap(), started.sign_in);
    }

    // A sign-in the server does not know.
    let code = r#"{"text":"ac#state"}"#;
    let unknown = [
        ("GET", "/v1/logins/999", None),
        ("POST", "/v1/logins/999/code", Some(code)),
        ("DELETE", "/v1/logins/999", None),
    ];
    for (method, path, body) in unknown {
        let reply = bench.raw(&request(method, path, body)).await;
        assert_eq!(reply.status, 404, "{method} {path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::UnknownSignIn, "{method} {path}");
        assert_eq!(
            problem.title.as_str(),
            "no sign-in has this ID; one that ended more than ten minutes ago is forgotten"
        );
        assert_eq!(problem.detail, None, "{method} {path}");
    }
    // An ID that is not a whole number names no sign-in either.
    for id in ["abc", "-1", "1.5", "18446744073709551616"] {
        let routes = [
            ("GET", format!("/v1/logins/{id}"), None),
            ("POST", format!("/v1/logins/{id}/code"), Some(code)),
            ("DELETE", format!("/v1/logins/{id}"), None),
        ];
        for (method, path, body) in routes {
            let reply = bench.raw(&request(method, &path, body)).await;
            assert_eq!(reply.status, 404, "{method} {path}");
            let problem = reply.problem();
            assert_eq!(problem.code, ErrorCode::UnknownSignIn, "{method} {path}");
            assert_eq!(
                problem.detail.as_ref().map(Text::as_str),
                Some("a sign-in's ID is a whole number")
            );
        }
    }
    assert_eq!(client.sign_in(id).await.unwrap(), started.sign_in);
}

/// The body of `POST /v1/logins` for an import of the fake's account
/// `name`, whose access token expires at `expires_at`.
fn import(fake: &FakeAnthropic, name: &str, expires_at: tug_core::Time) -> NewSignIn {
    let tokens = fake.tokens(&name.into()).unwrap();
    NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Credential {
            credential: NewCredential {
                access_token: Secret::new(tokens.access),
                refresh_token: Some(Secret::new(tokens.refresh)),
                expires_at: wire(expires_at),
                refresh_expires_at: None,
            },
            identity: None,
        },
        routing: None,
    }
}

#[tokio::test]
async fn an_import_through_the_api_adds_the_account_and_says_whether_it_renewed() {
    let (bench, fake) = signing(&["c", "d"]).await;
    let client = &bench.client;
    let refreshes = || {
        fake.requests()
            .iter()
            .filter(|request| request.path == "/v1/oauth/token")
            .count()
    };

    // A login that is fresh: the profile is read with it, nothing is
    // renewed, and the reply that starts it has no link.
    let started = client
        .start_sign_in(&import(&fake, "c", NOW + 60 * MINUTE))
        .await
        .unwrap();
    assert_eq!((started.url, started.browser_url), (None, None));
    assert_eq!(
        started.sign_in.state,
        SignInState::Finishing {
            step: SignInStep::Identifying
        }
    );
    let signed = ended(client, started.sign_in.id).await;
    assert!(!signed.renewed);
    let (account, outcome, _) = signed_in(signed);
    assert_eq!(outcome, SignInOutcome::Added);
    assert_eq!(account.name.as_str(), "c@example.com");
    assert_eq!(account.source, Some(Source::Import));
    assert_eq!(refreshes(), 0);

    // A login that has expired: renewed first, and the sign-in says so,
    // which tells `tug import claude-code` that Claude Code is signed out.
    let started = client
        .start_sign_in(&import(&fake, "d", NOW - MINUTE))
        .await
        .unwrap();
    let signed = ended(client, started.sign_in.id).await;
    assert!(signed.renewed);
    let (account, outcome, _) = signed_in(signed);
    assert_eq!(outcome, SignInOutcome::Added);
    assert_eq!(account.name.as_str(), "d@example.com");
    assert_eq!(account.source, Some(Source::Import));
    assert_eq!(refreshes(), 1);

    // A credential the core cannot take, or a name an account may not have,
    // is refused before anything starts, and names the field and not its
    // value.
    let mut spaced = import(&fake, "c", NOW + 60 * MINUTE);
    let mut cut = spaced.clone();
    if let SignInMethod::Credential { credential, .. } = &mut spaced.method {
        credential.access_token = Secret::new("access with spaces");
    }
    if let SignInMethod::Credential { credential, .. } = &mut cut.method {
        credential.refresh_token = Some(Secret::new("refresh\ncut"));
    }
    for (new, field) in [(spaced, "access token"), (cut, "refresh token")] {
        let problem = refused(client.start_sign_in(&new).await);
        assert_eq!(
            (problem.status, problem.code),
            (400, ErrorCode::InvalidCredential)
        );
        let detail = format!("its {field} cannot be used");
        assert_eq!(
            problem.detail.as_ref().map(Text::as_str),
            Some(detail.as_str())
        );
    }
    let mut misnamed = import(&fake, "c", NOW + 60 * MINUTE);
    misnamed.name = Some("bad\nname".to_owned());
    let problem = refused(client.start_sign_in(&misnamed).await);
    assert_eq!(
        (problem.status, problem.code),
        (400, ErrorCode::InvalidName)
    );
    let problem = refused(client.start_sign_in(&browser(Some("   "))).await);
    assert_eq!(
        (problem.status, problem.code),
        (400, ErrorCode::InvalidName)
    );
    assert_eq!(client.accounts().await.unwrap().accounts.len(), 2);
}

#[tokio::test]
async fn a_fifth_sign_in_is_a_409_and_a_code_for_a_finished_one_is_a_409() {
    let (bench, _fake) = signing(&[]).await;
    let client = &bench.client;
    let mut started = Vec::new();
    for _ in 0..4 {
        started.push(client.start_sign_in(&browser(None)).await.unwrap());
    }
    let problem = refused(client.start_sign_in(&browser(None)).await);
    assert_eq!(
        (problem.status, problem.code),
        (409, ErrorCode::TooManySignIns)
    );
    assert_eq!(
        problem.title.as_str(),
        "four sign-ins are under way already"
    );

    // A cancelled one takes no code and no second cancel.
    let cancelled = started[0].sign_in.id;
    client.cancel_sign_in(cancelled).await.unwrap();
    // A code the token endpoint refuses fails its sign-in with the
    // endpoint's status, which `tug login` prints in its own sentence.
    let failing = &started[1];
    let state = parameter(failing.url.as_ref().unwrap().expose(), "state");
    client
        .submit_code(
            failing.sign_in.id,
            &pasted(&format!("made-up-code#{state}")),
        )
        .await
        .unwrap();
    let failed = ended(client, failing.sign_in.id).await;
    let path = format!("/v1/logins/{}", failing.sign_in.id);
    let reply = bench.raw(&request("GET", &path, None)).await;
    assert_eq!(
        json_of(&reply),
        json!({
            "id": failing.sign_in.id,
            "renewed": false,
            "state": "failed",
            "reason": "code_refused",
            "detail": "HTTP 400",
        })
    );
    assert!(matches!(
        failed.state,
        SignInState::Failed {
            reason: SignInFailure::CodeRefused,
            ..
        }
    ));
    for id in [cancelled, failing.sign_in.id] {
        let problem = refused(client.submit_code(id, &pasted("ac#state")).await);
        assert_eq!(
            (problem.status, problem.code),
            (409, ErrorCode::SignInNotWaiting)
        );
        assert_eq!(
            problem.title.as_str(),
            "the sign-in is not waiting for a code"
        );
        let problem = refused(client.cancel_sign_in(id).await);
        assert_eq!(
            (problem.status, problem.code),
            (409, ErrorCode::SignInNotWaiting)
        );
    }

    // Two have ended, so two more may start.
    for _ in 0..2 {
        client.start_sign_in(&browser(None)).await.unwrap();
    }
    assert_eq!(
        refused(client.start_sign_in(&browser(None)).await).code,
        ErrorCode::TooManySignIns
    );

    // A server that is stopping starts none, and the ones that waited
    // end as stopped.
    bench.core.shutdown(Duration::from_secs(1)).await;
    let problem = refused(client.start_sign_in(&browser(None)).await);
    assert_eq!((problem.status, problem.code), (503, ErrorCode::Stopping));
    let waited = client.sign_in(started[2].sign_in.id).await.unwrap();
    assert_eq!(
        waited.state,
        SignInState::Failed {
            reason: SignInFailure::Stopped,
            detail: None
        }
    );
}

#[tokio::test]
async fn an_import_older_than_the_login_on_file_fails_as_older_than_on_file() {
    // A second import of a login Tug has since replaced brings an older pair.
    // The server refuses it with the protocol's own word and changes nothing.
    let (bench, fake) = signing(&["c"]).await;
    let client = &bench.client;
    let started = client
        .start_sign_in(&import(&fake, "c", NOW + 60 * MINUTE))
        .await
        .unwrap();
    let (account, _, _) = signed_in(ended(client, started.sign_in.id).await);
    let on_file = account.login.as_ref().map(|login| login.expires_at);

    let started = client
        .start_sign_in(&import(&fake, "c", NOW + 30 * MINUTE))
        .await
        .unwrap();
    let older = ended(client, started.sign_in.id).await;
    assert_eq!(
        older.state,
        SignInState::Failed {
            reason: SignInFailure::OlderThanOnFile,
            detail: None,
        }
    );
    let json = serde_json::to_value(&older).unwrap();
    assert_eq!(json["reason"], "older_than_on_file");
    let list = client.accounts().await.unwrap();
    assert_eq!(list.accounts.len(), 1);
    let kept = list.accounts[0]
        .login
        .as_ref()
        .map(|login| login.expires_at);
    assert_eq!(kept, on_file);
}

#[tokio::test]
async fn long_lived_and_paste_sign_ins_follow_their_contract() {
    let (bench, fake) = signing(&["c", "d"]).await;
    let client = &bench.client;

    // Long-lived requires an explicit account name and is Anthropic-only.
    let problem = refused(
        client
            .start_sign_in(&NewSignIn {
                provider: None,
                name: None,
                method: SignInMethod::LongLived,
                routing: None,
            })
            .await,
    );
    assert_eq!((problem.status, problem.code), (400, ErrorCode::BadRequest));

    let problem = refused(
        client
            .start_sign_in(&NewSignIn {
                provider: Some(tug_protocol::Provider::Codex),
                name: Some("codex-ll".to_owned()),
                method: SignInMethod::LongLived,
                routing: None,
            })
            .await,
    );
    assert_eq!((problem.status, problem.code), (400, ErrorCode::BadRequest));

    // A valid long-lived sign-in is paste-only (no browser_url) and marks
    // login.long_lived = true with no refresh token.
    let started = client
        .start_sign_in(&NewSignIn {
            provider: None,
            name: Some("ll-work".to_owned()),
            method: SignInMethod::LongLived,
            routing: None,
        })
        .await
        .unwrap();
    assert!(started.browser_url.is_none());
    let url = started.url.as_ref().unwrap().expose();
    let approved = fake.authorize(&"c".into(), url).unwrap();
    client
        .submit_code(started.sign_in.id, &pasted(&approved.pasted_code()))
        .await
        .unwrap();
    let (account, outcome, unidentified) = signed_in(ended(client, started.sign_in.id).await);
    assert_eq!((outcome, unidentified), (SignInOutcome::Added, None));
    assert_eq!(account.name.as_str(), "ll-work");
    let login = account.login.as_ref().unwrap();
    assert!(login.long_lived);
    assert!(!login.renewable);

    // Paste-only sign-in skips the loopback listener (browser_url is None)
    // and completes via POST /v1/logins/{id}/code.
    let started = client
        .start_sign_in(&NewSignIn {
            provider: None,
            name: Some("remote-work".to_owned()),
            method: SignInMethod::Paste,
            routing: None,
        })
        .await
        .unwrap();
    assert!(started.browser_url.is_none());
    let url = started.url.as_ref().unwrap().expose();
    let approved = fake.authorize(&"d".into(), url).unwrap();
    client
        .submit_code(started.sign_in.id, &pasted(&approved.pasted_code()))
        .await
        .unwrap();
    let (account, outcome, _) = signed_in(ended(client, started.sign_in.id).await);
    assert_eq!(outcome, SignInOutcome::Added);
    assert_eq!(account.name.as_str(), "remote-work");
    let login = account.login.as_ref().unwrap();
    assert!(!login.long_lived);
    assert!(login.renewable);
}
