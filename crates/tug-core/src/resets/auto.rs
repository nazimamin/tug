//! Automatic dry-pool banked reset (Claude) and reset-credit (Codex)
//! redemption when no account in the pool can serve a request.

use std::collections::HashSet;
use std::time::Duration;

use tokio::sync::watch;
use tug_domain::{
    AccountId, Bucket, CLAUDE_DECLINED_COOLDOWN_MS, CLAUDE_NOTHING_COOLDOWN_MS,
    CLAUDE_REDEEM_BUDGET_MS, CODEX_DETAIL_TTL_MS, CODEX_REDEEM_BUDGET_MS, CODEX_RETRY_COOLDOWN_MS,
    ClaudeResetStatus, CodexResetCredit, Family, Model, ProbedQuota, Provider, Time,
    choose_auto_claude_grant, claude_blocked_until, codex_armed_members, codex_by_exhaustion,
    codex_daily_cap_verdict, codex_redeem_preconditions, codex_redeemable_credit,
    codex_share_cap_verdict, codex_should_redeem_reset, weekly_parked_limits, why_not,
};
use tug_providers::AccessToken;

use super::{AutoRedeemOutcome, RedeemOutcomeKind, login_ids, remaining_timeout};
use crate::core::Core;

struct AutoInFlightGuard {
    core: Core,
    provider: Provider,
    tx: watch::Sender<Option<AutoRedeemOutcome>>,
    result: Option<AutoRedeemOutcome>,
}

impl Drop for AutoInFlightGuard {
    fn drop(&mut self) {
        let outcome = self.result.take().unwrap_or_else(AutoRedeemOutcome::none);
        {
            let mut resets = self.core.inner().resets.lock();
            match self.provider {
                Provider::Anthropic => resets.auto_claude_in_flight = None,
                Provider::Codex => resets.auto_codex_in_flight = None,
            }
        }
        let _ = self.tx.send(Some(outcome));
    }
}

impl Core {
    /// Attempts automatic dry-pool reset redemption once across `candidates`.
    pub(crate) async fn maybe_redeem_for_pool(
        &self,
        provider: Provider,
        model: Option<&Model>,
        candidates: Vec<AccountId>,
    ) -> AutoRedeemOutcome {
        if candidates.is_empty() {
            return AutoRedeemOutcome::none();
        }
        let enabled = self.with(|state, _, _| state.pool.settings().auto_redeem_resets());
        if !enabled {
            return AutoRedeemOutcome::none();
        }
        match provider {
            Provider::Anthropic => self.auto_redeem_claude(model, candidates).await,
            Provider::Codex => self.auto_redeem_codex(candidates).await,
        }
    }

    async fn auto_redeem_claude(
        &self,
        model: Option<&Model>,
        candidates: Vec<AccountId>,
    ) -> AutoRedeemOutcome {
        let model_key = self.claude_model_key(model);
        loop {
            let join_or_guard = self.join_or_start_claude_auto(&model_key);
            match join_or_guard {
                AutoSlot::BusyManual => return AutoRedeemOutcome::none(),
                AutoSlot::Join(same_key, mut rx) => {
                    let _ = rx.wait_for(Option::is_some).await;
                    let earlier = rx.borrow().clone().unwrap_or_else(AutoRedeemOutcome::none);
                    let offered = earlier.account.is_some_and(|a| candidates.contains(&a));
                    if same_key {
                        if earlier.account.is_none() || offered {
                            return earlier;
                        }
                    } else if earlier.redeemed && offered {
                        return earlier;
                    }
                    continue;
                }
                AutoSlot::Leader(mut guard) => {
                    let outcome = self
                        .run_claude_auto_attempt(model, &model_key, &candidates)
                        .await;
                    guard.result = Some(outcome.clone());
                    return outcome;
                }
            }
        }
    }

    fn claude_model_key(&self, model: Option<&Model>) -> String {
        let Some(model) = model else {
            return "unified7d".to_owned();
        };
        let bucket = match model.family().weekly_bucket() {
            Bucket::FiveHour => "unified5h",
            Bucket::Weekly => "unified7d",
            Bucket::Sonnet => "unified7dSonnet",
            Bucket::Fable => "unified7dFable",
            Bucket::Tokens | Bucket::Requests => "unified7d",
        };
        let fam = match model.family() {
            Family::Opus => "opus",
            Family::Sonnet => "sonnet",
            Family::Fable => "fable",
            Family::Haiku => "haiku",
            Family::Other => "other",
        };
        let has_scoped = self.with(|state, _, _| {
            bucket == "unified7d"
                && state.pool.accounts().iter().any(|a| {
                    a.quota()
                        .scoped_weekly()
                        .iter()
                        .any(|s| s.family().as_str() == fam)
                })
        });
        if has_scoped {
            format!("{bucket}:{fam}")
        } else {
            bucket.to_owned()
        }
    }

    fn join_or_start_claude_auto(&self, model_key: &str) -> AutoSlot {
        let mut resets = self.inner().resets.lock();
        if resets.manual_in_flight {
            return AutoSlot::BusyManual;
        }
        if let Some((in_flight_key, rx)) = &resets.auto_claude_in_flight {
            return AutoSlot::Join(in_flight_key == model_key, rx.clone());
        }
        let (tx, rx) = watch::channel(None);
        resets.auto_claude_in_flight = Some((model_key.to_owned(), rx));
        AutoSlot::Leader(AutoInFlightGuard {
            core: self.clone(),
            provider: Provider::Anthropic,
            tx,
            result: None,
        })
    }

    async fn run_claude_auto_attempt(
        &self,
        model: Option<&Model>,
        model_key: &str,
        candidates: &[AccountId],
    ) -> AutoRedeemOutcome {
        let now = self.now();
        if self.claude_hold_until(now).is_some() {
            return AutoRedeemOutcome::none();
        }
        if let Some(serving) = self.first_available_candidate(candidates, model, now) {
            return AutoRedeemOutcome {
                redeemed: false,
                available: true,
                uncertain: false,
                account: Some(serving),
            };
        }
        let deadline = now + Duration::from_millis(CLAUDE_REDEEM_BUDGET_MS.cast_unsigned());
        let ordered = self.rank_claude_candidates(candidates, model, model_key, now);
        for account in ordered {
            if self.now() >= deadline {
                break;
            }
            let outcome = self.try_claude_candidate(account, model, deadline).await;
            if outcome.redeemed || outcome.available || outcome.uncertain {
                return outcome;
            }
            if self.claude_hold_until(self.now()).is_some() {
                break;
            }
        }
        AutoRedeemOutcome::none()
    }

    fn first_available_candidate(
        &self,
        candidates: &[AccountId],
        model: Option<&Model>,
        now: Time,
    ) -> Option<AccountId> {
        self.with(|state, _, _| {
            candidates.iter().copied().find(|&id| {
                state
                    .pool
                    .account(id)
                    .is_some_and(|a| why_not(&state.pool, a, model, None, now).is_none())
            })
        })
    }

    fn rank_claude_candidates(
        &self,
        candidates: &[AccountId],
        model: Option<&Model>,
        model_key: &str,
        now: Time,
    ) -> Vec<AccountId> {
        let cooled: HashSet<AccountId> = {
            let resets = self.inner().resets.lock();
            candidates
                .iter()
                .copied()
                .filter(|id| {
                    resets.claude_accounts.get(id).is_some_and(|st| {
                        st.cooldown_until.is_some_and(|u| u > now)
                            || st.declined.get(model_key).is_some_and(|&u| u > now)
                    })
                })
                .collect()
        };
        self.with(|state, _, _| {
            let mut scored: Vec<(AccountId, i64)> = candidates
                .iter()
                .copied()
                .filter(|id| !cooled.contains(id))
                .filter_map(|id| {
                    let acct = state.pool.account(id)?;
                    if acct.provider() != Provider::Anthropic
                        || acct.disabled()
                        || acct.cordoned_at().is_some()
                        || !acct.auto_redeem_reset()
                        || state.is_long_lived(id)
                        || acct
                            .quota()
                            .reset_credits()
                            .is_some_and(|c| c.available == 0)
                    {
                        return None;
                    }
                    let (org, _) = login_ids(state, id)?;
                    org?;
                    let until = claude_blocked_until(&state.pool, acct, model, now);
                    Some((id, until))
                })
                .collect();
            scored.sort_by_key(|a| std::cmp::Reverse(a.1));
            scored.into_iter().map(|(id, _)| id).collect()
        })
    }

    async fn try_claude_candidate(
        &self,
        account: AccountId,
        model: Option<&Model>,
        deadline: Time,
    ) -> AutoRedeemOutcome {
        let now = self.now();
        let Some(access) = self
            .fresh_token_within(account, Provider::Anthropic, deadline)
            .await
        else {
            return AutoRedeemOutcome::none();
        };
        let left = remaining_timeout(deadline, self.now());
        let Ok((status, usage)) = self.fetch_claude_status(account, &access, left).await else {
            self.set_claude_cooldown(account, now, CLAUDE_DECLINED_COOLDOWN_MS, None);
            return AutoRedeemOutcome::none();
        };
        self.apply_probed_usage(account, ProbedQuota::Anthropic(*usage));
        let key = self.claude_model_key(model);
        let can_serve = self.with(|state, _, t| {
            state
                .pool
                .account(account)
                .is_some_and(|a| why_not(&state.pool, a, model, None, t).is_none())
        });
        if can_serve {
            return AutoRedeemOutcome {
                redeemed: false,
                available: true,
                uncertain: false,
                account: Some(account),
            };
        }
        let Some(grant_id) = self.select_claude_auto_grant(account, model, &key, status, now)
        else {
            return AutoRedeemOutcome::none();
        };
        let org = self.with(|state, _, _| {
            let _ = state.pool.account(account)?;
            login_ids(state, account).and_then(|(org, _)| org)
        });
        let Some(org) = org else {
            return AutoRedeemOutcome::none();
        };
        let claim = self
            .execute_claude_claim(account, &grant_id, &access, &org, false, deadline)
            .await;
        AutoRedeemOutcome {
            redeemed: claim.status == RedeemOutcomeKind::Redeemed,
            available: false,
            uncertain: claim.status == RedeemOutcomeKind::Uncertain,
            account: Some(account),
        }
    }

    fn select_claude_auto_grant(
        &self,
        account: AccountId,
        model: Option<&Model>,
        model_key: &str,
        status: Option<ClaudeResetStatus>,
        now: Time,
    ) -> Option<String> {
        let Some(status) = status.filter(|s| s.eligible) else {
            self.set_claude_cooldown(account, now, CLAUDE_NOTHING_COOLDOWN_MS, None);
            return None;
        };
        if !status.grants.iter().any(|g| g.is_usable(now)) {
            self.set_claude_cooldown(account, now, CLAUDE_NOTHING_COOLDOWN_MS, None);
            return None;
        }
        let parked = self.with(|state, _, t| {
            state
                .pool
                .account(account)
                .and_then(|a| weekly_parked_limits(&state.pool, a, model, t))
        });
        if parked.as_ref().is_some_and(|p| p.unknown.is_some()) {
            self.set_claude_cooldown(account, now, CLAUDE_DECLINED_COOLDOWN_MS, Some(model_key));
            return None;
        }
        let wall = build_claude_wall(status, parked, now)?;
        let Some(grant) = choose_auto_claude_grant(&wall, now) else {
            self.set_claude_cooldown(account, now, CLAUDE_DECLINED_COOLDOWN_MS, Some(model_key));
            return None;
        };
        if let Some(until) = wall.cooldown_until.filter(|&u| u > now) {
            self.inner()
                .resets
                .lock()
                .claude_accounts
                .entry(account)
                .or_default()
                .cooldown_until = Some(until);
            return None;
        }
        Some(grant.id.clone())
    }

    fn set_claude_cooldown(&self, account: AccountId, now: Time, ms: i64, model_key: Option<&str>) {
        let until = now + Duration::from_millis(ms.cast_unsigned());
        let mut resets = self.inner().resets.lock();
        let st = resets.claude_accounts.entry(account).or_default();
        match model_key {
            Some(key) => {
                st.declined.insert(key.to_owned(), until);
            }
            None => st.cooldown_until = Some(until),
        }
    }

    async fn auto_redeem_codex(&self, candidates: Vec<AccountId>) -> AutoRedeemOutcome {
        let slot = {
            let mut resets = self.inner().resets.lock();
            if resets.manual_in_flight {
                return AutoRedeemOutcome::none();
            }
            if let Some(rx) = &resets.auto_codex_in_flight {
                AutoSlot::Join(true, rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                resets.auto_codex_in_flight = Some(rx);
                AutoSlot::Leader(AutoInFlightGuard {
                    core: self.clone(),
                    provider: Provider::Codex,
                    tx,
                    result: None,
                })
            }
        };
        match slot {
            AutoSlot::BusyManual => AutoRedeemOutcome::none(),
            AutoSlot::Join(_, mut rx) => {
                let _ = rx.wait_for(Option::is_some).await;
                rx.borrow().clone().unwrap_or_else(AutoRedeemOutcome::none)
            }
            AutoSlot::Leader(mut guard) => {
                let outcome = self.run_codex_auto_attempt(&candidates).await;
                guard.result = Some(outcome.clone());
                outcome
            }
        }
    }

    async fn run_codex_auto_attempt(&self, candidates: &[AccountId]) -> AutoRedeemOutcome {
        let now = self.now();
        if self.codex_hold_until(now).is_some() {
            return AutoRedeemOutcome::none();
        }
        let deadline = now + Duration::from_millis(CODEX_REDEEM_BUDGET_MS.cast_unsigned());
        let (policy, askable) = self.codex_askable_candidates(candidates, now);
        if askable.is_empty() {
            return AutoRedeemOutcome::none();
        }
        let daily_ok = {
            let resets = self.inner().resets.lock();
            codex_daily_cap_verdict(&resets.codex_ledger, policy.max_per_day, now).ok
        };
        if !daily_ok {
            return AutoRedeemOutcome::none();
        }
        let holders = self
            .load_codex_holders(&askable, policy.max_share, now, deadline)
            .await;
        let ordered = self.order_codex_holders(holders, policy.max_share);
        for (account, credits) in ordered {
            if self.now() >= deadline || self.codex_hold_until(self.now()).is_some() {
                break;
            }
            let outcome = self
                .try_codex_holder(account, &credits, policy, now, deadline)
                .await;
            if outcome.redeemed || outcome.uncertain {
                return outcome;
            }
        }
        AutoRedeemOutcome::none()
    }

    fn codex_askable_candidates(
        &self,
        candidates: &[AccountId],
        now: Time,
    ) -> (tug_domain::CodexRedeemPolicy, Vec<AccountId>) {
        let cooled: HashSet<AccountId> = {
            let resets = self.inner().resets.lock();
            candidates
                .iter()
                .copied()
                .filter(|id| {
                    resets
                        .codex_accounts
                        .get(id)
                        .is_some_and(|st| st.cooldown_until.is_some_and(|u| u > now))
                })
                .collect()
        };
        self.with(|state, _, _| {
            let auto_on = state.pool.settings().auto_redeem_resets();
            let policy = state.pool.settings().codex_redeem_policy();
            let askable = candidates
                .iter()
                .copied()
                .filter(|id| !cooled.contains(id))
                .filter(|id| {
                    let Some(acct) = state.pool.account(*id) else {
                        return false;
                    };
                    if acct
                        .quota()
                        .reset_credits()
                        .is_some_and(|c| c.available == 0)
                    {
                        return false;
                    }
                    codex_redeem_preconditions(acct, auto_on, policy.min_days_to_reset, now).is_ok()
                })
                .collect();
            (policy, askable)
        })
    }

    async fn load_codex_holders(
        &self,
        askable: &[AccountId],
        max_share: f64,
        now: Time,
        deadline: Time,
    ) -> Vec<(AccountId, Vec<CodexResetCredit>)> {
        let mut holders = Vec::new();
        for &account in askable {
            if !self.codex_share_cap_allows(account, max_share, now) {
                continue;
            }
            if let Some(credits) = self
                .codex_credits_cached_or_fetch(account, now, deadline)
                .await
            {
                holders.push((account, credits));
            }
        }
        holders
    }

    fn codex_share_cap_allows(&self, account: AccountId, max_share: f64, now: Time) -> bool {
        if max_share >= 1.0 {
            return true;
        }
        let ledger = self.inner().resets.lock().codex_ledger.clone();
        self.with(|state, _, _| {
            let Some(acct) = state.pool.account(account) else {
                return false;
            };
            let members = codex_armed_members(&state.pool);
            codex_share_cap_verdict(acct, &members, &ledger, max_share, now).ok
        })
    }

    async fn codex_credits_cached_or_fetch(
        &self,
        account: AccountId,
        now: Time,
        deadline: Time,
    ) -> Option<Vec<CodexResetCredit>> {
        {
            let resets = self.inner().resets.lock();
            if let Some((credits, fetched_at)) = resets
                .codex_accounts
                .get(&account)
                .and_then(|st| st.credits.as_ref())
                && now.as_millis() - fetched_at.as_millis() < CODEX_DETAIL_TTL_MS
            {
                return Some(credits.clone());
            }
        }
        let access = self
            .fresh_token_within(account, Provider::Codex, deadline)
            .await?;
        let left_ms = deadline.as_millis() - self.now().as_millis();
        if left_ms <= 0 {
            return None;
        }
        let codex_id =
            self.with(|state, _, _| login_ids(state, account).and_then(|(_, cid)| cid))?;
        let timeout = Duration::from_millis(left_ms.cast_unsigned());
        match self
            .fetch_codex_details(account, &access, &codex_id, timeout)
            .await
        {
            Ok(details) => {
                let mut resets = self.inner().resets.lock();
                resets.codex_accounts.entry(account).or_default().credits =
                    Some((details.credits.clone(), now));
                Some(details.credits)
            }
            Err(_) => {
                let until = now + Duration::from_millis(CODEX_RETRY_COOLDOWN_MS.cast_unsigned());
                self.inner()
                    .resets
                    .lock()
                    .codex_accounts
                    .entry(account)
                    .or_default()
                    .cooldown_until = Some(until);
                None
            }
        }
    }

    fn order_codex_holders(
        &self,
        holders: Vec<(AccountId, Vec<CodexResetCredit>)>,
        max_share: f64,
    ) -> Vec<(AccountId, Vec<CodexResetCredit>)> {
        let mut with_best: Vec<(AccountId, Vec<CodexResetCredit>, i64)> = holders
            .into_iter()
            .filter_map(|(id, credits)| {
                let best = codex_redeemable_credit(&credits)?;
                let exp = best.expires_at.map_or(i64::MAX, Time::as_millis);
                Some((id, credits, exp))
            })
            .collect();
        with_best.sort_by_key(|(_, _, exp)| *exp);
        if max_share < 1.0 {
            self.with(|state, _, _| {
                with_best.sort_by(|a, b| {
                    let pos_a = state.pool.accounts().iter().position(|x| x.id() == a.0);
                    let pos_b = state.pool.accounts().iter().position(|x| x.id() == b.0);
                    match (pos_a, pos_b) {
                        (Some(ia), Some(ib)) => codex_by_exhaustion(
                            &state.pool.accounts()[ia],
                            ia,
                            &state.pool.accounts()[ib],
                            ib,
                        ),
                        _ => std::cmp::Ordering::Equal,
                    }
                });
            });
        }
        with_best.into_iter().map(|(id, c, _)| (id, c)).collect()
    }

    async fn try_codex_holder(
        &self,
        account: AccountId,
        credits: &[CodexResetCredit],
        policy: tug_domain::CodexRedeemPolicy,
        now: Time,
        deadline: Time,
    ) -> AutoRedeemOutcome {
        if !self.codex_share_cap_allows(account, policy.max_share, now) {
            return AutoRedeemOutcome::none();
        }
        let decision = self.with(|state, _, t| {
            let auto_on = state.pool.settings().auto_redeem_resets();
            let acct = state.pool.account(account)?;
            if matches!(acct.health(), tug_domain::Health::Error(_)) {
                return None;
            }
            let other_available = state.pool.accounts().iter().any(|other| {
                other.id() != account
                    && other.provider() == Provider::Codex
                    && why_not(&state.pool, other, None, None, t).is_none()
            });
            let verdict = codex_should_redeem_reset(
                acct,
                auto_on,
                policy.min_days_to_reset,
                other_available,
                credits,
                t,
            );
            let codex_id = login_ids(state, account).and_then(|(_, cid)| cid)?;
            Some((verdict, codex_id))
        });
        let Some((verdict, codex_id)) = decision.filter(|(v, _)| v.redeem) else {
            return AutoRedeemOutcome::none();
        };
        let Some(access) = self
            .fresh_token_within(account, Provider::Codex, deadline)
            .await
        else {
            let until = now + Duration::from_millis(CODEX_RETRY_COOLDOWN_MS.cast_unsigned());
            self.inner()
                .resets
                .lock()
                .codex_accounts
                .entry(account)
                .or_default()
                .cooldown_until = Some(until);
            return AutoRedeemOutcome::none();
        };
        if self.now() >= deadline {
            return AutoRedeemOutcome::none();
        }
        let claim = self
            .execute_codex_consume(
                account,
                verdict.credit_id.as_deref(),
                &access,
                &codex_id,
                false,
                &verdict.reason,
                deadline,
            )
            .await;
        AutoRedeemOutcome {
            redeemed: claim.status == RedeemOutcomeKind::Redeemed,
            available: false,
            uncertain: claim.status == RedeemOutcomeKind::Uncertain,
            account: Some(account),
        }
    }

    async fn fresh_token_within(
        &self,
        account: AccountId,
        provider: Provider,
        deadline: Time,
    ) -> Option<AccessToken> {
        let left_ms = deadline.as_millis() - self.now().as_millis();
        if left_ms <= 0 {
            return None;
        }
        let limit = Duration::from_millis(left_ms.cast_unsigned());
        tokio::time::timeout(limit, self.ensure_token_for_probe(account, provider, None))
            .await
            .ok()?
            .ok()
    }
}

enum AutoSlot {
    BusyManual,
    Join(bool, watch::Receiver<Option<AutoRedeemOutcome>>),
    Leader(AutoInFlightGuard),
}

fn build_claude_wall(
    mut status: ClaudeResetStatus,
    parked: Option<tug_domain::ParkedLimits>,
    now: Time,
) -> Option<ClaudeResetStatus> {
    let at_limit = status.at_limit && !status.exhausted.is_empty();
    let has_weekly_wall = at_limit && status.exhausted.iter().any(|l| l.starts_with("seven_day"));
    if !has_weekly_wall {
        let parked = parked?;
        if !at_limit {
            status.grants.retain(|g| g.use_requires_limit != Some(true));
        }
        if !status.grants.iter().any(|g| g.is_usable(now)) {
            return None;
        }
        merge_limits(&mut status.exhausted, parked.limits);
    } else if let Some(parked) = parked {
        merge_limits(&mut status.exhausted, parked.limits);
    }
    Some(status)
}

fn merge_limits(target: &mut Vec<String>, extra: Vec<String>) {
    for limit in extra {
        if !target.iter().any(|existing| existing == &limit) {
            target.push(limit);
        }
    }
}
