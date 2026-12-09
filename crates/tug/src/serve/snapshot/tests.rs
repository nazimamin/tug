//! What the store kept, through `start`, into a running core: each test
//! writes a state folder through a real store, reads it back as a start
//! does, and asks the core.

use std::time::Duration;

use http::Uri;
use serde_json::json;
use tug_core::net::Origin;
use tug_core::{Core, LaunchId};
use tug_providers::{API_ORIGIN, PROFILE_URL, TOKEN_ENDPOINT};
use tug_store::{Body, Secret};

use super::*;
use crate::serve::testing::{
    Captured, Folder, START, add, clock, credential, id, ids, keep, launch_token, register, served,
    start_from, wait, weekly,
};

const SHUTDOWN: Duration = Duration::from_secs(5);

/// The account IDs of a start, in the pool's order.
fn order(start: &Start) -> Vec<u64> {
    let accounts: Vec<AccountId> = start.accounts.iter().map(Account::id).collect();
    ids(&accounts)
}

/// The account IDs that have a login in a start.
fn logged_in(start: &Start) -> Vec<u64> {
    ids(start.logins.iter().map(|(account, _)| account))
}

#[tokio::test]
async fn a_core_started_from_a_snapshot_has_its_accounts_tokens_and_launches() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 7, "work");
        add(&store, 3, "spare");
        keep(&store, 7);
        keep(&store, 3);
        register(&store, 1);
        register(&store, 2);
    }
    let config = "[accounts.spare]\npriority = -1\n";
    let (start, _store) = start_from(&folder, config);
    assert_eq!(order(&start), [7, 3]);
    assert_eq!(logged_in(&start), [3, 7]);
    assert_eq!(start.launches.len(), 2);
    for (account, kept) in &start.logins {
        assert_eq!(kept, &credential(u64::from(*account)));
    }

    let core = Core::start(start).unwrap().core;
    for number in [1, 2] {
        assert_eq!(
            core.launch_of(&launch_token(number)),
            Some(LaunchId::from(number))
        );
    }
    assert_eq!(core.launch_of(&launch_token(9)), None);
    // `spare` comes second in the store and first by its priority, and goes
    // out with its own token.
    let sent = served(&core).await;
    assert_eq!(sent, Some((id(3), "access-token-3".to_owned())));
    core.shutdown(SHUTDOWN).await;
}

/// The store's order breaks every tie in the domain, so it reaches the pool
/// as it is: of accounts with one priority, the first stored serves.
#[tokio::test]
async fn the_pool_keeps_the_stores_order() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        for (number, name) in [(5, "five"), (2, "two"), (9, "nine")] {
            add(&store, number, name);
            keep(&store, number);
        }
    }
    let (start, _store) = start_from(&folder, "");
    assert_eq!(order(&start), [5, 2, 9]);
    let running = Core::start(start).unwrap();
    assert_eq!(served(&running.core).await.map(|(id, _)| id), Some(id(5)));
    running.core.shutdown(SHUTDOWN).await;
}

/// The store keeps neither an account's priority nor its thresholds: both
/// come from the account's table in the config, and the defaults with none.
/// The two accounts' weeks reset together, so with one priority the first
/// stored ranks first, unless its own threshold puts it out.
#[tokio::test]
async fn each_account_takes_its_priority_and_thresholds_from_the_config() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
        add(&store, 2, "spare");
        keep(&store, 1);
        keep(&store, 2);
        weekly(&store, 1, 0.6);
        weekly(&store, 2, 0.1);
    }
    let cases = [
        ("", 1),
        ("[accounts.work]\nswitch_threshold = 0.5\n", 2),
        ("[accounts.spare]\npriority = -3\n", 2),
        ("[accounts.other]\npriority = -3\n", 1),
    ];
    for (config, serves) in cases {
        let (start, _store) = start_from(&folder, config);
        for account in &start.accounts {
            let table = start.config.config().account(account.name());
            assert_eq!(account.priority(), table.priority(), "{config}");
            assert_eq!(account.thresholds(), table.thresholds(), "{config}");
        }
        let running = Core::start(start).unwrap();
        let sent = served(&running.core).await.map(|(id, _)| id);
        assert_eq!(sent, Some(id(serves)), "{config}");
        running.core.shutdown(SHUTDOWN).await;
    }
}

/// A crash between the two writes of an added account leaves one of them.
/// An account with no credential has no login, so the core puts it in error
/// and it serves nothing. A credential with no account is left out, with
/// one line that names its ID.
#[tokio::test]
async fn an_account_with_no_login_serves_nothing_and_a_login_with_no_account_is_logged() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
        add(&store, 2, "spare");
        keep(&store, 2);
        keep(&store, 9);
    }
    let captured = Captured::new();
    let config = "[accounts.work]\npriority = -1\n";
    let (start, _store) = start_from(&folder, config);
    assert_eq!(order(&start), [1, 2]);
    assert_eq!(logged_in(&start), [2]);
    let orphan = captured.lines("has no account");
    assert_eq!(orphan.len(), 1, "{}", captured.text());
    assert!(orphan[0].contains("account=9"), "{orphan:?}");

    let running = Core::start(start).unwrap();
    let sent = served(&running.core).await;
    assert_eq!(sent, Some((id(2), "access-token-2".to_owned())));
    // The core says so itself, once, and the wiring adds nothing.
    assert_eq!(captured.lines("has no account").len(), 1);
    running.core.shutdown(SHUTDOWN).await;
}

/// A credential the core cannot read is logged by its account's ID, never
/// by its content, and the account starts as one with no credential does.
#[tokio::test]
async fn a_credential_the_core_cannot_read_is_left_out_and_logged_by_its_id() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        add(&store, 1, "work");
        add(&store, 2, "spare");
        keep(&store, 2);
        let unread = tug_store::Credential::new(
            Secret::from("access-token-1"),
            Some(Secret::from("refresh-token-1")),
            START,
            Body::new(2, json!({ "email": "account-1@example.com" })),
        );
        wait(|done| store.replace_credential(id(1), unread, done)).unwrap();
    }
    let captured = Captured::new();
    let (start, _store) = start_from(&folder, "");
    assert_eq!(logged_in(&start), [2]);
    let unread = captured.lines("cannot be read");
    assert_eq!(unread.len(), 1, "{}", captured.text());
    assert!(unread[0].contains("account=1"), "{unread:?}");
    for secret in ["access-token-1", "refresh-token-1", "example.com"] {
        assert!(!captured.text().contains(secret), "{}", captured.text());
    }
    let running = Core::start(start).unwrap();
    assert_eq!(served(&running.core).await.map(|(id, _)| id), Some(id(2)));
    running.core.shutdown(SHUTDOWN).await;
}

/// Ended launches are not restored across restarts, while active launches keep
/// their token hashes.
#[tokio::test]
async fn a_launch_that_ended_is_not_restored() {
    let folder = Folder::new();
    {
        let (_, store) = folder.open();
        register(&store, 1);
        register(&store, 2);
        let ended = tug_store::LaunchId::from(2);
        wait(|done| store.end_launch(ended, START, done)).unwrap();
    }
    let (start, _store) = start_from(&folder, "");
    let restored: Vec<u64> = start.launches.iter().map(|kept| kept.id.into()).collect();
    assert_eq!(restored, [1]);
    assert_eq!(start.launches[0].started_at, START);
    assert_eq!(
        start.launches[0].body,
        (1, json!({ "client": "claude-code", "pid": 1 }))
    );
    let running = Core::start(start).unwrap();
    assert_eq!(
        running.core.launch_of(&launch_token(1)),
        Some(LaunchId::from(1))
    );
    assert_eq!(running.core.launch_of(&launch_token(2)), None);
    running.core.shutdown(SHUTDOWN).await;
}

/// Requests, refreshes and a sign-in's read of the profile go to the
/// provider's own addresses, and to the test settings' under
/// `testing = true`. The profile is read at the test upstream, so a sign-in
/// in a test reaches the fake, and the wiring names no path of the provider.
#[test]
fn the_upstream_and_the_token_endpoint_are_the_providers_unless_a_test_names_its_own() {
    let api = Origin::try_from(&API_ORIGIN.parse::<Uri>().unwrap()).unwrap();
    let refresh = TOKEN_ENDPOINT.parse::<Uri>().unwrap();
    let profile = PROFILE_URL.to_owned();
    let cases = [
        ("", api.to_string(), refresh.to_string(), profile.clone()),
        (
            "testing = true\n[test]\nupstream = \"http://127.0.0.1:9\"\n\
             token_endpoint = \"http://127.0.0.1:9/v1/oauth/token\"\n",
            "http://127.0.0.1:9".to_owned(),
            "http://127.0.0.1:9/v1/oauth/token".to_owned(),
            "http://127.0.0.1:9/api/oauth/profile".to_owned(),
        ),
        // A test table that names neither leaves both to the provider.
        (
            "testing = true\n[test]\nallow_loopback = true\n",
            api.to_string(),
            refresh.to_string(),
            profile,
        ),
    ];
    let folder = Folder::new();
    for (config, upstream, token_endpoint, profile_url) in cases {
        let (start, _store) = start_from(&folder, config);
        assert_eq!(start.upstream.to_string(), upstream, "{config}");
        assert_eq!(start.token_endpoint.to_string(), token_endpoint, "{config}");
        assert_eq!(start.profile_url.to_string(), profile_url, "{config}");
        assert_eq!(start.claude_config_dir, folder.claude());
        let now = (start.now)();
        assert!(
            now >= START && now < START + Duration::from_secs(5),
            "expected injected clock near {START:?}, got {now:?}"
        );
    }
}

/// An upstream the connector cannot send to stops the start with the
/// connector's reason.
#[test]
fn an_upstream_that_is_no_origin_stops_the_start() {
    let folder = Folder::new();
    let config = folder.config("testing = true\n[test]\nupstream = \"https://a..b\"\n");
    let (snapshot, _store) = folder.open();
    match super::build_start(config, snapshot, Vec::new(), folder.claude(), clock()) {
        Err(Error::Upstream(_)) => {}
        Err(other) => panic!("{other}"),
        Ok(start) => panic!("started with {start:?}"),
    }
}
