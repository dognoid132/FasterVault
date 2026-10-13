use clap::{Parser, Subcommand};
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use vaultd::{search::SearchIndex, storage::SqliteStore};

#[derive(Parser)]
#[command(about = "Rebuild and query bilingual Tantivy indexes from SQLite")]
struct Args {
    /// Existing SQLite snapshot database.
    #[arg(long, value_name = "PATH")]
    db: PathBuf,
    /// Index directory outside the Vault.
    #[arg(long, value_name = "PATH")]
    index: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Rebuild,
    Search {
        /// Native query syntax; ordinary terms use AND by default.
        query: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Exact Vault-relative path in the SQLite snapshot; repeat to select files.
        #[arg(long, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("search_vault: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let mut store = SqliteStore::open_existing(&args.db)?;
    let index = SearchIndex::new(&args.index);
    let json = match args.command {
        Command::Rebuild => serde_json::to_string_pretty(&index.rebuild(&mut store)?)?,
        Command::Search {
            query,
            limit,
            files,
        } => serde_json::to_string_pretty(&index.search(&mut store, &query, limit, &files)?)?,
    };
    // Publish only fully validated successful results to stdout.
    writeln!(io::stdout().lock(), "{json}")?;
    Ok(())
}
