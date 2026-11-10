#[cfg(test)]
extern crate self as vaultd;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub mod context;
pub mod files;
pub mod http;
pub mod llm;
mod markdown;
mod plan_execute;
pub mod qdrant;
pub mod retrieval;
pub mod search;
pub mod service;
pub use markdown::{ChunkingConfig, TOKENIZER_REVISION, TOKENIZER_SHA256, tokenizer_path};
pub mod storage;

use files::{SourceDocument, VaultFiles};
use std::{
    io,
    path::{Path, PathBuf},
};
use vault_core::NoteChunk;

/// Converts the selected Markdown files into deterministic source chunks.
pub fn inspect_vault(root: &Path, requested: &[PathBuf]) -> io::Result<Vec<NoteChunk>> {
    let vault = VaultFiles::new(root)?;
    Ok(prepare_documents(&vault, requested)?
        .into_iter()
        .flat_map(|document| document.chunks)
        .collect())
}

struct PreparedDocument {
    source: SourceDocument,
    chunks: Vec<NoteChunk>,
}

/// Keeps each original snapshot alongside chunks parsed from that same text.
fn prepare_documents(
    vault: &VaultFiles,
    requested: &[PathBuf],
) -> io::Result<Vec<PreparedDocument>> {
    prepare_documents_with_config(vault, requested, &ChunkingConfig::default())
}

fn prepare_documents_with_config(
    vault: &VaultFiles,
    requested: &[PathBuf],
    config: &ChunkingConfig,
) -> io::Result<Vec<PreparedDocument>> {
    vault
        .select(requested)?
        .into_iter()
        .map(|path| {
            let source = vault.read(&path)?;
            let chunks = markdown::chunk_document(&source, config)?;
            Ok(PreparedDocument { source, chunks })
        })
        .collect()
}
