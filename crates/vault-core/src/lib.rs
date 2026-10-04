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
