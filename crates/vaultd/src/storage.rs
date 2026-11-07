use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use vault_core::{ChunkChangeSummary, ImportSummary, NoteChunk, StoredChunk};

use crate::{ChunkingConfig, PreparedDocument, files::VaultFiles, prepare_documents_with_config};

pub(crate) const SCHEMA_VERSION: i64 = 3;
const APPLICATION_ID: i64 = 0x46564c54;
const SCHEMA: &str = "
CREATE TABLE index_config (singleton INTEGER PRIMARY KEY CHECK(singleton = 1), profile TEXT NOT NULL);
CREATE TABLE metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    vault_root TEXT NOT NULL,
    service_managed INTEGER NOT NULL DEFAULT 0 CHECK (service_managed IN (0, 1)),
    imported INTEGER NOT NULL DEFAULT 1 CHECK (imported IN (0, 1))
);
CREATE TABLE files (
    file_id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_path TEXT NOT NULL UNIQUE,
    content_hash TEXT NOT NULL CHECK (length(content_hash) = 64),
    revision INTEGER NOT NULL CHECK (revision > 0),
    source_text TEXT NOT NULL
);
CREATE TABLE chunks (
    chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(file_id) ON DELETE CASCADE,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    title TEXT,
    heading_path TEXT NOT NULL DEFAULT '[]',
    text TEXT NOT NULL,
    start_byte INTEGER NOT NULL CHECK (start_byte >= 0),
    end_byte INTEGER NOT NULL CHECK (end_byte > start_byte),
    start_line INTEGER NOT NULL CHECK (start_line > 0),
    end_line INTEGER NOT NULL CHECK (end_line >= start_line),
    UNIQUE (file_id, ordinal)
);
CREATE TABLE pending_update (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    record TEXT NOT NULL
);
";
const SELECT_CHUNKS: &str = "
SELECT c.chunk_id, f.file_id, f.revision, f.file_path, c.title, c.text,
       c.start_byte, c.end_byte, c.start_line, c.end_line, c.heading_path
FROM chunks c JOIN files f ON f.file_id = c.file_id";

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Invalid(String),
    ImportBusy(PathBuf),
    NotImported,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Sqlite(error) => write!(f, "SQLite: {error}"),
            Self::Json(error) => write!(f, "snapshot serialization: {error}"),
            Self::Invalid(message) => write!(f, "{message}"),
            Self::NotImported => write!(f, "database has no imported Vault; run import first"),
            Self::ImportBusy(path) => write!(
                f,
                "import is busy for {}; retry after the current import finishes",
                path.display()
            ),
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Invalid(_) | Self::ImportBusy(_) | Self::NotImported => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Keeps the SQLite read transaction alive for fingerprinting and source lookup.
pub(crate) struct ReadSnapshot<'a> {
    _transaction: rusqlite::Transaction<'a>,
    pub vault_root: String,
    pub fingerprint: String,
    pub profile: String,
    pub files: BTreeSet<String>,
    pub chunks: Vec<StoredChunk>,
}

/// Committed chunk operations. Metadata-only edits keep their chunk identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkChanges {
    pub before: Option<String>,
    pub after: String,
    pub upsert: Vec<StoredChunk>,
    pub deleted: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportOutcome {
    pub files: ImportSummary,
    pub chunks: ChunkChangeSummary,
    pub changes: ChunkChanges,
}

/// The exact committed work, independent of later edits to the source files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingUpdate {
    pub format: u32,
    pub profile: String,
    pub vault_root: String,
    pub files: Vec<PathBuf>,
    pub outcome: ImportOutcome,
}

impl PendingUpdate {
    pub fn generation(&self) -> String {
        format!("generation-update-{}", self.outcome.changes.after)
    }
}

/// Synchronous snapshot storage for one Vault, independent of CLI and HTTP.
pub struct SqliteStore {
    connection: Connection,
    database_path: PathBuf,
    writable: bool,
    service_access: bool,
    config: ChunkingConfig,
}

impl SqliteStore {
    pub(crate) fn check_vault(&self, root: &Path) -> Result<()> {
        let bound: Option<String> = self
            .connection
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(bound) = bound
            && Path::new(&bound) != root
        {
            return Err(StoreError::Invalid(format!(
                "database belongs to Vault '{bound}', not '{}'",
                root.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn is_imported(&self) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE singleton = 1 AND imported = 1)",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn read_snapshot(&mut self) -> Result<ReadSnapshot<'_>> {
        let profile = self.config.fingerprint();
        let transaction = self.connection.transaction()?;
        let vault_root: String = transaction
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1 AND imported = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotImported)?;
        let chunks = read_chunks(&transaction)?;
        let (fingerprint, files) = snapshot_identity(&transaction, &vault_root, &chunks)?;
        Ok(ReadSnapshot {
            _transaction: transaction,
            vault_root,
            fingerprint,
            profile,
            files,
            chunks,
        })
    }

    /// Creates parent directories and initializes only an empty database.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_config(path, ChunkingConfig::default())
    }

    pub fn open_with_config(path: &Path, config: ChunkingConfig) -> Result<Self> {
        config.validate()?;
        validate_database_path(path)?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot create {}: {error}", parent.display()),
                )
            })?;
        }
        let database_path = database_path(path, true)?;
        let mut connection = Connection::open(&database_path)?;
        configure(&connection)?;
        // Serialize initialization with other writers; never repair an unknown database.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == 0 {
            let tables: i64 = transaction.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )?;
            let application_id: i64 =
                transaction.query_row("PRAGMA application_id", [], |row| row.get(0))?;
            if tables != 0 || application_id != 0 {
                return Err(StoreError::Invalid("unrecognized database format".into()));
            }
            transaction.execute_batch(SCHEMA)?;
            transaction.execute(
                "INSERT INTO index_config VALUES (1, ?1)",
                [config.fingerprint()],
            )?;
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        validate_schema(&transaction)?;
        validate_profile(&transaction, &config)?;
        transaction.commit()?;
        Ok(Self {
            connection,
            database_path,
            writable: true,
            service_access: false,
            config,
        })
    }

    /// Opens an existing snapshot without creating or changing its schema.
    pub fn open_existing(path: &Path) -> Result<Self> {
        Self::open_existing_with_config(path, ChunkingConfig::default())
    }

    pub fn open_existing_with_config(path: &Path, config: ChunkingConfig) -> Result<Self> {
        config.validate()?;
        validate_database_path(path)?;
        let database_path = database_path(path, false)?;
        let connection =
            Connection::open_with_flags(&database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&connection)?;
        validate_schema(&connection)?;
        validate_profile(&connection, &config)?;
        Ok(Self {
            connection,
            database_path,
            writable: false,
            service_access: false,
            config,
        })
    }

    /// Prepares every selected source before atomically importing the batch.
    /// An empty selection performs full synchronization, including deletions.
    pub fn import(&mut self, root: &Path, requested: &[PathBuf]) -> Result<ImportSummary> {
        self.import_with_hook(root, requested, || {})
    }

    /// Reports exact committed operations for derived keyword and vector indexes.
    pub fn import_delta(&mut self, root: &Path, requested: &[PathBuf]) -> Result<ImportOutcome> {
        self.import_batch(root, requested, || {}, false)
    }

    fn import_with_hook(
        &mut self,
        root: &Path,
        requested: &[PathBuf],
        after_prepare: impl FnOnce(),
    ) -> Result<ImportSummary> {
        self.import_batch(root, requested, after_prepare, false)
            .map(|outcome| outcome.files)
    }

    pub(crate) fn import_pending(
        &mut self,
        root: &Path,
        requested: &[PathBuf],
    ) -> Result<ImportOutcome> {
        self.import_batch(root, requested, || {}, true)
    }

    fn import_batch(
        &mut self,
        root: &Path,
        requested: &[PathBuf],
        after_prepare: impl FnOnce(),
        persist: bool,
    ) -> Result<ImportOutcome> {
        if !self.writable {
            return Err(StoreError::Invalid(
                "cannot import through a read-only connection".into(),
            ));
        }
        let _guard = try_import_lock(&self.database_path)?;
        if !persist {
            self.require_standalone()?;
        } else if !self.service_access {
            return Err(StoreError::Invalid(
                "pending imports require service ownership".into(),
            ));
        } else {
            self.require_no_pending()?;
        }
        let vault = VaultFiles::new(root)?;
        let root = path_text(vault.root())?.to_owned();
        let documents = prepare_documents_with_config(&vault, requested, &self.config)?
            .into_iter()
            .map(|document| {
                let hash = format!("{:x}", Sha256::digest(document.source.text.as_bytes()));
                (document, hash)
            })
            .collect::<Vec<_>>();
        after_prepare();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending: bool =
            transaction.query_row("SELECT EXISTS(SELECT 1 FROM pending_update)", [], |row| {
                row.get(0)
            })?;
        if pending {
            return Err(StoreError::Invalid(
                "unfinished index update; run index to repair it first".into(),
            ));
        }
        let bound: Option<String> = transaction
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let before_chunks = read_chunks(&transaction)?;
        let imported: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE imported = 1)",
            [],
            |row| row.get(0),
        )?;
        let before = if imported {
            Some(snapshot_identity(&transaction, &root, &before_chunks)?.0)
        } else {
            None
        };
        match bound {
            Some(bound) if bound != root => {
                return Err(StoreError::Invalid(format!(
                    "database belongs to Vault '{bound}', not '{root}'"
                )));
            }
            None => {
                transaction.execute(
                    "INSERT INTO metadata (singleton, vault_root) VALUES (1, ?1)",
                    [&root],
                )?;
            }
            _ => {}
        }
        transaction.execute("UPDATE metadata SET imported = 1 WHERE singleton = 1", [])?;

        let mut summary = ImportSummary::default();
        let mut chunk_summary = ChunkChangeSummary::default();
        let mut selected = BTreeSet::new();
        for (document, hash) in &documents {
            selected.insert(path_text(&document.source.file_path)?.to_owned());
            import_document(
                &transaction,
                document,
                hash,
                &mut summary,
                &mut chunk_summary,
            )?;
        }
        if requested.is_empty() {
            // Collect first so no statement remains active while deleting rows.
            let paths = transaction
                .prepare("SELECT file_path FROM files")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for path in paths {
                if !selected.contains(&path) {
                    summary.deleted +=
                        transaction.execute("DELETE FROM files WHERE file_path = ?1", [&path])?;
                }
            }
        }
        let after_chunks = read_chunks(&transaction)?;
        summary.total_chunks = after_chunks.len();
        let (after, _) = snapshot_identity(&transaction, &root, &after_chunks)?;
        let old: HashMap<_, _> = before_chunks
            .iter()
            .map(|stored| (stored.chunk_id, stored))
            .collect();
        let current: BTreeSet<_> = after_chunks.iter().map(|stored| stored.chunk_id).collect();
        let upsert: Vec<_> = after_chunks
            .iter()
            .filter(|stored| !old.contains_key(&stored.chunk_id))
            .cloned()
            .collect();
        let deleted: Vec<_> = before_chunks
            .iter()
            .filter(|stored| !current.contains(&stored.chunk_id))
            .map(|stored| stored.chunk_id)
            .collect();
        chunk_summary.added = upsert.len() - chunk_summary.updated;
        chunk_summary.deleted = deleted.len() - chunk_summary.updated;
        let outcome = ImportOutcome {
            files: summary,
            chunks: chunk_summary,
            changes: ChunkChanges {
                before,
                after,
                upsert,
                deleted,
            },
        };
        if persist && outcome.changes.before.as_deref() != Some(outcome.changes.after.as_str()) {
            let pending = PendingUpdate {
                format: 2,
                profile: self.config.fingerprint(),
                vault_root: root,
                files: requested.to_vec(),
                outcome: outcome.clone(),
            };
            transaction.execute(
                "INSERT INTO pending_update (singleton, record) VALUES (1, ?1)",
                [serde_json::to_string(&pending)?],
            )?;
        }
        transaction.commit()?;
        Ok(outcome)
    }

    pub(crate) fn open_service(path: &Path, root: &Path, config: ChunkingConfig) -> Result<Self> {
        let mut store = Self::open_with_config(path, config)?;
        let _guard = try_import_lock(&store.database_path)?;
        store.check_vault(root)?;
        let transaction = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute("INSERT INTO metadata (singleton, vault_root, service_managed, imported) VALUES (1, ?1, 1, 0) ON CONFLICT(singleton) DO UPDATE SET service_managed = 1", [path_text(root)?])?;
        transaction.commit()?;
        store.service_access = true;
        Ok(store)
    }

    pub(crate) fn require_standalone(&self) -> Result<()> {
        let managed: Option<bool> = self
            .connection
            .query_row(
                "SELECT service_managed FROM metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if managed == Some(true) {
            return Err(StoreError::Invalid("service-managed database: use vault index; examples require independent development storage".into()));
        }
        self.require_no_pending()
    }

    pub(crate) fn standalone_build_guard(&self) -> Result<ImportGuard> {
        let guard = try_import_lock(&self.database_path)?;
        self.require_standalone()?;
        Ok(guard)
    }

    pub(crate) fn require_no_pending(&self) -> Result<()> {
        if self.has_pending()? {
            return Err(StoreError::Invalid(
                "unfinished index update; run index to repair it first".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn has_pending(&self) -> Result<bool> {
        Ok(self
            .connection
            .query_row("SELECT EXISTS(SELECT 1 FROM pending_update)", [], |row| {
                row.get(0)
            })?)
    }

    pub(crate) fn pending(&mut self) -> Result<Option<PendingUpdate>> {
        let record: Option<String> = self
            .connection
            .query_row(
                "SELECT record FROM pending_update WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(record) = record else {
            return Ok(None);
        };
        let pending: PendingUpdate = serde_json::from_str(&record)?;
        let snapshot = self.read_snapshot()?;
        let changes = &pending.outcome.changes;
        let fingerprint_valid = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        };
        if pending.format != 2
            || pending.profile != snapshot.profile
            || pending.vault_root != snapshot.vault_root
            || changes.after != snapshot.fingerprint
            || !fingerprint_valid(&changes.after)
            || changes
                .before
                .as_ref()
                .is_some_and(|v| !fingerprint_valid(v) || v == &changes.after)
            || pending.outcome.files.total_chunks != snapshot.chunks.len()
        {
            return Err(StoreError::Invalid(
                "pending update has incompatible format, Vault or target snapshot".into(),
            ));
        }
        let current: HashMap<_, _> = snapshot.chunks.iter().map(|c| (c.chunk_id, c)).collect();
        let mut seen = BTreeSet::new();
        if changes
            .upsert
            .iter()
            .any(|c| !seen.insert(c.chunk_id) || current.get(&c.chunk_id).copied() != Some(c))
            || changes
                .deleted
                .iter()
                .any(|id| *id <= 0 || !seen.insert(*id) || current.contains_key(id))
            || pending.files.iter().any(|p| {
                p.as_os_str().is_empty()
                    || p.components().any(|c| {
                        !matches!(
                            c,
                            std::path::Component::Normal(_) | std::path::Component::CurDir
                        )
                    })
            })
        {
            return Err(StoreError::Invalid(
                "pending update contains invalid chunk operations or file scope".into(),
            ));
        }
        Ok(Some(pending))
    }

    pub(crate) fn clear_pending(&mut self, expected: &PendingUpdate) -> Result<()> {
        if !self.service_access {
            return Err(StoreError::Invalid(
                "clearing pending requires service ownership".into(),
            ));
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let root = path_text(Path::new(&expected.vault_root))?;
        let chunks = read_chunks(&transaction)?;
        if snapshot_identity(&transaction, root, &chunks)?.0 != expected.outcome.changes.after {
            return Err(StoreError::Invalid(
                "SQLite changed before clearing pending update".into(),
            ));
        }
        let count = transaction.execute(
            "DELETE FROM pending_update WHERE singleton = 1 AND record = ?1",
            [serde_json::to_string(expected)?],
        )?;
        if count != 1 {
            return Err(StoreError::Invalid(
                "pending update changed before completion".into(),
            ));
        }
        transaction.commit()?;
        Ok(())
    }

    /// Lists stored chunks in deterministic path and source order.
    pub fn list(&self) -> Result<Vec<StoredChunk>> {
        let mut statement = self
            .connection
            .prepare(&format!("{SELECT_CHUNKS} ORDER BY f.file_path, c.ordinal"))?;
        Ok(statement
            .query_map([], stored_chunk)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Resolves a persistent ID from the snapshot, without reading the Vault.
    pub fn get(&self, chunk_id: i64) -> Result<StoredChunk> {
        if chunk_id <= 0 {
            return Err(StoreError::Invalid("chunk ID must be positive".into()));
        }
        self.connection
            .query_row(
                &format!("{SELECT_CHUNKS} WHERE c.chunk_id = ?1"),
                [chunk_id],
                stored_chunk,
            )
            .optional()?
            .ok_or_else(|| StoreError::Invalid(format!("chunk ID {chunk_id} not found")))
    }
}

fn database_path(path: &Path, writable: bool) -> Result<PathBuf> {
    let resolved = match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound && writable => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::canonicalize(parent)?.join(
                path.file_name()
                    .ok_or_else(|| StoreError::Invalid("database path needs a file name".into()))?,
            )
        }
        Err(error) => return Err(error.into()),
    };
    if let Ok(metadata) = fs::metadata(&resolved)
        && !metadata.is_file()
    {
        return Err(StoreError::Invalid(
            "database path must be a regular file".into(),
        ));
    }
    #[cfg(unix)]
    if writable && let Ok(metadata) = fs::metadata(&resolved) {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Err(StoreError::Invalid(
                "writable databases must not have hard links".into(),
            ));
        }
    }
    Ok(resolved)
}

// The stable sidecar is never deleted: all connections must lock the same file identity.
pub(crate) struct ImportGuard(fs::File);

impl Drop for ImportGuard {
    fn drop(&mut self) {
        // A concurrent child spawn can inherit the open file until exec closes it.
        // Unlock explicitly rather than waiting for every duplicate to close.
        let _ = FileExt::unlock(&self.0);
    }
}

fn try_import_lock(path: &Path) -> Result<ImportGuard> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".import.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(name))?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(ImportGuard(file)),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Err(StoreError::ImportBusy(path.to_path_buf()))
        }
        Err(error) => Err(error.into()),
    }
}

fn configure(connection: &Connection) -> Result<()> {
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    Ok(())
}

fn validate_profile(connection: &Connection, config: &ChunkingConfig) -> Result<()> {
    let profile: String = connection.query_row(
        "SELECT profile FROM index_config WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    if profile != config.fingerprint() {
        return Err(StoreError::Invalid("index profile mismatch; initialize fresh storage instead of reusing unchanged file hashes".into()));
    }
    Ok(())
}

fn validate_schema(connection: &Connection) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(StoreError::Invalid(format!(
            "unsupported schema version {version}; initialize a new data directory with an empty Qdrant collection; automatic migration is not supported"
        )));
    }
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if application_id != APPLICATION_ID {
        return Err(StoreError::Invalid("unrecognized database format".into()));
    }
    // Also reject a versioned database whose required tables or fields are missing.
    connection
        .prepare("SELECT singleton, vault_root, service_managed, imported FROM metadata LIMIT 0")?;
    connection.prepare("SELECT singleton, record FROM pending_update LIMIT 0")?;
    connection
        .prepare("SELECT file_path, content_hash, source_text, revision FROM files LIMIT 0")?;
    connection.prepare(&format!("{SELECT_CHUNKS} ORDER BY c.ordinal LIMIT 0"))?;
    let integrity: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(StoreError::Invalid(format!(
            "database integrity check failed: {integrity}"
        )));
    }
    if connection
        .prepare("PRAGMA foreign_key_check")?
        .query([])?
        .next()?
        .is_some()
    {
        return Err(StoreError::Invalid(
            "database contains broken file references".into(),
        ));
    }
    Ok(())
}

fn read_chunks(connection: &Connection) -> Result<Vec<StoredChunk>> {
    Ok(connection
        .prepare(&format!("{SELECT_CHUNKS} ORDER BY c.chunk_id"))?
        .query_map([], stored_chunk)?
        .collect::<rusqlite::Result<_>>()?)
}

fn snapshot_identity(
    connection: &Connection,
    root: &str,
    chunks: &[StoredChunk],
) -> Result<(String, BTreeSet<String>)> {
    let files = connection
        .prepare("SELECT file_id, file_path, content_hash, revision FROM files ORDER BY file_path")?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let profile: String = connection.query_row(
        "SELECT profile FROM index_config WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    let encoded = serde_json::to_vec(&(SCHEMA_VERSION, profile, root, &files, chunks))?;
    Ok((
        format!("{:x}", Sha256::digest(&encoded)),
        files.into_iter().map(|(_, path, _, _)| path).collect(),
    ))
}

fn import_document(
    transaction: &rusqlite::Transaction<'_>,
    document: &PreparedDocument,
    hash: &str,
    summary: &mut ImportSummary,
    chunks: &mut ChunkChangeSummary,
) -> Result<()> {
    let source = &document.source;
    let path = path_text(&source.file_path)?;
    let existing: Option<(i64, String, i64)> = transaction
        .query_row(
            "SELECT file_id, content_hash, revision FROM files WHERE file_path = ?1",
            [path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let file_id = match existing {
        Some((file_id, previous_hash, _)) if previous_hash == hash => {
            summary.unchanged += 1;
            chunks.unchanged += transaction.query_row(
                "SELECT count(*) FROM chunks WHERE file_id = ?1",
                [file_id],
                |row| read_position(row, 0),
            )?;
            return Ok(());
        }
        Some((file_id, _, revision)) => {
            let revision = revision
                .checked_add(1)
                .ok_or_else(|| StoreError::Invalid("file revision overflow".into()))?;
            transaction.execute(
                "UPDATE files SET content_hash = ?1, revision = ?2, source_text = ?3 WHERE file_id = ?4",
                params![hash, revision, source.text, file_id],
            )?;
            summary.updated += 1;
            file_id
        }
        None => {
            transaction.execute(
                "INSERT INTO files (file_path, content_hash, revision, source_text) VALUES (?1, ?2, 1, ?3)",
                params![path, hash, source.text],
            )?;
            summary.added += 1;
            transaction.last_insert_rowid()
        }
    };
    let old = transaction
        .prepare(&format!(
            "{SELECT_CHUNKS} WHERE f.file_id = ?1 ORDER BY c.ordinal"
        ))?
        .query_map([file_id], stored_chunk)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut exact: HashMap<_, VecDeque<usize>> = HashMap::new();
    for (index, stored) in old.iter().enumerate() {
        exact
            .entry((
                stored.chunk.title.as_ref(),
                stored.chunk.heading_path.as_slice(),
                stored.chunk.text.as_str(),
            ))
            .or_default()
            .push_back(index);
    }
    let matched: Vec<_> = document
        .chunks
        .iter()
        .map(|chunk| {
            exact
                .get_mut(&(
                    chunk.title.as_ref(),
                    chunk.heading_path.as_slice(),
                    chunk.text.as_str(),
                ))
                .and_then(VecDeque::pop_front)
        })
        .collect();
    let retained: BTreeSet<_> = matched.iter().flatten().copied().collect();
    let mut replacements: HashMap<_, usize> = HashMap::new();
    for (index, stored) in old.iter().enumerate() {
        if !retained.contains(&index) {
            *replacements.entry(stored.chunk.title.as_ref()).or_default() += 1;
        }
    }
    // Move old ordinals out of the destination range before reordering retained rows.
    if !old.is_empty() {
        let maximum: i64 = transaction.query_row(
            "SELECT max(ordinal) FROM chunks WHERE file_id = ?1",
            [file_id],
            |row| row.get(0),
        )?;
        let shift = maximum
            .checked_add(sql_integer(document.chunks.len())?)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| StoreError::Invalid("chunk ordinal overflow".into()))?;
        maximum
            .checked_add(shift)
            .ok_or_else(|| StoreError::Invalid("chunk ordinal overflow".into()))?;
        transaction.execute(
            "UPDATE chunks SET ordinal = ordinal + ?1 WHERE file_id = ?2",
            params![shift, file_id],
        )?;
    }
    let mut insert = transaction.prepare("INSERT INTO chunks (file_id, ordinal, title, text, start_byte, end_byte, start_line, end_line, heading_path) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?;
    for (ordinal, (chunk, previous)) in document.chunks.iter().zip(&matched).enumerate() {
        if let Some(index) = previous {
            transaction.execute("UPDATE chunks SET ordinal = ?1, start_byte = ?2, end_byte = ?3, start_line = ?4, end_line = ?5 WHERE chunk_id = ?6", params![sql_integer(ordinal)?, sql_integer(chunk.start_byte)?, sql_integer(chunk.end_byte)?, sql_integer(chunk.start_line)?, sql_integer(chunk.end_line)?, old[*index].chunk_id])?;
            chunks.unchanged += 1;
        } else {
            if let Some(count) = replacements.get_mut(&chunk.title.as_ref())
                && *count > 0
            {
                *count -= 1;
                chunks.updated += 1;
            }
            insert.execute(params![
                file_id,
                sql_integer(ordinal)?,
                chunk.title,
                chunk.text,
                sql_integer(chunk.start_byte)?,
                sql_integer(chunk.end_byte)?,
                sql_integer(chunk.start_line)?,
                sql_integer(chunk.end_line)?,
                serde_json::to_string(&chunk.heading_path)?
            ])?;
        }
    }
    for (index, stored) in old.iter().enumerate() {
        if !retained.contains(&index) {
            transaction.execute("DELETE FROM chunks WHERE chunk_id = ?1", [stored.chunk_id])?;
        }
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| StoreError::Invalid(format!("path is not valid UTF-8: {}", path.display())))
}

fn sql_integer(value: usize) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| StoreError::Invalid("source position exceeds SQLite integer range".into()))
}

fn stored_chunk(row: &Row<'_>) -> rusqlite::Result<StoredChunk> {
    Ok(StoredChunk {
        chunk_id: row.get(0)?,
        file_id: row.get(1)?,
        revision: row.get(2)?,
        chunk: NoteChunk {
            file_path: PathBuf::from(row.get::<_, String>(3)?),
            title: row.get(4)?,
            heading_path: {
                let json: String = row.get(10)?;
                serde_json::from_str(&json).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?
            },
            text: row.get(5)?,
            start_byte: read_position(row, 6)?,
            end_byte: read_position(row, 7)?,
            start_line: read_position(row, 8)?,
            end_line: read_position(row, 9)?,
        },
    })
}

fn read_position(row: &Row<'_>, index: usize) -> rusqlite::Result<usize> {
    let value: i64 = row.get(index)?;
    usize::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn validate_database_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        return Err(StoreError::Invalid(
            "database path must name a persistent file".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        thread,
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        vault: PathBuf,
        db: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "fastervault-import-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let vault = root.join("vault");
            fs::create_dir_all(&vault).unwrap();
            fs::write(vault.join("note.md"), "version 1").unwrap();
            Self {
                db: root.join("metadata.sqlite"),
                root,
                vault,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn import_guard_releases_lock_even_if_a_child_inherited_the_file_description() {
        let f = Fixture::new();
        let store = SqliteStore::open(&f.db).unwrap();
        let guard = try_import_lock(&store.database_path).unwrap();
        let inherited = guard.0.try_clone().unwrap();
        drop(guard);
        let next = try_import_lock(&store.database_path).unwrap();
        drop(next);
        drop(inherited);
    }

    #[test]
    fn pending_commit_survives_reopen_and_refuses_replacement() {
        let f = Fixture::new();
        let mut store = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        store.import_pending(&f.vault, &[]).unwrap();
        let original = store.pending().unwrap().unwrap();
        fs::write(f.vault.join("note.md"), "later disk contents").unwrap();
        assert!(store.import_pending(&f.vault, &[]).is_err());
        drop(store);
        let mut reopened = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        let pending = reopened.pending().unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&pending).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert_eq!(pending.outcome.changes.upsert[0].chunk.text, "version 1");
        reopened.clear_pending(&pending).unwrap();
        assert!(!reopened.has_pending().unwrap());
    }

    #[test]
    fn pending_insert_failure_rolls_back_snapshot_and_binding() {
        let f = Fixture::new();
        let mut store = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_pending BEFORE INSERT ON pending_update BEGIN SELECT RAISE(ABORT, 'injected pending failure'); END;").unwrap();
        assert!(store.import_pending(&f.vault, &[]).is_err());
        assert!(store.list().unwrap().is_empty());
        assert!(!store.has_pending().unwrap());
        assert!(matches!(
            store.read_snapshot(),
            Err(StoreError::NotImported)
        ));
        store
            .connection
            .execute_batch("DROP TRIGGER fail_pending")
            .unwrap();
        store.import_pending(&f.vault, &[]).unwrap();
        let pending = store.pending().unwrap().unwrap();
        store.clear_pending(&pending).unwrap();
        let before = store.list().unwrap();
        fs::write(f.vault.join("note.md"), "version 2").unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_pending BEFORE INSERT ON pending_update BEGIN SELECT RAISE(ABORT, 'injected pending failure'); END;").unwrap();
        assert!(store.import_pending(&f.vault, &[]).is_err());
        assert_eq!(store.list().unwrap(), before);
        assert!(!store.has_pending().unwrap());
    }

    #[test]
    fn metadata_and_empty_file_changes_are_pending_but_unchanged_import_is_not() {
        let f = Fixture::new();
        let mut store = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        for text in ["version 1", "---\ntag: one\n---\nversion 1", ""] {
            fs::write(f.vault.join("note.md"), text).unwrap();
            store.import_pending(&f.vault, &[]).unwrap();
            let pending = store.pending().unwrap().unwrap();
            if text.starts_with("---") {
                assert!(pending.outcome.changes.upsert.is_empty());
            }
            store.clear_pending(&pending).unwrap();
            store.import_pending(&f.vault, &[]).unwrap();
            assert!(!store.has_pending().unwrap());
        }
        fs::remove_file(f.vault.join("note.md")).unwrap();
        store.import_pending(&f.vault, &[]).unwrap();
        let pending = store.pending().unwrap().unwrap();
        assert!(pending.outcome.changes.upsert.is_empty());
        assert!(pending.outcome.changes.deleted.is_empty());
        assert_eq!(pending.outcome.files.deleted, 1);
    }

    #[test]
    fn invalid_pending_format_vault_or_target_is_never_replayed_or_overwritten() {
        let f = Fixture::new();
        let mut store = SqliteStore::open_service(
            &f.db,
            &fs::canonicalize(&f.vault).unwrap(),
            crate::ChunkingConfig::default(),
        )
        .unwrap();
        store.import_pending(&f.vault, &[]).unwrap();
        let original = store.pending().unwrap().unwrap();
        for field in ["format", "profile", "vault", "target", "operations"] {
            let mut pending = original.clone();
            match field {
                "format" => pending.format = 99,
                "profile" => pending.profile = "0".repeat(64),
                "vault" => pending.vault_root = "/different/vault".into(),
                "target" => pending.outcome.changes.after = "0".repeat(64),
                _ => pending.outcome.changes.upsert[0].chunk.text = "tampered".into(),
            }
            store
                .connection
                .execute(
                    "UPDATE pending_update SET record = ?1",
                    [serde_json::to_string(&pending).unwrap()],
                )
                .unwrap();
            assert!(store.pending().is_err());
            assert!(store.import_pending(&f.vault, &[]).is_err());
            assert!(store.has_pending().unwrap());
        }
    }

    #[test]
    fn paused_old_import_rejects_new_import_and_retry_keeps_new_text() {
        let f = Fixture::new();
        let mut a = SqliteStore::open(&f.db).unwrap();
        a.import(&f.vault, &[]).unwrap();
        let mut b = SqliteStore::open(&f.db).unwrap();
        // A captures version 2; a later request sees version 3 on disk.
        fs::write(f.vault.join("note.md"), "version 2").unwrap();
        let before = b.list().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let timeout = Duration::from_secs(10);
        thread::scope(|scope| {
            let vault = &f.vault;
            let first = scope.spawn(move || {
                a.import_with_hook(vault, &[], || {
                    ready_tx.send(()).unwrap();
                    finish_rx.recv_timeout(timeout).unwrap();
                })
            });
            ready_rx.recv_timeout(timeout).unwrap();
            fs::write(f.vault.join("note.md"), "version 3").unwrap();
            let rejected = b.import(&f.vault, &[]);
            let unchanged = b.list().unwrap();
            // Release A even if an assertion fails, so a regression cannot hang this test.
            finish_tx.send(()).unwrap();
            let first_result = first.join().unwrap();
            assert!(matches!(rejected, Err(StoreError::ImportBusy(_))));
            assert_eq!(unchanged, before);
            assert_eq!(first_result.unwrap().updated, 1);
        });
        assert_eq!(b.list().unwrap()[0].chunk.text, "version 2");
        assert_eq!(b.import(&f.vault, &[]).unwrap().updated, 1);
        let final_chunks = b.list().unwrap();
        assert_eq!(final_chunks[0].chunk.text, "version 3");
        assert_eq!(final_chunks[0].revision, before[0].revision + 2);
    }

    #[test]
    fn import_errors_release_lock_and_readonly_does_not_create_it() {
        let f = Fixture::new();
        let mut store = SqliteStore::open(&f.db).unwrap();
        assert!(
            store
                .import(&f.vault, &[PathBuf::from("missing.md")])
                .is_err()
        );
        store.import(&f.vault, &[]).unwrap();
        store.connection.execute_batch("CREATE TRIGGER fail_update BEFORE UPDATE ON files BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        fs::write(f.vault.join("note.md"), "new").unwrap();
        assert!(store.import(&f.vault, &[]).is_err());
        let guard = try_import_lock(&store.database_path).unwrap();
        drop(guard);
        store
            .connection
            .execute_batch("DROP TRIGGER fail_update")
            .unwrap();
        store.import(&f.vault, &[]).unwrap();
        let mut name = store.database_path.as_os_str().to_os_string();
        name.push(".import.lock");
        let sidecar = PathBuf::from(name);
        drop(store);
        // Test fixture only: remove an unlocked sidecar to prove reads never create one.
        fs::remove_file(&sidecar).unwrap();
        let mut reader = SqliteStore::open_existing(&f.db).unwrap();
        let chunks = reader.list().unwrap();
        reader.get(chunks[0].chunk_id).unwrap();
        assert!(reader.import(&f.vault, &[]).is_err());
        assert!(!sidecar.exists());
    }

    #[cfg(unix)]
    #[test]
    fn aliases_share_lock_hardlinks_are_rejected_and_other_databases_are_independent() {
        let f = Fixture::new();
        let mut a = SqliteStore::open(&f.db).unwrap();
        a.import(&f.vault, &[]).unwrap();
        let alias = f.root.join("alias.sqlite");
        std::os::unix::fs::symlink(&f.db, &alias).unwrap();
        let mut b = SqliteStore::open(&alias).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for component in cwd.components() {
            if matches!(component, std::path::Component::Normal(_)) {
                relative.push("..");
            }
        }
        relative.push(f.db.strip_prefix("/").unwrap());
        let guard = try_import_lock(&a.database_path).unwrap();
        assert!(matches!(
            b.import(&f.vault, &[]),
            Err(StoreError::ImportBusy(_))
        ));
        for path in [&relative, &alias] {
            let mut connection = SqliteStore::open(path).unwrap();
            assert!(matches!(
                connection.import(&f.vault, &[]),
                Err(StoreError::ImportBusy(_))
            ));
        }
        SqliteStore::open(&f.root.join("other.sqlite"))
            .unwrap()
            .import(&f.vault, &[])
            .unwrap();
        drop(guard);
        b.import(&f.vault, &[]).unwrap();
        let hardlink = f.root.join("hardlink.sqlite");
        fs::hard_link(&f.db, &hardlink).unwrap();
        assert!(
            matches!(SqliteStore::open(&f.db), Err(StoreError::Invalid(message)) if message.contains("hard links"))
        );
        assert!(SqliteStore::open(&hardlink).is_err());
        assert!(SqliteStore::open_existing(&hardlink).is_ok());
    }
}
