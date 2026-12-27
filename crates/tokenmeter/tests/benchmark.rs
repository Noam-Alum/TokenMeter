//! The benchmark against a simulated engine with known speeds, on a paused
//! clock.

mod common;

use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, Response};
use common::{broker, broker_config, hello, plan_policy};
use hyper::body::Frame;
use serde_json::{Value, json};
use tokenmeter::benchmark::{self, BenchmarkError, BenchmarkPlan, BenchmarkTable, Speed, measure};
use tokenmeter::scheduler::{Broker, link};
use tokenmeter::vllm::{Vllm, VllmError};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio::time::sleep;

/// Seconds from a request's arrival to its first token.
const PREFILL: Duration = Duration::from_millis(500);

/// One token takes this long with `running` requests.
fn step(running: usize) -> Duration {
    Duration::from_millis(20 + 2 * running as u64)
}

/// The engine and its plugin.
#[derive(Debug)]
struct Engine {
    /// Requests that fit in memory.
    fits: usize,
    state: Mutex<State>,
    freed: Notify,
    events: mpsc::UnboundedSender<Value>,
}

#[derive(Debug, Default)]
struct State {
    running: usize,
    most: usize,
    prompts: Vec<Vec<u32>>,
    refuses: bool,
    /// Reports a request moved out of memory instead of a waiting one.
    moves_out: bool,
}

/// A request the engine knows.
struct Known(Arc<Engine>, String);

impl Drop for Known {
    fn drop(&mut self) {
        self.0.report(json!({"type": "finished", "id": self.1}));
    }
}

/// A place in the engine's memory.
struct Place(Arc<Engine>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.change(|state| state.running -= 1);
        self.0.freed.notify_one();
    }
}

impl Engine {
    /// Connects the plugin side to `broker`.
    fn connect(broker: &Arc<Broker>, fits: usize, max_sequences: u32) -> Arc<Self> {
        let (events, mut outgoing) = mpsc::unbounded_channel::<Value>();
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(link::session(theirs, Arc::clone(broker)));
        let (reader, mut writer) = tokio::io::split(ours);
        let mut introduction = hello(0, "e");
        introduction["max_sequences"] = max_sequences.into();
        events.send(introduction).expect("open");
        let acknowledge = events.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let rules: Value = serde_json::from_str(&line).expect("JSON");
                let ack = json!({"type": "ack", "version": rules["version"]});
                if acknowledge.send(ack).is_err() {
                    return;
                }
            }
        });
        tokio::spawn(async move {
            while let Some(event) = outgoing.recv().await {
                if event == "hang up" {
                    return;
                }
                let line = format!("{event}\n");
                writer.write_all(line.as_bytes()).await.expect("open");
            }
        });
        Arc::new(Self {
            fits,
            state: Mutex::default(),
            freed: Notify::new(),
            events,
        })
    }

    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        change(&mut self.state.lock().expect("no panic"))
    }

    fn report(&self, event: Value) {
        // The connection may be gone.
        let _ = self.events.send(event);
    }

    fn report_memory_wait(&self, id: &str) {
        let event = if self.change(|state| state.moves_out) {
            json!({"type": "moved_out", "id": id})
        } else {
            json!({
                "type": "stats", "steps": 10, "seconds": 0.5, "active": 1,
                "memory_waits": 1, "blocks_free": 0,
            })
        };
        self.report(event);
    }

    /// Waits for memory, then for the prompt.
    async fn admit(self: &Arc<Self>, id: &str) -> Place {
        loop {
            let admitted = self.change(|state| {
                let fits = state.running < self.fits;
                state.running += usize::from(fits);
                state.most = state.most.max(state.running);
                fits
            });
            if admitted {
                let place = Place(Arc::clone(self));
                sleep(PREFILL).await;
                return place;
            }
            self.report_memory_wait(id);
            self.freed.notified().await;
        }
    }
}

/// The HTTP side of the engine.
#[derive(Debug)]
struct Endpoint(Arc<Engine>);

impl Vllm for Endpoint {
    async fn send(&self, request: Request<Body>) -> Result<Response<Body>, VllmError> {
        let (parts, body) = request.into_parts();
        let body = to_bytes(body, usize::MAX).await.expect("a body");
        let body: Value = serde_json::from_slice(&body).expect("JSON");
        if parts.uri.path() == "/tokenize" {
            // One token per character.
            let text = body["prompt"].as_str().expect("a prompt");
            let tokens: Vec<u32> = text.chars().map(u32::from).collect();
            return Ok(Response::new(Body::from(
                json!({"count": tokens.len(), "tokens": tokens}).to_string(),
            )));
        }
        assert_eq!(parts.uri.path(), "/v1/completions");
        assert_eq!(body["ignore_eos"], true);
        if self.0.change(|state| state.refuses) {
            let mut answer = Response::new(Body::from("{\n\"error\": \"too long\"}"));
            *answer.status_mut() = axum::http::StatusCode::BAD_REQUEST;
            return Ok(answer);
        }
        let prompt: Vec<u32> = serde_json::from_value(body["prompt"].clone()).expect("tokens");
        let id = parts.headers["x-request-id"].to_str().expect("text");
        let added = json!({"type": "added", "id": id, "tokens": prompt.len()});
        self.0.report(added);
        self.0.change(|state| state.prompts.push(prompt));

        let (chunks, receiver) = mpsc::channel(1);
        let engine = Arc::clone(&self.0);
        let known = Known(Arc::clone(&self.0), id.to_owned());
        let most = body["max_tokens"].as_u64().expect("a number");
        tokio::spawn(async move {
            let generate = async {
                let _place = engine.admit(&known.1).await;
                for count in 1..=most {
                    let event = json!({
                        "choices": [{"text": "x"}],
                        "usage": {"completion_tokens": count},
                    });
                    if chunks.send(format!("data: {event}\n\n")).await.is_err() {
                        return;
                    }
                    if count < most {
                        sleep(step(engine.change(|state| state.running))).await;
                    }
                }
                let _ = chunks.send("data: [DONE]\n\n".to_owned()).await;
            };
            tokio::select! {
                () = generate => {}
                () = chunks.closed() => {}
            }
        });
        Ok(Response::new(Body::new(Chunks(receiver))))
    }
}

struct Chunks(mpsc::Receiver<String>);

impl hyper::body::Body for Chunks {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|text| Ok(Frame::data(text.into()))))
    }
}

fn setup(fits: usize, max_sequences: u32) -> (Arc<Broker>, Arc<Engine>) {
    let dir = plan_policy();
    let config = benchmark::broker_config(broker_config());
    let broker = broker(&dir, config, None);
    let engine = Engine::connect(&broker, fits, max_sequences);
    (broker, engine)
}

fn plan() -> BenchmarkPlan {
    BenchmarkPlan {
        prompt: "hello ".to_owned(),
        context_tokens: 100,
        max_tokens: 1_000_000,
        measure: Duration::from_secs(30),
        first_token: Duration::from_secs(900),
        runs: 1,
    }
}

async fn run(
    broker: &Arc<Broker>,
    engine: &Arc<Engine>,
    plan: &BenchmarkPlan,
) -> (Result<BenchmarkTable, BenchmarkError>, VecDeque<(u32, u32)>) {
    let mut progress = VecDeque::new();
    let endpoint = Arc::new(Endpoint(Arc::clone(engine)));
    let result = measure(endpoint, Arc::clone(broker), plan, |run, speed| {
        progress.push_back((run, speed.running));
    })
    .await;
    (result, progress)
}

fn assert_speeds(table: &BenchmarkTable, counts: usize) {
    assert_eq!(table.speed.len(), counts, "{table:?}");
    for (
        row,
        Speed {
            running,
            request_tps,
            total_tps,
        },
    ) in table.speed.iter().enumerate()
    {
        assert_eq!(*running as usize, row + 1);
        let expected = 1.0 / step(row + 1).as_secs_f64();
        assert!((request_tps / expected - 1.0).abs() < 0.01, "{table:?}");
        let total = expected * (row + 1) as f64;
        assert!((total_tps / total - 1.0).abs() < 0.02, "{table:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn measures_every_count_until_memory_is_full() {
    let (broker, engine) = setup(5, 256);
    let (table, progress) = run(&broker, &engine, &plan()).await;
    let table = table.expect("a table");
    assert_speeds(&table, 5);
    assert_eq!(progress, [(1, 1), (1, 2), (1, 3), (1, 4), (1, 5)]);
    assert_eq!((table.runs, table.measure_secs), (1, 30));
    assert_eq!(table.prompt_tokens, 100);
    assert_eq!(table.setup["model"], "m");

    let prompts = engine.change(|state| std::mem::take(&mut state.prompts));
    for (i, prompt) in prompts.iter().enumerate() {
        assert_eq!(prompt.len(), 100);
        // A shared start would be served from the prefix cache.
        assert!(prompts[..i].iter().all(|other| other[..16] != prompt[..16]));
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_moved_out_of_memory_ends_the_run() {
    let (broker, engine) = setup(3, 256);
    engine.change(|state| state.moves_out = true);
    let (table, _) = run(&broker, &engine, &plan()).await;
    assert_speeds(&table.expect("a table"), 3);
}

#[tokio::test(start_paused = true)]
async fn finished_requests_are_replaced_without_lowering_the_speed() {
    let (broker, engine) = setup(4, 256);
    let plan = BenchmarkPlan {
        max_tokens: 100,
        ..plan()
    };
    let (table, _) = run(&broker, &engine, &plan).await;
    let table = table.expect("a table");
    assert_eq!(table.speed.len(), 4);
    let started = engine.change(|state| state.prompts.len());
    assert!(started > 20, "{started} requests");
    for speed in &table.speed {
        // Requests that wait for their first token slow nobody down here.
        let slowest = 1.0 / step(speed.running as usize).as_secs_f64();
        assert!(speed.request_tps > slowest * 0.99, "{table:?}");
        assert!(speed.total_tps < speed.request_tps * f64::from(speed.running));
    }
}

#[tokio::test(start_paused = true)]
async fn three_runs_start_from_an_empty_engine() {
    let (broker, engine) = setup(3, 256);
    let plan = BenchmarkPlan { runs: 3, ..plan() };
    let (table, progress) = run(&broker, &engine, &plan).await;
    let table = table.expect("a table");
    assert_speeds(&table, 3);
    assert_eq!(table.runs, 3);
    assert_eq!(progress.len(), 9);
    assert_eq!(engine.change(|state| state.most), 3);
}

#[tokio::test(start_paused = true)]
async fn stops_at_the_most_sequences_the_engine_takes() {
    let (broker, engine) = setup(100, 4);
    let (table, _) = run(&broker, &engine, &plan()).await;
    assert_speeds(&table.expect("a table"), 4);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_does_not_fit_leaves_no_table() {
    let (broker, engine) = setup(0, 256);
    let (table, _) = run(&broker, &engine, &plan()).await;
    assert!(matches!(table, Err(BenchmarkError::NothingFits)));
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_error_is_passed_on() {
    let (broker, engine) = setup(5, 256);
    engine.change(|state| state.refuses = true);
    let (table, _) = run(&broker, &engine, &plan()).await;
    let error = table.expect_err("refused").to_string();
    assert_eq!(
        error,
        r#"the inference endpoint answered 400 to /v1/completions: { "error": "too long"}"#
    );
}

#[tokio::test(start_paused = true)]
async fn a_lost_plugin_is_not_taken_for_full_memory() {
    let (broker, engine) = setup(50, 256);
    let events = engine.events.clone();
    tokio::spawn(async move {
        sleep(Duration::from_secs(100)).await;
        events.send("hang up".into()).expect("open");
    });
    let (table, _) = run(&broker, &engine, &plan()).await;
    assert!(
        matches!(table, Err(BenchmarkError::PluginLost)),
        "{table:?}"
    );
}
