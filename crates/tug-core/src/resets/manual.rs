//! On-demand manual reset reads (`POST /v1/resets/read`) and operator-chosen
//! redemptions (`POST /v1/resets/redeem`).

use std::time::Duration;

use tokio::sync::watch;
use tug_domain::{
    AccountId, AccountName, CLAUDE_REDEEM_BUDGET_MS, CODEX_REDEEM_BUDGET_MS, ProbedQuota, Provider,
    RESET_CLAIM_TTL_MS, Text, Time,
};
use tug_providers::{AccessToken, PROBE_TIMEOUT};

use super::{
    AccountResetDetailsView, CachedResetReading, ClaimOutcome, ManualRedeemOutcome,
    RedeemOutcomeKind, ResetReadOutcome, account_block, build_details, login_ids, readable_at,
    safe_text,
};
use crate::core::Core;
use crate::error::Error;

struct AccountInfo {
    name: AccountName,
    provider: Provider,
    blocked: Option<&'static str>,
    long_lived: bool,
    org_uuid: Option<tug_providers::OrgUuid>,
    codex_account_id: Option<String>,
}

struct ManualGuard {
    core: Core,
}

impl Drop for ManualGuard {
    fn drop(&mut self) {
        self.core.inner().resets.lock().manual_in_flight = false;
    }
}

struct PendingReadGuard {
    core: Core,
    account: AccountId,
    tx: watch::Sender<bool>,
}

impl Drop for PendingReadGuard {
    fn drop(&mut self) {
        let mut resets = self.core.inner().resets.lock();
        resets.pending_reads.remove(&self.account);
        drop(resets);
        let _ = self.tx.send(true);
    }
}

impl Core {
    /// Performs an on-demand upstream reset read for `account`, respecting the
    /// 2-minute per-account floor (`RESET_READ_FLOOR_MS`) and upstream
    /// `Retry-After`.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`) when `account` is not in the pool.
    pub async fn read_resets(&self, account: AccountId) -> Result<ResetReadOutcome, Error> {
        let info = self.account_reset_info(account)?;
        let now = self.now();
        if let Some(wait_until) = self.read_floor_until(account, now) {
            return Ok(ResetReadOutcome {
                account,
                name: info.name,
                read: false,
                details: self.cached_details_for(account),
                readable_at: Some(wait_until),
            });
        }
        if let Some(mut rx) = self.join_or_start_pending_read(account) {
            let _ = rx.wait_for(|done| *done).await;
            let now = self.now();
            return Ok(ResetReadOutcome {
                account,
                name: info.name,
                read: true,
                details: self.cached_details_for(account),
                readable_at: self.read_floor_until(account, now),
            });
        }
        let (tx, _rx) = watch::channel(false);
        {
            self.inner()
                .resets
                .lock()
                .pending_reads
                .insert(account, tx.subscribe());
        }
        let _guard = PendingReadGuard {
            core: self.clone(),
            account,
            tx,
        };
        self.run_manual_read(account, &info).await;
        let now = self.now();
        Ok(ResetReadOutcome {
            account,
            name: info.name,
            read: true,
            details: self.cached_details_for(account),
            readable_at: self.read_floor_until(account, now),
        })
    }

    fn join_or_start_pending_read(&self, account: AccountId) -> Option<watch::Receiver<bool>> {
        self.inner()
            .resets
            .lock()
            .pending_reads
            .get(&account)
            .cloned()
    }

    async fn run_manual_read(&self, account: AccountId, info: &AccountInfo) {
        if info.long_lived {
            let reason = info
                .blocked
                .unwrap_or("long-lived tokens are inference-only and cannot read or redeem resets");
            self.record_read_error(account, safe_text(reason));
            return;
        }
        let access = match self
            .ensure_token_for_probe(account, info.provider, None)
            .await
        {
            Ok(token) => token,
            Err(detail) => {
                let err = detail.unwrap_or_else(|| safe_text("token refresh failed"));
                self.record_read_error(account, err);
                return;
            }
        };
        let _ = self
            .fetch_fresh_for_account(account, info, &access, PROBE_TIMEOUT)
            .await;
    }

    async fn fetch_fresh_for_account(
        &self,
        account: AccountId,
        info: &AccountInfo,
        access: &AccessToken,
        timeout: Duration,
    ) -> Result<(), Text> {
        match info.provider {
            Provider::Anthropic => {
                let (_, usage) = self
                    .fetch_claude_status(account, access, timeout)
                    .await
                    .map_err(|(e, _)| e)?;
                self.apply_probed_usage(account, ProbedQuota::Anthropic(*usage));
                Ok(())
            }
            Provider::Codex => {
                let Some(codex_id) = info.codex_account_id.as_deref() else {
                    let err = safe_text("missing Codex account id");
                    self.record_read_error(account, err.clone());
                    return Err(err);
                };
                self.fetch_codex_details(account, access, codex_id, timeout)
                    .await
                    .map(|_| ())
                    .map_err(|(e, _)| e)
            }
        }
    }

    fn record_read_error(&self, account: AccountId, error: Text) {
        let now = self.now();
        let mut resets = self.inner().resets.lock();
        let prev = resets.readings.get(&account).cloned();
        resets.readings.insert(
            account,
            CachedResetReading {
                claude: prev.as_ref().and_then(|p| p.claude.clone()),
                codex: prev.as_ref().and_then(|p| p.codex.clone()),
                read_at: now,
                seen_at: prev.as_ref().and_then(|p| p.seen_at),
                error: Some(error),
                retry_at: None,
            },
        );
    }

    /// Manually redeems `grant_id` on `account`.
    ///
    /// Refuses with [`RedeemOutcomeKind::Held`] while a recent fleet hold is
    /// active unless `force` is true.
    ///
    /// # Errors
    ///
    /// [`Error::Domain`] (`UnknownAccount`) when `account` is not in the pool.
    pub async fn redeem_reset(
        &self,
        account: AccountId,
        grant_id: &str,
        force: bool,
    ) -> Result<ManualRedeemOutcome, Error> {
        let info = self.account_reset_info(account)?;
        if let Some(blocked) = info.blocked {
            return Ok(decline_outcome(
                account,
                &info,
                RedeemOutcomeKind::Declined,
                blocked,
            ));
        }
        if !force
            && self
                .provider_hold_until(info.provider, self.now())
                .is_some()
        {
            return Ok(decline_outcome(
                account,
                &info,
                RedeemOutcomeKind::Held,
                "a reset was spent, or may have been, recently; read again, and pass force to spend another",
            ));
        }
        let Some(_guard) = self.acquire_manual_guard(info.provider) else {
            return Ok(decline_outcome(
                account,
                &info,
                RedeemOutcomeKind::Declined,
                "another reset operation is already in progress",
            ));
        };
        let access = match self
            .ensure_token_for_probe(account, info.provider, None)
            .await
        {
            Ok(token) => token,
            Err(detail) => {
                let msg = detail
                    .map(|t| format!("token refresh failed ({t})"))
                    .unwrap_or_else(|| "token refresh failed".to_owned());
                return Ok(decline_outcome(
                    account,
                    &info,
                    RedeemOutcomeKind::Declined,
                    &msg,
                ));
            }
        };
        let details = match self
            .read_or_fallback_for_claim(account, &info, grant_id, &access)
            .await
        {
            Ok(details) => details,
            Err(reason) => {
                return Ok(decline_outcome(
                    account,
                    &info,
                    RedeemOutcomeKind::Declined,
                    &reason,
                ));
            }
        };
        if let Err(reason) = validate_manual_grant(self, account, &details, grant_id) {
            return Ok(decline_outcome(
                account,
                &info,
                RedeemOutcomeKind::Declined,
                &reason,
            ));
        }
        let claim = self
            .dispatch_manual_claim(account, &info, grant_id, &access)
            .await;
        Ok(finish_manual_outcome(account, &info, claim))
    }

    fn acquire_manual_guard(&self, provider: Provider) -> Option<ManualGuard> {
        let mut resets = self.inner().resets.lock();
        if resets.manual_in_flight {
            return None;
        }
        let auto_busy = match provider {
            Provider::Anthropic => resets.auto_claude_in_flight.is_some(),
            Provider::Codex => resets.auto_codex_in_flight.is_some(),
        };
        if auto_busy {
            return None;
        }
        resets.manual_in_flight = true;
        Some(ManualGuard { core: self.clone() })
    }

    async fn read_or_fallback_for_claim(
        &self,
        account: AccountId,
        info: &AccountInfo,
        grant_id: &str,
        access: &AccessToken,
    ) -> Result<AccountResetDetailsView, String> {
        let fresh = self
            .fetch_fresh_for_account(account, info, access, PROBE_TIMEOUT)
            .await;
        let cached = self.cached_details_for(account);
        if fresh.is_ok() {
            return cached.ok_or_else(|| "could not read reset status".to_owned());
        }
        let err_text = fresh
            .err()
            .map(|t| t.as_str().to_owned())
            .unwrap_or_default();
        if info.provider == Provider::Anthropic
            && let Some(fallback) = cached
            && can_fallback_claude_claim(&fallback, grant_id, self.now())
        {
            tracing::info!(
                %account,
                "fresh reset read failed; claiming on recent cached reading within 15m"
            );
            return Ok(fallback);
        }
        Err(format!("could not read reset status ({err_text})"))
    }

    async fn dispatch_manual_claim(
        &self,
        account: AccountId,
        info: &AccountInfo,
        grant_id: &str,
        access: &AccessToken,
    ) -> ClaimOutcome {
        let now = self.now();
        match info.provider {
            Provider::Anthropic => {
                let Some(org) = info.org_uuid.as_ref() else {
                    return ClaimOutcome::declined("missing Claude organization id");
                };
                let deadline = now + Duration::from_millis(CLAUDE_REDEEM_BUDGET_MS.cast_unsigned());
                self.execute_claude_claim(account, grant_id, access, org, true, deadline)
                    .await
            }
            Provider::Codex => {
                let Some(codex_id) = info.codex_account_id.as_deref() else {
                    return ClaimOutcome::declined("missing Codex account id");
                };
                let deadline = now + Duration::from_millis(CODEX_REDEEM_BUDGET_MS.cast_unsigned());
                self.execute_codex_consume(
                    account,
                    Some(grant_id),
                    access,
                    codex_id,
                    true,
                    "manual redeem",
                    deadline,
                )
                .await
            }
        }
    }

    fn account_reset_info(&self, account: AccountId) -> Result<AccountInfo, Error> {
        self.with(|state, _, _| {
            let found = state
                .pool
                .account(account)
                .ok_or(tug_domain::Error::UnknownAccount(account))?;
            let login = state.logins.get(&account);
            let long_lived = state.is_long_lived(account);
            let (org_uuid, codex_account_id) = login_ids(state, account).unwrap_or((None, None));
            Ok(AccountInfo {
                name: found.name().clone(),
                provider: found.provider(),
                blocked: account_block(found, login, long_lived),
                long_lived,
                org_uuid,
                codex_account_id,
            })
        })
    }

    fn read_floor_until(&self, account: AccountId, now: Time) -> Option<Time> {
        let resets = self.inner().resets.lock();
        readable_at(resets.readings.get(&account), now)
    }

    fn provider_hold_until(&self, provider: Provider, now: Time) -> Option<Time> {
        match provider {
            Provider::Anthropic => self.claude_hold_until(now),
            Provider::Codex => self.codex_hold_until(now),
        }
    }

    fn cached_details_for(&self, account: AccountId) -> Option<AccountResetDetailsView> {
        let (reading, claude_mem, claude_started, codex_hold, codex_started) = {
            let resets = self.inner().resets.lock();
            (
                resets.readings.get(&account).cloned()?,
                resets.claude_fleet_hold,
                resets.claude_fleet_hold_started_at,
                resets.codex_fleet_hold,
                resets.codex_fleet_hold_started_at,
            )
        };
        self.with(|state, _, now| {
            let found = state.pool.account(account)?;
            let login = state.logins.get(&account);
            let long_lived = state.is_long_lived(account);
            let (hold_until, hold_started) = match found.provider() {
                Provider::Anthropic => (
                    tug_domain::claude_fleet_hold_until(&state.pool, claude_mem, now),
                    claude_started,
                ),
                Provider::Codex => (codex_hold.filter(|&t| t > now), codex_started),
            };
            Some(build_details(
                found,
                login,
                long_lived,
                &reading,
                hold_until,
                hold_started,
                now,
            ))
        })
    }
}

fn can_fallback_claude_claim(
    fallback: &AccountResetDetailsView,
    grant_id: &str,
    now: Time,
) -> bool {
    let Some(seen) = fallback.seen_at else {
        return false;
    };
    let age = now.as_millis() - seen.as_millis();
    if !(0..=RESET_CLAIM_TTL_MS).contains(&age) {
        return false;
    }
    fallback
        .grants
        .iter()
        .any(|g| g.id == grant_id && g.resets_left > 0 && g.blocked.is_none())
}

fn validate_manual_grant(
    core: &Core,
    account: AccountId,
    details: &AccountResetDetailsView,
    grant_id: &str,
) -> Result<(), String> {
    let Some(grant) = details.grants.iter().find(|g| g.id == grant_id) else {
        return Err("chosen reset is no longer listed".to_owned());
    };
    if let Some(block) = &grant.blocked {
        return Err(block.as_str().to_owned());
    }
    let live_block = core.with(|state, _, _| match state.pool.account(account) {
        Some(found) => account_block(
            found,
            state.logins.get(&account),
            state.is_long_lived(account),
        ),
        None => Some("account is no longer listed"),
    });
    if let Some(block) = live_block {
        return Err(block.to_owned());
    }
    Ok(())
}

fn decline_outcome(
    account: AccountId,
    info: &AccountInfo,
    status: RedeemOutcomeKind,
    reason: &str,
) -> ManualRedeemOutcome {
    ManualRedeemOutcome {
        account,
        name: info.name.clone(),
        provider: info.provider,
        status,
        redeemed: false,
        uncertain: false,
        message: safe_text(reason),
        result: None,
        resets_left: None,
        cleared: Vec::new(),
        windows_reset: None,
    }
}

fn finish_manual_outcome(
    account: AccountId,
    info: &AccountInfo,
    claim: ClaimOutcome,
) -> ManualRedeemOutcome {
    let redeemed = claim.status == RedeemOutcomeKind::Redeemed;
    let uncertain = claim.status == RedeemOutcomeKind::Uncertain;
    let provider_label = match info.provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
    };
    let msg = if redeemed {
        let verdict = claim.result.as_ref().map_or("reset", Text::as_str);
        format!("manually redeemed a {provider_label} reset ({verdict})")
    } else {
        claim.reason
    };
    ManualRedeemOutcome {
        account,
        name: info.name.clone(),
        provider: info.provider,
        status: claim.status,
        redeemed,
        uncertain,
        message: safe_text(&msg),
        result: claim.result,
        resets_left: claim.resets_left,
        cleared: claim.cleared,
        windows_reset: claim.windows_reset,
    }
}
