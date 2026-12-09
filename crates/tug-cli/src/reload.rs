//! `tug reload`: asks `tug serve` to reload `config.toml` and reports any
//! settings that require a server restart to take effect.
//!
//! If the updated config fails validation, the server refuses the reload with
//! the validation error and keeps the previous settings active.

use crate::cli::ReloadArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::server;

/// `tug reload` with `args`, in `context`.
pub(crate) async fn run(args: &ReloadArgs, context: &mut Context) -> Result<Exit, Error> {
    let client = server::client(context)?;
    let settings = match client.reload().await {
        Ok(settings) => settings,
        Err(error) => return Err(server::explained(&client, error).await),
    };
    if args.json {
        context.print_json(&settings)?;
        return Ok(Exit::SUCCESS);
    }
    context.print(&Line::of("Reloaded the config file."));
    let waiting = &settings.file.restart_needed;
    if !waiting.is_empty() {
        let keys = waiting.iter().map(|key| Line::new().text(key));
        context.print(
            &Line::of("These settings wait for a restart: ")
                .then(Line::join(keys, ", "))
                .word("."),
        );
    }
    Ok(Exit::SUCCESS)
}
