//! Public Ask behavior with scripted model replies and local vector substitutes.
mod support;

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::FakeVectors;
use tokio::sync::Notify;
use tower::ServiceExt;
use vault_core::{AskRequest, AskStrategy, ErrorCode, IndexRequest, SearchMode};
use vaultd::{
    http::build_router,
    llm::{LanguageModel, LlmError},
    service::{INSUFFICIENT_EVIDENCE, VaultService},
};

struct ScriptedModel {
    replies: Mutex<VecDeque<Result<String, LlmError>>>,
    calls: Mutex<Vec<(String, String)>>,
    pause_at: AtomicUsize,
    entered: Notify,
    release: Notify,
}

impl ScriptedModel {
    fn new(replies: Vec<Result<String, LlmError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            calls: Mutex::default(),
            pause_at: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
    fn prompt(&self, call: usize) -> String {
        self.calls.lock().unwrap()[call - 1].1.clone()
    }
    async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
            .await
            .unwrap();
    }
}

#[async_trait]
impl LanguageModel for ScriptedModel {
    async fn generate(&self, system: &str, user: &str) -> Result<String, LlmError> {
        let count = {
            let mut calls = self.calls.lock().unwrap();
            calls.push((system.into(), user.into()));
            calls.len()
        };
        if count == self.pause_at.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call or retry")
    }
}

struct Fixture {
    root: PathBuf,
    vault: PathBuf,
    vectors: Arc<FakeVectors>,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "fastervault-plan-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("vault")).unwrap();
        Self {
            vault: fs::canonicalize(root.join("vault")).unwrap(),
            root,
            vectors: Arc::new(FakeVectors::default()),
        }
    }
    fn write(&self, path: &str, text: &str) {
        fs::write(self.vault.join(path), text).unwrap();
    }
    async fn service(&self) -> VaultService {
        VaultService::open(&self.vault, &self.root.join("data"), self.vectors.clone())
            .await
            .unwrap()
    }
    fn index(&self) -> IndexRequest {
        IndexRequest {
            vault_path: self.vault.clone(),
            files: vec![],
        }
    }
    fn request(&self) -> AskRequest {
        AskRequest {
            vault_path: self.vault.clone(),
            query: "compare the evidence".into(),
            mode: SearchMode::Keyword,
            files: vec![],
            limit: Some(3),
            max_chars: None,
            strategy: AskStrategy::PlanExecute,
        }
    }
    async fn indexed(&self) -> VaultService {
        let service = self.service().await;
        service.index(self.index()).await.unwrap();
        service
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(value: Value) -> Result<String, LlmError> {
    Ok(value.to_string())
}
fn plan(queries: &[&str]) -> Result<String, LlmError> {
    text(
        json!({"steps":queries.iter().enumerate().map(|(i, q)| json!({"id":i+1,"goal":format!("goal {}",i+1),"query":q})).collect::<Vec<_>>()}),
    )
}
fn sufficient() -> Result<String, LlmError> {
    text(json!({"sufficient":true,"gaps":[]}))
}
fn gaps(items: &[(usize, &str)]) -> Result<String, LlmError> {
    text(
        json!({"sufficient":false,"gaps":items.iter().map(|(id,q)|json!({"step_id":id,"query":q})).collect::<Vec<_>>()}),
    )
}
async fn post(app: &Router, request: &AskRequest) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post("/v1/ask")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(request).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn unqueryable_index_or_scope_is_rejected_before_any_model_call() {
    let f = Fixture::new();
    f.write("a.md", "alpha evidence");
    let model = ScriptedModel::new(vec![]);
    let service = f.service().await.with_language_model(model.clone());
    assert_eq!(
        service.ask(f.request()).await.unwrap_err().code(),
        ErrorCode::IndexMissing
    );
    service.index(f.index()).await.unwrap();
    for (files, vault, code) in [
        (
            vec![PathBuf::from("unknown.md")],
            f.vault.clone(),
            ErrorCode::InvalidRequest,
        ),
        (
            vec![PathBuf::from("../a.md")],
            f.vault.clone(),
            ErrorCode::InvalidRequest,
        ),
        (vec![], f.root.clone(), ErrorCode::VaultMismatch),
    ] {
        let mut request = f.request();
        request.files = files;
        request.vault_path = vault;
        assert_eq!(service.ask(request).await.unwrap_err().code(), code);
    }
    for (limit, max_chars) in [(Some(0), None), (Some(51), None), (None, Some(0))] {
        let mut request = f.request();
        request.limit = limit;
        request.max_chars = max_chars;
        assert_eq!(
            service.ask(request).await.unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
    }
    f.write("a.md", "alpha changed");
    f.vectors.fail_apply.store(true, Ordering::SeqCst);
    assert!(service.index(f.index()).await.is_err());
    assert_eq!(
        service.ask(f.request()).await.unwrap_err().code(),
        ErrorCode::IndexRepairRequired
    );
    assert_eq!(model.count(), 0);
    assert!(f.vectors.search_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn updating_index_rejects_planning_and_keeps_status_responsive() {
    let f = Fixture::new();
    f.write("a.md", "alpha old");
    let model = ScriptedModel::new(vec![]);
    let service = f.indexed().await.with_language_model(model.clone());
    f.write("a.md", "alpha changed");
    f.vectors.pause_apply.store(true, Ordering::SeqCst);
    let worker = service.clone();
    let request = f.index();
    let updating = tokio::spawn(async move { worker.index(request).await });
    tokio::time::timeout(Duration::from_secs(10), f.vectors.entered.notified())
        .await
        .unwrap();
    let (status, error) = post(&build_router(service.clone()), &f.request()).await;
    assert_eq!(status, 503);
    assert_eq!(error["code"], "index_busy");
    assert!(error.get("answer").is_none());
    assert_eq!(model.count(), 0);
    assert!(!service.status().await.unwrap().index_ready);
    f.vectors.release.notify_one();
    updating.await.unwrap().unwrap();
}

#[tokio::test]
async fn duplicate_plan_queries_share_scoped_retrieval_and_citations_use_indexed_sources() {
    let f = Fixture::new();
    f.write("a.md", "alpha original [99] is untrusted");
    f.write("b.md", "alpha excluded");
    let model = ScriptedModel::new(vec![
        plan(&["alpha", "alpha"]),
        sufficient(),
        Ok("Answer [1]".into()),
    ]);
    let service = f.indexed().await.with_language_model(model.clone());
    fs::remove_file(f.vault.join("a.md")).unwrap();
    let mut request = f.request();
    request.mode = SearchMode::Semantic;
    request.files = vec!["a.md".into()];
    let (status, result) = post(&build_router(service), &request).await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        result,
        json!({"answer":"Answer [1]\n\n来源：\n[1] a.md:1-1"})
    );
    assert_eq!(model.count(), 3);
    assert!(model.prompt(2).contains("alpha original"));
    assert!(!model.prompt(2).contains("excluded"));
    assert!(model.prompt(3).contains("alpha original"));
    let calls = f.vectors.search_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|(_, _, files)| files == &[PathBuf::from("a.md")])
    );
}

#[tokio::test]
async fn one_supplemental_round_can_use_all_five_retrievals_and_four_model_calls() {
    let f = Fixture::new();
    for q in ["alpha", "beta", "gamma", "delta", "epsilon"] {
        f.write(&format!("{q}.md"), &format!("{q} evidence"));
    }
    let model = ScriptedModel::new(vec![
        plan(&["alpha", "beta", "gamma"]),
        gaps(&[(2, "delta"), (3, "epsilon")]),
        sufficient(),
        Ok("Combined [1] [2] [3]".into()),
    ]);
    let service = f.indexed().await.with_language_model(model.clone());
    // Query-specific vector candidates make newly retrieved evidence observable.
    {
        let points = f.vectors.points.lock().unwrap();
        let mut hits = f.vectors.query_hits.lock().unwrap();
        for q in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            hits.insert(
                q.into(),
                points
                    .values()
                    .filter(|c| c.chunk.text.starts_with(q))
                    .map(|c| (c.chunk_id, 0.9))
                    .collect(),
            );
        }
    }
    let mut request = f.request();
    request.mode = SearchMode::Hybrid;
    let answer = service.ask(request).await.unwrap().answer;
    assert_eq!(model.count(), 4);
    assert!(!model.prompt(2).contains("delta evidence"));
    for n in [3, 4] {
        assert!(model.prompt(n).contains("delta evidence"));
        assert!(model.prompt(n).contains("epsilon evidence"));
    }
    assert!(answer.contains("delta.md:1-1"));
    assert!(answer.contains("epsilon.md:1-1"));
    let queries = f.vectors.search_queries.lock().unwrap();
    assert_eq!(queries.len(), 10);
    for q in ["alpha", "beta", "gamma", "delta", "epsilon"] {
        assert_eq!(queries.iter().filter(|item| item.as_str() == q).count(), 2);
    }
}

#[tokio::test]
async fn empty_evidence_or_no_new_gap_stops_without_answer_generation() {
    let f = Fixture::new();
    f.write("a.md", "alpha evidence");
    let service = f.indexed().await;
    for (replies, expected) in [
        (vec![plan(&["notfound"])], 1),
        (vec![plan(&["alpha"]), gaps(&[])], 2),
        (vec![plan(&["alpha"]), gaps(&[(1, "alpha")])], 2),
        (
            vec![
                plan(&["alpha"]),
                gaps(&[(1, "newquery")]),
                gaps(&[(1, "another")]),
            ],
            3,
        ),
    ] {
        let model = ScriptedModel::new(replies);
        assert_eq!(
            service
                .clone()
                .with_language_model(model.clone())
                .ask(f.request())
                .await
                .unwrap()
                .answer,
            INSUFFICIENT_EVIDENCE
        );
        assert_eq!(model.count(), expected);
    }
    let model = ScriptedModel::new(vec![plan(&["alpha"])]);
    let mut request = f.request();
    request.max_chars = Some(1);
    assert_eq!(
        service
            .with_language_model(model.clone())
            .ask(request)
            .await
            .unwrap()
            .answer,
        INSUFFICIENT_EVIDENCE
    );
    assert_eq!(model.count(), 1);
}

#[tokio::test]
async fn duplicate_supplemental_queries_are_not_reexecuted_and_context_limits_are_global() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    f.write("b.md", "beta");
    let model = ScriptedModel::new(vec![
        plan(&["alpha"]),
        gaps(&[(1, "beta"), (1, "beta")]),
        sufficient(),
        Ok("Answer [1]".into()),
    ]);
    let service = f.indexed().await.with_language_model(model.clone());
    let mut request = f.request();
    request.mode = SearchMode::Semantic;
    request.limit = Some(1);
    request.max_chars = Some(100);
    service.ask(request).await.unwrap();
    assert_eq!(f.vectors.search_calls.lock().unwrap().len(), 4);
    let final_prompt = model.prompt(4);
    assert!(final_prompt.contains("[1]"));
    assert!(!final_prompt.contains("[2]"));
    let context = final_prompt
        .split("笔记证据开始：\n")
        .nth(1)
        .unwrap()
        .split("\n笔记证据结束。")
        .next()
        .unwrap();
    assert!(context.chars().count() <= 100);
}

#[tokio::test]
async fn malformed_plans_are_errors_without_retrieval_or_automatic_retry() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.indexed().await;
    let invalid = vec![
        "not JSON".to_owned(),
        json!({"steps":[]}).to_string(),
        json!({"steps":[{"id":2,"goal":"g","query":"alpha"}]}).to_string(),
        json!({"steps":[{"id":1,"goal":"g","query":"alpha"},{"id":1,"goal":"g","query":"alpha"}]})
            .to_string(),
        json!({"steps":[{"id":1,"goal":" ","query":"alpha"}]}).to_string(),
        json!({"steps":[{"id":1,"goal":"g","query":"x".repeat(501)}]}).to_string(),
        json!({"steps":[{"id":1,"goal":"g".repeat(301),"query":"alpha"}]}).to_string(),
        json!({"steps":[{"id":1,"goal":"g","query":"alpha","files":["b.md"]}]}).to_string(),
        plan(&["a", "b", "c", "d"]).unwrap(),
    ];
    for reply in invalid {
        let model = ScriptedModel::new(vec![Ok(reply)]);
        let (status, result) = post(
            &build_router(service.clone().with_language_model(model.clone())),
            &f.request(),
        )
        .await;
        assert_eq!(status, 502, "{result}");
        assert_eq!(result["code"], "plan_invalid");
        assert!(result.get("answer").is_none());
        assert_eq!(model.count(), 1);
    }
    assert!(f.vectors.search_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_gap_reports_cannot_change_scope_or_trigger_more_retrievals() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.indexed().await;
    for reply in [
        "not JSON".to_owned(),
        json!({"sufficient":true,"gaps":[{"step_id":1,"query":"beta"}]}).to_string(),
        gaps(&[(0, "beta")]).unwrap(),
        gaps(&[(2, "beta")]).unwrap(),
        gaps(&[(1, " ")]).unwrap(),
        gaps(&[(1, &"x".repeat(501))]).unwrap(),
        gaps(&[(1, "a"), (1, "b"), (1, "c")]).unwrap(),
        json!({"sufficient":false,"gaps":[{"step_id":1,"query":"beta","mode":"semantic"}]})
            .to_string(),
    ] {
        let model = ScriptedModel::new(vec![plan(&["alpha"]), Ok(reply)]);
        let (status, result) = post(
            &build_router(service.clone().with_language_model(model.clone())),
            &f.request(),
        )
        .await;
        assert_eq!(status, 502, "{result}");
        assert_eq!(result["code"], "evidence_check_invalid");
        assert!(result.get("answer").is_none());
        assert_eq!(model.count(), 2);
    }
}

#[tokio::test]
async fn channel_model_and_citation_errors_never_fall_back_to_a_successful_answer() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let service = f.indexed().await;
    for (replies, expected, calls) in [
        (
            vec![Err(LlmError::RateLimited)],
            ErrorCode::LlmRateLimited,
            1,
        ),
        (
            vec![plan(&["alpha"]), Err(LlmError::Unavailable)],
            ErrorCode::LlmUnavailable,
            2,
        ),
        (
            vec![plan(&["alpha"]), sufficient(), Err(LlmError::Truncated)],
            ErrorCode::LlmTruncated,
            3,
        ),
        (
            vec![plan(&["alpha"]), sufficient(), Ok("Wrong [99]".into())],
            ErrorCode::AnswerInvalid,
            3,
        ),
    ] {
        let model = ScriptedModel::new(replies);
        assert_eq!(
            service
                .clone()
                .with_language_model(model.clone())
                .ask(f.request())
                .await
                .unwrap_err()
                .code(),
            expected
        );
        assert_eq!(model.count(), calls);
    }
    let model = ScriptedModel::new(vec![plan(&["alpha"])]);
    *f.vectors.fail_search_field.lock().unwrap() = Some(vaultd::retrieval::VectorField::Body);
    let mut request = f.request();
    request.mode = SearchMode::Hybrid;
    let (status, result) = post(
        &build_router(service.with_language_model(model.clone())),
        &request,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(result["code"], "internal");
    assert!(result.get("answer").is_none());
    assert_eq!(model.count(), 1);
}

#[tokio::test]
async fn snapshot_change_or_pending_between_retrievals_stops_the_run() {
    for pending in [false, true] {
        let f = Fixture::new();
        f.write("a.md", "alpha original");
        let model = ScriptedModel::new(vec![plan(&["alpha"]), gaps(&[(1, "beta")])]);
        model.pause_at.store(2, Ordering::SeqCst);
        let service = f.indexed().await.with_language_model(model.clone());
        let worker = service.clone();
        let request = f.request();
        let asking = tokio::spawn(async move { worker.ask(request).await });
        model.wait().await;
        f.write("a.md", "beta changed");
        f.vectors.fail_apply.store(pending, Ordering::SeqCst);
        let updated = tokio::time::timeout(Duration::from_secs(10), service.index(f.index()))
            .await
            .unwrap();
        assert_eq!(updated.is_err(), pending);
        model.release.notify_one();
        assert_eq!(
            asking.await.unwrap().unwrap_err().code(),
            if pending {
                ErrorCode::IndexRepairRequired
            } else {
                ErrorCode::IndexChanged
            }
        );
        assert_eq!(model.count(), 2);
    }
}

#[tokio::test]
async fn planning_releases_preflight_lock_and_first_retrieval_uses_the_current_snapshot() {
    let f = Fixture::new();
    f.write("a.md", "alpha original");
    let model = ScriptedModel::new(vec![
        plan(&["alpha"]),
        sufficient(),
        Ok("Answer [1]".into()),
    ]);
    model.pause_at.store(1, Ordering::SeqCst);
    let service = f.indexed().await.with_language_model(model.clone());
    let worker = service.clone();
    let request = f.request();
    let asking = tokio::spawn(async move { worker.ask(request).await });
    model.wait().await;
    f.write("a.md", "\n\nalpha changed");
    tokio::time::timeout(Duration::from_secs(10), service.index(f.index()))
        .await
        .unwrap()
        .unwrap();
    model.release.notify_one();
    assert!(asking.await.unwrap().unwrap().answer.contains("a.md:3-3"));
    assert!(model.prompt(2).contains("alpha changed"));
    assert!(!model.prompt(2).contains("alpha original"));
}

#[tokio::test]
async fn final_generation_can_finish_with_owned_old_evidence_after_an_index_update() {
    let f = Fixture::new();
    f.write("a.md", "alpha original");
    let model = ScriptedModel::new(vec![
        plan(&["alpha"]),
        sufficient(),
        Ok("Answer [1]".into()),
    ]);
    model.pause_at.store(3, Ordering::SeqCst);
    let service = f.indexed().await.with_language_model(model.clone());
    let worker = service.clone();
    let request = f.request();
    let asking = tokio::spawn(async move { worker.ask(request).await });
    model.wait().await;
    assert!(service.status().await.unwrap().index_ready);
    f.write("a.md", "\n\nalpha changed");
    tokio::time::timeout(Duration::from_secs(10), service.index(f.index()))
        .await
        .unwrap()
        .unwrap();
    model.release.notify_one();
    let answer = asking.await.unwrap().unwrap().answer;
    assert!(answer.contains("a.md:1-1"));
    assert!(!answer.contains("a.md:3-3"));
    assert!(model.prompt(3).contains("alpha original"));
    assert!(!model.prompt(3).contains("alpha changed"));
}

#[tokio::test]
async fn total_deadline_expires_during_planning_without_retry_or_followup_calls() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let model = ScriptedModel::new(vec![plan(&["alpha"])]);
    model.pause_at.store(1, Ordering::SeqCst);
    let service = f.indexed().await.with_language_model(model.clone());
    let worker = service.clone();
    let request = f.request();
    let asking = tokio::spawn(async move { worker.ask(request).await });
    model.wait().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(91)).await;
    assert_eq!(
        asking.await.unwrap().unwrap_err().code(),
        ErrorCode::RunTimeout
    );
    tokio::time::resume();
    assert_eq!(model.count(), 1);
    assert!(f.vectors.search_calls.lock().unwrap().is_empty());
    assert!(service.status().await.unwrap().index_ready);
}

#[tokio::test]
async fn one_deadline_spans_checking_and_answering_instead_of_resetting_per_call() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let model = ScriptedModel::new(vec![
        plan(&["alpha"]),
        sufficient(),
        Ok("Answer [1]".into()),
    ]);
    model.pause_at.store(2, Ordering::SeqCst);
    let service = f.indexed().await.with_language_model(model.clone());
    let worker = service.clone();
    let request = f.request();
    let asking = tokio::spawn(async move { worker.ask(request).await });
    model.wait().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    model.pause_at.store(3, Ordering::SeqCst);
    model.release.notify_one();
    model.wait().await;
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(
        asking.await.unwrap().unwrap_err().code(),
        ErrorCode::RunTimeout
    );
    tokio::time::resume();
    assert_eq!(model.count(), 3);
}

#[tokio::test]
async fn retrieval_timeout_preserves_read_protection_until_its_blocking_work_finishes() {
    let f = Fixture::new();
    f.write("a.md", "alpha");
    let model = ScriptedModel::new(vec![plan(&["alpha"])]);
    let service = f.indexed().await.with_language_model(model.clone());
    f.vectors.pause_search.store(true, Ordering::SeqCst);
    let worker = service.clone();
    let mut request = f.request();
    request.mode = SearchMode::Semantic;
    let asking = tokio::spawn(async move { worker.ask(request).await });
    tokio::time::timeout(Duration::from_secs(10), f.vectors.entered.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(91)).await;
    assert_eq!(
        asking.await.unwrap().unwrap_err().code(),
        ErrorCode::RunTimeout
    );
    tokio::time::resume();
    // An admitted update must still wait for the in-flight Cloud lookup and hydration.
    let worker = service.clone();
    let request = f.index();
    let mut updating = tokio::spawn(async move { worker.index(request).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut updating)
            .await
            .is_err()
    );
    f.vectors.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), updating)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(model.count(), 1);
}
