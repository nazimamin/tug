//! Account quota windows, rate-limit readings, and shared threshold arithmetic.

use crate::account::Account;
use crate::changes::Unblocked;
use crate::error::Error;
use crate::id::Text;
use crate::model::{Bucket, Model, Provider};
use crate::settings::{MAX_CODEX_MODEL_BUCKETS, MAX_CODEX_MODEL_LIMITS, Ratio, Thresholds};
use crate::time::Time;

/// A share of a window that has been used, as the provider stated it. It may
/// pass 1.0. A reading that was never stated is `None` and never zero: zero
/// reads as "empty", the opposite of "unknown".
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct Used(f64);

/// Sound because [`Used::new`] refuses every value that is not finite.
impl Eq for Used {}

impl Used {
    /// The reading `value`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidReading`] when `value` is not finite. Every comparison
    /// with `NaN` is false, so such a reading would never gate an account.
    pub fn new(value: f64) -> Result<Used, Error> {
        if value.is_finite() {
            Ok(Used(value))
        } else {
            Err(Error::InvalidReading)
        }
    }

    /// The share used.
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }

    /// Whether the reading is at or over `threshold`. The comparison is `>=` in
    /// every gate.
    pub(crate) fn at_or_over(self, threshold: Ratio) -> bool {
        self.0 >= threshold.value()
    }

    /// Returns the larger of two utilization readings.
    fn max(self, other: Used) -> Used {
        if other.0 > self.0 { other } else { self }
    }
}

/// A value together with the moment the provider stated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Seen<T> {
    pub(crate) value: T,
    pub(crate) at: Time,
}

impl<T: Copy> Seen<T> {
    /// `value`, stated at `at`.
    #[must_use]
    pub fn new(value: T, at: Time) -> Seen<T> {
        Seen { value, at }
    }

    /// The value.
    #[must_use]
    pub fn value(&self) -> T {
        self.value
    }

    /// When the provider stated it.
    #[must_use]
    pub fn at(&self) -> Time {
        self.at
    }
}

/// One quota window consisting of its latest utilization reading and reset
/// timestamp.
///
/// The reading and reset timestamp are stored independently because provider
/// headers can report one without the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Window {
    pub(crate) reading: Option<Seen<Used>>,
    pub(crate) resets_at: Option<Time>,
}

impl Window {
    /// A window with `reading` that resets at `resets_at`.
    #[must_use]
    pub fn new(reading: Option<Seen<Used>>, resets_at: Option<Time>) -> Window {
        Window { reading, resets_at }
    }

    /// The last reading and when it was stated.
    #[must_use]
    pub fn reading(&self) -> Option<Seen<Used>> {
        self.reading
    }

    /// When the window resets.
    #[must_use]
    pub fn resets_at(&self) -> Option<Time> {
        self.resets_at
    }

    /// The last reading's value.
    pub(crate) fn used(&self) -> Option<Used> {
        self.reading.map(|seen| seen.value)
    }

    /// Updates the window from a reply's [`Stated`] headers at `now`.
    ///
    /// Stores each field independently when present without clearing existing
    /// readings.
    fn take(&mut self, stated: &Stated, now: Time) {
        if let Some(used) = stated.used {
            self.reading = Some(Seen::new(used, now));
        }
        if let Some(reset) = stated.resets_at {
            self.resets_at = Some(reset);
        }
    }
}

/// What one reply's headers reported about a single quota window.
///
/// Each field is `None` when the corresponding header was absent or failed to
/// parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stated {
    /// The share of the window used.
    pub used: Option<Used>,
    /// When the window resets.
    pub resets_at: Option<Time>,
    /// The window's own status: `Some(true)` when it reads `rejected`, and
    /// `Some(false)` for any other value.
    pub rejected: Option<bool>,
}

/// One named Codex model-family weekly bucket reported in Codex quota headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexBucketReading {
    /// Header slug identifying the family (e.g. `"codex_other"`).
    pub slug: Text,
    /// Human display name from the bucket limit-name header, else the slug.
    pub name: Text,
    /// Share of the weekly window used (0.0 to 1.0+, `used-percent / 100`).
    pub used: Used,
    /// When the weekly window resets, if stated.
    pub resets_at: Option<Time>,
}

/// A persisted Codex model-scoped weekly bucket stored on [`Quota`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModelBucket {
    slug: Text,
    name: Text,
    used: Used,
    resets_at: Option<Time>,
    seen_at: Time,
}

impl CodexModelBucket {
    /// Builds a Codex model-scoped weekly bucket reading.
    #[must_use]
    pub fn new(
        slug: Text,
        name: Text,
        used: Used,
        resets_at: Option<Time>,
        seen_at: Time,
    ) -> CodexModelBucket {
        CodexModelBucket {
            slug,
            name,
            used,
            resets_at,
            seen_at,
        }
    }

    /// Header slug key.
    #[must_use]
    pub fn slug(&self) -> &Text {
        &self.slug
    }

    /// Upstream display name.
    #[must_use]
    pub fn name(&self) -> &Text {
        &self.name
    }

    /// Share of the weekly window used.
    #[must_use]
    pub fn used(&self) -> Used {
        self.used
    }

    /// When the window resets.
    #[must_use]
    pub fn resets_at(&self) -> Option<Time> {
        self.resets_at
    }

    /// When this reading was observed.
    #[must_use]
    pub fn seen_at(&self) -> Time {
        self.seen_at
    }
}

/// Which Codex limit metered a model, learned from the active-limit header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexModelLimit {
    model: Text,
    limit: Text,
}

impl CodexModelLimit {
    /// Records that `model` (lowercased) drew on `limit` (lowercased).
    #[must_use]
    pub fn new(model: Text, limit: Text) -> CodexModelLimit {
        CodexModelLimit { model, limit }
    }

    /// Lowercased model ID.
    #[must_use]
    pub fn model(&self) -> &Text {
        &self.model
    }

    /// Lowercased active limit identifier.
    #[must_use]
    pub fn limit(&self) -> &Text {
        &self.limit
    }
}

/// Codex-specific fields parsed from Codex reply headers, boxed inside
/// [`Readings`] so Anthropic replies carry zero extra stack size or allocation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CodexReadings {
    /// Named Codex model-family weekly buckets.
    pub buckets: Vec<CodexBucketReading>,
    /// Codex subscription plan tier, if stated.
    pub plan_type: Option<Text>,
    /// Codex active limit name (lowercased), if stated.
    pub active_limit: Option<Text>,
    /// Whether a named Codex model-family weekly bucket reported `used >= 1.0`.
    pub family_rejected: bool,
}

/// What one reply's headers stated about one standard per-minute API-key
/// rate-limit dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApiDimensionReading {
    /// Positive finite limit from `*-limit`, if stated and valid (`> 0`).
    pub limit: Option<u64>,
    /// Remaining count from `*-remaining`, if stated and valid integer.
    pub remaining: Option<i64>,
    /// Reset timestamp from `*-reset`, if stated and valid RFC 3339.
    pub resets_at: Option<Time>,
}

impl ApiDimensionReading {
    /// True when limit, remaining, and reset are all absent.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.limit.is_none() && self.remaining.is_none() && self.resets_at.is_none()
    }

    fn sanitized(self) -> ApiDimensionReading {
        match self.limit {
            Some(0) => ApiDimensionReading {
                limit: None,
                remaining: None,
                resets_at: self.resets_at,
            },
            _ => self,
        }
    }

    fn used(&self) -> Option<Used> {
        let limit = self.limit.filter(|&l| l > 0)?;
        let remaining = self.remaining?;
        Used::new(1.0 - (remaining as f64 / limit as f64)).ok()
    }

    fn apply(&mut self, incoming: ApiDimensionReading) {
        if let Some(limit) = incoming.limit.filter(|&l| l > 0) {
            self.limit = Some(limit);
        }
        if let Some(rem) = incoming.remaining {
            self.remaining = Some(rem);
        }
        if let Some(reset) = incoming.resets_at {
            self.resets_at = Some(reset);
        }
    }

    fn advance(&mut self, now: Time) -> bool {
        if !self.resets_at.is_some_and(|reset| now >= reset) {
            return false;
        }
        self.resets_at = None;
        self.remaining = self.limit.map(|l| i64::try_from(l).unwrap_or(i64::MAX));
        true
    }
}

/// Standard per-minute API-key rate-limit headers from one reply (extended with
/// split input/output token dimensions), boxed inside [`Readings`] so
/// subscription replies carry zero extra stack size or allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApiReadings {
    /// Combined per-minute token rate-limit readings (`limit`, `remaining`, `reset`).
    pub tokens: ApiDimensionReading,
    /// Per-minute request rate-limit readings (`limit`, `remaining`, `reset`).
    pub requests: ApiDimensionReading,
    /// Per-minute input token rate-limit readings (ITPM: `limit`, `remaining`, `reset`).
    pub input_tokens: ApiDimensionReading,
    /// Per-minute output token rate-limit readings (OTPM: `limit`, `remaining`, `reset`).
    pub output_tokens: ApiDimensionReading,
}

/// Persisted standard per-minute rate-limit state for an API-key account,
/// extended with per-dimension reset timestamps and split input/output token
/// limits (ITPM/OTPM). Observed ceilings persist across bucket resets.
///
/// Boxed inside [`Quota`] so OAuth subscriptions pay no heap allocation and
/// `Quota` stays under its 304-byte size budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApiRateLimit {
    tokens: ApiDimensionReading,
    requests: ApiDimensionReading,
    input_tokens: ApiDimensionReading,
    output_tokens: ApiDimensionReading,
}

impl ApiRateLimit {
    /// Builds a sanitized per-minute rate-limit state, dropping non-positive
    /// `(limit, remaining)` pairs while preserving `resets_at`.
    #[must_use]
    pub fn new(
        tokens_limit: Option<u64>,
        tokens_remaining: Option<i64>,
        requests_limit: Option<u64>,
        requests_remaining: Option<i64>,
        resets_at: Option<Time>,
    ) -> ApiRateLimit {
        ApiRateLimit::from_readings(ApiReadings {
            tokens: ApiDimensionReading {
                limit: tokens_limit,
                remaining: tokens_remaining,
                resets_at,
            },
            requests: ApiDimensionReading {
                limit: requests_limit,
                remaining: requests_remaining,
                resets_at: None,
            },
            ..ApiReadings::default()
        })
    }

    /// Builds a sanitized per-minute rate-limit state from all four dimensions.
    #[must_use]
    pub fn from_readings(readings: ApiReadings) -> ApiRateLimit {
        ApiRateLimit {
            tokens: readings.tokens.sanitized(),
            requests: readings.requests.sanitized(),
            input_tokens: readings.input_tokens.sanitized(),
            output_tokens: readings.output_tokens.sanitized(),
        }
    }

    /// True when every field across all dimensions is `None`.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        [
            self.tokens,
            self.requests,
            self.input_tokens,
            self.output_tokens,
        ]
        .iter()
        .all(ApiDimensionReading::is_empty)
    }

    /// Combined per-minute token limit (`> 0`), if known.
    #[must_use]
    pub fn tokens_limit(&self) -> Option<u64> {
        self.tokens.limit
    }

    /// Remaining combined tokens in the current minute window, if known.
    #[must_use]
    pub fn tokens_remaining(&self) -> Option<i64> {
        self.tokens.remaining
    }

    /// Reset timestamp for the combined tokens-per-minute bucket, if known.
    #[must_use]
    pub fn tokens_resets_at(&self) -> Option<Time> {
        self.tokens.resets_at
    }

    /// Per-minute request limit (`> 0`), if known.
    #[must_use]
    pub fn requests_limit(&self) -> Option<u64> {
        self.requests.limit
    }

    /// Remaining requests in the current minute window, if known.
    #[must_use]
    pub fn requests_remaining(&self) -> Option<i64> {
        self.requests.remaining
    }

    /// Reset timestamp for the requests-per-minute bucket, if known.
    #[must_use]
    pub fn requests_resets_at(&self) -> Option<Time> {
        self.requests.resets_at
    }

    /// Per-minute input token limit (ITPM, `> 0`), if known.
    #[must_use]
    pub fn input_tokens_limit(&self) -> Option<u64> {
        self.input_tokens.limit
    }

    /// Remaining input tokens in the current minute window, if known.
    #[must_use]
    pub fn input_tokens_remaining(&self) -> Option<i64> {
        self.input_tokens.remaining
    }

    /// Reset timestamp for the input-tokens-per-minute bucket, if known.
    #[must_use]
    pub fn input_tokens_resets_at(&self) -> Option<Time> {
        self.input_tokens.resets_at
    }

    /// Per-minute output token limit (OTPM, `> 0`), if known.
    #[must_use]
    pub fn output_tokens_limit(&self) -> Option<u64> {
        self.output_tokens.limit
    }

    /// Remaining output tokens in the current minute window, if known.
    #[must_use]
    pub fn output_tokens_remaining(&self) -> Option<i64> {
        self.output_tokens.remaining
    }

    /// Reset timestamp for the output-tokens-per-minute bucket, if known.
    #[must_use]
    pub fn output_tokens_resets_at(&self) -> Option<Time> {
        self.output_tokens.resets_at
    }

    /// Primary active reset timestamp across the per-minute buckets, preferring
    /// token resets over the request reset.
    #[must_use]
    pub fn resets_at(&self) -> Option<Time> {
        self.tokens
            .resets_at
            .or(self.input_tokens.resets_at)
            .or(self.output_tokens.resets_at)
            .or(self.requests.resets_at)
    }

    /// Highest token utilization across combined tokens, input tokens (ITPM),
    /// and output tokens (OTPM).
    #[must_use]
    pub fn tokens_used(&self) -> Option<Used> {
        [
            self.tokens.used(),
            self.input_tokens.used(),
            self.output_tokens.used(),
        ]
        .into_iter()
        .flatten()
        .max_by(|a, b| a.value().total_cmp(&b.value()))
    }

    /// Utilization share `1 - requests_remaining / requests_limit`.
    #[must_use]
    pub fn requests_used(&self) -> Option<Used> {
        self.requests.used()
    }

    /// Reset time of the currently gating API rate-limit dimension(s), or
    /// `None` if no dimension is at or over its threshold.
    pub(crate) fn blocking_reset(
        &self,
        tokens_threshold: Ratio,
        requests_threshold: Ratio,
    ) -> Option<Time> {
        let over = |dim: ApiDimensionReading, t: Ratio| dim.used().is_some_and(|u| u.at_or_over(t));
        [
            over(self.tokens, tokens_threshold)
                .then_some(self.tokens.resets_at)
                .flatten(),
            over(self.input_tokens, tokens_threshold)
                .then_some(self.input_tokens.resets_at)
                .flatten(),
            over(self.output_tokens, tokens_threshold)
                .then_some(self.output_tokens.resets_at)
                .flatten(),
            over(self.requests, requests_threshold)
                .then_some(self.requests.resets_at.or(self.tokens.resets_at))
                .flatten(),
        ]
        .into_iter()
        .flatten()
        .max()
    }

    /// Resets any per-minute dimension whose reset timestamp has passed back
    /// to full remaining headroom while preserving observed `*_limit` ceilings.
    /// Returns `(tokens_reset, requests_reset)`.
    pub(crate) fn advance(&mut self, now: Time) -> (bool, bool) {
        let tok = self.tokens.advance(now);
        let inp = self.input_tokens.advance(now);
        let out = self.output_tokens.advance(now);
        let mut req = self.requests.advance(now);
        // Older persisted rows stored one shared reset timestamp in
        // `tokens.resets_at` with `requests.resets_at == None`. Replenish
        // requests when that shared reset fires.
        if tok
            && self.requests.resets_at.is_none()
            && let Some(limit) = self.requests.limit
        {
            let full = i64::try_from(limit).unwrap_or(i64::MAX);
            if self.requests.remaining.is_some_and(|r| r < full) {
                self.requests.remaining = Some(full);
                req = true;
            }
        }
        (tok || inp || out, req)
    }
}

/// What one reply's quota headers stated about its account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Readings {
    /// The shared 5-hour window.
    pub five_hour: Stated,
    /// The shared weekly window.
    pub weekly: Stated,
    /// Fable's own weekly window, which only replies to Fable requests state.
    pub fable: Stated,
    /// The overall status.
    pub verdict: Option<Verdict>,
    /// Whether any header named the 5-hour window, even one that did not
    /// parse.
    pub names_five_hour: bool,
    /// Optional Codex-specific quota readings.
    pub codex: Option<Box<CodexReadings>>,
    /// Optional standard per-minute API-key rate-limit readings.
    pub api: Option<Box<ApiReadings>>,
}

/// What storing one reply's [`Readings`] changed on the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StoreEffect {
    pub(crate) quota_changed: bool,
    pub(crate) plan_changed: bool,
    pub(crate) denials_cleared: bool,
    pub(crate) denials_unblocked: bool,
}

/// Stores what a reply with `status` reported about `account` at `now`,
/// returning which fields changed.
///
/// Never moves the current account directly. The next routing pass acts on the
/// stored readings.
pub(crate) fn store(
    account: &mut Account,
    readings: &Readings,
    status: u16,
    model: Option<&Model>,
    now: Time,
) -> StoreEffect {
    match account.provider {
        Provider::Anthropic => StoreEffect {
            quota_changed: store_anthropic(account, readings, status, now),
            plan_changed: false,
            denials_cleared: false,
            denials_unblocked: false,
        },
        Provider::Codex => store_codex(account, readings, model, now),
    }
}

fn store_anthropic(account: &mut Account, readings: &Readings, status: u16, now: Time) -> bool {
    let before = account.quota.clone();
    let track_session_window = account.is_subscription() && !account.has_custom_upstream();
    let quota = &mut account.quota;
    quota.five_hour.take(&readings.five_hour, now);
    quota.weekly.take(&readings.weekly, now);
    quota.fable.take(&readings.fable, now);
    // A 5-hour reading without a weekly reading indicates a seat with no weekly window.
    if readings.weekly.used.is_some() {
        quota.weekly_stated = Some(true);
    } else if readings.five_hour.used.is_some() {
        quota.weekly_stated = Some(false);
    }
    // Only real Anthropic subscription accounts (no custom upstream) record
    // whether the 5-hour session window is stated.
    if track_session_window && let Some(stated) = five_hour_stated(readings, status) {
        quota.five_hour_stated = Some(stated);
    }
    if let Some(verdict) = verdict(readings) {
        quota.verdict = Some(Seen::new(verdict, now));
    }
    // Standard per-minute API-key rate-limit headers.
    if let Some(api_in) = readings.api.as_deref() {
        apply_api_readings(&mut quota.api, api_in);
    }
    // Once an account's weekly reset is discovered, flag it for re-ranking.
    if account.awaiting_weekly && quota.weekly.resets_at.is_some() {
        account.awaiting_weekly = false;
        account.rerank_due = true;
    }
    account.quota != before
}

fn apply_api_readings(slot: &mut Option<Box<ApiRateLimit>>, api_in: &ApiReadings) {
    let mut next = slot.as_deref().copied().unwrap_or_default();
    next.tokens.apply(api_in.tokens);
    next.requests.apply(api_in.requests);
    next.input_tokens.apply(api_in.input_tokens);
    next.output_tokens.apply(api_in.output_tokens);
    if !next.is_empty() {
        *slot = Some(Box::new(next));
    }
}

/// Stores Codex quota readings, plan type, active limit, and named model
/// buckets.
fn store_codex(
    account: &mut Account,
    readings: &Readings,
    model: Option<&Model>,
    now: Time,
) -> StoreEffect {
    let before = account.quota.clone();
    let mut effect = StoreEffect::default();

    let codex = readings.codex.as_deref();
    if let Some(plan) = codex.and_then(|c| c.plan_type.as_ref()) {
        let (changed, cleared, unblocked) = account.set_codex_plan_type(plan);
        effect.plan_changed = changed;
        effect.denials_cleared = cleared;
        effect.denials_unblocked = unblocked;
    }

    let quota = &mut account.quota;
    if let (Some(active), Some(model)) = (codex.and_then(|c| c.active_limit.as_ref()), model) {
        record_codex_model_limit(
            &mut quota.codex_model_limits,
            model.id().as_str(),
            active.as_str(),
        );
    }

    // Codex headers state utilization and reset only (no status header); never
    // store `rejected` onto the account's windows so a later healthy reply is
    // not stuck behind a synthetic rejection flag.
    quota.five_hour.take(
        &Stated {
            used: readings.five_hour.used,
            resets_at: readings.five_hour.resets_at,
            rejected: None,
        },
        now,
    );
    quota.weekly.take(
        &Stated {
            used: readings.weekly.used,
            resets_at: readings.weekly.resets_at,
            rejected: None,
        },
        now,
    );

    // Record whether the subscription states a 5-hour session window at all.
    if readings.five_hour.used.is_some() {
        quota.five_hour_stated = Some(true);
    } else if readings.weekly.used.is_some() {
        quota.five_hour_stated = Some(false);
    }

    if let Some(codex) = codex {
        for bucket in &codex.buckets {
            upsert_codex_bucket(&mut quota.codex_buckets, bucket, now);
        }
    }

    if account.awaiting_weekly && quota.weekly.resets_at.is_some() {
        account.awaiting_weekly = false;
        account.rerank_due = true;
    }

    effect.quota_changed = account.quota != before;
    effect
}

fn upsert_codex_bucket(
    buckets: &mut Vec<CodexModelBucket>,
    reading: &CodexBucketReading,
    now: Time,
) {
    let Some(slug) = bound_text(reading.slug.as_str(), 64) else {
        return;
    };
    let name = bound_text(reading.name.as_str(), 64).unwrap_or_else(|| slug.clone());
    let next = CodexModelBucket::new(slug.clone(), name, reading.used, reading.resets_at, now);
    if let Some(existing) = buckets.iter_mut().find(|b| b.slug == slug) {
        *existing = next;
        return;
    }
    while buckets.len() >= MAX_CODEX_MODEL_BUCKETS {
        if let Some((idx, _)) = buckets.iter().enumerate().min_by_key(|(_, b)| b.seen_at) {
            buckets.remove(idx);
        } else {
            break;
        }
    }
    buckets.push(next);
}

fn record_codex_model_limit(limits: &mut Vec<CodexModelLimit>, model: &str, active: &str) {
    let Some(key_raw) = bound_text(model, 64) else {
        return;
    };
    let Some(key) = Text::new(&key_raw.as_str().to_ascii_lowercase()) else {
        return;
    };
    let Some(limit_raw) = bound_text(active, 64) else {
        return;
    };
    let Some(limit) = Text::new(&limit_raw.as_str().to_ascii_lowercase()) else {
        return;
    };
    if let Some(pos) = limits.iter().position(|entry| entry.model == key) {
        limits.remove(pos);
    }
    while limits.len() >= MAX_CODEX_MODEL_LIMITS {
        limits.remove(0);
    }
    limits.push(CodexModelLimit::new(key, limit));
}

pub(crate) fn bound_text(raw: &str, max_utf16: usize) -> Option<Text> {
    let cleaned = Text::new(raw)?;
    let s = cleaned.as_str();
    let mut units = 0usize;
    let end = s.char_indices().find_map(|(idx, ch)| {
        units += ch.len_utf16();
        (units > max_utf16).then_some(idx)
    });
    let cut = end.and_then(|idx| s.get(..idx)).unwrap_or(s);
    Text::new(cut)
}

/// Which quota and verdict gates bar an account under one [`Quota`].
#[derive(Debug, Clone, Copy)]
struct QuotaGates {
    weekly: bool,
    sonnet: bool,
    fable: bool,
    fable_own: bool,
}

impl QuotaGates {
    fn of(thresholds: &Thresholds, account: &Account, quota: &Quota) -> QuotaGates {
        let over = |used: Option<Used>, bucket| {
            let limit = threshold(thresholds, account, bucket);
            used.is_some_and(|u| u.at_or_over(limit))
        };
        let rejected = quota
            .verdict
            .is_some_and(|seen| seen.value == Verdict::Rejected);
        let api_over = quota.api.as_deref().is_some_and(|api| {
            over(api.tokens_used(), Bucket::Tokens) || over(api.requests_used(), Bucket::Requests)
        });
        let base = rejected || api_over || over(quota.five_hour.used(), Bucket::FiveHour);
        let sonnet_own = over(quota.sonnet.used(), Bucket::Sonnet);
        let sonnet_shared = over(quota.weekly.used(), Bucket::Sonnet);
        let fable_own = over(quota.fable.used(), Bucket::Fable);
        let fable_shared = over(quota.weekly.used(), Bucket::Fable);
        QuotaGates {
            weekly: base || over(quota.weekly.used(), Bucket::Weekly),
            sonnet: base || sonnet_own || sonnet_shared,
            fable: base || fable_own || fable_shared,
            fable_own,
        }
    }
}

/// Whether changing `account`'s quota from `before` to `account.quota`
/// lifted any quota or verdict block. Routine updates that stay under
/// threshold or stay over threshold return [`Unblocked::default`].
pub(crate) fn quota_unblocked(
    thresholds: &Thresholds,
    account: &Account,
    before: &Quota,
) -> Unblocked {
    let was = QuotaGates::of(thresholds, account, before);
    let now = QuotaGates::of(thresholds, account, &account.quota);
    let mut unblocked = Unblocked::default();
    if (was.weekly && !now.weekly) || (was.sonnet && !now.sonnet) {
        unblocked.mark_shared();
    } else if (was.fable && !now.fable)
        || ((!now.weekly || !now.sonnet) && was.fable_own && !now.fable_own)
    {
        unblocked.mark_fable();
    }
    unblocked
}

/// Infers whether the plan meters a 5-hour window from a reply's headers.
///
/// Any 5-hour reading proves the window exists. Absence is recorded only on a
/// non-error reply that reports a weekly reading and mentions no 5-hour header
/// at all, because partial header sets and refusals are not evidence of plan
/// shape.
fn five_hour_stated(readings: &Readings, status: u16) -> Option<bool> {
    if readings.five_hour.used.is_some() {
        return Some(true);
    }
    let refused = status >= 400
        || readings.verdict == Some(Verdict::Rejected)
        || readings.weekly.rejected == Some(true)
        || readings.fable.rejected == Some(true);
    let absent = readings.weekly.used.is_some() && !readings.names_five_hour;
    (absent && !refused).then_some(false)
}

/// Normalizes the overall verdict before storing it.
///
/// A family-specific 429 can report an overall `Rejected` verdict while the
/// shared 5-hour and weekly statuses say allowed. Downgrading that rejection to
/// [`Verdict::Allowed`] prevents a family cap from blocking the whole account
/// for other models. A bare `Rejected` without shared statuses is kept as-is.
fn verdict(readings: &Readings) -> Option<Verdict> {
    let stated = readings.verdict?;
    let (five_hour, weekly) = (readings.five_hour.rejected, readings.weekly.rejected);
    let shared_allowed = (five_hour.is_some() || weekly.is_some())
        && five_hour != Some(true)
        && weekly != Some(true);
    Some(match stated {
        Verdict::Rejected if shared_allowed => Verdict::Allowed,
        Verdict::Rejected | Verdict::Allowed | Verdict::AllowedWarning | Verdict::Unknown => stated,
    })
}

/// The provider's overall status for an account, as a reply last stated it. The
/// providers crate reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Requests are allowed.
    Allowed,
    /// Requests are allowed, with a warning that a limit is near.
    AllowedWarning,
    /// A shared window is spent. The only verdict that blocks.
    Rejected,
    /// A status the domain does not know.
    Unknown,
}

/// One model-scoped weekly limit reported by Anthropic's usage endpoint
/// `limits[]` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedWeekly {
    family: Text,
    window: Window,
}

impl ScopedWeekly {
    /// Builds a model-scoped weekly bucket keyed by its lowercased family name.
    #[must_use]
    pub fn new(family: Text, window: Window) -> ScopedWeekly {
        ScopedWeekly { family, window }
    }

    /// Lowercased family key reported upstream (e.g. `"fable"`, `"sonnet"`,
    /// `"opus"`, `"cowork"`).
    #[must_use]
    pub fn family(&self) -> &Text {
        &self.family
    }

    /// The bucket's utilization reading and reset timestamp.
    #[must_use]
    pub fn window(&self) -> &Window {
        &self.window
    }

    /// The bucket's utilization reading, if stated.
    #[must_use]
    pub fn used(&self) -> Option<Used> {
        self.window.used()
    }

    /// When the bucket resets, if stated.
    #[must_use]
    pub fn resets_at(&self) -> Option<Time> {
        self.window.resets_at
    }
}

/// Paid-overage ("extra usage") billing state from Anthropic's usage endpoint
/// payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spend {
    /// Whether `extra_usage.is_enabled` is true (authoritative billing flag).
    pub enabled: bool,
    /// Amount billed in minor currency units (`spend.used.amount_minor`).
    pub used_minor: Option<i64>,
    /// Spending cap in minor currency units (`spend.limit.amount_minor`).
    pub limit_minor: Option<i64>,
    /// ISO currency code (`USD`, `EUR`, `GBP`, `JPY`, etc.), if stated.
    pub currency: Option<Text>,
    /// Decimal exponent for minor currency units.
    ///
    /// Values in `0..=6` are valid (default `2` when absent). Non-integer
    /// upstream exponents map to `None`, while out-of-range integers are kept
    /// verbatim so formatting and caps reject them explicitly.
    pub exponent: Option<i32>,
    /// Whether the account member explicitly switched extra usage off.
    pub user_disabled: bool,
    /// Upstream's reason when billing is disabled (e.g. `"out_of_credits"`).
    pub disabled_reason: Option<Text>,
}

impl Spend {
    /// Valid currency decimal exponent (`0..=6`), or `None` when upstream
    /// reported an unsupported exponent.
    #[must_use]
    pub fn valid_exponent(&self) -> Option<u32> {
        self.exponent
            .filter(|e| (0..=6).contains(e))
            .and_then(|e| u32::try_from(e).ok())
    }
}

/// Banked usage-limit reset counts for Anthropic and Codex. Grant IDs are never
/// stored here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResetCredits {
    /// Total live resets held (`0..=99`).
    pub available: u8,
    /// Subset upstream says can be spent right now (`0..=99`), or `None` when
    /// Codex did not state `applicable_available_count`.
    pub applicable: Option<u8>,
    /// Soonest expiry among general (non-Fable-only) grants, if known.
    pub expires_at: Option<Time>,
    /// Part of `available` that clears only the Fable weekly bucket (`0..=99`).
    pub fable: u8,
    /// Soonest expiry among Fable-only grants, if known.
    pub fable_expires_at: Option<Time>,
    /// When this reading was observed.
    pub seen_at: Time,
}

/// What the provider last said about one account's quota. The store saves it
/// whole.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Quota {
    pub(crate) five_hour: Window,
    pub(crate) weekly: Window,
    pub(crate) sonnet: Window,
    pub(crate) fable: Window,
    pub(crate) scoped_weekly: Vec<ScopedWeekly>,
    pub(crate) verdict: Option<Seen<Verdict>>,
    pub(crate) five_hour_stated: Option<bool>,
    pub(crate) weekly_stated: Option<bool>,
    pub(crate) spend: Option<Box<Spend>>,
    pub(crate) reset_credits: Option<Box<ResetCredits>>,
    pub(crate) claude_reset_hold_until: Option<Time>,
    pub(crate) codex_buckets: Vec<CodexModelBucket>,
    pub(crate) codex_model_limits: Vec<CodexModelLimit>,
    pub(crate) api: Option<Box<ApiRateLimit>>,
}

/// The store rebuilds a quota field by field, from [`Quota::default`], each
/// part by its own name.
impl Quota {
    /// This quota with `window` as its shared 5-hour window.
    #[must_use]
    pub fn with_five_hour(self, window: Window) -> Quota {
        Quota {
            five_hour: window,
            ..self
        }
    }

    /// This quota with `window` as its shared weekly window.
    #[must_use]
    pub fn with_weekly(self, window: Window) -> Quota {
        Quota {
            weekly: window,
            ..self
        }
    }

    /// This quota with `window` as Sonnet's weekly window.
    #[must_use]
    pub fn with_sonnet(self, window: Window) -> Quota {
        Quota {
            sonnet: window,
            ..self
        }
    }

    /// This quota with `window` as Fable's weekly window.
    #[must_use]
    pub fn with_fable(self, window: Window) -> Quota {
        Quota {
            fable: window,
            ..self
        }
    }

    /// This quota with dynamic model-scoped weekly buckets.
    #[must_use]
    pub fn with_scoped_weekly(self, scoped_weekly: Vec<ScopedWeekly>) -> Quota {
        Quota {
            scoped_weekly,
            ..self
        }
    }

    /// This quota with the provider's overall `verdict`, or none.
    #[must_use]
    pub fn with_verdict(self, verdict: Option<Seen<Verdict>>) -> Quota {
        Quota { verdict, ..self }
    }

    /// This quota with what is known of whether the plan meters a 5-hour
    /// window.
    #[must_use]
    pub fn with_five_hour_stated(self, stated: Option<bool>) -> Quota {
        Quota {
            five_hour_stated: stated,
            ..self
        }
    }

    /// This quota with what is known of whether the plan meters a shared
    /// weekly window.
    #[must_use]
    pub fn with_weekly_stated(self, stated: Option<bool>) -> Quota {
        Quota {
            weekly_stated: stated,
            ..self
        }
    }

    /// This quota with probed extra-usage spend state.
    #[must_use]
    pub fn with_spend(self, spend: Option<Spend>) -> Quota {
        Quota {
            spend: spend.map(Box::new),
            ..self
        }
    }

    /// This quota with probed banked reset counts.
    #[must_use]
    pub fn with_reset_credits(self, reset_credits: Option<ResetCredits>) -> Quota {
        Quota {
            reset_credits: reset_credits.map(Box::new),
            ..self
        }
    }

    /// This quota with the persisted Claude reset fleet hold timestamp.
    #[must_use]
    pub fn with_claude_reset_hold_until(self, claude_reset_hold_until: Option<Time>) -> Quota {
        Quota {
            claude_reset_hold_until,
            ..self
        }
    }

    /// This quota with Codex named model-family weekly buckets.
    #[must_use]
    pub fn with_codex_buckets(self, codex_buckets: Vec<CodexModelBucket>) -> Quota {
        Quota {
            codex_buckets,
            ..self
        }
    }

    /// This quota with Codex model-to-active-limit entries.
    #[must_use]
    pub fn with_codex_model_limits(self, codex_model_limits: Vec<CodexModelLimit>) -> Quota {
        Quota {
            codex_model_limits,
            ..self
        }
    }

    /// This quota with standard per-minute API-key rate-limit state.
    /// Drops an empty [`ApiRateLimit`] to `None`.
    #[must_use]
    pub fn with_api(self, api: Option<ApiRateLimit>) -> Quota {
        Quota {
            api: api.filter(|a| !a.is_empty()).map(Box::new),
            ..self
        }
    }

    /// The shared 5-hour window.
    #[must_use]
    pub fn five_hour(&self) -> &Window {
        &self.five_hour
    }

    /// The shared weekly window.
    #[must_use]
    pub fn weekly(&self) -> &Window {
        &self.weekly
    }

    /// Sonnet's own weekly window, populated by the zero-spend usage probe.
    #[must_use]
    pub fn sonnet(&self) -> &Window {
        &self.sonnet
    }

    /// Fable's own weekly window, populated by Fable replies or the usage probe.
    #[must_use]
    pub fn fable(&self) -> &Window {
        &self.fable
    }

    /// Dynamic model-scoped weekly buckets reported by the usage probe.
    #[must_use]
    pub fn scoped_weekly(&self) -> &[ScopedWeekly] {
        &self.scoped_weekly
    }

    /// The provider's overall verdict and when it was stated.
    #[must_use]
    pub fn verdict(&self) -> Option<Seen<Verdict>> {
        self.verdict
    }

    /// Whether the plan meters a 5-hour window: `Some(false)` once a served
    /// reply stated the weekly window and named the 5-hour one in no header.
    #[must_use]
    pub fn five_hour_stated(&self) -> Option<bool> {
        self.five_hour_stated
    }

    /// Whether the plan meters a shared weekly window.
    ///
    /// Routing ignores this flag, while status displays omit the weekly row
    /// when `Some(false)`.
    #[must_use]
    pub fn weekly_stated(&self) -> Option<bool> {
        self.weekly_stated
    }

    /// Paid extra-usage state reported by the Anthropic usage probe, if any.
    #[must_use]
    pub fn spend(&self) -> Option<&Spend> {
        self.spend.as_deref()
    }

    /// Banked usage-limit reset counts reported by the probe, if any.
    #[must_use]
    pub fn reset_credits(&self) -> Option<ResetCredits> {
        self.reset_credits.as_deref().copied()
    }

    /// Persisted Claude reset fleet hold timestamp, if armed.
    #[must_use]
    pub fn claude_reset_hold_until(&self) -> Option<Time> {
        self.claude_reset_hold_until
    }

    /// Codex named model-family weekly buckets, at most 32.
    #[must_use]
    pub fn codex_buckets(&self) -> &[CodexModelBucket] {
        &self.codex_buckets
    }

    /// Codex model-to-active-limit table, at most 32.
    #[must_use]
    pub fn codex_model_limits(&self) -> &[CodexModelLimit] {
        &self.codex_model_limits
    }

    /// Standard per-minute API-key rate-limit state, if any.
    #[must_use]
    pub fn api(&self) -> Option<&ApiRateLimit> {
        self.api.as_deref()
    }
}

/// Returns the weekly bucket governing `model`, applying an optional standing
/// rule `bucket_override`.
pub(crate) fn weekly_bucket_for(model: Option<&Model>, bucket_override: Option<Bucket>) -> Bucket {
    bucket_override.unwrap_or_else(|| model.map_or(Bucket::Weekly, |m| m.family().weekly_bucket()))
}

/// Returns the effective threshold of `bucket` on `account`, preferring
/// account-level settings over pool defaults.
pub(crate) fn threshold(pool: &Thresholds, account: &Account, bucket: Bucket) -> Ratio {
    account.thresholds.resolve(bucket, pool)
}

/// Looks up the dynamic `scoped_weekly` bucket governing `model`, if any.
pub(crate) fn scoped_weekly_for<'a>(
    quota: &'a Quota,
    model: Option<&Model>,
) -> Option<&'a ScopedWeekly> {
    let family = model?.family().scoped_name()?;
    quota
        .scoped_weekly
        .iter()
        .find(|entry| entry.family.as_str() == family)
}

fn max_used(a: Option<Used>, b: Option<Used>) -> Option<Used> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Returns the governing weekly utilization reading for `model`, taking the
/// higher of the family-specific and shared weekly buckets.
///
/// Family spend meters into both its dedicated bucket and the shared weekly
/// bucket. For shared-bucket families this also checks any matching dynamic
/// `scoped_weekly` entry. Unknown (`None`) readings are ignored unless every
/// applicable bucket is unknown.
pub(crate) fn governing_weekly_for(
    quota: &Quota,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<Used> {
    let shared = quota.weekly.used();
    match weekly_bucket_for(model, bucket_override) {
        Bucket::Fable => max_used(quota.fable.used(), shared),
        Bucket::Sonnet => max_used(quota.sonnet.used(), shared),
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => {
            let scoped = scoped_weekly_for(quota, model).and_then(ScopedWeekly::used);
            max_used(shared, scoped)
        }
    }
}

/// Returns the first bucket whose threshold `account` has reached for `model`.
///
/// Checks the 5-hour window first, then the governing weekly reading against
/// the model's bucket threshold (even when the shared weekly reading supplied
/// the maximum), and finally per-minute API-key `tokens` and `requests`
/// buckets.
pub(crate) fn over_for(
    pool: &Thresholds,
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<Bucket> {
    let five_hour = threshold(pool, account, Bucket::FiveHour);
    if account
        .quota
        .five_hour
        .used()
        .is_some_and(|used| used.at_or_over(five_hour))
    {
        return Some(Bucket::FiveHour);
    }
    let bucket = weekly_bucket_for(model, bucket_override);
    let limit = threshold(pool, account, bucket);
    if governing_weekly_for(&account.quota, model, bucket_override)
        .is_some_and(|used| used.at_or_over(limit))
    {
        return Some(bucket);
    }
    if let Some(api) = account.quota.api.as_deref() {
        let tokens_limit = threshold(pool, account, Bucket::Tokens);
        if api
            .tokens_used()
            .is_some_and(|u| u.at_or_over(tokens_limit))
        {
            return Some(Bucket::Tokens);
        }
        let requests_limit = threshold(pool, account, Bucket::Requests);
        if api
            .requests_used()
            .is_some_and(|u| u.at_or_over(requests_limit))
        {
            return Some(Bucket::Requests);
        }
    }
    None
}

/// Returns whether the dedicated family bucket of `model` alone is at or over
/// its threshold.
///
/// Intentionally checks only the dedicated family bucket rather than taking the
/// maximum with the shared weekly bucket, because shared weekly exhaustion is
/// caught earlier by [`over_for`].
pub(crate) fn family_spent_for(
    pool: &Thresholds,
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> bool {
    match weekly_bucket_for(model, bucket_override) {
        Bucket::Fable => {
            let limit = threshold(pool, account, Bucket::Fable);
            account
                .quota
                .fable
                .used()
                .is_some_and(|used| used.at_or_over(limit))
        }
        Bucket::Sonnet => {
            let limit = threshold(pool, account, Bucket::Sonnet);
            account
                .quota
                .sonnet
                .used()
                .is_some_and(|used| used.at_or_over(limit))
        }
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => false,
    }
}

/// Returns the reset timestamp of the weekly bucket governing `model`.
///
/// Prefers the dedicated family reset for Fable and Sonnet, falling back to any
/// matching `scoped_weekly` reset and finally the shared weekly reset.
pub(crate) fn deadline_for(
    quota: &Quota,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> Option<Time> {
    let scoped_reset = || scoped_weekly_for(quota, model).and_then(ScopedWeekly::resets_at);
    match weekly_bucket_for(model, bucket_override) {
        Bucket::Fable => quota
            .fable
            .resets_at
            .or_else(scoped_reset)
            .or(quota.weekly.resets_at),
        Bucket::Sonnet => quota
            .sonnet
            .resets_at
            .or_else(scoped_reset)
            .or(quota.weekly.resets_at),
        Bucket::FiveHour | Bucket::Weekly | Bucket::Tokens | Bucket::Requests => {
            scoped_reset().or(quota.weekly.resets_at)
        }
    }
}

/// Applies `account.ends_at` to `weekly_reset` for ranking and expiry-pressure
/// pricing.
pub(crate) fn apply_deadline(
    account: &Account,
    weekly_reset: Option<Time>,
    now: Time,
) -> Option<Time> {
    let Some(ends_at) = account.ends_at else {
        return weekly_reset;
    };
    if ends_at <= now {
        return weekly_reset;
    }
    match weekly_reset {
        Some(reset) => Some(reset.min(ends_at)),
        None => (ends_at < now + crate::settings::WEEKLY_WINDOW).then_some(ends_at),
    }
}

/// Returns the ranking deadline for `account`, folding in a future
/// `account.ends_at`.
///
/// Used only for ranking (never for availability or rollover detection). When
/// no weekly reset is known, an `ends_at` more than one week away is ignored so
/// it does not rank behind accounts with known resets.
pub(crate) fn ranking_deadline_for(
    account: &Account,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
    now: Time,
) -> Option<Time> {
    let weekly_reset = deadline_for(&account.quota, model, bucket_override);
    apply_deadline(account, weekly_reset, now)
}

/// One window's pool-wide lowest utilization reading and its reset timestamp,
/// for `proxy.pool_quota_headers`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoolWindowReading {
    /// Lowest utilization among eligible candidates (`0.0..=1.0+`).
    pub utilization: f64,
    /// Reset timestamp of the candidate carrying that lowest utilization.
    pub resets_at: Time,
}

/// Lowest readings across eligible pool candidates for `5h`, `7d`, and `7d_oi`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PoolQuotaReadings {
    /// Shared 5-hour window (`5h`).
    pub five_hour: Option<PoolWindowReading>,
    /// Shared weekly window (`7d`).
    pub weekly: Option<PoolWindowReading>,
    /// Dedicated Fable weekly window (`7d_oi`).
    pub fable: Option<PoolWindowReading>,
}

/// Computes the pool-wide lowest readings for `proxy.pool_quota_headers`.
///
/// Returns `None` when no eligible account besides `serving` could serve this
/// request, leaving the last eligible account's own headers intact so the
/// client warns normally.
#[must_use]
pub fn pool_quota_readings(
    pool: &crate::pool::Pool,
    serving: crate::id::AccountId,
    provider: crate::model::Provider,
    model: Option<&Model>,
    advisor: Option<&Model>,
    now: Time,
) -> Option<PoolQuotaReadings> {
    let candidates: Vec<&Account> = pool
        .accounts
        .iter()
        .filter(|a| {
            a.provider == provider && crate::reason::reason(pool, a, model, advisor, now).is_none()
        })
        .collect();
    if !candidates.iter().any(|a| a.id != serving) {
        return None;
    }
    let lowest = |pick: fn(&Quota) -> &Window| -> Option<PoolWindowReading> {
        let mut best: Option<PoolWindowReading> = None;
        for account in &candidates {
            let window = pick(&account.quota);
            let (Some(used), Some(resets_at)) = (window.used(), window.resets_at) else {
                continue;
            };
            if resets_at <= now {
                continue;
            }
            let reading = PoolWindowReading {
                utilization: used.value(),
                resets_at,
            };
            if best.is_none_or(|b| reading.utilization < b.utilization) {
                best = Some(reading);
            }
        }
        best
    };
    Some(PoolQuotaReadings {
        five_hour: lowest(|q| &q.five_hour),
        weekly: lowest(|q| &q.weekly),
        fable: lowest(|q| &q.fable),
    })
}

/// Returns the highest utilization across the 5-hour window, governing weekly
/// window, and any API-key per-minute buckets, defaulting to `0.0`.
///
/// Used to direct recheck probes to the least utilized account.
pub(crate) fn max_use_for(
    quota: &Quota,
    model: Option<&Model>,
    bucket_override: Option<Bucket>,
) -> f64 {
    [
        quota.five_hour.used(),
        governing_weekly_for(quota, model, bucket_override),
        quota.api.as_deref().and_then(ApiRateLimit::tokens_used),
        quota.api.as_deref().and_then(ApiRateLimit::requests_used),
    ]
    .into_iter()
    .flatten()
    .fold(0.0, |max, used| max.max(used.value()))
}

/// Returns whether `account` is inside a per-minute pause at `now`.
///
/// A pause keeps the account selectable for normal routing, while detour checks
/// query this explicitly.
pub(crate) fn paused(account: &Account, now: Time) -> bool {
    account.pace.paused_until.is_some_and(|until| until > now)
}

/// Returns whether `account` holds an active usage-credits hold for `model`'s
/// family past `now`. Returns `false` when `model` is `None`.
pub(crate) fn credits_held(account: &Account, model: Option<&Model>, now: Time) -> bool {
    model.is_some_and(|model| {
        account
            .credits
            .iter()
            .any(|hold| hold.key.matches(model) && hold.until.is_some_and(|until| until > now))
    })
}

/// Returns whether `account` has an active Codex model-unsupported denial for
/// `model` past `now`. Returns `false` when `model` is `None`.
pub(crate) fn model_denied(account: &Account, model: Option<&Model>, now: Time) -> bool {
    model.is_some_and(|model| {
        account
            .model_denials
            .iter()
            .any(|denial| denial.model == *model.id() && denial.until.is_some_and(|u| u > now))
    })
}
