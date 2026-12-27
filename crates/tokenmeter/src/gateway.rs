//! HTTPS front door for agent requests.
//!
//! Every request must pass Kerberos authentication.
//! Current stage: authenticated requests are logged with their verified
//! principal and answered with `503 Service Unavailable`, because forwarding
//! to vLLM is not implemented yet.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Router, middleware};
use axum_server::tls_rustls::{self, RustlsConfig};
use tokenmeter_config::KerberosSettings;
use tokio::net::TcpListener;
use tower::service_fn;

use crate::kerberos::{self, ConnectionAuth, Principal};
use crate::tls_channel_binding;

/// How long active connections may take to finish after shutdown starts.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Body returned while forwarding is not implemented, in the OpenAI error
/// shape agents already understand. Users see this text in their agent, and
/// TokenMeter is meant to be invisible, so it names no internal component.
const UNAVAILABLE_BODY: &str = r#"{"error":{"message":"The model is temporarily unavailable. Please try again later.","type":"service_unavailable","code":503}}"#;

/// Serves the gateway over HTTPS on `address` until `shutdown` completes.
///
/// `KRB5_KTNAME` and `KRB5_CONFIG` must be configured before process startup.
/// HTTP/1 is required so continuation messages have an unambiguous connection
/// context. Clients authenticate each request; there is no login/session cookie.
/// Disconnects drop pending contexts, and each handshake has a 30-second limit.
/// Shutdown gives active connections ten seconds to finish.
///
/// # Errors
///
/// Returns an error if the service credential, TLS files, or listener cannot be
/// initialized, or if serving fails. Authentication failures are HTTP 401s.
pub async fn serve(
    address: SocketAddr,
    settings: &KerberosSettings,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    // Validate credentials and TLS before opening the listener.
    tracing::debug!("loading Kerberos credentials and TLS configuration");
    let credential = kerberos::acquire_service_credential(settings.service_principal.as_str())
        .map_err(|err| {
            io::Error::other(format!("cannot acquire Kerberos service credential: {err}"))
        })?;
    let (tls, channel_binding) = load_tls_config(settings).await.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot load gateway TLS configuration: {err}"),
        )
    })?;

    let listener = TcpListener::bind(address)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {address}: {err}")))?;
    let listen = listener.local_addr()?;
    tracing::info!(%listen, "gateway listening on {listen}");

    // axum-server calls this factory once per accepted connection. Sharing a
    // router here would also share pending Kerberos handshakes between clients.
    let require_channel_binding = settings.require_channel_binding;
    let make_service = service_fn(move |_: SocketAddr| {
        let auth = ConnectionAuth::new(
            credential.clone(),
            Arc::clone(&channel_binding),
            require_channel_binding,
        );
        let router = router().layer(middleware::from_fn_with_state(auth, kerberos::authenticate));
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

/// Loads the HTTPS certificate and key, advertising only HTTP/1.1 via ALPN.
///
/// Also returns the TLS channel binding clients may attach to their tokens.
async fn load_tls_config(settings: &KerberosSettings) -> io::Result<(RustlsConfig, Arc<[u8]>)> {
    let cert = tokio::fs::read(&settings.certificate).await?;
    let key = tokio::fs::read(&settings.private_key).await?;
    // Derive the binding from the same certificate bytes used by rustls.
    let binding = tls_channel_binding::from_pem(&cert)?;
    let tls = RustlsConfig::from_pem(cert, key).await?;

    // Multi-round authentication belongs to one connection. Disabling HTTP/2
    // avoids multiplexing independent handshakes on that connection.
    let mut tls_config = (*tls.get_inner()).clone();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((
        RustlsConfig::from_config(Arc::new(tls_config)),
        binding.into(),
    ))
}

/// Routes for authenticated requests. Every method and path is handled.
fn router() -> Router {
    Router::new().fallback(model_unavailable)
}

async fn model_unavailable(
    Extension(principal): Extension<Principal>,
    method: Method,
    uri: Uri,
) -> Response {
    // Only the path: a query string may carry data that must not be logged.
    let path = uri.path();
    tracing::debug!("Kerberos authentication succeeded for {principal}: {method} {path}");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        UNAVAILABLE_BODY,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Mutex;

    use axum::body::{self, Body};
    use axum::http::Request;
    use tower::ServiceExt;
    use tracing::instrument::WithSubscriber;

    use super::*;

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("logs").write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn authenticated_request_logs_its_principal_and_gets_503() {
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let request = Request::get("/v1/models?key=hidden")
            .extension(Principal::new("alice@EXAMPLE.TEST"))
            .body(Body::empty())
            .expect("request");

        let response = router()
            .oneshot(request)
            .with_subscriber(subscriber)
            .await
            .expect("infallible");

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let body = body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(body, UNAVAILABLE_BODY);
        let logs = String::from_utf8(logs.0.lock().expect("logs").clone()).expect("UTF-8");
        assert!(
            logs.contains(
                "Kerberos authentication succeeded for alice@EXAMPLE.TEST: GET /v1/models"
            ),
            "{logs}"
        );
        assert!(!logs.contains("hidden"), "{logs}");
    }
}
