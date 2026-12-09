//! The signals that cancel `tug login`'s sign-in on the server. The test
//! signals its own process, as a terminal or a supervisor signals `tug login`,
//! so it is alone in this binary: no other test runs while it does. It waits
//! for the command's first poll, and so runs in real time.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

#[path = "run/fake.rs"]
mod fake;

use std::time::Duration;

use clap::Parser;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tug_cli::{Cli, Context, Exit, execute_in};
use tug_protocol::{Secret, SignIn, SignInStarted, SignInState, Timestamp};

use fake::Replies;

/// Waits up to 10 seconds for `done`, and says whether it came.
async fn until(done: impl Fn() -> bool) -> bool {
    for _ in 0..400 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test]
async fn a_signal_cancels_the_sign_in_on_the_server() {
    // Each terminating signal cancels the in-flight sign-in via `DELETE`.
    let waiting = SignIn {
        id: 7,
        renewed: false,
        state: SignInState::Waiting {
            gives_up_at: Timestamp::from_unix_millis(1_795_858_320_000).unwrap(),
        },
    };
    let started = SignInStarted {
        sign_in: waiting.clone(),
        url: Some(Secret::new(
            "https://sign-in.example/oauth/authorize?state=made-up",
        )),
        browser_url: None,
    };
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        let root = tempfile::tempdir().unwrap();
        let fake = fake::Fake::start(
            root.path(),
            Replies::new()
                .status("POST /v1/logins", 201, &started)
                .json("GET /v1/logins/7", &waiting)
                .empty("DELETE /v1/logins/7"),
        );
        // No opener on the `PATH`, and an input that has ended on a pipe,
        // which cancels nothing.
        let vars = [
            ("PATH", root.path().display().to_string()),
            ("TUG_STATE_DIR", root.path().display().to_string()),
        ];
        let messages = Messages::default();
        let context = Context::new(vars, root.path(), messages.clone());
        let command = Cli::try_parse_from(["tug", "login"])
            .unwrap()
            .into_command();
        let me = Pid::this();
        let signal_it = async {
            // Signalled before `tug login` takes its signals, this process
            // would end, so the signal waits for the first poll.
            let polled = || {
                let sent = fake.sent();
                sent.routes.iter().any(|route| route == "GET /v1/logins/7")
            };
            if until(polled).await {
                kill(me, signal).unwrap();
            }
        };
        let both = async { tokio::join!(execute_in(command, context), signal_it) };
        let (exit, ()) = tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .unwrap();

        assert_eq!(exit, Exit::FAILURE, "{signal}");
        assert_eq!(
            messages.lines().last().unwrap(),
            "tug: the sign-in was cancelled.",
            "{signal}"
        );
        let sent = fake.sent();
        assert_eq!(
            sent.routes.last().unwrap(),
            "DELETE /v1/logins/7",
            "{signal}"
        );
    }
}

/// Messages, kept where the test can read them.
#[derive(Clone, Default)]
struct Messages(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Messages {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Messages {
    fn lines(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}
