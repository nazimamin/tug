//! `GET /v1/quota`.

use std::collections::BTreeMap;

use tug_protocol::{
    AccountQuota, AccountRef, AccountState, AuthKind, Bucket, BucketSource, Buckets, PoolBucket,
    PoolQuota, Provider, QuotaSummary, Tier, UnknownTier,
};

use crate::account::WORK;
use crate::{Reply, at, line, reply, shape};

fn spare() -> AccountRef {
    AccountRef {
        id: 1_795_858_200_002,
        name: Some("spare".into()),
    }
}

/// One account of 20 times the base plan with readings, one whose plan
/// has no known weight, and the pool's figures from the first alone.
pub fn quota_summary() -> QuotaSummary {
    let weekly = Bucket {
        used: 0.5,
        remaining: 0.5,
        resets_at: Some(at("2026-12-04T16:00:00Z")),
        seen_at: Some(at("2026-11-28T09:28:20Z")),
        source: BucketSource::Own,
    };
    let pool_weekly = PoolBucket {
        capacity_weight: 20.0,
        used_weight: 10.0,
        remaining_weight: 10.0,
        used: 0.5,
        remaining: 0.5,
        known_accounts: 1,
        next_reset_at: Some(at("2026-12-04T16:00:00Z")),
        exempt_accounts: None,
        exempt_weight: None,
    };
    QuotaSummary {
        accounts: vec![
            AccountQuota {
                account: AccountRef {
                    id: WORK,
                    name: Some("work".into()),
                },
                disabled: false,
                state: AccountState::Ok,
                tier: Tier {
                    rate_limit_tier: Some("default_claude_max_20x".into()),
                    seat_tier: None,
                    weight: Some(20),
                },
                five_hour_window: Some(true),
                weekly_window: Some(true),
                buckets: Buckets {
                    five_hour: Some(Bucket {
                        used: 0.25,
                        remaining: 0.75,
                        resets_at: Some(at("2026-11-28T12:46:40Z")),
                        seen_at: Some(at("2026-11-28T09:28:20Z")),
                        source: BucketSource::Own,
                    }),
                    weekly: Some(weekly.clone()),
                    sonnet: Some(Bucket {
                        source: BucketSource::Weekly,
                        ..weekly
                    }),
                    fable: None,
                },
                provider: Provider::Anthropic,
                auth_kind: AuthKind::OAuth,
                codex_plan_type: None,
                codex_buckets: Vec::new(),
                spend: None,
                reset_credits: None,
                subscription_lost: None,
                outside_spend: BTreeMap::new(),
                forecast: BTreeMap::new(),
                api: None,
                upstream: None,
                is_local_upstream: false,
                credit: None,
                backend_quota: None,
            },
            AccountQuota {
                account: spare(),
                disabled: false,
                state: AccountState::Resting {
                    until: at("2026-11-28T10:00:00Z"),
                },
                tier: Tier {
                    rate_limit_tier: None,
                    seat_tier: Some("team_premium".into()),
                    weight: None,
                },
                five_hour_window: None,
                weekly_window: None,
                buckets: Buckets::default(),
                provider: Provider::Anthropic,
                auth_kind: AuthKind::OAuth,
                codex_plan_type: None,
                codex_buckets: Vec::new(),
                spend: None,
                reset_credits: None,
                subscription_lost: None,
                outside_spend: BTreeMap::new(),
                forecast: BTreeMap::new(),
                api: None,
                upstream: None,
                is_local_upstream: false,
                credit: None,
                backend_quota: None,
            },
        ],
        pool: PoolQuota {
            five_hour: Some(PoolBucket {
                capacity_weight: 20.0,
                used_weight: 5.0,
                remaining_weight: 15.0,
                used: 0.25,
                remaining: 0.75,
                known_accounts: 1,
                next_reset_at: Some(at("2026-11-28T12:46:40Z")),
                exempt_accounts: Some(0),
                exempt_weight: Some(0.0),
            }),
            weekly: Some(pool_weekly.clone()),
            sonnet: Some(pool_weekly),
            fable: None,
        },
        unknown_tiers: vec![UnknownTier {
            account: spare(),
            rate_limit_tier: None,
            seat_tier: Some("team_premium".into()),
        }],
        fleet_forecast: None,
        fleet_timeline: None,
        last_event: "7f3a09c2:12".into(),
    }
}

const QUOTA_SUMMARY: &str = r#"{
  "accounts": [
    {
      "account": {
        "id": 1795858200001,
        "name": "work"
      },
      "disabled": false,
      "state": {
        "kind": "ok"
      },
      "tier": {
        "rate_limit_tier": "default_claude_max_20x",
        "seat_tier": null,
        "weight": 20
      },
      "five_hour_window": true,
      "weekly_window": true,
      "buckets": {
        "five_hour": {
          "used": 0.25,
          "remaining": 0.75,
          "resets_at": "2026-11-28T12:46:40.000Z",
          "seen_at": "2026-11-28T09:28:20.000Z",
          "source": "own"
        },
        "weekly": {
          "used": 0.5,
          "remaining": 0.5,
          "resets_at": "2026-12-04T16:00:00.000Z",
          "seen_at": "2026-11-28T09:28:20.000Z",
          "source": "own"
        },
        "sonnet": {
          "used": 0.5,
          "remaining": 0.5,
          "resets_at": "2026-12-04T16:00:00.000Z",
          "seen_at": "2026-11-28T09:28:20.000Z",
          "source": "weekly"
        },
        "fable": null
      },
      "provider": "anthropic",
      "auth_kind": "oauth",
      "codex_plan_type": null,
      "codex_buckets": [],
      "spend": null,
      "reset_credits": null,
      "subscription_lost": null,
      "outside_spend": {},
      "forecast": {},
      "api": null,
      "upstream": null,
      "is_local_upstream": false,
      "credit": null,
      "backend_quota": null
    },
    {
      "account": {
        "id": 1795858200002,
        "name": "spare"
      },
      "disabled": false,
      "state": {
        "kind": "resting",
        "until": "2026-11-28T10:00:00.000Z"
      },
      "tier": {
        "rate_limit_tier": null,
        "seat_tier": "team_premium",
        "weight": null
      },
      "five_hour_window": null,
      "weekly_window": null,
      "buckets": {
        "five_hour": null,
        "weekly": null,
        "sonnet": null,
        "fable": null
      },
      "provider": "anthropic",
      "auth_kind": "oauth",
      "codex_plan_type": null,
      "codex_buckets": [],
      "spend": null,
      "reset_credits": null,
      "subscription_lost": null,
      "outside_spend": {},
      "forecast": {},
      "api": null,
      "upstream": null,
      "is_local_upstream": false,
      "credit": null,
      "backend_quota": null
    }
  ],
  "pool": {
    "five_hour": {
      "capacity_weight": 20.0,
      "used_weight": 5.0,
      "remaining_weight": 15.0,
      "used": 0.25,
      "remaining": 0.75,
      "known_accounts": 1,
      "next_reset_at": "2026-11-28T12:46:40.000Z",
      "exempt_accounts": 0,
      "exempt_weight": 0.0
    },
    "weekly": {
      "capacity_weight": 20.0,
      "used_weight": 10.0,
      "remaining_weight": 10.0,
      "used": 0.5,
      "remaining": 0.5,
      "known_accounts": 1,
      "next_reset_at": "2026-12-04T16:00:00.000Z",
      "exempt_accounts": null,
      "exempt_weight": null
    },
    "sonnet": {
      "capacity_weight": 20.0,
      "used_weight": 10.0,
      "remaining_weight": 10.0,
      "used": 0.5,
      "remaining": 0.5,
      "known_accounts": 1,
      "next_reset_at": "2026-12-04T16:00:00.000Z",
      "exempt_accounts": null,
      "exempt_weight": null
    },
    "fable": null
  },
  "unknown_tiers": [
    {
      "account": {
        "id": 1795858200002,
        "name": "spare"
      },
      "rate_limit_tier": null,
      "seat_tier": "team_premium"
    }
  ],
  "fleet_forecast": null,
  "fleet_timeline": null,
  "last_event": "7f3a09c2:12"
}"#;

pub fn shapes() {
    shape(&quota_summary(), QUOTA_SUMMARY);
    for (source, word) in [(BucketSource::Own, "own"), (BucketSource::Weekly, "weekly")] {
        line(&source, &format!("\"{word}\""));
    }
}

pub fn replies() -> Vec<Reply> {
    vec![reply("quota summary", &quota_summary())]
}
