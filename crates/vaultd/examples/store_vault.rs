use clap::{Parser, Subcommand};
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use vaultd::{files::VaultFiles, storage::SqliteStore};

#[derive(Parser)]
#[command(about = "Import and read SQLite snapshots without starting the daemon")]
struct Args {
    /// Database path, relative to the current working directory.
    #[arg(long, value_name = "PATH")]
    db: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Import {
        /// Vault root directory.
        #[arg(long, value_name = "PATH")]
        vault: PathBuf,
        /// Markdown file relative to the Vault; repeat to select multiple files.
        #[arg(long, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    List,
    Get {
        /// Persistent ID returned by list.
        #[arg(long, allow_hyphen_values = true)]
        chunk_id: i64,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("store_vault: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let json = match args.command {
        Command::Import { vault, files } => {
            // Reject invalid roots before creating a database or its parent directory.
            let vault = VaultFiles::new(&vault)?;
            let mut store = SqliteStore::open(&args.db)?;
            serde_json::to_string_pretty(&store.import(vault.root(), &files)?)?
        }
        Command::List => {
            let store = SqliteStore::open_existing(&args.db)?;
            serde_json::to_string_pretty(&store.list()?)?
        }
        Command::Get { chunk_id } => {
            let store = SqliteStore::open_existing(&args.db)?;
            serde_json::to_string_pretty(&store.get(chunk_id)?)?
        }
    };
    // Successful import output is produced only after the transaction commits.
    writeln!(io::stdout().lock(), "{json}")?;
    Ok(())
}
