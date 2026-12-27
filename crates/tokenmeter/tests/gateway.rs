//! The gateway end to end: agents, a mock vLLM and the scheduler plugin's
//! side of the socket, over real TCP connections.

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use common::endpoint::{
    ALON, Agent, EVE, FakeDirectory, MockVllm, TALYA, body_of, eventually, gateway_config,
    serve_gateway,
};
use common::{FakePlugin, broker, broker_config, hello, plan_policy};
use serde_json::{Value, json};
use tokenmeter::identity::NoDirectory;
use tokenmeter::scheduler::Broker;
use tokenmeter::vllm::HttpVllm;
use tokenmeter::{ClientRegistry, Gateway, GatewayConfig, gateway};
use tokenmeter_config::HttpUrl;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const ROLE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n";
const HI: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";
const STREAM: &str = r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const WHOLE: &str = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;

/// A gateway with everything around it.
struct Setup {
    gateway: std::net::SocketAddr,
    endpoint: MockVllm,
    broker: Arc<Broker>,
    plugin: FakePlugin,
    _policy: tempfile::TempDir,
}

impl Setup {
    async fn new(config: GatewayConfig) -> Self {
        let policy = plan_policy();
        let broker = broker(&policy, broker_config(), None);
        let plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
        let endpoint = MockVllm::start().await;
        let gateway =
            serve_gateway(&broker, FakeDirectory::default(), endpoint.address, config).await;
        Self {
            gateway,
            endpoint,
            broker,
            plugin,
            _policy: policy,
        }
    }

    async fn is_idle(&self) {
        eventually("every position is free", || {
            let status = self.broker.status();
            status.running == 0 && status.waiting == 0
        })
        .await;
    }
}

fn deadline(millis: u64) -> GatewayConfig {
    GatewayConfig {
        first_token: Duration::from_millis(millis),
        ..gateway_config()
    }
}

/// The error object of an answer with `status`.
fn error(answer: &str, status: u16) -> Value {
    assert!(
        answer.starts_with(&format!("HTTP/1.1 {status} ")),
        "{answer}"
    );
    let lower = answer.to_lowercase();
    for internal in ["tokenmeter", "vllm"] {
        assert!(!lower.contains(internal), "leaks {internal:?}: {answer}");
    }
    let body: Value = serde_json::from_str(&body_of(answer)).expect("JSON");
    body["error"].clone()
}

#[tokio::test]
async fn records_source_ip_once_and_answers_503_without_a_directory() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let policy = plan_policy();
    let host = HttpUrl::try_from("http://127.0.0.1:9".to_owned()).expect("valid URL");
    let app = Arc::new(Gateway {
        clients: ClientRegistry::new(),
        identity: NoDirectory,
        vllm: HttpVllm::new(&host, "token").expect("usable"),
        broker: broker(&policy, broker_config(), None),
        config: gateway_config(),
    });
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(gateway::serve(listener, Arc::clone(&app), async {
        let _ = stopped.await;
    }));

    for head in [
        "POST /v1/chat/completions HTTP/1.1",
        "POST /v1/completions HTTP/1.1",
        "GET /v1/models HTTP/1.1",
    ] {
        let answer = Agent::send(addr, Ipv4Addr::LOCALHOST, head, WHOLE)
            .await
            .read()
            .await;
        let error = error(&answer, 503);
        assert!(answer.contains("application/json"), "{head}: {answer}");
        let message = error["message"].as_str().expect("a message");
        assert!(
            message.contains("temporarily unavailable"),
            "{head}: {message}"
        );
    }
    assert_eq!(app.clients.ips(), [IpAddr::V4(Ipv4Addr::LOCALHOST)]);

    stop.send(()).expect("server still running");
    server
        .await
        .expect("server task")
        .expect("server exits cleanly");
}

/// Spec section 1.3.
#[tokio::test]
async fn a_streamed_answer_passes_unchanged() {
    let mut setup = Setup::new(gateway_config()).await;
    let head = "POST /v1/chat/completions?x=1 HTTP/1.1\r\nAuthorization: Bearer theirs\r\n\
                X-Request-Id: agent-7\r\nX-Data-Parallel-Rank: 3\r\nX-Custom: kept";
    let agent = Agent::send(setup.gateway, ALON, head, STREAM).await;

    let request = setup.endpoint.receive().await;
    assert_eq!(request.parts.uri, "/v1/chat/completions?x=1");
    assert_eq!(request.body, STREAM);
    assert_eq!(
        request.header("authorization"),
        Some("Bearer endpoint-token")
    );
    assert_eq!(request.header("host"), Some("model.example"));
    assert_eq!(request.header("x-custom"), Some("kept"));
    assert_eq!(request.header("x-data-parallel-rank"), None);
    let id = request.wire_id();
    assert_eq!(
        request.header("x-request-id"),
        Some(format!("agent-7-{id}").as_str())
    );
    setup
        .plugin
        .until("the same request has a rule", |p| p.rules.contains_key(&id))
        .await;

    let stream = request.stream();
    for chunk in [
        ROLE,
        ": keep-alive\n\n",
        HI,
        "data: {\"odd\": [1,\n",
        "2]}\n\n",
        DONE,
    ] {
        stream.send(chunk);
    }
    drop(stream);
    let answer = agent.read().await;
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(
        answer.contains("content-type: text/event-stream; charset=utf-8"),
        "{answer}"
    );
    assert!(answer.contains("x-from-endpoint: yes"), "{answer}");
    let expected = [
        ROLE,
        ": keep-alive\n\n",
        HI,
        "data: {\"odd\": [1,\n2]}\n\n",
        DONE,
    ]
    .concat();
    assert_eq!(body_of(&answer), expected);
    setup.is_idle().await;
}

#[tokio::test]
async fn nothing_is_sent_before_the_first_token() {
    let mut setup = Setup::new(gateway_config()).await;
    let mut agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let stream = setup.endpoint.receive().await.stream();
    stream.send(ROLE);
    stream.send(": keep-alive\n\n");
    agent.hears_nothing().await;
    stream.send(HI);
    let start = agent.read_until("Hi").await;
    assert!(start.starts_with("HTTP/1.1 200 OK"), "{start}");
    assert!(start.contains(ROLE), "{start}");

    // The engine's report counts as well, when the text itself is late.
    let mut agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let request = setup.endpoint.receive().await;
    let id = request.wire_id();
    let late = request.stream();
    late.send(ROLE);
    agent.hears_nothing().await;
    setup.plugin.event("first_token", &id).await;
    agent.read_until("assistant").await;
}

/// Spec section 1.2: one deadline over the lookup, the queue and the wait
/// for the first token.
#[tokio::test]
async fn the_deadline_covers_every_stage() {
    // The lookup.
    let policy = plan_policy();
    let idle = broker(&policy, broker_config(), None);
    let mut endpoint = MockVllm::start().await;
    let slow = FakeDirectory {
        delay: Duration::from_secs(60),
    };
    let gateway = serve_gateway(&idle, slow, endpoint.address, deadline(200)).await;
    let answer = Agent::chat(gateway, ALON, STREAM).await.read().await;
    assert_eq!(error(&answer, 504)["type"], "timeout");

    // The queue: no plugin is connected.
    let directory = FakeDirectory::default();
    let gateway = serve_gateway(&idle, directory, endpoint.address, deadline(200)).await;
    let answer = Agent::chat(gateway, ALON, STREAM).await.read().await;
    error(&answer, 504);
    assert_eq!(idle.status().waiting, 0);
    endpoint.stays_idle().await;

    // An endpoint that does not answer, and one that only announces.
    let mut setup = Setup::new(deadline(300)).await;
    let agent = Agent::chat(setup.gateway, ALON, WHOLE).await;
    let request = setup.endpoint.receive().await;
    error(&agent.read().await, 504);
    request.cancelled().await;

    let agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let stream = setup.endpoint.receive().await.stream();
    stream.send(ROLE);
    stream.send(": keep-alive\n\n");
    error(&agent.read().await, 504);
    stream.cancelled().await;
}

#[tokio::test]
async fn the_first_token_stops_the_deadline() {
    let mut setup = Setup::new(deadline(300)).await;
    let mut streaming = Agent::chat(setup.gateway, ALON, STREAM).await;
    let stream = setup.endpoint.receive().await.stream();
    stream.send(HI);
    streaming.read_until("Hi").await;

    let whole = Agent::chat(setup.gateway, TALYA, WHOLE).await;
    let request = setup.endpoint.receive().await;
    setup.plugin.event("first_token", &request.wire_id()).await;

    tokio::time::sleep(Duration::from_millis(500)).await;
    stream.send(DONE);
    streaming.read_until("[DONE]").await;
    request.answer(200, "application/json", "{\"late\":true}");
    let answer = whole.read().await;
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert_eq!(body_of(&answer), "{\"late\":true}");
}

#[tokio::test]
async fn a_disconnect_cancels_at_every_stage() {
    // In the queue.
    let policy = plan_policy();
    let idle = broker(&policy, broker_config(), None);
    let directory = FakeDirectory::default();
    let nowhere = MockVllm::start().await.address;
    let gateway = serve_gateway(&idle, directory, nowhere, gateway_config()).await;
    let agent = Agent::chat(gateway, ALON, STREAM).await;
    eventually("it is queued", || idle.status().waiting == 1).await;
    drop(agent);
    eventually("it left the queue", || idle.status().waiting == 0).await;

    // Before the answer, and in the middle of it.
    let mut setup = Setup::new(gateway_config()).await;
    let agent = Agent::chat(setup.gateway, ALON, WHOLE).await;
    let request = setup.endpoint.receive().await;
    let first = request.wire_id();
    drop(agent);
    request.cancelled().await;

    let mut agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let request = setup.endpoint.receive().await;
    let second = request.wire_id();
    let stream = request.stream();
    stream.send(HI);
    agent.read_until("Hi").await;
    drop(agent);
    stream.cancelled().await;

    // The engine confirms, and only then the positions are free.
    for id in [&first, &second] {
        setup.plugin.added(id, 100).await;
    }
    assert_eq!(setup.broker.status().running, 2);
    for id in [&first, &second] {
        setup.plugin.event("finished", id).await;
    }
    setup.is_idle().await;
}

#[tokio::test]
async fn unknown_addresses_are_refused() {
    let mut setup = Setup::new(gateway_config()).await;
    let stranger = Ipv4Addr::new(127, 0, 0, 99);
    let answer = Agent::chat(setup.gateway, stranger, WHOLE)
        .await
        .read()
        .await;
    assert_eq!(error(&answer, 403)["type"], "permission_denied");
    let answer = Agent::send(setup.gateway, stranger, "GET /v1/models HTTP/1.1", "").await;
    error(&answer.read().await, 403);
    setup.endpoint.stays_idle().await;

    let agent = Agent::send(setup.gateway, stranger, "GET /health HTTP/1.1", "").await;
    setup.endpoint.receive().await.answer(200, "text/plain", "");
    assert!(agent.read().await.starts_with("HTTP/1.1 200 OK"));
}

#[tokio::test]
async fn requests_without_generation_need_no_position() {
    let policy = plan_policy();
    let broker = broker(&policy, broker_config(), None);
    let mut endpoint = MockVllm::start().await;
    let directory = FakeDirectory::default();
    let gateway = serve_gateway(&broker, directory, endpoint.address, gateway_config()).await;
    let agent = Agent::send(gateway, ALON, "GET /v1/models HTTP/1.1", "").await;
    let request = endpoint.receive().await;
    assert_eq!(
        request.header("authorization"),
        Some("Bearer endpoint-token")
    );
    request.answer(200, "application/json", "{\"data\":[]}");
    assert_eq!(body_of(&agent.read().await), "{\"data\":[]}");

    for head in [
        "GET /metrics HTTP/1.1",
        "POST /v1/load_lora_adapter HTTP/1.1",
    ] {
        error(
            &Agent::send(gateway, ALON, head, "{}").await.read().await,
            404,
        );
    }
    endpoint.stays_idle().await;
}

#[tokio::test]
async fn the_endpoints_own_errors_pass_unchanged() {
    let mut setup = Setup::new(gateway_config()).await;
    let agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let body = "{\"error\":{\"message\":\"bad\",\"code\":400}}";
    setup
        .endpoint
        .receive()
        .await
        .answer(400, "application/json", body);
    let answer = agent.read().await;
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    assert_eq!(body_of(&answer), body);
    setup.is_idle().await;
}

#[tokio::test]
async fn an_unreachable_endpoint_is_reported_as_unavailable() {
    let policy = plan_policy();
    let broker = broker(&policy, broker_config(), None);
    let _plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let address = closed.local_addr().expect("address");
    drop(closed);
    let directory = FakeDirectory::default();
    let gateway = serve_gateway(&broker, directory, address, gateway_config()).await;
    let answer = Agent::chat(gateway, ALON, WHOLE).await.read().await;
    error(&answer, 503);
}

#[tokio::test]
async fn an_oversized_body_is_refused() {
    let mut setup = Setup::new(GatewayConfig {
        max_body: 100,
        ..gateway_config()
    })
    .await;
    let answer = Agent::chat(setup.gateway, ALON, &"x".repeat(101)).await;
    error(&answer.read().await, 413);
    setup.endpoint.stays_idle().await;
}

/// The plan's context limit, in the words and form of the endpoint itself.
#[tokio::test]
async fn a_large_context_gets_the_endpoints_own_error_while_memory_is_starved() {
    let mut setup = Setup::new(gateway_config()).await;
    let _eve = Agent::chat(setup.gateway, EVE, WHOLE).await;
    let eve = setup.endpoint.receive().await;
    setup.plugin.event("moved_out", &eve.wire_id()).await;
    setup.plugin.event("brought_back", &eve.wire_id()).await;

    let agent = Agent::chat(setup.gateway, ALON, STREAM).await;
    let request = setup.endpoint.receive().await;
    setup.plugin.added(&request.wire_id(), 250_000).await;
    let answer = error(&agent.read().await, 400);
    assert_eq!(answer["type"], "BadRequestError");
    assert_eq!(answer["param"], "input_tokens");
    assert_eq!(answer["code"], 400);
    let message = answer["message"].as_str().expect("a message");
    assert!(
        message.starts_with(
            "This model's maximum context length is 200000 tokens. However, your prompt \
             contains 250000 input tokens"
        ),
        "{message}"
    );
    request.cancelled().await;

    let head = "POST /v1/messages HTTP/1.1";
    let agent = Agent::send(setup.gateway, ALON, head, STREAM).await;
    let request = setup.endpoint.receive().await;
    setup.plugin.added(&request.wire_id(), 250_000).await;
    let answer = agent.read().await;
    assert_eq!(error(&answer, 400)["type"], "invalid_request_error");
    assert!(body_of(&answer).contains("\"type\":\"error\""), "{answer}");

    // A compact request passes, with a limited output.
    let ask = json!({"messages": [
        {"role": "user", "content": "Summarize, so that we can continue."},
    ]});
    let agent = Agent::chat(setup.gateway, ALON, &ask.to_string()).await;
    let request = setup.endpoint.receive().await;
    let id = request.wire_id();
    setup.plugin.added(&id, 250_000).await;
    setup
        .plugin
        .until("its output is limited", |p| {
            p.rules
                .get(&id)
                .is_some_and(|r| r["max_output_tokens"] == 20_000)
        })
        .await;
    request.answer(200, "application/json", "{}");
    assert!(agent.read().await.starts_with("HTTP/1.1 200 OK"));
}

#[tokio::test]
async fn the_responses_api_gets_its_id_in_the_body() {
    let mut setup = Setup::new(gateway_config()).await;
    let head = "POST /v1/responses HTTP/1.1";
    let agent = Agent::send(setup.gateway, ALON, head, "{\"input\":\"hi\"}").await;
    let request = setup.endpoint.receive().await;
    let id = request.wire_id();
    let body: Value = serde_json::from_slice(&request.body).expect("JSON");
    assert_eq!(
        body,
        json!({"input": "hi", "request_id": format!("resp_{id}")})
    );
    request.answer(200, "application/json", "{}");
    agent.read().await;
    setup.is_idle().await;

    // In the background the engine goes on after the answer.
    let ask = "{\"input\":\"hi\",\"background\":true}";
    let agent = Agent::send(setup.gateway, ALON, head, ask).await;
    let request = setup.endpoint.receive().await;
    let id = request.wire_id();
    setup.plugin.added(&id, 10).await;
    request.answer(200, "application/json", "{\"status\":\"queued\"}");
    agent.read().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(setup.broker.status().running, 1);
    setup.plugin.event("finished", &id).await;
    setup.is_idle().await;
}

#[tokio::test]
async fn the_broker_chooses_the_replica() {
    let mut setup = Setup::new(gateway_config()).await;
    let _second = FakePlugin::connect(&setup.broker, hello(1, "b")).await;
    let _one = Agent::chat(setup.gateway, ALON, WHOLE).await;
    let first = setup.endpoint.receive().await;
    let _two = Agent::chat(setup.gateway, ALON, WHOLE).await;
    let second = setup.endpoint.receive().await;
    assert_eq!(first.header("x-data-parallel-rank"), Some("0"));
    assert_eq!(second.header("x-data-parallel-rank"), Some("1"));
}
