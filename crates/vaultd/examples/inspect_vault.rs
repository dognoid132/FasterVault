use clap::Parser;
use std::{
    error::Error,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

#[derive(Parser)]
#[command(about = "Inspect Markdown chunks without indexing or starting the daemon")]
struct Args {
    /// Vault root directory.
    #[arg(long, value_name = "PATH")]
    vault: PathBuf,

    /// Markdown file relative to the Vault; repeat to select multiple files.
    #[arg(long, value_name = "FILE")]
    files: Vec<PathBuf>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("inspect_vault: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let chunks = vaultd::inspect_vault(&args.vault, &args.files)?;
    // Complete reading and serialization before writing successful output.
    let json = serde_json::to_string_pretty(&chunks)?;
    writeln!(io::stdout().lock(), "{json}")?;
    Ok(())
}
