mod config;

use axum::Router;
use clap::Parser;
use config::load_config;
use std::{error::Error, future::Future, io, path::PathBuf, process::ExitCode, sync::Arc};
use tokio::net::TcpListener;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use vaultd::http::build_router;
use vaultd::{
    llm::DeepSeekClient,
    qdrant::{QdrantConfig, QdrantStore},
    service::VaultService,
};

#[derive(Debug, Parser)]
#[command(name = "vaultd", version, about = "FasterVault local daemon")]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(long, value_name = "FILE")]
    config: PathBuf,

    /// Separate Qdrant Cloud credentials file.
    #[arg(long, value_name = "FILE")]
    qdrant_config: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Err(error) = init_logging() {
        eprintln!("vaultd: cannot initialize logging: {error}");
        return ExitCode::FAILURE;
    }

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(error = %error, "vaultd failed");
            ExitCode::FAILURE
        }
    }
}

/// Initializes logging with a default level of INFO.
fn init_logging() -> Result<(), Box<dyn Error + Send + Sync>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .try_init()?;

    Ok(())
}

/// Loads the configuration and serves HTTP requests.
async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let cli = Cli::parse();

    info!(version = env!("CARGO_PKG_VERSION"), "vaultd starting");

    // Load and validate the configuration before binding the TCP listener.
    let config = load_config(&cli.config)?;
    let llm = config.llm.as_ref().map(DeepSeekClient::new).transpose()?;

    info!(vault_path = %config.vault_path.display(), "vault configured");

    let qdrant_config = QdrantConfig::load(&cli.qdrant_config)?;
    let vectors = Arc::new(QdrantStore::with_options(
        &qdrant_config,
        &config.collection,
        config.chunking.clone(),
    )?);
    let mut service = VaultService::open_with_options(
        &config.vault_path,
        &config.data_dir,
        vectors,
        config.chunking,
        config.ranking,
    )
    .await?;
    if let Some(llm) = llm {
        service = service.with_language_model(Arc::new(llm));
    }
    let app = build_router(service);

    // Bind the listener only after the configuration has been validated.
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot bind {}: {error}", config.listen_addr),
            )
        })?;

    let listen_addr = listener.local_addr()?;

    info!(%listen_addr, "vaultd listening");

    serve_until_shutdown(listener, app, tokio::signal::ctrl_c()).await?;

    info!("vaultd stopped");

    Ok(())
}

/// Drains the server and propagates failures from the shutdown signal.
async fn serve_until_shutdown(
    listener: TcpListener,
    app: Router,
    signal: impl Future<Output = io::Result<()>> + Send + 'static,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let result = signal.await;
            match &result {
                Ok(()) => info!("Ctrl-C received; shutting down"),
                Err(error) => {
                    error!(error = %error, "cannot receive Ctrl-C; shutting down");
                }
            }
            let _ = result_tx.send(result);
        })
        .await?;

    // Wait for graceful shutdown before returning the signal error.
    result_rx.await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_shutdown_signal_returns_error_and_releases_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let result = serve_until_shutdown(listener, Router::new(), async {
            Err(io::Error::other("injected signal failure"))
        })
        .await;

        assert_eq!(result.unwrap_err().to_string(), "injected signal failure");
        TcpListener::bind(address).await.unwrap();
    }
}
