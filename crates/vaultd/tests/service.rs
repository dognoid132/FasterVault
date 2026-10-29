mod support;
use std::sync::Arc;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use support::FakeVectors;
use vault_core::{ErrorCode, IndexRequest, SearchRequest};
use vaultd::{service::VaultService, storage::SqliteStore};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    vault: PathBuf,
    data: PathBuf,
    vectors: Arc<FakeVectors>,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fastervault-service-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let vault = root.join("vault");
        fs::create_dir_all(&vault).unwrap();
        let vault = fs::canonicalize(vault).unwrap();
        Self {
            data: root.join("data"),
            root,
            vault,
            vectors: Arc::new(FakeVectors::default()),
        }
    }
    async fn service(&self) -> VaultService {
        VaultService::open(&self.vault, &self.data, self.vectors.clone())
            .await
            .unwrap()
    }
    fn write(&self, file: &str, text: &str) {
        fs::write(self.vault.join(file), text).unwrap();
    }
    fn index(&self, files: &[&str]) -> IndexRequest {
        IndexRequest {
            vault_path: self.vault.clone(),
            files: files.iter().map(PathBuf::from).collect(),
        }
    }
    fn search(&self, query: &str, files: &[&str]) -> SearchRequest {
        SearchRequest {
            vault_path: self.vault.clone(),
            query: query.into(),
            mode: vault_core::SearchMode::Keyword,
            limit: None,
            files: files.iter().map(PathBuf::from).collect(),
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn import_search_status_and_restart_share_the_same_snapshot() {
    let f = Fixture::new();
    f.write("note.md", "# 中文 Rust\n\n任务取消 CancellationToken\n");
    let service = f.service().await;
    assert!(!service.status().await.unwrap().index_ready);
    assert_eq!(
        service
            .search(f.search("Rust", &[]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IndexMissing
    );
    let response = service.index(f.index(&[])).await.unwrap();
    assert_eq!(
        (response.import.added, response.rebuild.indexed_chunks),
        (1, 1)
    );
    assert!(service.status().await.unwrap().index_ready);
    let english = service
        .search(f.search("CancellationToken", &[]))
        .await
        .unwrap();
    let chinese = service.search(f.search("任务取消", &[])).await.unwrap();
    assert_eq!(english[0].stored, chinese[0].stored);
    assert_eq!(
        (
            english[0].stored.chunk.start_line,
            english[0].stored.chunk.end_line
        ),
        (3, 3)
    );
    drop(service);
    let service = f.service().await;
    assert!(service.status().await.unwrap().index_ready);
    assert_eq!(
        service.search(f.search("任务取消", &[])).await.unwrap()[0].stored,
        english[0].stored
    );
    let again = service.index(f.index(&[])).await.unwrap();
    assert_eq!(again.import.unchanged, 1);
    assert_eq!(
        service
            .search(f.search("CancellationToken", &[]))
            .await
            .unwrap()[0]
            .stored
            .chunk_id,
        english[0].stored.chunk_id
    );
}

#[tokio::test]
async fn scoped_index_preserves_other_files_and_search_uses_saved_paths() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("b.md", "beta");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    fs::remove_file(f.vault.join("b.md")).unwrap();
    f.write("a.md", "gamma");
    service.index(f.index(&["a.md", "a.md"])).await.unwrap();
    assert_eq!(
        service
            .search(f.search("beta", &["b.md", "b.md"]))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        service
            .search(f.search("beta", &["a.md"]))
            .await
            .unwrap()
            .is_empty()
    );
    let before = service.search(f.search("gamma", &[])).await.unwrap();
    assert_eq!(
        service
            .index(f.index(&["missing.md"]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    assert!(service.status().await.unwrap().index_ready);
    assert_eq!(
        service.search(f.search("gamma", &[])).await.unwrap(),
        before
    );
    let updated = service.index(f.index(&[])).await.unwrap();
    assert_eq!(updated.import.deleted, 1);
    assert!(
        service
            .search(f.search("beta", &[]))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn bad_vault_scopes_and_queries_are_classified_without_writing() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    let mut request = f.index(&[]);
    request.vault_path = f.root.clone();
    assert_eq!(
        service.index(request).await.unwrap_err().code(),
        ErrorCode::VaultMismatch
    );
    for scope in ["../outside.md", "/tmp/outside.md", ""] {
        assert_eq!(
            service.index(f.index(&[scope])).await.unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
    }
    service.index(f.index(&[])).await.unwrap();
    for query in ["", "  ", "unknown:alpha", "(", "-alpha"] {
        assert_eq!(
            service
                .search(f.search(query, &[]))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest,
            "{query}"
        );
    }
    assert_eq!(
        service
            .search(f.search("alpha", &["unknown.md"]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::InvalidRequest
    );
    let mut query = f.search("alpha", &[]);
    query.limit = Some(0);
    assert_eq!(
        service.search(query).await.unwrap_err().code(),
        ErrorCode::InvalidRequest
    );
}

#[tokio::test]
async fn managed_storage_rejects_bypass_and_corrupt_indexes_are_not_hidden() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    assert!(service.status().await.unwrap().index_ready);
    let mut store = SqliteStore::open(&f.data.join("metadata.sqlite")).unwrap();
    assert!(
        store
            .import(&f.vault, &[])
            .unwrap_err()
            .to_string()
            .contains("service-managed")
    );
    assert!(
        vaultd::search::SearchIndex::new(&f.data.join("tantivy"))
            .rebuild(&mut store)
            .is_err()
    );
    let connection = rusqlite::Connection::open(f.data.join("metadata.sqlite")).unwrap();
    connection
        .execute("UPDATE files SET revision = revision + 1", [])
        .unwrap();
    assert!(!service.status().await.unwrap().index_ready);
    assert_eq!(
        service
            .search(f.search("alpha", &[]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IndexStale
    );
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexStale
    );
    let name = fs::read_to_string(f.data.join("tantivy/CURRENT")).unwrap();
    fs::write(
        f.data.join("tantivy").join(name.trim()).join("meta.json"),
        "{broken",
    )
    .unwrap();
    assert!(service.status().await.is_err());
    drop(store);
    drop(connection);
    drop(service);
    assert!(
        VaultService::open(&f.vault, &f.data, f.vectors.clone())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn corrupt_index_is_rejected_before_committing_new_sqlite_content() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    let current = fs::read_to_string(f.data.join("tantivy/CURRENT")).unwrap();
    let manifest = f
        .data
        .join("tantivy")
        .join(current.trim())
        .join("snapshot.json");
    let saved = fs::read(&manifest).unwrap();
    fs::write(&manifest, "{broken").unwrap();
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::Internal
    );
    assert_eq!(
        SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
            .unwrap()
            .list()
            .unwrap()[0]
            .chunk
            .text,
        "alpha"
    );
    fs::write(manifest, saved).unwrap();
    assert!(service.status().await.unwrap().index_ready);
    service.index(f.index(&[])).await.unwrap();
    assert_eq!(
        service.search(f.search("beta", &[])).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn data_in_vault_and_foreign_databases_are_rejected() {
    let f = Fixture::new();
    assert!(
        VaultService::open(
            &f.vault,
            std::path::Path::new(""),
            Arc::new(FakeVectors::default())
        )
        .await
        .is_err()
    );
    assert!(
        VaultService::open(
            &f.vault,
            &f.vault.join("data"),
            Arc::new(FakeVectors::default())
        )
        .await
        .is_err()
    );
    assert!(!f.vault.join("data").exists());
    f.write("a.md", "alpha");
    SqliteStore::open(&f.data.join("metadata.sqlite"))
        .unwrap()
        .import(&f.vault, &[])
        .unwrap();
    let other = f.root.join("other");
    fs::create_dir(&other).unwrap();
    assert!(
        VaultService::open(&other, &f.data, Arc::new(FakeVectors::default()))
            .await
            .is_err()
    );
    fs::write(f.data.join("metadata.sqlite"), "not sqlite").unwrap();
    assert!(
        VaultService::open(&f.vault, &f.data, Arc::new(FakeVectors::default()))
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_data_children_cannot_write_into_vault() {
    use std::os::unix::fs::symlink;
    for name in ["tantivy", "metadata.sqlite"] {
        let f = Fixture::new();
        fs::create_dir(&f.data).unwrap();
        let target = f.vault.join(name);
        if name == "tantivy" {
            fs::create_dir(&target).unwrap();
        } else {
            fs::write(&target, "keep").unwrap();
        }
        symlink(&target, f.data.join(name)).unwrap();
        assert!(
            VaultService::open(&f.vault, &f.data, Arc::new(FakeVectors::default()))
                .await
                .is_err()
        );
        if name == "metadata.sqlite" {
            assert_eq!(fs::read_to_string(target).unwrap(), "keep");
        }
        assert!(!f.data.join("metadata.sqlite.import.lock").exists());
    }
}

#[tokio::test]
async fn vectors_receive_only_changed_ids_and_semantic_hits_use_current_sqlite_positions() {
    use vault_core::SearchMode;
    let f = Fixture::new();
    f.write("a.md", "# A\nalpha\n\n# B\nbeta\n");
    f.write("b.md", "中文笔记");
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    let first = service.index(f.index(&[])).await.unwrap();
    assert_eq!(first.chunks.added, 3);
    assert_eq!(vectors.calls.lock().unwrap()[0].0.len(), 3);
    let beta = service.search(f.search("beta", &[])).await.unwrap()[0]
        .stored
        .chunk_id;
    let second = service.index(f.index(&[])).await.unwrap();
    assert_eq!(second.rebuild.generation, first.rebuild.generation);
    assert_eq!(vectors.calls.lock().unwrap().len(), 1);
    f.write("a.md", "# A\nalpha longer\nextra line\n\n# B\nbeta\n");
    service.index(f.index(&["a.md"])).await.unwrap();
    {
        let calls = vectors.calls.lock().unwrap();
        assert_eq!((calls[1].0.len(), calls[1].1.len()), (1, 1));
        assert!(!calls[1].0.contains(&beta));
    }
    *vectors.hits.lock().unwrap() = Some(vec![(beta, 0.95)]);
    let mut request = f.search("相似含义", &["a.md", "b.md"]);
    request.mode = SearchMode::Semantic;
    let hit = service.search(request.clone()).await.unwrap().remove(0);
    assert_eq!(hit.stored.chunk_id, beta);
    assert_eq!(hit.stored.chunk.start_line, 6);
    assert_eq!(hit.stored.chunk.text, "beta\n");
    assert_eq!(hit.stored.revision, 2);
    // Removing the original note does not remove it from the saved snapshot.
    fs::remove_file(f.vault.join("a.md")).unwrap();
    assert_eq!(
        service.search(request.clone()).await.unwrap()[0].stored,
        hit.stored
    );
    *vectors.hits.lock().unwrap() = None;
    let deleted = service.index(f.index(&[])).await.unwrap();
    assert_eq!(deleted.chunks.deleted, 2);
    assert!(!vectors.points.lock().unwrap().contains_key(&beta));
    request.files = vec!["b.md".into()];
    assert_eq!(service.search(request).await.unwrap().len(), 1);
}

#[tokio::test]
async fn semantic_scope_validation_and_invalid_cloud_results_fail_explicitly() {
    use vault_core::SearchMode;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("b.md", "beta");
    f.write("empty.md", "# Heading\n");
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    service.index(f.index(&[])).await.unwrap();
    let a = service.search(f.search("alpha", &[])).await.unwrap()[0]
        .stored
        .chunk_id;
    let mut request = f.search("similar", &["a.md", "b.md"]);
    request.mode = SearchMode::Semantic;
    assert_eq!(service.search(request.clone()).await.unwrap().len(), 2);
    request.files = vec!["missing.md".into()];
    assert_eq!(
        service.search(request.clone()).await.unwrap_err().code(),
        ErrorCode::InvalidRequest
    );
    request.files = vec!["empty.md".into()];
    assert!(service.search(request.clone()).await.unwrap().is_empty());
    *vectors.hits.lock().unwrap() = Some(vec![(a, 0.9)]);
    request.files = vec!["b.md".into()];
    assert!(service.search(request.clone()).await.is_err());
    request.files.clear();
    for hits in [
        vec![(999999, 0.9)],
        vec![(a, f32::NAN)],
        vec![(a, 0.9), (a, 0.8)],
    ] {
        *vectors.hits.lock().unwrap() = Some(hits);
        assert!(service.search(request.clone()).await.is_err());
    }
}

#[tokio::test]
async fn vector_failure_is_not_success_and_does_not_publish_tantivy() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    service.index(f.index(&[])).await.unwrap();
    let current = fs::read(f.data.join("tantivy/CURRENT")).unwrap();
    f.write("a.md", "beta");
    vectors
        .fail_apply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let error = service.index(f.index(&[])).await.unwrap_err();
    assert!(error.to_string().contains("vector"));
    assert!(error.to_string().contains("run index again"));
    assert_eq!(fs::read(f.data.join("tantivy/CURRENT")).unwrap(), current);
    assert!(!service.status().await.unwrap().index_ready);
    assert_eq!(
        SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
            .unwrap()
            .list()
            .unwrap()[0]
            .chunk
            .text,
        "beta"
    );
    vectors
        .fail_apply
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        service
            .search(f.search("alpha", &[]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IndexRepairRequired
    );
    let retry = service.index(f.index(&[])).await.unwrap();
    assert_eq!(retry.import.updated, 0);
    assert_eq!(retry.import.unchanged, 1);
    assert_eq!(
        service.search(f.search("beta", &[])).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn connection_failure_and_existing_chunks_with_empty_vectors_prevent_startup() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let vectors = Arc::new(FakeVectors::default());
    vectors.fail_connect.store(true, SeqCst);
    assert!(
        VaultService::open(&f.vault, &f.data, vectors.clone())
            .await
            .is_err()
    );
    vectors.fail_connect.store(false, SeqCst);
    // Build healthy local indexes, then connect a different empty collection.
    let healthy = f.service().await;
    healthy.index(f.index(&[])).await.unwrap();
    drop(healthy);
    let current = fs::read(f.data.join("tantivy/CURRENT")).unwrap();
    for _ in 0..2 {
        let error = match VaultService::open(&f.vault, &f.data, vectors.clone()).await {
            Ok(_) => panic!("existing chunks must not be automatically uploaded"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("automatic upload"));
        assert!(error.to_string().contains("fresh local storage"));
    }
    assert!(vectors.calls.lock().unwrap().is_empty());
    assert!(vectors.points.lock().unwrap().is_empty());
    assert_eq!(fs::read(f.data.join("tantivy/CURRENT")).unwrap(), current);
}

#[tokio::test]
async fn emptied_vectors_are_rejected_before_importing_new_file_content() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    let before = SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
        .unwrap()
        .list()
        .unwrap();
    let current = fs::read(f.data.join("tantivy/CURRENT")).unwrap();
    let calls = f.vectors.calls.lock().unwrap().len();
    f.vectors.points.lock().unwrap().clear();
    f.write("a.md", "beta");
    let error = service.index(f.index(&[])).await.unwrap_err();
    assert!(error.to_string().contains("automatic upload"));
    assert_eq!(f.vectors.calls.lock().unwrap().len(), calls);
    assert_eq!(
        SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
            .unwrap()
            .list()
            .unwrap(),
        before
    );
    assert_eq!(fs::read(f.data.join("tantivy/CURRENT")).unwrap(), current);
}

#[tokio::test]
async fn partial_first_upload_is_repaired_after_restart() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "# One\nalpha\n# Two\nbeta\n# Three\ngamma\n");
    let service = f.service().await;
    f.vectors.fail_after_first_upsert.store(true, SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    assert_eq!(f.vectors.points.lock().unwrap().len(), 1);
    assert!(!f.data.join("tantivy/CURRENT").exists());
    drop(service);
    let reopened = f.service().await;
    assert!(!reopened.status().await.unwrap().index_ready);
    let calls = f.vectors.calls.lock().unwrap().len();
    reopened.index(f.index(&[])).await.unwrap();
    assert_eq!(f.vectors.calls.lock().unwrap().len(), calls + 1);
    assert_eq!(f.vectors.points.lock().unwrap().len(), 3);
    assert!(reopened.status().await.unwrap().index_ready);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_waiter_does_not_release_admission_during_cloud_write() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    vectors.pause_apply.store(true, SeqCst);
    let copy = service.clone();
    let request = f.index(&[]);
    let waiter = tokio::spawn(async move { copy.index(request).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        vectors.entered.notified(),
    )
    .await
    .unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexBusy
    );
    let mut query = f.search("相似", &[]);
    query.mode = vault_core::SearchMode::Semantic;
    assert_eq!(
        service.search(query).await.unwrap_err().code(),
        ErrorCode::IndexBusy
    );
    assert!(!service.status().await.unwrap().index_ready);
    vectors.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !service.status().await.unwrap().index_ready {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        service.search(f.search("beta", &[])).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn empty_vault_can_be_indexed_populated_and_cleared_again() {
    let f = Fixture::new();
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    assert_eq!(
        service
            .index(f.index(&[]))
            .await
            .unwrap()
            .rebuild
            .indexed_chunks,
        0
    );
    f.write("a.md", "alpha");
    assert_eq!(service.index(f.index(&[])).await.unwrap().chunks.added, 1);
    fs::remove_file(f.vault.join("a.md")).unwrap();
    let result = service.index(f.index(&[])).await.unwrap();
    assert_eq!(result.chunks.deleted, 1);
    assert_eq!(result.rebuild.indexed_chunks, 0);
    assert!(vectors.points.lock().unwrap().is_empty());
    assert!(
        service
            .search(f.search("alpha", &[]))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(service.status().await.unwrap().index_ready);
    // A Cloud collection remains empty for an empty snapshot; restart needs no upload.
    drop(service);
    let reopened = VaultService::open(&f.vault, &f.data, vectors)
        .await
        .unwrap();
    assert!(reopened.status().await.unwrap().index_ready);
    let mut query = f.search("anything", &[]);
    query.mode = vault_core::SearchMode::Semantic;
    assert!(reopened.search(query).await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_first_publication_replays_the_saved_delta() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let vectors = Arc::new(FakeVectors::default());
    let service = VaultService::open(&f.vault, &f.data, vectors.clone())
        .await
        .unwrap();
    vectors
        .fail_apply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    assert!(!f.data.join("tantivy/CURRENT").exists());
    vectors
        .fail_apply
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let result = service.index(f.index(&[])).await.unwrap();
    assert_eq!(result.import.unchanged, 1);
    assert!(f.data.join("tantivy/CURRENT").exists());
    assert!(service.status().await.unwrap().index_ready);
}

#[tokio::test]
async fn pending_restart_is_offline_and_recovery_uses_saved_text_before_latest_edits() {
    use std::sync::atomic::Ordering::SeqCst;
    use vault_core::IndexState;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("b.md", "other");
    let service = f.service().await;
    assert_eq!(
        service.status().await.unwrap().index_state,
        IndexState::Unindexed
    );
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "bravo");
    f.vectors.fail_apply.store(true, SeqCst);
    assert!(service.index(f.index(&["a.md"])).await.is_err());
    assert_eq!(
        service.status().await.unwrap().index_state,
        IndexState::NeedsRepair
    );
    for mode in [
        vault_core::SearchMode::Keyword,
        vault_core::SearchMode::Semantic,
    ] {
        let mut request = f.search("alpha", &[]);
        request.mode = mode;
        assert_eq!(
            service.search(request).await.unwrap_err().code(),
            ErrorCode::IndexRepairRequired
        );
    }
    drop(service);
    f.write("a.md", "charlie");
    f.vectors.fail_connect.store(true, SeqCst);
    let service = f.service().await;
    assert_eq!(
        service.status().await.unwrap().index_state,
        IndexState::NeedsRepair
    );
    assert!(service.index(f.index(&["a.md"])).await.is_err());
    assert_eq!(
        service.status().await.unwrap().index_state,
        IndexState::NeedsRepair
    );
    f.vectors.fail_apply.store(false, SeqCst);
    f.vectors.fail_connect.store(false, SeqCst);
    let start = f.vectors.uploads.lock().unwrap().len();
    let response = service.index(f.index(&["a.md"])).await.unwrap();
    assert_eq!(response.import.updated, 1);
    {
        let uploads = f.vectors.uploads.lock().unwrap();
        assert_eq!(uploads[start][0].chunk.text, "bravo");
        assert_eq!(uploads[start + 1][0].chunk.text, "charlie");
    }
    assert_eq!(
        service
            .search(f.search("charlie", &[]))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        service
            .search(f.search("bravo", &[]))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        service.status().await.unwrap().index_state,
        IndexState::Ready
    );
}

#[tokio::test]
async fn previous_scope_is_repaired_even_when_current_request_selects_another_file() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("b.md", "beta");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "bravo");
    f.vectors.fail_apply.store(true, SeqCst);
    assert!(service.index(f.index(&["a.md"])).await.is_err());
    f.write("a.md", "charlie");
    f.write("b.md", "delta");
    f.vectors.fail_apply.store(false, SeqCst);
    let result = service.index(f.index(&["b.md"])).await.unwrap();
    assert_eq!(result.import.updated, 1);
    assert_eq!(
        service
            .search(f.search("bravo", &["a.md"]))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        service
            .search(f.search("charlie", &[]))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        service
            .search(f.search("delta", &["b.md"]))
            .await
            .unwrap()
            .len(),
        1
    );
    service.index(f.index(&["a.md"])).await.unwrap();
    assert_eq!(
        service
            .search(f.search("charlie", &[]))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn partial_second_batch_and_false_success_keep_pending_until_verified() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write(
        "a.md",
        &(0..66)
            .map(|i| format!("# Section {i}\ntext {i}\n"))
            .collect::<String>(),
    );
    let service = f.service().await;
    f.vectors.fail_after_batch.store(true, SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    assert_eq!(f.vectors.points.lock().unwrap().len(), 64);
    service.index(f.index(&[])).await.unwrap();
    assert_eq!(f.vectors.points.lock().unwrap().len(), 66);
    f.write("a.md", "changed");
    f.vectors.skip_delete.store(true, SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    assert_eq!(
        service.status().await.unwrap().index_state,
        vault_core::IndexState::NeedsRepair
    );
    f.vectors.skip_delete.store(false, SeqCst);
    service.index(f.index(&[])).await.unwrap();
    assert_eq!(f.vectors.points.lock().unwrap().len(), 1);
    f.write("a.md", "changed again");
    f.vectors.skip_upsert.store(true, SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    f.vectors.skip_upsert.store(false, SeqCst);
    service.index(f.index(&[])).await.unwrap();
    assert_eq!(
        service.search(f.search("again", &[])).await.unwrap().len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_update_waits_for_existing_search_and_rejects_new_work_after_cancellation() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.vectors.pause_search.store(true, SeqCst);
    let mut query = f.search("anything", &[]);
    query.mode = vault_core::SearchMode::Semantic;
    let copy = service.clone();
    let search = tokio::spawn(async move { copy.search(query).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.vectors.entered.notified(),
    )
    .await
    .unwrap();
    f.write("a.md", "beta");
    let copy = service.clone();
    let request = f.index(&[]);
    let writer = tokio::spawn(async move { copy.index(request).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while service.status().await.unwrap().index_state != vault_core::IndexState::Updating {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    writer.abort();
    assert!(writer.await.unwrap_err().is_cancelled());
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexBusy
    );
    assert_eq!(
        service
            .search(f.search("alpha", &[]))
            .await
            .unwrap_err()
            .code(),
        ErrorCode::IndexBusy
    );
    assert_eq!(
        SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
            .unwrap()
            .list()
            .unwrap()[0]
            .chunk
            .text,
        "alpha"
    );
    f.vectors.release.notify_one();
    assert_eq!(search.await.unwrap().unwrap()[0].stored.chunk.text, "alpha");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !service.status().await.unwrap().index_ready {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        service.search(f.search("beta", &[])).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn one_daemon_owns_data_dir_until_last_clone_is_dropped() {
    let f = Fixture::new();
    let service = f.service().await;
    let copy = service.clone();
    drop(service);
    assert!(
        VaultService::open(&f.vault, &f.data, f.vectors.clone())
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("already owned")
    );
    drop(copy);
    let restarted = f.service().await;
    assert!(!restarted.status().await.unwrap().index_ready);
}

#[tokio::test]
async fn new_local_storage_does_not_adopt_nonempty_cloud_and_same_count_wrong_ids_fail() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    assert!(
        VaultService::open(&f.vault, &f.root.join("new-data"), f.vectors.clone())
            .await
            .err()
            .unwrap()
            .to_string()
            .contains("empty Qdrant collection")
    );
    let mut wrong = f
        .vectors
        .points
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    f.vectors.points.lock().unwrap().clear();
    wrong.chunk_id += 1000;
    f.vectors
        .points
        .lock()
        .unwrap()
        .insert(wrong.chunk_id, wrong);
    f.write("a.md", "beta");
    assert!(service.index(f.index(&[])).await.is_err());
    assert_eq!(
        SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
            .unwrap()
            .list()
            .unwrap()[0]
            .chunk
            .text,
        "alpha"
    );
}

#[tokio::test]
async fn missing_existing_collection_during_pending_is_not_recreated_by_retry() {
    use std::sync::atomic::Ordering::SeqCst;
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    f.vectors.fail_apply.store(true, SeqCst);
    assert!(service.index(f.index(&[])).await.is_err());
    drop(service);
    f.vectors.fail_apply.store(false, SeqCst);
    f.vectors.collection_missing.store(true, SeqCst);
    f.vectors.points.lock().unwrap().clear();
    let service = f.service().await;
    assert!(
        service
            .index(f.index(&[]))
            .await
            .unwrap_err()
            .to_string()
            .contains("external deletion")
    );
    assert!(f.vectors.collection_missing.load(SeqCst));
    assert_eq!(
        service.status().await.unwrap().index_state,
        vault_core::IndexState::NeedsRepair
    );
}

#[tokio::test]
async fn dual_vector_and_hybrid_queries_fuse_once_and_keep_filter_before_top_k() {
    use vault_core::SearchMode;
    use vaultd::retrieval::VectorField;
    let f = Fixture::new();
    f.write("a.md", "# Alpha\nbody\n");
    f.write("b.md", "# Beta\nbody\n");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    let chunks = SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
        .unwrap()
        .list()
        .unwrap();
    let a = chunks
        .iter()
        .find(|c| c.chunk.file_path == std::path::Path::new("a.md"))
        .unwrap()
        .chunk_id;
    let b = chunks
        .iter()
        .find(|c| c.chunk.file_path == std::path::Path::new("b.md"))
        .unwrap()
        .chunk_id;
    *f.vectors.title_hits.lock().unwrap() = Some(vec![(b, 0.01), (a, 0.001)]);
    *f.vectors.body_hits.lock().unwrap() = Some(vec![(a, 900.0), (b, 800.0)]);
    let mut request = f.search("Alpha", &[]);
    request.mode = SearchMode::Semantic;
    let hits = service.search(request.clone()).await.unwrap();
    assert_eq!(
        hits.iter().map(|h| h.stored.chunk_id).collect::<Vec<_>>(),
        [b, a]
    );
    request.mode = SearchMode::Hybrid;
    request.query = "unknown:Alpha \"unclosed".into();
    let hits = service.search(request).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].stored.chunk_id, a);
    assert_ne!(hits[0].stored.chunk_id, hits[1].stored.chunk_id);
    *f.vectors.title_hits.lock().unwrap() = None;
    *f.vectors.body_hits.lock().unwrap() = None;
    let mut request = f.search("Alpha", &["a.md"]);
    request.mode = SearchMode::Hybrid;
    request.limit = Some(1);
    f.vectors.search_calls.lock().unwrap().clear();
    assert_eq!(service.search(request).await.unwrap()[0].stored.chunk_id, a);
    let calls = f.vectors.search_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for field in [VectorField::Title, VectorField::Body] {
        assert!(calls.contains(&(field, 20, vec![PathBuf::from("a.md")])));
    }
}

#[tokio::test]
async fn every_required_vector_channel_failure_is_an_error_without_keyword_fallback() {
    use vault_core::SearchMode;
    use vaultd::retrieval::VectorField;
    let f = Fixture::new();
    f.write("a.md", "Alpha body");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    for field in [VectorField::Title, VectorField::Body] {
        *f.vectors.fail_search_field.lock().unwrap() = Some(field);
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            let mut request = f.search("Alpha", &[]);
            request.mode = mode;
            assert!(service.search(request).await.is_err());
        }
        assert_eq!(
            service.search(f.search("Alpha", &[])).await.unwrap().len(),
            1
        );
    }
}

#[tokio::test]
async fn oversized_embedding_query_fails_before_contacting_any_channel() {
    let f = Fixture::new();
    f.write("a.md", "body");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    for mode in [
        vault_core::SearchMode::Semantic,
        vault_core::SearchMode::Hybrid,
    ] {
        let mut request = f.search(&"异步任务取消 ".repeat(1000), &[]);
        request.mode = mode;
        assert_eq!(
            service.search(request).await.unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
    }
    assert!(f.vectors.search_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_channel_candidates_are_rejected_even_when_outside_final_top_k() {
    use vault_core::SearchMode;
    use vaultd::retrieval::VectorField;
    let f = Fixture::new();
    f.write("a.md", "# Alpha\nbody\n");
    f.write("b.md", "# Beta\nbody\n");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    let chunks = SqliteStore::open_existing(&f.data.join("metadata.sqlite"))
        .unwrap()
        .list()
        .unwrap();
    let a = chunks
        .iter()
        .find(|c| c.chunk.file_path == std::path::Path::new("a.md"))
        .unwrap()
        .chunk_id;
    let b = chunks
        .iter()
        .find(|c| c.chunk.file_path == std::path::Path::new("b.md"))
        .unwrap()
        .chunk_id;
    for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
        let mut request = f.search("Alpha", &["a.md"]);
        request.mode = mode;
        request.limit = Some(1);
        *f.vectors.title_hits.lock().unwrap() = Some(vec![(a, 0.9)]);
        *f.vectors.body_hits.lock().unwrap() = Some(vec![(a, 0.9)]);
        assert_eq!(
            service.search(request.clone()).await.unwrap()[0]
                .stored
                .chunk_id,
            a
        );
        for field in [VectorField::Title, VectorField::Body] {
            for bad_id in [b, i64::MAX] {
                *f.vectors.title_hits.lock().unwrap() = Some(vec![(a, 0.9)]);
                *f.vectors.body_hits.lock().unwrap() = Some(vec![(a, 0.9)]);
                let target = match field {
                    VectorField::Title => &f.vectors.title_hits,
                    VectorField::Body => &f.vectors.body_hits,
                };
                *target.lock().unwrap() = Some(vec![(a, 0.9), (bad_id, 0.1)]);
                assert!(service.search(request.clone()).await.is_err());
            }
        }
    }
}
