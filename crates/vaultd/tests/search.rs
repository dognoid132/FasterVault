use fs2::FileExt;
use std::{
    fs,
    fs::OpenOptions,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};
use vaultd::{search::SearchIndex, storage::SqliteStore};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    directory: PathBuf,
    vault: PathBuf,
    db: PathBuf,
    index: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "fastervault-search-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        let vault = directory.join("vault");
        fs::create_dir_all(&vault).unwrap();
        Self {
            db: directory.join("metadata.sqlite"),
            index: directory.join("index"),
            directory,
            vault,
        }
    }
    fn write(&self, path: &str, text: &str) {
        let path = self.vault.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn open(&self) -> SqliteStore {
        SqliteStore::open(&self.db).unwrap()
    }
    fn ready(&self) -> (SqliteStore, SearchIndex) {
        let mut store = self.open();
        store.import(&self.vault, &[]).unwrap();
        let index = SearchIndex::new(&self.index);
        index.rebuild(&mut store).unwrap();
        (store, index)
    }
    fn current(&self) -> String {
        fs::read_to_string(self.index.join("CURRENT")).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn rebuild_rejects_unmanaged_nonempty_directory_without_touching_user_files() {
    let f = Fixture::new();
    f.write("note.md", "alpha");
    let mut store = f.open();
    store.import(&f.vault, &[]).unwrap();
    let backup = f.index.join("generation-backup");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("valuable.md"), "user note").unwrap();
    let pointer = f.index.join("CURRENT-generation-user.tmp");
    fs::write(&pointer, "user data").unwrap();
    assert!(SearchIndex::new(&f.index).rebuild(&mut store).is_err());
    assert_eq!(
        fs::read_to_string(backup.join("valuable.md")).unwrap(),
        "user note"
    );
    assert_eq!(fs::read_to_string(pointer).unwrap(), "user data");
    assert!(!f.index.join("CURRENT").exists());
    assert!(!f.index.join("REBUILD.lock").exists());
}

#[test]
fn rebuild_only_removes_the_previous_current_directory() {
    let f = Fixture::new();
    f.write("note.md", "alpha");
    let (mut store, index) = f.ready();
    let old = f.current();
    for name in ["generation-backup", "generation-1-2-3"] {
        let backup = f.index.join(name);
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("valuable.md"), "user note").unwrap();
    }
    let pointer = f.index.join("CURRENT-generation-user.tmp");
    fs::write(&pointer, "user data").unwrap();
    index.rebuild(&mut store).unwrap();
    assert!(!f.index.join(old.trim()).exists());
    for name in ["generation-backup", "generation-1-2-3"] {
        assert_eq!(
            fs::read_to_string(f.index.join(name).join("valuable.md")).unwrap(),
            "user note"
        );
    }
    assert_eq!(fs::read_to_string(pointer).unwrap(), "user data");
}

#[test]
fn rebuild_rejects_index_inside_vault_before_creating_it() {
    let f = Fixture::new();
    f.write("note.md", "alpha");
    let mut store = f.open();
    store.import(&f.vault, &[]).unwrap();
    let directory = f.vault.join("new-index");
    assert!(SearchIndex::new(&directory).rebuild(&mut store).is_err());
    assert!(!directory.exists());
}

#[test]
fn carriage_return_source_positions_survive_storage_and_search() {
    let f = Fixture::new();
    let source = "# Heading\r\rbody one\rbody two\r";
    f.write("note.md", source);
    let (mut store, index) = f.ready();
    let hits = index.search(&mut store, "body", 5, &[]).unwrap();
    assert_eq!(hits.len(), 1);
    let chunk = &hits[0].stored.chunk;
    assert_eq!((chunk.start_line, chunk.end_line), (3, 4));
    assert_eq!((chunk.start_byte, chunk.end_byte), (11, 29));
    assert_eq!(chunk.text, &source[11..29]);
}

#[test]
fn same_chunk_matches_chinese_english_case_and_mixed_queries() {
    let f = Fixture::new();
    f.write(
        "mixed.md",
        "## 任务取消\n\n使用 CancellationToken 取消异步任务。\n",
    );
    let (mut store, index) = f.ready();
    let expected = store.list().unwrap()[0].clone();
    for query in [
        "CancellationToken",
        "cancellationtoken",
        "CANCELLATIONTOKEN",
        "任务取消",
        "异步任务",
        "CancellationToken 异步任务",
    ] {
        let hits = index.search(&mut store, query, 5, &[]).unwrap();
        assert_eq!(hits.len(), 1, "{query}");
        assert_eq!(hits[0].stored, expected, "{query}");
        assert!(hits[0].score.is_finite() && hits[0].score > 0.0);
    }
    assert!(
        index
            .search(&mut store, "CancellationToken 缓存", 5, &[])
            .unwrap()
            .is_empty()
    );
    assert!(
        index
            .search(&mut store, "cancellation", 5, &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn ordinary_chinese_tokens_can_match_across_title_and_body() {
    let f = Fixture::new();
    f.write("a.md", "# 异步\n任务需要取消。\n");
    f.write("b.md", "# 异步\n仅有标题。\n");
    let (mut store, index) = f.ready();
    let hits = index.search(&mut store, "异步任务", 5, &[]).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].stored.chunk.file_path, Path::new("a.md"));
}

#[test]
fn native_or_and_negation_grouping_fields_and_phrases_are_preserved() {
    let f = Fixture::new();
    f.write("a.md", "# 标题\nalpha beta 中文\n");
    f.write("b.md", "# beta\nalpha gamma\n");
    f.write("c.md", "gamma only");
    let (mut store, index) = f.ready();
    let paths = |store: &mut SqliteStore, query| {
        index
            .search(store, query, 50, &[])
            .unwrap()
            .into_iter()
            .map(|h| h.stored.chunk.file_path)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(&mut store, "\"alpha beta\""),
        vec![PathBuf::from("a.md")]
    );
    assert_eq!(
        paths(&mut store, "alpha -gamma"),
        vec![PathBuf::from("a.md")]
    );
    assert_eq!(paths(&mut store, "(alpha OR gamma) AND beta").len(), 2);
    assert_eq!(paths(&mut store, "title:beta"), vec![PathBuf::from("b.md")]);
    assert_eq!(paths(&mut store, "text:beta"), vec![PathBuf::from("a.md")]);
    assert_eq!(paths(&mut store, "alpha OR gamma").len(), 3);
    assert_eq!(paths(&mut store, "alpha AND beta").len(), 2);
}

#[test]
fn invalid_queries_and_limits_fail_instead_of_returning_success() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    for query in ["", "  ", "！！！", "\"unclosed", "-alpha", "unknown:alpha"] {
        assert!(index.search(&mut store, query, 5, &[]).is_err(), "{query}");
    }
    for limit in [0, 51, usize::MAX] {
        assert!(index.search(&mut store, "alpha", limit, &[]).is_err());
    }
    assert!(
        index
            .search(&mut store, "unrelatedword", 5, &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn top_k_is_ranked_and_path_filter_is_applied_before_collecting() {
    let f = Fixture::new();
    f.write("other.md", "alpha");
    f.write(
        "selected.md",
        "alpha and many filler words adding different source length",
    );
    f.write("empty.md", "");
    let (mut store, index) = f.ready();
    let all = index.search(&mut store, "alpha", 50, &[]).unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.windows(2).all(|pair| pair[0].score >= pair[1].score));
    assert_eq!(all, index.search(&mut store, "alpha", 50, &[]).unwrap());
    let filtered = index
        .search(
            &mut store,
            "alpha",
            1,
            &[PathBuf::from("selected.md"), PathBuf::from("./selected.md")],
        )
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].stored.chunk.file_path, Path::new("selected.md"));
    assert_eq!(
        filtered[0],
        *all.iter()
            .find(|hit| hit.stored.chunk.file_path == Path::new("selected.md"))
            .unwrap()
    );
    // File scope changes membership, never the relevance scores or ordering.
    assert_eq!(
        all,
        index
            .search(
                &mut store,
                "alpha",
                50,
                &[PathBuf::from("other.md"), PathBuf::from("selected.md")],
            )
            .unwrap()
    );
    assert!(
        index
            .search(&mut store, "alpha", 5, &[PathBuf::from("empty.md")])
            .unwrap()
            .is_empty()
    );
    for path in ["missing.md", "../other.md", "/absolute.md", "."] {
        assert!(
            index
                .search(&mut store, "alpha", 5, &[PathBuf::from(path)])
                .is_err(),
            "{path}"
        );
    }
}

#[test]
fn sample_positions_and_original_code_survive_indexing_and_reopen() {
    let f = Fixture::new();
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/vault/week03/sections.md"),
    )
    .unwrap();
    f.write("sections.md", &source);
    let (mut store, index) = f.ready();
    drop(store);
    store = SqliteStore::open_existing(&f.db).unwrap();
    let hits = index
        .search(&mut store, "CancellationToken", 5, &[])
        .unwrap();
    let chunk = &hits[0].stored.chunk;
    assert_eq!(chunk.title.as_deref(), Some("任务取消"));
    assert_eq!((chunk.start_line, chunk.end_line), (11, 16));
    assert_eq!(chunk.text, source[chunk.start_byte..chunk.end_byte]);
    assert!(chunk.text.contains("# not_a_heading"));
}

#[test]
fn unchanged_import_remains_searchable_and_rebuild_does_not_duplicate() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    let before = index.search(&mut store, "alpha", 5, &[]).unwrap();
    let first = f.current();
    assert_eq!(store.import(&f.vault, &[]).unwrap().unchanged, 1);
    assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap(), before);
    let rebuilt = index.rebuild(&mut store).unwrap();
    assert_eq!(rebuilt.indexed_chunks, 1);
    assert_ne!(f.current(), first);
    assert!(!f.index.join(first.trim()).exists());
    let after = index.search(&mut store, "alpha", 5, &[]).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].stored, before[0].stored);
}

#[test]
fn changed_deleted_and_renamed_files_require_rebuild() {
    let f = Fixture::new();
    f.write("a.md", "oldterm");
    let (mut store, index) = f.ready();
    let old_id = store.list().unwrap()[0].chunk_id;
    f.write("a.md", "newterm");
    store.import(&f.vault, &[]).unwrap();
    assert!(
        index
            .search(&mut store, "oldterm", 5, &[])
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
    index.rebuild(&mut store).unwrap();
    assert!(
        index
            .search(&mut store, "oldterm", 5, &[])
            .unwrap()
            .is_empty()
    );
    let new = index.search(&mut store, "newterm", 5, &[]).unwrap();
    assert_ne!(new[0].stored.chunk_id, old_id);
    assert_eq!(new[0].stored.revision, 2);
    fs::rename(f.vault.join("a.md"), f.vault.join("b.md")).unwrap();
    store.import(&f.vault, &[]).unwrap();
    assert!(index.search(&mut store, "newterm", 5, &[]).is_err());
    index.rebuild(&mut store).unwrap();
    assert_eq!(
        index.search(&mut store, "newterm", 5, &[]).unwrap()[0]
            .stored
            .chunk
            .file_path,
        Path::new("b.md")
    );
    fs::remove_file(f.vault.join("b.md")).unwrap();
    store.import(&f.vault, &[]).unwrap();
    assert!(index.search(&mut store, "newterm", 5, &[]).is_err());
    assert_eq!(index.rebuild(&mut store).unwrap().indexed_chunks, 0);
    assert!(
        index
            .search(&mut store, "newterm", 5, &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn empty_files_participate_in_snapshot_fingerprint() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("empty.md", "");
    let (mut store, index) = f.ready();
    f.write("empty.md", "# Still no body\n");
    store.import(&f.vault, &[]).unwrap();
    assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
    index.rebuild(&mut store).unwrap();
    assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
    fs::remove_file(f.vault.join("empty.md")).unwrap();
    store.import(&f.vault, &[]).unwrap();
    assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
}

#[test]
fn different_vault_database_cannot_reuse_an_index() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    let other = Fixture::new();
    other.write("a.md", "alpha");
    let mut other_store = other.open();
    other_store.import(&other.vault, &[]).unwrap();
    assert!(index.search(&mut other_store, "alpha", 5, &[]).is_err());
    let before = f.current();
    assert!(index.rebuild(&mut other_store).is_err());
    assert_eq!(f.current(), before);
    assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
}

#[test]
fn missing_unbound_and_incompatible_indexes_fail() {
    let f = Fixture::new();
    let mut store = f.open();
    let index = SearchIndex::new(&f.index);
    assert!(index.rebuild(&mut store).is_err());
    assert!(!f.index.exists());
    store.import(&f.vault, &[]).unwrap();
    assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
    index.rebuild(&mut store).unwrap();
    let current = f.current();
    let metadata = f.index.join(current.trim()).join("snapshot.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
    let delta = store.import_delta(&f.vault, &[]).unwrap();
    for field in ["version", "analyzer"] {
        let original = manifest[field].clone();
        manifest[field] = if field == "version" {
            serde_json::json!(99)
        } else {
            serde_json::json!("unknown")
        };
        fs::write(&metadata, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
        assert!(index.apply_changes(&mut store, &delta.changes).is_err());
        assert_eq!(f.current(), current);
        manifest[field] = original;
    }
    fs::write(&metadata, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::write(f.index.join("CURRENT"), "../outside").unwrap();
    assert!(index.search(&mut store, "alpha", 5, &[]).is_err());
}

#[test]
fn competing_rebuild_is_rejected_without_changing_current() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    let before = f.current();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.index.join("REBUILD.lock"))
        .unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    assert!(
        index
            .rebuild(&mut store)
            .unwrap_err()
            .to_string()
            .contains("locked")
    );
    assert_eq!(f.current(), before);
    drop(lock);
    assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
}

#[test]
fn snapshot_queries_do_not_require_original_note_files() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    fs::remove_dir_all(&f.vault).unwrap();
    assert_eq!(index.search(&mut store, "alpha", 5, &[]).unwrap().len(), 1);
}

#[test]
fn example_rebuild_and_search_work_across_processes() {
    let f = Fixture::new();
    f.write(
        "mixed.md",
        "# 任务取消\n使用 CancellationToken 取消异步任务。\n",
    );
    f.open().import(&f.vault, &[]).unwrap();
    let executable = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples/search_vault");
    let run = |arguments: &[&str]| {
        Command::new(&executable)
            .arg("--db")
            .arg(&f.db)
            .arg("--index")
            .arg(&f.index)
            .args(arguments)
            .output()
            .unwrap()
    };
    let built = run(&["rebuild"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let summary: vault_core::RebuildSummary = serde_json::from_slice(&built.stdout).unwrap();
    assert_eq!(summary.indexed_chunks, 1);
    for query in [
        "CancellationToken",
        "任务取消",
        "异步任务",
        "CancellationToken 异步任务",
    ] {
        let output = run(&["search", query]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let hits: Vec<vault_core::SearchHit> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(hits.len(), 1);
    }
    for arguments in [
        vec!["search", "alpha", "--limit", "0"],
        vec!["search", "\"broken"],
        vec!["search", "alpha", "--files", "../outside.md"],
    ] {
        let output = run(&arguments);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
    f.write("mixed.md", "changed");
    f.open().import(&f.vault, &[]).unwrap();
    let output = run(&["search", "CancellationToken"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stale"));
}

#[cfg(unix)]
#[test]
fn unwritable_index_parent_fails_without_publishing() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let mut store = f.open();
    store.import(&f.vault, &[]).unwrap();
    fs::create_dir(&f.index).unwrap();
    let permissions = fs::metadata(&f.index).unwrap().permissions();
    fs::set_permissions(&f.index, fs::Permissions::from_mode(0o500)).unwrap();
    let result = SearchIndex::new(&f.index).rebuild(&mut store);
    fs::set_permissions(&f.index, permissions).unwrap();
    assert!(result.is_err());
    assert!(!f.index.join("CURRENT").exists());
}

#[test]
#[ignore = "run explicitly to record the small W05 performance baseline"]
fn search_baseline() {
    use std::time::Instant;
    let f = Fixture::new();
    for number in 0..50 {
        f.write(
            &format!("note-{number:02}.md"),
            &format!(
                "## 任务取消\n\n使用 CancellationToken 取消异步任务。唯一标识 unique{number}。\n"
            ),
        );
    }
    f.write("empty.md", "");
    let (mut store, index) = f.ready();
    let queries = [
        "CancellationToken",
        "任务取消",
        "异步任务",
        "CancellationToken 异步任务",
        "unique17",
        "unrelatedword",
    ];
    let expected = index.search(&mut store, "unique17", 5, &[]).unwrap();
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].stored.chunk.file_path, Path::new("note-17.md"));
    for iteration in 0..20 {
        index
            .search(&mut store, queries[iteration % queries.len()], 5, &[])
            .unwrap();
    }
    let mut samples = Vec::new();
    for iteration in 0..200 {
        let started = Instant::now();
        let hits = index
            .search(&mut store, queries[iteration % queries.len()], 5, &[])
            .unwrap();
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
        if queries[iteration % queries.len()] == "unrelatedword" {
            assert!(hits.is_empty());
        } else {
            assert!(!hits.is_empty());
        }
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "W05_BASELINE={}",
        serde_json::json!({
            "files": 51, "chunks": 50, "warmup": 20, "queries": 200, "limit": 5,
            "p50_ms": samples[99], "p95_ms": samples[189], "max_ms": samples[199],
            "failures": 0, "profile": "test (unoptimized)",
            "includes": "SQLite snapshot/fingerprint, index open, query parse, BM25 and source lookup",
            "excludes": "process startup, import, rebuild, HTTP"
        })
    );
}

#[test]
fn incremental_updates_retained_chunks_positions_and_removes_only_retired_ids() {
    let f = Fixture::new();
    f.write("a.md", "# A\nalpha\n\n# B\nbeta\n");
    let mut store = f.open();
    let index = SearchIndex::new(&f.index);
    let first = store.import_delta(&f.vault, &[]).unwrap();
    let generation = index
        .apply_changes(&mut store, &first.changes)
        .unwrap()
        .generation;
    let beta = index.search(&mut store, "beta", 5, &[]).unwrap()[0]
        .stored
        .clone();
    let repeated = store.import_delta(&f.vault, &[]).unwrap();
    assert_eq!(
        index
            .apply_changes(&mut store, &repeated.changes)
            .unwrap()
            .generation,
        generation
    );
    f.write("a.md", "# A\nreplacement longer\nline two\n\n# B\nbeta\n");
    let changed = store.import_delta(&f.vault, &[]).unwrap();
    let next = index.apply_changes(&mut store, &changed.changes).unwrap();
    assert_ne!(next.generation, generation);
    assert!(!f.index.join(generation).exists());
    assert!(
        index
            .search(&mut store, "alpha", 5, &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        index
            .search(&mut store, "replacement", 5, &[])
            .unwrap()
            .len(),
        1
    );
    let hit = index.search(&mut store, "beta", 5, &[]).unwrap().remove(0);
    assert_eq!(hit.stored.chunk_id, beta.chunk_id);
    assert_eq!(hit.stored.revision, 2);
    assert_eq!(hit.stored.chunk.start_line, 6);
    f.write("a.md", "# B\nbeta\n");
    let removed = store.import_delta(&f.vault, &[]).unwrap();
    index.apply_changes(&mut store, &removed.changes).unwrap();
    assert!(
        index
            .search(&mut store, "replacement", 5, &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        index.search(&mut store, "beta", 5, &[]).unwrap()[0]
            .stored
            .chunk
            .start_line,
        2
    );
}

#[test]
fn lost_delta_is_rejected_without_replacing_current() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let (mut store, index) = f.ready();
    let current = f.current();
    f.write("a.md", "beta");
    store.import_delta(&f.vault, &[]).unwrap();
    let no_changes = store.import_delta(&f.vault, &[]).unwrap();
    assert!(
        index
            .apply_changes(&mut store, &no_changes.changes)
            .is_err()
    );
    assert_eq!(f.current(), current);
    assert!(!index.is_ready(&mut store).unwrap());
}

#[test]
fn filename_ancestor_title_and_native_phrase_share_title_boost() {
    let f = Fixture::new();
    f.write("a.md", "# Mutex Guard\n## Child\nbody\n");
    f.write("b.md", "# Other\nMutex Guard\n");
    let (mut store, index) = f.ready();
    for query in ["Mutex", "\"Mutex Guard\""] {
        let hits = index.search(&mut store, query, 5, &[]).unwrap();
        assert_eq!(hits[0].stored.chunk.file_path, PathBuf::from("a.md"));
        assert_eq!(hits.len(), 2);
    }
    assert_eq!(
        index
            .search(&mut store, "title:Child", 5, &[])
            .unwrap()
            .len(),
        1
    );
    assert!(
        !index
            .search(&mut store, "title:a", 5, &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn tied_keyword_results_use_stable_ids_before_truncation() {
    let fixture = Fixture::new();
    fixture.write("a/note.md", "equalword");
    let mut store = fixture.open();
    let index = SearchIndex::new(&fixture.index);
    for path in ["a/note.md", "b/note.md", "c/note.md"] {
        fixture.write(path, "equalword");
        let outcome = store.import_delta(&fixture.vault, &[]).unwrap();
        index.apply_changes(&mut store, &outcome.changes).unwrap();
    }
    let all = index.search(&mut store, "equalword", 3, &[]).unwrap();
    let ids: Vec<_> = all.iter().map(|hit| hit.stored.chunk_id).collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(all.iter().all(|hit| hit.score == all[0].score));
    for limit in [1, 2] {
        let hits = index.search(&mut store, "equalword", limit, &[]).unwrap();
        assert_eq!(hits, all[..limit]);
    }
    let scoped = index
        .search(&mut store, "equalword", 1, &["b/note.md".into()])
        .unwrap();
    assert_eq!(scoped[0].stored.chunk.file_path, Path::new("b/note.md"));
    index.rebuild(&mut store).unwrap();
    assert_eq!(
        index.search(&mut store, "equalword", 1, &[]).unwrap(),
        all[..1]
    );
}

#[test]
fn keyword_collection_rejects_invalid_stored_ids() {
    let fixture = Fixture::new();
    fixture.write("note.md", "equalword");
    let (mut store, index) = fixture.ready();
    let generation = fs::read_to_string(fixture.index.join("CURRENT")).unwrap();
    let physical = tantivy::Index::open_in_dir(fixture.index.join(generation.trim())).unwrap();
    physical.tokenizers().register(
        "vault_bilingual",
        tantivy::tokenizer::TextAnalyzer::builder(tantivy::tokenizer::SimpleTokenizer::default())
            .filter(tantivy::tokenizer::LowerCaser)
            .build(),
    );
    let schema = physical.schema();
    let mut document = tantivy::TantivyDocument::default();
    document.add_i64(schema.get_field("chunk_id").unwrap(), 0);
    document.add_text(schema.get_field("text").unwrap(), "equalword");
    let mut writer = physical.writer_with_num_threads(1, 50_000_000).unwrap();
    writer.delete_all_documents().unwrap();
    writer.add_document(document).unwrap();
    writer.commit().unwrap();
    drop(writer);
    let error = index.search(&mut store, "equalword", 1, &[]).unwrap_err();
    assert!(error.to_string().contains("valid chunk ID and score"));
}
