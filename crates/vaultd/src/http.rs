use axum::{Json, Router, extract::State, routing::get};
use serde::Serialize;
use vault_core::ServiceStatus;

/// Shared service state used by the HTTP handlers.
#[derive(Debug, Clone)]
struct AppState {
    status: ServiceStatus,
}

/// Response body returned by GET /health.
#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
}

/// Builds the HTTP router.
pub(crate) fn build_router(status: ServiceStatus) -> Router {
    let state = AppState { status };

    Router::new()
        .route("/health", get(health))
        .route("/v1/status", get(service_status))
        .with_state(state)
}

/// Checks whether the HTTP service can respond.
async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

/// Returns the status snapshot created when the daemon starts.
async fn service_status(State(state): State<AppState>) -> Json<ServiceStatus> {
    Json(state.status)
}

#[cfg(test)]
mod tests {
    use super::build_router;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header::CONTENT_TYPE},
    };
    use serde_json::Value;
    use tower::ServiceExt;
    use vault_core::ServiceStatus;

    fn test_status() -> ServiceStatus {
        ServiceStatus {
            service: "vaultd".to_owned(),
            version: "0.1.0".to_owned(),
            vault_path: "./fixtures/vault".to_owned(),
            index_ready: false,
        }
    }

    #[tokio::test]
    async fn health_returns_ok_json() {
        let response = build_router(test_status())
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
        let response = build_router(test_status())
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
                "vault_path": "./fixtures/vault",
                "index_ready": false
            })
        );
    }
}
