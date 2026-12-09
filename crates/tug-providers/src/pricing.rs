//! Anthropic Messages API pricing table (prices read 2026-11-06).
//!
//! Computes an estimated API-equivalent cost in integer microdollars
//! (`1e-6` USD) for display in `tug usage` and `tug sessions show`. A model
//! absent from this table returns `None` rather than guessing from a sibling
//! or pricing as zero.

use crate::stream::{InferenceGeo, ServiceTier, Speed, Usage};

/// USD per 1,000,000 tokens for one model pricing row.
#[derive(Debug, Clone, Copy)]
struct PriceRow {
    input: f64,
    output: f64,
    cache_write_5m: f64,
    cache_write_1h: f64,
    cache_read: f64,
}

#[derive(Debug, Clone, Copy)]
struct LongContext {
    over: u64,
    row: PriceRow,
}

#[derive(Debug, Clone, Copy)]
struct FastRate {
    input: f64,
    output: f64,
}

#[derive(Debug, Clone, Copy)]
struct ModelPrice {
    key: &'static str,
    base: PriceRow,
    long_context: Option<LongContext>,
    fast: Option<FastRate>,
}

const fn row(
    input: f64,
    output: f64,
    cache_write_5m: f64,
    cache_write_1h: f64,
    cache_read: f64,
) -> PriceRow {
    PriceRow {
        input,
        output,
        cache_write_5m,
        cache_write_1h,
        cache_read,
    }
}

/// Web search tool fee: $10 per 1,000 searches = 10,000 microdollars per
/// search.
const WEB_SEARCH_MICRO: f64 = 10_000.0;
/// `"inference_geo": "us"` multiplier.
const US_GEO_MULTIPLIER: f64 = 1.1;
/// `"service_tier": "batch"` multiplier.
const BATCH_MULTIPLIER: f64 = 0.5;

/// Highest rate in each category across every row (including long-context and
/// fast variants) in [`PRICES`]: $16 in, $80 out, $20 5m cache write, $32 1h
/// cache write, and $1.50 cache read per million tokens.
const MAX_PRICE: PriceRow = row(16.0, 80.0, 20.0, 32.0, 1.5);

/// Canonical Claude models and their per-million-token pricing rows (base,
/// optional long-context threshold, and optional fast-mode rate).
const PRICES: &[ModelPrice] = &[
    ModelPrice {
        key: "claude-fable-5-2",
        base: row(8.0, 40.0, 10.0, 16.0, 0.2),
        long_context: None,
        fast: Some(FastRate {
            input: 16.0,
            output: 80.0,
        }),
    },
    ModelPrice {
        key: "claude-mythos-5-2",
        base: row(8.0, 40.0, 10.0, 16.0, 0.2),
        long_context: None,
        fast: Some(FastRate {
            input: 16.0,
            output: 80.0,
        }),
    },
    ModelPrice {
        key: "claude-fable-5-1",
        base: row(10.0, 50.0, 12.5, 20.0, 0.25),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-5-5",
        base: row(4.0, 20.0, 5.0, 8.0, 0.2),
        long_context: None,
        fast: Some(FastRate {
            input: 8.0,
            output: 40.0,
        }),
    },
    ModelPrice {
        key: "claude-sonnet-5-5",
        base: row(2.0, 10.0, 2.5, 4.0, 0.1),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-haiku-5-5",
        base: row(0.1, 0.5, 0.125, 0.2, 0.01),
        long_context: Some(LongContext {
            over: 100_000,
            row: row(0.5, 2.5, 0.625, 1.0, 0.05),
        }),
        fast: None,
    },
    ModelPrice {
        key: "claude-mythos-5-1",
        base: row(10.0, 50.0, 12.5, 20.0, 0.25),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-fable-5",
        base: row(10.0, 50.0, 12.5, 20.0, 1.0),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-mythos-5",
        base: row(10.0, 50.0, 12.5, 20.0, 1.0),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-5",
        base: row(5.0, 25.0, 6.25, 10.0, 0.5),
        long_context: None,
        fast: Some(FastRate {
            input: 10.0,
            output: 50.0,
        }),
    },
    ModelPrice {
        key: "claude-opus-4-8",
        base: row(5.0, 25.0, 6.25, 10.0, 0.5),
        long_context: None,
        fast: Some(FastRate {
            input: 10.0,
            output: 50.0,
        }),
    },
    ModelPrice {
        key: "claude-opus-4-7",
        base: row(5.0, 25.0, 6.25, 10.0, 0.5),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-4-6",
        base: row(5.0, 25.0, 6.25, 10.0, 0.5),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-4-5",
        base: row(5.0, 25.0, 6.25, 10.0, 0.5),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-4-1",
        base: row(15.0, 75.0, 18.75, 30.0, 1.5),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-opus-4",
        base: row(15.0, 75.0, 18.75, 30.0, 1.5),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-sonnet-5",
        base: row(2.0, 10.0, 2.5, 4.0, 0.2),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-sonnet-4-6",
        base: row(3.0, 15.0, 3.75, 6.0, 0.3),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-sonnet-4-5",
        base: row(3.0, 15.0, 3.75, 6.0, 0.3),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-sonnet-4",
        base: row(3.0, 15.0, 3.75, 6.0, 0.3),
        long_context: None,
        fast: None,
    },
    ModelPrice {
        key: "claude-haiku-4-5",
        base: row(1.0, 5.0, 1.25, 2.0, 0.1),
        long_context: None,
        fast: None,
    },
];

/// Older snapshot-less aliases folded onto their base model.
const ALIASES: &[(&str, &str)] = &[
    ("claude-opus-4-0", "claude-opus-4"),
    ("claude-sonnet-4-0", "claude-sonnet-4"),
];

/// Canonical model keys known to the pricing table.
pub(crate) fn canonical_model_keys() -> impl Iterator<Item = &'static str> {
    PRICES.iter().map(|entry| entry.key)
}

/// Normalizes a raw model ID to its price-table key: trimmed, ASCII-lowercased,
/// any `[...]` context suffix dropped, any trailing `-YYYYMMDD` date or
/// `-latest` suffix dropped, and old `-0` aliases folded.
#[must_use]
pub fn price_key(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut id = trimmed.to_ascii_lowercase();
    if let Some(bracket) = id.find('[')
        && bracket > 0
    {
        id.truncate(bracket);
    }
    if has_date_suffix(&id) {
        id.truncate(id.len().saturating_sub(9));
    }
    if let Some(stripped) = id.strip_suffix("-latest") {
        id = stripped.to_owned();
    }
    if let Some((_, canonical)) = ALIASES.iter().find(|(alias, _)| *alias == id) {
        return Some((*canonical).to_owned());
    }
    Some(id)
}

fn has_date_suffix(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
}

/// Whether the pricing table has a price row for `model`.
#[must_use]
pub fn has_price(model: &str) -> bool {
    lookup(model).is_some()
}

fn lookup(model: &str) -> Option<&'static ModelPrice> {
    let key = price_key(model)?;
    PRICES.iter().find(|entry| entry.key == key)
}

/// Result of pricing one reply against a client key's weekly USD spending
/// limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitCost {
    /// Cost in integer microdollars (`1e-6` USD).
    pub micro_usd: u64,
    /// When non-`None`, the reply had no list price and was charged at the
    /// table ceiling (`MAX_PRICE`) for this reason.
    pub ceiling_reason: Option<&'static str>,
}

fn fast_row(fast: FastRate, base: PriceRow, base_input: f64) -> PriceRow {
    let scale = fast.input / base_input;
    PriceRow {
        input: fast.input,
        output: fast.output,
        cache_write_5m: base.cache_write_5m * scale,
        cache_write_1h: base.cache_write_1h * scale,
        cache_read: base.cache_read * scale,
    }
}

fn split_cache_writes(usage: &Usage) -> (u64, u64) {
    let write_1h = usage.cache_creation_1h();
    let write_5m_split = usage.cache_creation_5m();
    let unsplit = usage
        .cache_creation()
        .saturating_sub(write_5m_split.saturating_add(write_1h));
    (write_5m_split.saturating_add(unsplit), write_1h)
}

fn token_micro(
    input: u64,
    output: u64,
    cache_read: u64,
    write_5m: u64,
    write_1h: u64,
    price: PriceRow,
) -> f64 {
    (input as f64) * price.input
        + (output as f64) * price.output
        + (cache_read as f64) * price.cache_read
        + (write_5m as f64) * price.cache_write_5m
        + (write_1h as f64) * price.cache_write_1h
}

fn round_micro(micro: f64) -> Option<u64> {
    if !micro.is_finite() || micro < 0.0 {
        return None;
    }
    let rounded = micro.round();
    if rounded >= (u64::MAX as f64) {
        return Some(u64::MAX);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(rounded as u64)
}

fn try_list_price_micro_f64(model: &str, usage: &Usage) -> Result<f64, &'static str> {
    let Some(entry) = lookup(model) else {
        return Err("no price for this model");
    };
    let (write_5m, write_1h) = split_cache_writes(usage);
    let prompt = usage
        .input()
        .saturating_add(usage.cache_read())
        .saturating_add(write_5m)
        .saturating_add(write_1h);
    let mut price = match entry.long_context {
        Some(lc) if prompt > lc.over => lc.row,
        Some(_) | None => entry.base,
    };
    if usage.speed() == Some(Speed::Fast) {
        let Some(fast) = entry.fast else {
            return Err("no fast-mode price for this model");
        };
        price = fast_row(fast, price, entry.base.input);
    }
    let mut multiplier = 1.0_f64;
    if usage.inference_geo() == Some(InferenceGeo::Us) {
        multiplier *= US_GEO_MULTIPLIER;
    }
    match usage.service_tier() {
        Some(ServiceTier::Batch) => multiplier *= BATCH_MULTIPLIER,
        Some(ServiceTier::Priority) => return Err("Priority Tier is not priced"),
        Some(ServiceTier::Standard | ServiceTier::Other) | None => {}
    }
    let tokens = token_micro(
        usage.input(),
        usage.output(),
        usage.cache_read(),
        write_5m,
        write_1h,
        price,
    );
    let search = (usage.web_search_requests() as f64) * WEB_SEARCH_MICRO;
    Ok(tokens * multiplier + search)
}

fn try_list_price_micro(model: &str, usage: &Usage) -> Result<u64, &'static str> {
    let micro = try_list_price_micro_f64(model, usage)?;
    Ok(round_micro(micro).unwrap_or(0))
}

/// Exact unrounded list price in US cents (minor units, `1e-2` USD) for one
/// reply's [`Usage`] on `model`, or the proxy's unpriced reason string when
/// `model` or its serving tier has no list price. Used by prepaid API credit
/// tracking (`accounts.<name>.credit`).
///
/// # Errors
///
/// Returns the static unpriced reason string when the model, fast mode, or
/// priority tier is absent from the price table.
pub fn price_usage_cents(model: &str, usage: &Usage) -> Result<f64, &'static str> {
    let micro = try_list_price_micro_f64(model, usage)?;
    if !micro.is_finite() || micro < 0.0 {
        return Ok(0.0);
    }
    Ok(micro / 10_000.0)
}

/// Estimated API-equivalent cost in integer microdollars (`1e-6` USD) for one
/// reply's [`Usage`] on `model`, or `None` when `model` or its serving tier is
/// not in the pricing table.
#[must_use]
pub fn price_usage_micro(model: &str, usage: &Usage) -> Option<u64> {
    try_list_price_micro(model, usage).ok()
}

/// Weekly client-key spending limit charge in integer microdollars (`1e-6`
/// USD), falling back to `MAX_PRICE` ceiling rates (without batch discount,
/// with `us` geo multiplier and web search fee) whenever the reply has no list
/// price.
#[must_use]
pub fn limit_cost_micro(model: &str, usage: &Usage) -> LimitCost {
    match try_list_price_micro(model, usage) {
        Ok(micro_usd) => LimitCost {
            micro_usd,
            ceiling_reason: None,
        },
        Err(reason) => {
            let (write_5m, write_1h) = split_cache_writes(usage);
            let tokens = token_micro(
                usage.input(),
                usage.output(),
                usage.cache_read(),
                write_5m,
                write_1h,
                MAX_PRICE,
            );
            let geo = if usage.inference_geo() == Some(InferenceGeo::Us) {
                US_GEO_MULTIPLIER
            } else {
                1.0
            };
            let search = (usage.web_search_requests() as f64) * WEB_SEARCH_MICRO;
            LimitCost {
                micro_usd: round_micro(tokens * geo + search).unwrap_or(0),
                ceiling_reason: Some(reason),
            }
        }
    }
}

/// Estimated API-equivalent cost in integer microdollars (`1e-6` USD) from raw
/// token counts on `model`, or `None` when `model` is not in the pricing table.
#[must_use]
pub fn price_tokens_micro(
    model: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> Option<u64> {
    let entry = lookup(model)?;
    let prompt = input.saturating_add(cache_read).saturating_add(cache_write);
    let active = match entry.long_context {
        Some(lc) if prompt > lc.over => lc.row,
        Some(_) | None => entry.base,
    };
    round_micro(token_micro(
        input,
        output,
        cache_read,
        cache_write,
        0,
        active,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_key_normalizes_context_date_latest_and_aliases() {
        assert_eq!(
            price_key("  Claude-Opus-5-5-20261101[1m] ").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            price_key("claude-sonnet-4-5-latest").as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(
            price_key("claude-opus-4-0").as_deref(),
            Some("claude-opus-4")
        );
        assert_eq!(
            price_key("claude-sonnet-4-0-20250514").as_deref(),
            Some("claude-sonnet-4")
        );
        assert_eq!(price_key("   "), None);
    }

    #[test]
    fn all_twenty_one_models_price_and_unknown_returns_none() {
        assert_eq!(PRICES.len(), 21);
        assert!(has_price("claude-opus-5-5"));
        assert!(has_price("claude-fable-5-1-20261106"));
        assert!(has_price("claude-fable-5-2"));
        assert!(has_price("claude-fable-5-2-20261120"));
        assert!(has_price("claude-mythos-5-2"));
        assert!(!has_price("claude-unknown-9"));

        // Opus 5.5: $4/M in, $20/M out, $5/M write5m, $0.20/M read.
        // 1,000 in ($0.004 = 4_000 micro) + 500 out ($0.010 = 10_000 micro)
        // + 10,000 read ($0.002 = 2_000 micro) + 2,000 write ($0.010 = 10_000 micro) = 26_000.
        assert_eq!(
            price_tokens_micro("claude-opus-5-5", 1_000, 500, 10_000, 2_000),
            Some(26_000)
        );
        assert_eq!(
            price_tokens_micro("claude-unknown-9", 1_000, 500, 0, 0),
            None
        );
    }

    #[test]
    fn fable_5_2_and_mythos_5_2_price_standard_and_fast_mode() {
        use crate::StreamScanner;

        // Standard: $8/M in, $40/M out, $10/M write5m, $16/M write1h, $0.20/M read.
        // 1,000 in (8_000) + 500 out (20_000) + 10,000 read (2_000) + 2,000 write5m (20_000) = 50_000 micro ($0.05).
        assert_eq!(
            price_tokens_micro("claude-fable-5-2", 1_000, 500, 10_000, 2_000),
            Some(50_000)
        );
        assert_eq!(
            price_tokens_micro("claude-mythos-5-2-20261120", 1_000, 500, 10_000, 2_000),
            Some(50_000)
        );

        let mut scan = StreamScanner::json();
        scan.feed(
            br#"{"type":"message","id":"msg_fable","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":10000,"cache_creation_input_tokens":3000,"cache_creation":{"ephemeral_5m_input_tokens":1000,"ephemeral_1h_input_tokens":2000},"speed":"fast"}}"#,
        );
        scan.finish();
        let usage = scan.usage().unwrap();
        // Fast mode (2x): $16 in, $80 out, $20 write5m, $32 write1h, $0.40 read.
        // 1000*16 + 500*80 + 10000*0.4 + 1000*20 + 2000*32 = 16000 + 40000 + 4000 + 20000 + 64000 = 144_000 micro ($0.144).
        assert_eq!(price_usage_micro("claude-fable-5-2", &usage), Some(144_000));
        assert!((price_usage_cents("claude-fable-5-2", &usage).unwrap() - 14.4).abs() < 1e-9);
    }

    #[test]
    fn haiku_5_5_switches_to_long_context_row_over_100k_prompt_tokens() {
        // Exactly 100,000 prompt tokens stays on base row ($0.1/M in -> 10_000 micro).
        assert_eq!(
            price_tokens_micro("claude-haiku-5-5", 100_000, 0, 0, 0),
            Some(10_000)
        );
        // 100,001 prompt tokens pays long-context row ($0.5/M in -> 50_001 micro rounded).
        assert_eq!(
            price_tokens_micro("claude-haiku-5-5", 100_001, 0, 0, 0),
            Some(50_001)
        );
    }

    #[test]
    fn limit_cost_prices_split_cache_fast_geo_batch_search_and_ceiling_fallbacks() {
        use crate::StreamScanner;

        let mut scan = StreamScanner::json();
        scan.feed(
            br#"{"type":"message","id":"msg_1","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":2000,"cache_creation_input_tokens":3000,"cache_creation":{"ephemeral_5m_input_tokens":1000,"ephemeral_1h_input_tokens":2000},"service_tier":"batch","speed":"fast","inference_geo":"us","server_tool_use":{"web_search_requests":2}}}"#,
        );
        scan.finish();
        let usage = scan.usage().unwrap();
        // claude-opus-5-5 fast: input 8, output 40, write5m 10, write1h 16, read 0.4
        // tokens = 1000*8 + 500*40 + 2000*0.4 + 1000*10 + 2000*16 = 8000 + 20000 + 800 + 10000 + 32000 = 70800
        // multiplier = 1.1 * 0.5 = 0.55 => 38940; + 2 * 10000 web search = 58940
        let priced = limit_cost_micro("claude-opus-5-5", &usage);
        assert_eq!(priced.micro_usd, 58_940);
        assert_eq!(priced.ceiling_reason, None);

        // Unknown model falls back to MAX_PRICE without batch discount, keeping us geo (1.1x) + search:
        // tokens = 1000*16 + 500*80 + 2000*1.5 + 1000*20 + 2000*32 = 16000 + 40000 + 3000 + 20000 + 64000 = 143000
        // * 1.1 = 157300 + 20000 = 177300
        let unknown = limit_cost_micro("claude-future-9", &usage);
        assert_eq!(unknown.micro_usd, 177_300);
        assert_eq!(unknown.ceiling_reason, Some("no price for this model"));

        // Fast mode on model without fast rate uses ceiling too.
        let no_fast = limit_cost_micro("claude-sonnet-5-5", &usage);
        assert_eq!(no_fast.micro_usd, 177_300);
        assert_eq!(
            no_fast.ceiling_reason,
            Some("no fast-mode price for this model")
        );

        // Priority tier uses ceiling.
        let mut pri = StreamScanner::json();
        pri.feed(br#"{"type":"message","id":"msg_2","usage":{"input_tokens":1000,"output_tokens":0,"service_tier":"priority"}}"#);
        pri.finish();
        let pri_cost = limit_cost_micro("claude-opus-5-5", &pri.usage().unwrap());
        assert_eq!(pri_cost.micro_usd, 16_000);
        assert_eq!(pri_cost.ceiling_reason, Some("Priority Tier is not priced"));
    }
}
