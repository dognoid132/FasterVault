use crate::cli::CommonArgs;
use crate::commands::{AskArgs, ContextArgs, IndexArgs, SearchArgs, StatusArgs, WatchArgs};

use crate::client::DaemonClient;
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

pub(crate) fn handle_index(_common: &CommonArgs, _args: IndexArgs) -> Result<(), String> {
    Err("index 功能尚未实现".to_string())
}

pub(crate) fn handle_search(_common: &CommonArgs, _args: SearchArgs) -> Result<(), String> {
    Err("search 功能尚未实现".to_string())
}

pub(crate) fn handle_context(_common: &CommonArgs, _args: ContextArgs) -> Result<(), String> {
    Err("context 功能尚未实现".to_string())
}

pub(crate) fn handle_ask(_common: &CommonArgs, _args: AskArgs) -> Result<(), String> {
    Err("ask 功能尚未实现".to_string())
}

pub(crate) async fn handle_status(common: &CommonArgs, args: StatusArgs) -> Result<(), String> {
    if !common.files.is_empty() {
        return Err("status does not support --files".to_owned());
    }
    if !args.server.ip().is_loopback() {
        return Err("--server must use a loopback address in W02".to_owned());
    }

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
            "service: {}\nversion: {}\nvault_path: {}\nindex_ready: {}",
            status.service, status.version, status.vault_path, status.index_ready
        )
    };
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{output}").map_err(|error| format!("cannot write status: {error}"))
}

pub(crate) fn handle_watch(_common: &CommonArgs, _args: WatchArgs) -> Result<(), String> {
    Err("watch 功能尚未实现".to_string())
}
