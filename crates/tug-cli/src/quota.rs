//! `tug quota [--forecast] [--refresh] [--json]`: base quota readout across
//! Claude and Codex accounts, weighted pool totals, paid spend, banked resets,
//! outside-proxy spend, and burn-rate/fleet forecasts (`GET /v1/quota`,
//! optionally preceded by `POST /v1/probe`).

use tug_protocol::{
    AccountQuota, AccountState, AuthKind, Bucket, BucketSource, FleetTimeline, OutsideSpendState,
    Provider, QuotaSummary, Text,
};

use crate::cli::QuotaArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::{
    Percent, Span, fleet_forecast_summary, millis, reset_credits_summary, spend_summary,
};
use crate::out::Line;
use crate::server;

/// Runs `tug quota`.
pub(crate) async fn run(args: &QuotaArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    if args.refresh {
        client.probe().await?;
    }
    let summary = client.quota().await?;
    if args.json {
        context.print_json(&summary)?;
        return Ok(Exit::SUCCESS);
    }
    render(&summary, args.forecast, millis(context.now()), context);
    Ok(Exit::SUCCESS)
}

fn render(summary: &QuotaSummary, show_forecast: bool, now_ms: i64, context: &mut Context) {
    if summary.accounts.is_empty() {
        context.print(&Line::of("No accounts configured."));
        return;
    }
    for acct in &summary.accounts {
        render_account(acct, show_forecast, now_ms, context);
    }
    render_pool_totals(summary, show_forecast, now_ms, context);
}

fn render_account(acct: &AccountQuota, show_forecast: bool, now_ms: i64, context: &mut Context) {
    let name = acct.account.name.as_ref().map_or_else(
        || format!("#{}", acct.account.id),
        |n| n.as_str().to_owned(),
    );
    let prov = match acct.provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "other",
    };
    let tier = if acct.auth_kind == AuthKind::ApiKey {
        "api_key"
    } else {
        acct.codex_plan_type
            .as_ref()
            .map(Text::as_str)
            .or_else(|| acct.tier.rate_limit_tier.as_ref().map(Text::as_str))
            .unwrap_or("-")
    };
    let state = state_tag(acct);
    let mut head = Line::of("")
        .text(&Text::new(&name))
        .word("  [")
        .word(prov)
        .word(" · ")
        .text(&Text::new(tier))
        .word("]");
    if let Some(tag) = state {
        head = head.word("  ").word(tag);
    }
    context.print(&head);

    let parts = collect_bucket_parts(acct, now_ms);
    if parts.is_empty() && acct.credit.is_none() {
        context.print(&Line::of("  no quota readings yet"));
    } else if !parts.is_empty() {
        context.print(&Line::of("  ").text(&Text::new(&parts.join("  |  "))));
    }

    render_account_extras(acct, show_forecast, now_ms, context);
}

fn collect_bucket_parts(acct: &AccountQuota, now_ms: i64) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(b) = acct.buckets.five_hour.as_ref() {
        parts.push(format!("5h {}", fmt_bucket(b, now_ms)));
    }
    if let Some(b) = acct.buckets.weekly.as_ref() {
        parts.push(format!("7d {}", fmt_bucket(b, now_ms)));
    }
    if let Some(b) = acct.buckets.sonnet.as_ref()
        && b.source == BucketSource::Own
    {
        parts.push(format!("sonnet {}", fmt_bucket(b, now_ms)));
    }
    if let Some(b) = acct.buckets.fable.as_ref() {
        parts.push(format!("fable {}", fmt_bucket(b, now_ms)));
    }
    for cb in &acct.codex_buckets {
        let reset = cb
            .resets_at
            .filter(|t| t.unix_millis() > now_ms)
            .map(|t| format!(" ({})", Span(t.unix_millis() - now_ms)))
            .unwrap_or_default();
        parts.push(format!("{} {}{reset}", cb.name, Percent(Some(cb.used))));
    }
    if let Some(api) = acct.api {
        push_api_buckets(&mut parts, api, now_ms);
    }
    if let Some(bq) = acct.backend_quota.as_ref() {
        parts.push(format!("{} {}", bq.label, bq.text));
    }
    parts
}

fn push_api_buckets(parts: &mut Vec<String>, api: tug_protocol::ApiQuota, now_ms: i64) {
    let reset = api
        .resets_at
        .filter(|t| t.unix_millis() > now_ms)
        .map(|t| format!(" ({})", Span(t.unix_millis() - now_ms)))
        .unwrap_or_default();
    if let (Some(limit), Some(remaining)) =
        (api.tokens_limit.filter(|&l| l > 0), api.tokens_remaining)
    {
        let rem = remaining.max(0) as u64;
        let used = (1.0 - (rem as f64 / limit as f64)).clamp(0.0, 1.0);
        parts.push(format!("tokens {}{reset}", Percent(Some(used))));
    }
    if let (Some(limit), Some(remaining)) = (
        api.requests_limit.filter(|&l| l > 0),
        api.requests_remaining,
    ) {
        let rem = remaining.max(0) as u64;
        let used = (1.0 - (rem as f64 / limit as f64)).clamp(0.0, 1.0);
        parts.push(format!("requests {}{reset}", Percent(Some(used))));
    }
}

fn render_account_extras(
    acct: &AccountQuota,
    show_forecast: bool,
    now_ms: i64,
    context: &mut Context,
) {
    if let Some(lost) = &acct.subscription_lost {
        context.print(
            &Line::of("  warning: ")
                .text(&lost.plan)
                .word(" subscription not detected on last profile check"),
        );
    }
    if let Some(spend) = &acct.spend
        && (spend.enabled || spend.used_minor.is_some())
    {
        context.print(&Line::of("  spend: ").text(&Text::new(&spend_summary(spend))));
    }
    if let Some(credit) = &acct.credit {
        context.print(
            &Line::of("  credit: ").text(&Text::new(&crate::format::credit_text(credit, now_ms))),
        );
    }
    if let Some(credits) = acct.reset_credits
        && credits.available > 0
    {
        context.print(
            &Line::of("  resets: ").text(&Text::new(&reset_credits_summary(credits, now_ms))),
        );
    }
    let outside: Vec<String> = acct
        .outside_spend
        .iter()
        .filter(|(_, v)| v.state == OutsideSpendState::Measured && v.share.is_some_and(|s| s > 0.0))
        .map(|(bucket, v)| format!("{bucket} {}", Percent(v.share)))
        .collect();
    if !outside.is_empty() {
        context.print(&Line::of("  outside: ").text(&Text::new(&outside.join(", "))));
    }
    if show_forecast && !acct.forecast.is_empty() {
        let items: Vec<String> = acct
            .forecast
            .iter()
            .filter_map(|(bucket, fc)| {
                let rate = fc.rate_per_hour.map(|r| format!("{:.1}%/h", r * 100.0));
                let cap = fc
                    .reaches_threshold_at
                    .filter(|ts| ts.unix_millis() > now_ms)
                    .map(|ts| format!("cap in {}", Span(ts.unix_millis() - now_ms)));
                match (rate, cap) {
                    (Some(r), Some(c)) => Some(format!("{bucket} {r}, {c}")),
                    (Some(r), None) => Some(format!("{bucket} {r}")),
                    (None, Some(c)) => Some(format!("{bucket} {c}")),
                    (None, None) => None,
                }
            })
            .collect();
        if !items.is_empty() {
            context.print(&Line::of("  forecast: ").text(&Text::new(&items.join("  |  "))));
        }
    }
}

fn fmt_bucket(b: &Bucket, now_ms: i64) -> String {
    let pct = Percent(Some(b.used));
    match b.resets_at {
        Some(ts) if ts.unix_millis() > now_ms => {
            format!("{pct} ({})", Span(ts.unix_millis() - now_ms))
        }
        _ => format!("{pct}"),
    }
}

fn state_tag(acct: &AccountQuota) -> Option<&'static str> {
    if acct.disabled {
        return Some("disabled");
    }
    match acct.state {
        AccountState::Ok => None,
        AccountState::Resting { .. } => Some("resting"),
        AccountState::Error { .. } => Some("error"),
        AccountState::Unknown | _ => Some("unknown"),
    }
}

fn render_pool_totals(
    summary: &QuotaSummary,
    show_forecast: bool,
    now_ms: i64,
    context: &mut Context,
) {
    let mut parts = Vec::new();
    let fmt_pool = |label: &str, b: &tug_protocol::PoolBucket| {
        let noun = if b.known_accounts == 1 {
            "account"
        } else {
            "accounts"
        };
        format!(
            "{label} {} used ({} {noun}, weight {:.0})",
            Percent(Some(b.used)),
            b.known_accounts,
            b.capacity_weight
        )
    };
    if let Some(b) = summary.pool.five_hour.as_ref() {
        parts.push(fmt_pool("5h", b));
    }
    if let Some(b) = summary.pool.weekly.as_ref() {
        parts.push(fmt_pool("7d", b));
    }
    if !parts.is_empty() {
        context.print(&Line::new());
        context.print(&Line::of("Pool: ").text(&Text::new(&parts.join("  |  "))));
    }
    if let Some(ff) = &summary.fleet_forecast {
        context.print(
            &Line::of("Fleet forecast: ").text(&Text::new(&fleet_forecast_summary(ff, now_ms))),
        );
    } else if show_forecast && summary.fleet_timeline.is_none() {
        context.print(&Line::of(
            "Fleet forecast: not enough quota history yet (needs 48h of samples).",
        ));
    }
    if show_forecast && let Some(tl) = &summary.fleet_timeline {
        render_timeline(tl, now_ms, context);
    }
    if !summary.unknown_tiers.is_empty() {
        context.print(
            &Line::of("Note: ")
                .shown(summary.unknown_tiers.len())
                .word(" account(s) have unmapped plan weights and are excluded from pool totals."),
        );
    }
}

fn render_timeline(tl: &FleetTimeline, now_ms: i64, context: &mut Context) {
    let fmt_outages = |outages: &[tug_protocol::Outage]| -> String {
        if outages.is_empty() {
            return "none".to_owned();
        }
        outages
            .iter()
            .map(|o| {
                let start = Span((o.from.unix_millis() - now_ms).max(0));
                match o.to {
                    Some(end) => {
                        let dur = Span((end.unix_millis() - o.from.unix_millis()).max(0));
                        format!("in {start} for {dur}")
                    }
                    None => format!("in {start} (open)"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    context.print(&Line::of("7d outages (1.0x): ").text(&Text::new(&fmt_outages(&tl.outages))));
    let label = format!("7d outages ({:.2}x)", tl.busier.load_factor);
    context.print(
        &Line::of("")
            .text(&Text::new(&label))
            .word(": ")
            .text(&Text::new(&fmt_outages(&tl.busier.outages))),
    );
}
