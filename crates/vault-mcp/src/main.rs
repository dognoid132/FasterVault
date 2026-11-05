mod server;

use clap::Parser;
use rmcp::ServiceExt;
use std::{net::SocketAddr, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(
    version,
    about = "Read-only MCP tools for one local FasterVault daemon"
)]
struct Args {
    /// Existing Vault directory; fixed for the lifetime of this process.
    #[arg(long)]
    vault: PathBuf,
    #[arg(long, default_value = "127.0.0.1:7878")]
    server: SocketAddr,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vault-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let server = server::VaultMcp::new(args.vault, args.server)?;
    match server.serve(rmcp::transport::stdio()).await {
        Ok(service) => {
            service.waiting().await?;
        }
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
