//! Subprocess interruption tests use disk-backed vectors, never Cloud credentials.
mod support;
use async_trait::async_trait;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use support::FakeVectors;
use vault_core::{IndexRequest, IndexState, SearchMode, SearchRequest, StoredChunk};
use vaultd::{
    qdrant::{QdrantError, VectorStore},
    service::VaultService,
};

struct DiskVectors {
    inner: FakeVectors,
    root: PathBuf,
    stage: String,
    checks: AtomicUsize,
    wrote: AtomicBool,
}
impl DiskVectors {
    fn new(root: &Path, stage: &str) -> Self {
        let inner = FakeVectors::default();
        if let Ok(bytes) = fs::read(root.join("vectors.json")) {
            let chunks: Vec<StoredChunk> = serde_json::from_slice(&bytes).unwrap();
            inner
                .points
                .lock()
                .unwrap()
                .extend(chunks.into_iter().map(|c| (c.chunk_id, c)));
        }
        Self {
            inner,
            root: root.to_owned(),
            stage: stage.into(),
            checks: AtomicUsize::new(0),
            wrote: AtomicBool::new(false),
        }
    }
    fn save(&self) {
        let points: Vec<_> = self
            .inner
            .points
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        fs::write(
            self.root.join("vectors.json"),
            serde_json::to_vec(&points).unwrap(),
        )
        .unwrap();
    }
    fn pause(&self) {
        fs::write(self.root.join("paused"), &self.stage).unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}
#[async_trait]
impl VectorStore for DiskVectors {
    async fn ensure_ready(
        &self,
        root: &Path,
        allow_create: bool,
        profile: &str,
    ) -> Result<bool, QdrantError> {
        if self.stage == "before_sql" && self.checks.fetch_add(1, Ordering::SeqCst) == 1 {
            self.pause();
        }
        self.inner.ensure_ready(root, allow_create, profile).await
    }
    async fn apply(&self, upsert: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        if self.stage == "after_sql" {
            self.pause();
        }
        if self.stage == "partial" {
            self.inner.apply(&upsert[..1], deleted).await?;
            self.save();
            self.pause();
        }
        self.inner.apply(upsert, deleted).await?;
        self.save();
        self.wrote.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn verify(&self, current: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        self.inner.verify(current, deleted).await?;
        if self.stage == "before_current" && self.wrote.load(Ordering::SeqCst) {
            self.pause();
        }
        Ok(())
    }
    async fn search(
        &self,
        query: &str,
        field: vaultd::retrieval::VectorField,
        limit: usize,
        files: &[PathBuf],
    ) -> Result<Vec<(i64, f32)>, QdrantError> {
        self.inner.search(query, field, limit, files).await
    }
}

#[tokio::test]
async fn interruption_child() {
    let Some(root) = std::env::var_os("FASTERVAULT_RECOVERY_TEST_ROOT").map(PathBuf::from) else {
        return;
    };
    let stage = std::env::var("FASTERVAULT_RECOVERY_TEST_STAGE").unwrap();
    let vectors = Arc::new(DiskVectors::new(&root, &stage));
    let vault = fs::canonicalize(root.join("vault")).unwrap();
    let service = VaultService::open(&vault, &root.join("data"), vectors.clone())
        .await
        .unwrap();
    if stage == "after_current" {
        let db = rusqlite::Connection::open(root.join("data/metadata.sqlite")).unwrap();
        db.execute_batch("CREATE TRIGGER stop_clear BEFORE DELETE ON pending_update BEGIN SELECT RAISE(ABORT, 'injected before clear'); END;").unwrap();
    }
    let result = service
        .index(IndexRequest {
            vault_path: vault,
            files: vec![],
        })
        .await;
    if stage == "after_current" {
        assert!(result.is_err());
        assert!(root.join("data/tantivy/CURRENT").exists());
        vectors.pause();
    }
    result.unwrap();
    assert_eq!(stage, "after_clear");
    vectors.pause();
}

#[test]
fn killed_process_preserves_work_and_releases_ownership_at_each_boundary() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for stage in [
        "before_sql",
        "after_sql",
        "partial",
        "before_current",
        "after_current",
        "after_clear",
    ] {
        let root = std::env::temp_dir().join(format!(
            "fastervault-kill-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(root.join("vault")).unwrap();
        fs::write(
            root.join("vault/a.md"),
            "# First\nbravo\n# Second\n中文恢复\n# Third\ncharlie\n",
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interruption_child", "--nocapture"])
            .env("FASTERVAULT_RECOVERY_TEST_ROOT", &root)
            .env("FASTERVAULT_RECOVERY_TEST_STAGE", stage)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join("paused").exists() {
            if let Some(exit) = child.try_wait().unwrap() {
                panic!("child exited before {stage}: {exit}");
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("child did not reach {stage}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        runtime.block_on(async {
            let vectors = Arc::new(DiskVectors::new(&root, ""));
            assert!(
                VaultService::open(&root.join("vault"), &root.join("data"), vectors)
                    .await
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("already owned")
            );
        });
        child.kill().unwrap();
        child.wait().unwrap();
        let db = rusqlite::Connection::open(root.join("data/metadata.sqlite")).unwrap();
        db.execute_batch("DROP TRIGGER IF EXISTS stop_clear")
            .unwrap();
        drop(db);
        runtime.block_on(async {
            let vault = fs::canonicalize(root.join("vault")).unwrap();
            let vectors = Arc::new(DiskVectors::new(&root, ""));
            let service = VaultService::open(&vault, &root.join("data"), vectors.clone())
                .await
                .unwrap();
            let expected = match stage {
                "before_sql" => IndexState::Unindexed,
                "after_clear" => IndexState::Ready,
                _ => IndexState::NeedsRepair,
            };
            assert_eq!(
                service.status().await.unwrap().index_state,
                expected,
                "{stage}"
            );
            service
                .index(IndexRequest {
                    vault_path: vault.clone(),
                    files: vec![],
                })
                .await
                .unwrap();
            assert_eq!(vectors.inner.points.lock().unwrap().len(), 3, "{stage}");
            for mode in [
                SearchMode::Keyword,
                SearchMode::Semantic,
                SearchMode::Hybrid,
            ] {
                let hits = service
                    .search(SearchRequest {
                        vault_path: vault.clone(),
                        query: "中文恢复".into(),
                        mode,
                        files: vec!["a.md".into()],
                        limit: Some(5),
                    })
                    .await
                    .unwrap();
                assert!(
                    hits.iter()
                        .any(|h| h.stored.chunk.text.contains("中文恢复")),
                    "{stage}"
                );
            }
            assert_eq!(
                service.status().await.unwrap().index_state,
                IndexState::Ready
            );
        });
        fs::remove_dir_all(root).unwrap();
    }
}
