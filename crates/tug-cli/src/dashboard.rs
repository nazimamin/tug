//! `tug dashboard`: prints and optionally opens the running server's web
//! dashboard URL.

use std::net::SocketAddr;

use serde::Serialize;
use tug_protocol::{Secret, Text};

use crate::cli::DashboardArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::login::browser;
use crate::out::Line;
use crate::server;

/// Failures specific to `tug dashboard`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The running server does not have the opt-in TCP control listener enabled.
    ControlDisabled,
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::ControlDisabled => Exit::FAILURE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::ControlDisabled => vec![
                Line::of("tug: the TCP control listener is not enabled on the running server."),
                Line::of(
                    "Start it with `tug serve --control` or set `control.enabled = true` in \
                     config.toml.",
                ),
            ],
        }
    }
}

#[derive(Serialize)]
struct DashboardOutput {
    url: Text,
}

pub(crate) async fn run(args: &DashboardArgs, context: &mut Context) -> Result<Exit, Error> {
    let state = server::client(context)?.server().await?;
    let Some(raw_url) = state.control_url else {
        return Err(Error::Dashboard(Failure::ControlDisabled));
    };
    let url = Text::new(&browser_url(raw_url.as_str()));
    if args.json {
        context.print_json(&DashboardOutput { url })?;
        return Ok(Exit::SUCCESS);
    }
    context.print(&Line::new().text(&url));
    if !args.no_open {
        let _ = browser::open(&Secret::new(url.as_str()), context);
    }
    Ok(Exit::SUCCESS)
}

/// Translates wildcard bind hosts (`0.0.0.0`, `:`) in `control_url` into local
/// loopback hosts so a local browser can open it.
fn browser_url(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return format!("{trimmed}/");
    };
    if let Ok(addr) = rest.parse::<SocketAddr>() {
        let connect = server::connect_address(addr);
        return format!("{scheme}://{connect}/");
    }
    format!("{trimmed}/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_url_translates_wildcards_to_loopback() {
        assert_eq!(
            browser_url("http://127.0.0.1:3458"),
            "http://127.0.0.1:3458/"
        );
        assert_eq!(browser_url("http://0.0.0.0:3458"), "http://127.0.0.1:3458/");
        assert_eq!(browser_url("http://[::]:3458"), "http://[::1]:3458/");
        assert_eq!(
            browser_url("http://10.0.0.5:3458/"),
            "http://10.0.0.5:3458/"
        );
    }
}
