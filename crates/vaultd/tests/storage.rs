use fs2::FileExt;
use rusqlite::{Connection, params};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use vault_core::StoredChunk;
use vaultd::{inspect_vault, storage::SqliteStore};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    directory: PathBuf,
    vault: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "fastervault-w04-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        let vault = directory.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let db = directory.join("database/metadata.sqlite");
        Self {
            directory,
            vault,
            db,
        }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.vault.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open(&self.db).unwrap()
    }

    fn file(&self, name: &str) -> (i64, String, i64, String) {
        Connection::open(&self.db).unwrap().query_row(
            "SELECT file_id, content_hash, revision, source_text FROM files WHERE file_path = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap()
    }

    fn count(&self, table: &str) -> i64 {
        Connection::open(&self.db)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn selected(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn held_import_lock_allows_open_but_rejects_import_without_changing_data() {
    let fixture = Fixture::new();
    fixture.write("note.md", "version 1");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let mut lock_path = fs::canonicalize(&fixture.db).unwrap().into_os_string();
    lock_path.push(".import.lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(lock_path))
        .unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    fixture.write("note.md", "version 2");
    let result = store.import(&fixture.vault, &[]);
    assert!(result.is_err());
    let mut reopened = SqliteStore::open(&fixture.db).unwrap();
    assert_eq!(reopened.list().unwrap(), before);
    assert!(matches!(
        reopened.import(&fixture.vault, &[]),
        Err(vaultd::storage::StoreError::ImportBusy(_))
    ));
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(
        SqliteStore::open_existing(&fixture.db)
            .unwrap()
            .list()
            .unwrap(),
        before
    );
    drop(lock);
    store.import(&fixture.vault, &[]).unwrap();
    assert_eq!(store.list().unwrap()[0].chunk.text, "version 2");
}

#[test]
fn competing_import_is_rejected_before_reading_and_releases_the_lock() {
    let fixture = Fixture::new();
    fixture.write("a.md", "old");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(fixture.db.with_file_name("metadata.sqlite.import.lock"))
        .unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    fixture.write("a.md", "new");
    let error = store.import(&fixture.vault, &[]).unwrap_err();
    assert!(error.to_string().contains("import is busy"), "{error}");
    assert_eq!(store.list().unwrap(), before);
    drop(lock);
    assert_eq!(store.import(&fixture.vault, &[]).unwrap().updated, 1);
    assert_eq!(store.list().unwrap()[0].chunk.text, "new");
}

#[test]
fn initializes_reopens_and_reads_empty_database() {
    let fixture = Fixture::new();
    assert!(!fixture.db.parent().unwrap().exists());
    drop(fixture.store());
    assert!(
        SqliteStore::open_existing(&fixture.db)
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
    drop(fixture.store());
    let connection = Connection::open(&fixture.db).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 3);
}

#[test]
fn missing_directory_garbage_and_unsupported_databases_fail() {
    let fixture = Fixture::new();
    assert!(SqliteStore::open_existing(&fixture.db).is_err());
    assert!(!fixture.db.exists());
    assert!(SqliteStore::open(&fixture.vault).is_err());
    fs::write(fixture.directory.join("garbage"), "not a database").unwrap();
    assert!(SqliteStore::open(&fixture.directory.join("garbage")).is_err());
    assert!(SqliteStore::open_existing(&fixture.directory.join("garbage")).is_err());
    drop(fixture.store());
    let connection = Connection::open(&fixture.db).unwrap();
    connection.pragma_update(None, "user_version", 99).unwrap();
    assert!(
        SqliteStore::open(&fixture.db)
            .err()
            .unwrap()
            .to_string()
            .contains("version 99")
    );
    assert!(SqliteStore::open_existing(&fixture.db).is_err());
    assert_eq!(fixture.count("files"), 0);
}

#[test]
fn unknown_schema_is_not_adopted_or_repaired() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.db.parent().unwrap()).unwrap();
    let connection = Connection::open(&fixture.db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE foreign_data (value TEXT); INSERT INTO foreign_data VALUES ('keep');",
        )
        .unwrap();
    assert!(SqliteStore::open(&fixture.db).is_err());
    let value: String = connection
        .query_row("SELECT value FROM foreign_data", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "keep");
    connection.pragma_update(None, "user_version", 1).unwrap();
    assert!(SqliteStore::open(&fixture.db).is_err());
}

#[test]
fn sqlite_like_table_names_are_not_mistaken_for_internal_tables() {
    for table in ["sqliteXnotes", "sqlitex", "SQLITEXnotes"] {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.db.parent().unwrap()).unwrap();
        let connection = Connection::open(&fixture.db).unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE {table} (value TEXT); INSERT INTO {table} VALUES ('keep');"
            ))
            .unwrap();
        assert!(SqliteStore::open(&fixture.db).is_err(), "{table}");
        let value: String = connection
            .query_row(&format!("SELECT value FROM {table}"), [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "keep");
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 0);
    }
}

#[test]
fn stores_original_unicode_source_and_w03_positions_across_reopen() {
    let fixture = Fixture::new();
    let sample =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/vault/week03/sections.md");
    let source = fs::read_to_string(sample).unwrap();
    fixture.write("week03/sections.md", &source);
    let expected = inspect_vault(&fixture.vault, &[]).unwrap();
    let mut store = fixture.store();
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.added, summary.total_chunks), (1, 3));
    drop(store);
    let store = SqliteStore::open_existing(&fixture.db).unwrap();
    let chunks = store.list().unwrap();
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.chunk.clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(chunks[0].chunk.title.as_deref(), Some("Rust 异步"));
    assert_eq!(
        (chunks[0].chunk.start_byte, chunks[0].chunk.end_byte),
        (37, 89)
    );
    assert_eq!(
        (chunks[0].chunk.start_line, chunks[0].chunk.end_line),
        (7, 7)
    );
    assert_eq!(fixture.file("week03/sections.md").3, source);
    for chunk in chunks {
        assert_eq!(chunk.revision, 1);
        assert_eq!(store.get(chunk.chunk_id).unwrap(), chunk);
    }
}

#[test]
fn idempotent_import_preserves_ids_hash_and_revision_and_deduplicates_paths() {
    let fixture = Fixture::new();
    fixture.write("a.md", "# 中文\n\n'quoted' \"正文\"\n");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let file = fixture.file("a.md");
    let summary = store
        .import(&fixture.vault, &selected(&["a.md", "a.md"]))
        .unwrap();
    assert_eq!(
        (
            summary.added,
            summary.updated,
            summary.unchanged,
            summary.deleted
        ),
        (0, 0, 1, 0)
    );
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(fixture.file("a.md"), file);
}

#[test]
fn update_keeps_file_id_increments_revision_and_retires_old_chunk_ids() {
    let fixture = Fixture::new();
    fixture.write("a.md", "# A\nold\n\n# B\nsecond\n");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    fixture.write("a.md", "# A\nnew\n");
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.updated, summary.total_chunks), (1, 1));
    let after = store.list().unwrap();
    assert_eq!(after[0].file_id, before[0].file_id);
    assert_eq!(after[0].revision, 2);
    assert_eq!(after[0].chunk.text, "new\n");
    assert!(after[0].chunk_id > before.last().unwrap().chunk_id);
    for old in before {
        assert!(store.get(old.chunk_id).is_err());
    }
    fixture.write("a.md", "# Empty\n");
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.updated, summary.total_chunks), (1, 0));
    assert_eq!(fixture.file("a.md").2, 3);
    assert_eq!(fixture.count("files"), 1);
}

#[test]
fn empty_notes_have_persistent_file_snapshots() {
    let fixture = Fixture::new();
    fixture.write("empty.md", "");
    fixture.write("headings.md", "# Empty\n");
    let mut store = fixture.store();
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.added, summary.total_chunks), (2, 0));
    assert_eq!(fixture.count("files"), 2);
    assert_eq!(store.import(&fixture.vault, &[]).unwrap().unchanged, 2);
}

#[test]
fn partial_import_preserves_unselected_files_even_if_removed_from_disk() {
    let fixture = Fixture::new();
    for name in ["a.md", "b.md", "c.md"] {
        fixture.write(name, name);
    }
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let c = store
        .list()
        .unwrap()
        .into_iter()
        .find(|chunk| chunk.chunk.file_path == Path::new("c.md"))
        .unwrap();
    let file_c = fixture.file("c.md");
    fixture.write("a.md", "new A");
    fixture.write("b.md", "new B");
    fs::remove_file(fixture.vault.join("c.md")).unwrap();
    let summary = store
        .import(&fixture.vault, &selected(&["a.md", "b.md"]))
        .unwrap();
    assert_eq!((summary.updated, summary.deleted), (2, 0));
    assert_eq!(store.get(c.chunk_id).unwrap(), c);
    assert_eq!(fixture.file("c.md"), file_c);
}

#[test]
fn full_sync_removes_renamed_paths_and_cascades_chunks_without_reusing_ids() {
    let fixture = Fixture::new();
    fixture.write("old.md", "old");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let old = store.list().unwrap().remove(0);
    fs::rename(fixture.vault.join("old.md"), fixture.vault.join("new.md")).unwrap();
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!(
        (summary.added, summary.deleted, summary.total_chunks),
        (1, 1, 1)
    );
    let new = store.list().unwrap().remove(0);
    assert_eq!(new.revision, 1);
    assert_ne!(old.file_id, new.file_id);
    assert!(new.chunk_id > old.chunk_id);
    assert!(store.get(old.chunk_id).is_err());
    fs::remove_file(fixture.vault.join("new.md")).unwrap();
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.deleted, summary.total_chunks), (1, 0));
    assert_eq!((fixture.count("files"), fixture.count("chunks")), (0, 0));
    fixture.write("later.md", "later");
    store.import(&fixture.vault, &[]).unwrap();
    assert!(store.list().unwrap()[0].chunk_id > new.chunk_id);
}

#[test]
fn full_import_of_initially_empty_vault_binds_it() {
    let fixture = Fixture::new();
    let mut store = fixture.store();
    let summary = store.import(&fixture.vault, &[]).unwrap();
    assert_eq!(summary, Default::default());
    assert_eq!(fixture.count("metadata"), 1);
    let other = Fixture::new();
    assert!(store.import(&other.vault, &[]).is_err());
}

#[test]
fn vault_mismatch_preserves_data_and_canonical_alias_is_accepted() {
    let fixture = Fixture::new();
    fixture.write("a.md", "first");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let other = Fixture::new();
    other.write("a.md", "other");
    assert!(
        store
            .import(&other.vault, &[])
            .unwrap_err()
            .to_string()
            .contains("belongs")
    );
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(
        store
            .import(&fixture.vault.join("."), &[])
            .unwrap()
            .unchanged,
        1
    );
}

#[test]
fn invalid_scope_and_read_failures_never_modify_previous_snapshot() {
    let fixture = Fixture::new();
    fixture.write("a.md", "original");
    fixture.write("b.md", "second");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let file = fixture.file("a.md");
    fixture.write("a.md", "changed");
    fixture.write("image.png", "image");
    let outside = fixture.directory.join("outside.md");
    fs::write(&outside, "outside").unwrap();
    for invalid in [
        fixture.vault.join("missing.md"),
        fixture.vault.join("image.png"),
        outside,
    ] {
        assert!(
            store
                .import(&fixture.vault, &[PathBuf::from("a.md"), invalid])
                .is_err()
        );
        assert_eq!(store.list().unwrap(), before);
        assert_eq!(fixture.file("a.md"), file);
    }
    // The scan succeeds, but reading the second file fails after preparing the first.
    fs::write(fixture.vault.join("b.md"), [0xff]).unwrap();
    assert!(store.import(&fixture.vault, &[]).is_err());
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(fixture.file("a.md"), file);
}

#[test]
fn later_sql_failure_rolls_back_updates_deletes_inserts_and_revision() {
    let fixture = Fixture::new();
    fixture.write("a.md", "old A");
    fixture.write("z.md", "old Z");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let file = fixture.file("a.md");
    let connection = Connection::open(&fixture.db).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER fail_second BEFORE INSERT ON chunks
         WHEN NEW.text = 'fail B'
         BEGIN SELECT RAISE(ABORT, 'injected second-file failure'); END;",
        )
        .unwrap();
    fixture.write("a.md", "changed A");
    fixture.write("b.md", "fail B");
    fs::remove_file(fixture.vault.join("z.md")).unwrap();
    assert!(
        store
            .import(&fixture.vault, &[])
            .unwrap_err()
            .to_string()
            .contains("injected")
    );
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(fixture.file("a.md"), file);
    assert_eq!(fixture.count("files"), 2);
    drop(store);
    assert_eq!(
        SqliteStore::open_existing(&fixture.db)
            .unwrap()
            .list()
            .unwrap(),
        before
    );
    connection
        .execute_batch("DROP TRIGGER fail_second")
        .unwrap();
    let summary = fixture.store().import(&fixture.vault, &[]).unwrap();
    assert_eq!((summary.added, summary.updated, summary.deleted), (1, 1, 1));
}

#[test]
fn failed_first_import_rolls_back_binding_and_all_files() {
    let fixture = Fixture::new();
    let mut store = fixture.store();
    Connection::open(&fixture.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_chunk BEFORE INSERT ON chunks
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
    fixture.write("a.md", "body");
    assert!(store.import(&fixture.vault, &[]).is_err());
    assert_eq!(
        (
            fixture.count("metadata"),
            fixture.count("files"),
            fixture.count("chunks")
        ),
        (0, 0, 0)
    );
}

#[test]
fn delete_failure_rolls_back_new_file_and_retains_old_file() {
    let fixture = Fixture::new();
    fixture.write("old.md", "old");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    Connection::open(&fixture.db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_delete BEFORE DELETE ON files
         BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;",
        )
        .unwrap();
    fs::remove_file(fixture.vault.join("old.md")).unwrap();
    fixture.write("new.md", "new");
    assert!(store.import(&fixture.vault, &[]).is_err());
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(fixture.count("files"), 1);
}

#[test]
fn list_is_sorted_and_queries_use_snapshot_after_source_is_removed() {
    let fixture = Fixture::new();
    fixture.write("z.md", "last");
    fixture.write("a.md", "# First\nfirst\n# Second\nsecond");
    let mut store = fixture.store();
    store
        .import(&fixture.vault, &selected(&["z.md", "a.md"]))
        .unwrap();
    let chunks = store.list().unwrap();
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.chunk.text.as_str())
            .collect::<Vec<_>>(),
        ["first\n", "second", "last"]
    );
    fs::remove_file(fixture.vault.join("a.md")).unwrap();
    assert_eq!(store.get(chunks[0].chunk_id).unwrap(), chunks[0]);
    for id in [0, -1, i64::MAX] {
        assert!(store.get(id).is_err());
    }
}

#[test]
fn orphaned_chunk_and_missing_required_table_are_rejected_on_open() {
    let fixture = Fixture::new();
    fixture.write("a.md", "body");
    fixture.store().import(&fixture.vault, &[]).unwrap();
    let connection = Connection::open(&fixture.db).unwrap();
    connection
        .pragma_update(None, "foreign_keys", false)
        .unwrap();
    connection
        .execute("UPDATE chunks SET file_id = ?1", [999])
        .unwrap();
    assert!(SqliteStore::open_existing(&fixture.db).is_err());
    connection
        .execute("UPDATE chunks SET file_id = ?1", [fixture.file("a.md").0])
        .unwrap();
    connection.execute_batch("DROP TABLE chunks").unwrap();
    assert!(SqliteStore::open_existing(&fixture.db).is_err());
    assert!(SqliteStore::open(&fixture.db).is_err());
}

#[test]
fn constraints_reject_duplicate_ordinal_and_nonexistent_file() {
    let fixture = Fixture::new();
    fixture.write("a.md", "body");
    fixture.store().import(&fixture.vault, &[]).unwrap();
    let connection = Connection::open(&fixture.db).unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    for file_id in [fixture.file("a.md").0, 999] {
        assert!(connection.execute(
            "INSERT INTO chunks (file_id, ordinal, text, start_byte, end_byte, start_line, end_line)
             VALUES (?1, 0, 'body', 0, 4, 1, 1)", params![file_id],
        ).is_err());
    }
    assert_eq!(fixture.count("chunks"), 1);
}

#[test]
fn competing_writer_times_out_without_changing_old_snapshot() {
    let fixture = Fixture::new();
    fixture.write("a.md", "old");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    fixture.write("a.md", "new");
    let connection = Connection::open(&fixture.db).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = store.import(&fixture.vault, &[]).unwrap_err();
    assert!(error.to_string().contains("locked"));
    connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(store.list().unwrap(), before);
}

#[test]
fn readonly_connection_cannot_import() {
    let fixture = Fixture::new();
    fixture.write("a.md", "body");
    fixture.store().import(&fixture.vault, &[]).unwrap();
    let mut store = SqliteStore::open_existing(&fixture.db).unwrap();
    let before = store.list().unwrap();
    fixture.write("a.md", "changed");
    assert!(store.import(&fixture.vault, &[]).is_err());
    assert_eq!(store.list().unwrap(), before);
}

#[test]
fn example_import_list_get_and_errors_work_across_processes() {
    let fixture = Fixture::new();
    fixture.write("a.md", "# 中文\n正文\n");
    let executable = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples/store_vault");
    let run = |arguments: Vec<std::ffi::OsString>| {
        std::process::Command::new(&executable)
            .arg("--db")
            .arg(&fixture.db)
            .args(arguments)
            .output()
            .unwrap()
    };
    let imported = run(vec![
        "import".into(),
        "--vault".into(),
        fixture.vault.as_os_str().to_owned(),
    ]);
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let summary: vault_core::ImportSummary = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!((summary.added, summary.total_chunks), (1, 1));
    let listed = run(vec!["list".into()]);
    assert!(listed.status.success());
    let chunks: Vec<StoredChunk> = serde_json::from_slice(&listed.stdout).unwrap();
    let got = run(vec![
        "get".into(),
        "--chunk-id".into(),
        chunks[0].chunk_id.to_string().into(),
    ]);
    assert!(got.status.success());
    assert_eq!(
        serde_json::from_slice::<StoredChunk>(&got.stdout).unwrap(),
        chunks[0]
    );
    for invalid in ["0", "-1", "999999"] {
        let output = run(vec!["get".into(), "--chunk-id".into(), invalid.into()]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    let output = run(vec![
        "import".into(),
        "--vault".into(),
        fixture.vault.as_os_str().to_owned(),
        "--files".into(),
        "missing.md".into(),
    ]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(fixture.file("a.md").2, 1);
}

#[test]
fn temporary_database_names_are_rejected() {
    for path in [Path::new(""), Path::new(":memory:")] {
        assert!(SqliteStore::open(path).is_err());
        assert!(SqliteStore::open_existing(path).is_err());
    }
}

#[cfg(unix)]
#[test]
fn unwritable_database_parent_fails_without_creating_database() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let parent = fixture.db.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    let permissions = fs::metadata(parent).unwrap().permissions();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o500)).unwrap();
    let result = SqliteStore::open(&fixture.db);
    fs::set_permissions(parent, permissions).unwrap();
    assert!(result.is_err());
    assert!(!fixture.db.exists());
}

#[cfg(unix)]
#[test]
fn failed_scan_does_not_delete_existing_snapshots() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fixture.write("a.md", "original");
    fixture.write("blocked/b.md", "second");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    fs::remove_file(fixture.vault.join("a.md")).unwrap();
    let blocked = fixture.vault.join("blocked");
    let permissions = fs::metadata(&blocked).unwrap().permissions();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let result = store.import(&fixture.vault, &[]);
    fs::set_permissions(&blocked, permissions).unwrap();
    assert!(result.is_err());
    assert_eq!(store.list().unwrap(), before);
}

#[test]
fn real_import_process_is_rejected_while_another_process_holds_the_lock() {
    let fixture = Fixture::new();
    fixture.write("a.md", "old");
    let mut store = fixture.store();
    store.import(&fixture.vault, &[]).unwrap();
    let before = store.list().unwrap();
    let mut name = fs::canonicalize(&fixture.db).unwrap().into_os_string();
    name.push(".import.lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(name))
        .unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    fixture.write("a.md", "new");
    let executable = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples/store_vault");
    let run = || {
        std::process::Command::new(&executable)
            .arg("--db")
            .arg(&fixture.db)
            .arg("import")
            .arg("--vault")
            .arg(&fixture.vault)
            .output()
            .unwrap()
    };
    let start = std::time::Instant::now();
    let rejected = run();
    let elapsed = start.elapsed();
    drop(lock);
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("import is busy"));
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "waited {elapsed:?}"
    );
    assert_eq!(store.list().unwrap(), before);
    let retry = run();
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(store.list().unwrap()[0].chunk.text, "new");
}

#[test]
fn delta_preserves_unchanged_ids_and_reports_one_replacement() {
    let f = Fixture::new();
    f.write("a.md", "# A\nalpha\n\n# B\nbeta\n");
    let mut store = f.store();
    let first = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(first.chunks.added, 2);
    assert_eq!(first.changes.upsert.len(), 2);
    assert!(first.changes.before.is_none());
    let old = store.list().unwrap();
    let second = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(second.chunks.unchanged, 2);
    assert_eq!(second.changes.before.as_ref(), Some(&second.changes.after));
    assert!(second.changes.upsert.is_empty() && second.changes.deleted.is_empty());
    f.write("a.md", "# A\nalpha changed\n\n# B\nbeta\n");
    let changed = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(
        (
            changed.chunks.added,
            changed.chunks.updated,
            changed.chunks.deleted,
            changed.chunks.unchanged
        ),
        (0, 1, 0, 1)
    );
    assert_eq!(changed.changes.deleted, vec![old[0].chunk_id]);
    assert_eq!(changed.changes.upsert.len(), 1);
    assert_eq!(store.list().unwrap()[1].chunk_id, old[1].chunk_id);
    assert!(store.list().unwrap()[1].chunk.start_byte > old[1].chunk.start_byte);
    assert!(store.get(old[0].chunk_id).is_err());
}

#[test]
fn moved_chunks_and_duplicate_content_keep_ids_in_occurrence_order() {
    let f = Fixture::new();
    f.write("a.md", "# Same\nsame\n\n# Same\nsame\n\n# Other\nother\n");
    let mut store = f.store();
    store.import_delta(&f.vault, &[]).unwrap();
    let old = store.list().unwrap();
    f.write("a.md", "# Other\nother\n\n# Same\nsame\n\n# Same\nsame\n");
    let moved = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(moved.chunks.unchanged, 3);
    assert!(moved.changes.upsert.is_empty() && moved.changes.deleted.is_empty());
    let ids: Vec<_> = store.list().unwrap().iter().map(|c| c.chunk_id).collect();
    assert_eq!(ids, vec![old[2].chunk_id, old[0].chunk_id, old[1].chunk_id]);

    fs::remove_file(f.vault.join("a.md")).unwrap();
    let removed = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(removed.chunks.deleted, 3);
    assert_eq!(removed.changes.deleted.len(), 3);
}

#[test]
fn delta_failure_rolls_back_retained_metadata_and_new_ids() {
    let f = Fixture::new();
    f.write("a.md", "# A\nalpha\n\n# B\nbeta\n");
    let mut store = f.store();
    store.import_delta(&f.vault, &[]).unwrap();
    let before = store.list().unwrap();
    Connection::open(&f.db).unwrap().execute_batch("CREATE TRIGGER fail_insert BEFORE INSERT ON chunks BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
    f.write("a.md", "# B\nbeta\n\n# A\nchanged\n");
    assert!(store.import_delta(&f.vault, &[]).is_err());
    assert_eq!(store.list().unwrap(), before);
    assert_eq!(f.file("a.md").2, 1);
}

#[test]
fn parent_heading_changes_invalidate_descendants_but_position_changes_keep_identity() {
    let f = Fixture::new();
    f.write("a.md", "# Parent\n## Leaf\nunchanged body\n");
    let mut store = f.store();
    store.import(&f.vault, &[]).unwrap();
    let first = store.list().unwrap();
    f.write("a.md", "\n\n# Parent\n\n## Leaf\nunchanged body\n");
    let delta = store.import_delta(&f.vault, &[]).unwrap();
    assert!(delta.changes.upsert.is_empty());
    assert_eq!(store.list().unwrap()[0].chunk_id, first[0].chunk_id);
    f.write("a.md", "# Renamed\n## Leaf\nunchanged body\n");
    let delta = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(delta.changes.deleted, [first[0].chunk_id]);
    assert_eq!(delta.changes.upsert.len(), 1);
    assert_eq!(
        delta.changes.upsert[0].chunk.heading_path,
        ["Renamed", "Leaf"]
    );
}

#[test]
fn changed_index_profile_is_rejected_before_unchanged_hash_can_skip_rebuild() {
    use vaultd::ChunkingConfig;
    let f = Fixture::new();
    f.write("a.md", "unchanged body");
    f.store().import(&f.vault, &[]).unwrap();
    let changed = ChunkingConfig {
        max_tokens: 256,
        ..Default::default()
    };
    assert!(SqliteStore::open_with_config(&f.db, changed.clone()).is_err());
    assert!(SqliteStore::open_existing_with_config(&f.db, changed).is_err());
    assert_eq!(f.store().list().unwrap()[0].chunk.text, "unchanged body");
}
