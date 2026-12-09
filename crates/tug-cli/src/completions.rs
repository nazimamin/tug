//! `tug completions <shell>`: generates shell completion scripts (`bash`,
//! `zsh`, `fish`) directly from `tug-cli`'s `clap` definitions.

use clap::CommandFactory;
use clap_complete::{Shell, generate};

use crate::cli::{Cli, CompletionShellArg, CompletionsArgs};
use crate::execute::Context;
use crate::exit::{Error, Exit};

/// Runs `tug completions <shell>`.
pub(crate) fn run(args: &CompletionsArgs, context: &mut Context) -> Result<Exit, Error> {
    let shell = match args.shell {
        CompletionShellArg::Bash => Shell::Bash,
        CompletionShellArg::Zsh => Shell::Zsh,
        CompletionShellArg::Fish => Shell::Fish,
    };
    let mut cmd = Cli::command();
    let mut buf = Vec::new();
    generate(shell, &mut cmd, "tug", &mut buf);
    context.write_raw(&buf);
    Ok(Exit::SUCCESS)
}
