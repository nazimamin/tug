//! `tug events [--follow] [--after ID] [--json]`: replays or follows server
//! events over the Unix socket SSE stream (`GET /v1/events`).
//!
//! With `--json`, emits one compact JSON object per line (NDJSON) for
//! downstream scripts and automation consumers.

use serde::Serialize;
use tokio::signal::unix::{SignalKind, signal};
use tug_client::{Frame, StreamItem};
use tug_protocol::{Event, EventKind, Provider, Text};

use crate::cli::EventsArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

#[derive(Debug, Serialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum NdjsonLine<'a> {
    Reset,
    Hello { run: &'a Text, last_event: &'a Text },
    Event(&'a Event),
}

/// Runs `tug events`.
pub(crate) async fn run(args: &EventsArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    if args.follow {
        run_follow(&client, args, context).await
    } else {
        run_once(&client, args, context).await
    }
}

async fn run_once(
    client: &tug_client::Client,
    args: &EventsArgs,
    context: &mut Context,
) -> Result<Exit, Error> {
    let mut events = client.events(args.after.as_deref()).await?;
    let mut target_seq: Option<u64> = None;
    let mut target_run: Option<String> = None;
    while let Some(frame) = events.next().await? {
        emit_frame(&frame, args.json, context)?;
        match frame {
            Frame::Hello(hello) => {
                if let Some((run, seq)) = parse_id(hello.last_event.as_str()) {
                    target_run = Some(run.to_owned());
                    target_seq = Some(seq);
                    // Nothing left to replay if caller did not pass `--after`, or
                    // if caller is already caught up to `hello.last_event`.
                    let caught_up = args
                        .after
                        .as_deref()
                        .and_then(parse_id)
                        .is_none_or(|(arun, aseq)| arun == run && aseq >= seq);
                    if caught_up {
                        break;
                    }
                } else {
                    break;
                }
            }
            Frame::Event(ev) => {
                if let (Some(run), Some(end)) = (target_run.as_deref(), target_seq)
                    && let Some((erun, eseq)) = parse_id(ev.id.as_str())
                    && erun == run
                    && eseq >= end
                {
                    break;
                }
            }
            Frame::Reset | _ => {}
        }
    }
    Ok(Exit::SUCCESS)
}

async fn run_follow(
    client: &tug_client::Client,
    args: &EventsArgs,
    context: &mut Context,
) -> Result<Exit, Error> {
    // Verify the server is reachable up front so `--follow` with the server
    // down still returns exit 3 consistently.
    client.server().await?;
    let mut stream = client.event_stream(args.after.clone());
    let mut sigint = signal(SignalKind::interrupt()).ok();
    let mut sigterm = signal(SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            _ = recv_signal(&mut sigint) => break,
            _ = recv_signal(&mut sigterm) => break,
            item = stream.next() => match item {
                StreamItem::Frame(frame) => emit_frame(&frame, args.json, context)?,
                StreamItem::Disconnected if !args.json => {
                    context.say(&Line::of("tug: event stream disconnected; reconnecting..."));
                }
                StreamItem::Reconnected if !args.json => {
                    context.say(&Line::of("tug: event stream reconnected"));
                }
                StreamItem::Disconnected | StreamItem::Reconnected | _ => {}
            }
        }
    }
    Ok(Exit::SUCCESS)
}

async fn recv_signal(sig: &mut Option<tokio::signal::unix::Signal>) {
    match sig.as_mut() {
        Some(s) => {
            let _ = s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

fn emit_frame(frame: &Frame, as_json: bool, context: &mut Context) -> Result<(), Error> {
    if as_json {
        let payload = match frame {
            Frame::Reset => NdjsonLine::Reset,
            Frame::Hello(hello) => NdjsonLine::Hello {
                run: &hello.run,
                last_event: &hello.last_event,
            },
            Frame::Event(ev) => NdjsonLine::Event(ev),
            _ => return Ok(()),
        };
        let compact = serde_json::to_string(&payload).map_err(Error::Json)?;
        context.print(&Line::of("").text(&Text::new(&compact)));
        return Ok(());
    }
    match frame {
        Frame::Reset => context.print(&Line::of("reset  cursor stale or server restarted")),
        Frame::Hello(hello) => context.print(
            &Line::of("hello  run=")
                .text(&hello.run)
                .word(" last_event=")
                .text(&hello.last_event),
        ),
        Frame::Event(ev) => context.print(&format_event_line(ev)),
        _ => {}
    }
    Ok(())
}

fn format_event_line(ev: &Event) -> Line {
    let ms = ev.at.unix_millis();
    let secs = ms.div_euclid(1_000).rem_euclid(86_400);
    let ts = format!(
        "{:02}:{:02}:{:02}",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    );
    let summary = summarize_kind(&ev.kind);
    Line::of("")
        .text(&Text::new(&ts))
        .word("  ")
        .text(&ev.id)
        .word("  ")
        .text(&Text::new(&summary))
}

fn summarize_kind(kind: &EventKind) -> String {
    if let Some(rich) = summarize_request_or_pool(kind) {
        return rich;
    }
    if let Some(rich) = summarize_account_or_settings(kind) {
        return rich;
    }
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_owned))
        .unwrap_or_else(|| "event".to_owned())
}

fn summarize_request_or_pool(kind: &EventKind) -> Option<String> {
    if let EventKind::RequestStarted {
        flight_id,
        provider,
        account,
        model,
        ..
    } = kind
    {
        return Some(format!(
            "request.started flight={flight_id} {} acct=#{account} model={}",
            provider_word(*provider),
            model.as_ref().map_or("-", Text::as_str)
        ));
    }
    if let EventKind::RequestFinished {
        flight_id,
        provider,
        account,
        status,
        duration_ms,
        ..
    } = kind
    {
        return Some(format!(
            "request.finished flight={flight_id} {} acct={} status={status} {duration_ms}ms",
            provider_word(*provider),
            account.map_or_else(|| "-".to_owned(), |id| format!("#{id}")),
        ));
    }
    if let EventKind::Moved {
        provider, from, to, ..
    } = kind
    {
        return Some(match from {
            Some(prev) => format!(
                "pool.moved {} acct#{prev} -> acct#{to}",
                provider_word(*provider)
            ),
            None => format!("pool.moved {} -> acct#{to}", provider_word(*provider)),
        });
    }
    if let EventKind::ExtraUsageEntered {
        account,
        tier,
        hop,
        model,
    } = kind
    {
        return Some(format!(
            "pool.extra_usage_entered acct#{account} tier={}{}",
            tier.as_str(),
            model.as_ref().map_or_else(
                || if *hop {
                    " (hop)".to_owned()
                } else {
                    String::new()
                },
                |m| format!(" model={m}")
            )
        ));
    }
    if let EventKind::ExtraUsageLeft {
        account,
        tier,
        model,
    } = kind
    {
        return Some(format!(
            "pool.extra_usage_left acct#{account} tier={}{}",
            tier.as_str(),
            model
                .as_ref()
                .map_or_else(String::new, |m| format!(" model={m}"))
        ));
    }
    None
}

fn summarize_account_or_settings(kind: &EventKind) -> Option<String> {
    if let EventKind::Switched { account } = kind {
        return Some(format!("account.switched acct#{account}"));
    }
    if let EventKind::Errored { account, code } = kind {
        return Some(format!("account.errored acct#{account} {code:?}"));
    }
    if let EventKind::Recovered { account } = kind {
        return Some(format!("account.recovered acct#{account}"));
    }
    if let EventKind::ModelDenied { account, model, .. } = kind {
        return Some(format!("account.model_denied acct#{account} {model}"));
    }
    if let EventKind::CredentialRejected { account, count, .. } = kind {
        return Some(format!(
            "account.credential_rejected acct#{account} count={count}"
        ));
    }
    if let EventKind::RoutingFailed { account, .. } = kind {
        return Some(format!("account.routing_failed acct#{account}"));
    }
    if matches!(kind, EventKind::Reloaded) {
        return Some("settings.reloaded".to_owned());
    }
    if matches!(kind, EventKind::ReloadRefused) {
        return Some("settings.reload_refused".to_owned());
    }
    if let EventKind::ProbeFinished { ok, failed } = kind {
        return Some(format!("probe.finished ok={ok} failed={failed}"));
    }
    if let EventKind::SubscriptionLost { account, plan } = kind {
        return Some(format!("account.subscription_lost acct#{account} {plan}"));
    }
    if let EventKind::SubscriptionRestored { account, plan } = kind {
        return Some(format!(
            "account.subscription_restored acct#{account} {plan}"
        ));
    }
    if let EventKind::SpendEnabled { account } = kind {
        return Some(format!("account.spend_enabled acct#{account}"));
    }
    if let EventKind::SpendStarted { account } = kind {
        return Some(format!("account.spend_started acct#{account}"));
    }
    if let EventKind::FamilyQuotaConfirmed { account, bucket } = kind {
        return Some(format!(
            "account.family_quota_confirmed acct#{account} {}",
            bucket.as_str()
        ));
    }
    None
}

fn provider_word(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "anthropic",
        Provider::Codex => "codex",
        Provider::Unknown | _ => "other",
    }
}

fn parse_id(id: &str) -> Option<(&str, u64)> {
    let (run, seq) = id.split_once(':')?;
    if run.is_empty() {
        return None;
    }
    Some((run, seq.parse().ok()?))
}
