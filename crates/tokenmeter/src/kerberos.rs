//! Kerberos HTTP Negotiate authentication for the Linux gateway.
//!
//! Uses the system GSSAPI and the externally configured service keytab.
//! Contexts belong to individual HTTP/1 connections, never to source IPs.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router, routing::get};
use axum_server::tls_rustls::RustlsConfig;
use base64::{Engine, engine::general_purpose::STANDARD};
use libgssapi::context::{CtxFlags, SecurityContext, ServerCtx};
use libgssapi::credential::{Cred, CredUsage};
use libgssapi::name::Name;
use libgssapi::oid::{GSS_MECH_KRB5, GSS_MECH_SPNEGO, GSS_NT_KRB5_PRINCIPAL, OidSet};
use serde::Serialize;
use tokenmeter_config::KerberosSettings;
use tower::service_fn;

use crate::{gateway, tls_channel_binding};

const MAX_ENCODED_TOKEN: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
// libgssapi 0.11 preserves this GSSAPI extension bit without naming it.
const CHANNEL_BOUND: CtxFlags = CtxFlags::from_bits_retain(0x800);

/// Identity returned by a completed, validated Kerberos context.
#[derive(Clone, Serialize)]
struct Principal {
    principal: String,
}

struct Pending {
    context: ServerCtx,
    started: Instant,
}

/// One pending handshake per HTTP/1 connection; dropped on disconnect.
#[derive(Clone)]
struct ConnectionAuth {
    credential: Cred,
    channel_binding: Arc<[u8]>,
    require_channel_binding: bool,
    pending: Arc<Mutex<Option<Pending>>>,
}

struct AuthStep {
    principal: Option<Principal>,
    reply: Option<HeaderValue>,
}

#[derive(Debug, thiserror::Error)]
enum AuthError {
    #[error("invalid authentication token")]
    Invalid,
    #[error("Kerberos authentication failed")]
    Kerberos(#[from] libgssapi::error::Error),
    #[error("Kerberos client did not supply a TLS channel binding")]
    ChannelBindingRequired,
    #[error("authentication state unavailable")]
    Internal,
}

impl ConnectionAuth {
    fn step(&self, token: Option<Vec<u8>>) -> Result<AuthStep, AuthError> {
        let mut slot = self.pending.lock().map_err(|_| AuthError::Internal)?;
        // Take before validation: every error drops the incomplete context.
        let previous = slot.take();
        let Some(token) = token else {
            return Ok(AuthStep {
                principal: None,
                reply: None,
            });
        };
        let mut pending = previous.unwrap_or_else(|| Pending {
            context: ServerCtx::new(Some(self.credential.clone())),
            started: Instant::now(),
        });
        if pending.started.elapsed() >= HANDSHAKE_TIMEOUT {
            return Err(AuthError::Invalid);
        }
        let output = pending.context.step(&token, Some(&self.channel_binding))?;
        let reply = output
            .filter(|token| !token.is_empty())
            .map(|token| HeaderValue::from_str(&format!("Negotiate {}", STANDARD.encode(&*token))))
            .transpose()
            .map_err(|_| AuthError::Internal)?;

        if !pending.context.is_complete() {
            *slot = Some(pending);
            return Ok(AuthStep {
                principal: None,
                reply,
            });
        }
        let flags = pending.context.flags()?;
        if pending.context.mechanism()? != GSS_MECH_KRB5
            || flags.contains(CtxFlags::GSS_C_ANON_FLAG)
        {
            return Err(AuthError::Invalid);
        }
        if self.require_channel_binding && !flags.contains(CHANNEL_BOUND) {
            return Err(AuthError::ChannelBindingRequired);
        }
        let name = pending.context.source_name()?.display_name()?;
        let principal = String::from_utf8(name.to_vec()).map_err(|_| AuthError::Invalid)?;
        // A completed context never authenticates a later request implicitly.
        Ok(AuthStep {
            principal: Some(Principal { principal }),
            reply,
        })
    }
}

fn request_token(headers: &HeaderMap) -> Result<Option<Vec<u8>>, AuthError> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(AuthError::Invalid);
    }
    let value = value.to_str().map_err(|_| AuthError::Invalid)?;
    let (scheme, encoded) = value.split_once(' ').ok_or(AuthError::Invalid)?;
    let encoded = encoded.trim();
    if !scheme.eq_ignore_ascii_case("Negotiate")
        || encoded.is_empty()
        || encoded.len() > MAX_ENCODED_TOKEN
    {
        return Err(AuthError::Invalid);
    }
    STANDARD
        .decode(encoded)
        .map(Some)
        .map_err(|_| AuthError::Invalid)
}

fn challenge(reply: Option<HeaderValue>) -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        reply.unwrap_or_else(|| HeaderValue::from_static("Negotiate")),
    );
    response
}

async fn authenticate(
    State(auth): State<ConnectionAuth>,
    mut request: Request,
    next: Next,
) -> Response {
    let token = match request_token(request.headers()) {
        Ok(token) => token,
        Err(_) => {
            // Reset this connection's handshake even for malformed headers.
            let _ = tokio::task::spawn_blocking(move || auth.step(None)).await;
            return challenge(None);
        }
    };
    // GSSAPI can do filesystem/network I/O. Do not block an async worker.
    let result = tokio::task::spawn_blocking(move || auth.step(token)).await;
    match result {
        Ok(Ok(AuthStep {
            principal: Some(principal),
            reply,
        })) => {
            request.extensions_mut().insert(principal);
            let mut response = next.run(request).await;
            if let Some(reply) = reply {
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, reply);
            }
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(Ok(step)) => challenge(step.reply),
        Ok(Err(AuthError::Invalid)) => challenge(None),
        Ok(Err(AuthError::Kerberos(error))) => {
            tracing::debug!(major = ?error.major, minor = error.minor, "Kerberos authentication rejected by GSSAPI");
            challenge(None)
        }
        Ok(Err(AuthError::ChannelBindingRequired)) => {
            tracing::debug!("Kerberos authentication requires TLS channel binding");
            challenge(None)
        }
        Ok(Err(AuthError::Internal)) | Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn whoami(Extension(principal): Extension<Principal>) -> Json<Principal> {
    Json(principal)
}

/// Serves the existing gateway and `/whoami` behind Kerberos over HTTPS.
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
    let credential =
        acquire_service_credential(settings.service_principal.as_str()).map_err(|err| {
            io::Error::other(format!("cannot acquire Kerberos service credential: {err}"))
        })?;
    let (tls, channel_binding) = load_tls_config(settings).await.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot load gateway TLS configuration: {err}"),
        )
    })?;

    // axum-server calls this factory once per accepted connection. Sharing a
    // router here would also share pending Kerberos handshakes between clients.
    let require_channel_binding = settings.require_channel_binding;
    let make_service = service_fn(move |_: SocketAddr| {
        let router = router_for_connection(
            credential.clone(),
            Arc::clone(&channel_binding),
            require_channel_binding,
        );
        async move { Ok::<Router, Infallible>(router) }
    });

    // The shutdown signal starts a bounded drain of active connections.
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(10)));
    });

    tracing::info!(%address, "gateway listening with Kerberos over HTTPS");
    let result = axum_server::bind_rustls(address, tls)
        .http1_only()
        .handle(handle)
        .serve(make_service)
        .await;

    // Serving can fail before a shutdown signal arrives. Do not leave its
    // signal-listener task running after this function returns.
    shutdown_task.abort();
    result
}

/// Acquires the configured service identity from the system-selected keytab.
fn acquire_service_credential(service_principal: &str) -> io::Result<Cred> {
    let name = Name::new(service_principal.as_bytes(), Some(GSS_NT_KRB5_PRINCIPAL))
        .map_err(io::Error::other)?;

    // HTTP Negotiate uses the SPNEGO wrapper. Enable it alongside Kerberos;
    // authenticate() still requires the completed context to use Kerberos.
    let mut mechanisms = OidSet::singleton(GSS_MECH_KRB5).map_err(io::Error::other)?;
    mechanisms.add(GSS_MECH_SPNEGO).map_err(io::Error::other)?;
    Cred::acquire(Some(&name), None, CredUsage::Accept, Some(&mechanisms)).map_err(io::Error::other)
}

/// Loads the HTTPS certificate and key, advertising only HTTP/1.1 via ALPN.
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

/// Builds the protected routes with fresh authentication state for one connection.
fn router_for_connection(
    credential: Cred,
    channel_binding: Arc<[u8]>,
    require_channel_binding: bool,
) -> Router {
    // Only requests on this connection share the pending handshake.
    let auth = ConnectionAuth {
        credential,
        channel_binding,
        require_channel_binding,
        pending: Arc::new(Mutex::new(None)),
    };

    gateway::router()
        .route("/whoami", get(whoami))
        // Protect both /whoami and the existing inference fallback.
        .layer(middleware::from_fn_with_state(auth, authenticate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_one_bounded_negotiate_token() {
        let mut headers = HeaderMap::new();
        assert!(request_token(&headers).unwrap().is_none());
        for value in ["Basic YWJj", "Negotiate", "Negotiate ", "Negotiate !!!"] {
            headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
            assert!(request_token(&headers).is_err(), "{value}");
        }
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("negotiate YWJj"),
        );
        assert_eq!(request_token(&headers).unwrap(), Some(b"abc".to_vec()));
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Negotiate YWJj"),
        );
        assert!(request_token(&headers).is_err());
        headers.remove(header::AUTHORIZATION);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Negotiate {}", "A".repeat(MAX_ENCODED_TOKEN + 1)))
                .unwrap(),
        );
        assert!(request_token(&headers).is_err());
    }
}
