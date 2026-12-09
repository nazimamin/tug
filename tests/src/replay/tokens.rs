//! Lightweight token-refresh model for pure-domain replay.
//!
//! Mirrors core token lifecycle rules: refreshes proactively when fewer than
//! five minutes remain before expiry, forces a refresh after a 401, and
//! succeeds unless the script queued a refresh refusal.

use std::collections::HashMap;
use std::time::Duration;

use tug_domain::{AccountId, Time};

use crate::plan::Part;
use crate::replay::start::{Start, at};

/// A token with less than this left is refreshed before it is used.
const RENEW_WITHIN: Duration = Duration::from_secs(5 * 60);
/// How long a token the fake mints lasts: its `expires_in`
/// (`crates/tug-testkit/src/wire.rs`).
const MINTED_FOR: Duration = Duration::from_secs(8 * 60 * 60);
/// When a token the plan says nothing of expires, in seconds after the
/// start: the harness writes `expiresAt` a day after the config
/// (`tests/src/config.rs`, `TOKEN_LIFETIME_MS`).
const FIRST_LIFETIME: i64 = 24 * 60 * 60;

/// When each account's access token expires, and the accounts whose next
/// refresh the fake refuses.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tokens {
    expires: HashMap<AccountId, Time>,
    refused: Vec<AccountId>,
}

impl Tokens {
    /// The tokens of `part`'s accounts as the config gives them, counted from
    /// `t0`.
    pub(crate) fn of(part: &Part, start: &Start, t0: Time) -> Tokens {
        let expires = part
            .accounts()
            .iter()
            .filter_map(|plan| {
                let expiry = plan.given_token_expiry().unwrap_or(FIRST_LIFETIME);
                Some((start.id(plan.id())?, at(t0, expiry)))
            })
            .collect();
        Tokens {
            expires,
            refused: Vec::new(),
        }
    }

    /// Whether `account`'s token is due for a refresh before it is used at
    /// `now`.
    pub(crate) fn due(&self, account: AccountId, now: Time) -> bool {
        self.expires
            .get(&account)
            .is_some_and(|expires| *expires - now < RENEW_WITHIN)
    }

    /// The fake refuses `account`'s next refresh as a dead grant.
    pub(crate) fn refuse_next(&mut self, account: AccountId) {
        self.refused.push(account);
    }

    /// Refreshes `account`'s token at `now`, and says whether the fake
    /// granted it.
    pub(crate) fn refresh(&mut self, account: AccountId, now: Time) -> bool {
        if let Some(index) = self.refused.iter().position(|refused| *refused == account) {
            self.refused.remove(index);
            return false;
        }
        self.expires.insert(account, now + MINTED_FOR);
        true
    }
}
