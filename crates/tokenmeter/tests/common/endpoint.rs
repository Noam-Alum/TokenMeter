//! A mock vLLM and a fake Domain Controller around a real gateway, all over
//! TCP on the loopback interface.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::request::Parts;
use axum::http::{Request, Response};
use http_body_util::BodyExt;
use hyper::body::Frame;
use tokenmeter::identity::IdentityError;
use tokenmeter::scheduler::Broker;
use tokenmeter::vllm::HttpVllm;
use tokenmeter::{ClientRegistry, Gateway, GatewayConfig, Identity, gateway};
use tokenmeter_config::{HttpUrl, NonEmptyString};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::PATIENCE;
/// Source addresses of the users in the test policies. All of 127.0.0.0/8 is
/// the local machine on Linux.
pub const ALON: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
pub const TALYA: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
pub const EVE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 4);

/// The Domain Controller's mapping.
#[derive(Debug, Default)]
pub struct FakeDirectory {
    /// How long a lookup takes.
    pub delay: Duration,
}

impl Identity for FakeDirectory {
    async fn user(&self, ip: IpAddr) -> Result<Option<String>, IdentityError> {
        tokio::time::sleep(self.delay).await;
        let user = match ip {
            IpAddr::V4(ALON) => Some("alon"),
            IpAddr::V4(TALYA) => Some("talya"),
            IpAddr::V4(EVE) => Some("eve"),
            _ => None,
        };
        Ok(user.map(str::to_owned))
    }
}

/// A request that reached the mock endpoint and waits for its answer.
pub struct Received {
    pub parts: Parts,
    pub body: Bytes,
    reply: oneshot::Sender<Response<Body>>,
}

impl Received {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.parts.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The part of the request id the gateway added.
    pub fn wire_id(&self) -> String {
        let id = self.header("x-request-id").expect("a request id");
        id[id.len() - 32..].to_owned()
    }

    /// Answers with a complete body.
    pub fn answer(self, status: u16, content_type: &str, body: &'static str) {
        let response = Response::builder()
            .status(status)
            .header("content-type", content_type)
            .body(Body::from(body))
            .expect("valid response");
        assert!(self.reply.send(response).is_ok(), "the gateway is waiting");
    }

    /// Starts a streamed answer.
    pub fn stream(self) -> Stream {
        let (chunks, receiver) = mpsc::unbounded_channel();
        let response = Response::builder()
            .header("content-type", "text/event-stream; charset=utf-8")
            .header("x-from-endpoint", "yes")
            .body(Body::new(Chunks(receiver)))
            .expect("valid response");
        assert!(self.reply.send(response).is_ok(), "the gateway is waiting");
        Stream(chunks)
    }

    /// Waits until the gateway gives up on the request.
    pub async fn cancelled(mut self) {
        within("the request is cancelled", self.reply.closed()).await;
    }
}

/// A streamed answer. Dropping it ends the answer.
pub struct Stream(mpsc::UnboundedSender<&'static str>);

impl Stream {
    pub fn send(&self, chunk: &'static str) {
        self.0.send(chunk).expect("the gateway is listening");
    }

    /// Waits until the gateway hangs up.
    pub async fn cancelled(self) {
        within("the stream is cancelled", self.0.closed()).await;
    }
}

struct Chunks(mpsc::UnboundedReceiver<&'static str>);

impl hyper::body::Body for Chunks {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let chunk = self.0.poll_recv(cx);
        chunk.map(|chunk| chunk.map(|text| Ok(Frame::data(Bytes::from_static(text.as_bytes())))))
    }
}

/// An endpoint that answers what the test tells it to.
pub struct MockVllm {
    pub address: SocketAddr,
    received: mpsc::UnboundedReceiver<Received>,
}

impl MockVllm {
    pub async fn start() -> Self {
        let (sender, received) = mpsc::unbounded_channel();
        let app = Router::new().fallback(move |request: Request<Body>| {
            let sender = sender.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = body.collect().await.expect("complete body").to_bytes();
                let (reply, answer) = oneshot::channel();
                sender
                    .send(Received { parts, body, reply })
                    .unwrap_or_else(|_| panic!("the test is over"));
                answer.await.expect("the test answers")
            }
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { address, received }
    }

    pub async fn receive(&mut self) -> Received {
        within("a request arrives", self.received.recv())
            .await
            .expect("the endpoint runs")
    }

    /// Asserts that nothing arrives for a moment.
    pub async fn stays_idle(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(100), self.received.recv());
        assert!(next.await.is_err(), "a request reached the endpoint");
    }
}

pub fn gateway_config() -> GatewayConfig {
    GatewayConfig {
        first_token: Duration::from_secs(60),
        compact_stems: ["summar", "continu"]
            .map(|stem| NonEmptyString::try_from(stem.to_owned()).expect("not empty"))
            .to_vec(),
        max_body: 1 << 20,
    }
}

/// Serves a gateway in front of `endpoint` and returns its address.
pub async fn serve_gateway(
    broker: &Arc<Broker>,
    identity: impl Identity,
    endpoint: SocketAddr,
    config: GatewayConfig,
) -> SocketAddr {
    let host = HttpUrl::try_from(format!("http://{endpoint}")).expect("valid URL");
    let gateway = Gateway {
        clients: ClientRegistry::new(),
        identity,
        vllm: HttpVllm::new(&host, "endpoint-token").expect("usable endpoint"),
        broker: Arc::clone(broker),
        config,
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let forever = std::future::pending();
    tokio::spawn(gateway::serve(listener, Arc::new(gateway), forever));
    address
}

/// An agent's connection.
pub struct Agent(TcpStream);

impl Agent {
    /// Sends a request from `source`.
    pub async fn send(gateway: SocketAddr, source: Ipv4Addr, head: &str, body: &str) -> Self {
        let socket = TcpSocket::new_v4().expect("socket");
        socket.bind((source, 0).into()).expect("loopback address");
        let mut stream = socket.connect(gateway).await.expect("connect");
        let request = format!(
            "{head}\r\nHost: model.example\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.expect("write");
        Self(stream)
    }

    pub async fn chat(gateway: SocketAddr, source: Ipv4Addr, body: &str) -> Self {
        Self::send(gateway, source, "POST /v1/chat/completions HTTP/1.1", body).await
    }

    /// Reads the whole answer.
    pub async fn read(mut self) -> String {
        let mut answer = String::new();
        within("the answer ends", self.0.read_to_string(&mut answer))
            .await
            .expect("readable");
        answer
    }

    /// Reads until the answer contains `text`.
    pub async fn read_until(&mut self, text: &str) -> String {
        let mut answer = String::new();
        while !answer.contains(text) {
            let mut buffer = [0; 4096];
            let count = within(text, self.0.read(&mut buffer))
                .await
                .expect("readable");
            assert_ne!(count, 0, "ended without {text:?}: {answer}");
            answer.push_str(std::str::from_utf8(&buffer[..count]).expect("ASCII"));
        }
        answer
    }

    /// Asserts that no byte arrives for a moment.
    pub async fn hears_nothing(&mut self) {
        let read = tokio::time::timeout(Duration::from_millis(100), self.0.read_u8());
        assert!(read.await.is_err(), "something was sent");
    }
}

/// The body of a raw HTTP/1.1 answer, without chunk framing.
pub fn body_of(answer: &str) -> String {
    let (head, body) = answer.split_once("\r\n\r\n").expect("a complete head");
    if !head.to_lowercase().contains("transfer-encoding: chunked") {
        return body.to_owned();
    }
    let mut rest = body;
    let mut text = String::new();
    while let Some((size, after)) = rest.split_once("\r\n") {
        let size = usize::from_str_radix(size, 16).expect("chunk size");
        text.push_str(&after[..size]);
        rest = &after[size + 2..];
    }
    text
}

pub async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(PATIENCE, future).await {
        Ok(value) => value,
        Err(_) => panic!("never happened: {what}"),
    }
}

/// Waits until `condition` holds.
pub async fn eventually(what: &str, condition: impl Fn() -> bool) {
    within(what, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}
