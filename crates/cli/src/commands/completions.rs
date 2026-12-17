//! `soroban-testkit completions`: prints a shell completion script built
//! from the same command definitions clap parses with.

use std::io::Write;

use clap::{Args, Command, CommandFactory, ValueEnum};
use clap_complete::Shell;

use super::{Cli, CliError};

/// The shells a script can be generated for.
#[derive(Clone, Copy, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
}

#[derive(Args)]
pub struct CompletionsArgs {
    /// Shell to generate the script for
    #[arg(value_enum)]
    pub shell: CompletionShell,
}

pub fn run(args: CompletionsArgs) -> Result<(), CliError> {
    let shell = match args.shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::Zsh => Shell::Zsh,
    };
    // Generated into memory first: `clap_complete` panics if a write fails,
    // for example when stdout is a closed pipe.
    let mut script = Vec::new();
    clap_complete::generate(
        shell,
        &mut public_command(&Cli::command()),
        env!("CARGO_BIN_NAME"),
        &mut script,
    );
    std::io::stdout().write_all(&script)?;
    Ok(())
}

/// `cli` without its hidden subcommands, which `clap_complete` would
/// otherwise offer as completions.
fn public_command(cli: &Command) -> Command {
    Command::new(env!("CARGO_BIN_NAME"))
        .version(env!("CARGO_PKG_VERSION"))
        .args(cli.get_arguments().cloned())
        .subcommands(
            cli.get_subcommands()
                .filter(|command| !command.is_hide_set())
                .cloned(),
        )
}
