//! HTTPS listener and provider-independent inference handlers.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Router, middleware};
use axum_server::tls_rustls::{self, RustlsConfig};
use tokenmeter_config::{AuthSettings, ServerSettings, TlsSettings};
use tokio::net::TcpListener;
use tower::service_fn;

use crate::ActivePolicy;
use crate::auth::{self, AuthenticatedRequest, ConnectionAuth, Providers};

/// How long active connections may take to finish after shutdown starts.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Body returned while forwarding is not implemented, in the OpenAI error
/// shape agents already understand. Users see this text in their agent, and
/// TokenMeter is meant to be invisible, so it names no internal component.
const UNAVAILABLE_BODY: &str = r#"{"error":{"message":"The model is temporarily unavailable. Please try again later.","type":"service_unavailable","code":503}}"#;

/// Serve authenticated requests until shutdown, then allow ten seconds to drain.
/// The provider registry lives for the listener's lifetime. Only the group
/// policy can be reloaded while the gateway is running.
///
/// # Errors
///
/// Returns an error if TLS, a configured provider or the listener cannot
/// initialize, or if the server fails.
pub async fn serve(
    server: &ServerSettings,
    auth: &AuthSettings,
    policy: Arc<ActivePolicy>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    tracing::debug!("loading TLS configuration and authentication providers");
    let (tls, certificate) = load_tls_config(&server.tls).await.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot load gateway TLS configuration: {err}"),
        )
    })?;
    let providers = Providers::load(auth, &certificate)?;
    let address = server.listen;
    let listener = TcpListener::bind(address)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {address}: {err}")))?;
    serve_listener(listener, tls, providers, policy, shutdown).await
}

async fn serve_listener(
    listener: TcpListener,
    tls: RustlsConfig,
    providers: Providers,
    policy: Arc<ActivePolicy>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let listen = listener.local_addr()?;
    tracing::info!(%listen, "gateway listening on {listen}");

    // One connection gets its own pending exchange, even behind a shared IP.
    let make_service = service_fn(move |_: SocketAddr| {
        let router = router(providers.connection(), Arc::clone(&policy));
        async move { Ok::<Router, Infallible>(router) }
    });

    // The shutdown signal starts a bounded drain of active connections.
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        shutdown_handle.graceful_shutdown(Some(SHUTDOWN_GRACE));
    });

    let result = tls_rustls::from_tcp_rustls(listener.into_std()?, tls)?
        .http1_only()
        .handle(handle)
        .serve(make_service)
        .await;

    // Serving can fail before a shutdown signal arrives. Do not leave its
    // signal-listener task running after this function returns.
    shutdown_task.abort();
    result
}

/// Return the same certificate bytes supplied to rustls for providers that
/// bind to the TLS endpoint. HTTP/1.1 keeps multi-round exchanges sequential.
async fn load_tls_config(settings: &TlsSettings) -> io::Result<(RustlsConfig, Vec<u8>)> {
    let cert = tokio::fs::read(&settings.certificate).await?;
    let key = tokio::fs::read(&settings.private_key).await?;
    let tls = RustlsConfig::from_pem(cert.clone(), key).await?;
    let mut tls_config = (*tls.get_inner()).clone();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((RustlsConfig::from_config(Arc::new(tls_config)), cert))
}

fn router(auth: ConnectionAuth, policy: Arc<ActivePolicy>) -> Router {
    Router::new()
        .fallback(model_unavailable)
        .with_state(policy)
        .layer(middleware::from_fn_with_state(auth, auth::authenticate))
}

async fn model_unavailable(
    State(policy): State<Arc<ActivePolicy>>,
    authenticated: AuthenticatedRequest,
) -> Response {
    let (identity, request) = authenticated.into_parts();
    let subject = identity.subject();
    let current = policy.current();
    let group = current.lookup(subject).map(|(group, _)| group.name());
    // Log only the path. Query parameters and headers can carry sensitive data.
    let method = request.method();
    let path = request.uri().path();
    tracing::debug!(group, "authenticated {subject}: {method} {path}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        UNAVAILABLE_BODY,
    )
        .into_response()
}

#[cfg(test)]
mod tests;
