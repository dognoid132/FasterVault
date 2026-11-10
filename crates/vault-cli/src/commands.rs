use clap::{Args, Subcommand};
use std::{net::SocketAddr, num::NonZeroUsize};

#[derive(Subcommand)]
pub enum Commands {
    Index(IndexArgs),
    Search(SearchArgs),
    Context(ContextArgs),
    Ask(AskArgs),
    Status(StatusArgs),
    Watch(WatchArgs),
}

#[derive(Args, Debug)]
pub struct IndexArgs {
    /// Address of the local vaultd service.
    #[arg(long, default_value = "127.0.0.1:7878", value_name = "IP:PORT")]
    pub server: SocketAddr,

    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    pub search: String,

    /// Retrieval method; keyword is the default.
    #[arg(long, value_enum, default_value_t = RetrievalMode::Keyword)]
    pub mode: RetrievalMode,

    /// Address of the local vaultd service.
    #[arg(long, default_value = "127.0.0.1:7878", value_name = "IP:PORT")]
    pub server: SocketAddr,

    /// Final result count (1–50); omitted uses the daemon's configured default.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=50))]
    pub limit: Option<u8>,

    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ContextArgs {
    pub query: String,

    /// Retrieval method; hybrid is the default for evidence preparation.
    #[arg(long, value_enum, default_value_t = RetrievalMode::Hybrid)]
    pub mode: RetrievalMode,

    #[arg(long, default_value = "127.0.0.1:7878", value_name = "IP:PORT")]
    pub server: SocketAddr,

    /// Maximum evidence pieces (1–50); omitted uses the daemon default.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=50))]
    pub limit: Option<u8>,

    /// Maximum characters, including source labels (daemon default: 8000).
    #[arg(long)]
    pub max_chars: Option<NonZeroUsize>,

    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AskArgs {
    #[command(flatten)]
    pub context: ContextArgs,
    /// Plan-execute uses multiple model calls and a shared 90-second budget.
    #[arg(long, value_enum, default_value_t = AskStrategy::Direct)]
    pub strategy: AskStrategy,
}

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub enum AskStrategy {
    #[default]
    Direct,
    PlanExecute,
}

impl From<AskStrategy> for vault_core::AskStrategy {
    fn from(strategy: AskStrategy) -> Self {
        match strategy {
            AskStrategy::Direct => Self::Direct,
            AskStrategy::PlanExecute => Self::PlanExecute,
        }
    }
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Print the service status as JSON.
    #[arg(long)]
    pub json: bool,

    /// Address of the local vaultd service.
    #[arg(long, default_value = "127.0.0.1:7878", value_name = "IP:PORT")]
    pub server: SocketAddr,
}

#[derive(Args, Debug)]
pub struct WatchArgs {}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum RetrievalMode {
    Keyword,
    Semantic,
    Hybrid,
}
impl From<RetrievalMode> for vault_core::SearchMode {
    fn from(mode: RetrievalMode) -> Self {
        match mode {
            RetrievalMode::Keyword => Self::Keyword,
            RetrievalMode::Semantic => Self::Semantic,
            RetrievalMode::Hybrid => Self::Hybrid,
        }
    }
}
