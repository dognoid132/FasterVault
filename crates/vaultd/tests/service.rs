use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use vault_core::{ErrorCode, IndexRequest, SearchRequest};
use vaultd::{service::VaultService, storage::SqliteStore};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    vault: PathBuf,
    data: PathBuf,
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
        }
    }
    fn service(&self) -> VaultService {
        VaultService::open(&self.vault, &self.data).unwrap()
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
    let service = f.service();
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
    let service = f.service();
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
    let service = f.service();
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
    let service = f.service();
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
    let service = f.service();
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
    // Stale is allowed at startup; rebuild restores availability.
    let restarted = f.service();
    assert!(!restarted.status().await.unwrap().index_ready);
    restarted.index(f.index(&[])).await.unwrap();
    assert!(restarted.status().await.unwrap().index_ready);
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
    assert!(VaultService::open(&f.vault, &f.data).is_err());
}

#[tokio::test]
async fn rebuild_failure_reports_the_committed_import_and_releases_admission() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.service();
    service.index(f.index(&[])).await.unwrap();
    f.write("a.md", "beta");
    let state = f.data.join("tantivy/INDEX_STATE.json");
    let saved = fs::read(&state).unwrap();
    fs::write(&state, "{broken").unwrap();
    let error = service.index(f.index(&[])).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("rebuild failed (SQLite import already committed)")
    );
    assert_eq!(error.code(), ErrorCode::Internal);
    assert!(!service.status().await.unwrap().index_ready);
    fs::write(state, saved).unwrap();
    service.index(f.index(&[])).await.unwrap();
    assert_eq!(
        service.search(f.search("beta", &[])).await.unwrap().len(),
        1
    );
}

#[test]
fn data_in_vault_and_foreign_databases_are_rejected() {
    let f = Fixture::new();
    assert!(VaultService::open(&f.vault, std::path::Path::new("")).is_err());
    assert!(VaultService::open(&f.vault, &f.vault.join("data")).is_err());
    assert!(!f.vault.join("data").exists());
    f.write("a.md", "alpha");
    SqliteStore::open(&f.data.join("metadata.sqlite"))
        .unwrap()
        .import(&f.vault, &[])
        .unwrap();
    let other = f.root.join("other");
    fs::create_dir(&other).unwrap();
    assert!(VaultService::open(&other, &f.data).is_err());
    fs::write(f.data.join("metadata.sqlite"), "not sqlite").unwrap();
    assert!(VaultService::open(&f.vault, &f.data).is_err());
}

#[cfg(unix)]
#[test]
fn symlinked_data_children_cannot_write_into_vault() {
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
        assert!(VaultService::open(&f.vault, &f.data).is_err());
        if name == "metadata.sqlite" {
            assert_eq!(fs::read_to_string(target).unwrap(), "keep");
        }
        assert!(!f.data.join("metadata.sqlite.import.lock").exists());
    }
}
