//! HTTP front door for agent requests.
//!
//! A request is identified by its source IP, waits for a position, and is
//! forwarded; the endpoint's answer is relayed unchanged (spec section 1).
//! One deadline covers everything up to the first generated token. Until
//! then nothing is sent to the client, so that a timeout or a refusal can
//! still be answered properly.

mod failure;
mod first_token;
mod relay;
mod request;

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, Request, Response, header};
use axum::serve::ListenerExt;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde_json::Value;
use tokenmeter_config::{NonEmptyString, Settings};
use tokio::net::TcpListener;
use tokio::time::{Instant, sleep_until, timeout_at};

use self::failure::{Dialect, Failure};
use self::first_token::FirstToken;
use self::relay::Relay;
use self::request::{Demand, Route, with_request_id};
use crate::scheduler::{Broker, Submission, Ticket};
use crate::vllm::{RANK, Vllm, address};
use crate::{ClientRegistry, Identity};

/// Headers that belong to one connection (RFC 9110, section 7.6.1).
const CONNECTION_HEADERS: [HeaderName; 7] = [
    header::CONNECTION,
    HeaderName::from_static("keep-alive"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

/// The parts of `config.toml` the gateway follows.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// The time to first token deadline (spec section 1.2).
    pub first_token: Duration,
    /// Word stems that mark a compact request.
    pub compact_stems: Vec<NonEmptyString>,
    /// Largest request body, in bytes. The body is held in memory while the
    /// request waits. The specification sets no limit.
    pub max_body: usize,
}

impl GatewayConfig {
    /// The configuration for serving agents.
    pub fn new(settings: &Settings) -> Self {
        Self {
            first_token: Duration::from_secs(settings.server.first_token_secs.get()),
            compact_stems: settings.scheduler.compact_stems.clone(),
            max_body: 64 << 20,
        }
    }
}

/// Everything a request passes through.
#[derive(Debug)]
pub struct Gateway<I, V> {
    /// Source IPs seen so far.
    pub clients: ClientRegistry,
    /// Finds the user behind a source IP.
    pub identity: I,
    /// The inference endpoint.
    pub vllm: V,
    /// Decides when a request starts.
    pub broker: Arc<Broker>,
    /// Limits.
    pub config: GatewayConfig,
}

/// Builds the gateway router. Every method and path is handled.
pub fn router<I: Identity, V: Vllm>(gateway: Arc<Gateway<I, V>>) -> Router {
    Router::new().fallback(handle::<I, V>).with_state(gateway)
}

/// Serves the gateway on `listener` until `shutdown` completes.
///
/// # Errors
///
/// Returns the I/O error that stopped the server.
pub async fn serve<I: Identity, V: Vllm>(
    listener: TcpListener,
    gateway: Arc<Gateway<I, V>>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    // A token is a small packet. Without this it would wait until the client
    // has acknowledged the one before.
    let listener = listener.tap_io(|connection| {
        if let Err(err) = connection.set_nodelay(true) {
            tracing::debug!(error = %err, "cannot send without delay: {err}");
        }
    });
    let app = router(gateway).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

/// Runs inside the client's connection: it is dropped, and with it the
/// request to the endpoint, when the client goes away.
async fn handle<I: Identity, V: Vllm>(
    State(gateway): State<Arc<Gateway<I, V>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request<Body>,
) -> Response<Body> {
    let deadline = Instant::now() + gateway.config.first_token;
    let dialect = Dialect::of(request.uri().path());
    let ip = peer.ip();
    if gateway.clients.record(ip) {
        tracing::info!(%ip, "recorded new client {ip} for identity resolution");
    } else {
        tracing::debug!(%ip, "request from known client {ip}");
    }
    match gateway.answer(ip, request, deadline).await {
        Ok(response) => response,
        Err(failure) => {
            tracing::debug!(%ip, ?failure, "request from {ip} not served: {failure:?}");
            failure.answer(dialect)
        }
    }
}

impl<I: Identity, V: Vllm> Gateway<I, V> {
    async fn answer(
        &self,
        ip: IpAddr,
        request: Request<Body>,
        deadline: Instant,
    ) -> Result<Response<Body>, Failure> {
        let route = Route::of(request.method(), request.uri().path()).ok_or(Failure::NotFound)?;
        let prepare = async {
            // Everything but health checks needs a user, because TokenMeter
            // adds its own token to what it forwards.
            let user = match route {
                Route::Health => None,
                Route::Relay | Route::Generate => Some(self.identify(ip).await?),
            };
            let (parts, body) = request.into_parts();
            Ok((user, parts, self.read(body).await?))
        };
        let (user, mut parts, body) = before(deadline, prepare).await?;
        remove_connection_headers(&mut parts.headers);
        // Set again from the body, by the token's owner, and by the broker.
        for name in [header::CONTENT_LENGTH, header::AUTHORIZATION, RANK] {
            parts.headers.remove(name);
        }

        match (route, user) {
            (Route::Generate, Some(user)) => self.generate(user, parts, body, deadline).await,
            _ => {
                let request = Request::from_parts(parts, Body::from(body));
                let mut response = before(deadline, self.forward(request)).await?;
                remove_connection_headers(response.headers_mut());
                Ok(response)
            }
        }
    }

    async fn identify(&self, ip: IpAddr) -> Result<String, Failure> {
        match self.identity.user(ip.to_canonical()).await {
            Ok(Some(user)) => Ok(user),
            Ok(None) => {
                tracing::info!(%ip, "no user is known at {ip}");
                Err(Failure::Unidentified)
            }
            Err(err) => {
                tracing::warn!(%ip, error = %err, "cannot identify {ip}: {err}");
                Err(Failure::Unavailable)
            }
        }
    }

    async fn read(&self, body: Body) -> Result<Bytes, Failure> {
        match Limited::new(body, self.config.max_body).collect().await {
            Ok(body) => Ok(body.to_bytes()),
            Err(err) if err.is::<LengthLimitError>() => Err(Failure::BodyTooLarge),
            Err(_) => Err(Failure::Unreadable),
        }
    }

    async fn forward(&self, request: Request<Body>) -> Result<Response<Body>, Failure> {
        self.vllm.send(request).await.map_err(|err| {
            tracing::error!(error = %err, "request not forwarded: {err}");
            Failure::Unavailable
        })
    }

    /// Queues the request, forwards it, and returns its answer once the first
    /// token exists.
    async fn generate(
        &self,
        user: String,
        mut parts: Parts,
        mut body: Bytes,
        deadline: Instant,
    ) -> Result<Response<Body>, Failure> {
        let content: Value = serde_json::from_slice(&body).unwrap_or_default();
        let demand = Demand::of(&content, &self.config.compact_stems);
        let ticket = self.broker.submit(Submission {
            user,
            sequences: demand.sequences,
            compact: demand.compact,
        });
        if parts.uri.path() == "/v1/responses" {
            // Not a JSON object: the endpoint rejects it before the engine.
            if let Some(named) = with_request_id(&body, &content, ticket.wire_id()) {
                body = named.into();
            }
        }
        // As large as the body, and the request may wait for long.
        drop(content);

        let placement = before(deadline, async { Ok(ticket.started().await) }).await?;
        address(&mut parts.headers, ticket.wire_id(), placement.rank);
        // The first token has to be readable in the answer.
        parts.headers.remove(header::ACCEPT_ENCODING);
        let request = Request::from_parts(parts, Body::from(body));

        let mut answer = pin!(self.forward(request));
        let mut waiting = true;
        let mut response = loop {
            tokio::select! {
                biased;
                seen = first_token(&ticket, deadline), if waiting => {
                    seen?;
                    waiting = false;
                }
                response = &mut answer => break response?,
            }
        };
        remove_connection_headers(response.headers_mut());

        let mut held = VecDeque::new();
        let status = response.status();
        if status.is_success() && waiting && is_event_stream(response.headers()) {
            hold_until_first_token(response.body_mut(), &ticket, deadline, &mut held).await?;
        }
        // Generation in the background goes on after the answer has ended.
        // Without its ticket the binding lasts until the engine is done.
        let goes_on = demand.background && status.is_success();
        let ticket = (!goes_on).then_some(ticket);
        Ok(response.map(|rest| Body::new(Relay::new(held, rest, ticket))))
    }
}

/// Limits a step to the time that is left.
async fn before<T>(
    deadline: Instant,
    step: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    timeout_at(deadline, step)
        .await
        .unwrap_or(Err(Failure::TimedOut))
}

/// Waits until the engine reports the first token.
async fn first_token(ticket: &Ticket, deadline: Instant) -> Result<(), Failure> {
    tokio::select! {
        biased;
        refusal = ticket.refused() => Err(Failure::ContextTooLong(refusal)),
        () = ticket.first_token() => Ok(()),
        () = sleep_until(deadline) => Err(Failure::TimedOut),
    }
}

/// Reads a streamed answer into `held` until it contains output or the
/// engine reports some.
async fn hold_until_first_token(
    body: &mut Body,
    ticket: &Ticket,
    deadline: Instant,
    held: &mut VecDeque<hyper::body::Frame<Bytes>>,
) -> Result<(), Failure> {
    let mut search = FirstToken::default();
    loop {
        tokio::select! {
            biased;
            seen = first_token(ticket, deadline) => return seen,
            frame = body.frame() => {
                let Some(frame) = frame else { return Ok(()) };
                let frame = frame.map_err(|err| {
                    tracing::error!(error = %err, "answer broke off: {err}");
                    Failure::Unavailable
                })?;
                let found = frame.data_ref().is_some_and(|data| search.is_in(data));
                held.push_back(frame);
                if found {
                    ticket.saw_first_token();
                    return Ok(());
                }
            }
        }
    }
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

fn remove_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in CONNECTION_HEADERS.iter().chain(&named) {
        headers.remove(name);
    }
    // Answered by this server already.
    headers.remove(header::EXPECT);
}
