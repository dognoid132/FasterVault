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

pub struct FakeLanguageModel {
    pub calls: Mutex<Vec<(String, String)>>,
    pub result: Mutex<Result<String, vaultd::llm::LlmError>>,
    pub pause: AtomicBool,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

impl Default for FakeLanguageModel {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            result: Mutex::new(Ok("公开回答。[1]".into())),
            pause: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }
}

#[async_trait]
impl vaultd::llm::LanguageModel for FakeLanguageModel {
    async fn generate(&self, system: &str, user: &str) -> Result<String, vaultd::llm::LlmError> {
        self.calls
            .lock()
            .unwrap()
            .push((system.into(), user.into()));
        if self.pause.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.result.lock().unwrap().clone()
    }
}

#[derive(Default)]
pub struct FakeVectors {
    pub points: Mutex<BTreeMap<i64, StoredChunk>>,
    pub calls: Mutex<Vec<(Vec<i64>, Vec<i64>)>>,
    pub uploads: Mutex<Vec<Vec<StoredChunk>>>,
    pub hits: Mutex<Option<Vec<(i64, f32)>>>,
    pub title_hits: Mutex<Option<Vec<(i64, f32)>>>,
    pub body_hits: Mutex<Option<Vec<(i64, f32)>>>,
    pub fail_search_field: Mutex<Option<vaultd::retrieval::VectorField>>,
    pub search_calls: Mutex<Vec<(vaultd::retrieval::VectorField, usize, Vec<PathBuf>)>>,
    pub search_queries: Mutex<Vec<String>>,
    pub query_hits: Mutex<BTreeMap<String, Vec<(i64, f32)>>>,
    pub fail_connect: AtomicBool,
    pub collection_missing: AtomicBool,
    pub fail_apply: AtomicBool,
    pub fail_after_first_upsert: AtomicBool,
    pub fail_after_batch: AtomicBool,
    pub skip_upsert: AtomicBool,
    pub skip_delete: AtomicBool,
    pub pause_apply: AtomicBool,
    pub pause_search: AtomicBool,
    pub fail_verify: AtomicBool,
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}
#[async_trait]
impl VectorStore for FakeVectors {
    async fn ensure_ready(
        &self,
        _: &Path,
        allow_create: bool,
        _: &str,
    ) -> Result<bool, QdrantError> {
        if self.fail_connect.load(Ordering::SeqCst) {
            return Err(QdrantError("injected connection failure".into()));
        }
        if self.collection_missing.load(Ordering::SeqCst) {
            if !allow_create {
                return Err(QdrantError(
                    "existing collection is missing; external deletion requires fresh storage"
                        .into(),
                ));
            }
            self.collection_missing.store(false, Ordering::SeqCst);
        }
        Ok(self.points.lock().unwrap().is_empty())
    }
    async fn verify(&self, current: &[StoredChunk], deleted: &[i64]) -> Result<(), QdrantError> {
        if self.fail_verify.load(Ordering::SeqCst) {
            return Err(QdrantError("injected verification failure".into()));
        }
        let points = self.points.lock().unwrap();
        if current.iter().any(|c| {
            points.get(&c.chunk_id).is_none_or(|p| {
                p.chunk.file_path != c.chunk.file_path
                    || p.chunk.title != c.chunk.title
                    || p.chunk.heading_path != c.chunk.heading_path
                    || p.chunk.text != c.chunk.text
            })
        }) || deleted.iter().any(|id| points.contains_key(id))
        {
            return Err(QdrantError(
                "vector points do not match expected identities and metadata".into(),
            ));
        }
        Ok(())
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
        self.uploads.lock().unwrap().push(upsert.to_vec());
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(QdrantError("injected vector write failure".into()));
        }
        let mut points = self.points.lock().unwrap();
        if !self.skip_delete.load(Ordering::SeqCst) {
            for id in deleted {
                points.remove(id);
            }
        }
        if self.skip_upsert.load(Ordering::SeqCst) {
            return Ok(());
        }
        for (index, chunk) in upsert.iter().enumerate() {
            if index == 64 && self.fail_after_batch.swap(false, Ordering::SeqCst) {
                return Err(QdrantError("injected second-batch failure".into()));
            }
            points.insert(chunk.chunk_id, chunk.clone());
            if self.fail_after_first_upsert.swap(false, Ordering::SeqCst) {
                return Err(QdrantError("injected partial vector write failure".into()));
            }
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
        self.search_calls
            .lock()
            .unwrap()
            .push((field, limit, files.to_vec()));
        self.search_queries.lock().unwrap().push(query.into());
        if *self.fail_search_field.lock().unwrap() == Some(field) {
            return Err(QdrantError("injected channel failure".into()));
        }
        if let Some(hits) = self.query_hits.lock().unwrap().get(query).cloned() {
            return Ok(hits);
        }
        let selected = match field {
            vaultd::retrieval::VectorField::Title => &self.title_hits,
            vaultd::retrieval::VectorField::Body => &self.body_hits,
        };
        if let Some(hits) = selected.lock().unwrap().clone() {
            return Ok(hits);
        }
        if field == vaultd::retrieval::VectorField::Title
            && self.pause_search.load(Ordering::SeqCst)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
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
