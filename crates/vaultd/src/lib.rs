#[cfg(test)]
extern crate self as vaultd;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub mod files;
pub mod http;
mod markdown;
pub mod qdrant;
pub mod search;
pub mod service;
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
    vault
        .select(requested)?
        .into_iter()
        .map(|path| {
            let source = vault.read(&path)?;
            let chunks = markdown::chunk_document(&source);
            Ok(PreparedDocument { source, chunks })
        })
        .collect()
}
