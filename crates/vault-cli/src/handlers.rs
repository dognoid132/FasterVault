use crate::cli::CommonArgs;
use crate::commands::{AskArgs, ContextArgs, IndexArgs, SearchArgs, StatusArgs, WatchArgs};

use crate::client::DaemonClient;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub(crate) async fn handle_index(common: &CommonArgs, args: IndexArgs) -> Result<(), String> {
    check_server(args.server)?;
    let request = vault_core::IndexRequest {
        vault_path: common.vault.clone().ok_or("Vault path was not resolved")?,
        files: common.files.clone(),
    };
    let response = DaemonClient::new(args.server)
        .map_err(|e| e.to_string())?
        .index(&request)
        .await
        .map_err(|e| e.to_string())?;
    let output = if args.json {
        serde_json::to_string_pretty(&response).map_err(|e| e.to_string())?
    } else {
        format!(
            "added: {}\nupdated: {}\nunchanged: {}\ndeleted: {}\nindexed_chunks: {}\nchunks_added: {}\nchunks_updated: {}\nchunks_unchanged: {}\nchunks_deleted: {}",
            response.import.added,
            response.import.updated,
            response.import.unchanged,
            response.import.deleted,
            response.rebuild.indexed_chunks,
            response.chunks.added,
            response.chunks.updated,
            response.chunks.unchanged,
            response.chunks.deleted
        )
    };
    print_output(&output)
}

pub(crate) async fn handle_search(common: &CommonArgs, args: SearchArgs) -> Result<(), String> {
    check_server(args.server)?;
    let request = vault_core::SearchRequest {
        vault_path: common.vault.clone().ok_or("Vault path was not resolved")?,
        files: common.files.clone(),
        query: args.search,
        mode: args.mode.into(),
        limit: args.limit.map(usize::from),
    };
    let hits = DaemonClient::new(args.server)
        .map_err(|e| e.to_string())?
        .search(&request)
        .await
        .map_err(|e| e.to_string())?;
    let output = if args.json {
        serde_json::to_string_pretty(&hits).map_err(|e| e.to_string())?
    } else if hits.is_empty() {
        "No matches.".into()
    } else {
        hits.iter()
            .map(|hit| {
                let chunk = &hit.stored.chunk;
                format!(
                    "{}:{}-{}  {}  (score: {:.3})\n{}",
                    chunk.file_path.display(),
                    chunk.start_line,
                    chunk.end_line,
                    chunk.title.as_deref().unwrap_or("(untitled)"),
                    hit.score,
                    chunk.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    print_output(&output)
}

fn check_server(server: std::net::SocketAddr) -> Result<(), String> {
    if !server.ip().is_loopback() {
        return Err("--server must use a loopback address".into());
    }
    Ok(())
}

fn print_output(output: &str) -> Result<(), String> {
    writeln!(io::stdout().lock(), "{output}")
        .map_err(|error| format!("cannot write output: {error}"))
}

fn context_request(
    common: &CommonArgs,
    args: &ContextArgs,
) -> Result<vault_core::ContextRequest, String> {
    Ok(vault_core::ContextRequest {
        vault_path: common.vault.clone().ok_or("Vault path was not resolved")?,
        files: common.files.clone(),
        query: args.query.clone(),
        mode: args.mode.into(),
        limit: args.limit.map(usize::from),
        max_chars: args.max_chars.map(|n| n.get()),
    })
}

pub(crate) async fn handle_context(common: &CommonArgs, args: ContextArgs) -> Result<(), String> {
    check_server(args.server)?;
    let request = context_request(common, &args)?;
    let response = DaemonClient::new(args.server)
        .map_err(|error| error.to_string())?
        .context(&request)
        .await
        .map_err(|error| error.to_string())?;
    let output = if args.json {
        serde_json::to_string_pretty(&response).map_err(|error| error.to_string())?
    } else {
        response.context
    };
    print_output(&output)
}

pub(crate) async fn handle_ask(common: &CommonArgs, args: AskArgs) -> Result<(), String> {
    let strategy = args.strategy.into();
    let args = args.context;
    check_server(args.server)?;
    let mut request = vault_core::AskRequest::from(context_request(common, &args)?);
    request.strategy = strategy;
    let response = DaemonClient::new(args.server)
        .map_err(|error| error.to_string())?
        .ask(&request)
        .await
        .map_err(|error| error.to_string())?;
    let output = if args.json {
        serde_json::to_string_pretty(&response).map_err(|error| error.to_string())?
    } else {
        response.answer
    };
    print_output(&output)
}

pub(crate) async fn handle_status(common: &CommonArgs, args: StatusArgs) -> Result<(), String> {
    if !common.files.is_empty() {
        return Err("status does not support --files".to_owned());
    }
    check_server(args.server)?;

    let expected_vault = match &common.vault {
        Some(path) => {
            let resolved = fs::canonicalize(path)
                .map_err(|error| format!("cannot access Vault {}: {error}", path.display()))?;
            if !resolved.is_dir() {
                return Err(format!(
                    "Vault path is not a directory: {}",
                    resolved.display()
                ));
            }
            Some(resolved)
        }
        None => None,
    };

    let client = DaemonClient::new(args.server).map_err(|error| error.to_string())?;
    let status = client
        .get_status()
        .await
        .map_err(|error| error.to_string())?;

    if let Some(expected) = expected_vault {
        let actual = Path::new(&status.vault_path);
        if !actual.is_absolute() {
            return Err("vaultd returned a relative Vault path; update the daemon".to_owned());
        }
        if actual != expected.as_path() {
            return Err(format!(
                "Vault mismatch: requested {}, but vaultd manages {}",
                expected.display(),
                actual.display()
            ));
        }
    }

    // Finish validation and serialization before writing a successful response.
    let output = if args.json {
        serde_json::to_string_pretty(&status)
            .map_err(|error| format!("cannot serialize status: {error}"))?
    } else {
        format!(
            "service: {}\nversion: {}\nvault_path: {}\nindex_ready: {}\nindex_state: {}",
            status.service,
            status.version,
            status.vault_path,
            status.index_ready,
            status.index_state.as_str()
        )
    };
    print_output(&output)
}

pub(crate) fn handle_watch(_common: &CommonArgs, _args: WatchArgs) -> Result<(), String> {
    Err("watch 功能尚未实现".to_string())
}
