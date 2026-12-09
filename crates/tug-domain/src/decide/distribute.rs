//! Session distribution (`even`, `load`, `adaptive`), untagged round-robin,
//! and expiry-routing reclaim destination selection.

use crate::account::Account;
use crate::adaptive::{
    AdaptivePurpose, AdaptiveScoring, DistributionMode, ScoreInput, adaptive_window,
    score_candidate,
};
use crate::band::{
    Pressure, below_band_floor, five_hour_factor, five_hour_soft_held, placement_pressure,
    pressure_variant, ranked_pressures, ranking_reset_for, top_pressure_band,
};
use crate::decide::rank::Scope;
use crate::id::AccountId;
use crate::model::Model;
use crate::quota::{threshold, weekly_bucket_for};
use crate::time::Time;

impl<'a> Scope<'a> {
    /// Available primary accounts for `(model, advisor)` outside
    /// `extra_excluded`, narrowed to the top pressure band when
    /// `expiry_routing.enabled`.
    pub(crate) fn banded_candidates(
        &self,
        extra_excluded: &[AccountId],
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Vec<&'a Account> {
        let eligible: Vec<&'a Account> = self
            .accounts()
            .filter(|a| !extra_excluded.contains(&a.id) && self.avail_primary(a, model, advisor))
            .collect();
        top_pressure_band(
            self.pool,
            eligible,
            model,
            self.constraints.bucket_override,
            self.now,
        )
    }

    /// Round-robin within the top priority tier of the banded candidates for
    /// requests carrying no conversation key.
    pub(crate) fn select_untagged(
        &self,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        let banded = self.banded_candidates(&[], model, advisor);
        let top = banded.iter().map(|a| a.priority).min()?;
        let tier: Vec<&'a Account> = banded.into_iter().filter(|a| a.priority == top).collect();
        let len = u64::try_from(tier.len()).ok().filter(|&n| n > 0)?;
        let idx = usize::try_from(self.pool.untagged_cursor % len).unwrap_or(0);
        tier.get(idx).copied()
    }

    /// Where a new conversation (or a decided move) is placed under the active
    /// distribution mode.
    pub(crate) fn pick_least_loaded(
        &self,
        extra_excluded: &[AccountId],
        model: Option<&Model>,
        advisor: Option<&Model>,
        purpose: AdaptivePurpose,
    ) -> Option<&'a Account> {
        match self.pool.settings.distribute() {
            DistributionMode::Load => {
                self.pick_least_loaded_even(extra_excluded, model, advisor, true)
            }
            DistributionMode::Adaptive => {
                let held = self.with_five_hour_soft(extra_excluded, model, advisor, purpose);
                self.pick_adaptive(&held, model, advisor, purpose)
                    .or_else(|| self.pick_least_loaded_even(&held, model, advisor, false))
            }
            DistributionMode::Even | DistributionMode::Off => {
                self.pick_least_loaded_even(extra_excluded, model, advisor, false)
            }
        }
    }

    /// Widens `extra_excluded` by accounts held off by `five_hour_soft_margin`
    /// when `purpose == Placement`.
    fn with_five_hour_soft(
        &self,
        extra_excluded: &[AccountId],
        model: Option<&Model>,
        advisor: Option<&Model>,
        purpose: AdaptivePurpose,
    ) -> Vec<AccountId> {
        let mut out = extra_excluded.to_vec();
        if purpose != AdaptivePurpose::Placement {
            return out;
        }
        let available: Vec<&'a Account> = self
            .accounts()
            .filter(|a| !extra_excluded.contains(&a.id) && self.avail_primary(a, model, advisor))
            .collect();
        out.extend(five_hour_soft_held(self.pool, &available, self.now));
        out
    }

    /// Adaptive scoring within the top priority tier of the pressure band.
    fn pick_adaptive(
        &self,
        extra_excluded: &[AccountId],
        model: Option<&Model>,
        advisor: Option<&Model>,
        purpose: AdaptivePurpose,
    ) -> Option<&'a Account> {
        let eligible = self.banded_candidates(extra_excluded, model, advisor);
        let top = eligible.iter().map(|a| a.priority).min()?;
        let ranked: Vec<&'a Account> = eligible.into_iter().filter(|a| a.priority == top).collect();
        if ranked.len() == 1 {
            return Some(ranked[0]);
        }
        let tier = self.above_floor_or_all(ranked, model);
        if tier.len() == 1 {
            return Some(tier[0]);
        }
        self.score_adaptive_tier(&tier, model, purpose)
    }

    fn above_floor_or_all(
        &self,
        ranked: Vec<&'a Account>,
        model: Option<&Model>,
    ) -> Vec<&'a Account> {
        let spent = below_band_floor(
            self.pool,
            &ranked,
            model,
            self.constraints.bucket_override,
            self.now,
        );
        let above: Vec<&'a Account> = ranked
            .iter()
            .copied()
            .zip(spent)
            .filter_map(|(a, below)| (!below).then_some(a))
            .collect();
        if above.is_empty() { ranked } else { above }
    }

    fn score_adaptive_tier(
        &self,
        tier: &[&'a Account],
        model: Option<&Model>,
        purpose: AdaptivePurpose,
    ) -> Option<&'a Account> {
        let mut cfg = *self.pool.settings.adaptive();
        let by_pressure =
            cfg.scoring == AdaptiveScoring::Pressure && purpose != AdaptivePurpose::Decision;
        cfg.scoring = if by_pressure {
            AdaptiveScoring::Pressure
        } else {
            AdaptiveScoring::Burndown
        };
        let bucket_override = self.constraints.bucket_override;
        let bucket = weekly_bucket_for(model, bucket_override);
        let use_weights = tier.iter().all(|a| a.plan_weight().is_some_and(|w| w > 0));

        let mut inputs = Vec::with_capacity(tier.len());
        let mut max_remaining = 0.0_f64;
        for &account in tier {
            let (win_key, utilization, _reset) = adaptive_window(account, model, bucket_override);
            let thresh = threshold(self.pool.settings.thresholds(), account, bucket).value();
            let capacity = if use_weights {
                account.plan_weight().map(f64::from)
            } else {
                None
            };
            let head = (thresh - utilization.unwrap_or(0.0)).max(0.0);
            let rem = capacity.map_or(head, |c| c * head);
            if rem > max_remaining {
                max_remaining = rem;
            }
            let pressure =
                by_pressure.then(|| placement_pressure(account, model, bucket_override, self.now));
            let five_hour_factor = (by_pressure && cfg.pressure_five_hour)
                .then(|| five_hour_factor(self.pool, account, self.now));
            inputs.push((
                account,
                ScoreInput {
                    utilization,
                    threshold: thresh,
                    capacity,
                    max_remaining: 0.0,
                    reserve: self.pool.burn_rates.reserve(account.id, &win_key),
                    load: f64::from(self.pool.adaptive_load(account, self.now)),
                    conc_cap: self.pool.concurrency.cap(account.id),
                    pressure,
                    five_hour_factor,
                },
            ));
        }

        let mut best: Option<(&'a Account, f64, Option<Time>)> = None;
        for (account, mut input) in inputs {
            input.max_remaining = max_remaining;
            let score = score_candidate(&input, &cfg, cfg.scoring).score;
            let reset = ranking_reset_for(self.pool, account, model, bucket_override, self.now);
            let better = match best {
                None => true,
                Some((_, best_score, best_reset)) => {
                    score > best_score || (score == best_score && reset < best_reset)
                }
            };
            if better {
                best = Some((account, score, reset));
            }
        }
        best.and_then(|(account, score, _)| (score > 0.0).then_some(account))
    }

    /// Even or load distribution tiebreak chain.
    fn pick_least_loaded_even(
        &self,
        extra_excluded: &[AccountId],
        model: Option<&Model>,
        advisor: Option<&Model>,
        by_requests: bool,
    ) -> Option<&'a Account> {
        let candidates = self.banded_candidates(extra_excluded, model, advisor);
        if candidates.is_empty() {
            return None;
        }
        let bucket = self.constraints.bucket_override;
        let pressures = ranked_pressures(self.pool, &candidates, model, bucket, self.now);
        let spent = below_band_floor(self.pool, &candidates, model, bucket, self.now);

        let mut best: Option<(&'a Account, EvenKey)> = None;
        for ((&account, pressure), below) in candidates.iter().zip(pressures).zip(spent) {
            let key = EvenKey {
                priority: account.priority,
                below_floor: below,
                requests: if by_requests {
                    self.pool
                        .conversations
                        .recent_requests_for(account.id, self.now)
                } else {
                    0
                },
                sessions: self
                    .pool
                    .conversations
                    .active_count_for(account.id, self.now),
                in_flight: account.pace.waiting,
                pressure,
                reset: ranking_reset_for(self.pool, account, model, bucket, self.now),
            };
            if best.is_none_or(|(_, ref kept)| key.beats(kept)) {
                best = Some((account, key));
            }
        }
        best.map(|(account, _)| account)
    }

    /// Reclaim window destination: moves a conversation pinned outside the top
    /// pressure band onto a same-priority account in the band whose deadline is
    /// within `expiry.reclaim_hours` and sooner than `pinned`'s own deadline.
    pub(crate) fn reclaim_destination(
        &self,
        pinned: &Account,
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Option<&'a Account> {
        let routing = self.pool.settings.expiry();
        if !routing.enabled || !routing.reclaim_hours.is_finite() || routing.reclaim_hours <= 0.0 {
            return None;
        }
        let band = self.banded_candidates(&[], model, advisor);
        if band.iter().any(|a| a.id == pinned.id) {
            return None;
        }
        let movable = self.reclaim_candidates(pinned, &band, model, advisor);
        if movable.is_empty() {
            return None;
        }
        if movable.len() == 1 {
            return Some(movable[0]);
        }
        let others: Vec<AccountId> = self
            .accounts()
            .filter(|a| !movable.iter().any(|m| m.id == a.id))
            .map(|a| a.id)
            .collect();
        let chosen = self.pick_least_loaded(&others, model, advisor, AdaptivePurpose::Placement)?;
        movable.iter().any(|m| m.id == chosen.id).then_some(chosen)
    }

    fn reclaim_candidates(
        &self,
        pinned: &Account,
        band: &[&'a Account],
        model: Option<&Model>,
        advisor: Option<&Model>,
    ) -> Vec<&'a Account> {
        let routing = self.pool.settings.expiry();
        let window_ms = routing.reclaim_hours * 3_600_000.0;
        let bucket = self.constraints.bucket_override;
        let own_deadline = ranking_reset_for(self.pool, pinned, model, bucket, self.now);
        let available: Vec<&'a Account> = self
            .accounts()
            .filter(|a| self.avail_primary(a, model, advisor))
            .collect();
        let soft = five_hour_soft_held(self.pool, &available, self.now);
        band.iter()
            .copied()
            .filter(|a| {
                self.reclaim_eligible(
                    a,
                    pinned,
                    &soft,
                    own_deadline,
                    window_ms,
                    model,
                    routing.reclaim_across_organizations,
                )
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn reclaim_eligible(
        &self,
        candidate: &Account,
        pinned: &Account,
        soft_held: &[AccountId],
        own_deadline: Option<Time>,
        window_ms: f64,
        model: Option<&Model>,
        across_orgs: bool,
    ) -> bool {
        if candidate.priority != pinned.priority || soft_held.contains(&candidate.id) {
            return false;
        }
        let bucket = self.constraints.bucket_override;
        if !matches!(
            pressure_variant(candidate, model, bucket, self.now),
            Pressure::Known(_)
        ) {
            return false;
        }
        let Some(deadline) = ranking_reset_for(self.pool, candidate, model, bucket, self.now)
        else {
            return false;
        };
        let remaining_ms = (deadline.as_millis() - self.now.as_millis()) as f64;
        if remaining_ms <= 0.0 || remaining_ms > window_ms {
            return false;
        }
        if own_deadline.is_some_and(|own| own > self.now && own <= deadline) {
            return false;
        }
        across_orgs || candidate.same_org(pinned) == Some(true)
    }
}

#[derive(Debug, Clone, Copy)]
struct EvenKey {
    priority: i32,
    below_floor: bool,
    requests: u32,
    sessions: u32,
    in_flight: u32,
    pressure: f64,
    reset: Option<Time>,
}

impl EvenKey {
    fn beats(&self, other: &EvenKey) -> bool {
        let lhs = (
            self.priority,
            self.below_floor,
            self.requests,
            self.sessions,
            self.in_flight,
        );
        let rhs = (
            other.priority,
            other.below_floor,
            other.requests,
            other.sessions,
            other.in_flight,
        );
        if lhs != rhs {
            return lhs < rhs;
        }
        self.pressure < other.pressure
            || (self.pressure == other.pressure && self.reset < other.reset)
    }
}
