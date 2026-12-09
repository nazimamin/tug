//! What the proxy refuses before any account is chosen: a request a browser
//! page made, a path with a dot segment, and a body that names a routed key
//! twice. Nothing of them goes up. And the launch a path's prefix names.

use std::sync::Arc;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::Full;
use tug_core::{Event, LaunchId, SessionId, Stamped};
use tug_testkit::SESSION_HEADER;

use crate::bench::{Setup, WHOLE, sent};

#[tokio::test]
async fn a_page_cannot_spend_the_pool() {
    // "a page cannot spend fleet quota through /v1/messages cross-origin", both
    // marks a browser sets.
    let bench = Setup::new(&["a"]).start().await;
    for mark in [
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let answer = bench.client.post("/v1/messages", &[mark], WHOLE).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{mark:?}");
        let message = answer.json()["error"]["message"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(message.contains("cross-origin"), "{message}");
    }
    // A page behind a name that rebinds to this machine sends its own name as
    // the `Host`.
    let request = Request::post("/v1/messages")
        .header("host", "attacker.example")
        .header("sec-fetch-site", "same-origin")
        .body(Full::new(Bytes::from_static(WHOLE.as_bytes())))
        .unwrap();
    let rebound = bench.client.call(request).await.unwrap();
    assert_eq!(rebound.status, StatusCode::FORBIDDEN);
    assert!(rebound.text().contains("Host header"), "{}", rebound.text());
    assert!(
        bench.fake.requests().is_empty(),
        "a refused request went up"
    );

    // The same request from a client that is no browser goes up.
    let plain = bench.client.post("/v1/messages", &[], WHOLE).await;
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a"]);
}

#[tokio::test]
async fn a_dot_segment_and_a_key_named_twice_are_400() {
    // And:145: a dot segment, in any spelling the URL parser would resolve, is
    // refused before the path is classified, so a pooled token never reaches
    // the path it hides.
    let bench = Setup::new(&["a"]).start().await;
    for path in [
        "/v1/messages/../../api/oauth/profile",
        "/v1/messages/%2e%2e/%2e%2e/api/oauth/profile",
        "/v1/messages/..%2f..%2fapi/oauth/profile",
        "/v1/messages%5c..%5c..%5capi/oauth/profile",
        "/v1/messages/./count_tokens",
        "/api/event_logging/../oauth/profile",
        "/tug-launch/t/../../api/oauth/profile",
    ] {
        let answer = bench.client.post(path, &[], WHOLE).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{path}");
        let error = &answer.json()["error"];
        assert_eq!(error["type"], "invalid_request_error", "{path}");
        assert!(
            error["message"].as_str().unwrap().contains("dot-segments"),
            "{path}"
        );
    }
    // A body that names `model` twice: which one Anthropic reads is not known,
    // so it cannot be routed. A which reads the first.
    let twice = r#"{"model":"claude-haiku-4-5","model":"claude-fable-5","messages":[]}"#;
    let answer = bench.client.post("/v1/messages", &[], twice).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(answer.text().contains("\\\"model\\\""), "{}", answer.text());
    assert!(
        bench.fake.requests().is_empty(),
        "a refused request went up"
    );
}

const TOKEN: &str = "0f6b7f2a1c3d4e5f8a9b0c1d2e3f4a5b0f6b7f2a1c3d4e5f8a9b0c1d2e3f4a5b";

#[tokio::test]
async fn a_launch_prefix_names_the_launch_and_is_cut_off_before_the_path_goes_up() {
    // `ANTHROPIC_BASE_URL=http://127.0.0.1:3457/tug-launch/<token>`: the
    // session the request opens belongs to the launch, and the path goes up as
    // if the prefix were not there cuts its `/tc-acct/<pin>/` prefix off.
    let bench = Setup::new(&["a"]).launch(7, TOKEN).start().await;
    let mut events = bench.events();
    let path = format!("/tug-launch/{TOKEN}/v1/messages?beta=true");
    let answer = bench
        .client
        .post(&path, &[(SESSION_HEADER, "launched-1")], WHOLE)
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert_eq!(bench.fake.requests()[0].path, "/v1/messages?beta=true");
    let seen = |events: &mut tokio::sync::broadcast::Receiver<Arc<Stamped>>| {
        sent(events)
            .into_iter()
            .filter_map(|event| {
                if let Event::SessionSeen { session, launch } = event {
                    Some((session, launch))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    let session = |id: &str| SessionId::try_from(id).unwrap();
    assert_eq!(
        seen(&mut events),
        [(session("launched-1"), Some(LaunchId::from(7)))]
    );

    // A token the core does not know is served as a session with no launch,
    // and reported once, without the token.
    let path = "/tug-launch/not-a-launch/v1/messages";
    let answer = bench
        .client
        .post(path, &[(SESSION_HEADER, "stray-1")], WHOLE)
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    let events_after = sent(&mut events);
    assert!(
        events_after.contains(&Event::UnknownLaunchToken),
        "{events_after:?}"
    );
    assert!(events_after.contains(&Event::SessionSeen {
        session: session("stray-1"),
        launch: None
    }));
    assert_eq!(bench.fake.requests()[1].path, "/v1/messages");
}

#[tokio::test]
async fn a_launch_prefix_not_in_its_full_form_is_a_404_and_nothing_goes_up() {
    // A launch token is a secret, and the provider is a third party: a target
    // whose first segment is the launch prefix but whose token was not cut off,
    // in any spelling the classification reads as that segment, is answered
    // here and never sent up. The proxy answers an unknown pin with a 404.
    let bench = Setup::new(&["a"]).launch(7, TOKEN).start().await;
    for target in [
        format!("/tug-launch/{TOKEN}"),
        format!("/tug-launch/{TOKEN}?beta=true"),
        format!("//tug-launch/{TOKEN}/v1/messages"),
        format!("/TUG-LAUNCH/{TOKEN}/v1/messages"),
        format!("/%74ug-launch/{TOKEN}/v1/messages"),
        format!("/tug-launch%2F{TOKEN}%2Fv1/messages"),
        format!("/%2Ftug-launch/{TOKEN}/v1/messages"),
        "/tug-launch//v1/messages".to_owned(),
        "/tug-launch".to_owned(),
    ] {
        let answer = bench.client.post(&target, &[], WHOLE).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{target}");
        assert_eq!(
            answer.json()["error"]["type"],
            "not_found_error",
            "{target}"
        );
        assert!(
            !answer.text().contains(TOKEN),
            "{target}: the token came back"
        );
        assert!(
            answer
                .headers
                .values()
                .all(|value| !value.to_str().unwrap_or_default().contains(TOKEN)),
            "{target}"
        );
    }
    assert!(
        bench.fake.requests().is_empty(),
        "a near miss of the launch prefix went up: {:?}",
        bench
            .fake
            .requests()
            .iter()
            .map(|r| r.path.clone())
            .collect::<Vec<_>>()
    );
    // A first segment that only begins with the prefix's name is another
    // path, and goes up as one.
    let other = bench
        .client
        .post("/tug-launchx/t/v1/messages", &[], WHOLE)
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    assert_eq!(bench.fake.requests().len(), 1);
}
