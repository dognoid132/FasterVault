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
            limit: 5,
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
    query.limit = 0;
    assert_eq!(
        service.search(query).await.unwrap_err().code(),
        ErrorCode::InvalidRequest
    );
}

#[tokio::test]
async fn readiness_revalidates_external_changes_and_corruption() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service().await;
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    // A disk edit alone does not change the committed snapshot.
    assert!(service.status().await.unwrap().index_ready);
    SqliteStore::open(&f.data.join("metadata.sqlite"))
        .unwrap()
        .import(&f.vault, &[])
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
    // W07 allows startup but cannot recover a delta lost through an external import.
    let restarted = f.service().await;
    assert!(!restarted.status().await.unwrap().index_ready);
    assert_eq!(
        restarted.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexStale
    );
    assert!(!restarted.status().await.unwrap().index_ready);
    // A stale fingerprint must not hide physical corruption at the next startup.
    f.write("b.md", "extra chunk");
    SqliteStore::open(&f.data.join("metadata.sqlite"))
        .unwrap()
        .import(&f.vault, &[])
        .unwrap();
    let name = fs::read_to_string(f.data.join("tantivy/CURRENT")).unwrap();
    fs::write(
        f.data.join("tantivy").join(name.trim()).join("meta.json"),
        "{broken",
    )
    .unwrap();
    assert!(restarted.status().await.is_err());
    assert!(
        VaultService::open(&f.vault, &f.data, Arc::new(FakeVectors::default()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rebuild_failure_reports_the_committed_import_and_releases_admission() {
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
    let error = service.index(f.index(&[])).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rebuild failed (SQLite import already committed)")
    );
    assert_eq!(error.code(), ErrorCode::Internal);
    fs::write(manifest, saved).unwrap();
    assert!(!service.status().await.unwrap().index_ready);
    // The gate was released, but the committed delta cannot be recovered in W07.
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexStale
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
    assert_eq!(vectors.calls.lock().unwrap()[1], (vec![], vec![]));
    f.write("a.md", "# A\nalpha longer\nextra line\n\n# B\nbeta\n");
    service.index(f.index(&["a.md"])).await.unwrap();
    {
        let calls = vectors.calls.lock().unwrap();
        assert_eq!((calls[2].0.len(), calls[2].1.len()), (1, 1));
        assert!(!calls[2].0.contains(&beta));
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
    assert!(error.to_string().contains("incomplete"));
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
    // W07 reports the lost delta; it must not claim recovery by publishing an empty delta.
    assert_eq!(
        service.index(f.index(&[])).await.unwrap_err().code(),
        ErrorCode::IndexStale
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
async fn partial_first_upload_cannot_be_reported_as_complete_after_restart() {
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
    assert!(reopened.index(f.index(&[])).await.is_err());
    assert_eq!(f.vectors.calls.lock().unwrap().len(), calls);
    assert!(!reopened.status().await.unwrap().index_ready);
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
async fn missing_first_publication_cannot_turn_a_lost_delta_into_success() {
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
    let error = service.index(f.index(&[])).await.unwrap_err();
    assert!(error.to_string().contains("fresh local storage"));
    assert!(!f.data.join("tantivy/CURRENT").exists());
}
