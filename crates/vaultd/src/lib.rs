pub mod files;
mod markdown;

use std::{
    io,
    path::{Path, PathBuf},
};
use vault_core::NoteChunk;

/// Converts the selected Markdown files into deterministic source chunks.
pub fn inspect_vault(root: &Path, requested: &[PathBuf]) -> io::Result<Vec<NoteChunk>> {
    let vault = files::VaultFiles::new(root)?;
    let paths = vault.select(requested)?;
    let mut chunks = Vec::new();
    for path in paths {
        let document = vault.read(&path)?;
        chunks.extend(markdown::chunk_document(&document));
    }
    Ok(chunks)
}
