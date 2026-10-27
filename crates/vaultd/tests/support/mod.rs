#![allow(dead_code)]
use async_trait::async_trait;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use vault_core::StoredChunk;
use vaultd::qdrant::{QdrantError, VectorStore};

#[derive(Default)]
pub struct FakeVectors {
    pub points: Mutex<BTreeMap<i64, StoredChunk>>,
    pub calls: Mutex<Vec<(Vec<i64>, Vec<i64>)>>,
    pub hits: Mutex<Option<Vec<(i64, f32)>>>,
    pub fail_connect: AtomicBool,
    pub fail_apply: AtomicBool,
    pub fail_after_first_upsert: AtomicBool,
    pub pause_apply: AtomicBool,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}
#[async_trait]
impl VectorStore for FakeVectors {
    async fn ensure_ready(&self, _: &Path) -> Result<bool, QdrantError> {
        if self.fail_connect.load(Ordering::SeqCst) {
            return Err(QdrantError("injected connection failure".into()));
        }
        Ok(self.points.lock().unwrap().is_empty())
    }
    async fn apply(&self, upsert: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        if self.pause_apply.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.calls.lock().unwrap().push((
            upsert.iter().map(|c| c.chunk_id).collect(),
            deleted.to_vec(),
        ));
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(QdrantError("injected vector write failure".into()));
        }
        let mut points = self.points.lock().unwrap();
        for id in deleted {
            points.remove(id);
        }
        for chunk in upsert {
            points.insert(chunk.chunk_id, chunk.clone());
            if self.fail_after_first_upsert.swap(false, Ordering::SeqCst) {
                return Err(QdrantError("injected partial vector write failure".into()));
            }
        }
        Ok(())
    }
    async fn search(
        &self,
        _: &str,
        limit: usize,
        files: &[PathBuf],
    ) -> Result<Vec<(i64, f32)>, QdrantError> {
        if let Some(hits) = self.hits.lock().unwrap().clone() {
            return Ok(hits);
        }
        Ok(self
            .points
            .lock()
            .unwrap()
            .values()
            .filter(|c| files.is_empty() || files.contains(&c.chunk.file_path))
            .take(limit)
            .map(|c| (c.chunk_id, 0.9))
            .collect())
    }
}
