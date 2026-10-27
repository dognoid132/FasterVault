use crate::{
    files::resolve_path,
    qdrant::{QdrantError, VectorStore},
    search::{SearchError, SearchIndex},
    storage::{SqliteStore, StoreError},
};
use std::{
    error::Error,
    fmt, fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;
use vault_core::{
    ErrorCode, IndexRequest, IndexResponse, SearchHit, SearchMode, SearchRequest, ServiceStatus,
};

type Result<T> = std::result::Result<T, ServiceError>;

/// One configured Vault. Blocking operations own their connections, never a shared SQLite handle.
#[derive(Clone)]
pub struct VaultService {
    vault: PathBuf,
    database: PathBuf,
    index: PathBuf,
    update: Arc<Mutex<()>>,
    vectors: Arc<dyn VectorStore>,
}

#[derive(Debug)]
pub enum ServiceError {
    InvalidRequest(String),
    VaultMismatch,
    Busy,
    Io(io::Error),
    Storage(StoreError),
    Import(StoreError),
    Rebuild(SearchError),
    Search(SearchError),
    Vector(QdrantError),
    Task(tokio::task::JoinError),
}

impl ServiceError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidRequest(_) => ErrorCode::InvalidRequest,
            Self::VaultMismatch => ErrorCode::VaultMismatch,
            Self::Busy | Self::Import(StoreError::ImportBusy(_)) => ErrorCode::IndexBusy,
            Self::Search(SearchError::Missing | SearchError::Storage(StoreError::NotImported)) => {
                ErrorCode::IndexMissing
            }
            Self::Search(SearchError::Stale) | Self::Rebuild(SearchError::Stale) => {
                ErrorCode::IndexStale
            }
            Self::Search(SearchError::BadRequest(_)) => ErrorCode::InvalidRequest,
            Self::Search(SearchError::Busy) | Self::Rebuild(SearchError::Busy) => {
                ErrorCode::IndexBusy
            }
            Self::Import(StoreError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                ErrorCode::InvalidRequest
            }
            _ => ErrorCode::Internal,
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(f, "{message}"),
            Self::VaultMismatch => write!(
                f,
                "Vault mismatch: request does not match the configured Vault"
            ),
            Self::Busy => write!(f, "index update is busy; retry after it finishes"),
            Self::Io(error) => write!(f, "service I/O: {error}"),
            Self::Storage(error) => write!(f, "cannot open snapshot storage: {error}"),
            Self::Import(error) => write!(f, "index import failed: {error}"),
            Self::Rebuild(error) => write!(
                f,
                "index rebuild failed (SQLite import already committed): {error}"
            ),
            Self::Search(error) => write!(f, "{error}"),
            Self::Vector(error) => write!(
                f,
                "vector index: {error}; cross-store update may be incomplete"
            ),
            Self::Task(error) => write!(f, "blocking operation failed: {error}"),
        }
    }
}

impl Error for ServiceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Storage(error) | Self::Import(error) => Some(error),
            Self::Rebuild(error) | Self::Search(error) => Some(error),
            Self::Vector(error) => Some(error),
            Self::Task(error) => Some(error),
            _ => None,
        }
    }
}

impl VaultService {
    /// Validates actual paths and stored data before the daemon starts listening.
    pub async fn open(
        vault: &Path,
        data_dir: &Path,
        vectors: Arc<dyn VectorStore>,
    ) -> Result<Self> {
        if data_dir.as_os_str().is_empty() {
            return Err(ServiceError::InvalidRequest(
                "data_dir must be a nonempty directory path".into(),
            ));
        }
        let vault = fs::canonicalize(vault).map_err(ServiceError::Io)?;
        if !vault.is_dir() {
            return Err(ServiceError::InvalidRequest(
                "Vault must be a directory".into(),
            ));
        }
        let data_dir = resolve_path(data_dir).map_err(ServiceError::Io)?;
        let database = resolve_path(&data_dir.join("metadata.sqlite")).map_err(ServiceError::Io)?;
        let index = resolve_path(&data_dir.join("tantivy")).map_err(ServiceError::Io)?;
        for path in [&data_dir, &database, &index] {
            if path.starts_with(&vault) {
                return Err(ServiceError::InvalidRequest(format!(
                    "persistent data must be outside the Vault: {}",
                    path.display()
                )));
            }
        }
        let service = Self {
            vault,
            database,
            index,
            update: Arc::new(Mutex::new(())),
            vectors,
        };
        let mut store = service.open_store(true)?;
        // Missing and stale are usable startup states. Corrupt or incompatible indexes are not.
        SearchIndex::new(&service.index)
            .is_ready(&mut store)
            .map_err(ServiceError::Search)?;
        let empty = service
            .vectors
            .ensure_ready(&service.vault)
            .await
            .map_err(ServiceError::Vector)?;
        Self::reject_vector_backfill(&store, empty)?;
        Ok(service)
    }

    pub async fn index(&self, request: IndexRequest) -> Result<IndexResponse> {
        self.index_with_hook(request, || {}).await
    }

    async fn index_with_hook(
        &self,
        request: IndexRequest,
        before_import: impl FnOnce() + Send + 'static,
    ) -> Result<IndexResponse> {
        self.validate_scope(&request.vault_path, &request.files)?;
        let guard = self
            .update
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        let service = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            // Keep admission held even if the HTTP future is dropped while this work runs.
            let _guard = guard;
            before_import();
            let mut store = service.open_store(true)?;
            let empty = runtime
                .block_on(service.vectors.ensure_ready(&service.vault))
                .map_err(ServiceError::Vector)?;
            Self::reject_vector_backfill(&store, empty)?;
            let outcome = store
                .import_delta(&service.vault, &request.files)
                .map_err(ServiceError::Import)?;
            if outcome.changes.before.is_some()
                && !service.index.join("CURRENT").exists()
            {
                return Err(ServiceError::Rebuild(SearchError::Invalid(
                    "SQLite has an existing snapshot but no published keyword index; the previous delta may be lost; rebuild into fresh storage".into()
                )));
            }
            runtime
                .block_on(service.vectors.apply(&outcome.changes.upsert, &outcome.changes.deleted))
                .map_err(ServiceError::Vector)?;
            let rebuild = SearchIndex::new(&service.index)
                .apply_changes(&mut store, &outcome.changes)
                .map_err(ServiceError::Rebuild)?;
            Ok(IndexResponse {
                import: outcome.files,
                chunks: outcome.chunks,
                rebuild,
            })
        })
        .await
        .map_err(ServiceError::Task)?
    }

    pub async fn search(&self, request: SearchRequest) -> Result<Vec<SearchHit>> {
        self.validate_scope(&request.vault_path, &request.files)?;
        if request.query.trim().is_empty() || !(1..=50).contains(&request.limit) {
            return Err(ServiceError::InvalidRequest(
                "query must contain searchable terms and limit must be between 1 and 50".into(),
            ));
        }
        if self.updating() {
            return Err(ServiceError::Busy);
        }
        let service = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            if service.updating() {
                return Err(ServiceError::Busy);
            }
            let mut store = service.open_store(false)?;
            let index = SearchIndex::new(&service.index);
            match request.mode {
                SearchMode::Keyword => {
                    index.search(&mut store, &request.query, request.limit, &request.files)
                }
                SearchMode::Semantic => {
                    index.semantic_search(&mut store, &request.files, |files| {
                        runtime
                            .block_on(service.vectors.search(&request.query, request.limit, files))
                            .map_err(|error| SearchError::Invalid(error.to_string()))
                    })
                }
            }
            .map_err(ServiceError::Search)
        })
        .await
        .map_err(ServiceError::Task)?
    }

    pub async fn status(&self) -> Result<ServiceStatus> {
        // Health and status stay responsive during an update instead of waiting for its writer.
        if self.updating() {
            return Ok(self.status_with(false));
        }
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            if service.updating() {
                return Ok(service.status_with(false));
            }
            let mut store = service.open_store(false)?;
            let ready = SearchIndex::new(&service.index)
                .is_ready(&mut store)
                .map_err(ServiceError::Search)?;
            Ok(service.status_with(ready && !service.updating()))
        })
        .await
        .map_err(ServiceError::Task)?
    }

    fn reject_vector_backfill(store: &SqliteStore, empty: bool) -> Result<()> {
        if empty && !store.list().map_err(ServiceError::Storage)?.is_empty() {
            return Err(ServiceError::Vector(QdrantError(
                "automatic upload of existing SQLite chunks to a new or empty vector collection is not supported; initialize fresh local storage with an empty collection".into(),
            )));
        }
        Ok(())
    }

    fn open_store(&self, writable: bool) -> Result<SqliteStore> {
        let store = if writable {
            SqliteStore::open(&self.database)
        } else {
            SqliteStore::open_existing(&self.database)
        }
        .map_err(ServiceError::Storage)?;
        store
            .check_vault(&self.vault)
            .map_err(ServiceError::Storage)?;
        Ok(store)
    }

    fn validate_scope(&self, vault: &Path, files: &[PathBuf]) -> Result<()> {
        // HTTP requests carry the canonical identity, not a directory to resolve against the server CWD.
        if vault != self.vault {
            return Err(ServiceError::VaultMismatch);
        }
        for path in files {
            if path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(ServiceError::InvalidRequest(
                    "files must be nonempty Vault-relative paths without '..'".into(),
                ));
            }
        }
        Ok(())
    }

    fn updating(&self) -> bool {
        self.update.try_lock().is_err()
    }

    fn status_with(&self, index_ready: bool) -> ServiceStatus {
        ServiceStatus {
            service: "vaultd".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            vault_path: self.vault.display().to_string(),
            index_ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::FakeVectors;
    use std::sync::mpsc;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnected_index_keeps_admission_until_blocking_work_finishes() {
        let root =
            std::env::temp_dir().join(format!("fastervault-disconnect-{}", std::process::id()));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("note.md"), "alpha").unwrap();
        let service =
            VaultService::open(&vault, &root.join("data"), Arc::new(FakeVectors::default()))
                .await
                .unwrap();
        let request = IndexRequest {
            vault_path: service.vault.clone(),
            files: vec![],
        };
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let task_service = service.clone();
        let first = request.clone();
        let task = tokio::spawn(async move {
            task_service
                .index_with_hook(first, move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                })
                .await
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // Dropping the HTTP waiter must not release the writer owned by the blocking task.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(
            service.index(request).await.unwrap_err().code(),
            ErrorCode::IndexBusy
        );
        let search = SearchRequest {
            vault_path: service.vault.clone(),
            files: vec![],
            query: "alpha".into(),
            mode: SearchMode::Keyword,
            limit: 5,
        };
        assert_eq!(
            service.search(search.clone()).await.unwrap_err().code(),
            ErrorCode::IndexBusy
        );
        assert!(!service.status().await.unwrap().index_ready);
        release_tx.send(()).unwrap();
        let completed = service.update.lock().await;
        drop(completed);
        assert!(service.status().await.unwrap().index_ready);
        assert_eq!(service.search(search).await.unwrap().len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
