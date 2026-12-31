//! Kerberos over HTTP Negotiate, backed by the system GSSAPI.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderValue;
use base64::{Engine, engine::general_purpose::STANDARD};
use libgssapi::context::{CtxFlags, SecurityContext, ServerCtx};
use libgssapi::credential::{Cred, CredUsage};
use libgssapi::name::Name;
use libgssapi::oid::{GSS_MECH_KRB5, GSS_MECH_SPNEGO, GSS_NT_KRB5_PRINCIPAL, OidSet};
use tokenmeter_config::KerberosSettings;

use super::{AuthError, AuthProvider, Exchange, Identity, Step};
use crate::tls_channel_binding;

const MAX_ENCODED_TOKEN: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
// libgssapi 0.11 preserves this GSSAPI extension bit without naming it.
const CHANNEL_BOUND: CtxFlags = CtxFlags::from_bits_retain(0x800);

pub(super) struct Kerberos {
    credential: Cred,
    channel_binding: Arc<[u8]>,
    require_channel_binding: bool,
}

impl Kerberos {
    pub(super) fn load(settings: &KerberosSettings, certificate: &[u8]) -> io::Result<Self> {
        let credential =
            acquire_service_credential(settings.service_principal.as_str()).map_err(|err| {
                io::Error::other(format!("cannot acquire Kerberos service credential: {err}"))
            })?;
        Ok(Self {
            credential,
            channel_binding: tls_channel_binding::from_pem(certificate)?.into(),
            require_channel_binding: settings.require_channel_binding,
        })
    }
}

impl AuthProvider for Kerberos {
    fn begin(&self) -> Box<dyn Exchange> {
        Box::new(Negotiation {
            context: ServerCtx::new(Some(self.credential.clone())),
            started: Instant::now(),
            channel_binding: Arc::clone(&self.channel_binding),
            require_channel_binding: self.require_channel_binding,
        })
    }
}

struct Negotiation {
    context: ServerCtx,
    started: Instant,
    channel_binding: Arc<[u8]>,
    require_channel_binding: bool,
}

fn decode(token: &str) -> Result<Vec<u8>, AuthError> {
    if token.is_empty() || token.len() > MAX_ENCODED_TOKEN {
        return Err(AuthError::Rejected);
    }
    STANDARD.decode(token).map_err(|_| AuthError::Rejected)
}

impl Exchange for Negotiation {
    fn step(&mut self, credential: &str) -> Result<Step, AuthError> {
        if self.started.elapsed() >= HANDSHAKE_TIMEOUT {
            return Err(AuthError::Rejected);
        }
        let token = decode(credential)?;
        let output = self
            .context
            .step(&token, Some(&self.channel_binding))
            .map_err(|error| {
                tracing::debug!(
                    major = ?error.major,
                    minor = error.minor,
                    "Kerberos authentication rejected by GSSAPI"
                );
                AuthError::Rejected
            })?;
        let mut reply = output
            .filter(|token| !token.is_empty())
            .map(|token| HeaderValue::from_str(&format!("Negotiate {}", STANDARD.encode(&*token))))
            .transpose()
            .map_err(|_| AuthError::Internal)?;
        if let Some(header) = &mut reply {
            header.set_sensitive(true);
        }

        if !self.context.is_complete() {
            return Ok(Step::Continue(reply));
        }
        // Failure to inspect a completed context is a server error.
        let flags = self.context.flags().map_err(|_| AuthError::Internal)?;
        let mechanism = self.context.mechanism().map_err(|_| AuthError::Internal)?;
        if mechanism != GSS_MECH_KRB5 || flags.contains(CtxFlags::GSS_C_ANON_FLAG) {
            return Err(AuthError::Rejected);
        }
        if self.require_channel_binding && !flags.contains(CHANNEL_BOUND) {
            tracing::debug!("Kerberos authentication requires TLS channel binding");
            return Err(AuthError::Rejected);
        }
        let name = self
            .context
            .source_name()
            .and_then(|name| name.display_name())
            .map_err(|_| AuthError::Internal)?;
        let principal = String::from_utf8(name.to_vec()).map_err(|_| AuthError::Rejected)?;
        let subject = principal.try_into().map_err(|_| AuthError::Rejected)?;
        Ok(Step::Verified(Identity { subject }, reply))
    }
}

/// Acquires the configured service identity from the system-selected keytab.
fn acquire_service_credential(service_principal: &str) -> io::Result<Cred> {
    let name = Name::new(service_principal.as_bytes(), Some(GSS_NT_KRB5_PRINCIPAL))
        .map_err(io::Error::other)?;

    // HTTP Negotiate uses the SPNEGO wrapper. Enable it alongside Kerberos;
    // step() still requires the completed context to use Kerberos.
    let mut mechanisms = OidSet::singleton(GSS_MECH_KRB5).map_err(io::Error::other)?;
    mechanisms.add(GSS_MECH_SPNEGO).map_err(io::Error::other)?;
    Cred::acquire(Some(&name), None, CredUsage::Accept, Some(&mechanisms)).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_bounded_base64() {
        assert_eq!(decode("YWJj").ok().as_deref(), Some(b"abc".as_slice()));
        assert!(decode("").is_err());
        assert!(decode("!!!").is_err());
        assert!(decode(&"A".repeat(MAX_ENCODED_TOKEN + 1)).is_err());
    }
}
