//! The connection to the vLLM endpoint.

use std::time::Duration;

use axum::body::Body;
use axum::http::uri::InvalidUri;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, Response, Uri, header};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokenmeter_config::HttpUrl;

/// The engine's name for a request contains this header's value.
const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
/// Chooses the engine in a data-parallel deployment. TokenMeter's decision.
pub(crate) const RANK: HeaderName = HeaderName::from_static("x-data-parallel-rank");

/// How long the endpoint may take to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Makes the engine know a request by `id`, which must come last in its name,
/// and sends it to data-parallel `rank`, if there is a choice.
pub(crate) fn address(headers: &mut HeaderMap, id: &str, rank: Option<u32>) {
    let theirs = headers.get(REQUEST_ID).and_then(|v| v.to_str().ok());
    let name = theirs.map_or_else(|| id.to_owned(), |theirs| format!("{theirs}-{id}"));
    if let Ok(name) = HeaderValue::try_from(name) {
        headers.insert(REQUEST_ID, name);
    }
    if let Some(rank) = rank {
        headers.insert(RANK, rank.into());
    }
}

/// Sends requests to the inference endpoint. Used by the gateway and the
/// benchmark.
pub trait Vllm: Send + Sync + 'static {
    /// Sends `request`, whose URI holds only a path and query, and returns
    /// the endpoint's answer as soon as its head arrives.
    ///
    /// Dropping the future or the answer's body cancels the request.
    fn send(
        &self,
        request: Request<Body>,
    ) -> impl Future<Output = Result<Response<Body>, VllmError>> + Send;
}

/// Why a request to the endpoint failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VllmError {
    /// No answer arrived.
    #[error("no answer from the inference endpoint: {0}")]
    Connection(#[from] hyper_util::client::legacy::Error),
    /// The request's path cannot be appended to the endpoint's URL.
    #[error("invalid request path: {0}")]
    Path(#[from] InvalidUri),
}

/// Why an endpoint cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EndpointError {
    /// The URL starts with `https`. The specification does not ask for it,
    /// and it would add a TLS library to the offline build.
    #[error("vllm.host {0} uses https, which is not supported; use http")]
    Https(HttpUrl),
    /// The token contains characters a header cannot carry.
    #[error("vllm.token cannot be sent in a header")]
    Token,
}

/// The endpoint over HTTP/1.1.
#[derive(Debug, Clone)]
pub struct HttpVllm {
    base: String,
    authorization: HeaderValue,
    client: Client<HttpConnector, Body>,
}

impl HttpVllm {
    /// Uses the endpoint at `host` with an API `token`. Does not connect yet.
    ///
    /// # Errors
    ///
    /// Returns an [`EndpointError`] if the settings cannot work.
    pub fn new(host: &HttpUrl, token: &str) -> Result<Self, EndpointError> {
        if host.as_url().scheme() != "http" {
            return Err(EndpointError::Https(host.clone()));
        }
        let mut authorization =
            HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| EndpointError::Token)?;
        authorization.set_sensitive(true);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        connector.set_nodelay(true);
        Ok(Self {
            base: host.as_url().as_str().trim_end_matches('/').to_owned(),
            authorization,
            // One connection per request: vLLM closes idle ones after five
            // seconds, and a request caught by that could not be repeated.
            client: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(0)
                .build(connector),
        })
    }
}

impl Vllm for HttpVllm {
    async fn send(&self, mut request: Request<Body>) -> Result<Response<Body>, VllmError> {
        let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
        *request.uri_mut() = Uri::try_from(format!("{}{path}", self.base))?;
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, self.authorization.clone());
        let response = self.client.request(request).await?;
        Ok(response.map(Body::new))
    }
}
