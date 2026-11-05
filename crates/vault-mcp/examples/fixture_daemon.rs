//! Development-only daemon with public notes and deterministic local substitutes.
#[path = "../../vaultd/tests/support/mod.rs"]
mod support;
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use vaultd::{http::build_router, service::VaultService};

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:7882")]
    listen: SocketAddr,
    #[arg(long)]
    data: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if !args.listen.ip().is_loopback() {
        return Err("fixture daemon must listen on loopback".into());
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let vault = root.join("fixtures/ask/vault").canonicalize()?;
    let data = args
        .data
        .unwrap_or_else(|| root.join(".fastervault-dev/w12-local-data"));
    let llm = Arc::new(support::FakeLanguageModel::default());
    *llm.result.lock().unwrap() = Ok("LOCAL TEST MODEL: the task observes cancellation; await its JoinHandle to confirm completion.[1]".into());
    let vectors = Arc::new(support::FakeVectors::default());
    let database = data.join("metadata.sqlite");
    if database.exists() {
        // Restore only the deterministic test double, not a real Cloud collection.
        let store = vaultd::storage::SqliteStore::open_existing(&database)?;
        *vectors.points.lock().unwrap() = store
            .list()?
            .into_iter()
            .map(|chunk| (chunk.chunk_id, chunk))
            .collect();
    }
    let service = VaultService::open(&vault, &data, vectors)
        .await?
        .with_language_model(llm);
    service
        .index(vault_core::IndexRequest {
            vault_path: vault,
            files: vec![],
        })
        .await?;
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    eprintln!(
        "LOCAL TEST ONLY: fake vectors and model, no Cloud; listening on {}",
        listener.local_addr()?
    );
    axum::serve(listener, build_router(service))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
