use crate::cli::CommonArgs;
use crate::commands::{AskArgs, ContextArgs, IndexArgs, SearchArgs, StatusArgs, WatchArgs};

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

pub(crate) fn handle_status(_common: &CommonArgs, _args: StatusArgs) -> Result<(), String> {
    Err("status 功能尚未实现".to_string())
}

pub(crate) fn handle_watch(_common: &CommonArgs, _args: WatchArgs) -> Result<(), String> {
    Err("watch 功能尚未实现".to_string())
}
