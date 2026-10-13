use std::{
    collections::BTreeSet,
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use vault_core::{ImportSummary, NoteChunk, StoredChunk};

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
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Sqlite(error) => write!(f, "SQLite: {error}"),
            Self::Json(error) => write!(f, "snapshot serialization: {error}"),
            Self::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Invalid(_) => None,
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

/// Synchronous snapshot storage for one Vault, independent of CLI and HTTP.
pub struct SqliteStore {
    connection: Connection,
}

impl SqliteStore {
    pub(crate) fn read_snapshot(&mut self) -> Result<ReadSnapshot<'_>> {
        let transaction = self.connection.transaction()?;
        let vault_root: String = transaction
            .query_row(
                "SELECT vault_root FROM metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::Invalid("database has no imported Vault; run import first".into())
            })?;
        let file_metadata = transaction
            .prepare(
                "SELECT file_id, file_path, content_hash, revision FROM files ORDER BY file_path",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let chunks = transaction
            .prepare(&format!("{SELECT_CHUNKS} ORDER BY c.chunk_id"))?
            .query_map([], stored_chunk)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let encoded = serde_json::to_vec(&(SCHEMA_VERSION, &vault_root, &file_metadata, &chunks))?;
        let fingerprint = format!("{:x}", Sha256::digest(&encoded));
        let files = file_metadata
            .into_iter()
            .map(|(_, path, _, _)| path)
            .collect();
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
        let mut connection = Connection::open(path)?;
        configure(&connection)?;
        // Serialize initialization with other writers; never repair an unknown database.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == 0 {
            let tables: i64 = transaction.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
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
        Ok(Self { connection })
    }

    /// Opens an existing snapshot without creating or changing its schema.
    pub fn open_existing(path: &Path) -> Result<Self> {
        validate_database_path(path)?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&connection)?;
        validate_schema(&connection)?;
        Ok(Self { connection })
    }

    /// Prepares every selected source before atomically importing the batch.
    /// An empty selection performs full synchronization, including deletions.
    pub fn import(&mut self, root: &Path, requested: &[PathBuf]) -> Result<ImportSummary> {
        let vault = VaultFiles::new(root)?;
        let root = path_text(vault.root())?.to_owned();
        let documents = prepare_documents(&vault, requested)?
            .into_iter()
            .map(|document| {
                let hash = format!("{:x}", Sha256::digest(document.source.text.as_bytes()));
                (document, hash)
            })
            .collect::<Vec<_>>();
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
        let mut selected = BTreeSet::new();
        for (document, hash) in &documents {
            selected.insert(path_text(&document.source.file_path)?.to_owned());
            import_document(&transaction, document, hash, &mut summary)?;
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
        summary.total_chunks = read_count(&transaction)?;
        // Dropping an uncommitted transaction rolls back every earlier write.
        transaction.commit()?;
        Ok(summary)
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

fn import_document(
    transaction: &rusqlite::Transaction<'_>,
    document: &PreparedDocument,
    hash: &str,
    summary: &mut ImportSummary,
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
        Some((_, previous_hash, _)) if previous_hash == hash => {
            summary.unchanged += 1;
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
            transaction.execute("DELETE FROM chunks WHERE file_id = ?1", [file_id])?;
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
    let mut insert = transaction.prepare(
        "INSERT INTO chunks (file_id, ordinal, title, text, start_byte, end_byte, start_line, end_line)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (ordinal, chunk) in document.chunks.iter().enumerate() {
        insert.execute(params![
            file_id,
            sql_integer(ordinal)?,
            chunk.title,
            chunk.text,
            sql_integer(chunk.start_byte)?,
            sql_integer(chunk.end_byte)?,
            sql_integer(chunk.start_line)?,
            sql_integer(chunk.end_line)?,
        ])?;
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

fn read_count(connection: &Connection) -> Result<usize> {
    let count: i64 = connection.query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))?;
    usize::try_from(count)
        .map_err(|_| StoreError::Invalid("chunk count exceeds platform range".into()))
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
