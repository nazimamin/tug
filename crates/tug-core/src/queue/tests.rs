//! Tests of the serialized mutation queue, verifying store-before-apply
//! persistence ordering with an in-memory store stand-in.

use std::path::PathBuf;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tug_config::ClientMode;
use tug_domain::{
    Account, AccountId, AccountName, AccountSettings, AccountThresholds, Current, Eligibility,
    Health, NewAccount, Plan, Provider, Reason, Record, Saved,
};

use super::*;
use crate::event::Event;
use crate::launch::Client;
use crate::login::Credential;
use crate::save::{NotSaved, Save};
use crate::testing::{
    Bench, DAY, HOUR, Kept, START, Setup, a_week, ask, bench, credential, fresh, id, lease, settle,
    spent,
};
use crate::view::LoginView;

/// The next save that waits for an answer, past batched records.
async fn next_save(saves: &mut mpsc::Receiver<Save>) -> Save {
    loop {
        match saves.recv().await {
            Some(Save::Batched(_)) => {}
            Some(save) => return save,
            None => panic!("the core stopped"),
        }
    }
}

/// An account named `name`, with made-up tokens a day from the start.
fn adding(name: &str) -> AddAccount {
    AddAccount {
        name: AccountName::new(name).unwrap(),
        provider: Provider::Anthropic,
        auth_kind: tug_domain::AuthKind::OAuth,
        credential: credential(id(7)),
        plan: tug_domain::Plan::default(),
        priority: None,
        upstream: None,
    }
}

fn not_saved() -> Result<(), NotSaved> {
    Err(NotSaved {
        reason: "the disk is full".to_owned(),
    })
}

/// The accounts of the pool, by ID.
fn ids(core: &Core) -> Vec<AccountId> {
    core.with(|state, _, _| {
        state
            .pool
            .accounts()
            .iter()
            .map(|found| found.id())
            .collect()
    })
}

/// Adding an account writes the credential first and the account record second,
/// joining the pool with its login only after both writes are acknowledged. Its
/// ID is minted from the clock and its priority comes from `config.toml`.
#[tokio::test(start_paused = true)]
async fn an_account_is_added_only_after_both_writes_are_acknowledged() {
    let mut bench = bench("[accounts.added]\npriority = 3\n", vec![fresh(1)]);
    let core = bench.core.clone();
    let added = tokio::spawn(async move { core.add_account(adding("added")).await });
    let minted = AccountId::from(u64::try_from(START.as_millis()).unwrap());

    let Save::Credential {
        account,
        credential,
        done,
    } = next_save(&mut bench.saves).await
    else {
        panic!("the credential is written first");
    };
    assert_eq!(account, minted);
    assert_eq!(credential.access().expose(), "access-7");
    settle().await;
    assert_eq!(ids(&bench.core), [id(1)]);
    done.send(Ok(())).unwrap();

    let Save::Records { records, done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written second");
    };
    let [Record::Added(new)] = records.as_slice() else {
        panic!("not the account's record: {records:?}");
    };
    assert_eq!((new.id(), new.name().as_str()), (minted, "added"));
    settle().await;
    assert_eq!(ids(&bench.core), [id(1)]);
    done.send(Ok(())).unwrap();

    let view = added.await.unwrap().unwrap();
    assert_eq!(view.account().name().as_str(), "added");
    assert_eq!(view.account().priority(), 3);
    assert!(!view.current());
    assert_eq!(view.login().map(LoginView::expires_at), Some(START + DAY));
    assert_eq!(ids(&bench.core), [id(1), minted]);

    // Its login is in place: with account 1 disabled, a request goes out on
    // it with its token.
    let _disk = bench.disk();
    let disable = Command::Disable { account: id(1) };
    bench.core.command(disable).await.unwrap();
    let mut flight = bench.open(ask(None));
    let sent = lease(flight.next().await);
    assert_eq!(
        (sent.account(), sent.token().expose()),
        (minted, "access-7")
    );
}

/// A failed save leaves in-memory state unchanged (whether the first or second
/// write fails) and returns [`Error::NotSaved`].
#[tokio::test(start_paused = true)]
async fn a_failed_save_applies_nothing() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let added = tokio::spawn(async move { core.add_account(adding("added")).await });
    let Save::Credential { done, .. } = next_save(&mut bench.saves).await else {
        panic!("not the credential");
    };
    done.send(Ok(())).unwrap();
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("not the record");
    };
    done.send(not_saved()).unwrap();
    let Save::RemoveCredential { done, .. } =
        crate::testing::within(next_save(&mut bench.saves)).await
    else {
        panic!("the credential comes off again");
    };
    done.send(Ok(())).unwrap();
    assert!(matches!(added.await.unwrap(), Err(Error::NotSaved(_))));
    assert_eq!(ids(&bench.core), [id(1)]);
    let logins = bench.core.with(|state, _, _| state.logins.len());
    assert_eq!(logins, 1);

    let disk = bench.disk();
    disk.fail(true);
    let refused = bench.core.add_account(adding("other")).await;
    assert!(matches!(refused, Err(Error::NotSaved(_))), "{refused:?}");
    let disable = Command::Disable { account: id(1) };
    let refused = bench.core.command(disable).await;
    assert!(matches!(refused, Err(Error::NotSaved(_))), "{refused:?}");
    let disabled = bench
        .core
        .with(|state, _, _| state.pool.account(id(1)).unwrap().disabled());
    assert!(!disabled);
    let launch = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: 1,
        mode: ClientMode::Mitm,
        claude_config_dir: None,
        profile: None,
        rule: None,
    };
    let refused = bench.core.register_launch(launch).await;
    assert!(matches!(refused, Err(Error::NotSaved(_))), "{refused:?}");
    let launches = bench.core.with(|state, _, _| state.launches.pids().len());
    assert_eq!(launches, 0);
    assert_eq!(ids(&bench.core), [id(1)]);
}

/// An add whose credential write succeeded but whose record write failed
/// removes the newly written credential so no orphaned tokens stay on disk.
#[tokio::test(start_paused = true)]
async fn an_add_whose_record_fails_takes_its_credential_off_again() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let added = tokio::spawn(async move { core.add_account(adding("added")).await });
    let Save::Credential { account, done, .. } = next_save(&mut bench.saves).await else {
        panic!("the credential is written first");
    };
    done.send(Ok(())).unwrap();
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written second");
    };
    done.send(not_saved()).unwrap();
    let after = crate::testing::within(next_save(&mut bench.saves)).await;
    let Save::RemoveCredential { account: off, done } = after else {
        panic!("the credential stays on file: {after:?}");
    };
    assert_eq!(off, account);
    done.send(Ok(())).unwrap();
    assert!(matches!(added.await.unwrap(), Err(Error::NotSaved(_))));
    assert_eq!(ids(&bench.core), [id(1)]);
}

/// Adding an OAuth account whose identity matches an account UUID already in
/// the pool is refused before any write so two accounts never contend over one
/// refresh token family. Credentials without a UUID are still accepted.
#[tokio::test(start_paused = true)]
async fn an_add_of_a_sign_in_the_pool_has_is_refused_before_any_write() {
    let mut bench = bench("", vec![fresh(1)]);
    let disk = bench.disk();
    let first = bench.core.add_account(adding("work")).await.unwrap();
    let again = bench.core.add_account(adding("work-again")).await;
    assert!(
        matches!(again, Err(Error::AccountExists(found)) if found == first.account().id()),
        "{again:?}"
    );
    assert_eq!(
        disk.kept().len(),
        2,
        "the first add's two writes and no more"
    );
    // Account 1's own sign-in, under a new name, is refused too.
    let mut same = adding("account-1-again");
    same.credential = credential(id(1));
    let refused = bench.core.add_account(same).await;
    assert!(matches!(refused, Err(Error::AccountExists(found)) if found == id(1)));

    let bare = |access: &str| {
        Credential::from_stored(
            access,
            Some("refresh-x"),
            START + DAY,
            1,
            &serde_json::json!({}),
        )
        .unwrap()
    };
    for (name, access) in [("no-uuid", "access-x"), ("no-uuid-again", "access-y")] {
        let mut unnamed = adding(name);
        unnamed.credential = bare(access);
        bench.core.add_account(unnamed).await.unwrap();
    }
    assert_eq!(ids(&bench.core).len(), 4);
}

/// Multi-org accounts sharing one `account_uuid` across distinct
/// organizations are distinct accounts and both may be added, while adding a
/// second account with the same `account_uuid` AND the same `org_uuid` is
/// refused with `Error::AccountExists`.
#[tokio::test(start_paused = true)]
async fn adding_same_account_uuid_in_different_org_succeeds_while_same_org_fails() {
    let mut bench = bench("", vec![fresh(1)]);
    let _disk = bench.disk();
    let with_org = |name: &str, access: &str, org: &str| {
        let mut add = adding(name);
        add.credential = Credential::from_stored(
            access,
            Some("refresh-org"),
            START + DAY,
            1,
            &serde_json::json!({
                "account_uuid": "11111111-2222-3333-4444-555555555555",
                "org_uuid": org,
            }),
        )
        .unwrap();
        add
    };
    let org_a = "aaaaaaaa-0000-0000-0000-000000000001";
    let org_b = "bbbbbbbb-0000-0000-0000-000000000002";

    let first = bench
        .core
        .add_account(with_org("personal", "access-a", org_a))
        .await
        .unwrap();
    let second = bench
        .core
        .add_account(with_org("company", "access-b", org_b))
        .await
        .unwrap();
    assert_ne!(first.account().id(), second.account().id());

    let duplicate = bench
        .core
        .add_account(with_org("personal-dup", "access-c", org_a))
        .await;
    assert!(
        matches!(duplicate, Err(Error::AccountExists(found)) if found == first.account().id()),
        "{duplicate:?}"
    );
}

/// Dropping a caller future while its mutation is in flight does not cancel or
/// roll back the queued job.
#[tokio::test(start_paused = true)]
async fn a_caller_that_leaves_does_not_undo_a_change() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let added = tokio::spawn(async move { core.add_account(adding("added")).await });
    let Save::Credential { done, .. } = next_save(&mut bench.saves).await else {
        panic!("not the credential");
    };
    added.abort();
    assert!(added.await.unwrap_err().is_cancelled());
    done.send(Ok(())).unwrap();
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("not the record");
    };
    done.send(Ok(())).unwrap();
    settle().await;
    assert_eq!(ids(&bench.core).len(), 2);
    let logins = bench.core.with(|state, _, _| state.logins.len());
    assert_eq!(logins, 2);
}

/// A launch token is returned once as 64 lowercase hex characters and persisted
/// as its SHA-256 hash so it stays recognized across restarts until ended.
#[tokio::test(start_paused = true)]
async fn a_launch_token_is_known_after_a_restart_by_its_hash() {
    let mut bench = bench("", vec![fresh(1)]);
    let disk = bench.disk();
    let (_, mut events) = bench.core.subscribe();
    let new = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work/project"),
        pid: 4242,
        mode: ClientMode::BaseUrl,
        claude_config_dir: Some(PathBuf::from("/work/.claude-test")),
        profile: None,
        rule: None,
    };
    let Registered { launch, token } = bench.core.register_launch(new).await.unwrap();
    let text = token.as_str();
    assert_eq!(text.len(), 64);
    assert!(
        text.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(format!("{token:?}"), "LaunchToken([redacted])");
    let kept = disk.kept();
    let [(Kept::Launch(record, saved_token), true)] = kept.as_slice() else {
        panic!("not the launch: {kept:?}");
    };
    assert_eq!(saved_token, &token);
    let hash: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    assert_eq!(
        (record.id, record.token_hash, record.started_at),
        (launch, hash, START)
    );
    let body = serde_json::json!({
        "client": "claude-code",
        "cwd": "/work/project",
        "pid": 4242,
        "mode": "base-url",
        "claude_config_dir": "/work/.claude-test",
        "profile": null,
        "rule_id": null,
    });
    assert_eq!(record.body, (2, body));
    assert_eq!(bench.core.launch_of(text), Some(launch));
    let registered = std::iter::from_fn(|| events.try_recv().ok())
        .any(|stamped| stamped.event == Event::LaunchRegistered { launch });
    assert!(registered);

    let mut again = Setup::new("", vec![fresh(1)])
        .launches(vec![record.clone()])
        .start();
    assert_eq!(again.core.launch_of(text), Some(launch));
    let _disk = again.disk();
    let exit = Exit {
        code: Some(0),
        signal: None,
    };
    again.core.end_launch(launch, exit).await.unwrap();
    assert_eq!(again.core.launch_of(text), None);
    let ended = again.core.end_launch(launch, exit).await;
    assert!(matches!(ended, Err(Error::UnknownLaunch(found)) if found == launch));
}

/// Removing an account persists the removal record first, drops the account
/// and its login once acknowledged, and then removes its credential file entry.
#[tokio::test(start_paused = true)]
async fn a_removal_takes_the_account_out_once_its_record_is_on_disk() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    let core = bench.core.clone();
    let removed =
        tokio::spawn(async move { core.command(Command::Remove { account: id(2) }).await });
    let Save::Records { records, done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written first");
    };
    assert_eq!(records, [Record::Removed(id(2))]);
    settle().await;
    assert_eq!(ids(&bench.core), [id(1), id(2)], "not before the record");
    done.send(Ok(())).unwrap();
    let Save::RemoveCredential { account, done } = next_save(&mut bench.saves).await else {
        panic!("then the credential goes");
    };
    assert_eq!(account, id(2));
    assert_eq!(ids(&bench.core), [id(1)]);
    let logins = bench
        .core
        .with(|state, _, _| state.logins.contains_key(&id(2)));
    assert!(!logins);
    done.send(Ok(())).unwrap();
    removed.await.unwrap().unwrap();
}

/// A removal whose record succeeded on disk still completes even if removing
/// the credential entry fails, leaving the account removed from memory and DB.
#[tokio::test(start_paused = true)]
async fn a_removal_whose_credential_write_fails_is_made_all_the_same() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    let core = bench.core.clone();
    let removed =
        tokio::spawn(async move { core.command(Command::Remove { account: id(2) }).await });
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written first");
    };
    done.send(Ok(())).unwrap();
    let Save::RemoveCredential { done, .. } = next_save(&mut bench.saves).await else {
        panic!("then the credential goes");
    };
    done.send(not_saved()).unwrap();
    let answer = removed.await.unwrap();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(ids(&bench.core), [id(1)]);
    let logins = bench
        .core
        .with(|state, _, _| state.logins.contains_key(&id(2)));
    assert!(!logins);
}

/// What the queue refuses before it saves anything: a name another account
/// has, an account the pool does not have, an account added with no
/// credential, and the end of a launch it does not know. An enable of an
/// account in error ends the error.
#[tokio::test(start_paused = true)]
async fn a_change_the_pool_refuses_saves_nothing() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    let disk = bench.disk();
    let taken = bench.core.add_account(adding("account-2")).await;
    assert!(
        matches!(taken, Err(Error::Domain(tug_domain::Error::NameTaken))),
        "{taken:?}"
    );
    let rename = Command::Rename {
        account: id(1),
        name: AccountName::new("account-2").unwrap(),
    };
    let taken = bench.core.command(rename).await;
    assert!(
        matches!(taken, Err(Error::Domain(tug_domain::Error::NameTaken))),
        "{taken:?}"
    );
    let unknown = bench
        .core
        .command(Command::Disable { account: id(9) })
        .await;
    assert!(matches!(unknown, Err(Error::Domain(_))), "{unknown:?}");
    let bare = bench.core.add_account(adding("bare")).await.unwrap();
    let add = Command::Add(tug_domain::NewAccount::new(
        AccountId::from(99),
        Provider::Anthropic,
        AccountName::new("no-credential").unwrap(),
        AccountSettings::default(),
        Plan::default(),
    ));
    let refused = bench.core.command(add).await;
    assert!(matches!(refused, Err(Error::NoCredential)), "{refused:?}");
    let exit = Exit {
        code: None,
        signal: Some(15),
    };
    let unknown = bench.core.end_launch(LaunchId::from(5), exit).await;
    assert!(
        matches!(unknown, Err(Error::UnknownLaunch(_))),
        "{unknown:?}"
    );
    // The one change that went through wrote its two saves, and the refused
    // ones none.
    assert_eq!(disk.kept().len(), 2);
    assert_eq!(bare.account().name().as_str(), "bare");

    let errored = bench.core.with(|state, changed, now| {
        let cause = crate::login::no_credential();
        changed.absorb(tug_domain::login_lost(&mut state.pool, id(2), &cause, now));
        matches!(
            state.pool.account(id(2)).unwrap().health(),
            Health::Error(_)
        )
    });
    assert!(errored);
    bench
        .core
        .command(Command::Enable { account: id(2) })
        .await
        .unwrap();
    let health = bench
        .core
        .with(|state, _, _| state.pool.account(id(2)).unwrap().health().clone());
    assert_eq!(health, Health::Ok);
}

/// Minted IDs start from the current epoch millisecond and strictly advance
/// past the highest persisted ID, even if multiple IDs are minted in one
/// millisecond or the clock moves backward across restarts.
#[tokio::test(start_paused = true)]
async fn an_id_is_never_minted_twice() {
    let millis = u64::try_from(START.as_millis()).unwrap();
    let mut bench = bench("", vec![fresh(1)]);
    let _disk = bench.disk();
    let first = bench.core.add_account(adding("first")).await.unwrap();
    let mut other = adding("second");
    other.credential = credential(id(8));
    let second = bench.core.add_account(other).await.unwrap();
    let launch = NewLaunch {
        client: Client::ClaudeCode,
        cwd: PathBuf::from("/work"),
        pid: 1,
        mode: ClientMode::Mitm,
        claude_config_dir: None,
        profile: None,
        rule: None,
    };
    let third = bench.core.register_launch(launch).await.unwrap();
    assert_eq!(
        (
            u64::from(first.account().id()),
            u64::from(second.account().id()),
            u64::from(third.launch)
        ),
        (millis, millis + 1, millis + 2)
    );

    let ahead = crate::testing::fresh(millis + 5000);
    let mut restarted = Setup::new("", vec![ahead]).start();
    let _disk = restarted.disk();
    let next = restarted.core.add_account(adding("next")).await.unwrap();
    assert_eq!(u64::from(next.account().id()), millis + 5001);
}

/// Once the core shuts down, queued mutations are refused with
/// [`Error::Stopping`].
#[tokio::test(start_paused = true)]
async fn a_stopped_core_takes_no_change() {
    let mut bench = bench("", vec![fresh(1)]);
    let _disk = bench.disk();
    bench.core.shutdown(std::time::Duration::from_secs(1)).await;
    let added = bench.core.add_account(adding("late")).await;
    assert!(matches!(added, Err(Error::Stopping)), "{added:?}");
    let disabled = bench
        .core
        .command(Command::Disable { account: id(1) })
        .await;
    assert!(matches!(disabled, Err(Error::Stopping)), "{disabled:?}");
    assert_eq!(ids(&bench.core), [id(1)]);
}

/// A removal and a concurrent token rewrite: upkeep rewrites tokens while the
/// removal record is in flight. Because the credential removal runs only after
/// the record lands and the account leaves memory, the removal write lands last.
#[tokio::test(start_paused = true)]
async fn tokens_written_while_a_removal_is_saved_are_taken_off_after_it() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    settle().await;
    bench.core.with(|state, _, _| {
        state.logins.get_mut(&id(2)).unwrap().mark_unsaved();
    });
    let core = bench.core.clone();
    let removed =
        tokio::spawn(async move { core.command(Command::Remove { account: id(2) }).await });
    let Save::Records { done: record, .. } = next_save(&mut bench.saves).await else {
        panic!("the record is written first");
    };
    let core = bench.core.clone();
    let rewrite = tokio::spawn(async move { core.save_unsaved().await });
    let Save::Credential {
        account,
        done: written,
        ..
    } = next_save(&mut bench.saves).await
    else {
        panic!("the upkeep writes the tokens again");
    };
    assert_eq!(account, id(2));
    written.send(Ok(())).unwrap();
    rewrite.await.unwrap();
    record.send(Ok(())).unwrap();

    let last = crate::testing::within(next_save(&mut bench.saves)).await;
    let Save::RemoveCredential { account, done } = last else {
        panic!("the tokens stay on file with no account: {last:?}");
    };
    assert_eq!(account, id(2));
    done.send(Ok(())).unwrap();
    removed.await.unwrap().unwrap();
    assert_eq!(ids(&bench.core), [id(1)]);
}

/// The same write, landing after the account has left: the write itself
/// is followed by the removal of the tokens, and the removal, which saw no
/// write while its own were out, writes nothing more.
#[tokio::test(start_paused = true)]
async fn tokens_written_after_their_account_left_are_taken_off() {
    let mut bench = Setup::new("", vec![fresh(1), fresh(2)]).on(1).start();
    settle().await;
    bench.core.with(|state, _, _| {
        state.logins.get_mut(&id(2)).unwrap().mark_unsaved();
    });
    let core = bench.core.clone();
    let rewrite = tokio::spawn(async move { core.save_unsaved().await });
    let Save::Credential { done: written, .. } = next_save(&mut bench.saves).await else {
        panic!("the upkeep writes the tokens again");
    };
    let core = bench.core.clone();
    let removed =
        tokio::spawn(async move { core.command(Command::Remove { account: id(2) }).await });
    let Save::Records { done, .. } = next_save(&mut bench.saves).await else {
        panic!("the record");
    };
    done.send(Ok(())).unwrap();
    let Save::RemoveCredential { done, .. } = next_save(&mut bench.saves).await else {
        panic!("the removal's own");
    };
    done.send(Ok(())).unwrap();
    removed.await.unwrap().unwrap();

    written.send(Ok(())).unwrap();
    let after = crate::testing::within(next_save(&mut bench.saves)).await;
    let Save::RemoveCredential { account, done } = after else {
        panic!("the tokens stay on file with no account: {after:?}");
    };
    assert_eq!(account, id(2));
    done.send(Ok(())).unwrap();
    rewrite.await.unwrap();
    settle().await;
    let more: Vec<Save> = std::iter::from_fn(|| bench.saves.try_recv().ok())
        .filter(|save| !matches!(save, Save::Batched(_)))
        .collect();
    assert!(more.is_empty(), "nothing more is written: {more:?}");
}

/// A manual switch is always recorded and reports the account's updated view
/// and eligibility. A manual choice overrides automatic ranking, so a lower-
/// priority account is eligible, while a disabled or quota-spent account
/// reports its ineligibility reason and traffic routes elsewhere.
#[tokio::test(start_paused = true)]
async fn a_switch_answers_whether_traffic_will_follow() {
    let restore = |number: u64, priority: i32, disabled: bool| {
        let name = AccountName::new(&format!("account-{number}")).unwrap();
        let settings = AccountSettings::new(priority, AccountThresholds::Inherit);
        let new = NewAccount::new(
            id(number),
            Provider::Anthropic,
            name,
            settings,
            Plan::default(),
        );
        let saved = Saved::new(a_week(), Health::Ok, None, None, Vec::new());
        Account::restore(new, disabled, saved)
    };
    let accounts = vec![
        fresh(1),
        restore(2, 1, false),
        restore(3, 0, true),
        spent(4, START + 2 * HOUR),
    ];
    let mut bench = Setup::new("[pool.storm_ramp]\nenabled = false\n", accounts)
        .on(1)
        .start();
    // A switch's choice is saved before it is answered.
    let _disk = bench.disk();
    let switch = |number: u64| Command::Switch {
        account: id(number),
    };
    let chosen = |bench: &Bench| {
        bench
            .core
            .with(|state, _, _| state.pool.current(Provider::Anthropic))
    };

    let outcome = bench.core.command(switch(2)).await.unwrap();
    assert_eq!(outcome.eligibility, Some(Eligibility::Eligible));
    let view = outcome.account.unwrap();
    assert!(view.current());
    assert_eq!(view.account().id(), id(2));
    assert_eq!(chosen(&bench), Current::Chosen(id(2)));
    let mut flight = bench.open(ask(None));
    assert_eq!(lease(flight.next().await).account(), id(2));
    drop(flight);

    for (number, reason) in [(3, Reason::Disabled), (4, Reason::Quota)] {
        let outcome = bench.core.command(switch(number)).await.unwrap();
        assert_eq!(outcome.eligibility, Some(Eligibility::Cannot(reason)));
        assert_eq!(
            outcome.account.map(|view| view.account().id()),
            Some(id(number))
        );
        assert_eq!(chosen(&bench), Current::Chosen(id(number)));
        let mut flight = bench.open(ask(None));
        assert_eq!(lease(flight.next().await).account(), id(1));
    }
}

mod reload;
mod rules;

/// When the store rejects a minted launch ID as already taken (for example
/// after a clock jump), registration mints a fresh ID, retries, and returns
/// the stored ID.
#[tokio::test(start_paused = true)]
async fn a_launch_id_the_store_has_is_minted_again() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let register = tokio::spawn(async move {
        let new = NewLaunch {
            client: Client::ClaudeCode,
            cwd: PathBuf::from("/work"),
            pid: std::process::id(),
            mode: ClientMode::Mitm,
            claude_config_dir: None,
            profile: None,
            rule: None,
        };
        core.register_launch(new).await
    });
    let mut tried = Vec::new();
    while tried.len() < 2 {
        let Some(save) = crate::testing::within(bench.saves.recv()).await else {
            panic!("the core stopped");
        };
        if let Save::Launch { launch, done, .. } = save {
            let answer = if tried.is_empty() {
                Err(NotSaved::id_taken())
            } else {
                Ok(())
            };
            tried.push(launch.id);
            done.send(answer).unwrap();
        }
    }
    let registered = register.await.unwrap().unwrap();
    assert_ne!(tried[0], tried[1]);
    assert_eq!(registered.launch, tried[1]);
    let known = bench.core.with(|state, _, _| {
        tried
            .iter()
            .map(|id| state.launches.has(*id))
            .collect::<Vec<_>>()
    });
    assert_eq!(known, [false, true]);
}

/// Interactive mutations time out after 4 s when the writer has not started:
/// the gate flips to Cancelled, so the writer skips the transaction and
/// memory stays unchanged (zero split-brain).
#[tokio::test(start_paused = true)]
async fn an_interactive_save_cancels_cleanly_at_4_seconds_if_writer_has_not_started() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let disable =
        tokio::spawn(async move { core.command(Command::Disable { account: id(1) }).await });
    let Save::Records {
        done: _done, gate, ..
    } = next_save(&mut bench.saves).await
    else {
        panic!("expected Records");
    };
    let gate = gate.expect("interactive command must attach a SaveGate");
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let err = disable.await.unwrap().unwrap_err();
    assert!(
        matches!(err, Error::NotSaved(ref not) if not.reason == "the store did not answer within 4 s"),
        "{err:?}"
    );
    assert!(
        !gate.try_start(),
        "writer must observe Cancelled and skip the SQLite transaction"
    );
    let disabled = bench
        .core
        .with(|state, _, _| state.pool.account(id(1)).unwrap().disabled());
    assert!(!disabled, "memory stayed unchanged");
}

/// If the writer already started the SQLite transaction before the 4 s timeout
/// elapses, `save_interactive` waits for the transaction to settle instead of
/// returning a false failure that would diverge memory from disk.
#[tokio::test(start_paused = true)]
async fn an_interactive_save_awaits_completion_once_writer_has_started() {
    let mut bench = bench("", vec![fresh(1)]);
    let core = bench.core.clone();
    let disable =
        tokio::spawn(async move { core.command(Command::Disable { account: id(1) }).await });
    let Save::Records { done, gate, .. } = next_save(&mut bench.saves).await else {
        panic!("expected Records");
    };
    let gate = gate.expect("interactive command must attach a SaveGate");
    assert!(gate.try_start(), "writer transitions Pending -> Running");
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    settle().await;
    assert!(
        !disable.is_finished(),
        "must keep waiting while writer is Running"
    );
    gate.finish();
    done.send(Ok(())).unwrap();
    let outcome = disable.await.unwrap().unwrap();
    assert!(outcome.account.unwrap().account().disabled());
    let disabled = bench
        .core
        .with(|state, _, _| state.pool.account(id(1)).unwrap().disabled());
    assert!(disabled, "memory matches the committed transaction");
}

#[tokio::test(start_paused = true)]
async fn api_key_account_adds_with_atomic_priority_rotates_and_skips_subscription_features() {
    let mut bench = bench("", vec![fresh(1)]);
    let _disk = bench.disk();
    let cfg_path = bench.folder().join("config.toml");
    let core = bench.core.clone();

    // Codex API key is refused immediately.
    let bad_provider = core
        .add_account(AddAccount {
            name: AccountName::new("codex-key").unwrap(),
            provider: Provider::Codex,
            auth_kind: tug_domain::AuthKind::ApiKey,
            credential: crate::Credential::api_key(
                tug_providers::AccessToken::new("sk-ant-test-key-001").unwrap(),
            ),
            plan: tug_domain::Plan::default(),
            priority: Some(100),
            upstream: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(bad_provider, Error::ApiKeyProviderUnsupported),
        "{bad_provider:?}"
    );

    // Anthropic API key enters the pool atomically at priority 100 and writes config.toml.
    let added = core
        .add_account(AddAccount {
            name: AccountName::new("api-1").unwrap(),
            provider: Provider::Anthropic,
            auth_kind: tug_domain::AuthKind::ApiKey,
            credential: crate::Credential::api_key(
                tug_providers::AccessToken::new("sk-ant-test-key-001").unwrap(),
            ),
            plan: tug_domain::Plan::default(),
            priority: Some(100),
            upstream: None,
        })
        .await
        .unwrap();
    let api_id = added.account().id();
    assert_eq!(added.account().auth_kind(), tug_domain::AuthKind::ApiKey);
    assert_eq!(added.account().priority(), 100);
    let written_toml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(written_toml.contains("priority = 100"), "{written_toml}");
    assert!(
        !written_toml.contains("sk-ant-test-key-001"),
        "API key must never touch config.toml"
    );

    // Prober, warmer, resets, and quota unknown_tiers all skip API-key accounts.
    let (probe, _) = core.probe_status();
    let api_probe = probe.accounts.iter().find(|a| a.account == api_id).unwrap();
    assert_eq!(api_probe.status, crate::ProbeState::NotApplicable);

    let (warmup, _) = core.warmup_status();
    let api_warm = warmup
        .accounts
        .iter()
        .find(|a| a.account == api_id)
        .unwrap();
    assert_eq!(api_warm.status, crate::WarmupState::NotApplicable);

    let (resets, _) = core.resets_snapshot();
    assert!(resets.accounts.iter().all(|a| a.account != api_id));

    let (quota, _) = core.quota();
    assert!(quota.unknown_tiers().all(|a| a.account().id() != api_id));

    // OAuth sign-in / import naming the API-key account is refused before starting.
    let collision = core
        .start_sign_in(crate::NewSignIn {
            provider: Provider::Anthropic,
            name: Some(AccountName::new("api-1").unwrap()),
            method: crate::Method::Browser,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(collision, Error::Domain(tug_domain::Error::NameTaken)),
        "{collision:?}"
    );

    // Rotating credential on an OAuth account is refused.
    let wrong_kind = core
        .replace_credential(
            id(1),
            tug_providers::AccessToken::new("sk-ant-rotated-002").unwrap(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(wrong_kind, Error::NotApiKeyAccount(a) if a == id(1)),
        "{wrong_kind:?}"
    );

    // Simulate 401 credential cooldown on the API-key account, then rotate key:
    // rotation must clear the cooldown and keep account ID/priority intact.
    core.with(|state, _, now| {
        let req = tug_domain::Request::new(Provider::Anthropic);
        let mut att = tug_domain::Attempt::new(state.pool.settings());
        let (admit, _) = tug_domain::admit(&mut state.pool, &req, &mut att, api_id, now);
        let tug_domain::Admit::Go(sent) = admit else {
            panic!("expected admit");
        };
        let _ = tug_domain::learn(
            &mut state.pool,
            &req,
            &mut att,
            tug_domain::Outcome::Head {
                sent,
                head: tug_domain::Head::Unauthorized {
                    readings: tug_domain::Readings::default(),
                    renewable: false,
                },
            },
            now,
        );
        assert!(
            state
                .pool
                .account(api_id)
                .unwrap()
                .credential_until()
                .is_some()
        );
    });
    let rotated = core
        .replace_credential(
            api_id,
            tug_providers::AccessToken::new("sk-ant-rotated-002").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rotated.account().id(), api_id);
    assert_eq!(rotated.account().priority(), 100);
    assert_eq!(rotated.account().credential_until(), None);
    assert_eq!(rotated.account().credential_rejections(), 0);
}
