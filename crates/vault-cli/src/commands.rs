use clap::{Args, Subcommand};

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
    #[arg(long)]
    pub rebuild: bool,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    pub search: String,

    // filter by tags
    #[arg(long)]
    pub tag: Option<String>,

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
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct WatchArgs {}
