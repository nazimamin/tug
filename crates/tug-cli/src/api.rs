//! `tug api`: makes one authenticated provider API call through the running
//! server (`POST /v1/api`).
//!
//! Executes requests server-side over the `0600` Unix control socket so the CLI
//! never handles stored tokens or API keys, while preserving proactive OAuth
//! token refresh and server-enforced host restrictions.

use tug_protocol::ApiCallRequest;

use crate::account;
use crate::cli::ApiArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

/// Runs `tug api <path> [--account NAME] [--org NAME] [--method GET] [--data JSON] [--json]`.
pub(crate) async fn run(args: &ApiArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let account_id = match args.account.as_deref() {
        Some(query) => Some(account::find(&client, query, args.org.as_deref()).await?.id),
        None => None,
    };

    let req = ApiCallRequest {
        path: args.path.clone(),
        method: Some(args.method.to_ascii_uppercase()),
        account: account_id,
        data: args.data.clone(),
    };
    let reply = client.call_api(&req).await?;

    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }

    if let Some(routing) = reply.routing.as_ref() {
        context.say(&Line::of("(via ").text(routing).word(")"));
    }

    let status_line = if reply.reason.is_empty() {
        Line::new().shown(u64::from(reply.status))
    } else {
        Line::new()
            .shown(u64::from(reply.status))
            .word(" ")
            .text(&reply.reason)
    };
    context.say(&status_line);
    for header in &reply.headers {
        context.say(
            &Line::of("  ")
                .text(&header.name)
                .word(": ")
                .text(&header.value),
        );
    }
    context.say(&Line::new());

    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&reply.body) {
        context.print_json(&parsed)?;
    } else {
        context.print_body_text(&reply.body);
    }
    Ok(Exit::SUCCESS)
}
