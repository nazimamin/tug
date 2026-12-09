//! Tests of Codex browser sign-in, paste-only fallback when port 1455 is busy,
//! local `id_token` decode, Codex import, duplicate-email disambiguation, and
//! cross-provider namesake isolation.

use std::io::ErrorKind;

use tug_domain::{
    Account, AccountName, AccountSettings, Health, NewAccount, Plan, Provider, Quota, Saved,
};
use tug_providers::{CODEX_CALLBACK_PATH, read_codex_stored_login};
use tug_testkit::codex_id_token;

use super::*;
use crate::sign_in::CODEX_PORT_OVERRIDE;
use crate::testing::{Endpoint, Scripted};

fn codex_token_json(
    email: Option<&str>,
    acct: &str,
    user: &str,
    plan: Option<&str>,
    tag: &str,
) -> String {
    let id_token = codex_id_token(email, Some(acct), Some(user), plan);
    format!(
        r#"{{"access_token":"codex-access-{tag}","refresh_token":"codex-refresh-{tag}","expires_in":3600,"id_token":"{id_token}"}}"#
    )
}

fn state_param(url: &str) -> String {
    url.split('&')
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap()
        .to_owned()
}

/// Codex browser sign-in binds its loopback callback (overridden to port 0 in
/// tests), exchanges the code strictly at `codex_token_endpoint`, decodes the
/// `id_token` locally with zero calls to Anthropic, and persists Codex identity
/// and plan type.
#[tokio::test(start_paused = true)]
async fn codex_browser_sign_in_exchanges_and_decodes_id_token() {
    let codex_ep = Endpoint::start().await;
    codex_ep.script([Scripted::json(
        200,
        &codex_token_json(
            Some("ada@example.com"),
            "acct-1",
            "user-1",
            Some("plus"),
            "1",
        ),
    )]);
    let at = signing(&[], |setup| setup.codex_token_endpoint(codex_ep.uri())).await;
    CODEX_PORT_OVERRIDE.set(Some(0));
    let started = within(at.bench.core.start_sign_in(NewSignIn {
        provider: Provider::Codex,
        name: None,
        method: Method::Browser,
    }))
    .await
    .unwrap();
    let bound = at.bench.core.with(|state, _, _| {
        state.sign_ins.entries[&started.id]
            .waiting
            .as_ref()
            .unwrap()
            .address()
            .unwrap()
    });
    let auth_url = started.links.as_ref().unwrap().browser().unwrap();
    let state = state_param(auth_url);
    visit(
        bound.port(),
        &format!("{CODEX_CALLBACK_PATH}?code=codex-code-1&state={state}"),
    )
    .await;
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(signed.account.account().provider(), Provider::Codex);
    assert_eq!(signed.account.account().name().as_str(), "ada@example.com");
    assert_eq!(
        signed
            .account
            .account()
            .plan()
            .codex_plan_type()
            .map(|t| t.as_str()),
        Some("plus")
    );
    assert_eq!(codex_ep.count(), 1);
    assert!(at.fake.requests().is_empty(), "never touches Anthropic");
    let saved = at
        .disk
        .as_ref()
        .unwrap()
        .credentials(signed.account.account().id());
    let cred = saved.last().unwrap();
    assert_eq!(
        cred.identity().codex_account_id().map(|t| t.as_str()),
        Some("acct-1")
    );
    assert_eq!(
        cred.identity().codex_user_id().map(|t| t.as_str()),
        Some("user-1")
    );
}

/// When the fixed Codex callback port is already in use, browser sign-in falls
/// back cleanly to paste-only (`waiting.address() == None`) and completes when
/// the user pastes the full redirect URL into `submit_code`.
#[tokio::test(start_paused = true)]
async fn codex_browser_sign_in_falls_back_to_paste_when_port_is_busy() {
    let codex_ep = Endpoint::start().await;
    codex_ep.script([Scripted::json(
        200,
        &codex_token_json(
            Some("bob@example.com"),
            "acct-2",
            "user-2",
            Some("pro"),
            "2",
        ),
    )]);
    let at = signing(&[], |setup| setup.codex_token_endpoint(codex_ep.uri())).await;
    crate::net::callback::FAIL_NEXT_BIND.set(Some(ErrorKind::AddrInUse));
    let started = within(at.bench.core.start_sign_in(NewSignIn {
        provider: Provider::Codex,
        name: None,
        method: Method::Browser,
    }))
    .await
    .unwrap();
    let address = at.bench.core.with(|state, _, _| {
        state.sign_ins.entries[&started.id]
            .waiting
            .as_ref()
            .unwrap()
            .address()
    });
    assert!(
        address.is_none(),
        "paste-only fallback has no bound listener"
    );
    let links = started.links.as_ref().unwrap();
    assert!(links.browser().is_none());
    let state = state_param(links.manual());
    let pasted =
        format!("http://localhost:1455{CODEX_CALLBACK_PATH}?code=codex-code-2&state={state}");
    at.bench.core.submit_code(started.id, &pasted).unwrap();
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(signed.account.account().name().as_str(), "bob@example.com");
    assert_eq!(codex_ep.count(), 1);
}

fn codex_import(
    email: Option<&str>,
    acct: &str,
    user: &str,
    plan: Option<&str>,
    tag: &str,
) -> Imported {
    let jwt = codex_id_token(email, Some(acct), Some(user), plan);
    let auth_json = format!(
        r#"{{"tokens":{{"access_token":"codex-imp-access-{tag}","refresh_token":"codex-imp-refresh-{tag}","id_token":"{jwt}","account_id":"{acct}"}}}}"#
    );
    let stored = read_codex_stored_login(auth_json.as_bytes())
        .unwrap()
        .unwrap();
    Imported::new(
        stored.access().expose(),
        stored.refresh().map(|r| r.expose()),
        START + 3600 * SECOND,
        None,
    )
    .unwrap()
    .with_profile(stored.profile().clone())
}

/// Codex import adds accounts without calling Anthropic, disambiguates duplicate
/// emails by plan or suffix, falls back to `codex-N` when no email is present,
/// and does not collide with an Anthropic account of the same name.
#[tokio::test(start_paused = true)]
async fn codex_import_disambiguates_names_and_isolates_from_anthropic_namesake() {
    let anthropic_work = Account::restore(
        NewAccount::new(
            id(1),
            Provider::Anthropic,
            AccountName::new("dev@example.com").unwrap(),
            AccountSettings::default(),
            Plan::default(),
        ),
        false,
        Saved::new(Quota::default(), Health::Ok, None, None, Vec::new()),
    );
    let at = signing_with(&[], vec![anthropic_work], |setup| setup).await;

    // An explicit name held by an Anthropic account is refused as NameTaken
    // (never overwrites across providers).
    let clash = within(at.bench.core.start_sign_in(NewSignIn {
        provider: Provider::Codex,
        name: Some(AccountName::new("dev@example.com").unwrap()),
        method: Method::Tokens(codex_import(
            Some("dev@example.com"),
            "a0",
            "u0",
            Some("plus"),
            "0",
        )),
    }))
    .await
    .unwrap();
    assert_eq!(at.failed(clash.id).await, Failure::NameTaken);

    // Unnamed Codex imports with the same email as an Anthropic account or
    // another Codex account disambiguate cleanly without overwriting.
    let cases = [
        (
            None,
            codex_import(Some("dev@example.com"), "a1", "u1", Some("plus"), "1"),
            "dev@example.com (plus)",
        ),
        (
            None,
            codex_import(Some("same@example.com"), "a2", "u2", Some("plus"), "2"),
            "same@example.com",
        ),
        (
            None,
            codex_import(Some("same@example.com"), "a3", "u3", Some("pro"), "3"),
            "same@example.com (pro)",
        ),
        (
            None,
            codex_import(Some("same@example.com"), "a4", "u4", Some("plus"), "4"),
            "same@example.com (plus)",
        ),
        (
            None,
            codex_import(Some("same@example.com"), "a5", "u5", Some("plus"), "5"),
            "same@example.com (2)",
        ),
        (None, codex_import(None, "a6", "u6", None, "6"), "codex-1"),
    ];
    for (given, imported, expected_name) in cases {
        let started = within(at.bench.core.start_sign_in(NewSignIn {
            provider: Provider::Codex,
            name: given.map(|n| AccountName::new(n).unwrap()),
            method: Method::Tokens(imported),
        }))
        .await
        .unwrap();
        let signed = at.signed_in(started.id).await;
        assert!(signed.added, "expected {expected_name} to add");
        assert_eq!(signed.account.account().provider(), Provider::Codex);
        assert_eq!(signed.account.account().name().as_str(), expected_name);
    }
    assert!(
        at.fake.requests().is_empty(),
        "codex import never calls Anthropic"
    );
}
