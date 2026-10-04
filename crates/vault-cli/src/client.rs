use reqwest::{Client, StatusCode, redirect::Policy};
use std::{error::Error, fmt, net::SocketAddr, time::Duration};
use vault_core::ServiceStatus;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct DaemonClient {
    http: Client,
    base_url: String,
}

#[derive(Debug)]
pub(crate) enum ClientError {
    Build(reqwest::Error),
    Timeout(reqwest::Error),
    Connection(reqwest::Error),
    Http(StatusCode),
    InvalidJson(reqwest::Error),
    Request(reqwest::Error),
}

impl ClientError {
    fn from_request(error: reqwest::Error) -> Self {
        // A connection timeout must be reported as a timeout.
        if error.is_timeout() {
            Self::Timeout(error)
        } else if error.is_connect() {
            Self::Connection(error)
        } else if error.is_decode() {
            Self::InvalidJson(error)
        } else {
            Self::Request(error)
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(error) => write!(formatter, "cannot create HTTP client: {error}"),
            Self::Timeout(_) => write!(
                formatter,
                "vaultd did not respond within {} seconds",
                REQUEST_TIMEOUT.as_secs()
            ),
            Self::Connection(error) => write!(
                formatter,
                "cannot connect to vaultd; start vaultd and check --server: {error}"
            ),
            Self::Http(status) => write!(formatter, "vaultd returned HTTP {status}"),
            Self::InvalidJson(error) => {
                write!(formatter, "invalid status response from vaultd: {error}")
            }
            Self::Request(error) => write!(formatter, "request to vaultd failed: {error}"),
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Build(error)
            | Self::Timeout(error)
            | Self::Connection(error)
            | Self::InvalidJson(error)
            | Self::Request(error) => Some(error),
            Self::Http(_) => None,
        }
    }
}

impl DaemonClient {
    pub(crate) fn new(server: SocketAddr) -> Result<Self, ClientError> {
        let http = Client::builder()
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
        let response = self
            .http
            .get(format!("{}/v1/status", self.base_url))
            .send()
            .await
            .map_err(ClientError::from_request)?;

        let status = response.status();
        if !status.is_success() {
            return Err(ClientError::Http(status));
        }

        response
            .json::<ServiceStatus>()
            .await
            .map_err(ClientError::from_request)
    }
}
