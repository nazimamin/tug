//! Per-client-key usage, custom usage dimensions, weekly USD spending limits,
//! and proxy drain state.

use tug_core::{
    ClientLimitView, ClientUsageRowView, ClientsUsageView, DimensionUsageView,
    DrainStatus as CoreDrainStatus, EventId, UsageCounters, WindowedUsage,
};
use tug_protocol::{
    ClientLimitStatus, ClientUsageCounters, ClientUsageRow, ClientUsageWindows, ClientsUsage,
    DrainReply, DrainStatus, Text, UsageDimensionTable,
};

use super::{optional_timestamp, timestamp};

/// Maps the core's [`CoreDrainStatus`] to [`DrainStatus`].
pub(crate) fn drain_status(status: CoreDrainStatus) -> DrainStatus {
    DrainStatus {
        draining: status.draining,
        since: optional_timestamp(status.since),
        in_flight: status.in_flight,
    }
}

/// Maps the core's drain result for `POST /v1/server/drain` and `undrain`.
pub(crate) fn drain_reply(status: CoreDrainStatus, last: EventId) -> DrainReply {
    DrainReply {
        drain: drain_status(status),
        last_event: Text::new(&last.to_string()),
    }
}

/// Maps one client's weekly USD spending limit status.
pub(crate) fn limit(view: &ClientLimitView) -> ClientLimitStatus {
    ClientLimitStatus {
        name: Text::new(&view.name),
        weekly_usd: view.weekly_usd,
        spent_usd: view.spent_usd,
        remaining_usd: view.remaining_usd,
        resets_at: timestamp(view.resets_at),
    }
}

/// Maps `GET /v1/clients`.
pub(crate) fn usage(view: &ClientsUsageView, last: EventId) -> ClientsUsage {
    ClientsUsage {
        clients: view.clients.iter().map(row).collect(),
        dimensions: view.dimensions.iter().map(dimension).collect(),
        limits: view.limits.iter().map(limit).collect(),
        last_event: Text::new(&last.to_string()),
    }
}

fn dimension(view: &DimensionUsageView) -> UsageDimensionTable {
    UsageDimensionTable {
        name: Text::new(&view.name),
        rows: view.rows.iter().map(row).collect(),
    }
}

fn row(view: &ClientUsageRowView) -> ClientUsageRow {
    ClientUsageRow {
        name: Text::new(&view.name),
        total: counters(view.total),
        last_used: optional_timestamp(view.last_used),
        windows: view.windows.map(windows),
    }
}

fn windows(view: WindowedUsage) -> ClientUsageWindows {
    ClientUsageWindows {
        five_hour: counters(view.five_hour),
        twenty_four_hour: counters(view.twenty_four_hour),
    }
}

fn counters(c: UsageCounters) -> ClientUsageCounters {
    ClientUsageCounters {
        requests: c.requests,
        connections: c.connections,
        input_tokens: c.input_tokens,
        output_tokens: c.output_tokens,
    }
}
