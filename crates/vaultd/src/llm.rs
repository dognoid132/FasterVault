//! Provider protocol only. Retrieval, prompts and citations belong to the service.
use async_trait::async_trait;
use reqwest::{Client, StatusCode, header::HeaderValue, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{error::Error, fmt, time::Duration};
use url::Url;
use vault_core::ErrorCode;

#[async_trait]
pub trait LanguageModel: Send + Sync {
    async fn generate(&self, system: &str, user: &str) -> Result<String, LlmError>;
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub timeout_secs: u64,
    pub max_output_tokens: u32,
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &"[REDACTED]")
            .field("timeout_secs", &self.timeout_secs)
            .field("max_output_tokens", &self.max_output_tokens)
            .finish_non_exhaustive()
    }
}

/// Fixed messages only: never retain provider bodies, URLs, keys or reqwest errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmError {
    Config(&'static str),
    NotConfigured,
    Authentication,
    Balance,
    RateLimited,
    Timeout,
    Unavailable,
    Rejected,
    InvalidResponse,
    Truncated,
    InvalidAnswer,
}

impl LlmError {
    pub fn code(self) -> ErrorCode {
        match self {
            Self::NotConfigured => ErrorCode::LlmNotConfigured,
            Self::Authentication => ErrorCode::LlmAuthentication,
            Self::Balance => ErrorCode::LlmBalance,
            Self::RateLimited => ErrorCode::LlmRateLimited,
            Self::Timeout => ErrorCode::LlmTimeout,
            Self::Unavailable => ErrorCode::LlmUnavailable,
            Self::Rejected => ErrorCode::LlmRejected,
            Self::InvalidResponse => ErrorCode::LlmInvalidResponse,
            Self::Truncated => ErrorCode::LlmTruncated,
            Self::InvalidAnswer => ErrorCode::AnswerInvalid,
            Self::Config(_) => ErrorCode::Internal,
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Config(message) => message,
            Self::NotConfigured => {
                "Ask requires an [llm] configuration; search/context remain available"
            }
            Self::Authentication => {
                "LLM authentication failed; check api_key in the local configuration"
            }
            Self::Balance => "LLM account has insufficient balance",
            Self::RateLimited => "LLM rate limit reached; retry later",
            Self::Timeout => {
                "LLM request timed out; the provider may still process and charge for it"
            }
            Self::Unavailable => "LLM service is unavailable; check connectivity or retry later",
            Self::Rejected => {
                "LLM rejected the request; check model, input length and output limit"
            }
            Self::InvalidResponse => "LLM returned an invalid or incomplete response",
            Self::Truncated => {
                "LLM output reached its token limit; no complete answer was returned"
            }
            Self::InvalidAnswer => {
                "LLM answer is empty, missing citations or contains invalid citations"
            }
        })
    }
}
impl Error for LlmError {}

impl LlmConfig {
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.provider != "deepseek" {
            return Err(LlmError::Config("llm.provider must be deepseek"));
        }
        self.endpoint()?;
        if self.model.trim().is_empty() {
            return Err(LlmError::Config("llm.model must not be empty"));
        }
        if self.api_key.trim().is_empty()
            || HeaderValue::from_str(&format!("Bearer {}", self.api_key)).is_err()
        {
            return Err(LlmError::Config(
                "llm.api_key must be a nonempty valid API key",
            ));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 86_400 {
            return Err(LlmError::Config("llm.timeout_secs must be 1–86400"));
        }
        if !(1..=393_216).contains(&self.max_output_tokens) {
            return Err(LlmError::Config("llm.max_output_tokens must be 1–393216"));
        }
        Ok(())
    }

    fn endpoint(&self) -> Result<Url, LlmError> {
        let invalid = || {
            LlmError::Config("llm.base_url must be HTTPS without credentials, query or fragment")
        };
        let mut url = Url::parse(&self.base_url).map_err(|_| invalid())?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let path = format!("{}/chat/completions", url.path().trim_end_matches('/'));
        url.set_path(&path);
        Ok(url)
    }
}

pub struct DeepSeekClient {
    http: Client,
    endpoint: Url,
    authorization: HeaderValue,
    model: String,
    max_output_tokens: u32,
}

impl DeepSeekClient {
    pub fn new(config: &LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|_| LlmError::Config("cannot initialize the LLM HTTPS client"))?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.api_key))
            .map_err(|_| LlmError::Config("invalid llm.api_key"))?;
        authorization.set_sensitive(true);
        Ok(Self {
            http,
            endpoint: config.endpoint()?,
            authorization,
            model: config.model.clone(),
            max_output_tokens: config.max_output_tokens,
        })
    }
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: &'a str,
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}
#[derive(Deserialize)]
struct Choice {
    finish_reason: String,
    message: Answer,
}
#[derive(Deserialize)]
struct Answer {
    role: String,
    content: Option<String>,
    tool_calls: Option<serde_json::Value>,
}

fn transport_error(error: reqwest::Error) -> LlmError {
    if error.is_timeout() {
        LlmError::Timeout
    } else if error.is_decode() {
        LlmError::InvalidResponse
    } else {
        LlmError::Unavailable
    }
}

#[async_trait]
impl LanguageModel for DeepSeekClient {
    async fn generate(&self, system: &str, user: &str) -> Result<String, LlmError> {
        let response = self.http.post(self.endpoint.clone())
            .header(reqwest::header::AUTHORIZATION, self.authorization.clone())
            .json(&serde_json::json!({
                "model": self.model,
                "messages": [Message { role: "system", content: system }, Message { role: "user", content: user }],
                "stream": false,
                "thinking": {"type": "disabled"},
                "max_tokens": self.max_output_tokens,
            }))
            .send().await.map_err(transport_error)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(LlmError::Authentication);
            }
            StatusCode::PAYMENT_REQUIRED => return Err(LlmError::Balance),
            StatusCode::TOO_MANY_REQUESTS => return Err(LlmError::RateLimited),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                return Err(LlmError::Rejected);
            }
            status if status.is_server_error() => return Err(LlmError::Unavailable),
            _ => return Err(LlmError::InvalidResponse),
        }
        let result: Completion = response.json().await.map_err(transport_error)?;
        if result.choices.len() != 1 {
            return Err(LlmError::InvalidResponse);
        }
        let choice = result
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::InvalidResponse)?;
        if choice.finish_reason == "length" {
            return Err(LlmError::Truncated);
        }
        if choice.finish_reason != "stop"
            || choice.message.role != "assistant"
            || choice.message.tool_calls.is_some()
        {
            return Err(LlmError::InvalidResponse);
        }
        let text = choice.message.content.ok_or(LlmError::InvalidResponse)?;
        if text.trim().is_empty() {
            return Err(LlmError::InvalidResponse);
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{Request, Response},
        routing::post,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn config() -> LlmConfig {
        LlmConfig {
            provider: "deepseek".into(),
            base_url: "https://api.deepseek.com/v1/".into(),
            model: "deepseek-flash".into(),
            api_key: "SENTINEL_SECRET".into(),
            timeout_secs: 60,
            max_output_tokens: 1024,
        }
    }

    fn complete(text: &str, finish: &str) -> Value {
        json!({"choices":[{"finish_reason":finish,"message":{"role":"assistant","content":text,"reasoning_content":"NEVER_RETURN_REASONING"}}]})
    }

    async fn mock(
        status: u16,
        body: String,
        delay: Duration,
        redirect: Option<String>,
    ) -> (
        DeepSeekClient,
        tokio::task::JoinHandle<()>,
        Arc<AtomicUsize>,
        tokio::sync::mpsc::Receiver<(axum::http::HeaderMap, Value)>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |request: Request<Body>| {
                let tx = tx.clone();
                let counter = counter.clone();
                let body = body.clone();
                let redirect = redirect.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let (parts, bytes) = request.into_parts();
                    let bytes = axum::body::to_bytes(bytes, 100_000).await.unwrap();
                    tx.send((parts.headers, serde_json::from_slice(&bytes).unwrap()))
                        .await
                        .unwrap();
                    tokio::time::sleep(delay).await;
                    let mut response = Response::builder()
                        .status(status)
                        .header("content-type", "application/json");
                    if let Some(location) = redirect {
                        response = response.header("location", location);
                    }
                    response.body(Body::from(body)).unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let worker = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut client = DeepSeekClient::new(&config()).unwrap();
        // HTTP is available only through private test injection, never production config.
        client.http = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_millis(150))
            .build()
            .unwrap();
        client.endpoint = Url::parse(&format!("http://{address}/v1/chat/completions")).unwrap();
        (client, worker, calls, rx)
    }

    #[test]
    fn configuration_validates_and_never_prints_the_key() {
        let valid = config();
        valid.validate().unwrap();
        assert_eq!(
            valid.endpoint().unwrap().as_str(),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert!(!format!("{valid:?}").contains("SENTINEL_SECRET"));
        for field in [
            "provider",
            "base_url",
            "model",
            "api_key",
            "timeout_secs",
            "max_output_tokens",
        ] {
            let mut invalid = valid.clone();
            match field {
                "provider" => invalid.provider = "other".into(),
                "base_url" => invalid.base_url = "http://api.deepseek.com".into(),
                "model" => invalid.model.clear(),
                "api_key" => invalid.api_key.clear(),
                "timeout_secs" => invalid.timeout_secs = 0,
                _ => invalid.max_output_tokens = 0,
            }
            assert!(invalid.validate().is_err(), "{field}");
        }
        for url in [
            "https://SENTINEL_SECRET@example.com",
            "https://example.com?key=SENTINEL_SECRET",
            "https://example.com/#SENTINEL_SECRET",
            "bad-SENTINEL_SECRET",
        ] {
            let mut invalid = valid.clone();
            invalid.base_url = url.into();
            let error = DeepSeekClient::new(&invalid).err().unwrap();
            assert!(!error.to_string().contains("SENTINEL_SECRET"));
            assert!(format!("{error:?}").contains("HTTPS"));
        }
        let mut invalid = valid;
        invalid.api_key.push('\n');
        assert!(invalid.validate().is_err());
    }

    #[tokio::test]
    async fn protocol_sends_one_non_thinking_request_and_only_returns_content() {
        let (client, worker, calls, mut rx) = mock(
            200,
            complete("回答[1]", "stop").to_string(),
            Duration::ZERO,
            None,
        )
        .await;
        assert_eq!(
            client
                .generate("system instructions", "public notes")
                .await
                .unwrap(),
            "回答[1]"
        );
        let (headers, body) = rx.recv().await.unwrap();
        assert_eq!(headers["authorization"], "Bearer SENTINEL_SECRET");
        assert_eq!(
            body,
            json!({"model":"deepseek-flash","messages":[{"role":"system","content":"system instructions"},{"role":"user","content":"public notes"}],"stream":false,"thinking":{"type":"disabled"},"max_tokens":1024})
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        worker.abort();
    }

    #[tokio::test]
    async fn provider_errors_are_distinct_redacted_and_never_retried() {
        for (status, expected) in [
            (400, LlmError::Rejected),
            (401, LlmError::Authentication),
            (402, LlmError::Balance),
            (422, LlmError::Rejected),
            (429, LlmError::RateLimited),
            (500, LlmError::Unavailable),
            (503, LlmError::Unavailable),
        ] {
            let (client, worker, calls, _rx) = mock(
                status,
                "SENTINEL_SECRET PRIVATE_PROMPT /private/note.md".into(),
                Duration::ZERO,
                None,
            )
            .await;
            let error = client
                .generate("PRIVATE_PROMPT", "public notes")
                .await
                .unwrap_err();
            assert_eq!(error, expected);
            for secret in ["SENTINEL_SECRET", "PRIVATE_PROMPT", "/private/note.md"] {
                assert!(!format!("{error:?} {error}").contains(secret));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            worker.abort();
        }
    }

    #[tokio::test]
    async fn malformed_empty_truncated_and_nonfinal_outputs_fail() {
        for (body, expected) in [
            ("not JSON SENTINEL_SECRET".into(), LlmError::InvalidResponse),
            (json!({"choices":[]}).to_string(), LlmError::InvalidResponse),
            (json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":null,"reasoning_content":"private"}}]}).to_string(), LlmError::InvalidResponse),
            (complete("  ", "stop").to_string(), LlmError::InvalidResponse),
            (complete("partial", "length").to_string(), LlmError::Truncated),
            (complete("tools", "tool_calls").to_string(), LlmError::InvalidResponse),
            (complete("filtered", "content_filter").to_string(), LlmError::InvalidResponse),
        ] {
            let (client, worker, _, _rx) = mock(200, body, Duration::ZERO, None).await;
            assert_eq!(client.generate("s", "u").await.unwrap_err(), expected);
            worker.abort();
        }
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_delays_or_disconnects_are_errors() {
        let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!("http://{}/stolen", destination.local_addr().unwrap());
        let (client, worker, _, _rx) =
            mock(307, "redirect".into(), Duration::ZERO, Some(redirect)).await;
        assert_eq!(
            client.generate("s", "u").await.unwrap_err(),
            LlmError::InvalidResponse
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), destination.accept())
                .await
                .is_err()
        );
        worker.abort();
        let (mut client, worker, calls, _rx) = mock(
            200,
            complete("late", "stop").to_string(),
            Duration::from_secs(1),
            None,
        )
        .await;
        assert_eq!(
            client.generate("s", "u").await.unwrap_err(),
            LlmError::Timeout
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        worker.abort();
        let _ = worker.await;
        client.endpoint = Url::parse(&format!(
            "http://{}/v1/chat/completions",
            destination.local_addr().unwrap()
        ))
        .unwrap();
        drop(destination);
        assert_eq!(
            client.generate("s", "u").await.unwrap_err(),
            LlmError::Unavailable
        );
    }
}
