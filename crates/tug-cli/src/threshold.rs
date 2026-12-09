//! `tug threshold`: shows the pool's switch threshold, or sets it whole or one
//! entry of its table at a time.

use tug_client::Error as ClientError;
use tug_config::{Edit, ThresholdEdit};
use tug_domain::{Bucket, Ratio};
use tug_protocol::{SettingsChanged, SettingsEdit, Text, ThresholdKey, Thresholds};

use crate::cli::ThresholdArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::Percent;
use crate::out::Line;
use crate::server;
use crate::settings::{self, KEYS};

/// What the arguments ask for.
#[derive(Debug, Clone, PartialEq)]
enum Request {
    /// No argument: the table.
    Show,
    /// One number for every bucket: the ratio.
    Whole(f64),
    /// Entries of the table, each set to a ratio or dropped with `None`.
    Entries(Vec<(Key, Option<f64>)>),
}

/// An entry of the table: its key, on the wire, and its bucket.
type Key = (&'static str, ThresholdKey, Option<Bucket>);

/// `tug threshold` with `args`, in `context`.
pub(crate) async fn run(args: &ThresholdArgs, context: &mut Context) -> Result<Exit, Error> {
    // The arguments are read before anything is sent, so a form the command
    // does not take changes nothing.
    let request = read_args(args)?;
    let client = server::client(context)?;
    if request == Request::Show {
        let settings = match client.settings().await {
            Ok(settings) => settings,
            Err(ClientError::NotRunning) => {
                settings::settings_of(&settings::read_file(context).await?)
            }
            Err(error) => return Err(error.into()),
        };
        if args.json {
            context.print_json(&settings)?;
        } else {
            for line in table(&settings.pool.switch_threshold) {
                context.print(&line);
            }
            context.print(&Line::of(
                "Set with: tug threshold <1-100>   for example: tug threshold 90",
            ));
            context.print(&Line::of(
                "For one bucket: tug threshold unified7d=90   (=default drops it again)",
            ));
        }
        return Ok(Exit::SUCCESS);
    }
    let changed = set(&client, &request, context).await?;
    if args.json {
        context.print_json(&changed)?;
    } else if let Request::Whole(_) = request {
        if !changed.dropped.is_empty() {
            let keys = changed.dropped.iter().map(|key| {
                Line::of(settings::key_word(*key).unwrap_or("an entry this tug does not know"))
            });
            context.print(
                &Line::of("Dropped the per-bucket thresholds (")
                    .then(Line::join(keys, ", "))
                    .word("): one number governs every bucket."),
            );
        }
        let set = changed
            .settings
            .pool
            .switch_threshold
            .get(ThresholdKey::Default);
        context.print(
            &Line::of("Switch threshold set to ")
                .shown(Percent(set))
                .word("."),
        );
    } else {
        for line in table(&changed.settings.pool.switch_threshold) {
            context.print(&line);
        }
    }
    Ok(Exit::SUCCESS)
}

/// Makes the change through the server, or in the file with the server
/// down.
async fn set(
    client: &tug_client::Client,
    request: &Request,
    context: &mut Context,
) -> Result<SettingsChanged, Error> {
    let (wire, file) = edits(request)?;
    match settings::on_server(client, &wire).await {
        Err(error) if server::is_down(&error) => {
            let (before, after) = settings::on_file(context, file).await?;
            // A whole number takes the table out, and says which entries
            // went, as the server's reply does.
            let dropped = match request {
                Request::Whole(_) => {
                    let thresholds = before.config().pool().thresholds();
                    KEYS.iter()
                        .filter(|(_, _, bucket)| {
                            bucket.is_some_and(|bucket| thresholds.own(bucket).is_some())
                        })
                        .map(|(_, key, _)| *key)
                        .collect()
                }
                Request::Show | Request::Entries(_) => Vec::new(),
            };
            Ok(settings::changed_on_file(&after, dropped))
        }
        answered => answered,
    }
}

/// The table: the default, then each entry the table has.
fn table(thresholds: &Thresholds) -> Vec<Line> {
    let default = thresholds.get(ThresholdKey::Default);
    let mut lines = vec![Line::of("Switch threshold: ").shown(Percent(default))];
    for (key, ratio) in settings::entries(thresholds) {
        lines.push(
            Line::of("  ")
                .word(key)
                .word(": ")
                .shown(Percent(Some(ratio))),
        );
    }
    lines
}

/// Why `tug threshold`'s arguments are not a form it takes. Each is wrong
/// usage, and nothing is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Usage {
    /// A value that is not a percent from 1 to 100.
    NotAPercent(Text),
    /// More than one number, or numbers and pairs together.
    Form,
    /// A key the table does not have.
    UnknownKey(Text),
    /// `default=default`.
    DefaultDropped,
}

impl Usage {
    /// Wrong usage, exit 2.
    pub(crate) fn exit(&self) -> Exit {
        Exit::USAGE
    }

    /// The reason the arguments were refused, then the usage of the command.
    /// The proxy prints its usage for each of these.
    pub(crate) fn lines(&self) -> Vec<Line> {
        let reason = match self {
            Usage::NotAPercent(value) => {
                Line::of("tug: a threshold is a percent from 1 to 100, not \"")
                    .text(value)
                    .word("\"")
            }
            Usage::Form => Line::of(
                "tug: give one percent, or one or more <key>=<percent> pairs, but not both",
            ),
            Usage::UnknownKey(key) => Line::of("tug: unknown quota bucket \"").text(key).word(
                "\": expected one of default, unified5h, unified7d, unified7d_sonnet, \
                 unified7d_fable, tokens, requests",
            ),
            Usage::DefaultDropped => {
                Line::of("tug: the default threshold is the fallback: set it to a number")
            }
        };
        vec![
            reason,
            Line::of("Usage: tug threshold                       show the thresholds"),
            Line::of("       tug threshold <1-100>               one number for every bucket"),
            Line::of("       tug threshold <key>=<1-100|default>...   one entry of the table each"),
        ]
    }
}

/// Combines positional values with `--tokens` / `--requests` flags.
fn read_args(args: &ThresholdArgs) -> Result<Request, Error> {
    if args.tokens.is_none() && args.requests.is_none() {
        return read(&args.values);
    }
    let mut pairs = args.values.clone();
    if let Some(tokens) = &args.tokens {
        pairs.push(format!("tokens={tokens}"));
    }
    if let Some(requests) = &args.requests {
        pairs.push(format!("requests={requests}"));
    }
    read(&pairs)
}

/// What the arguments ask for. Every argument is a `<key>=<value>` pair, or
/// there is one number.
fn read(values: &[String]) -> Result<Request, Error> {
    let usage = |usage| Err(Error::Threshold(usage));
    let pairs = values.iter().filter(|value| value.contains('=')).count();
    match (values, pairs) {
        ([], _) => Ok(Request::Show),
        ([value], 0) => Ok(Request::Whole(ratio(value)?)),
        (_, 0) => usage(Usage::Form),
        (_, pairs) if pairs != values.len() => usage(Usage::Form),
        (pairs, _) => pairs
            .iter()
            .map(|pair| entry(pair))
            .collect::<Result<_, _>>()
            .map(Request::Entries),
    }
}

/// One `<key>=<percent>` or `<key>=default` pair.
fn entry(pair: &str) -> Result<(Key, Option<f64>), Error> {
    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
    let Some(found) = KEYS.iter().find(|(word, _, _)| *word == key) else {
        return Err(Error::Threshold(Usage::UnknownKey(Text::new(key))));
    };
    match (value, found.2) {
        ("default", None) => Err(Error::Threshold(Usage::DefaultDropped)),
        ("default", Some(_)) => Ok((*found, None)),
        (value, _) => Ok((*found, Some(ratio(value)?))),
    }
}

/// A percent from 1 to 100 as a ratio, with its tenths kept: `round(percent ×
/// 10) / 1000`.
fn ratio(value: &str) -> Result<f64, Error> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|percent| percent.is_finite() && (1.0..=100.0).contains(percent))
        .map(|percent| (percent * 10.0).round() / 1000.0)
        .ok_or_else(|| Error::Threshold(Usage::NotAPercent(Text::new(value))))
}

/// The edits on the wire, and the same edits of the file for a server that
/// is not running.
fn edits(request: &Request) -> Result<(Vec<SettingsEdit>, Vec<Edit>), Error> {
    let checked = |ratio: f64| {
        Ratio::new(ratio)
            .map_err(|_| Error::Threshold(Usage::NotAPercent(Text::new(&ratio.to_string()))))
    };
    match request {
        Request::Show => Ok((Vec::new(), Vec::new())),
        Request::Whole(ratio) => Ok((
            vec![SettingsEdit::SwitchThreshold { ratio: *ratio }],
            vec![Edit::PoolThreshold(ThresholdEdit::Whole(checked(*ratio)?))],
        )),
        Request::Entries(entries) => {
            let mut wire = Vec::new();
            let mut file = Vec::new();
            for ((_, key, bucket), ratio) in entries {
                let (on_wire, in_file) = match (ratio, bucket) {
                    (Some(ratio), _) => (
                        SettingsEdit::SwitchThresholdEntry {
                            key: *key,
                            ratio: *ratio,
                        },
                        ThresholdEdit::Entry(file_key(*bucket), checked(*ratio)?),
                    ),
                    (None, Some(bucket)) => (
                        SettingsEdit::SwitchThresholdDrop { key: *key },
                        ThresholdEdit::Drop(*bucket),
                    ),
                    // `read` refuses `default=default` before this.
                    (None, None) => return Err(Error::Threshold(Usage::DefaultDropped)),
                };
                wire.push(on_wire);
                file.push(Edit::PoolThreshold(in_file));
            }
            Ok((wire, file))
        }
    }
}

fn file_key(bucket: Option<Bucket>) -> tug_config::ThresholdKey {
    bucket.map_or(
        tug_config::ThresholdKey::Default,
        tug_config::ThresholdKey::Bucket,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_percent_is_read_as_a_ratio_with_its_tenths_and_out_of_range_is_refused() {
        // Percentages from 1 to 100 convert to ratios in 0.01..=1.00.
        for (value, ratio) in [
            ("98.5", 0.985),
            ("90", 0.9),
            (" 1 ", 0.01),
            ("100", 1.0),
            ("99.95", 1.0),
        ] {
            assert_eq!(
                read(&strings(&[value])).unwrap(),
                Request::Whole(ratio),
                "{value}"
            );
        }
        for value in ["0", "101", "abc", "", "0.9", "NaN", "inf"] {
            assert!(
                matches!(
                    read(&strings(&[value])),
                    Err(Error::Threshold(Usage::NotAPercent(_)))
                ),
                "{value}"
            );
        }
    }
}
