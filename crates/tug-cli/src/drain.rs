//! `tug drain` and `tug undrain`: enter or cancel graceful proxy drain mode
//! (`POST /v1/server/drain` and `POST /v1/server/undrain`).

use crate::cli::DrainArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::format::counted;
use crate::out::Line;
use crate::server;

/// `tug drain` with `args`, in `context`.
pub(crate) async fn drain(args: &DrainArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let reply = match client.drain().await {
        Ok(reply) => reply,
        Err(error) => return Err(server::explained(&client, error).await),
    };
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    if reply.drain.in_flight == 0 {
        context.print(&Line::of(
            "Draining: no requests in flight. New proxy requests receive 503.",
        ));
    } else {
        context.print(
            &Line::of("Draining: ")
                .then(counted(
                    u64::from(reply.drain.in_flight),
                    "request",
                    "requests",
                ))
                .word(" in flight. New proxy requests receive 503."),
        );
    }
    Ok(Exit::SUCCESS)
}

/// `tug undrain` with `args`, in `context`.
pub(crate) async fn undrain(args: &DrainArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let reply = match client.undrain().await {
        Ok(reply) => reply,
        Err(error) => return Err(server::explained(&client, error).await),
    };
    if args.json {
        context.print_json(&reply)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(&Line::of("Drain lifted. Accepting new proxy requests."));
    Ok(Exit::SUCCESS)
}
