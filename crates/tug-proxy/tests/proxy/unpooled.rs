//! The paths that go up on the client's own credential: the identity and
//! control planes, the client's own token refresh, and the resend of a scope
//! 403. No account is chosen for them and nothing of the pool rides along.
//! And a pooled request whose account's token is renewed on the way.

use bytes::Bytes;
use http::{Method, Response, StatusCode};
use http_body_util::Full;
use serde_json::json;
use tug_providers::CORRELATION_HEADER;
use tug_testkit::{AccountId, SESSION_HEADER};

use http_body_util::BodyExt;

use crate::bench::{PATIENCE, Setup, WHOLE, sent, settled, whole};
use crate::through::{HTTP11, Mitm};
use crate::upstream::{Endless, Server};

#[tokio::test]
async fn a_client_path_keeps_the_clients_bearer_and_takes_no_account() {
    // "keeps the client's own credential" for each spelling of the identity
    // plane, the path forwarded exactly as sent;, a control-plane path with no
    // bearer borrows none;, the client bearer stays and `x-api-key` goes. No
    // account and no session take part.
    let bench = Setup::new(&["a"]).start().await;
    let mut events = bench.events();
    let own = [
        ("authorization", "Bearer client-own-token"),
        ("x-api-key", "tc-proxy-key"),
        (SESSION_HEADER, "own-1"),
    ];
    for path in [
        "/api/oauth/profile",
        "/%61pi/oauth/profile",
        "/api/oauth%2fprofile",
        "/v1/code/sessions/abc/worker/events",
        "/api/claude_cli/bootstrap?entrypoint=cli",
    ] {
        let answer = bench
            .client
            .call(bench.client.request(Method::GET, path, &own))
            .await
            .unwrap();
        // The fake knows no such bearer, and its answer comes back as it is.
        assert!(answer.status.is_client_error(), "{path}: {}", answer.status);
        assert!(
            answer.header(CORRELATION_HEADER.as_str()).is_some(),
            "{path}"
        );
        let up = bench.fake.requests().pop().unwrap();
        assert_eq!(up.path, path, "the path must go up exactly as sent");
        assert_eq!(
            up.header("authorization"),
            Some("Bearer client-own-token"),
            "{path}"
        );
        assert_eq!(up.header("x-api-key"), None, "{path}");
        assert_eq!(up.account, None, "{path}: an account's token went up");
    }
    let bare = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/claude_code/policy_limits", &[]),
        )
        .await
        .unwrap();
    assert!(bare.status.is_client_error());
    let up = bench.fake.requests().pop().unwrap();
    assert_eq!(
        up.header("authorization"),
        None,
        "a pooled bearer was borrowed"
    );
    assert_eq!(up.header("x-api-key"), None);
    // A body goes up with a method that has one, and the reply comes back
    // byte for byte through a tunnel too.
    let mut mitm = Mitm::open(&bench, &[HTTP11], None).await;
    let posted = mitm
        .to("/v1/code/sessions/abc/worker/events")
        .header("authorization", "Bearer client-own-token")
        .body(Full::new(Bytes::from_static(b"{\"events\":[1]}")))
        .unwrap();
    let answer = whole(mitm.send(posted).await.unwrap()).await.unwrap();
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let up = bench.fake.requests().pop().unwrap();
    assert_eq!(up.method, "POST");
    assert_eq!(up.body, b"{\"events\":[1]}");
    assert_eq!(up.header("authorization"), Some("Bearer client-own-token"));
    let opened: Vec<_> = sent(&mut events);
    assert!(
        opened.is_empty(),
        "a client path opened a flight: {opened:?}"
    );
    // And the pooled path still puts an account's token in.
    let pooled = bench.client.post("/v1/messages", &own[..1], WHOLE).await;
    assert_eq!(pooled.status, StatusCode::OK);
    assert_eq!(
        bench.fake.requests().pop().unwrap().account,
        Some(AccountId::new("a"))
    );
}

#[tokio::test]
async fn the_clients_refresh_goes_up_with_three_headers_and_its_body() {
    // "relayRaw forwards its three headers as sent", and its defaults when one
    // is missing: nothing else of the client's goes up, its credentials
    // included, and the body goes byte for byte. The fake does not know the
    // refresh token, and its refusal comes back as it is.
    let bench = Setup::new(&["a"]).max_body_bytes(64).start().await;
    let body = r#"{"grant_type":"refresh_token","refresh_token":"rt-client"}"#;
    let mut sent_up = bench.client.request(
        Method::POST,
        "/v1/oauth/token",
        &[
            ("content-type", "text/plain; label=a"),
            ("accept", "text/plain; label=b"),
            ("user-agent", "label-c"),
            ("authorization", "Bearer client-own-token"),
            ("x-api-key", "tc-proxy-key"),
            ("cookie", "session=1"),
        ],
    );
    *sent_up.body_mut() = Full::new(Bytes::from_static(body.as_bytes()));
    let answer = bench.client.call(sent_up).await.unwrap();
    assert!(answer.status.is_client_error(), "{}", answer.status);
    assert!(answer.header(CORRELATION_HEADER.as_str()).is_some());
    let up = bench.fake.requests().pop().unwrap();
    assert_eq!(up.path, "/v1/oauth/token");
    assert_eq!(up.body, body.as_bytes());
    let mut names: Vec<&str> = up.headers.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accept",
            "content-length",
            "content-type",
            "host",
            "user-agent"
        ]
    );
    assert_eq!(up.header("content-type"), Some("text/plain; label=a"));
    assert_eq!(up.header("accept"), Some("text/plain; label=b"));
    assert_eq!(up.header("user-agent"), Some("label-c"));

    let mut bare = bench.client.request(Method::POST, "/v1/oauth/token", &[]);
    *bare.body_mut() = Full::new(Bytes::from_static(b"{}"));
    bench.client.call(bare).await.unwrap();
    let up = bench.fake.requests().pop().unwrap();
    assert_eq!(up.header("content-type"), Some("application/json"));
    assert_eq!(up.header("accept"), Some("application/json"));
    assert_eq!(up.header("user-agent"), Some("node"));

    // "the token-refresh passthrough is capped too": a 413, and nothing goes
    // up.
    let before = bench.fake.requests().len();
    let mut large = bench.client.request(Method::POST, "/v1/oauth/token", &[]);
    *large.body_mut() = Full::new(Bytes::from(vec![b'x'; 65]));
    let answer = bench.client.call(large).await.unwrap();
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(bench.fake.requests().len(), before);
}

/// A 403 for a pooled token that lacks the scope a path needs, as Anthropic
/// sends one.
fn scope_refused() -> Response<Full<Bytes>> {
    let body = json!({
        "type": "error",
        "error": {
            "type": "permission_error",
            "message": "OAuth token does not meet scope requirement user:profile",
            "details": {"error_code": "oauth_scope_insufficient", "required_scopes": ["user:profile"], "match": "any"}
        }
    });
    Response::builder()
        .status(403)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

#[tokio::test]
async fn a_scope_403_on_a_get_goes_once_more_on_the_clients_bearer() {
    // A `GET` the pooled token draws a scope 403 on goes out once more with the
    // client's own bearer, and that reply is the client's. The fake answers no
    // such path, so a server of the test's stands in for the upstream.
    let upstream = Server::start(|seen| {
        if seen.header("authorization") == Some("Bearer client-own-token") {
            Response::builder()
                .header("content-type", "application/json")
                .header("keep-alive", "timeout=5")
                .header(CORRELATION_HEADER, "upstream-copy")
                .header("x-served", "client")
                .body(Full::new(Bytes::from_static(b"{\"ok\":true}")))
                .unwrap()
        } else {
            scope_refused()
        }
    })
    .await;
    let bench = Setup::new(&["a", "b"])
        .upstream(&upstream.origin())
        .start()
        .await;
    let own = [
        ("authorization", "Bearer client-own-token"),
        ("x-api-key", "tc"),
    ];
    let answer = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/profile-required?x=1", &own),
        )
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert_eq!(answer.text(), "{\"ok\":true}");
    assert_eq!(answer.header("x-served"), Some("client"));
    // The head every relayed reply gets: no hop header, and the proxy's own
    // request ID in place of the upstream's copy.
    assert_eq!(
        answer.header("keep-alive"),
        Some("timeout=120"),
        "the upstream's own"
    );
    assert_ne!(
        answer.header(CORRELATION_HEADER.as_str()),
        Some("upstream-copy")
    );
    let seen = upstream.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_ne!(
        seen[0].header("authorization"),
        Some("Bearer client-own-token")
    );
    assert_eq!(
        seen[1].header("authorization"),
        Some("Bearer client-own-token")
    );
    assert_eq!(seen[1].target, "/api/profile-required?x=1");
    assert_eq!(seen[1].header("x-api-key"), None);
    assert!(seen[1].body.is_empty());

    // "with no client bearer a scope 403 fails over as before": both
    // accounts are tried, and the client gets the pool's 502.
    let bare = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/profile-required", &[]),
        )
        .await
        .unwrap();
    assert_eq!(bare.status, StatusCode::BAD_GATEWAY);
    assert_eq!(upstream.seen().len(), 4);

    // A client path's reply gets the same head.
    let profile = bench
        .client
        .call(
            bench
                .client
                .request(Method::GET, "/api/oauth/profile", &own),
        )
        .await
        .unwrap();
    assert_eq!(profile.header("x-served"), Some("client"));
    assert_eq!(
        profile.header("keep-alive"),
        Some("timeout=120"),
        "the upstream's own"
    );
    assert_ne!(
        profile.header(CORRELATION_HEADER.as_str()),
        Some("upstream-copy")
    );
    assert_eq!(upstream.seen().len(), 5, "the client path took one call");

    // The resend goes with no body, so it states none: the client's
    // `content-length` would make an upstream read the next request on that
    // connection as this one's body. Tug drops it, as `prepare` does for a
    // `GET`.
    let mut with_body = bench
        .client
        .request(Method::GET, "/api/profile-required", &own);
    *with_body.body_mut() = Full::new(Bytes::from_static(b"HELLO"));
    let answer = bench.client.call(with_body).await.unwrap();
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let seen = upstream.seen();
    assert_eq!(seen.len(), 7, "{seen:?}");
    let (pooled, resend) = (&seen[5], &seen[6]);
    assert_eq!(pooled.header("content-length"), None);
    assert_eq!(
        resend.header("authorization"),
        Some("Bearer client-own-token")
    );
    assert_eq!(
        resend.header("content-length"),
        None,
        "a length with no body"
    );
    assert!(resend.body.is_empty());
}

#[tokio::test]
async fn a_token_is_refreshed_on_the_way() {
    // "control: a renewal that works is used, and the request is served with
    // the new token": the account's token has expired, the core renews it at
    // the fake's token endpoint, and the request goes up once, with the new
    // token, never the old.
    let bench = Setup::new(&["a"]).expired("a").start().await;
    let before = bench.fake.tokens(&AccountId::new("a")).unwrap();
    let answer = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let after = bench.fake.tokens(&AccountId::new("a")).unwrap();
    assert_ne!(after.access, before.access, "the token was not renewed");
    let ups = bench.fake.requests();
    let paths: Vec<&str> = ups.iter().map(|up| up.path.as_str()).collect();
    assert_eq!(paths, ["/v1/oauth/token", "/v1/messages"]);
    let bearer = format!("Bearer {}", after.access);
    assert_eq!(ups[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(ups[1].account, Some(AccountId::new("a")));
}

#[tokio::test]
async fn a_client_path_whose_upstream_cannot_be_reached_is_a_502() {
    // "Upstream unreachable": the client's own paths and its refresh, with
    // nothing listening where the upstream is.
    let freed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone = format!("http://{}", freed.local_addr().unwrap());
    drop(freed);
    let bench = Setup::new(&["a"]).upstream(&gone).start().await;
    for (method, path) in [
        (Method::GET, "/api/oauth/profile"),
        (Method::POST, "/v1/oauth/token"),
    ] {
        let answer = bench
            .client
            .call(bench.client.request(method.clone(), path, &[]))
            .await
            .unwrap();
        assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{method} {path}");
        assert_eq!(answer.json()["error"]["message"], "Upstream unreachable");
    }
}

#[tokio::test]
async fn a_client_path_streams_its_body_whole_and_takes_no_place_in_the_gate() {
    // Client-credential paths stream their body without a size cap and bypass
    // the pooled admission gate, so a 100 KiB body still completes while the
    // pooled gate's single slot is occupied and `max_body_bytes` is 1 KiB.
    let bench = Setup::new(&["a"])
        .max_body_bytes(1024)
        .proxy("upstream_max_sockets = 1\nupstream_max_queue = 0")
        .start()
        .await;
    let gate = tug_testkit::Gate::new();
    bench.fake.script(
        tug_testkit::Rule::next(tug_testkit::Reply::Text("held".to_owned())).held_by(&gate),
    );
    let client = bench.client;
    let first = tokio::spawn(async move { client.post("/v1/messages", &[], WHOLE).await });
    tokio::time::timeout(crate::bench::PATIENCE, gate.wait_until_held(1))
        .await
        .unwrap();
    // The gate is full: a pooled request is turned away.
    let refused = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);

    let large: Vec<u8> = (0..100 * 1024).map(|n| b'a' + (n % 26) as u8).collect();
    let mut posted = bench.client.request(
        Method::POST,
        "/v1/code/sessions/abc/worker/events",
        &[("authorization", "Bearer client-own-token")],
    );
    *posted.body_mut() = Full::new(Bytes::from(large.clone()));
    let answer = bench.client.call(posted).await.unwrap();
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.text());
    let up = bench.fake.requests().pop().unwrap();
    assert_eq!(up.path, "/v1/code/sessions/abc/worker/events");
    assert!(up.body == large, "the body did not go up whole");
    assert_eq!(up.header("authorization"), Some("Bearer client-own-token"));

    gate.open();
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
}

#[tokio::test]
async fn a_client_that_stops_reading_slows_the_upstream_of_a_client_path() {
    // `upstreamRes.pipe(res)`: a client path's reply is written as the client
    // takes it. A Remote Control stream that never ends stands in for one;
    // while the client holds still, the upstream is held to what the buffers
    // between take, and it goes on when the client does.
    let endless = Endless::start().await;
    let bench = Setup::new(&["a"]).upstream(&endless.origin()).start().await;
    let request = bench.client.request(
        Method::GET,
        "/v1/code/sessions/abc/worker/events/stream",
        &[("authorization", "Bearer client-own-token")],
    );
    let (head, driver) = bench.client.held(request).await;
    let head = head.unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    let mut body = head.into_body();
    tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
    let held = settled(|| endless.written()).await;
    assert!(
        held < 64 * 1024 * 1024,
        "the upstream wrote {held} bytes to a client that stopped"
    );
    let mut read = 0;
    while read < 2 * held {
        let frame = tokio::time::timeout(PATIENCE, body.frame()).await.unwrap();
        read += frame.unwrap().unwrap().into_data().unwrap().len() as u64;
    }
    let resumed = settled(|| endless.written()).await;
    assert!(
        resumed > held,
        "reading on let the upstream go on: {held} then {resumed}"
    );
    driver.abort();
}
