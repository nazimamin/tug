//! `tug doctor [--json]`: checks config validity, state-folder permissions,
//! server reachability, local CA certificate status, and account health.
//!
//! Strictly obeys the consumer dependency rule: never depends on `tug-store`
//! or `tug-core`, inspecting Unix permissions directly on the state directory
//! and querying the running server through `tug-client`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::Serialize;
use tug_client::Error as ClientError;
use tug_config::ConfigFile;
use tug_protocol::{Account, AccountState, ServerState, Text};

use crate::cli::DoctorArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::millis;
use crate::out::Line;
use crate::server;

/// Refresh-token expiry warning threshold (5 days in milliseconds).
const LAPSE_WARN_MS: i64 = 5 * 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Serialize)]
struct Check {
    name: &'static str,
    status: CheckStatus,
    detail: Text,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    checks: Vec<Check>,
}

/// Runs `tug doctor`.
pub(crate) async fn run(args: &DoctorArgs, context: &mut Context) -> Result<Exit, Error> {
    let mut checks = Vec::new();
    checks.push(check_config(context));
    checks.push(check_state_dir(context));

    let now_ms = millis(context.now());
    let client = server::client(context)?;
    match client.server().await {
        Ok(srv) => {
            checks.push(Check {
                name: "server",
                status: CheckStatus::Ok,
                detail: Text::new(&format!(
                    "running v{} (api r{}, pid {}, proxy {})",
                    srv.version, srv.api_revision, srv.pid, srv.proxy.address
                )),
            });
            checks.push(check_ca(&srv, now_ms));
            checks.extend(check_server_health(&srv));
            match client.accounts().await {
                Ok(list) => checks.push(check_accounts(&list.accounts, now_ms)),
                Err(err) => checks.push(Check {
                    name: "accounts",
                    status: CheckStatus::Fail,
                    detail: Text::new(&format!("cannot list accounts: {err}")),
                }),
            }
        }
        Err(ClientError::NotRunning) => {
            checks.push(Check {
                name: "server",
                status: CheckStatus::Fail,
                detail: Text::new("not running (start with: tug serve)"),
            });
        }
        Err(err) => {
            checks.push(Check {
                name: "server",
                status: CheckStatus::Fail,
                detail: Text::new(&err.to_string()),
            });
        }
    }

    let ok = !checks.iter().any(|c| c.status == CheckStatus::Fail);
    let report = DoctorReport { ok, checks };
    if args.json {
        context.print_json(&report)?;
    } else {
        for check in &report.checks {
            let badge = match check.status {
                CheckStatus::Ok => "ok  ",
                CheckStatus::Warn => "warn",
                CheckStatus::Fail => "fail",
            };
            context.print(
                &Line::of("[")
                    .word(badge)
                    .word("] ")
                    .word(check.name)
                    .word(": ")
                    .text(&check.detail),
            );
        }
    }
    Ok(if ok { Exit::SUCCESS } else { Exit::FAILURE })
}

fn check_config(context: &Context) -> Check {
    let path = match server::config_path(context) {
        Ok(p) => p,
        Err(err) => {
            return Check {
                name: "config",
                status: CheckStatus::Fail,
                detail: Text::new(&format!("cannot resolve config path: {err:?}")),
            };
        }
    };
    let exists = path.exists();
    match ConfigFile::read(&path) {
        Ok(_) if exists => Check {
            name: "config",
            status: CheckStatus::Ok,
            detail: Text::new(&format!("valid ({})", path.display())),
        },
        Ok(_) => Check {
            name: "config",
            status: CheckStatus::Ok,
            detail: Text::new(&format!("not present; using defaults ({})", path.display())),
        },
        Err(err) => Check {
            name: "config",
            status: CheckStatus::Fail,
            detail: Text::new(&format!("{}: {err}", path.display())),
        },
    }
}

fn check_state_dir(context: &Context) -> Check {
    let dir = match server::state_dir(context) {
        Ok(d) => d,
        Err(_) => {
            return Check {
                name: "state_dir",
                status: CheckStatus::Fail,
                detail: Text::new("cannot resolve state directory (HOME / TUG_STATE_DIR unset)"),
            };
        }
    };
    if !dir.exists() {
        return Check {
            name: "state_dir",
            status: CheckStatus::Warn,
            detail: Text::new(&format!("does not exist yet ({})", dir.display())),
        };
    }
    match fs::metadata(&dir) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                Check {
                    name: "state_dir",
                    status: CheckStatus::Fail,
                    detail: Text::new(&format!(
                        "{} has mode {mode:04o}; expected 0700 (owner-only)",
                        dir.display()
                    )),
                }
            } else {
                Check {
                    name: "state_dir",
                    status: CheckStatus::Ok,
                    detail: Text::new(&format!("{} (mode {mode:04o})", dir.display())),
                }
            }
        }
        Err(err) => Check {
            name: "state_dir",
            status: CheckStatus::Fail,
            detail: Text::new(&format!("cannot stat {}: {err}", dir.display())),
        },
    }
}

fn check_ca(server: &ServerState, now_ms: i64) -> Check {
    let cert_path = Path::new(&server.proxy.authority_certificate);
    if !cert_path.exists() {
        return Check {
            name: "ca_certificate",
            status: CheckStatus::Fail,
            detail: Text::new(&format!("missing ({})", cert_path.display())),
        };
    }
    let renew_ms = server.proxy.authority_renews_from.unix_millis();
    if renew_ms <= now_ms {
        Check {
            name: "ca_certificate",
            status: CheckStatus::Warn,
            detail: Text::new(&format!(
                "due for renewal on next restart ({})",
                cert_path.display()
            )),
        }
    } else {
        Check {
            name: "ca_certificate",
            status: CheckStatus::Ok,
            detail: Text::new(&format!("present ({})", cert_path.display())),
        }
    }
}

fn check_server_health(server: &ServerState) -> Vec<Check> {
    let mut out = Vec::new();
    if let Some(fault) = server.config_fault.as_ref() {
        out.push(Check {
            name: "config_fault",
            status: CheckStatus::Warn,
            detail: fault.clone(),
        });
    }
    let dropped = server
        .counts
        .dropped_records
        .saturating_add(server.counts.store_dropped_records);
    let failed = server.counts.store_failed_records;
    if dropped > 0 || failed > 0 {
        out.push(Check {
            name: "store_saves",
            status: CheckStatus::Warn,
            detail: Text::new(&format!("dropped={dropped} failed={failed}")),
        });
    }
    if server.stall_count > 0 {
        out.push(Check {
            name: "runtime",
            status: CheckStatus::Warn,
            detail: Text::new(&format!(
                "{} loop stall(s), max lag {}ms",
                server.stall_count, server.max_lag_ms
            )),
        });
    }
    out
}

fn check_accounts(accounts: &[Account], now_ms: i64) -> Check {
    if accounts.is_empty() {
        return Check {
            name: "accounts",
            status: CheckStatus::Warn,
            detail: Text::new("no accounts configured (run `tug login` or `tug login --codex`)"),
        };
    }
    let mut errored = 0_usize;
    let mut lapsing = 0_usize;
    let mut unsaved = 0_usize;
    for acct in accounts {
        if matches!(acct.state, AccountState::Error { .. }) {
            errored += 1;
        }
        if let Some(login) = acct.login.as_ref() {
            if login.unsaved {
                unsaved += 1;
            }
            if let Some(exp) = login.refresh_expires_at
                && exp.unix_millis().saturating_sub(now_ms) <= LAPSE_WARN_MS
            {
                lapsing += 1;
            }
        }
    }
    if errored > 0 {
        return Check {
            name: "accounts",
            status: CheckStatus::Fail,
            detail: Text::new(&format!(
                "{} total, {errored} in error (run `tug status` for remedies)",
                accounts.len()
            )),
        };
    }
    if lapsing > 0 || unsaved > 0 {
        return Check {
            name: "accounts",
            status: CheckStatus::Warn,
            detail: Text::new(&format!(
                "{} total, {lapsing} lapsing within 5d, {unsaved} unsaved",
                accounts.len()
            )),
        };
    }
    Check {
        name: "accounts",
        status: CheckStatus::Ok,
        detail: Text::new(&format!("{} account(s) healthy", accounts.len())),
    }
}
