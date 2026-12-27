//! Measuring what the server can do.
//!
//! The benchmark takes the place of the service: it starts its requests
//! through a [`Broker`] of its own, so the scheduler plugin must be connected
//! to it and the service must be stopped.

mod load;
mod table;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use tokenmeter_allocator::ActiveBounds;
use tokenmeter_config::Settings;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use self::load::{Load, Meter, Reading};
pub use self::table::{BenchmarkTable, Speed, TableError, load_speeds};
use crate::scheduler::{Broker, BrokerConfig};
use crate::vllm::{Vllm, VllmError};

/// How long to wait for further data-parallel ranks after one connected.
const RANKS_SETTLE: Duration = Duration::from_secs(5);

/// How often the engine's state is looked at.
const POLL: Duration = Duration::from_millis(100);

/// How long the engine may take to confirm that all requests are gone.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// What the benchmark sends.
#[derive(Debug, Clone)]
pub struct BenchmarkPlan {
    /// Text the requests are made of.
    pub prompt: String,
    /// Prompt size of each request in tokens; 0 sends `prompt` once.
    pub context_tokens: u32,
    /// Output of each request in tokens. A finished one is replaced.
    pub max_tokens: u32,
    /// How long each number of running requests is measured.
    pub measure: Duration,
    /// How long a request may take to its first token.
    pub first_token: Duration,
    /// Repetitions; with more than one the table holds the median.
    pub runs: u32,
}

impl BenchmarkPlan {
    /// The plan `config.toml` describes.
    pub fn new(settings: &Settings, runs: u32) -> Self {
        Self {
            prompt: settings.probe.prompt.to_string(),
            context_tokens: settings.probe.context_tokens,
            max_tokens: settings.probe.max_tokens.get(),
            measure: Duration::from_secs(settings.probe.measure_secs.get()),
            first_token: Duration::from_secs(settings.server.first_token_secs.get()),
            runs,
        }
    }
}

/// Why there is no benchmark table.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BenchmarkError {
    /// The endpoint cannot be reached.
    #[error(transparent)]
    Endpoint(#[from] VllmError),
    /// The endpoint broke off an answer.
    #[error("the answer broke off: {0}")]
    Broken(#[from] axum::Error),
    /// The endpoint refused a request.
    #[error("the inference endpoint answered {status} to {path}: {message}")]
    Refused {
        /// Where the request went.
        path: &'static str,
        /// The HTTP status.
        status: u16,
        /// The start of the answer.
        message: String,
    },
    /// The endpoint's answer is not what vLLM sends.
    #[error("unexpected answer to {path}: {message}")]
    Unexpected {
        /// Where the request went.
        path: &'static str,
        /// What is wrong with it.
        message: String,
    },
    /// The plugin's connection ended.
    #[error("the connection to the scheduler plugin was lost")]
    PluginLost,
    /// A request produced nothing, although memory was not full.
    #[error("request {0} produced no token in time")]
    NoToken(u32),
    /// Requests of an earlier run did not go away.
    #[error("the engine did not end the requests of the last run")]
    NotDrained,
    /// Not even one request fits.
    #[error("a single benchmark request does not fit in GPU memory")]
    NothingFits,
}

/// Changes the configuration for serving agents into the one a benchmark
/// needs: everything runs at once, until the engine itself is out of memory.
pub fn broker_config(service: BrokerConfig) -> BrokerConfig {
    BrokerConfig {
        bounds: ActiveBounds {
            min: 1,
            max: u32::MAX,
        },
        context_limit: None,
        watches_memory: false,
        ..service
    }
}

/// Measures the speed at 1 running request, then 2, and so on until GPU
/// memory is full. Calls `progress` with the run and each figure.
///
/// `broker` must have been made with [`broker_config`] and have no other
/// requests. Dropping the future cancels all requests.
///
/// # Errors
///
/// Returns a [`BenchmarkError`] if the measurement cannot be completed.
pub async fn measure<V: Vllm>(
    vllm: Arc<V>,
    broker: Arc<Broker>,
    plan: &BenchmarkPlan,
    mut progress: impl FnMut(u32, &Speed),
) -> Result<BenchmarkTable, BenchmarkError> {
    connected(&broker).await;
    let load = Arc::new(Load::prepare(vllm, Arc::clone(&broker), plan).await?);
    let mut runs = Vec::new();
    for run in 1..=plan.runs.max(1) {
        drained(&broker).await?;
        runs.push(one_run(&load, &broker, plan, |speed| progress(run, speed)).await?);
    }
    let speed = median(&runs);
    if speed.is_empty() {
        return Err(BenchmarkError::NothingFits);
    }
    let replicas = broker.status().replicas;
    let engine = replicas.first().ok_or(BenchmarkError::PluginLost)?;
    Ok(BenchmarkTable {
        setup: engine.setup.clone(),
        runs: plan.runs.max(1),
        measure_secs: plan.measure.as_secs(),
        prompt_tokens: load.prompt_tokens(),
        speed,
    })
}

/// Waits for the plugin of every data-parallel rank.
async fn connected(broker: &Broker) {
    let mut seen = 0;
    loop {
        let now = broker.status().replicas.len();
        if now > 0 && now == seen {
            return;
        }
        seen = now;
        sleep(if now == 0 { POLL } else { RANKS_SETTLE }).await;
    }
}

async fn drained(broker: &Broker) -> Result<(), BenchmarkError> {
    timeout(DRAIN_TIMEOUT, async {
        while broker.status().running > 0 {
            sleep(POLL).await;
        }
    })
    .await
    .map_err(|_elapsed| BenchmarkError::NotDrained)
}

async fn one_run<V: Vllm>(
    load: &Arc<Load<V>>,
    broker: &Broker,
    plan: &BenchmarkPlan,
    mut progress: impl FnMut(&Speed),
) -> Result<Vec<Speed>, BenchmarkError> {
    let status = broker.status();
    let most = status
        .replicas
        .iter()
        .map(|replica| replica.max_sequences)
        .fold(0, u32::saturating_add);
    let before = (status.moved_out_total, status.memory_waits_total);
    let meter = Meter::default();
    // Ends every request when it is dropped.
    let mut requests: JoinSet<Result<Infallible, BenchmarkError>> = JoinSet::new();
    let mut table = Vec::new();
    for running in 1..=most {
        let (answering, answers) = tokio::sync::oneshot::channel();
        requests.spawn(Arc::clone(load).keep_running(meter.clone(), answering));
        let point = async {
            let answered = timeout(plan.first_token, answers)
                .await
                .map_err(|_elapsed| BenchmarkError::NoToken(running))?;
            if answered.is_err() {
                // The request has failed; `requests` tells why.
                std::future::pending::<()>().await;
            }
            let start = meter.read();
            sleep(plan.measure).await;
            Ok::<_, BenchmarkError>(speed(running, start, meter.read()))
        };
        let memory_full = async {
            loop {
                let status = broker.status();
                if (status.moved_out_total, status.memory_waits_total) != before {
                    return Ok(());
                }
                if status.replicas.iter().any(|replica| !replica.connected) {
                    return Err(BenchmarkError::PluginLost);
                }
                sleep(POLL).await;
            }
        };
        let measured = tokio::select! {
            measured = point => measured?,
            full = memory_full => {
                full?;
                return Ok(table);
            }
            Some(ended) = requests.join_next() => match ended {
                Ok(Ok(never)) => match never {},
                Ok(Err(err)) => return Err(err),
                Err(panic) => std::panic::resume_unwind(panic.into_panic()),
            },
        };
        progress(&measured);
        table.push(measured);
    }
    tracing::warn!(
        most,
        "GPU memory was not full with {most} requests, the most the engine takes; \
         start vLLM with a larger --max-num-seqs to measure further"
    );
    Ok(table)
}

fn speed(running: u32, start: Reading, end: Reading) -> Speed {
    let per_second = |tokens: u64, seconds: f64| {
        if seconds > 0.0 {
            tokens as f64 / seconds
        } else {
            0.0
        }
    };
    Speed {
        running,
        // Only while a request generates: that is what a speed level assures.
        request_tps: per_second(end.following - start.following, end.busy - start.busy),
        total_tps: per_second(end.tokens - start.tokens, (end.at - start.at).as_secs_f64()),
    }
}

/// The median figure of every count that all runs reached.
fn median(runs: &[Vec<Speed>]) -> Vec<Speed> {
    let counts = runs.iter().map(Vec::len).min().unwrap_or(0);
    let middle = |figure: &dyn Fn(&Speed) -> f64, row: usize| {
        let mut figures: Vec<f64> = runs.iter().map(|run| figure(&run[row])).collect();
        figures.sort_by(f64::total_cmp);
        figures[figures.len() / 2]
    };
    (0..counts)
        .map(|row| Speed {
            running: runs[0][row].running,
            request_tps: middle(&|speed| speed.request_tps, row),
            total_tps: middle(&|speed| speed.total_tps, row),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(rates: &[f64]) -> Vec<Speed> {
        (1..)
            .zip(rates)
            .map(|(running, rate)| Speed {
                running,
                request_tps: *rate,
                total_tps: rate * 10.0,
            })
            .collect()
    }

    #[test]
    fn the_median_covers_what_every_run_reached() {
        let runs = [
            run(&[60.0, 20.0, 9.0]),
            run(&[50.0, 40.0]),
            run(&[70.0, 30.0, 8.0]),
        ];
        assert_eq!(median(&runs), run(&[60.0, 30.0]));
        assert_eq!(median(&runs[..1]), runs[0]);
        assert_eq!(median(&[run(&[60.0]), Vec::new()]), []);
    }
}
