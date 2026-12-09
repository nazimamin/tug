//! `GET` and `POST /v1/accounts`.

use std::time::Duration;

use axum::http::HeaderMap;
use serde_json::json;
use tug_core::{AccountId, Step};
use tug_domain::{
    AccountSettings, ErrorCode as DomainCode, ErrorReason, Health, Plan, Quota, Saved, Seen,
    Text as DomainText, Time, Used, Window,
};
use tug_protocol::{
    AccountErrorCode, AccountState, CannotServe, ErrorCode, Provider, QuotaWindow, RenameAccount,
    SwitchReason, Text, Timestamp,
};
use tug_providers::{PathClass, read_request};

use crate::bench::{NOW, Setup, kept, new_account, refused, request, wire};

#[tokio::test]
async fn an_account_added_with_a_credential_is_listed_and_serves_a_request() {
    // The settings file gives the account its priority, by its name.
    let bench = Setup::new()
        .config("[accounts.work]\npriority = 3\n")
        .start()
        .await;
    let new = new_account("work", "access-work", "refresh-work");
    let added = bench.client.add_account(&new).await.unwrap();
    assert_eq!(added.name.as_str(), "work");
    assert_eq!(added.provider, Provider::Anthropic);
    assert_eq!(added.priority, 3);
    assert!(!added.disabled);
    assert!(!added.current);
    assert_eq!(added.state, AccountState::Ok);
    assert_eq!(added.cannot_serve, None);
    let login = added.login.unwrap();
    assert!(login.renewable);
    assert_eq!(login.renewed_at, None);
    assert_eq!(login.expires_at, new.credential.expires_at);
    assert_eq!(login.refresh_expires_at, new.credential.refresh_expires_at);
    // The credential went to the store before the account's record, with
    // who the account is.
    assert_eq!(bench.disk.saved(), ["credential", "records"]);
    let identity = new.identity.as_ref().unwrap();
    assert_eq!(
        bench.disk.bodies(),
        [json!({
            "refresh_expires_at": new.credential.refresh_expires_at.unwrap().unix_millis(),
            "account_uuid": identity.account_uuid,
            "org_uuid": identity.org_uuid,
            "org_name": identity.org_name,
            "email": identity.email,
        })]
    );

    let list = bench.client.accounts().await.unwrap();
    assert_eq!(list.accounts, std::slice::from_ref(&added));
    let (_, last) = bench.core.accounts();
    assert_eq!(list.last_event.as_str(), last.to_string());

    // A completion goes out on the account, with the token it was given.
    let facts = read_request(
        &HeaderMap::new(),
        br#"{"model":"claude-opus-5","max_tokens":1,"messages":[]}"#,
    )
    .unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(lease) = flight.next().await else {
        panic!("the request was not sent");
    };
    assert_eq!(lease.account(), AccountId::from(added.id));
    assert_eq!(lease.token().expose(), "access-work");
    assert_eq!(
        lease.uuid().map(|uuid| uuid.as_str()),
        identity.account_uuid.as_deref()
    );
    assert!(lease.renewable());

    // An account added with no refresh token cannot be renewed.
    let mut bare = new_account("bare", "access-bare", "unused");
    bare.credential.refresh_token = None;
    bare.credential.refresh_expires_at = None;
    let bare = bench.client.add_account(&bare).await.unwrap();
    let login = bare.login.unwrap();
    assert!(!login.renewable);
    assert_eq!(login.refresh_expires_at, None);
}

#[tokio::test]
async fn an_account_reads_with_its_quota_and_whether_it_is_disabled() {
    // Read a minute and two before the core's `NOW`, and resetting one,
    // two and three hours after it, so no window has reset.
    let minutes = |count: u64| Duration::from_secs(60 * count);
    let window = |used, seen, resets| {
        Window::new(
            Some(Seen::new(Used::new(used).unwrap(), NOW - minutes(seen))),
            Some(NOW + minutes(resets)),
        )
    };
    let quota = Quota::default()
        .with_five_hour(window(0.25, 1, 60))
        .with_weekly(window(0.5, 2, 120))
        .with_fable(Window::new(None, Some(NOW + minutes(180))));
    let bench = Setup::new()
        .account(4, "spare")
        .quota(quota)
        .disabled()
        .start()
        .await;
    let list = bench.client.accounts().await.unwrap();
    let account = &list.accounts[0];
    assert_eq!((account.id, account.name.as_str()), (4, "spare"));
    assert!(account.disabled);
    // The pool's choice at start, which a disabled account does not stop.
    assert!(account.current);
    assert!(bench.core.accounts().0[0].current());
    assert_eq!(
        account.cannot_serve.map(CannotServe::as_str),
        Some("disabled")
    );
    assert_eq!(
        account.quota,
        tug_protocol::Quota {
            five_hour: QuotaWindow {
                used: Some(0.25),
                resets_at: Some(wire(NOW + minutes(60))),
                seen_at: Some(wire(NOW - minutes(1))),
            },
            weekly: QuotaWindow {
                used: Some(0.5),
                resets_at: Some(wire(NOW + minutes(120))),
                seen_at: Some(wire(NOW - minutes(2))),
            },
            fable: QuotaWindow {
                used: None,
                resets_at: Some(wire(NOW + minutes(180))),
                seen_at: None,
            },
            sonnet: QuotaWindow::default(),
            five_hour_stated: None,
            weekly_stated: None,
            verdict: None,
            codex_buckets: Vec::new(),
            codex_model_limits: Vec::new(),
            scoped_weekly: Vec::new(),
            spend: None,
            reset_credits: None,
            api: None,
        }
    );
    let login = account.login.unwrap();
    assert!(login.renewable);
}

#[tokio::test]
async fn a_name_that_is_taken_is_a_409_with_its_code() {
    // Tug's rename refuses a name that already names another account, and
    // changes nothing.
    let bench = Setup::new().account(1, "home").start().await;
    let first = bench
        .client
        .add_account(&new_account("work", "access-1", "refresh-1"))
        .await
        .unwrap();
    let before = bench.client.accounts().await.unwrap().accounts;
    let saved = bench.disk.saved();

    let problem = refused(
        bench
            .client
            .add_account(&new_account("  work ", "access-2", "refresh-2"))
            .await,
    );
    assert_eq!(problem.status, 409);
    assert_eq!(problem.code, ErrorCode::NameTaken);
    assert_eq!(problem.title.as_str(), "an account has this name");
    // Identify the conflicting account by numeric ID, never by name (which is
    // often an email address).
    let detail = format!("account {}", first.id);
    assert_eq!(problem.detail.unwrap().as_str(), detail);

    assert_eq!(bench.client.accounts().await.unwrap().accounts, before);
    assert_eq!(bench.disk.saved(), saved, "the refused account was saved");
}

#[tokio::test]
async fn a_name_an_account_may_not_have_is_a_400() {
    let bench = Setup::new().start().await;
    let long = "n".repeat(129);
    for name in ["   ", "S\n1", "a\u{1b}[2Jb", long.as_str()] {
        let problem = refused(
            bench
                .client
                .add_account(&new_account(name, "access-1", "refresh-1"))
                .await,
        );
        assert_eq!(problem.status, 400, "{name:?}");
        assert_eq!(problem.code, ErrorCode::InvalidName, "{name:?}");
        assert_eq!(
            problem.detail.unwrap().as_str(),
            "an account name must be 1 to 128 characters, not digits alone, with single \
             spaces and no control, format or private-use character"
        );
    }
    assert!(bench.client.accounts().await.unwrap().accounts.is_empty());
    assert!(bench.disk.saved().is_empty());
}

#[tokio::test]
async fn a_credential_the_core_cannot_read_is_a_400_that_names_the_field() {
    let bench = Setup::new().start().await;
    let mut uuid = new_account("work", "access-1", "refresh-1");
    if let Some(identity) = uuid.identity.as_mut() {
        identity.account_uuid = Some("not a uuid".to_owned());
    }
    let cases = [
        (new_account("work", "", "refresh-1"), "its access token"),
        (
            new_account("work", "access 1", "refresh-1"),
            "its access token",
        ),
        (
            new_account("work", "access-1", "refresh\n1"),
            "its refresh token",
        ),
        (uuid, "its account UUID"),
    ];
    for (new, field) in cases {
        let problem = refused(bench.client.add_account(&new).await);
        assert_eq!(problem.status, 400);
        assert_eq!(problem.code, ErrorCode::InvalidCredential);
        // The field is named, and its value is not repeated.
        let detail = problem.detail.unwrap();
        assert_eq!(detail.as_str(), format!("{field} cannot be used"));
    }
    assert!(bench.client.accounts().await.unwrap().accounts.is_empty());
    assert!(bench.disk.saved().is_empty());
}

#[tokio::test]
async fn an_account_the_store_did_not_save_is_a_500_and_is_not_added() {
    let bench = Setup::new().start().await;
    bench.disk.refuse();
    let problem = refused(
        bench
            .client
            .add_account(&new_account("work", "access-1", "refresh-1"))
            .await,
    );
    assert_eq!(problem.status, 500);
    assert_eq!(problem.code, ErrorCode::NotSaved);
    // The store's reason is for the log, not the reply.
    assert_eq!(problem.detail, None);
    assert!(bench.client.accounts().await.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn a_change_after_the_core_stops_is_a_503() {
    let bench = Setup::new().start().await;
    bench.core.shutdown(Duration::from_secs(1)).await;
    let problem = refused(
        bench
            .client
            .add_account(&new_account("work", "access-1", "refresh-1"))
            .await,
    );
    assert_eq!(problem.status, 503);
    assert_eq!(problem.code, ErrorCode::Stopping);
    // A read still answers.
    assert!(bench.client.accounts().await.unwrap().accounts.is_empty());
}

#[tokio::test]
async fn an_account_in_error_or_resting_reads_with_its_state_and_reason() {
    let reason = ErrorReason::new(
        DomainCode::CredentialRejected,
        DomainText::new("the token was refused").unwrap(),
        NOW,
        None,
    );
    let bench = Setup::new()
        .account(1, "broken")
        .health(Health::Error(reason))
        .start()
        .await;
    let list = bench.client.accounts().await.unwrap();
    let account = &list.accounts[0];
    assert_eq!(
        account.state,
        AccountState::Error {
            code: AccountErrorCode::CredentialRejected,
            detail: "the token was refused".into(),
            since: Some(wire(NOW)),
            link: None,
            remedy: Some("tug login".into()),
        }
    );
    assert_eq!(account.cannot_serve.map(CannotServe::as_str), Some("error"));

    // A rest that ends past the year 9999, which only an absurd
    // `retry-after` could make, is written as the last moment RFC 3339
    // can write, and the list still reads.
    let health = Health::Resting {
        until: Time::from_millis(i64::MAX),
        since: NOW,
    };
    let bench = Setup::new().account(1, "far").health(health).start().await;
    let list = bench.client.accounts().await.unwrap();
    assert_eq!(
        list.accounts[0].state,
        AccountState::Resting {
            until: "9999-12-31T23:59:59.999Z".parse::<Timestamp>().unwrap()
        }
    );
    let cannot_serve = list.accounts[0].cannot_serve.map(CannotServe::as_str);
    assert_eq!(cannot_serve, Some("resting"));
}

#[tokio::test]
async fn enable_disable_and_rename_answer_the_account_as_it_stands_and_remove_answers_what_it_removed()
 {
    // The dashboard's enable and disable: each answers the account as it now
    // stands.
    let reason = ErrorReason::new(
        DomainCode::CredentialRejected,
        DomainText::new("the token was refused").unwrap(),
        NOW,
        None,
    );
    let broken = Saved::new(
        Quota::default(),
        Health::Error(reason),
        None,
        None,
        Vec::new(),
    );
    let broken = kept(
        3,
        "broken",
        AccountSettings::default(),
        Plan::default(),
        false,
        broken,
    );
    let file = "[accounts.work]\npriority = 3\n\n[accounts.spare]\npriority = 5\n";
    let bench = Setup::new()
        .config(file)
        .account(1, "work")
        .account(2, "spare")
        .current(1)
        .restore(broken, json!({}))
        .start()
        .await;

    let off = bench.client.disable_account(2).await.unwrap();
    assert_eq!(
        (off.id, off.name.as_str(), off.disabled),
        (2, "spare", true)
    );
    assert_eq!(off.cannot_serve.map(CannotServe::as_str), Some("disabled"));
    let on = bench.client.enable_account(2).await.unwrap();
    assert!(!on.disabled);
    assert_eq!(on.cannot_serve, None);
    assert_eq!(on.priority, 5);

    // An enable also ends an error, whatever the flag was.
    let fixed = bench.client.enable_account(3).await.unwrap();
    assert_eq!(fixed.state, AccountState::Ok);
    assert_eq!(fixed.cannot_serve, None);

    // A rename takes the account's table in the config file with it, so it
    // keeps its priority.
    let rename = RenameAccount {
        name: " home ".to_owned(),
    };
    let renamed = bench.client.rename_account(1, &rename).await.unwrap();
    assert_eq!(
        (renamed.id, renamed.name.as_str(), renamed.priority),
        (1, "home", 3)
    );
    assert!(renamed.current);
    let text = std::fs::read_to_string(bench.config()).unwrap();
    assert!(
        text.contains("[accounts.home]") && !text.contains("[accounts.work]"),
        "{text}"
    );

    // A removal answers 200 with the account it removed and whether its table
    // stayed in the config file; here it left.
    let reply = bench.raw(&request("DELETE", "/v1/accounts/2", None)).await;
    assert_eq!(reply.status, 200);
    let removed: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        removed,
        serde_json::json!({"account": {"id": 2, "name": "spare"}, "table_left": false})
    );
    let text = std::fs::read_to_string(bench.config()).unwrap();
    assert!(!text.contains("[accounts.spare]"), "{text}");
    let list = bench.client.accounts().await.unwrap();
    let left: Vec<(u64, &str)> = list
        .accounts
        .iter()
        .map(|account| (account.id, account.name.as_str()))
        .collect();
    assert_eq!(left, [(1, "home"), (3, "broken")]);
    bench.client.remove_account(3).await.unwrap();
    assert_eq!(bench.client.accounts().await.unwrap().accounts.len(), 1);
}

#[tokio::test]
async fn an_unknown_account_is_a_404_that_names_no_account() {
    // Tug's 404 for an unknown account lists the names it has. Tug's names
    // none: a name is often an email address.
    let bench = Setup::new()
        .account(1, "ada@example.com")
        .current(1)
        .start()
        .await;
    let priority = r#"{"edits":[{"edit":"priority","account":999,"place":"first"}]}"#;
    let routes = [
        ("POST", "/v1/accounts/999/enable", None),
        ("POST", "/v1/accounts/999/disable", None),
        ("POST", "/v1/accounts/999/rename", Some(r#"{"name":"bob"}"#)),
        ("DELETE", "/v1/accounts/999", None),
        ("POST", "/v1/accounts/999/switch", None),
        ("GET", "/v1/sessions?account=999", None),
        ("PATCH", "/v1/settings", Some(priority)),
    ];
    for (method, path, body) in routes {
        let reply = bench.raw(&request(method, path, body)).await;
        assert_eq!(reply.status, 404, "{method} {path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::UnknownAccount, "{method} {path}");
        assert_eq!(problem.title.as_str(), "no account has this ID");
        assert_eq!(problem.detail, None, "{method} {path}");
        assert!(!String::from_utf8_lossy(&reply.bytes).contains("ada@"));
    }
    // An ID that is not a whole number names no account either.
    for path in [
        "/v1/accounts/ada@example.com/enable",
        "/v1/accounts/-1/switch",
        "/v1/accounts/1.5/disable",
        "/v1/accounts/18446744073709551616",
    ] {
        let method = if path.matches('/').count() == 3 {
            "DELETE"
        } else {
            "POST"
        };
        let reply = bench.raw(&request(method, path, None)).await;
        assert_eq!(reply.status, 404, "{path}");
        let problem = reply.problem();
        assert_eq!(problem.code, ErrorCode::UnknownAccount, "{path}");
        assert_eq!(
            problem.detail.as_ref().map(Text::as_str),
            Some("an account's ID is a whole number")
        );
    }
    // Nothing moved and nothing was saved.
    assert!(bench.disk.saved().is_empty());
    let server = bench.client.server().await.unwrap();
    assert_eq!(
        server.current[0].account.as_ref().map(|account| account.id),
        Some(1)
    );
    assert!(!server.current[0].chosen);
}

#[tokio::test]
async fn a_switch_says_whether_traffic_follows_and_why_not() {
    let file = "[pool.storm_ramp]\nenabled = false\n\
        [accounts.high]\npriority = 0\n[accounts.low]\npriority = 1\n";
    let bench = Setup::new()
        .config(file)
        .account(1, "high")
        .account(2, "low")
        .current(1)
        .start()
        .await;

    // A manual switch holds against the rankings, so an account of a lower
    // priority is eligible.
    let switched = bench.client.switch_account(2).await.unwrap();
    assert_eq!(
        (switched.account.id, switched.account.name.as_str()),
        (2, "low")
    );
    assert!(switched.account.current);
    assert!(switched.eligible);
    assert_eq!((switched.reason, switched.outranked_by), (None, None));
    let server = bench.client.server().await.unwrap();
    let current = &server.current[0];
    assert_eq!(current.account.as_ref().map(|account| account.id), Some(2));
    assert!(current.chosen);

    // Back to the account of the highest priority.
    let switched = bench.client.switch_account(1).await.unwrap();
    assert!(switched.eligible);
    assert_eq!(switched.reason, None);

    // A disabled account: the switch is recorded, and the reply says traffic
    // will not follow it.
    bench.client.disable_account(2).await.unwrap();
    let switched = bench.client.switch_account(2).await.unwrap();
    assert!(switched.account.current);
    assert!(!switched.eligible);
    assert_eq!(switched.reason.map(SwitchReason::as_str), Some("disabled"));
    assert_eq!(switched.outranked_by, None);
    // The proof that the answer is no pedantry: the next request goes to
    // the other account.
    let facts = read_request(&HeaderMap::new(), br#"{"model":"claude-opus-5"}"#).unwrap();
    let mut flight = bench.core.open(&facts, PathClass::Completion, None);
    let Step::Send(lease) = flight.next().await else {
        panic!("the request was not sent");
    };
    assert_eq!(lease.account(), AccountId::from(1));
}

#[tokio::test]
async fn a_problem_names_an_account_by_its_id_and_never_its_name() {
    // Account names are often email addresses, so error responses always
    // identify accounts by numeric ID rather than name.
    let bench = Setup::new()
        .account(1, "ada@example.com")
        .account(2, "bob@example.com")
        .start()
        .await;
    let mut problems = Vec::new();

    let taken = bench
        .client
        .add_account(&new_account("ada@example.com", "access-9", "refresh-9"))
        .await;
    problems.push(refused(taken));
    let rename = RenameAccount {
        name: "ada@example.com".to_owned(),
    };
    problems.push(refused(bench.client.rename_account(2, &rename).await));
    for problem in &problems {
        assert_eq!((problem.status, problem.code), (409, ErrorCode::NameTaken));
        assert_eq!(problem.detail.as_ref().map(Text::as_str), Some("account 1"));
    }

    // An account signed in as one the pool holds is named by its ID too.
    let carol = new_account("carol@example.com", "access-3", "refresh-3");
    let added = bench.client.add_account(&carol).await.unwrap();
    let mut again = new_account("dave@example.com", "access-4", "refresh-4");
    again.identity = carol.identity.clone();
    let problem = refused(bench.client.add_account(&again).await);
    assert_eq!(problem.code, ErrorCode::AccountExists);
    let detail = format!("account {} is signed in as this account", added.id);
    assert_eq!(
        problem.detail.as_ref().map(Text::as_str),
        Some(detail.as_str())
    );
    problems.push(problem);

    for problem in &problems {
        let json = serde_json::to_string(problem).unwrap();
        for name in ["ada@", "bob@", "carol@", "dave@", "example.com"] {
            assert!(!json.contains(name), "{json}");
        }
    }
}

#[tokio::test]
async fn a_removal_says_whether_the_accounts_table_stayed_in_the_config_file() {
    // With another program holding the config file's lock, the account goes and
    // its table stays, and the reply says so; once the lock is free, a removal
    // takes the table out.
    let config = "[accounts.work]\npriority = 1\n\n[accounts.spare]\npriority = 2\n";
    let bench = Setup::new()
        .config(config)
        .account(1, "work")
        .account(2, "spare")
        .start()
        .await;
    let lock = std::fs::File::create(bench.folder.join("config.toml.lock")).unwrap();
    lock.lock().unwrap();
    let kept = bench.client.remove_account(1).await.unwrap();
    assert_eq!((kept.account.id, kept.table_left), (1, true));
    assert_eq!(bench.config_text(), config);

    drop(lock);
    let taken = bench.client.remove_account(2).await.unwrap();
    assert_eq!((taken.account.id, taken.table_left), (2, false));
    assert!(!bench.config_text().contains("[accounts.spare]"));
    let left: Vec<u64> = bench
        .client
        .accounts()
        .await
        .unwrap()
        .accounts
        .iter()
        .map(|account| account.id)
        .collect();
    assert_eq!(left, [0_u64; 0]);
}

#[tokio::test]
async fn a_rename_onto_a_table_left_in_the_config_file_is_a_409_of_its_own() {
    // A table left by a removal blocks a rename onto its name. The file passes
    // its check, so the refusal is `config_table_exists`, and nothing changes.
    let config = "[accounts.work]\npriority = 1\n\n[accounts.old]\npriority = 5\n";
    let bench = Setup::new().config(config).account(1, "work").start().await;
    let rename = RenameAccount {
        name: "old".to_owned(),
    };
    let problem = refused(bench.client.rename_account(1, &rename).await);
    let table_exists: ErrorCode = serde_json::from_value(json!("config_table_exists")).unwrap();
    assert_eq!((problem.status, problem.code), (409, table_exists));
    assert_eq!(problem.detail, None);
    assert_eq!(bench.config_text(), config);
    let list = bench.client.accounts().await.unwrap();
    assert_eq!(list.accounts[0].name.as_str(), "work");
}

#[tokio::test]
async fn api_key_account_add_atomic_priority_rotation_and_refusals() {
    let bench = Setup::new().account(1, "oauth-work").start().await;

    // Adding a Codex API-key account is refused with 400 api_key_provider_unsupported.
    let mut bad_provider = new_account("bad-codex-api", "sk-ant-api03-test-0001", "");
    bad_provider.provider = tug_protocol::Provider::Codex;
    bad_provider.auth_kind = tug_protocol::AuthKind::ApiKey;
    bad_provider.credential.refresh_token = None;
    bad_provider.identity = None;
    bad_provider.priority = Some(100);
    let err = refused(bench.client.add_account(&bad_provider).await);
    assert_eq!(
        (err.status, err.code),
        (400, ErrorCode::ApiKeyProviderUnsupported)
    );

    // Adding an API-key account with a refresh token is refused with 400 invalid_credential.
    let mut with_refresh = new_account("bad-refresh-api", "sk-ant-api03-test-0002", "ref");
    with_refresh.auth_kind = tug_protocol::AuthKind::ApiKey;
    with_refresh.identity = None;
    let err = refused(bench.client.add_account(&with_refresh).await);
    assert_eq!((err.status, err.code), (400, ErrorCode::InvalidCredential));

    // Adding an Anthropic API-key account with priority 100 writes config atomically.
    let mut api = new_account("api-1", "sk-ant-api03-test-0003", "");
    api.auth_kind = tug_protocol::AuthKind::ApiKey;
    api.credential.refresh_token = None;
    api.credential.refresh_expires_at = None;
    api.identity = None;
    api.priority = Some(100);
    let added = bench.client.add_account(&api).await.unwrap();
    assert_eq!(added.name.as_str(), "api-1");
    assert_eq!(added.auth_kind, tug_protocol::AuthKind::ApiKey);
    assert_eq!(added.priority, 100);
    assert!(added.login.is_some());
    assert!(!added.login.unwrap().renewable);
    assert!(bench.config_text().contains("[accounts.api-1]"));
    assert!(bench.config_text().contains("priority = 100"));

    // Rotating an OAuth account's credential is refused with 409 not_api_key_account.
    let rotate = tug_protocol::ReplaceCredential {
        api_key: tug_protocol::Secret::new("sk-ant-api03-rotated-0004"),
    };
    let err = refused(bench.client.replace_credential(1, &rotate).await);
    assert_eq!((err.status, err.code), (409, ErrorCode::NotApiKeyAccount));
    assert_eq!(err.detail.as_ref().map(|t| t.as_str()), Some("account 1"));

    // Rotating the API-key account succeeds and preserves ID, name, priority, and auth_kind.
    let rotated = bench
        .client
        .replace_credential(added.id, &rotate)
        .await
        .unwrap();
    assert_eq!(rotated.id, added.id);
    assert_eq!(rotated.name, added.name);
    assert_eq!(rotated.auth_kind, tug_protocol::AuthKind::ApiKey);
    assert_eq!(rotated.priority, 100);
}
