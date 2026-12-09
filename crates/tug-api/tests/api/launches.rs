//! `POST /v1/launches` and `POST /v1/launches/{id}/end`.

use serde_json::json;
use tug_core::{Event, Exit, LaunchId};
use tug_protocol::{Client, ClientMode, ErrorCode, LaunchEnd, NewLaunch};

use crate::bench::{Setup, refused, request};

fn new_launch(mode: ClientMode) -> NewLaunch {
    NewLaunch {
        client: Client::ClaudeCode,
        cwd: "/work/tug".to_owned(),
        pid: 4242,
        mode,
        claude_config_dir: Some("/work/.claude".to_owned()),
        profile: None,
        rule: None,
    }
}

#[tokio::test]
async fn a_launch_is_registered_and_ended_and_its_token_is_given_once() {
    let bench = Setup::new().start().await;
    let first = bench
        .client
        .register_launch(&new_launch(ClientMode::Mitm))
        .await
        .unwrap();
    let second = bench
        .client
        .register_launch(&new_launch(ClientMode::BaseUrl))
        .await
        .unwrap();
    assert_ne!(first.id, second.id);
    assert_ne!(first.token, second.token);
    // The token is URL-safe: base-URL mode puts it in the client's path.
    for token in [&first.token, &second.token] {
        let text = token.expose();
        assert!(!text.is_empty());
        assert!(
            text.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }
    assert_eq!(bench.disk.saved(), ["launch", "launch"]);
    // Each launch is kept as `tug claude` described it.
    let described = |mode| {
        json!({
            "client": "claude-code",
            "cwd": "/work/tug",
            "pid": 4242,
            "mode": mode,
            "claude_config_dir": "/work/.claude",
            "profile": null,
            "rule_id": null,
        })
    };
    assert_eq!(
        bench.disk.bodies(),
        [described("mitm"), described("base-url")]
    );

    // A request that presents the token is matched to its launch.
    assert_eq!(
        bench.core.launch_of(first.token.expose()),
        Some(LaunchId::from(first.id))
    );
    // No other reply gives the token: the server state and the list hold
    // none, and the routes have no way to read a launch back.
    let state = serde_json::to_string(&bench.client.server().await.unwrap()).unwrap();
    let accounts = serde_json::to_string(&bench.client.accounts().await.unwrap()).unwrap();
    for reply in [state, accounts] {
        assert!(!reply.contains(first.token.expose()));
        assert!(!reply.contains(second.token.expose()));
    }

    let (_, mut events) = bench.core.subscribe();
    let end = LaunchEnd {
        exit_code: Some(3),
        signal: Some(15),
    };
    bench.client.end_launch(first.id, &end).await.unwrap();
    assert_eq!(bench.disk.saved(), ["launch", "launch", "launch ended"]);
    // The event says how the client ended.
    let ended = loop {
        let stamped = events.recv().await.unwrap();
        if let Event::LaunchEnded { launch, exit } = stamped.event {
            break (launch, exit);
        }
    };
    assert_eq!(
        ended,
        (
            LaunchId::from(first.id),
            Exit {
                code: Some(3),
                signal: Some(15)
            }
        )
    );
    // Its token is not known after.
    assert_eq!(bench.core.launch_of(first.token.expose()), None);
    assert_eq!(
        bench.core.launch_of(second.token.expose()),
        Some(LaunchId::from(second.id))
    );
}

#[tokio::test]
async fn ending_a_launch_that_is_not_running_is_a_404() {
    let bench = Setup::new().start().await;
    let end = LaunchEnd::default();
    let problem = refused(bench.client.end_launch(7, &end).await);
    assert_eq!(problem.status, 404);
    assert_eq!(problem.code, ErrorCode::UnknownLaunch);
    assert_eq!(
        problem.detail.unwrap().as_str(),
        "launch 7 has ended or was never registered"
    );

    // A launch ended once has ended.
    let launch = bench
        .client
        .register_launch(&new_launch(ClientMode::Mitm))
        .await
        .unwrap();
    bench.client.end_launch(launch.id, &end).await.unwrap();
    let again = refused(bench.client.end_launch(launch.id, &end).await);
    assert_eq!(again.code, ErrorCode::UnknownLaunch);

    // An ID that is not a number names no launch.
    for path in [
        "/v1/launches/abc/end",
        "/v1/launches/-1/end",
        "/v1/launches/1.5/end",
    ] {
        let reply = bench.raw(&request("POST", path, Some("{}"))).await;
        assert_eq!(reply.status, 404, "{path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::UnknownLaunch, "{path}");
        assert_eq!(
            problem.detail.unwrap().as_str(),
            "a launch's ID is a whole number"
        );
    }
}

#[tokio::test]
async fn a_launch_the_store_did_not_save_is_a_500_and_has_no_token() {
    let bench = Setup::new().start().await;
    let launch = bench
        .client
        .register_launch(&new_launch(ClientMode::Mitm))
        .await
        .unwrap();
    bench.disk.refuse();
    let problem = refused(
        bench
            .client
            .register_launch(&new_launch(ClientMode::Mitm))
            .await,
    );
    assert_eq!((problem.status, problem.code), (500, ErrorCode::NotSaved));
    assert_eq!(problem.detail, None);

    // An end the store did not save leaves the launch running.
    let end = LaunchEnd::default();
    let problem = refused(bench.client.end_launch(launch.id, &end).await);
    assert_eq!((problem.status, problem.code), (500, ErrorCode::NotSaved));
    assert_eq!(
        bench.core.launch_of(launch.token.expose()),
        Some(LaunchId::from(launch.id))
    );
}

#[tokio::test]
async fn a_body_with_a_field_of_a_newer_revision_is_served() {
    // Within `/v1` a change only adds, so a newer client's extra field is
    // read past, and a field the route has as optional may be left out.
    let bench = Setup::new().start().await;
    let body =
        r#"{"client":"claude-code","cwd":"/work","pid":1,"mode":"base-url","rules":["later"]}"#;
    let reply = bench
        .raw(&request("POST", "/v1/launches", Some(body)))
        .await;
    assert_eq!(reply.status, 201);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    let launch: tug_protocol::Launch = serde_json::from_slice(&reply.body).unwrap();

    let path = format!("/v1/launches/{}/end", launch.id);
    let reply = bench
        .raw(&request("POST", &path, Some(r#"{"signal":15,"cpu":1}"#)))
        .await;
    assert_eq!(reply.status, 204);
    assert!(reply.body.is_empty());
}
