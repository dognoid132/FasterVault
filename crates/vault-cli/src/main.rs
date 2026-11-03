mod cli;
mod client;
mod commands;
mod handlers;

use crate::cli::Cli;
use crate::commands::Commands;
use clap::Parser;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vault: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let Cli {
        mut commons,
        command,
    } = Cli::parse();

    // Status must preserve an omitted Vault instead of defaulting to the CWD.
    match &command {
        Commands::Status(_) => {}
        Commands::Search(_) | Commands::Context(_) | Commands::Ask(_) => commons
            .resolve_search_paths()
            .map_err(|error| error.to_string())?,
        _ => commons.resolve_paths().map_err(|error| error.to_string())?,
    }

    match command {
        Commands::Index(args) => handlers::handle_index(&commons, args).await,
        Commands::Search(args) => handlers::handle_search(&commons, args).await,
        Commands::Context(args) => handlers::handle_context(&commons, args).await,
        Commands::Ask(args) => handlers::handle_ask(&commons, args).await,
        Commands::Status(args) => handlers::handle_status(&commons, args).await,
        Commands::Watch(args) => handlers::handle_watch(&commons, args),
    }
}
