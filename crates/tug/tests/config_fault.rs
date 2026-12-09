//! Verifies that invalid config errors inside `[accounts.<name>]` never leak
//! account names (often email addresses) into logs, startup errors, or API
//! problem details.
//!
//! The check's error now has two forms. The full one names the key as the
//! file writes it, and only the owner's own screens show it: the `fault` of
//! `GET /v1/settings` and the `config_fault` of `GET /v1/server`. The safe
//! one writes the account's table as `accounts.<an account>` and gives the
//! line and the column of the fault, and it is the only form a log line, the
//! start's error line and a problem's detail hold.
//!
//! Nothing here reads the owner's config, state or `~/.claude`, or listens
//! anywhere but on `127.0.0.1` at a port the system chooses.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "support/program.rs"]
mod program;

use nix::sys::signal::Signal;
use tug_client::Error as ClientError;
use tug_protocol::{ErrorCode, Place, Problem, SettingsEdit, SettingsPatch};

use program::{Bed, PATIENCE, new_account};

/// The made-up address the account is named by.
const ADDRESS: &str = "faultmark-ada@example.com";
/// How the safe form writes the account's misspelt key.
const SAFE_KEY: &str = "`accounts.<an account>.prioritty`";

/// The problem a call answered with, which must be `config_invalid`.
fn invalid<T: std::fmt::Debug>(answer: Result<T, ClientError>) -> Problem {
    match answer {
        Err(ClientError::Refused(problem)) => {
            assert_eq!(problem.code, ErrorCode::ConfigInvalid, "{problem:?}");
            problem
        }
        other => panic!("not refused: {other:?}"),
    }
}

/// An account named by an address, given a priority so that the config file
/// has its table, and a slip of the hand in that table: the reload, an edit
/// and the file's watcher each meet the fault, and the server is stopped and
/// started again on the broken file. The address is in no log line, in no
/// problem's detail and in no line of the failed start, and each of those
/// names the key in the safe form with its line. The owner's own screens
/// hold the full form, with the address.
#[tokio::test]
async fn an_accounts_name_reaches_no_log_problem_or_start_line_through_a_config_fault() {
    let bed = Bed::new(&[ADDRESS], &[], "").await;
    let (mut served, at) = bed.start().await;
    let client = at.client();
    let added = client
        .add_account(&new_account(ADDRESS, None))
        .await
        .unwrap();
    let priority = |priority| SettingsPatch {
        edits: vec![SettingsEdit::Priority {
            account: added.id,
            place: Place::At { priority },
        }],
    };
    client.edit_settings(&priority(3)).await.unwrap();
    let written = bed.folder.configured();
    assert!(
        written.contains(ADDRESS),
        "the table is not there:\n{written}"
    );
    bed.folder
        .configure(&written.replace("priority = 3", "prioritty = 3"));

    let problems = [
        invalid(client.reload().await),
        invalid(client.edit_settings(&priority(4)).await),
    ];
    // The watcher reads the file again on its own, and logs the fault too.
    served.line_with("fails its check").await;
    let settings = client.settings().await.unwrap();
    let server = client.server().await.unwrap();

    served.signal(Signal::SIGTERM);
    let (status, log) = served.exit().await;
    assert_eq!(status.code(), Some(0), "{log}");
    let start = tokio::time::timeout(PATIENCE, bed.folder.serve().output())
        .await
        .unwrap()
        .unwrap();
    let said = String::from_utf8_lossy(&start.stderr).into_owned();
    assert_eq!(start.status.code(), Some(1), "{said}");

    for (place, text) in [
        ("the log", log.as_str()),
        ("the failed start", said.as_str()),
    ] {
        assert!(
            !text.contains(ADDRESS),
            "{place} holds the address:\n{text}"
        );
        assert!(
            text.contains(SAFE_KEY),
            "{place} does not name the key:\n{text}"
        );
        assert!(text.contains("line "), "{place} gives no line:\n{text}");
    }
    for problem in &problems {
        let detail = problem.detail.as_ref().map(|detail| detail.as_str());
        let detail = detail.unwrap_or_default();
        assert!(!detail.contains(ADDRESS), "{problem:?}");
        assert!(detail.contains(SAFE_KEY), "{problem:?}");
        assert!(detail.contains("line "), "{problem:?}");
    }
    let fault = settings.file.fault.as_ref().map(|fault| fault.as_str());
    assert!(fault.unwrap_or_default().contains(ADDRESS), "{fault:?}");
    let fault = server.config_fault.as_ref().map(|fault| fault.as_str());
    assert!(fault.unwrap_or_default().contains(ADDRESS), "{fault:?}");
}
