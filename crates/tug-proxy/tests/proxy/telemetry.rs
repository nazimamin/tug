//! Claude Code's telemetry batches, under the three values of
//! `proxy.event_logging`.

use http::StatusCode;
use tug_core::{Event, SessionId};
use tug_testkit::{AccountId, SESSION_HEADER};

use crate::bench::{STREAM, Setup, sent};

const BATCH: &str = "/api/event_logging/v2/batch";

#[tokio::test]
async fn telemetry_is_answered_here_under_block_and_goes_up_under_hide_and_show() {
    // "'block' answers 200 locally without forwarding or displaying";, "'hide'
    // forwards upstream but suppresses the activity entry";, "'show' forwards
    // and displays". The activity entry is the session the batch would count
    // on.
    let session = SessionId::try_from("telemetry-1").unwrap();
    let opened = Event::SessionSeen {
        session: session.clone(),
        launch: None,
    };
    for (mode, goes_up, counted) in [
        ("block", false, false),
        ("hide", true, false),
        ("show", true, true),
    ] {
        let bench = Setup::new(&["a"])
            .proxy(&format!("event_logging = \"{mode}\""))
            .start()
            .await;
        let mut events = bench.events();
        let answer = bench
            .client
            .post(
                BATCH,
                &[(SESSION_HEADER, session.as_str())],
                r#"{"events":[]}"#,
            )
            .await;
        let ups = bench.fake.requests();
        if goes_up {
            assert_eq!(ups.len(), 1, "{mode}");
            assert_eq!(ups[0].path, BATCH);
            assert_eq!(ups[0].account, Some(AccountId::new("a")), "{mode}");
            // The fake serves no telemetry path; its answer is relayed.
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{mode}");
        } else {
            assert!(ups.is_empty(), "{mode}");
            assert_eq!(answer.status, StatusCode::OK);
            assert_eq!(answer.text(), "{}");
            assert_eq!(answer.header("content-type"), Some("application/json"));
        }
        assert_eq!(sent(&mut events).contains(&opened), counted, "{mode}");
    }

    // :80, "non-telemetry requests are always forwarded and displayed, even
    // in block mode".
    let bench = Setup::new(&["a"])
        .proxy("event_logging = \"block\"")
        .start()
        .await;
    let mut events = bench.events();
    let answer = bench
        .client
        .post(
            "/v1/messages",
            &[(SESSION_HEADER, session.as_str())],
            STREAM,
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(bench.served(), ["a"]);
    assert!(sent(&mut events).contains(&opened));
}
