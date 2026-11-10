use crate::service::{ServiceError, VaultService};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Serialize;
use vault_core::{
    AskRequest, AskResponse, ContextRequest, ContextResponse, ErrorCode, ErrorResponse,
    IndexRequest, IndexResponse, SearchHit, SearchRequest, ServiceStatus,
};

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
}

pub fn build_router(service: VaultService) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/status", get(service_status))
        .route("/v1/index", post(index))
        .route("/v1/search", post(search))
        .route("/v1/context", post(context))
        .route("/v1/ask", post(ask))
        .with_state(service)
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

async fn service_status(
    State(service): State<VaultService>,
) -> Result<Json<ServiceStatus>, HttpError> {
    Ok(Json(service.status().await?))
}

async fn index(
    State(service): State<VaultService>,
    request: Result<Json<IndexRequest>, JsonRejection>,
) -> Result<Json<IndexResponse>, HttpError> {
    let Json(request) = request.map_err(|error| HttpError::bad_request(error.body_text()))?;
    Ok(Json(service.index(request).await?))
}

async fn search(
    State(service): State<VaultService>,
    request: Result<Json<SearchRequest>, JsonRejection>,
) -> Result<Json<Vec<SearchHit>>, HttpError> {
    let Json(request) = request.map_err(|error| HttpError::bad_request(error.body_text()))?;
    Ok(Json(service.search(request).await?))
}

async fn context(
    State(service): State<VaultService>,
    request: Result<Json<ContextRequest>, JsonRejection>,
) -> Result<Json<ContextResponse>, HttpError> {
    let Json(request) = request.map_err(|error| HttpError::bad_request(error.body_text()))?;
    Ok(Json(service.context(request).await?))
}

async fn ask(
    State(service): State<VaultService>,
    request: Result<Json<AskRequest>, JsonRejection>,
) -> Result<Json<AskResponse>, HttpError> {
    let Json(request) =
        request.map_err(|_| HttpError::bad_request("invalid Ask request JSON or fields".into()))?;
    Ok(Json(service.ask(request).await?))
}

struct HttpError(ErrorResponse);

impl HttpError {
    fn bad_request(message: String) -> Self {
        Self(ErrorResponse {
            code: ErrorCode::InvalidRequest,
            message,
        })
    }
}

impl From<ServiceError> for HttpError {
    fn from(error: ServiceError) -> Self {
        if error.code() == ErrorCode::Internal {
            tracing::error!(error = %error, "Vault operation failed");
        }
        Self(ErrorResponse {
            code: error.code(),
            message: error.to_string(),
        })
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let status = match self.0.code {
            ErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorCode::VaultMismatch
            | ErrorCode::IndexStale
            | ErrorCode::IndexMissing
            | ErrorCode::IndexChanged
            | ErrorCode::IndexRepairRequired => StatusCode::CONFLICT,
            ErrorCode::IndexBusy => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::LlmNotConfigured | ErrorCode::LlmUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            ErrorCode::LlmRateLimited => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::LlmTimeout | ErrorCode::RunTimeout => StatusCode::GATEWAY_TIMEOUT,
            ErrorCode::LlmAuthentication
            | ErrorCode::LlmBalance
            | ErrorCode::LlmRejected
            | ErrorCode::LlmInvalidResponse
            | ErrorCode::LlmTruncated
            | ErrorCode::AnswerInvalid
            | ErrorCode::PlanInvalid
            | ErrorCode::EvidenceCheckInvalid => StatusCode::BAD_GATEWAY,
            ErrorCode::Internal | ErrorCode::RunBudgetExceeded => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(self.0)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::build_router;
    use crate::test_support::FakeVectors;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header::CONTENT_TYPE},
    };
    use serde_json::Value;
    use std::sync::Arc;
    use tower::ServiceExt;

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "fastervault-http-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(root.join("vault")).unwrap();
            Self(root)
        }
        async fn service(&self) -> vaultd::service::VaultService {
            vaultd::service::VaultService::open(
                &self.0.join("vault"),
                &self.0.join("data"),
                Arc::new(FakeVectors::default()),
            )
            .await
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn health_returns_ok_json() {
        let fixture = Fixture::new();
        let response = build_router(fixture.service().await)
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json, serde_json::json!({ "status": "ok" }));
    }

    #[tokio::test]
    async fn status_returns_service_status_json() {
        let fixture = Fixture::new();
        let response = build_router(fixture.service().await)
            .oneshot(Request::get("/v1/status").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "application/json"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "service": "vaultd",
                "version": "0.1.0",
                "vault_path": std::fs::canonicalize(fixture.0.join("vault")).unwrap().display().to_string(),
                "index_ready": false,
                "index_state": "unindexed"
            })
        );
    }
    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn context_defaults_scope_limits_and_deleted_sources_use_the_saved_snapshot() {
        use crate::{ChunkingConfig, retrieval::RankingConfig, service::VaultService};
        let f = Fixture::new();
        for name in ["a", "b", "c"] {
            std::fs::write(
                f.0.join(format!("vault/{name}.md")),
                format!("alpha evidence {name}"),
            )
            .unwrap();
        }
        let vectors = Arc::new(FakeVectors::default());
        let service = VaultService::open_with_options(
            &f.0.join("vault"),
            &f.0.join("data"),
            vectors.clone(),
            ChunkingConfig::default(),
            RankingConfig {
                default_limit: 2,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let vault = service.status().await.unwrap().vault_path;
        let app = build_router(service);
        assert_eq!(
            call(
                &app,
                "POST",
                "/v1/index",
                serde_json::json!({"vault_path":vault})
            )
            .await
            .0,
            StatusCode::OK
        );
        let (status, response) = call(
            &app,
            "POST",
            "/v1/context",
            serde_json::json!({"vault_path":vault,"query":"alpha","files":["a.md","b.md","c.md"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response.as_object().unwrap().len(), 1);
        assert_eq!(
            response["context"]
                .as_str()
                .unwrap()
                .matches(".md:")
                .count(),
            2
        );
        {
            let calls = vectors.search_calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert!(
                calls
                    .iter()
                    .all(|(_, limit, files)| *limit == 80 && files.len() == 3)
            );
        }
        std::fs::write(f.0.join("vault/a.md"), "beta changed on disk").unwrap();
        std::fs::remove_file(f.0.join("vault/b.md")).unwrap();
        for (name, mode) in [("a", "keyword"), ("b", "semantic"), ("b", "hybrid")] {
            let (status, response) = call(&app, "POST", "/v1/context",
                serde_json::json!({"vault_path":vault,"query":"alpha","mode":mode,"files":[format!("{name}.md")],"limit":1})).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(
                response["context"],
                format!("[1] {name}.md:1-1\n\nalpha evidence {name}")
            );
        }
        for body in [
            serde_json::json!({"vault_path":vault,"query":"alpha","max_chars":1}),
            serde_json::json!({"vault_path":vault,"query":"zzzznomatch","mode":"keyword"}),
        ] {
            let (status, response) = call(&app, "POST", "/v1/context", body).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(response, serde_json::json!({"context":""}));
        }
        for body in [
            serde_json::json!({"vault_path":vault,"query":""}),
            serde_json::json!({"vault_path":vault,"query":"alpha","limit":0}),
            serde_json::json!({"vault_path":vault,"query":"alpha","limit":51}),
            serde_json::json!({"vault_path":vault,"query":"alpha","max_chars":0}),
            serde_json::json!({"vault_path":vault,"query":"alpha","max_chars":-1}),
            serde_json::json!({"vault_path":vault,"query":"alpha","mode":"unknown"}),
            serde_json::json!({"vault_path":vault,"query":"alpha","files":["../outside.md"]}),
        ] {
            let (status, response) = call(&app, "POST", "/v1/context", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
            assert_eq!(response["code"], "invalid_request");
            assert!(response.get("context").is_none());
        }
    }

    #[tokio::test]
    async fn context_searches_once_and_uses_later_candidates_without_hiding_channel_failures() {
        let f = Fixture::new();
        for i in 0..5 {
            std::fs::write(
                f.0.join(format!("vault/long{i}.md")),
                format!("alpha {}", "x ".repeat(150)),
            )
            .unwrap();
        }
        std::fs::write(f.0.join("vault/small.md"), "alpha ok").unwrap();
        let vectors = Arc::new(FakeVectors::default());
        let service = crate::service::VaultService::open(
            &f.0.join("vault"),
            &f.0.join("data"),
            vectors.clone(),
        )
        .await
        .unwrap();
        let vault = service.status().await.unwrap().vault_path;
        let app = build_router(service);
        call(
            &app,
            "POST",
            "/v1/index",
            serde_json::json!({"vault_path":vault}),
        )
        .await;
        for (limit, expected_pool) in [(1, 80), (50, 200)] {
            vectors.search_calls.lock().unwrap().clear();
            let (status, response) = call(&app, "POST", "/v1/context",
                serde_json::json!({"vault_path":vault,"query":"alpha","mode":"semantic","limit":limit,"max_chars":80})).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(response["context"], "[1] small.md:1-1\n\nalpha ok");
            let calls = vectors.search_calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert!(calls.iter().all(|(_, n, _)| *n == expected_pool));
        }
        for field in [
            crate::retrieval::VectorField::Title,
            crate::retrieval::VectorField::Body,
        ] {
            *vectors.fail_search_field.lock().unwrap() = Some(field);
            for mode in ["semantic", "hybrid"] {
                let (status, response) = call(
                    &app,
                    "POST",
                    "/v1/context",
                    serde_json::json!({"vault_path":vault,"query":"alpha","mode":mode}),
                )
                .await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(response["code"], "internal");
                assert!(response.get("context").is_none());
            }
        }
    }

    #[tokio::test]
    async fn configured_chunking_and_limits_apply_and_ranking_changes_reuse_the_index() {
        use crate::{ChunkingConfig, retrieval::RankingConfig, service::VaultService};
        let f = Fixture::new();
        let vault = std::fs::canonicalize(f.0.join("vault")).unwrap();
        let data = f.0.join("data");
        std::fs::write(
            vault.join("note.md"),
            "alpha beta gamma delta\n\n".repeat(60),
        )
        .unwrap();
        assert_eq!(crate::inspect_vault(&vault, &[]).unwrap().len(), 1);
        let chunking: ChunkingConfig = toml::from_str(
            "target_tokens = 32\nmax_tokens = 48\noverlap_tokens = 0\ntitle_tokens = 16",
        )
        .unwrap();
        let ranking: RankingConfig =
            toml::from_str("default_limit = 2\ncandidate_count = 4").unwrap();
        let vectors = Arc::new(FakeVectors::default());
        let service = VaultService::open_with_options(
            &vault,
            &data,
            vectors.clone(),
            chunking.clone(),
            ranking,
        )
        .await
        .unwrap();
        let indexed = service
            .index(vault_core::IndexRequest {
                vault_path: vault.clone(),
                files: vec![],
            })
            .await
            .unwrap();
        assert!(indexed.rebuild.indexed_chunks > 6);
        let app = build_router(service);
        for mode in ["keyword", "semantic", "hybrid"] {
            for (limit, expected) in [(None, 2), (Some(1), 1), (Some(6), 6)] {
                let mut body = serde_json::json!({"vault_path":vault,"query":"alpha","mode":mode});
                if let Some(limit) = limit {
                    body["limit"] = limit.into();
                }
                vectors.search_calls.lock().unwrap().clear();
                let (status, hits) = call(&app, "POST", "/v1/search", body).await;
                assert_eq!(status, StatusCode::OK, "{hits}");
                assert_eq!(hits.as_array().unwrap().len(), expected);
                let calls = vectors.search_calls.lock().unwrap();
                assert_eq!(calls.len(), if mode == "keyword" { 0 } else { 2 });
                assert!(calls.iter().all(|(_, n, _)| *n == expected.max(4)));
            }
        }
        drop(app);
        let current = data.join("tantivy/CURRENT");
        let generation = std::fs::read_to_string(&current).unwrap();
        let uploads = vectors.calls.lock().unwrap().len();
        let service = VaultService::open_with_options(
            &vault,
            &data,
            vectors.clone(),
            chunking,
            toml::from_str(
                "default_limit = 3\ncandidate_count = 6\ntitle_weight = 0.0\nrrf_k = 30",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert!(service.status().await.unwrap().index_ready);
        let app = build_router(service);
        let (_, hits) = call(
            &app,
            "POST",
            "/v1/search",
            serde_json::json!({"vault_path":vault,"query":"alpha","mode":"hybrid"}),
        )
        .await;
        assert_eq!(hits.as_array().unwrap().len(), 3);
        assert_eq!(std::fs::read_to_string(&current).unwrap(), generation);
        assert_eq!(vectors.calls.lock().unwrap().len(), uploads);
        drop(app);
        let error = VaultService::open(&vault, &data, vectors)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("index profile mismatch"));
        assert_eq!(std::fs::read_to_string(current).unwrap(), generation);
    }

    #[tokio::test]
    async fn index_search_and_dynamic_status_share_typed_http_contracts() {
        let f = Fixture::new();
        std::fs::write(f.0.join("vault/a.md"), "# Rust\n\n任务取消 alpha\n").unwrap();
        std::fs::write(f.0.join("vault/b.md"), "beta").unwrap();
        let service = f.service().await;
        let vault = service.status().await.unwrap().vault_path;
        let app = build_router(service);
        let (status, error) = call(
            &app,
            "POST",
            "/v1/search",
            serde_json::json!({"vault_path":vault,"query":"alpha"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "index_missing");
        let (status, error) = call(
            &app,
            "POST",
            "/v1/context",
            serde_json::json!({"vault_path":vault,"query":"alpha"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "index_missing");
        let (status, response) = call(
            &app,
            "POST",
            "/v1/index",
            serde_json::json!({"vault_path":vault}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["import"]["added"], 2);
        assert_eq!(response["rebuild"]["indexed_chunks"], 2);
        let (_, status) = call(&app, "GET", "/v1/status", Value::Null).await;
        assert_eq!(status["index_ready"], true);
        let (status, hits) = call(
            &app,
            "POST",
            "/v1/search",
            serde_json::json!({"vault_path":vault,"query":"任务取消","files":["a.md","a.md"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["stored"]["chunk"]["file_path"], "a.md");
        assert_eq!(hits[0]["stored"]["chunk"]["start_line"], 3);
        let (status, hits) = call(
            &app,
            "POST",
            "/v1/search",
            serde_json::json!({"vault_path":vault,"query":"alpha","files":["b.md"]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits, serde_json::json!([]));
        std::fs::write(f.0.join("vault/a.md"), "gamma").unwrap();
        vaultd::storage::SqliteStore::open(&f.0.join("data/metadata.sqlite"))
            .unwrap()
            .import(std::path::Path::new(&vault), &[])
            .unwrap_err();
        let db = rusqlite::Connection::open(f.0.join("data/metadata.sqlite")).unwrap();
        db.execute("UPDATE files SET revision = revision + 1", [])
            .unwrap();
        let (status, error) = call(
            &app,
            "POST",
            "/v1/search",
            serde_json::json!({"vault_path":vault,"query":"alpha"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "index_stale");
        let (status, error) = call(
            &app,
            "POST",
            "/v1/context",
            serde_json::json!({"vault_path":vault,"query":"alpha"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["code"], "index_stale");
        let (_, status) = call(&app, "GET", "/v1/status", Value::Null).await;
        assert_eq!(status["index_ready"], false);
    }

    #[tokio::test]
    async fn pending_search_has_a_distinct_error_and_health_status_stay_available() {
        let f = Fixture::new();
        std::fs::write(f.0.join("vault/a.md"), "alpha").unwrap();
        let vectors = Arc::new(FakeVectors::default());
        let service = crate::service::VaultService::open(
            &f.0.join("vault"),
            &f.0.join("data"),
            vectors.clone(),
        )
        .await
        .unwrap();
        let vault = service.status().await.unwrap().vault_path;
        let app = build_router(service);
        vectors
            .fail_apply
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            call(
                &app,
                "POST",
                "/v1/index",
                serde_json::json!({"vault_path":vault})
            )
            .await
            .0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        for (route, mode) in [
            ("/v1/search", "keyword"),
            ("/v1/search", "semantic"),
            ("/v1/context", "keyword"),
            ("/v1/context", "semantic"),
            ("/v1/context", "hybrid"),
        ] {
            let (status, error) = call(
                &app,
                "POST",
                route,
                serde_json::json!({"vault_path":vault,"query":"alpha","mode":mode}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(error["code"], "index_repair_required");
        }
        let (_, status) = call(&app, "GET", "/v1/status", Value::Null).await;
        assert_eq!(status["index_state"], "needs_repair");
        assert_eq!(status["index_ready"], false);
        assert_eq!(
            call(&app, "GET", "/health", Value::Null).await.0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn invalid_http_inputs_are_rejected_before_storage_work() {
        let f = Fixture::new();
        let service = f.service().await;
        let vault = service.status().await.unwrap().vault_path;
        let app = build_router(service);
        for (path, body, status, code) in [
            (
                "/v1/index",
                serde_json::json!({"vault_path":"/some/other/vault"}),
                StatusCode::CONFLICT,
                "vault_mismatch",
            ),
            (
                "/v1/index",
                serde_json::json!({"vault_path":vault,"files":["../outside.md"]}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "/v1/search",
                serde_json::json!({"vault_path":vault,"query":""}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "/v1/search",
                serde_json::json!({"vault_path":vault,"query":"x","limit":51}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "/v1/search",
                serde_json::json!({"vault_path":vault,"query":"x","limit":0}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "/v1/search",
                serde_json::json!({"vault_path":vault}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                "/v1/search",
                serde_json::json!({"vault_path":vault,"query":"x","tag":"rust"}),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
        ] {
            let (actual, error) = call(&app, "POST", path, body).await;
            assert_eq!(actual, status);
            assert_eq!(error["code"], code);
            assert!(error["message"].is_string());
        }
        assert!(!f.0.join("data/tantivy").exists());
        assert_eq!(
            call(&app, "GET", "/health", Value::Null).await.0,
            StatusCode::OK
        );
    }
}
