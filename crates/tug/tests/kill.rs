//! Crash and restart durability tests for `tug serve`: spawns the built binary
//! on a temporary state directory with an in-process fake provider, kills it
//! with `SIGKILL`, and restarts on the same directory and port.
//!
//! Verifies crash-durability guarantees: any change acknowledged to a caller
//! survives `SIGKILL`, quota readings flushed before the final batch retain
//! their values, and `config.toml` is always either the old or new complete
//! file, never a partial write.
//!
//! Kills are synchronized on observable events (API responses, fake-provider
//! requests, or held response gates) rather than wall-clock sleeps so host
//! load never flakes timing. The config-edit test adds a seeded 0 to 5 ms
//! jitter delay after sending the request and prints the seed for replay.
//!
//! Every restart also shows that the socket file a kill leaves is replaced
//! and that the folder's lock was let go, since the server starts. A kill
//! loses what the process had not handed to the system; what the system had
//! not handed to the disk is lost only to a power cut, which no test here
//! makes (`crates/tug-store/tests/store/crash.rs:14-17`).

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use nix::sys::signal::Signal;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tug_client::{Client, Error as ClientError};
use tug_config::ConfigFile;
use tug_protocol::{
    Account as Listed, AccountState, ClientMode, ErrorCode, LaunchEnd, NewCredential, NewSignIn,
    Place, QuotaWindow, RenameAccount, Secret, SettingsEdit, SettingsPatch, SignInMethod,
    SignInState, Source, Timestamp,
};
use tug_testkit::{
    Account, AccountId, Gate, Plan, Quota, Reply, Rule, TokenReply, Tokens, Usage, Window,
};

use program::{
    Answer, Bed, DAY, HOUR, MINUTE, PATIENCE, ask, ask_tunnel, completion, completion_headers,
    launch_in, listed, new_account, now, open_stream, port_of, profile_of, request, seconds,
    session, sign_in, status_of,
};

/// The model every request of these tests asks for.
const MODEL: &str = "claude-opus-5";
/// Twice the store's batch interval (`BATCH_EVERY` in
/// `crates/tug-store/src/writer.rs`): a reading this old has been written.
const QUIET: Duration = Duration::from_secs(2);
/// How many streams are in flight when the first test's server is killed.
const STREAMS: usize = 8;
/// The variable that gives the sixth test the seed of an earlier run.
const SEED: &str = "TUG_KILL_SEED";

/// The three windows of an account's quota, as the API gives them.
fn windows(account: &Listed) -> [QuotaWindow; 3] {
    [
        account.quota.five_hour,
        account.quota.weekly,
        account.quota.fable,
    ]
}

// ------------------------------------------------------------- the first

/// Verifies durability when killed mid-traffic. Accounts `a` and `b` come from
/// a seed and `c` through the API; `b` is renamed and disabled; a launch is
/// registered; a refusal of `a`'s weekly window moves the pool to `c`, as `GET
/// /v1/server` then says. After two quiet seconds, a last wave of traffic
/// brings new readings for `c` and holds eight streams open at the fake,
/// and the server is killed once all eight have begun.
///
/// The next start has what its callers heard: the three accounts with
/// their IDs, `b` under its new name and disabled, none in error for a
/// missing credential; `c` current and `a` resting until the end the
/// refusal gave it; every reading the test read before the quiet seconds
/// with the same use, reset and time, and each of `c`'s the old one or the
/// last wave's; no session until a request comes. A request through the
/// tunnel, on the same port, that trusts the authority read before the kill
/// and carries the launch's token, is served and filed under the launch,
/// in its folder, and the authority's file has the same bytes.
#[tokio::test]
async fn a_server_killed_in_the_middle_of_traffic_starts_again_with_what_its_callers_heard() {
    let start = now();
    let b_five_hour = json!({"five_hour": {"used": 0.15, "resets_at": start + 4 * HOUR, "seen_at": start - MINUTE}});
    let bed = Bed::new(
        &["a", "b", "c"],
        &[(1, "a", json!({})), (2, "b", b_five_hour)],
        "",
    )
    .await;
    let (a, c) = (AccountId::new("a"), AccountId::new("c"));
    let quota = |five_hour: f64, weekly: f64| Quota {
        five_hour: Some(Usage {
            utilization: five_hour,
            resets_at: seconds(start + 3 * HOUR),
        }),
        weekly: Some(Usage {
            utilization: weekly,
            resets_at: seconds(start + 6 * DAY),
        }),
        fable_weekly: None,
    };
    bed.fake.set_quota(&a, quota(0.3, 0.6)).unwrap();
    bed.fake.set_quota(&c, quota(0.2, 0.4)).unwrap();
    let (mut served, at) = bed.start().await;
    let client = at.client();

    let mut add_c = new_account("c", None);
    add_c.priority = Some(1);
    let added = client.add_account(&add_c).await.unwrap();
    let renamed = RenameAccount {
        name: "spare".to_owned(),
    };
    client.rename_account(2, &renamed).await.unwrap();
    client.disable_account(2).await.unwrap();
    let work = bed.folder.path("work");
    std::fs::create_dir(&work).unwrap();
    let launch = client
        .register_launch(&launch_in(&work, ClientMode::Mitm))
        .await
        .unwrap();
    let reset = seconds(start + 2 * DAY);
    bed.fake
        .set_usage(
            &a,
            json!({
                "five_hour": { "utilization": 30.0, "resets_at": seconds(start + 3 * HOUR) },
                "seven_day": { "utilization": 100.0, "resets_at": reset },
            }),
        )
        .unwrap();
    bed.fake.script(Rule::for_account(
        &a,
        Reply::WindowSpent {
            window: Window::Weekly,
            retry_after: 3600,
            resets_at: reset,
        },
    ));
    ask(at.proxy, "", &session(1), MODEL).await;
    served
        .until("the move to c", || async {
            let server = client.server().await.ok()?;
            let current = server.current.first()?.account.as_ref()?.id;
            (current == added.id).then_some(())
        })
        .await;
    let heard = listed(&client).await;
    assert!(
        matches!(heard[&1].state, AccountState::Resting { .. }),
        "{:?}",
        heard[&1].state
    );
    let authority = std::fs::read(bed.folder.state().join("ca").join("ca.pem")).unwrap();

    tokio::time::sleep(QUIET).await;
    let wave = quota(0.45, 0.65);
    bed.fake.set_quota(&c, wave).unwrap();
    bed.fake.take_requests();
    for _ in 0..STREAMS {
        bed.fake.script(Rule::for_account(&c, Reply::StallStream));
    }
    let mut streams = Vec::new();
    for _ in 0..STREAMS {
        streams.push(open_stream(at.proxy, &session(10), MODEL).await);
    }
    let reached: Vec<_> = bed
        .fake
        .take_requests()
        .into_iter()
        .filter(|request| request.path.starts_with("/v1/messages"))
        .collect();
    assert_eq!(reached.len(), STREAMS, "every stream reached the fake");
    assert!(
        reached
            .iter()
            .all(|request| request.account.as_ref() == Some(&c))
    );

    let (served, again) = bed.restart(served).await;
    drop(streams);
    let client = again.client();
    let after = listed(&client).await;
    assert_eq!(
        after.keys().copied().collect::<Vec<_>>(),
        [1, 2, added.id],
        "the three accounts with their IDs"
    );
    assert_eq!(after[&2].name.as_str(), "spare");
    assert!(after[&2].disabled);
    for account in after.values() {
        assert!(
            !matches!(account.state, AccountState::Error { .. }),
            "{}: {:?}",
            account.name,
            account.state
        );
    }
    let server = client.server().await.unwrap();
    let current = server
        .current
        .first()
        .and_then(|current| current.account.as_ref());
    assert_eq!(current.map(|account| account.id), Some(added.id));
    // The refusal's `retry-after` of an hour sets the end of the rest, and
    // the spent window's reading keeps its own reset, two days on.
    assert_eq!(
        after[&1].state, heard[&1].state,
        "a rests until the end it was given"
    );
    assert_eq!(after[&1].quota.weekly.used, Some(1.0));
    assert_eq!(windows(&after[&2]), windows(&heard[&2]), "2");
    for (kept, old) in windows(&after[&1]).into_iter().zip(windows(&heard[&1])) {
        assert_eq!(
            (kept.used, kept.resets_at),
            (old.used, old.resets_at),
            "1: {kept:?} vs {old:?}"
        );
        assert!(kept.seen_at >= old.seen_at, "1: {kept:?} vs {old:?}");
    }
    let wave_resets = |usage: Option<Usage>| {
        usage.map(|usage| {
            Timestamp::from_unix_millis(i64::try_from(usage.resets_at).unwrap() * 1000).unwrap()
        })
    };
    let new = [
        (Some(0.45), wave_resets(wave.five_hour)),
        (Some(0.65), wave_resets(wave.weekly)),
        (None, None),
    ];
    for ((kept, old), new) in windows(&after[&added.id])
        .into_iter()
        .zip(windows(&heard[&added.id]))
        .zip(new)
    {
        let was_old = kept == old;
        let is_new = (kept.used, kept.resets_at) == new && kept.seen_at >= old.seen_at;
        assert!(was_old || is_new, "{kept:?} is neither {old:?} nor {new:?}");
    }
    assert_eq!(client.sessions(None).await.unwrap().sessions, []);

    let certificate = bed.folder.path("ca-before-the-kill.pem");
    std::fs::write(&certificate, &authority).unwrap();
    let said = ask_tunnel(
        again.proxy,
        launch.token.expose(),
        &certificate,
        &session(2),
        MODEL,
    )
    .await;
    assert_eq!(said, "200");
    assert_eq!(
        std::fs::read(bed.folder.state().join("ca").join("ca.pem")).unwrap(),
        authority
    );
    let list = client.sessions(None).await.unwrap();
    let [row] = &list.sessions[..] else {
        panic!("{list:?}");
    };
    assert_eq!(row.launch, Some(launch.id));
    assert_eq!(
        row.folder.as_ref().map(|folder| folder.as_str()),
        work.to_str()
    );
    drop(served);
}

// ------------------------------------------------------------ the second

/// One change of the second test, made through the API and heard as saved,
/// and what must be true of it after the kill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Rename,
    Disable,
    Priority,
    /// A launch registered, and in the same round ended.
    Launch,
    Remove,
    /// A sign-in that adds an account in the first two rounds, by the
    /// browser's return, and signs the same two in again in the last two,
    /// by a pasted code, replacing their tokens.
    SignIn,
    /// `tug switch` to an account, a different one each round.
    Switch,
    /// An account put into error and its error on disk, then ended: by `enable`
    /// in the odd rounds, and by a sign-in that also brings another plan in the
    /// even ones.
    Repair,
}

/// The rounds of each change.
const ROUNDS: u64 = 4;
/// The fake's accounts that the sign-in rounds sign in.
const SIGNED: [&str; 2] = ["s1", "s2"];

/// Verifies every acknowledged mutation survives an immediate `SIGKILL`. Runs
/// four rounds of each change: adding, renaming, disabling, prioritizing via
/// `PATCH /v1/settings`, and removing an account; registering and ending a
/// launch; completing a sign-in; switching accounts; and recovering an errored
/// account via `enable` or re-login. Each reply is followed immediately by a
/// kill, and the next start must reflect every acknowledged change intact.
/// Because token-replacing sign-in rounds target healthy accounts, recovery
/// rounds first drive the account into error and wait for that error to flush
/// to disk before repairing it.
#[tokio::test]
async fn a_change_heard_as_saved_is_there_after_a_kill_at_once() {
    let names: Vec<String> = (1..=ROUNDS).map(|round| format!("n{round}")).collect();
    let mut accounts: Vec<&str> = names.iter().map(String::as_str).collect();
    accounts.push("a");
    accounts.extend(SIGNED);
    let bed = Bed::new(&accounts, &[(1, "a", json!({}))], "")
        .await
        .without_startup_probe();
    for name in SIGNED {
        bed.fake
            .set_profile(&name.into(), profile_of(name))
            .unwrap();
    }
    let work = bed.folder.path("work");
    std::fs::create_dir(&work).unwrap();
    let (mut served, mut at) = bed.start().await;
    let mut ids = Vec::new();
    let mut signed_ids = Vec::new();
    let mut kills = 0;
    for change in [
        Change::Add,
        Change::Rename,
        Change::Disable,
        Change::Priority,
        Change::Launch,
        Change::Remove,
        Change::SignIn,
        Change::Switch,
        Change::Repair,
    ] {
        for round in 1..=ROUNDS {
            let index = usize::try_from(round - 1).unwrap();
            let client = at.client();
            match change {
                Change::SignIn => {
                    let name = SIGNED[index % SIGNED.len()];
                    let before = bed.fake.tokens(&name.into()).unwrap();
                    let answer = if round <= 2 {
                        Answer::Browser
                    } else {
                        Answer::Paste
                    };
                    let ended = sign_in(&client, &bed.fake, name, answer).await;
                    (served, at) = bed.restart(served).await;
                    kills += 1;
                    let SignInState::SignedIn { account, .. } = ended.state else {
                        panic!("round {round}: {ended:?}");
                    };
                    if round <= 2 {
                        signed_ids.push(account.id);
                    }
                    assert_eq!(account.id, signed_ids[index % SIGNED.len()]);
                    let replaced = (round > 2).then_some(&before);
                    signed_in_whole(&bed, &at.client(), account.id, name, replaced).await;
                    continue;
                }
                Change::Switch => {
                    let to = [1, signed_ids[0], signed_ids[1], 1][index];
                    client.switch_account(to).await.unwrap();
                    (served, at) = bed.restart(served).await;
                    kills += 1;
                    let server = at.client().server().await.unwrap();
                    let current = server.current.first().unwrap();
                    let on = current.account.as_ref().map(|account| account.id);
                    assert_eq!((on, current.chosen), (Some(to), true), "round {round}");
                    continue;
                }
                Change::Repair => {
                    let (id, name) = (signed_ids[0], SIGNED[0]);
                    put_in_error(&bed, &client, at.proxy, id, round).await;
                    let plan = if round % 2 == 1 {
                        let heard = client.enable_account(id).await.unwrap();
                        assert_eq!(heard.state, AccountState::Ok, "round {round}");
                        None
                    } else {
                        let plan = if round == 2 { Plan::Pro } else { Plan::Max };
                        let profile = profile_of(name).with_plan(plan);
                        bed.fake.set_profile(&name.into(), profile).unwrap();
                        let ended = sign_in(&client, &bed.fake, name, Answer::Paste).await;
                        let SignInState::SignedIn { account, .. } = ended.state else {
                            panic!("round {round}: {ended:?}");
                        };
                        assert_eq!(account.state, AccountState::Ok, "round {round}");
                        Some(plan)
                    };
                    (served, at) = bed.restart(served).await;
                    kills += 1;
                    let after = &listed(&at.client()).await[&id];
                    assert_eq!(after.state, AccountState::Ok, "round {round}");
                    if let Some(plan) = plan {
                        let pro = Some(plan == Plan::Pro);
                        assert_eq!((after.plan.pro, after.plan.max), (pro, pro.map(|pro| !pro)));
                        signed_in_whole(&bed, &at.client(), id, name, None).await;
                    }
                    continue;
                }
                Change::Add => {
                    let added = client
                        .add_account(&new_account(&names[index], None))
                        .await
                        .unwrap();
                    ids.push(added.id);
                }
                Change::Rename => {
                    let rename = RenameAccount {
                        name: format!("r{round}"),
                    };
                    client.rename_account(ids[index], &rename).await.unwrap();
                }
                Change::Disable => {
                    client.disable_account(ids[index]).await.unwrap();
                }
                Change::Priority => {
                    let edit = SettingsEdit::Priority {
                        account: ids[index],
                        place: Place::At {
                            priority: i32::try_from(10 + round).unwrap(),
                        },
                    };
                    client
                        .edit_settings(&SettingsPatch { edits: vec![edit] })
                        .await
                        .unwrap();
                }
                Change::Launch => {
                    let launch = client
                        .register_launch(&launch_in(&work, ClientMode::BaseUrl))
                        .await
                        .unwrap();
                    (served, at) = bed.restart(served).await;
                    kills += 1;
                    let prefix = format!("/tug-launch/{}", launch.token.expose());
                    let known = session(round);
                    assert_eq!(ask(at.proxy, &prefix, &known, MODEL).await, 200);
                    let filed = filed_under(&at.client(), &known).await;
                    assert_eq!(filed, Some(launch.id), "round {round}: the launch is known");
                    let end = LaunchEnd {
                        exit_code: Some(0),
                        signal: None,
                    };
                    at.client().end_launch(launch.id, &end).await.unwrap();
                    (served, at) = bed.restart(served).await;
                    kills += 1;
                    let after = session(100 + round);
                    assert_eq!(ask(at.proxy, &prefix, &after, MODEL).await, 200);
                    let filed = filed_under(&at.client(), &after).await;
                    assert_eq!(filed, None, "round {round}: the launch ended");
                    continue;
                }
                Change::Remove => {
                    client.remove_account(ids[index]).await.unwrap();
                }
            }
            (served, at) = bed.restart(served).await;
            kills += 1;
            check(&bed, &at.client(), change, ids[index], round).await;
        }
    }
    println!("{kills} kills, each at the reply that said the change was saved");
    drop(served);
}

/// The launch the session `id` was filed under, by the session list.
async fn filed_under(client: &Client, id: &str) -> Option<u64> {
    let list = client.sessions(None).await.unwrap();
    let row = list.sessions.iter().find(|row| row.id.as_str() == id);
    row.unwrap_or_else(|| panic!("no session {id}: {list:?}"))
        .launch
}

/// What must be true after the kill that followed `change` of round
/// `round` on account `id`.
async fn check(bed: &Bed, client: &Client, change: Change, id: u64, round: u64) {
    let accounts = listed(client).await;
    let account = accounts.get(&id);
    match change {
        Change::Add => added(bed, account, round),
        Change::Rename => assert_eq!(account.unwrap().name.as_str(), format!("r{round}")),
        Change::Disable => assert!(account.unwrap().disabled, "round {round}"),
        Change::Priority => given_a_priority(bed, account.unwrap(), round),
        Change::Remove => removed(bed, account, round),
        Change::Launch | Change::SignIn | Change::Switch | Change::Repair => {
            unreachable!("checked in its round")
        }
    }
}

/// The account `id` that a sign-in of the fake's account `name` saved is
/// there after the kill, under its address, as a login, and not in error;
/// the tokens the fake now holds for it are on file, and those of
/// `replaced`, the login a second sign-in replaced, are gone.
async fn signed_in_whole(
    bed: &Bed,
    client: &Client,
    id: u64,
    name: &str,
    replaced: Option<&Tokens>,
) {
    let accounts = listed(client).await;
    let account = accounts
        .get(&id)
        .unwrap_or_else(|| panic!("{name}: the account is gone: {accounts:?}"));
    assert_eq!(account.name.as_str(), format!("{name}@example.com"));
    assert_eq!(account.source, Some(Source::Login));
    assert_eq!(account.state, AccountState::Ok, "{name}");
    let file = bed.credentials();
    let now_held = bed.fake.tokens(&name.into()).unwrap();
    assert!(
        file.contains(&now_held.access) && file.contains(&now_held.refresh),
        "{name}: the tokens the sign-in brought are not on file"
    );
    if let Some(replaced) = replaced {
        assert!(
            !file.contains(&replaced.refresh),
            "{name}: the replaced login is still on file"
        );
    }
}

/// Puts account `id`, the fake's first signed-in account, into error as a
/// refused refresh does, and waits until the error is on disk: a switch
/// makes it current, its access token is revoked and its refresh refused,
/// so a request on it meets a 401 and a renewal the token endpoint refuses,
/// and goes to another account. After an odd round's `enable` the fake
/// still refuses the login, so the even rounds need only the request.
async fn put_in_error(bed: &Bed, client: &Client, proxy: SocketAddr, id: u64, round: u64) {
    let name = AccountId::new(SIGNED[0]);
    client.switch_account(id).await.unwrap();
    if round % 2 == 1 {
        bed.fake.revoke_access_token(&name).unwrap();
        bed.fake.script_token(&name, TokenReply::Refused).unwrap();
    }
    assert_eq!(ask(proxy, "", &session(300 + round), MODEL).await, 200);
    let state = listed(client).await[&id].state.clone();
    assert!(
        matches!(state, AccountState::Error { .. }),
        "round {round}: {state:?}"
    );
    tokio::time::sleep(QUIET).await;
}

/// The token of the account that round `round` added.
fn token_of(round: u64) -> String {
    Account::new(&format!("n{round}")).access_token
}

/// The account of round `round` is there, under the name it was added
/// with, and its credential is on file, so that it is not in error.
fn added(bed: &Bed, account: Option<&Listed>, round: u64) {
    let account = account.unwrap_or_else(|| panic!("round {round}: the account is gone"));
    assert_eq!(account.name.as_str(), format!("n{round}"));
    assert!(
        !matches!(account.state, AccountState::Error { .. }),
        "{:?}",
        account.state
    );
    assert!(
        bed.credentials().contains(&token_of(round)),
        "round {round}: the credential"
    );
}

/// The account of round `round` has the priority the round gave it, and
/// the config file has the number under the account's name.
fn given_a_priority(bed: &Bed, account: &Listed, round: u64) {
    let priority = i32::try_from(10 + round).unwrap();
    assert_eq!(account.priority, priority);
    let file = bed.folder.configured();
    let line = format!("[accounts.r{round}]\npriority = {priority}\n");
    assert!(file.contains(&line), "round {round}:\n{file}");
}

/// The account of round `round` is gone, with its credential and its table
/// in the config file.
fn removed(bed: &Bed, account: Option<&Listed>, round: u64) {
    assert!(account.is_none(), "round {round}: {account:?}");
    assert!(
        !bed.credentials().contains(&token_of(round)),
        "round {round}: the credential"
    );
    let file = bed.folder.configured();
    let table = format!("[accounts.r{round}]");
    assert!(!file.contains(&table), "round {round}:\n{file}");
}

// -------------------------------------------- the third, fourth and fifth

/// Sends one completion through the proxy at `proxy` in `session`, and
/// gives its connection without reading the reply, which a kill cuts.
async fn send_without_waiting(proxy: SocketAddr, session: &str) -> TcpStream {
    let sent = request(
        "POST",
        "/v1/messages?beta=true",
        &proxy.to_string(),
        &completion_headers(session),
        completion(MODEL, false),
    );
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(&sent).await.unwrap();
    stream
}

/// A seed's reading of an access token that expires two minutes from now,
/// inside the five minutes before its end in which Tug renews a token
/// before it uses it (`MARGIN` in `crates/tug-core/src/login.rs`).
fn expiring_soon() -> serde_json::Value {
    json!({ "expires_at": now() + 2 * MINUTE })
}

/// The refresh tokens the fake's token endpoint was sent for `account`, in
/// the order they came.
fn refreshes_sent(bed: &Bed, account: &AccountId) -> Vec<String> {
    bed.fake
        .requests()
        .iter()
        .filter(|request| {
            request.path == "/v1/oauth/token" && request.account.as_ref() == Some(account)
        })
        .filter_map(|request| {
            let body = request.json()?;
            (body.get("grant_type")?.as_str()? == "refresh_token").then_some(())?;
            Some(body.get("refresh_token")?.as_str()?.to_owned())
        })
        .collect()
}

/// Verifies rotated OAuth tokens are persisted before any upstream request
/// uses them. `a`'s token has two minutes left, so the first request triggers
/// a refresh and token rotation. The fake holds that request at a gate once it
/// arrives on the new token, and the server is killed while it waits there.
/// After restart, the rotated pair is on file and the spent pair is gone, so a
/// subsequent 401 forced renewal succeeds using the new refresh token.
#[tokio::test]
async fn a_rotated_token_is_on_file_before_a_request_carries_it() {
    let bed = Bed::new(&["a"], &[(1, "a", expiring_soon())], "").await;
    let a = AccountId::new("a");
    let gate = Gate::new();
    bed.fake
        .script(Rule::for_account(&a, Reply::Text("held".to_owned())).held_by(&gate));
    let spent = bed.fake.tokens(&a).unwrap();
    let (mut served, at) = bed.start().await;
    let waiting = send_without_waiting(at.proxy, &session(1)).await;
    served
        .until("the request at the gate", || async {
            (gate.held() == 1).then_some(())
        })
        .await;
    let rotated = bed.fake.tokens(&a).unwrap();
    assert_ne!(
        rotated.refresh, spent.refresh,
        "the fake rotated the tokens"
    );
    let requests = bed.fake.requests();
    let held = requests
        .iter()
        .rev()
        .find(|request| request.path.starts_with("/v1/messages"))
        .unwrap();
    let bearer = format!("Bearer {}", rotated.access);
    assert_eq!(held.header("authorization"), Some(bearer.as_str()));

    let (served, again) = bed.restart(served).await;
    drop(waiting);

    let file = bed.credentials();
    assert!(
        file.contains(&rotated.access) && file.contains(&rotated.refresh),
        "the pair the request carried is not on file"
    );
    assert!(!file.contains(&spent.refresh), "the spent pair is on file");
    bed.fake.revoke_access_token(&a).unwrap();
    gate.open();
    assert_eq!(ask(again.proxy, "", &session(2), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(a.clone()));
    assert_eq!(
        refreshes_sent(&bed, &a),
        [spent.refresh.clone(), rotated.refresh.clone()],
        "the forced renewal sent the refresh token on file"
    );
    let accounts = listed(&again.client()).await;
    assert_eq!(accounts[&1].state, AccountState::Ok);
    drop(served);
}

/// Verifies recovery after `SIGKILL` during the unavoidable token-rotation
/// window. `a`'s token has two minutes left alongside `b`. The first request
/// refreshes `a`, the fake rotates the tokens and holds its reply at
/// `hold_token`, and the server is killed before receiving the reply. After
/// restart, `a`'s spent refresh token is rejected so `a` enters error with
/// `refresh_rejected` and remedy `tug login`, while `b` serves the request.
#[tokio::test]
async fn a_kill_while_a_refresh_is_out_leaves_the_account_asking_for_a_new_sign_in() {
    let bed = Bed::new(
        &["a", "b"],
        &[(1, "a", expiring_soon()), (2, "b", json!({}))],
        "",
    )
    .await;
    let a = AccountId::new("a");
    let gate = Gate::new();
    bed.fake.hold_token(&a, &gate).unwrap();
    let spent = bed.fake.tokens(&a).unwrap();
    let (mut served, at) = bed.start().await;
    let waiting = send_without_waiting(at.proxy, &session(1)).await;
    served
        .until("the refresh at the gate", || async {
            (gate.held() == 1).then_some(())
        })
        .await;
    let rotated = bed.fake.tokens(&a).unwrap();
    assert_ne!(
        rotated.refresh, spent.refresh,
        "the fake rotated the tokens"
    );

    let (served, again) = bed.restart(served).await;
    drop(waiting);
    gate.open();

    let file = bed.credentials();
    assert!(
        file.contains(&spent.refresh),
        "the spent pair is not on file"
    );
    assert!(
        !file.contains(&rotated.refresh),
        "the held reply reached the file"
    );
    assert_eq!(ask(again.proxy, "", &session(2), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(AccountId::new("b")));
    let accounts = listed(&again.client()).await;
    let AccountState::Error { code, remedy, .. } = &accounts[&1].state else {
        panic!("a is not in error: {:?}", accounts[&1].state);
    };
    assert_eq!(code.as_str(), "refresh_rejected");
    assert_eq!(
        remedy.as_ref().map(|remedy| remedy.as_str()),
        Some("tug login")
    );
    assert_eq!(accounts[&2].state, AccountState::Ok);
    drop(served);
}

/// Whether something listens on the loopback port `port`.
async fn listens(port: u16) -> bool {
    TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .is_ok()
}

/// Verifies an in-progress browser sign-in leaves no partial state across
/// `SIGKILL`. After restart, accounts and credentials are unchanged,
/// `GET /v1/logins/{id}` returns 404, and the old loopback callback port is
/// closed.
#[tokio::test]
async fn a_kill_during_a_sign_in_leaves_nothing_behind() {
    let bed = Bed::new(&["a", "c"], &[(1, "a", json!({}))], "").await;
    bed.fake.set_profile(&"c".into(), profile_of("c")).unwrap();
    let (served, at) = bed.start().await;
    let client = at.client();
    let accounts = |list: std::collections::BTreeMap<u64, Listed>| {
        list.into_values()
            .map(|account| (account.id, account.name.as_str().to_owned()))
            .collect::<Vec<_>>()
    };
    let before = accounts(listed(&client).await);
    let file = bed.credentials();
    let new = NewSignIn {
        provider: None,
        name: None,
        method: SignInMethod::Browser,
        routing: None,
    };
    let started = client.start_sign_in(&new).await.unwrap();
    let id = started.sign_in.id;
    let link = started.browser_url.unwrap();
    let approved = bed.fake.authorize(&"c".into(), link.expose()).unwrap();
    let port = port_of(&approved.callback_url());
    assert!(listens(port).await, "the sign-in's listener is not up");
    assert!(matches!(
        client.sign_in(id).await.unwrap().state,
        SignInState::Waiting { .. }
    ));

    let (served, again) = bed.restart(served).await;

    let client = again.client();
    assert_eq!(accounts(listed(&client).await), before);
    assert_eq!(bed.credentials(), file);
    match client.sign_in(id).await {
        Err(ClientError::Refused(problem)) => {
            assert_eq!(
                (problem.status, problem.code),
                (404, ErrorCode::UnknownSignIn)
            );
        }
        other => panic!("the sign-in is known after the kill: {other:?}"),
    }
    assert!(
        !listens(port).await,
        "something listens on the sign-in's port"
    );
    drop(served);
}

/// Verifies orphaned import tokens survive `SIGKILL` during the profile read.
/// An import of an expired login renews it (retiring Claude Code's refresh
/// token) and writes the renewed pair to `credentials.json` before calling the
/// profile endpoint. When killed while `hold_profile` pauses the profile read,
/// the next startup adopts the orphaned credential under the requested name
/// with source `import` so it serves immediately without losing the login.
#[tokio::test]
async fn a_kill_during_the_profile_read_of_an_import_that_renewed_keeps_its_login() {
    let bed = Bed::new(&["c"], &[], "").await;
    let c = AccountId::new("c");
    bed.fake.set_profile(&c, profile_of("c")).unwrap();
    let gate = Gate::new();
    bed.fake.hold_profile(&c, &gate).unwrap();
    let (mut served, at) = bed.start().await;
    let given = bed.fake.tokens(&c).unwrap();
    let new = NewSignIn {
        provider: None,
        name: Some("work".to_owned()),
        method: SignInMethod::Credential {
            credential: NewCredential {
                access_token: Secret::new(given.access.clone()),
                refresh_token: Some(Secret::new(given.refresh.clone())),
                expires_at: Timestamp::from_unix_millis(now() - MINUTE).unwrap(),
                refresh_expires_at: None,
            },
            identity: None,
        },
        routing: None,
    };
    at.client().start_sign_in(&new).await.unwrap();
    served
        .until("the profile read at the gate", || async {
            (gate.held() == 1).then_some(())
        })
        .await;
    let renewed = bed.fake.tokens(&c).unwrap();
    assert_ne!(
        renewed.refresh, given.refresh,
        "the fake rotated the tokens"
    );

    let (served, again) = bed.restart(served).await;
    gate.open();

    let file = bed.credentials();
    assert!(
        file.contains(&renewed.access) && file.contains(&renewed.refresh),
        "the renewed login is not on file"
    );
    assert!(!file.contains("renewed_import"), "the copy keeps its mark");
    let accounts = listed(&again.client()).await;
    let [account] = accounts.values().collect::<Vec<_>>()[..] else {
        panic!("{accounts:?}");
    };
    assert_eq!(account.name.as_str(), "work");
    assert_eq!(account.source, Some(Source::Import));
    assert_eq!(account.state, AccountState::Ok);
    assert_eq!(ask(again.proxy, "", &session(1), MODEL).await, 200);
    assert_eq!(bed.last_served(), Some(c.clone()));
    assert_eq!(
        refreshes_sent(&bed, &c),
        std::slice::from_ref(&given.refresh)
    );
    drop(served);
}

// ------------------------------------------------------------- the sixth

/// The rounds of the sixth test.
const EDITS: i32 = 12;
/// The latest a kill comes after its request is sent, in microseconds.
const LATEST_KILL_US: u64 = 5_000;

/// The config of the sixth test: comments on every kind of line, around the
/// one account's table, whose priority the rounds change.
const COMMENTED: &str = "\
# Made by hand. Every comment here must survive every round.
[pool]
hold_seconds = 0 # no hold

# The first account.
[accounts.a]
# Its place among the others.
priority = 0 # lower is preferred
";

/// A number different on each call, from the system's random state.
fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

/// SplitMix64: the next number of the sequence that `state` is in.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Verifies atomic `config.toml` writes under `SIGKILL` across twelve
/// jittered `PATCH /v1/settings` priority edits (reproducible via
/// `TUG_KILL_SEED`). After every kill, `config.toml` matches either the prior
/// or updated file byte-for-byte with comments preserved, and always reflects
/// the update once a `200` reply was received.
#[tokio::test]
async fn a_kill_during_a_config_edit_leaves_the_old_file_or_the_new_one() {
    let seed = std::env::var(SEED)
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or_else(random);
    println!("seed {seed}; run it again with {SEED}={seed}");
    let mut state = seed;
    let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
    let base = bed.folder.configured();
    bed.folder.configure(&format!("{base}{COMMENTED}"));
    let mut priority = 0;
    let (mut served, mut at) = bed.start().await;
    // Read once the server has started: a first start that found its port
    // taken wrote another into the file.
    let mut file = bed.folder.configured();
    let mut tally = [0, 0];
    for round in 1..=EDITS {
        let delay = Duration::from_micros(next(&mut state) % (LATEST_KILL_US + 1));
        let wanted = priority + round;
        let edited = file.replace(
            &format!("priority = {priority} #"),
            &format!("priority = {wanted} #"),
        );
        assert_ne!(edited, file);
        let body = json!({"edits": [{"edit": "priority", "account": 1, "place": "at", "priority": wanted}]})
            .to_string();
        let headers = [
            ("content-type", "application/json"),
            ("accept", "application/json"),
        ];
        let mut stream = UnixStream::connect(&at.socket).await.unwrap();
        stream
            .write_all(&request(
                "PATCH",
                "/v1/settings",
                "localhost",
                &headers,
                &body,
            ))
            .await
            .unwrap();
        // Blocking on purpose: a timer of the runtime has a resolution of a
        // millisecond, and the delay is drawn in microseconds.
        std::thread::sleep(delay);
        served.signal(Signal::SIGKILL);
        let mut reply = Vec::new();
        let _ = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut reply)).await;
        let heard = status_of(&reply) == Some(200);
        served.killed().await;
        let now_on_disk = bed.folder.configured();
        let new = now_on_disk == edited;
        assert!(
            new || now_on_disk == file,
            "round {round}, {delay:?} after the request: the file is neither the old nor the new \
             one:\n{now_on_disk}"
        );
        assert!(
            !heard || new,
            "round {round}: the reply was heard and the file is the old one"
        );
        ConfigFile::read(&bed.folder.config())
            .unwrap_or_else(|error| panic!("round {round}: {error}"));
        tally[usize::from(new)] += 1;
        if new {
            file = edited;
            priority = wanted;
        }
        (served, at) = bed.start().await;
        let accounts = listed(&at.client()).await;
        assert_eq!(
            accounts[&1].priority, priority,
            "round {round}: the number in force"
        );
    }
    println!(
        "{EDITS} kills: {} left the old file, {} the new one",
        tally[0], tally[1]
    );
    drop(served);
}

/// The test support's own rule (item 18 of the fix round): a bed draws its port
/// before the first start, and a test beside it can take that port before the
/// server binds it, as one did once. The first start then draws another and
/// starts again; a restart keeps the port it had. Here this test takes the port
/// itself.
#[tokio::test]
async fn a_beds_first_start_moves_off_a_port_taken_before_it_and_a_restart_keeps_it() {
    // A test beside this one can take the drawn port first too, and then
    // this test cannot hold it: it draws another bed.
    let (bed, taken) = loop {
        let bed = Bed::new(&["a"], &[(1, "a", json!({}))], "").await;
        if let Ok(taken) = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, bed.port())) {
            break (bed, taken);
        }
    };
    let drawn = bed.port();

    let (served, at) = bed.start().await;

    assert_ne!(at.proxy.port(), drawn);
    assert_eq!(at.proxy.port(), bed.port());
    assert!(
        bed.folder
            .configured()
            .contains(&format!("\n[proxy]\nport = {}\n", bed.port())),
        "{}",
        bed.folder.configured()
    );
    drop(taken);
    let (_served, again) = bed.restart(served).await;
    assert_eq!(again.proxy.port(), at.proxy.port());
}
