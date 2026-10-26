use clap::{Args, Subcommand};
use std::net::SocketAddr;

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

    /// Address of the local vaultd service.
    #[arg(long, default_value = "127.0.0.1:7878", value_name = "IP:PORT")]
    pub server: SocketAddr,

    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=50))]
    pub limit: u8,

    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ContextArgs {
    pub query: String,
}

#[derive(Args, Debug)]
pub struct AskArgs {
    pub query: String,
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
