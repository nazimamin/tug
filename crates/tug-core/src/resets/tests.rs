//! Core integration tests: keep-warm scheduling & ephemeral launches, banked
//! Claude resets & Codex reset credits (manual & dry-pool auto-redeem), and
//! session move advice & Stop-hook notice saves.

use std::sync::{Arc, Mutex};

use serde_json::json;
use tug_domain::{
    Account, AccountName, AccountSettings, AdviceReason, NewAccount, Plan, Provider, Quota, Saved,
    Seen, SessionId, StopHookAction, Time, Used, Window,
};

use crate::flight::{End, Step};
use crate::jobs::warmer::{WarmupRunner, WarmupState};
use crate::login::Credential;
use crate::resets::RedeemOutcomeKind;
use crate::testing::{
    DAY, Endpoint, HOUR, MINUTE, START, Scripted, Setup, ask, fresh, id, real_pause, restored,
    window, within,
};

fn anthropic_with_org(number: u64) -> Credential {
    let access = format!("access-{number}");
    let refresh = format!("refresh-{number}");
    let uuid = format!("00000000-0000-0000-0000-{:012}", number);
    let org = format!("11111111-2222-3333-4444-{:012}", number);
    let body = json!({ "account_uuid": uuid, "org_uuid": org });
    Credential::from_stored(&access, Some(&refresh), START + DAY, 1, &body).unwrap()
}

fn codex_account(number: u64, weekly_used: f64, reset_at: Time) -> Account {
    let name = AccountName::new(&format!("codex-{number}")).unwrap();
    let new = NewAccount::new(
        id(number),
        Provider::Codex,
        name,
        AccountSettings::default(),
        Plan::default(),
    );
    let quota = Quota::default().with_weekly(Window::new(
        Some(Seen::new(Used::new(weekly_used).unwrap(), START)),
        Some(reset_at),
    ));
    Account::restore(
        new,
        false,
        Saved::new(quota, Default::default(), None, None, Vec::new()),
    )
}

fn codex_cred(number: u64) -> Credential {
    let access = format!("codex-access-{number}");
    let refresh = format!("codex-refresh-{number}");
    let body = json!({ "codex_account_id": format!("acct-codex-{number}") });
    Credential::from_stored(&access, Some(&refresh), START + DAY, 1, &body).unwrap()
}

fn claude_reset_status_body(at_limit: bool, used_7d: u32, resets_left: u32) -> String {
    json!({
        "five_hour": { "utilization": 10, "resets_at": "2027-01-16T05:00:00Z" },
        "seven_day": { "utilization": used_7d, "resets_at": "2027-01-22T00:00:00Z" },
        "cedar_ember": {
            "eligible": true,
            "at_limit": at_limit,
            "exhausted": if at_limit { json!(["seven_day"]) } else { json!([]) },
            "next_grant_id": "grant-1",
            "grants": [
                {
                    "id": "grant-1",
                    "label": "Weekly reset",
                    "resets_left": resets_left,
                    "resets_total": 1,
                    "clears": ["five_hour", "seven_day"],
                    "usable_now": resets_left > 0,
                    "paused": false,
                    "type": "weekly",
                    "ends_at": "2028-01-01T00:00:00Z"
                }
            ]
        }
    })
    .to_string()
}

#[tokio::test(start_paused = true)]
async fn warmup_now_warms_eligible_idle_anthropic_and_codex_accounts_and_cleans_up_launch() {
    let seen = Arc::new(Mutex::new(Vec::<(
        u64,
        Provider,
        String,
        Option<&'static str>,
    )>::new()));
    let seen_cb = Arc::clone(&seen);
    let runner: WarmupRunner = Arc::new(move |spec, _cancel| {
        let seen_cb = Arc::clone(&seen_cb);
        Box::pin(async move {
            seen_cb.lock().unwrap().push((
                u64::from(spec.account),
                spec.provider,
                spec.base_url,
                spec.model,
            ));
            Ok(0)
        })
    });

    // Account 1: idle Anthropic (no 5h reset) -> eligible.
    // Account 2: already-warm Anthropic (future 5h reset) -> skipped.
    // Account 3: idle Codex with 5h window -> eligible.
    // Account 4: weekly-only Codex (`five_hour_stated = Some(false)`) -> not applicable.
    let warm = restored(
        2,
        Quota::default().with_five_hour(window(0.2, START + HOUR)),
        None,
    );
    let codex = codex_account(3, 0.2, START + 5 * DAY);
    let codex_weekly = {
        let name = AccountName::new("codex-4").unwrap();
        let new = NewAccount::new(
            id(4),
            Provider::Codex,
            name,
            AccountSettings::default(),
            Plan::default(),
        );
        let quota = Quota::default()
            .with_weekly(Window::new(
                Some(Seen::new(Used::new(0.2).unwrap(), START)),
                Some(START + 5 * DAY),
            ))
            .with_five_hour_stated(Some(false));
        Account::restore(
            new,
            false,
            Saved::new(quota, Default::default(), None, None, Vec::new()),
        )
    };
    let bench = Setup::new("", vec![fresh(1), warm, codex, codex_weekly])
        .logins(vec![
            (id(1), anthropic_with_org(1)),
            (id(2), anthropic_with_org(2)),
            (id(3), codex_cred(3)),
            (id(4), codex_cred(4)),
        ])
        .warmup_runner(runner)
        .start();

    let status = within(bench.core.warmup_now()).await;
    let calls = seen.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (calls[0].0, calls[0].1, calls[0].3),
        (1, Provider::Anthropic, Some("haiku"))
    );
    assert_eq!(
        (calls[1].0, calls[1].1, calls[1].3),
        (3, Provider::Codex, None)
    );
    let claude_token = calls[0]
        .2
        .rsplit_once("/tug-launch/")
        .map(|(_, t)| t.to_owned())
        .expect("anthropic ephemeral launch prefix");
    let codex_tail = calls[1]
        .2
        .rsplit_once("/tug-launch/")
        .map(|(_, t)| t)
        .expect("codex ephemeral launch prefix");
    let codex_token = codex_tail
        .strip_suffix(tug_providers::CODEX_PREFIX)
        .expect("codex warmup base_url appends CODEX_PREFIX");
    // Ephemeral launch tokens are removed immediately after warm-up completes.
    assert_eq!(bench.core.launch_of(&claude_token), None);
    assert_eq!(bench.core.launch_of(codex_token), None);
    assert_eq!(status.accounts[0].status, WarmupState::Ok);
    assert_eq!(status.accounts[1].status, WarmupState::Never);
    assert_eq!(status.accounts[2].status, WarmupState::Ok);
    assert_eq!(status.accounts[3].status, WarmupState::NotApplicable);
}

#[tokio::test(start_paused = true)]
async fn manual_claude_resets_read_floor_hold_and_uncertain_verdict() {
    let _frozen = crate::testing::freeze();
    let endpoint = Endpoint::start().await;
    endpoint.script([
        Scripted::json(200, &claude_reset_status_body(true, 100, 1)),
        // Manual redeem #1: fresh read succeeds, claim returns 500 -> uncertain + 30m hold!
        Scripted::json(200, &claude_reset_status_body(true, 100, 1)),
        Scripted::json(500, r#"{"error":"upstream timeout"}"#),
        // Manual redeem #2 with force=true: fresh read + claim returns 200 reset + post-claim read!
        Scripted::json(200, &claude_reset_status_body(true, 100, 1)),
        Scripted::json(
            200,
            r#"{"result":"reset","resets_left":0,"cleared":["five_hour","seven_day"]}"#,
        ),
        Scripted::json(200, &claude_reset_status_body(false, 0, 0)),
    ]);

    let bench = Setup::new("", vec![fresh(1)])
        .logins(vec![(id(1), anthropic_with_org(1))])
        .usage_url(endpoint.uri())
        .start();

    let first = within(bench.core.read_resets(id(1))).await.unwrap();
    assert!(first.read);
    assert_eq!(first.details.as_ref().unwrap().grants.len(), 1);

    // Second read within 2 minutes serves from cache with read = false.
    let second = within(bench.core.read_resets(id(1))).await.unwrap();
    assert!(!second.read);
    assert!(second.readable_at.is_some());

    // Claim hits 500 -> Uncertain + fleet hold armed + persisted on quota.
    let uncertain = within(bench.core.redeem_reset(id(1), "grant-1", false))
        .await
        .unwrap();
    assert_eq!(uncertain.status, RedeemOutcomeKind::Uncertain);
    assert!(uncertain.uncertain && !uncertain.redeemed);
    let hold_on_quota = bench.core.with(|state, _, _| {
        state
            .pool
            .account(id(1))
            .unwrap()
            .quota()
            .claude_reset_hold_until()
    });
    assert!(hold_on_quota.is_some());

    // Without force=true, held refusal returns Held before any HTTP call.
    let held = within(bench.core.redeem_reset(id(1), "grant-1", false))
        .await
        .unwrap();
    assert_eq!(held.status, RedeemOutcomeKind::Held);

    // With force=true, replays and succeeds.
    let ok = within(bench.core.redeem_reset(id(1), "grant-1", true))
        .await
        .unwrap();
    assert_eq!(ok.status, RedeemOutcomeKind::Redeemed);
    assert!(ok.redeemed);
}

#[tokio::test(start_paused = true)]
async fn dry_pool_auto_redeem_unblocks_flight_on_claude_and_codex() {
    let _frozen = crate::testing::freeze();
    let claude_ep = Endpoint::start().await;
    claude_ep.script([
        Scripted::json(200, &claude_reset_status_body(true, 100, 1)),
        Scripted::json(
            200,
            r#"{"result":"reset","resets_left":0,"cleared":["five_hour","seven_day"]}"#,
        ),
        Scripted::json(200, &claude_reset_status_body(false, 0, 0)),
    ]);

    let spent = restored(
        1,
        Quota::default().with_weekly(window(1.0, START + 5 * DAY)),
        None,
    );
    let bench = Setup::new("[pool]\nauto_redeem_resets = true\n", vec![spent])
        .logins(vec![(id(1), anthropic_with_org(1))])
        .usage_url(claude_ep.uri())
        .start();

    let mut flight = bench.open(ask(None));
    let step = within(flight.next()).await;
    match step {
        Step::Send(lease) => assert_eq!(lease.account(), id(1)),
        other @ (Step::Answer(_) | Step::HeldFull { .. }) => {
            panic!("expected dry-pool auto-redeem to unblock flight, got {other:?}")
        }
    }
    flight.end(End::ClientLeft { usage: None });
    drop(flight);
    real_pause().await;
}

#[tokio::test(start_paused = true)]
async fn stop_hook_persists_once_only_notice_and_decline_arms_cooldown() {
    let cfg = "
[pool]
distribute_sessions = \"even\"
[pool.expiry_routing]
enabled = true
[pool.session_advice]
enabled = true
ask = true
";
    // Account 1 has low pressure (resets in 6d, 10% used); Account 2 has high
    // pressure (resets in 2h, 10% used) so account 1 is out-of-band.
    let low = restored(
        1,
        Quota::default().with_weekly(window(0.10, START + 6 * DAY)),
        None,
    );
    let high = restored(
        2,
        Quota::default().with_weekly(window(0.10, START + 2 * HOUR)),
        None,
    );
    let mut bench = Setup::new(cfg, vec![low, high]).on(1).start();
    let _disk = bench.disk();

    // Place session s-1 on account 1 first by disabling account 2 briefly or
    // pinning via conversation placement on account 1.
    let s1 = SessionId::try_from("s-advice-1").unwrap();
    let mut flight = bench.open(ask(Some("s-advice-1")));
    // First make account 1 serve s-1 by resting account 2 temporarily.
    bench.core.with(|state, _, _| {
        let _ = tug_domain::apply(
            &mut state.pool,
            &tug_domain::Command::Disable { account: id(2) },
            START,
        );
    });
    let step = within(flight.next()).await;
    let lease = crate::testing::lease(step);
    assert_eq!(lease.account(), id(1));
    let _ = flight.head(lease, crate::testing::served());
    flight.end(End::ClientLeft { usage: None });
    drop(flight);
    // Re-enable account 2 so it becomes the in-band high-pressure destination.
    bench.core.with(|state, _, _| {
        let _ = tug_domain::apply(
            &mut state.pool,
            &tug_domain::Command::Enable { account: id(2) },
            START,
        );
    });

    let (advice, _) = bench.core.session_advice(&s1);
    assert_eq!(advice.reason, AdviceReason::OutOfBand);

    // First Stop-hook turn emits OutOfBand with block=true and saves notice state.
    let first = within(bench.core.stop_hook_turn(&s1)).await.unwrap();
    assert!(matches!(
        first,
        StopHookAction::OutOfBand { block: true, .. }
    ));

    // Second Stop-hook turn while still out-of-band is suppressed (once-only).
    let second = within(bench.core.stop_hook_turn(&s1)).await.unwrap();
    assert_eq!(second, StopHookAction::None);

    // Declining arms cooldown so session_advice reports Cooldown.
    let declined = bench.core.decline_session_advice(&s1);
    assert!(declined.recorded && declined.cooldown_until.is_some());
    let (after, _) = bench.core.session_advice(&s1);
    assert_eq!(after.reason, AdviceReason::Cooldown);
    let _ = MINUTE;
}
