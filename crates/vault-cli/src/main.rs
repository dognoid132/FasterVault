mod cli;
mod commands;
mod handlers;

use crate::cli::Cli;
use crate::commands::Commands;
use clap::Parser;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Cli {
        mut commons,
        command,
    } = Cli::parse();

    if matches!(&command, Commands::Status(_)) && !commons.files.is_empty() {
        return Err("status doesnt support --files".into());
    }

    commons.resolve_paths()?;

    match command {
        Commands::Index(args) => handlers::handle_index(&commons, args),
        Commands::Search(args) => handlers::handle_search(&commons, args),
        Commands::Context(args) => handlers::handle_context(&commons, args),
        Commands::Ask(args) => handlers::handle_ask(&commons, args),
        Commands::Status(args) => handlers::handle_status(&commons, args),
        Commands::Watch(args) => handlers::handle_watch(&commons, args),
    }?;

    Ok(())
}
