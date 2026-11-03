use reqwest::{Client, RequestBuilder, StatusCode, redirect::Policy};
use serde::de::DeserializeOwned;
use std::{error::Error, fmt, net::SocketAddr, time::Duration};
use vault_core::{
    AskRequest, AskResponse, ContextRequest, ContextResponse, ErrorResponse, IndexRequest,
    IndexResponse, SearchHit, SearchMode, SearchRequest, ServiceStatus,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const INDEX_TIMEOUT: Duration = Duration::from_secs(300);
const ASK_TIMEOUT: Duration = Duration::from_secs(105);

fn retrieval_timeout(mode: SearchMode) -> Duration {
    if mode == SearchMode::Keyword {
        REQUEST_TIMEOUT
    } else {
        Duration::from_secs(35)
    }
}

pub(crate) struct DaemonClient {
    http: Client,
    base_url: String,
}

#[derive(Debug)]
pub(crate) enum ClientError {
    Build(reqwest::Error),
    Timeout {
        error: reqwest::Error,
        operation: &'static str,
        timeout: Duration,
    },
    Connection(reqwest::Error),
    Http(StatusCode, Option<ErrorResponse>),
    InvalidJson(reqwest::Error, &'static str),
    Request(reqwest::Error),
}

impl ClientError {
    fn from_request(error: reqwest::Error, operation: &'static str, timeout: Duration) -> Self {
        if error.is_timeout() {
            let (operation, timeout) = if error.is_connect() {
                ("connect", REQUEST_TIMEOUT)
            } else {
                (operation, timeout)
            };
            Self::Timeout {
                error,
                operation,
                timeout,
            }
        } else if error.is_connect() {
            Self::Connection(error)
        } else if error.is_decode() {
            Self::InvalidJson(error, operation)
        } else {
            Self::Request(error)
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(error) => write!(f, "cannot create HTTP client: {error}"),
            Self::Timeout {
                operation, timeout, ..
            } => {
                write!(
                    f,
                    "vaultd did not respond within {} seconds",
                    timeout.as_secs()
                )?;
                if *operation == "index" {
                    write!(
                        f,
                        "; server-side indexing may still be running; check status before retrying"
                    )?;
                }
                if *operation == "ask" {
                    write!(
                        f,
                        "; the model may still process and charge for this request; no automatic retry was made"
                    )?;
                }
                Ok(())
            }
            Self::Connection(error) => write!(
                f,
                "cannot connect to vaultd; start vaultd and check --server: {error}"
            ),
            Self::Http(status, body) => {
                write!(f, "vaultd returned HTTP {status}")?;
                if let Some(body) = body {
                    write!(f, ": {}", body.message)?;
                }
                Ok(())
            }
            Self::InvalidJson(error, operation) => {
                write!(f, "invalid {operation} response from vaultd: {error}")
            }
            Self::Request(error) => write!(f, "request to vaultd failed: {error}"),
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Build(error)
            | Self::Timeout { error, .. }
            | Self::Connection(error)
            | Self::InvalidJson(error, _)
            | Self::Request(error) => Some(error),
            Self::Http(_, _) => None,
        }
    }
}

impl DaemonClient {
    pub(crate) fn new(server: SocketAddr) -> Result<Self, ClientError> {
        let http = Client::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .no_proxy()
            .redirect(Policy::none())
            .build()
            .map_err(ClientError::Build)?;
        Ok(Self {
            http,
            base_url: format!("http://{server}"),
        })
    }

    pub(crate) async fn get_status(&self) -> Result<ServiceStatus, ClientError> {
        self.send(
            self.http.get(format!("{}/v1/status", self.base_url)),
            "status",
            REQUEST_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn index(&self, request: &IndexRequest) -> Result<IndexResponse, ClientError> {
        self.send(
            self.http
                .post(format!("{}/v1/index", self.base_url))
                .json(request),
            "index",
            INDEX_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<SearchHit>, ClientError> {
        self.send(
            self.http
                .post(format!("{}/v1/search", self.base_url))
                .json(request),
            "search",
            retrieval_timeout(request.mode),
        )
        .await
    }

    pub(crate) async fn context(
        &self,
        request: &ContextRequest,
    ) -> Result<ContextResponse, ClientError> {
        self.send(
            self.http
                .post(format!("{}/v1/context", self.base_url))
                .json(request),
            "context",
            retrieval_timeout(request.mode),
        )
        .await
    }

    pub(crate) async fn ask(&self, request: &AskRequest) -> Result<AskResponse, ClientError> {
        self.send(
            self.http
                .post(format!("{}/v1/ask", self.base_url))
                .json(request),
            "ask",
            ASK_TIMEOUT,
        )
        .await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        operation: &'static str,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        let response = request
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| ClientError::from_request(error, operation, timeout))?;
        let status = response.status();
        if !status.is_success() {
            let body = match response.json::<ErrorResponse>().await {
                Ok(body) => Some(body),
                Err(error) if error.is_decode() => None,
                Err(error) => return Err(ClientError::from_request(error, operation, timeout)),
            };
            return Err(ClientError::Http(status, body));
        }
        response
            .json()
            .await
            .map_err(|error| ClientError::from_request(error, operation, timeout))
    }
}
