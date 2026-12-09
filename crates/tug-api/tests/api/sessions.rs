//! `GET /v1/sessions`: the client sessions the server remembers, all of
//! them or those on one account.

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use tug_core::{After, End, Head, Step};
use tug_domain::Readings;
use tug_protocol::{
    AccountRef, DecisionAnswer, ErrorCode, Family, LastDecision, PassedOver, PassedOverWhy,
    ServeHow, Session, SessionModel, Tokens,
};
use tug_providers::{PathClass, read_request};

use crate::bench::{Bench, NOW, Setup, refused, request, wire};

/// Serves one Opus completion of `session` to its end, and says which
/// account it went to.
async fn serve(bench: &Bench, session: &str) -> u64 {
    let mut headers = HeaderMap::new();
    headers.insert(
        tug_testkit::SESSION_HEADER,
        HeaderValue::from_str(session).unwrap(),
    );
    let body = br#"{"model":"claude-opus-5","messages":[]}"#;
    let facts = read_request(&headers, body).unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(lease) = flight.next().await else {
        panic!("the request was not sent");
    };
    let account = u64::from(lease.account());
    let head = Head::Answered {
        status: 200,
        readings: Readings::default(),
    };
    assert_eq!(flight.head(lease, head), After::Relay);
    flight.end(End::Completed {
        status: StatusCode::OK,
        usage: None,
    });
    drop(flight);
    account
}

/// The IDs of the sessions of `GET /v1/sessions` with `account`.
async fn on(bench: &Bench, account: Option<u64>) -> Vec<String> {
    let list = bench.client.sessions(account).await.unwrap();
    list.sessions
        .iter()
        .map(|session| session.id.as_str().to_owned())
        .collect()
}

#[tokio::test]
async fn the_session_list_can_be_narrowed_to_one_account() {
    // The owner's scenario F4 through the API: the sessions on an account
    // are the one list read by account.
    let bench = Setup::new()
        .config("[pool.storm_ramp]\nenabled = false\n")
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;
    assert_eq!(serve(&bench, "a").await, 1);
    bench.client.switch_account(2).await.unwrap();
    assert_eq!(serve(&bench, "b").await, 2);

    let list = bench.client.sessions(None).await.unwrap();
    assert_eq!(
        list.last_event.as_str(),
        bench.core.subscribe().0.to_string()
    );
    // Newest activity first, and by ID at the same moment.
    assert_eq!(on(&bench, None).await, ["a", "b"]);
    assert_eq!(on(&bench, Some(1)).await, ["a"]);
    assert_eq!(on(&bench, Some(2)).await, ["b"]);

    let work = AccountRef {
        id: 1,
        name: Some("work".into()),
    };
    let a = Session {
        id: "a".into(),
        launch: None,
        folder: None,
        title: None,
        first_seen: wire(NOW),
        last_seen: wire(NOW),
        active: true,
        in_flight: 0,
        requests: 1,
        conversations: 1,
        models: vec![SessionModel {
            model: "claude-opus-5".into(),
            family: Family::Opus,
            account: Some(work.clone()),
            placed_at: Some(wire(NOW)),
            requests: 1,
            tokens: Tokens::default(),
        }],
        last_decision: Some(LastDecision {
            at: wire(NOW),
            answer: DecisionAnswer::Serve {
                account: work,
                how: ServeHow::Current,
            },
            // The other account could serve, and ranked below the current
            // one.
            passed_over: vec![PassedOver {
                account: AccountRef {
                    id: 2,
                    name: Some("spare".into()),
                },
                why: PassedOverWhy::Ranked,
                reason: None,
            }],
        }),
        starved: 0,
    };
    assert_eq!(list.sessions[0], a);

    // An account the pool does not have is a 404; a query the route does
    // not take is a 400.
    let problem = refused(bench.client.sessions(Some(3)).await);
    assert_eq!(
        (problem.status, problem.code),
        (404, ErrorCode::UnknownAccount)
    );
    for query in [
        "account=x",
        "account=",
        "accounts=1",
        "account=1&account=2",
        "account=-1",
    ] {
        let path = format!("/v1/sessions?{query}");
        let reply = bench.raw(&request("GET", &path, None)).await;
        assert_eq!(reply.status, 400, "{query}");
        assert_eq!(reply.problem().code, ErrorCode::BadRequest, "{query}");
    }
}

/// An account that has left the pool has one shape on the wire, its ID and no
/// name, wherever a session still names it.
#[tokio::test]
async fn an_account_that_left_the_pool_is_named_by_its_id_alone() {
    let bench = Setup::new()
        .config("[pool.storm_ramp]\nenabled = false\n")
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .start()
        .await;
    assert_eq!(serve(&bench, "a").await, 1);
    bench.client.remove_account(1).await.unwrap();

    let list = bench.client.sessions(None).await.unwrap();
    let decision = list.sessions[0].last_decision.as_ref().unwrap();
    let DecisionAnswer::Serve { account, .. } = &decision.answer else {
        panic!("{decision:?}");
    };
    let gone = AccountRef { id: 1, name: None };
    assert_eq!(account, &gone);
    let json = serde_json::to_value(&list).unwrap();
    assert_eq!(
        json["sessions"][0]["last_decision"]["answer"]["account"],
        serde_json::json!({"id": 1, "name": null})
    );
    // The account still in the pool keeps its name.
    assert_eq!(
        decision.passed_over[0].account,
        AccountRef {
            id: 2,
            name: Some("spare".into())
        }
    );
}
