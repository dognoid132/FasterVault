mod config;
mod http;

use clap::Parser;
use config::load_config;
use http::build_router;
use std::{error::Error, path::PathBuf, process};
use tokio::net::TcpListener;
use vault_core::ServiceStatus;

#[derive(Debug, Parser)]
#[command(name = "vaultd", version, about = "FasterVault local daemon")]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("vaultd: {error}");
        process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let cli = Cli::parse();

    // Load and validate the configuration before binding the TCP listener.
    let config = load_config(&cli.config)?;

    // Indexing is not implemented yet, so index_ready must remain false.
    let status = ServiceStatus {
        service: "vaultd".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        vault_path: config.vault_path.display().to_string(),
        index_ready: false,
    };

    let app = build_router(status);

    // Bind the listener only after the configuration has been validated.
    let listener = TcpListener::bind(&config.listen_addr).await?;

    eprintln!("vaultd listening on {}", config.listen_addr);

    // Keep serving requests until the process is stopped.
    axum::serve(listener, app).await?;

    Ok(())
}
