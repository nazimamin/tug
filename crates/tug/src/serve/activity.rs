//! `--activity-log FILE` for `tug serve`: append-only `0600` plain text
//! activity log (`HH:MM:SS <line>`).
//!
//! No token, key, email address, account name or message text is written:
//! accounts are named by their numeric ID (`acct#<id>`), and every formatted
//! line passes through [`Text::new`] so no crafted value can inject a second
//! log line or control sequence.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use tokio::sync::broadcast::error::RecvError;
use tug_core::{Core, Event, Provider, Time};
use tug_domain::Event as PoolEvent;
use tug_protocol::Text;

use super::TaskGroup;
use crate::error::Error;

const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

/// Opens `path` append-only with `0600` permissions (creating missing parent
/// directories at `0700` and tightening an existing file to `0600`).
///
/// # Errors
///
/// [`Error::ActivityLog`] if the parent directory or file cannot be created,
/// opened, or chmodded.
pub(crate) fn open(path: &Path) -> Result<File, Error> {
    open_file(path).map_err(|source| Error::ActivityLog {
        path: path.to_owned(),
        source,
    })
}

/// Starts the subscriber task writing sanitized lines to `file`.
pub(crate) fn spawn(core: &Core, file: File) -> TaskGroup {
    let task = TaskGroup::default();
    let (_, mut rx) = core.subscribe();
    let stop = task.stop.clone();
    task.tasks.spawn(async move {
        let mut file = file;
        loop {
            let stamped = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                received = rx.recv() => match received {
                    Ok(stamped) => stamped,
                    Err(RecvError::Lagged(skipped)) => {
                        let line = format_raw_line(
                            tug_core::system_time()(),
                            &format!("activity log lagged ({skipped} events skipped)"),
                        );
                        let _ = write_line(&mut file, &line);
                        continue;
                    }
                    Err(RecvError::Closed) => break,
                }
            };
            if let Some(body) = format_event(&stamped.event) {
                let line = format_raw_line(stamped.at, &body);
                let _ = write_line(&mut file, &line);
            }
        }
        let _ = file.flush();
    });
    task
}

fn open_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(FILE_MODE)
        .open(path)?;
    fs::set_permissions(path, Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

fn write_line(file: &mut File, line: &str) -> io::Result<()> {
    file.write_all(line.as_bytes())?;
    file.flush()
}

/// Formats one timestamped activity log line (`HH:MM:SS  <safe>\n`, UTC).
pub(crate) fn format_raw_line(at: Time, message: &str) -> String {
    let total_secs = at.as_millis().div_euclid(1_000).rem_euclid(86_400);
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    let safe = Text::new(message);
    format!("{hours:02}:{minutes:02}:{seconds:02}  {safe}\n")
}

/// Formats a core event into an activity-log message, or `None` when the event
/// is internal or noisy.
pub(crate) fn format_event(event: &Event) -> Option<String> {
    match event {
        Event::RequestFinished {
            provider,
            account,
            session,
            model,
            effort,
            method,
            path,
            pinned,
            status,
            error_type,
            cache_read_tokens,
            cache_write_tokens,
            duration_ms,
            ..
        } => Some(format_request_finished(
            *provider,
            *account,
            session.as_ref().map(|s| s.as_str()),
            model.as_ref().map(|m| m.as_str()),
            effort.as_ref().map(|e| e.as_str()),
            method.as_ref().map(|m| m.as_str()),
            path.as_ref().map(|p| p.as_str()),
            *pinned,
            *status,
            error_type.as_ref().map(|e| e.as_str()),
            *cache_read_tokens,
            *cache_write_tokens,
            *duration_ms,
        )),
        Event::Pool(pool) => format_pool_event(pool),
        Event::Reloaded => Some("config reloaded".to_owned()),
        Event::ReloadRefused => Some("config reload refused (kept previous settings)".to_owned()),
        Event::LoginRenewed { account } => Some(format!("token renewed for acct#{account}")),
        Event::LoginReplaced { account } => Some(format!("login updated for acct#{account}")),
        Event::ProbeFinished { ok, failed } => {
            Some(format!("quota probe finished ({ok} ok, {failed} failed)"))
        }
        Event::WarmupFinished {
            warmed,
            failed,
            skipped,
        } => Some(format!(
            "keep-warm finished ({warmed} warmed, {failed} failed, {skipped} skipped)"
        )),
        Event::ResetRedeemed {
            account,
            provider,
            manual,
        } => {
            let tag = match provider {
                Provider::Anthropic => "claude",
                Provider::Codex => "codex",
            };
            let how = if *manual { "manual" } else { "auto" };
            Some(format!("[{tag}] reset redeemed ({how}) for acct#{account}"))
        }
        Event::ServerDraining { in_flight } => {
            Some(format!("proxy draining ({in_flight} in flight)"))
        }
        Event::ServerDrainLifted => Some("proxy drain lifted".to_owned()),
        Event::RequestStarted { .. }
        | Event::UsageRecorded { .. }
        | Event::SessionSeen { .. }
        | Event::SessionTitled { .. }
        | Event::LaunchRegistered { .. }
        | Event::LaunchEnded { .. }
        | Event::UnknownLaunchToken
        | Event::CredentialNotSaved { .. }
        | Event::RenewalHeld { .. }
        | Event::LoginLapsing { .. }
        | Event::RestartNeeded { .. }
        | Event::SignInStarted { .. }
        | Event::SignInEnded { .. } => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn format_request_finished(
    provider: Provider,
    account: Option<tug_domain::AccountId>,
    session: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    method: Option<&str>,
    path: Option<&str>,
    pinned: bool,
    status: u16,
    error_type: Option<&str>,
    cache_read: u64,
    cache_write: u64,
    duration_ms: u64,
) -> String {
    let mut out = String::new();
    let tag = match provider {
        Provider::Anthropic => "claude",
        Provider::Codex => "codex",
    };
    let _ = write!(out, "[{tag}] ");
    if let Some(sid) = session {
        let prefix: String = sid.chars().take(6).collect();
        let _ = write!(out, "{prefix} ");
    }
    let _ = write!(out, "{} {}", method.unwrap_or("POST"), path.unwrap_or("/"));
    if let Some(model) = model {
        if let Some(effort) = effort {
            let short_effort: String = effort.chars().take(16).collect();
            let _ = write!(out, " ({model}·{short_effort})");
        } else {
            let _ = write!(out, " ({model})");
        }
    }
    match account {
        Some(id) => {
            let _ = write!(out, " -> acct#{id}");
        }
        None => out.push_str(" -> ?"),
    }
    if pinned {
        out.push_str(" [pin]");
    }
    let secs = (duration_ms as f64) / 1000.0;
    match error_type {
        Some(err) => {
            let _ = write!(out, " ({status} {err}, {secs:.1}s)");
        }
        None => {
            let _ = write!(out, " ({status}, {secs:.1}s)");
        }
    }
    if cache_read > 0 || cache_write > 0 {
        let _ = write!(out, " cache={cache_read}r/{cache_write}w");
    }
    out
}

fn format_pool_event(event: &PoolEvent) -> Option<String> {
    match event {
        PoolEvent::Moved {
            provider, from, to, ..
        } => {
            let tag = match provider {
                Provider::Anthropic => "claude",
                Provider::Codex => "codex",
            };
            match from {
                Some(prev) => Some(format!("[{tag}] rotated acct#{prev} -> acct#{to}")),
                None => Some(format!("[{tag}] active acct#{to}")),
            }
        }
        PoolEvent::Switched { account } => Some(format!("switched to acct#{account}")),
        PoolEvent::Errored { account, code } => Some(format!("acct#{account} errored ({code:?})")),
        PoolEvent::Recovered { account } => Some(format!("acct#{account} recovered")),
        PoolEvent::ModelDenied { account, model, .. } => {
            Some(format!("acct#{account} denied model {model}"))
        }
        PoolEvent::CredentialRejected { account, count, .. } => {
            Some(format!("acct#{account} API key rejected (401 #{count})"))
        }
        PoolEvent::RoutingFailed { account, .. } => {
            Some(format!("acct#{account} routing proxy unreachable"))
        }
        PoolEvent::SubscriptionLost { account, plan } => {
            Some(format!("acct#{account} {plan} subscription not detected"))
        }
        PoolEvent::SubscriptionRestored { account, plan } => {
            Some(format!("acct#{account} {plan} subscription restored"))
        }
        PoolEvent::SpendStarted { account } => {
            Some(format!("acct#{account} paid overage spend started"))
        }
        PoolEvent::ExtraUsageEntered { account, tier, .. } => {
            Some(format!("acct#{account} entered extra usage ({tier:?})"))
        }
        PoolEvent::ExtraUsageLeft { account, tier, .. } => {
            Some(format!("acct#{account} left extra usage ({tier:?})"))
        }
        PoolEvent::WindowReset { .. }
        | PoolEvent::ReadingStale { .. }
        | PoolEvent::VerdictStale { .. }
        | PoolEvent::Resting { .. }
        | PoolEvent::Paused { .. }
        | PoolEvent::RestEnded { .. }
        | PoolEvent::EntitlementDenied { .. }
        | PoolEvent::EntitlementCleared { .. }
        | PoolEvent::BillingRefused { .. }
        | PoolEvent::CreditsHeld { .. }
        | PoolEvent::CreditsHoldEnded { .. }
        | PoolEvent::ModelDenialCleared { .. }
        | PoolEvent::ModelDenialsCleared { .. }
        | PoolEvent::SpendEnabled { .. }
        | PoolEvent::FamilyQuotaConfirmed { .. }
        | PoolEvent::Added { .. }
        | PoolEvent::Removed { .. }
        | PoolEvent::Renamed { .. }
        | PoolEvent::Enabled { .. }
        | PoolEvent::Disabled { .. }
        | PoolEvent::PriorityChanged { .. }
        | PoolEvent::ChoiceReleased { .. }
        | PoolEvent::Diverted { .. }
        | PoolEvent::RecheckSent { .. }
        | PoolEvent::RoutedWithoutAdvisor { .. }
        | PoolEvent::NarrowingChanged { .. }
        | PoolEvent::Cordoned { .. }
        | PoolEvent::Uncordoned { .. }
        | PoolEvent::Released { .. }
        | PoolEvent::RuleAdded { .. }
        | PoolEvent::RuleUpdated { .. }
        | PoolEvent::RuleEnded { .. }
        | PoolEvent::ReservationReleased { .. }
        | PoolEvent::RestartNeeded { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn activity_log_opens_with_0600_and_sanitizes_control_characters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("activity.log");
        let mut file = open(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let at = Time::from_millis(3_661_000); // 01:01:01 UTC
        let line = format_raw_line(at, "ok\nforged\x1b[31m");
        assert_eq!(line.matches('\n').count(), 1);
        assert!(!line.contains('\x1b'));
        assert!(line.starts_with("01:01:01  "));
        write_line(&mut file, &line).unwrap();
    }

    #[test]
    fn request_finished_formats_claude_and_codex_without_secrets() {
        let line = format_request_finished(
            Provider::Codex,
            Some(tug_domain::AccountId::from(2)),
            Some("abcdef123456"),
            Some("gpt-5.4"),
            Some("high"),
            Some("POST"),
            Some("/v1/responses"),
            true,
            200,
            None,
            120,
            30,
            1_250,
        );
        assert_eq!(
            line,
            "[codex] abcdef POST /v1/responses (gpt-5.4·high) -> acct#2 [pin] (200, 1.2s) cache=120r/30w"
        );
    }
}
