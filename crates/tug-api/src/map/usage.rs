//! Mapping between `tug-store` usage query types and `tug-protocol` wire types
//! (`GET /v1/usage` and `SessionDetail::persisted_usage`).

use tug_core::{AccountId, Core};
use tug_protocol::{
    ModelUsage, Text, UsageGroupBy, UsageRow, UsageSummary, UsageTotals, UsageWindow,
};
use tug_store::{ModelUsageRow, UsageBucketRow, UsageGroupBy as StoreGroupBy, UsagePage};

/// Converts `tug_store::UsageTotals` into wire [`UsageTotals`].
pub(crate) fn totals(t: tug_store::UsageTotals) -> UsageTotals {
    UsageTotals {
        requests: t.requests,
        tokens: t.tokens,
        input: t.input_tokens,
        output: t.output_tokens,
        cache_read: t.cache_read_tokens,
        cache_creation: t.cache_write_tokens,
        cost_micro: t.cost_micro,
        unpriced_requests: t.unpriced_requests,
    }
}

/// Converts a per-model persisted usage row for `GET /v1/sessions/{id}`.
pub(crate) fn model_usage(row: ModelUsageRow) -> ModelUsage {
    ModelUsage {
        model: Text::new(&row.model),
        totals: totals(row.totals),
    }
}

/// Converts a `StoreReader::usage_summary` page into wire [`UsageSummary`],
/// resolving account names from `core` when grouped by account.
pub(crate) fn summary(
    core: &Core,
    group_by: StoreGroupBy,
    window: UsageWindow,
    page: UsagePage,
) -> UsageSummary {
    let wire_group = match group_by {
        StoreGroupBy::Session => UsageGroupBy::Session,
        StoreGroupBy::Account => UsageGroupBy::Account,
        StoreGroupBy::Model => UsageGroupBy::Model,
        StoreGroupBy::Client => UsageGroupBy::Client,
    };
    let rows = page
        .rows
        .into_iter()
        .map(|row| bucket_row(core, group_by, row))
        .collect();
    UsageSummary {
        group_by: wire_group,
        window,
        totals: totals(page.totals),
        rows,
        next_cursor: page
            .next_cursor
            .map(|c| u64::try_from(c).unwrap_or(u64::MAX)),
    }
}

fn bucket_row(core: &Core, group_by: StoreGroupBy, row: UsageBucketRow) -> UsageRow {
    let label = if group_by == StoreGroupBy::Account {
        row.key
            .parse::<u64>()
            .ok()
            .and_then(|id| core.account(AccountId::from(id)))
            .map(|(view, _)| Text::new(view.account().name().as_str()))
    } else {
        None
    };
    UsageRow {
        key: Text::new(&row.key),
        label,
        totals: totals(row.totals),
    }
}
