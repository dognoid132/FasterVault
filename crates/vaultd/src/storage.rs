use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use vault_core::{ChunkChangeSummary, ImportSummary, NoteChunk, StoredChunk};

use crate::{PreparedDocument, files::VaultFiles, prepare_documents};

pub(crate) const SCHEMA_VERSION: i64 = 1;
const APPLICATION_ID: i64 = 0x46564c54;
const SCHEMA: &str = "
CREATE TABLE metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    vault_root TEXT NOT NULL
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
    text TEXT NOT NULL,
    start_byte INTEGER NOT NULL CHECK (start_byte >= 0),
    end_byte INTEGER NOT NULL CHECK (end_byte > start_byte),
    start_line INTEGER NOT NULL CHECK (start_line > 0),
    end_line INTEGER NOT NULL CHECK (end_line >= start_line),
    UNIQUE (file_id, ordinal)
);
";
const SELECT_CHUNKS: &str = "
SELECT c.chunk_id, f.file_id, f.revision, f.file_path, c.title, c.text,
       c.start_byte, c.end_byte, c.start_line, c.end_line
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
    pub files: BTreeSet<String>,
    pub chunks: Vec<StoredChunk>,
}

/// Committed chunk operations. Metadata-only edits keep their chunk identity.
#[derive(Debug, Clone)]
pub struct ChunkChanges {
    pub before: Option<String>,
    pub after: String,
    pub upsert: Vec<StoredChunk>,
    pub deleted: Vec<i64>,
}

#[derive(Debug)]
pub struct ImportOutcome {
    pub files: ImportSummary,
    pub chunks: ChunkChangeSummary,
    pub changes: ChunkChanges,
}

/// Synchronous snapshot storage for one Vault, independent of CLI and HTTP.
pub struct SqliteStore {
    connection: Connection,
    database_path: PathBuf,
    writable: bool,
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

    pub(crate) fn read_snapshot(&mut self) -> Result<ReadSnapshot<'_>> {
        let transaction = self.connection.transaction()?;
        let vault_root: String = transaction
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1",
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
            files,
            chunks,
        })
    }

    /// Creates parent directories and initializes only an empty database.
    pub fn open(path: &Path) -> Result<Self> {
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
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        validate_schema(&transaction)?;
        transaction.commit()?;
        Ok(Self {
            connection,
            database_path,
            writable: true,
        })
    }

    /// Opens an existing snapshot without creating or changing its schema.
    pub fn open_existing(path: &Path) -> Result<Self> {
        validate_database_path(path)?;
        let database_path = database_path(path, false)?;
        let connection =
            Connection::open_with_flags(&database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&connection)?;
        validate_schema(&connection)?;
        Ok(Self {
            connection,
            database_path,
            writable: false,
        })
    }

    /// Prepares every selected source before atomically importing the batch.
    /// An empty selection performs full synchronization, including deletions.
    pub fn import(&mut self, root: &Path, requested: &[PathBuf]) -> Result<ImportSummary> {
        self.import_with_hook(root, requested, || {})
    }

    /// Reports exact committed operations for derived keyword and vector indexes.
    pub fn import_delta(&mut self, root: &Path, requested: &[PathBuf]) -> Result<ImportOutcome> {
        self.import_delta_with_hook(root, requested, || {})
    }

    fn import_with_hook(
        &mut self,
        root: &Path,
        requested: &[PathBuf],
        after_prepare: impl FnOnce(),
    ) -> Result<ImportSummary> {
        self.import_delta_with_hook(root, requested, after_prepare)
            .map(|outcome| outcome.files)
    }

    fn import_delta_with_hook(
        &mut self,
        root: &Path,
        requested: &[PathBuf],
        after_prepare: impl FnOnce(),
    ) -> Result<ImportOutcome> {
        if !self.writable {
            return Err(StoreError::Invalid(
                "cannot import through a read-only connection".into(),
            ));
        }
        let _guard = try_import_lock(&self.database_path)?;
        let vault = VaultFiles::new(root)?;
        let root = path_text(vault.root())?.to_owned();
        let documents = prepare_documents(&vault, requested)?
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
        let bound: Option<String> = transaction
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let before_chunks = read_chunks(&transaction)?;
        let before = if bound.is_some() {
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
        transaction.commit()?;
        Ok(ImportOutcome {
            files: summary,
            chunks: chunk_summary,
            changes: ChunkChanges {
                before,
                after,
                upsert,
                deleted,
            },
        })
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
fn try_import_lock(path: &Path) -> Result<fs::File> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".import.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(name))?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(file),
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

fn validate_schema(connection: &Connection) -> Result<()> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(StoreError::Invalid(format!(
            "unsupported schema version {version}"
        )));
    }
    let application_id: i64 =
        connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if application_id != APPLICATION_ID {
        return Err(StoreError::Invalid("unrecognized database format".into()));
    }
    // Also reject a versioned database whose required tables or fields are missing.
    connection.prepare("SELECT singleton, vault_root FROM metadata LIMIT 0")?;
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
    let encoded = serde_json::to_vec(&(SCHEMA_VERSION, root, &files, chunks))?;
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
            .entry((stored.chunk.title.as_ref(), stored.chunk.text.as_str()))
            .or_default()
            .push_back(index);
    }
    let matched: Vec<_> = document
        .chunks
        .iter()
        .map(|chunk| {
            exact
                .get_mut(&(chunk.title.as_ref(), chunk.text.as_str()))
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
    let mut insert = transaction.prepare("INSERT INTO chunks (file_id, ordinal, title, text, start_byte, end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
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
                sql_integer(chunk.end_line)?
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
