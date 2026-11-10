use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub service: String,
    pub version: String,
    pub vault_path: String,
    pub index_ready: bool,
    pub index_state: IndexState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    Unindexed,
    Updating,
    NeedsRepair,
    Ready,
}

impl IndexState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unindexed => "unindexed",
            Self::Updating => "updating",
            Self::NeedsRepair => "needs_repair",
            Self::Ready => "ready",
        }
    }
}

/// A contiguous slice of the original Markdown, ready for later storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteChunk {
    pub file_path: std::path::PathBuf,
    pub title: Option<String>,
    #[serde(default)]
    pub heading_path: Vec<String>,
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

/// Chunk-level delta from one successful SQLite import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkChangeSummary {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deleted: usize,
}

/// A ranked match with its source snapshot and persistent identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub score: f32,
    pub stored: StoredChunk,
}

/// Metadata from the current successfully published keyword index generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildSummary {
    pub generation: String,
    pub indexed_chunks: usize,
    pub snapshot: String,
}

/// Files to import into the daemon's configured Vault.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexRequest {
    pub vault_path: std::path::PathBuf,
    #[serde(default)]
    pub files: Vec<std::path::PathBuf>,
}

/// Query over the stored snapshot, optionally restricted to exact paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub vault_path: std::path::PathBuf,
    pub query: String,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub files: Vec<std::path::PathBuf>,
    /// Omit to use the daemon's configured default result count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Keyword,
    Semantic,
    Hybrid,
}

/// Assemble source evidence from one search over the saved snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRequest {
    pub vault_path: std::path::PathBuf,
    pub query: String,
    #[serde(default = "context_mode")]
    pub mode: SearchMode,
    #[serde(default)]
    pub files: Vec<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

fn context_mode() -> SearchMode {
    SearchMode::Hybrid
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextResponse {
    pub context: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskStrategy {
    #[default]
    Direct,
    PlanExecute,
}

impl AskStrategy {
    fn is_direct(&self) -> bool {
        *self == Self::Direct
    }
}

/// Strategy belongs to Ask, never to search or Context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    pub vault_path: std::path::PathBuf,
    pub query: String,
    #[serde(default = "context_mode")]
    pub mode: SearchMode,
    #[serde(default)]
    pub files: Vec<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "AskStrategy::is_direct")]
    pub strategy: AskStrategy,
}

impl From<ContextRequest> for AskRequest {
    fn from(request: ContextRequest) -> Self {
        Self {
            vault_path: request.vault_path,
            query: request.query,
            mode: request.mode,
            files: request.files,
            limit: request.limit,
            max_chars: request.max_chars,
            strategy: AskStrategy::Direct,
        }
    }
}

impl From<AskRequest> for ContextRequest {
    fn from(request: AskRequest) -> Self {
        Self {
            vault_path: request.vault_path,
            query: request.query,
            mode: request.mode,
            files: request.files,
            limit: request.limit,
            max_chars: request.max_chars,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskResponse {
    pub answer: String,
}

/// SQLite, vector updates and keyword publication must all succeed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexResponse {
    pub import: ImportSummary,
    pub chunks: ChunkChangeSummary,
    pub rebuild: RebuildSummary,
}

/// Stable error categories shared by the HTTP client and daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    VaultMismatch,
    IndexBusy,
    IndexMissing,
    IndexStale,
    IndexRepairRequired,
    IndexChanged,
    PlanInvalid,
    EvidenceCheckInvalid,
    RunBudgetExceeded,
    RunTimeout,
    LlmNotConfigured,
    LlmAuthentication,
    LlmBalance,
    LlmRateLimited,
    LlmTimeout,
    LlmUnavailable,
    LlmRejected,
    LlmInvalidResponse,
    LlmTruncated,
    AnswerInvalid,
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: ErrorCode,
    pub message: String,
}
