//! `GET /v1/usage` wire shape and `Debug` redaction of account labels.

use tug_protocol::{UsageGroupBy, UsageRow, UsageSummary, UsageTotals, UsageWindow};

use crate::{EMAIL, Reply, reply, shape};

pub fn summary() -> UsageSummary {
    UsageSummary {
        group_by: UsageGroupBy::Account,
        window: UsageWindow::SevenDay,
        totals: UsageTotals {
            requests: 4,
            tokens: 2400,
            input: 1200,
            output: 600,
            cache_read: 400,
            cache_creation: 200,
            cost_micro: 18_500,
            unpriced_requests: 0,
        },
        rows: vec![UsageRow {
            key: "1795858200001".into(),
            label: Some("work".into()),
            totals: UsageTotals {
                requests: 4,
                tokens: 2400,
                input: 1200,
                output: 600,
                cache_read: 400,
                cache_creation: 200,
                cost_micro: 18_500,
                unpriced_requests: 0,
            },
        }],
        next_cursor: None,
    }
}

pub fn shapes() {
    shape(
        &summary(),
        r#"{
  "group_by": "account",
  "window": "7d",
  "totals": {
    "requests": 4,
    "tokens": 2400,
    "input": 1200,
    "output": 600,
    "cache_read": 400,
    "cache_creation": 200,
    "cost_micro": 18500,
    "unpriced_requests": 0
  },
  "rows": [
    {
      "key": "1795858200001",
      "label": "work",
      "totals": {
        "requests": 4,
        "tokens": 2400,
        "input": 1200,
        "output": 600,
        "cache_read": 400,
        "cache_creation": 200,
        "cost_micro": 18500,
        "unpriced_requests": 0
      }
    }
  ],
  "next_cursor": null
}"#,
    );

    let redacted = UsageRow {
        key: "1".into(),
        label: Some(EMAIL.into()),
        totals: UsageTotals::default(),
    };
    let debug = format!("{redacted:?}");
    assert!(
        debug.contains("[redacted]") && !debug.contains(EMAIL),
        "{debug}"
    );
}

pub fn replies() -> Vec<Reply> {
    vec![reply("usage_summary", &summary())]
}
