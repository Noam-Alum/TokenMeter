//! Kerberos HTTP Negotiate authentication of gateway connections.
//!
//! Uses the system GSSAPI and the externally configured service keytab.
//! Contexts belong to individual HTTP/1 connections, never to source IPs.

use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::{Engine, engine::general_purpose::STANDARD};
use libgssapi::context::{CtxFlags, SecurityContext, ServerCtx};
use libgssapi::credential::{Cred, CredUsage};
use libgssapi::name::Name;
use libgssapi::oid::{GSS_MECH_KRB5, GSS_MECH_SPNEGO, GSS_NT_KRB5_PRINCIPAL, OidSet};

const MAX_ENCODED_TOKEN: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
// libgssapi 0.11 preserves this GSSAPI extension bit without naming it.
const CHANNEL_BOUND: CtxFlags = CtxFlags::from_bits_retain(0x800);

/// Identity returned by a completed, validated Kerberos context.
#[derive(Clone, Debug)]
pub(crate) struct Principal(String);

#[cfg(test)]
impl Principal {
    pub(crate) fn new(name: &str) -> Self {
        Self(name.to_owned())
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

struct Pending {
    context: ServerCtx,
    started: Instant,
}

/// One pending handshake per HTTP/1 connection; dropped on disconnect.
#[derive(Clone)]
pub(crate) struct ConnectionAuth {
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
    /// Creates fresh handshake state. Call once per accepted connection:
    /// sharing it would let clients continue each other's handshakes.
    pub(crate) fn new(
        credential: Cred,
        channel_binding: Arc<[u8]>,
        require_channel_binding: bool,
    ) -> Self {
        Self {
            credential,
            channel_binding,
            require_channel_binding,
            pending: Arc::new(Mutex::new(None)),
        }
    }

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
            principal: Some(Principal(principal)),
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

/// Middleware that lets a request through only with a valid Kerberos token,
/// and attaches the verified [`Principal`] to it.
pub(crate) async fn authenticate(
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

/// Acquires the configured service identity from the system-selected keytab.
pub(crate) fn acquire_service_credential(service_principal: &str) -> io::Result<Cred> {
    let name = Name::new(service_principal.as_bytes(), Some(GSS_NT_KRB5_PRINCIPAL))
        .map_err(io::Error::other)?;

    // HTTP Negotiate uses the SPNEGO wrapper. Enable it alongside Kerberos;
    // authenticate() still requires the completed context to use Kerberos.
    let mut mechanisms = OidSet::singleton(GSS_MECH_KRB5).map_err(io::Error::other)?;
    mechanisms.add(GSS_MECH_SPNEGO).map_err(io::Error::other)?;
    Cred::acquire(Some(&name), None, CredUsage::Accept, Some(&mechanisms)).map_err(io::Error::other)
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
