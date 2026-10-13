use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub service: String,
    pub version: String,
    pub vault_path: String,
    pub index_ready: bool,
}

/// A contiguous slice of the original Markdown, ready for later storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteChunk {
    pub file_path: std::path::PathBuf,
    pub title: Option<String>,
    pub text: String,
    /// Zero-based source byte offset, inclusive.
    pub start_byte: usize,
    /// Zero-based source byte offset, exclusive.
    pub end_byte: usize,
    /// One-based source line number, inclusive.
    pub start_line: usize,
    /// One-based source line number, inclusive.
    pub end_line: usize,
}

/// A persisted chunk and the revision of its source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredChunk {
    pub chunk_id: i64,
    pub file_id: i64,
    pub revision: i64,
    pub chunk: NoteChunk,
}

/// Counts from one successfully committed import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSummary {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deleted: usize,
    pub total_chunks: usize,
}

/// A ranked match with its source snapshot and persistent identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub score: f32,
    pub stored: StoredChunk,
}

/// Metadata from a successfully published full index generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildSummary {
    pub generation: String,
    pub indexed_chunks: usize,
    pub snapshot: String,
}
