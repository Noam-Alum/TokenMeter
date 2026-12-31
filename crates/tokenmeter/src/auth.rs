//! Authentication boundary between the HTTPS listener and inference handlers.
//! Providers are shared, but only a single incomplete exchange can survive
//! between requests on one HTTP/1.1 connection. Never cache a verified identity.

mod headers;
mod kerberos;

use std::io;
use std::sync::Arc;

use axum::extract::{FromRequest, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokenmeter_config::{AuthSettings, NonEmptyString, ProviderSettings};
use tokio::sync::Mutex;

/// Private construction prevents the gateway from trusting an identity header.
#[derive(Clone)]
pub(crate) struct Identity {
    subject: NonEmptyString,
}

impl Identity {
    pub(crate) fn subject(&self) -> &str {
        self.subject.as_str()
    }
}

/// The only request type consumed by protected handlers.
pub(crate) struct AuthenticatedRequest {
    identity: Identity,
    request: Request,
}

impl AuthenticatedRequest {
    pub(crate) fn into_parts(self) -> (Identity, Request) {
        (self.identity, self.request)
    }
}

impl<S: Send + Sync> FromRequest<S> for AuthenticatedRequest {
    type Rejection = StatusCode;

    async fn from_request(mut request: Request, _: &S) -> Result<Self, Self::Rejection> {
        // Missing middleware is a server wiring error. Never synthesize a user.
        let identity = request
            .extensions_mut()
            .remove::<Identity>()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(Self { identity, request })
    }
}

/// Loaded once at startup. Only the selected provider starts an exchange.
trait AuthProvider: Send + Sync {
    fn begin(&self) -> Box<dyn Exchange>;
}

/// Runs on a blocking worker. Providers only receive their own credential,
/// never an HTTP request body or another provider's handshake state.
trait Exchange: Send {
    fn step(&mut self, credential: &str) -> Result<Step, AuthError>;
}

enum Step {
    Continue(Option<HeaderValue>),
    Verified(Identity, Option<HeaderValue>),
}

enum AuthError {
    Rejected,
    Internal,
}

struct Registration {
    scheme: &'static str,
    provider: Box<dyn AuthProvider>,
}

/// Immutable, validated in configuration order for stable HTTP challenges.
#[derive(Clone)]
pub(crate) struct Providers(Arc<[Registration]>);

impl Providers {
    pub(crate) fn load(settings: &AuthSettings, certificate: &[u8]) -> io::Result<Self> {
        let mut providers = Vec::new();
        for entry in settings.providers() {
            let provider: Box<dyn AuthProvider> = match entry {
                ProviderSettings::Kerberos(config) => {
                    Box::new(kerberos::Kerberos::load(config, certificate)?)
                }
                #[cfg(test)]
                ProviderSettings::TestBearer {} => Box::new(tests::TestBearer),
                // Even with all configuration features enabled, a production
                // binary never contains a test authenticator.
                _ => return Err(io::Error::other("unsupported authentication provider")),
            };
            providers.push(Registration {
                scheme: entry.scheme(),
                provider,
            });
        }
        Ok(Self(providers.into()))
    }

    pub(crate) fn connection(&self) -> ConnectionAuth {
        ConnectionAuth {
            providers: Arc::clone(&self.0),
            pending: Arc::new(Mutex::new(None)),
        }
    }
}

struct Pending {
    scheme: &'static str,
    exchange: Box<dyn Exchange>,
}

#[derive(Clone)]
pub(crate) struct ConnectionAuth {
    providers: Arc<[Registration]>,
    pending: Arc<Mutex<Option<Pending>>>,
}

impl ConnectionAuth {
    fn challenge(&self) -> Response {
        let mut response = StatusCode::UNAUTHORIZED.into_response();
        for provider in self.providers.iter() {
            response.headers_mut().append(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(provider.scheme),
            );
        }
        response
    }

    async fn verify(
        &self,
        headers: &HeaderMap,
    ) -> Result<(Identity, Option<HeaderValue>), Response> {
        let mut slot = self.pending.lock().await;
        // Take before parsing. Missing, ambiguous, rejected and cancelled
        // requests all discard the previous exchange, as does switching schemes.
        let previous = slot.take();
        let Some((scheme, credential)) = headers::credential(headers) else {
            return Err(self.challenge());
        };
        let Some(entry) = self
            .providers
            .iter()
            .find(|entry| entry.scheme.eq_ignore_ascii_case(scheme))
        else {
            return Err(self.challenge());
        };

        let mut exchange = match previous {
            Some(pending) if pending.scheme == entry.scheme => pending.exchange,
            _ => entry.provider.begin(),
        };
        let credential = credential.to_owned();
        // A cancelled worker cannot install an exchange in a later request.
        let result = tokio::task::spawn_blocking(move || {
            let step = exchange.step(&credential);
            (step, exchange)
        })
        .await;

        match result {
            Ok((Ok(Step::Verified(identity, reply)), _)) => Ok((identity, reply)),
            Ok((Ok(Step::Continue(reply)), exchange)) => {
                *slot = Some(Pending {
                    scheme: entry.scheme,
                    exchange,
                });
                Err(challenge_for(entry.scheme, reply))
            }
            Ok((Err(AuthError::Rejected), _)) => Err(challenge_for(entry.scheme, None)),
            Ok((Err(AuthError::Internal), _)) | Err(_) => {
                Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
    }
}

fn challenge_for(scheme: &'static str, reply: Option<HeaderValue>) -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        reply.unwrap_or_else(|| HeaderValue::from_static(scheme)),
    );
    response
}

/// The only path to the gateway. No body extraction, logging of credentials,
/// or retries with another provider. Final handshake tokens go to the client.
pub(crate) async fn authenticate(
    State(auth): State<ConnectionAuth>,
    request: Request,
    next: Next,
) -> Response {
    let (identity, reply) = match auth.verify(request.headers()).await {
        Ok(verified) => verified,
        Err(response) => return response,
    };
    let mut request = headers::sanitize(request);
    request.extensions_mut().insert(identity);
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

#[cfg(test)]
pub(crate) mod tests;
