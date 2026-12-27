//! The requests of a benchmark and the counting of their tokens.

use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, Response, Uri, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{BenchmarkError, BenchmarkPlan};
use crate::events::EventData;
use crate::scheduler::{Broker, Submission};
use crate::vllm::{Vllm, address};

const TOKENIZE: &str = "/tokenize";
const COMPLETIONS: &str = "/v1/completions";

/// Most bytes read of an answer that is not a stream.
const ANSWER_LIMIT: usize = 16 << 20;

/// Counts the output of all requests.
#[derive(Debug, Clone)]
pub(super) struct Meter(Arc<Mutex<Reading>>);

/// What was counted until one moment.
#[derive(Debug, Clone, Copy)]
pub(super) struct Reading {
    pub(super) at: Instant,
    /// Output tokens.
    pub(super) tokens: u64,
    /// Output tokens without the first of each request, which ends a wait
    /// instead of a decode step.
    pub(super) following: u64,
    /// Seconds spent generating, added up over the requests.
    pub(super) busy: f64,
    generating: u32,
}

impl Default for Meter {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Reading {
            at: Instant::now(),
            tokens: 0,
            following: 0,
            busy: 0.0,
            generating: 0,
        })))
    }
}

impl Meter {
    /// The counts up to now.
    pub(super) fn read(&self) -> Reading {
        self.change(|_| {})
    }

    fn change(&self, change: impl FnOnce(&mut Reading)) -> Reading {
        let mut reading = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        reading.busy += (now - reading.at).as_secs_f64() * f64::from(reading.generating);
        reading.at = now;
        change(&mut reading);
        *reading
    }
}

/// Counts one request, which generates until this is dropped.
struct Generating<'a>(&'a Meter);

impl<'a> Generating<'a> {
    fn start(meter: &'a Meter, tokens: u64) -> Self {
        meter.change(|reading| {
            reading.generating += 1;
            reading.tokens += tokens;
        });
        Self(meter)
    }

    fn add(&self, tokens: u64) {
        self.0.change(|reading| {
            reading.tokens += tokens;
            reading.following += tokens;
        });
    }
}

impl Drop for Generating<'_> {
    fn drop(&mut self) {
        self.0.change(|reading| reading.generating -= 1);
    }
}

/// Makes the benchmark's requests.
#[derive(Debug)]
pub(super) struct Load<V> {
    vllm: Arc<V>,
    broker: Arc<Broker>,
    /// The tokens of the configured prompt.
    prompt: Vec<u32>,
    context_tokens: usize,
    max_tokens: u32,
    /// Prompt size of the last request.
    prompt_tokens: AtomicU64,
}

impl<V: Vllm> Load<V> {
    pub(super) async fn prepare(
        vllm: Arc<V>,
        broker: Arc<Broker>,
        plan: &BenchmarkPlan,
    ) -> Result<Self, BenchmarkError> {
        let prompt = tokenize(&*vllm, &plan.prompt).await?;
        Ok(Self {
            vllm,
            broker,
            prompt,
            context_tokens: usize::try_from(plan.context_tokens).unwrap_or(usize::MAX),
            max_tokens: plan.max_tokens,
            prompt_tokens: AtomicU64::new(0),
        })
    }

    pub(super) fn prompt_tokens(&self) -> u64 {
        self.prompt_tokens.load(Ordering::Relaxed)
    }

    /// Runs one request after the other until dropped or until one fails.
    /// Reports through `answering` when the first one generates.
    pub(super) async fn keep_running(
        self: Arc<Self>,
        meter: Meter,
        answering: oneshot::Sender<()>,
    ) -> Result<Infallible, BenchmarkError> {
        let mut answering = Some(answering);
        loop {
            self.request(&meter, &mut answering).await?;
        }
    }

    async fn request(
        &self,
        meter: &Meter,
        answering: &mut Option<oneshot::Sender<()>>,
    ) -> Result<(), BenchmarkError> {
        let ticket = self.broker.submit(Submission {
            user: "benchmark".to_owned(),
            sequences: 1,
            compact: false,
        });
        let rank = ticket.started().await.rank;
        let prompt = self.prompt(ticket.wire_id()).await?;
        self.prompt_tokens
            .store(prompt.len() as u64, Ordering::Relaxed);
        let mut request = post(
            COMPLETIONS,
            &json!({
                "prompt": prompt,
                "max_tokens": self.max_tokens,
                "ignore_eos": true,
                "temperature": 0,
                "stream": true,
                "stream_options": {"include_usage": true, "continuous_usage_stats": true},
            }),
        );
        address(request.headers_mut(), ticket.wire_id(), rank);
        let mut answer = accepted(COMPLETIONS, self.vllm.send(request).await?)
            .await?
            .into_body();

        let mut events = EventData::default();
        let mut generating: Option<Generating<'_>> = None;
        let mut counted = 0;
        while let Some(frame) = answer.frame().await {
            let Ok(chunk) = frame?.into_data() else {
                continue;
            };
            let total = events.read(&chunk).iter().try_fold(counted, |most, data| {
                Ok::<_, BenchmarkError>(most.max(completion_tokens(data)?))
            })?;
            if total == counted {
                continue;
            }
            match &generating {
                Some(generating) => generating.add(total - counted),
                None => {
                    generating = Some(Generating::start(meter, total));
                    if let Some(answering) = answering.take() {
                        // Nobody waits any more when the run is over.
                        let _ = answering.send(());
                    }
                }
            }
            counted = total;
        }
        ticket.complete();
        if counted == 0 {
            return Err(unexpected(COMPLETIONS, "no tokens were generated"));
        }
        Ok(())
    }

    /// The prompt of one request, as tokens. It starts with the request's own
    /// id, so that no request finds its context in the prefix cache.
    async fn prompt(&self, id: &str) -> Result<Vec<u32>, BenchmarkError> {
        let mut tokens = tokenize(&*self.vllm, id).await?;
        let length = match self.context_tokens {
            0 => tokens.len() + self.prompt.len(),
            wanted => wanted,
        };
        let missing = length.saturating_sub(tokens.len());
        tokens.extend(self.prompt.iter().cycle().take(missing));
        tokens.truncate(length);
        Ok(tokens)
    }
}

async fn tokenize(vllm: &impl Vllm, text: &str) -> Result<Vec<u32>, BenchmarkError> {
    let answer = vllm.send(post(TOKENIZE, &json!({"prompt": text}))).await?;
    let body = accepted(TOKENIZE, answer).await?.into_body();
    let body = to_bytes(body, ANSWER_LIMIT).await?;
    let tokens = serde_json::from_slice::<Value>(&body)
        .and_then(|mut answer| serde_json::from_value::<Vec<u32>>(answer["tokens"].take()))
        .map_err(|err| unexpected(TOKENIZE, &err.to_string()))?;
    if tokens.is_empty() {
        return Err(unexpected(TOKENIZE, "no tokens"));
    }
    Ok(tokens)
}

fn post(path: &'static str, body: &Value) -> Request<Body> {
    let mut request = Request::new(Body::from(body.to_string()));
    *request.method_mut() = Method::POST;
    *request.uri_mut() = Uri::from_static(path);
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    request
}

/// Turns an error status into an error with the endpoint's explanation.
async fn accepted(
    path: &'static str,
    answer: Response<Body>,
) -> Result<Response<Body>, BenchmarkError> {
    if answer.status().is_success() {
        return Ok(answer);
    }
    let status = answer.status().as_u16();
    let body = to_bytes(answer.into_body(), ANSWER_LIMIT).await?;
    let text = String::from_utf8_lossy(&body);
    Err(BenchmarkError::Refused {
        path,
        status,
        // On one line, for the log.
        message: text.split_whitespace().collect::<Vec<_>>().join(" "),
    })
}

/// Output so far, as an event tells it; 0 when it does not.
fn completion_tokens(data: &[u8]) -> Result<u64, BenchmarkError> {
    let Ok(event) = serde_json::from_slice::<Value>(data) else {
        // `[DONE]`
        return Ok(0);
    };
    if let Some(message) = event["error"]["message"].as_str() {
        return Err(unexpected(COMPLETIONS, message));
    }
    Ok(event["usage"]["completion_tokens"].as_u64().unwrap_or(0))
}

fn unexpected(path: &'static str, message: &str) -> BenchmarkError {
    BenchmarkError::Unexpected {
        path,
        message: message.to_owned(),
    }
}
