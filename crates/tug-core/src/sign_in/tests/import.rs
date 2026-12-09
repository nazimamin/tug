//! Tests of credential import flows and shutdown behavior against the fake
//! provider's token and profile endpoints on Tokio's paused clock. Where the
//! fake does not model an error (such as an HTML error page in front of the
//! token endpoint), a scripted loopback endpoint stands in.

use std::time::Duration;

use tug_testkit::{Gate, TokenReply};

use super::*;
use crate::testing::{DAY, Endpoint, HOUR, Kept, Scripted};

impl Signing {
    /// Starts an import of `imported`, under `name` when given.
    async fn import(&self, name: Option<&str>, imported: Imported) -> Started {
        let new = NewSignIn {
            provider: Provider::Anthropic,
            name: name.map(|name| AccountName::new(name).unwrap()),
            method: Method::Tokens(imported),
        };
        within(self.bench.core.start_sign_in(new)).await.unwrap()
    }

    /// The tokens the fake's account `name` holds now, as an import hands
    /// them in, the access token expiring at `expires_at`, with its refresh
    /// token when `refresh` says so, lapsing at `lapse`.
    fn imported(
        &self,
        name: &str,
        refresh: bool,
        expires_at: Time,
        lapse: Option<Time>,
    ) -> Imported {
        let tokens = self.fake.tokens(&name.into()).unwrap();
        let refresh = refresh.then_some(tokens.refresh.as_str());
        Imported::new(&tokens.access, refresh, expires_at, lapse).unwrap()
    }

    /// The last credential written for `account`.
    fn written(&self, account: AccountId) -> Credential {
        let written = self.disk.as_ref().unwrap().credentials(account);
        written.last().unwrap().clone()
    }
}

/// The fake's account `name`, whose access token is `access`: the token
/// the core's own scripted endpoint grants, so that its profile can be read.
fn granted_by_endpoint(name: &str, access: &str) -> tug_testkit::Account {
    tug_testkit::Account {
        access_token: access.to_owned(),
        refresh_token: format!("never-sent-{name}"),
        ..tug_testkit::Account::new(name)
    }
}

/// A fake with `accounts`, each given its profile.
async fn fake_of(accounts: Vec<tug_testkit::Account>) -> FakeAnthropic {
    let names: Vec<String> = accounts
        .iter()
        .map(|account| account.id.to_string())
        .collect();
    let fake = FakeAnthropic::start(accounts).await.unwrap();
    for name in names {
        fake.set_profile(&name.as_str().into(), profile_of(&name))
            .unwrap();
    }
    fake
}

/// An expired imported access token is refreshed before reading the profile,
/// the renewed pair is saved, and `view.renewed` is set to `true`.
#[tokio::test(start_paused = true)]
async fn an_imported_login_that_has_expired_is_renewed_first_and_says_so() {
    let at = signing(&["c"], |setup| setup).await;
    let old = at.fake.tokens(&"c".into()).unwrap();
    let imported = at.imported("c", true, START - MINUTE, None);
    let started = at.import(None, imported).await;
    assert!(started.links.is_none());
    assert_eq!(
        started.view.stage,
        Stage::Finishing(SignInStep::Identifying)
    );
    assert!(!started.view.renewed);
    let view = at.ended(started.id).await;
    assert!(view.renewed);
    let Stage::SignedIn(signed) = view.stage else {
        panic!("not signed in: {view:?}");
    };
    assert!(signed.added);
    assert_eq!(signed.account.source(), Some(Source::Import));
    assert_eq!(signed.account.account().name().as_str(), "c@example.com");
    let new = at.fake.tokens(&"c".into()).unwrap();
    assert_eq!(at.refreshes(), [old.refresh]);
    assert_eq!(at.profile_bearers(), std::slice::from_ref(&new.access));
    let written = at.written(signed.account.account().id());
    assert_eq!(written.access().expose(), new.access);
    assert_eq!(
        written.refresh().map(RefreshToken::expose),
        Some(new.refresh.as_str())
    );
    assert!(written.expires_at() > START + HOUR);
    assert_eq!(written.source(), Some(Source::Import));
}

/// A `401` on a non-expired imported access token triggers one refresh and
/// retries the profile read with the renewed token.
#[tokio::test(start_paused = true)]
async fn an_imported_login_a_401_meets_is_renewed_once() {
    let at = signing(&["c"], |setup| setup).await;
    let old = at.fake.tokens(&"c".into()).unwrap();
    at.fake.revoke_access_token(&"c".into()).unwrap();
    let imported = at.imported("c", true, START + HOUR, None);
    let started = at.import(None, imported).await;
    let view = at.ended(started.id).await;
    assert!(view.renewed);
    assert!(matches!(view.stage, Stage::SignedIn(_)), "{view:?}");
    assert_eq!(at.refreshes(), [old.refresh]);
    assert_eq!(at.profile_bearers(), [old.access, at.access_of("c")]);
}

/// A `401` on an imported token with no refresh token fails permanently with
/// `TokenRejected` whether or not a name was given.
#[tokio::test(start_paused = true)]
async fn a_401_with_no_refresh_token_is_final() {
    let at = signing(&["c"], |setup| setup).await;
    at.fake.revoke_access_token(&"c".into()).unwrap();
    for name in [None, Some("work")] {
        let imported = at.imported("c", false, START + HOUR, None);
        let started = at.import(name, imported).await;
        assert_eq!(
            at.failed(started.id).await,
            Failure::TokenRejected,
            "{name:?}"
        );
        assert!(!at.view(started.id).renewed);
    }
    assert!(at.refreshes().is_empty());
    assert_eq!(at.profile_bearers().len(), 2);
    assert!(at.bench.core.accounts().0.is_empty());
}

/// When importing an expired token whose renewal fails, the token is still
/// checked against the profile once. A `401` is fatal only when the token
/// endpoint refused the grant. Transient `5xx` or HTML error pages leave the
/// profile unread so an explicitly named import can still proceed.
#[tokio::test(start_paused = true)]
async fn a_renewal_the_endpoint_refuses_makes_the_401_final_and_one_that_only_failed_does_not() {
    let at = signing(&["c"], |setup| setup).await;
    let old = at.fake.tokens(&"c".into()).unwrap();
    at.fake.revoke_access_token(&"c".into()).unwrap();
    at.fake
        .script_token(&"c".into(), TokenReply::Refused)
        .unwrap();
    let started = at
        .import(None, at.imported("c", true, START - MINUTE, None))
        .await;
    assert_eq!(at.failed(started.id).await, Failure::TokenRejected);
    assert_eq!(at.refreshes(), [old.refresh]);
    assert_eq!(at.profile_bearers(), [old.access]);

    // A renewal that failed three times over: importable by name alone.
    let at = signing(&["c"], |setup| setup).await;
    at.fake.revoke_access_token(&"c".into()).unwrap();
    for name in [None, Some("work")] {
        for _ in 0..3 {
            let failed = TokenReply::ServerError { status: 503 };
            at.fake.script_token(&"c".into(), failed).unwrap();
        }
        let imported = at.imported("c", true, START - MINUTE, None);
        let started = at.import(name, imported).await;
        let view = at.ended(started.id).await;
        assert!(!view.renewed);
        match (name, view.stage) {
            (None, Stage::Failed(Failure::NotIdentified { detail })) => {
                assert!(detail.unwrap().as_str().starts_with("HTTP 401"));
            }
            (Some(_), Stage::SignedIn(signed)) => {
                assert!(
                    signed
                        .unidentified
                        .unwrap()
                        .as_str()
                        .starts_with("HTTP 401")
                );
                assert_eq!(signed.account.account().name().as_str(), "work");
            }
            (name, stage) => panic!("{name:?}: {stage:?}"),
        }
    }
    assert_eq!(at.refreshes().len(), 6, "three attempts for each import");

    // A page in front of the token endpoint, a 403 or an empty 401.
    let endpoint = Endpoint::start().await;
    endpoint.script([
        Scripted::Reply(
            403,
            Vec::new(),
            "<html><body>Access denied</body></html>".to_owned(),
        ),
        Scripted::Reply(401, Vec::new(), String::new()),
    ]);
    let at = signing(&["c"], |setup| setup.token_endpoint(endpoint.uri())).await;
    at.fake.revoke_access_token(&"c".into()).unwrap();
    for status in [403, 401] {
        let imported = at.imported("c", true, START - MINUTE, None);
        let started = at.import(None, imported).await;
        let failure = at.failed(started.id).await;
        assert!(
            matches!(failure, Failure::NotIdentified { .. }),
            "{status}: {failure:?}"
        );
    }
    assert_eq!(endpoint.count(), 2, "neither is tried again");
}

/// A `403` from the profile endpoint neither refreshes nor rejects the token:
/// unnamed imports fail as `NotIdentified`, while named imports succeed with
/// `unidentified` populated.
#[tokio::test(start_paused = true)]
async fn a_403_is_neither_renewed_nor_a_refusal() {
    let at = signing(&["c"], |setup| setup).await;
    for name in [None, Some("work")] {
        at.fake
            .script_profile(&"c".into(), ProfileReply::Forbidden)
            .unwrap();
        let imported = at.imported("c", true, START + HOUR, None);
        let started = at.import(name, imported).await;
        let view = at.ended(started.id).await;
        assert!(!view.renewed);
        let forbidden = Text::new("HTTP 403: Request not allowed");
        match (name, view.stage) {
            (None, Stage::Failed(Failure::NotIdentified { detail })) => {
                assert_eq!(detail, forbidden);
            }
            (Some(_), Stage::SignedIn(signed)) => assert_eq!(signed.unidentified, forbidden),
            (name, stage) => panic!("{name:?}: {stage:?}"),
        }
    }
    assert!(at.refreshes().is_empty());
}

/// An import that renews an expired login preserves the earlier of the
/// supplied refresh-token lapse date and any date returned by the token
/// endpoint.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_keeps_the_earlier_lapse_date() {
    // The fake states no lapse: the date given stays.
    let at = signing(&["c"], |setup| setup).await;
    let given = START + 6 * DAY;
    let imported = at.imported("c", true, START - MINUTE, Some(given));
    let started = at.import(None, imported).await;
    let signed = at.signed_in(started.id).await;
    let written = at.written(signed.account.account().id());
    assert_eq!(written.refresh_expires_at(), Some(given));
    assert_eq!(
        signed.account.login().unwrap().refresh_expires_at(),
        Some(given)
    );

    // An endpoint that states a later date, then an earlier one.
    let endpoint = Endpoint::start().await;
    endpoint.script([
        Scripted::Grant {
            lapse_in: Some(30 * 24 * 3600),
        },
        Scripted::Grant {
            lapse_in: Some(2 * 24 * 3600),
        },
    ]);
    let frozen = freeze();
    let fake = fake_of(vec![
        granted_by_endpoint("c", "renewed-access-1"),
        granted_by_endpoint("d", "renewed-access-2"),
    ])
    .await;
    let mut at = signing_on(
        fake,
        Vec::new(),
        |setup| setup.token_endpoint(endpoint.uri()),
        frozen,
    );
    at.disk = Some(at.bench.disk());
    let mut lapses = Vec::new();
    for name in ["c", "d"] {
        let imported = Imported::new(
            &format!("old-access-{name}"),
            Some(&format!("old-refresh-{name}")),
            START - MINUTE,
            Some(given),
        )
        .unwrap();
        let started = at.import(None, imported).await;
        let signed = at.signed_in(started.id).await;
        let written = at.written(signed.account.account().id());
        lapses.push(written.refresh_expires_at().unwrap());
    }
    assert_eq!(lapses[0], given, "a later date stated keeps the one given");
    let stated = lapses[1] - START;
    assert!(
        (2 * DAY..2 * DAY + 60 * SECOND).contains(&stated),
        "an earlier date stated replaces it: {stated:?}"
    );
}

/// Core shutdown cancels waiting browser sign-ins and closes their loopback
/// ports. An import whose token refresh is already in flight ignores shutdown
/// and flushes its newly rotated tokens directly to disk because the reply
/// carries the only copy.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_waiting_sign_in_and_lets_an_imports_renewal_reach_the_file() {
    let mut at = signing(&["c"], |setup| setup).await;
    let gate = Gate::new();
    at.fake.hold_token(&"c".into(), &gate).unwrap();
    let waiting = at.browser(None).await;
    let port = port(&waiting);
    let imported = at.imported("c", true, START - MINUTE, None);
    let started = at.import(None, imported).await;
    within(gate.wait_until_held(1)).await;

    let core = at.bench.core.clone();
    let stopping = tokio::spawn(async move { core.shutdown(Duration::from_secs(10)).await });
    for _ in 0..10 {
        real_pause().await;
    }
    assert_eq!(at.view(waiting.id).stage, Stage::Failed(Failure::Stopped));
    closes(port).await;
    assert_eq!(
        at.view(started.id).stage,
        Stage::Finishing(SignInStep::Identifying)
    );

    gate.open();
    advance_until(SECOND / 10, || stopping.is_finished()).await;
    within(stopping).await.unwrap();
    let view = at.view(started.id);
    assert!(view.renewed);
    let Stage::SignedIn(signed) = view.stage else {
        panic!("the import did not reach the file: {view:?}");
    };
    let written = at.written(signed.account.account().id());
    assert_eq!(written.access().expose(), at.access_of("c"));
    let events = at.events();
    assert!(events.contains(&ended_as(waiting.id, SignInEnd::Failed)));
    assert!(events.contains(&ended_as(started.id, SignInEnd::SignedIn)));
}

/// The kept copy of an import's renewed tokens, as the stand-in for the store
/// took it: the account ID it was written under and the credential, when
/// one was written before the profile answered.
fn kept_copy(at: &Signing) -> Option<(AccountId, Credential)> {
    at.disk
        .as_ref()
        .unwrap()
        .kept()
        .into_iter()
        .find_map(|(kept, written)| match kept {
            Kept::Credential(account, credential) if written && credential.awaits_account() => {
                Some((account, credential))
            }
            Kept::Batched(_)
            | Kept::Records(_)
            | Kept::Credential(..)
            | Kept::RemoveCredential(_)
            | Kept::Launch(..)
            | Kept::LaunchEnded(..) => None,
        })
}

/// Whether the stand-in for the store was asked to take `account`'s
/// credential off the file.
fn taken_off(at: &Signing, account: AccountId) -> bool {
    at.disk.as_ref().unwrap().kept().into_iter().any(
        |(kept, _)| matches!(kept, crate::testing::Kept::RemoveCredential(of) if of == account),
    )
}

/// Once an import renews its tokens, a backup copy marked `awaits_account` is
/// written under the prospective account ID before calling the profile
/// endpoint, and the final save clears the marker under that same ID.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_has_the_new_tokens_on_file_before_it_reads_the_profile() {
    let at = signing(&["c"], |setup| setup).await;
    let gate = Gate::new();
    at.fake.hold_profile(&"c".into(), &gate).unwrap();
    let imported = at.imported("c", true, START - MINUTE, None);
    let started = at.import(Some("work"), imported).await;
    within(gate.wait_until_held(1)).await;
    let new = at.fake.tokens(&"c".into()).unwrap();
    let (account, copy) = kept_copy(&at).expect("no copy of the renewed tokens on file");
    assert_eq!(copy.access().expose(), new.access);
    assert_eq!(
        copy.refresh().map(RefreshToken::expose),
        Some(new.refresh.as_str())
    );
    assert_eq!(copy.import_name().map(AccountName::as_str), Some("work"));
    assert!(at.view(started.id).renewed);

    gate.open();
    let signed = at.signed_in(started.id).await;
    assert_eq!(signed.account.account().id(), account);
    let written = at.written(account);
    assert!(!written.awaits_account());
    assert_eq!(written.access().expose(), new.access);
}

/// An import that already renewed its tokens is still saved if the profile
/// fails with `503` (under the given name or the first free `account-<n>`) so
/// the newly rotated tokens are not lost. Non-renewed unnamed imports still
/// fail with `NotIdentified`.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_is_saved_when_its_profile_cannot_be_read() {
    let at = signing(&["c", "d"], |setup| setup).await;
    for (fake, name, expected) in [("c", None, "account-1"), ("d", Some("work"), "work")] {
        let unavailable = ProfileReply::ServerError { status: 503 };
        at.fake.script_profile(&fake.into(), unavailable).unwrap();
        let imported = at.imported(fake, true, START - MINUTE, None);
        let started = at.import(name, imported).await;
        let view = at.ended(started.id).await;
        assert!(view.renewed);
        let Stage::SignedIn(signed) = view.stage else {
            panic!("{fake}: not saved: {view:?}");
        };
        assert!(signed.added);
        assert_eq!(signed.account.account().name().as_str(), expected);
        assert!(
            signed
                .unidentified
                .as_ref()
                .is_some_and(|why| why.as_str().starts_with("HTTP 503")),
            "{fake}: {:?}",
            signed.unidentified
        );
        let written = at.written(signed.account.account().id());
        assert_eq!(written.access().expose(), at.access_of(fake));
        assert_eq!(written.identity(), &tug_providers::Identity::default());
        assert!(!written.awaits_account());
    }

    // Not renewed: the token given still works, and Claude Code holds it.
    let at = signing(&["c"], |setup| setup).await;
    let unavailable = ProfileReply::ServerError { status: 503 };
    at.fake.script_profile(&"c".into(), unavailable).unwrap();
    let imported = at.imported("c", true, START + HOUR, None);
    let started = at.import(None, imported).await;
    let failure = at.failed(started.id).await;
    assert!(
        matches!(failure, Failure::NotIdentified { .. }),
        "{failure:?}"
    );
    assert!(kept_copy(&at).is_none());
}

/// Even if the profile endpoint returns `401` for a freshly renewed import
/// token, the account is still saved under the backup copy's ID and first free
/// `account-<n>` with the `401` recorded in `unidentified`.
#[tokio::test(start_paused = true)]
async fn an_import_whose_renewed_token_the_profile_refuses_is_saved_with_no_identity() {
    let endpoint = Endpoint::start().await;
    endpoint.script([Scripted::Grant { lapse_in: None }]);
    let frozen = freeze();
    let fake = fake_of(vec![tug_testkit::Account::new("c")]).await;
    let mut at = signing_on(
        fake,
        Vec::new(),
        |setup| setup.token_endpoint(endpoint.uri()),
        frozen,
    );
    at.disk = Some(at.bench.disk());
    let imported = Imported::new("old-access", Some("old-refresh"), START - MINUTE, None).unwrap();
    let started = at.import(None, imported).await;
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(signed.account.account().name().as_str(), "account-1");
    let why = signed.unidentified.as_ref().map(Text::as_str);
    assert!(
        why.is_some_and(|why| why.starts_with("HTTP 401")),
        "{why:?}"
    );
    let (copy, _) = kept_copy(&at).expect("no copy of the renewed tokens on file");
    assert_eq!(signed.account.account().id(), copy);
    assert!(!taken_off(&at, copy));
}

/// An import that renewed and finds its account on file gives that account the
/// new tokens, and takes the copy it kept under its own ID off the file, so
/// that no start finds it with no account.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_onto_an_account_on_file_takes_its_copy_off_the_file() {
    let at = signing(&["c"], |setup| setup).await;
    let first = at
        .import(None, at.imported("c", true, START + HOUR, None))
        .await;
    let on_file = at.signed_in(first.id).await.account.account().id();
    let again = at
        .import(None, at.imported("c", true, START - MINUTE, None))
        .await;
    let signed = at.signed_in(again.id).await;
    assert!(!signed.added);
    assert_eq!(signed.account.account().id(), on_file);
    let (copy, _) = kept_copy(&at).expect("no copy of the renewed tokens on file");
    assert_ne!(copy, on_file);
    assert!(taken_off(&at, copy));
    assert_eq!(at.written(on_file).access().expose(), at.access_of("c"));
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// If an import already renewed its tokens and the profile identifies a
/// different user than the existing account holding the requested name, the
/// renewed tokens are saved under the first free `account-<n>` instead of
/// failing with `NameTaken` and losing the rotated login.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_and_names_another_person_under_a_taken_name_is_saved_under_a_free_one()
 {
    let at = signing(&["c", "d"], |setup| setup).await;
    let first = at
        .import(Some("work"), at.imported("d", true, START + HOUR, None))
        .await;
    let work = at.signed_in(first.id).await.account.account().id();
    let started = at
        .import(Some("work"), at.imported("c", true, START - MINUTE, None))
        .await;
    let signed = at.signed_in(started.id).await;
    assert!(signed.added);
    assert_eq!(signed.account.account().name().as_str(), "account-1");
    assert_eq!(signed.unidentified, None);
    let (identity, _) = signed.account.identity().unwrap();
    assert_eq!(
        identity.account().map(tug_providers::AccountUuid::as_str),
        Some("account-c")
    );
    assert_eq!(at.bench.core.accounts().0.len(), 2);
    assert_eq!(at.written(work).access().expose(), at.access_of("d"));
}

/// When a renewed import cannot read the profile and an existing account holds
/// the given name, the existing account adopts the renewed tokens while keeping
/// its stored identity, and the temporary backup copy is removed.
#[tokio::test(start_paused = true)]
async fn an_import_that_renewed_under_the_name_of_an_account_takes_it_over_when_the_profile_cannot_be_read()
 {
    let at = signing(&["d", "e"], |setup| setup).await;
    let first = at
        .import(Some("work"), at.imported("d", true, START + HOUR, None))
        .await;
    let work = at.signed_in(first.id).await.account.account().id();
    let identity = at.written(work).identity().clone();

    let unavailable = ProfileReply::ServerError { status: 503 };
    at.fake.script_profile(&"e".into(), unavailable).unwrap();
    let started = at
        .import(Some("work"), at.imported("e", true, START - MINUTE, None))
        .await;
    let view = at.ended(started.id).await;
    assert!(view.renewed);
    let Stage::SignedIn(signed) = view.stage else {
        panic!("not saved: {view:?}");
    };
    assert!(!signed.added);
    assert_eq!(signed.account.account().id(), work);
    assert_eq!(signed.account.account().name().as_str(), "work");
    assert_eq!(
        signed.unidentified.as_ref().map(Text::as_str),
        Some("HTTP 503: {}")
    );
    let written = at.written(work);
    assert_eq!(written.access().expose(), at.access_of("e"));
    assert_eq!(written.identity(), &identity);
    let (copy, _) = kept_copy(&at).expect("no copy of the renewed tokens on file");
    assert_ne!(copy, work);
    assert!(taken_off(&at, copy));
    assert_eq!(at.bench.core.accounts().0.len(), 1);
}

/// A non-renewed import whose access token expires earlier than the matching
/// account's stored credential fails with `OlderThanOnFile` without writing,
/// while equal or newer tokens update normally.
#[tokio::test(start_paused = true)]
async fn an_import_older_than_the_login_on_file_is_refused() {
    let at = signing(&["c"], |setup| setup).await;
    let first = at
        .import(None, at.imported("c", true, START + 2 * HOUR, None))
        .await;
    let account = at.signed_in(first.id).await.account.account().id();
    let written = at.disk.as_ref().unwrap().kept().len();

    let older = at
        .import(None, at.imported("c", true, START + HOUR, None))
        .await;
    assert_eq!(at.failed(older.id).await, Failure::OlderThanOnFile);
    assert_eq!(
        at.disk.as_ref().unwrap().kept().len(),
        written,
        "something was written"
    );

    let same = at
        .import(None, at.imported("c", true, START + 2 * HOUR, None))
        .await;
    let signed = at.signed_in(same.id).await;
    assert_eq!(
        (signed.added, signed.account.account().id()),
        (false, account)
    );
}

/// When the profile cannot be read during a named non-renewed import, the
/// freshness check applies against the existing account with that name,
/// rejecting older tokens and accepting newer ones.
#[tokio::test(start_paused = true)]
async fn an_import_older_than_the_login_of_the_account_of_its_name_is_refused() {
    let at = signing(&["c", "d"], |setup| setup).await;
    let first = at
        .import(Some("work"), at.imported("c", true, START + 2 * HOUR, None))
        .await;
    let work = at.signed_in(first.id).await.account.account().id();
    let written = at.disk.as_ref().unwrap().kept().len();

    let unavailable = ProfileReply::ServerError { status: 503 };
    at.fake.script_profile(&"d".into(), unavailable).unwrap();
    let older = at
        .import(Some("work"), at.imported("d", true, START + HOUR, None))
        .await;
    assert_eq!(at.failed(older.id).await, Failure::OlderThanOnFile);
    assert_eq!(
        at.disk.as_ref().unwrap().kept().len(),
        written,
        "something was written"
    );
    assert_eq!(at.written(work).access().expose(), at.access_of("c"));

    let unavailable = ProfileReply::ServerError { status: 503 };
    at.fake.script_profile(&"d".into(), unavailable).unwrap();
    let newer = at
        .import(Some("work"), at.imported("d", true, START + 3 * HOUR, None))
        .await;
    let signed = at.signed_in(newer.id).await;
    assert_eq!((signed.added, signed.account.account().id()), (false, work));
    assert_eq!(at.written(work).access().expose(), at.access_of("d"));
}

/// An import whose refresh hits a post-send reset (`Ambiguous`) stops after
/// one attempt and reports a diagnostic `NotIdentified` detail instead of
/// `TokenRejected` (since the grant was not refused).
#[tokio::test(start_paused = true)]
async fn an_import_whose_refresh_resets_after_send_does_not_retry_or_mark_token_rejected() {
    let endpoint = Endpoint::start().await;
    endpoint.script([Scripted::Reset, Scripted::Reset]);
    let frozen = freeze();
    let fake = fake_of(vec![tug_testkit::Account::new("c")]).await;
    fake.revoke_access_token(&"c".into()).unwrap();
    let mut at = signing_on(
        fake,
        Vec::new(),
        |setup| setup.token_endpoint(endpoint.uri()),
        frozen,
    );
    at.disk = Some(at.bench.disk());
    let imported = at.imported("c", true, START + HOUR, None);
    let started = at.import(None, imported).await;
    let failure = at.failed(started.id).await;
    assert_eq!(endpoint.count(), 1, "post-send reset must not retry");
    let Failure::NotIdentified { detail } = failure else {
        panic!("expected NotIdentified, got {failure:?}");
    };
    let text = detail.expect("diagnostic detail expected");
    assert!(
        text.as_str().contains("after send"),
        "expected diagnostic detail, got {text}"
    );
}
