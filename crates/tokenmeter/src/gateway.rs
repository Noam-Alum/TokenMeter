//! HTTP front door for agent requests.
//!
//! Current stage: every request's source IP is recorded in the
//! [`ClientRegistry`] for later identity resolution, and the request is
//! answered with `503 Service Unavailable` because forwarding to vLLM is not
//! implemented yet.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;

use crate::ClientRegistry;

/// Body returned while forwarding is not implemented, in the OpenAI error
/// shape agents already understand.
const NOT_FORWARDING_BODY: &str = r#"{"error":{"message":"TokenMeter recorded this request but is not forwarding to vLLM yet","type":"service_unavailable","code":503}}"#;

/// Builds the gateway router. Every method and path is handled.
pub fn router(clients: Arc<ClientRegistry>) -> Router {
    Router::new().fallback(record_request).with_state(clients)
}

/// Serves the gateway on `listener` until `shutdown` completes.
///
/// # Errors
///
/// Returns the I/O error that stopped the server.
pub async fn serve(
    listener: TcpListener,
    clients: Arc<ClientRegistry>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let app = router(clients).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

async fn record_request(
    State(clients): State<Arc<ClientRegistry>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    let ip = peer.ip();
    if clients.record(ip) {
        tracing::info!(%ip, "recorded new client for identity resolution");
    } else {
        tracing::debug!(%ip, "request from known client");
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        NOT_FORWARDING_BODY,
    )
        .into_response()
}
