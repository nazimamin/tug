//! Diff formatting comparing a [`Replay`] against its golden [`Fixture`].

use std::fmt;

use crate::fixture::{BatchBound, Fixture, SavedLine};
use crate::replay::{Divergence, PartReplay, Replay};
use crate::table::{Row, Shape, call_label};

/// The first place a replay and a table differ.
#[derive(Debug, Clone, PartialEq)]
pub enum Difference {
    /// The two have a different number of parts.
    Parts {
        /// The run.
        run: String,
        /// How many parts the recorded table has.
        expected: usize,
        /// How many the replay has.
        domain: usize,
    },
    /// The domain sent a request where the recorded table did not, so the
    /// table had no answer to feed it and the part stopped.
    Diverged {
        /// The run.
        run: String,
        /// The part.
        part: String,
        /// Where and how.
        divergence: Divergence,
    },
    /// A line differs, or one side has a line the other does not.
    Line {
        /// The run.
        run: String,
        /// The part.
        part: String,
        /// The line's place in the part, from 1.
        line: usize,
        /// The recorded line.
        expected: Option<Box<Row>>,
        /// The domain's line.
        domain: Option<Box<Row>>,
    },
    /// A batch sent at once came to other bounds.
    Batch {
        /// The run.
        run: String,
        /// The part.
        part: String,
        /// The batch's place in the part, from 1.
        batch: usize,
        /// The recorded bounds.
        expected: Option<BatchBound>,
        /// The domain's bounds.
        domain: Option<BatchBound>,
    },
}

/// The first difference between `replay` and `fixture`, part by part: its
/// lines in order, then its batches.
pub(crate) fn first(replay: &Replay, fixture: &Fixture) -> Option<Difference> {
    let run = fixture.plan().run().as_str();
    let saved = fixture.parts();
    if saved.len() != replay.parts.len() {
        return Some(Difference::Parts {
            run: run.to_owned(),
            expected: saved.len(),
            domain: replay.parts.len(),
        });
    }
    saved.iter().zip(&replay.parts).find_map(|(part, played)| {
        lines(run, part.lines(), played).or_else(|| batches(run, part.batches(), played))
    })
}

/// The first line of a part that differs, or the divergence that stopped
/// the replay before it.
fn lines(run: &str, saved: &[SavedLine], played: &PartReplay) -> Option<Difference> {
    let longest = saved.len().max(played.rows.len());
    (0..longest).find_map(|index| {
        let expected = saved.get(index).map(SavedLine::row);
        let domain = played.rows.get(index);
        if expected == domain {
            return None;
        }
        if let (None, Some(divergence)) = (domain, &played.divergence) {
            return Some(Difference::Diverged {
                run: run.to_owned(),
                part: played.label.clone(),
                divergence: divergence.clone(),
            });
        }
        Some(Difference::Line {
            run: run.to_owned(),
            part: played.label.clone(),
            line: index + 1,
            expected: expected.cloned().map(Box::new),
            domain: domain.cloned().map(Box::new),
        })
    })
}

/// The first batch of a part whose bounds differ.
fn batches(run: &str, saved: &[BatchBound], played: &PartReplay) -> Option<Difference> {
    let longest = saved.len().max(played.batches.len());
    (0..longest).find_map(|index| {
        let expected = saved.get(index);
        let domain = played.batches.get(index);
        (expected != domain).then(|| Difference::Batch {
            run: run.to_owned(),
            part: played.label.clone(),
            batch: index + 1,
            expected: expected.cloned(),
            domain: domain.cloned(),
        })
    })
}

impl fmt::Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Difference::Parts {
                run,
                expected,
                domain,
            } => write!(
                f,
                "{run}: recorded table has {expected} parts, the replay {domain}"
            ),
            Difference::Diverged {
                run,
                part,
                divergence,
            } => write!(
                f,
                "{run}, part `{part}`, request {}, call {}: expected {}; the domain {}, \
                 and the table has no answer for that",
                divergence.request(),
                divergence.call(),
                divergence.expected(),
                divergence.domain()
            ),
            Difference::Line {
                run,
                part,
                line,
                expected,
                domain,
            } => write!(
                f,
                "{run}, part `{part}`, line {line}:\n  Expected: {}\n  Domain:   {}",
                described(expected.as_deref()),
                described(domain.as_deref())
            ),
            Difference::Batch {
                run,
                part,
                batch,
                expected,
                domain,
            } => write!(
                f,
                "{run}, part `{part}`, batch {batch}:\n  Expected: {}\n  Domain:   {}",
                bound(expected.as_ref()),
                bound(domain.as_ref())
            ),
        }
    }
}

/// A row for a reader: the request, the client's status and ending, each
/// call as `account:status`, and the error.
fn described(row: Option<&Row>) -> String {
    let Some(row) = row else {
        return "no line".to_owned();
    };
    let exchange = match row {
        Row::Request(exchange) => exchange,
        Row::CurrentAccount { account } => {
            let account = account.as_ref().map_or("none", |account| account.as_str());
            return format!("current account {account}");
        }
    };
    let shape = match exchange.shape() {
        Shape::Plain => String::new(),
        Shape::Advisor { model } => format!(" with advisor {model}"),
        Shape::ThreadCreate => " (thread create)".to_owned(),
        Shape::ThreadContinue { follows } => format!(" (continue after {follows})"),
    };
    let calls: Vec<String> = exchange.calls().iter().map(call_label).collect();
    let error = exchange.error().map_or_else(String::new, |error| {
        format!(
            ", error {} {:?}",
            error.kind().unwrap_or("(no type)"),
            error.details()
        )
    });
    format!(
        "request {} ({} {}{shape}): {} {:?}, calls [{}]{error}",
        exchange.number(),
        exchange.session(),
        exchange.model(),
        exchange.status(),
        exchange.ending(),
        calls.join(" ")
    )
}

/// A batch's bounds for a reader.
fn bound(bound: Option<&BatchBound>) -> String {
    bound.map_or_else(
        || "no batch".to_owned(),
        |bound| {
            format!(
                "{} of {} served, at most {:?} waiting for headers at once",
                bound.served(),
                bound.requests(),
                bound.most_waiting()
            )
        },
    )
}
