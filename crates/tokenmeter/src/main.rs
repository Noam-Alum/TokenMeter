//! `tokenmeter` service entry point.

mod cli;
mod logging;

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use secrecy::ExposeSecret;
use tokenmeter::benchmark::{self, BenchmarkPlan, Speed, load_speeds};
use tokenmeter::identity::NoDirectory;
use tokenmeter::scheduler::{Benchmarked, Broker, BrokerConfig, link};
use tokenmeter::vllm::HttpVllm;
use tokenmeter::{
    ActivePolicy, ClientRegistry, Gateway, GatewayConfig, active_policy, gateway,
    log_policy_warnings, policy_report, status,
};
use tokenmeter_config::Settings;
use tokio::net::TcpListener;
use tracing::level_filters::LevelFilter;

use crate::cli::{Cli, Command};

/// How long policy files must stay unchanged before a reload, so an
/// editor's write-and-rename or a multi-file copy counts as one change.
const POLICY_QUIET_PERIOD: Duration = Duration::from_millis(500);

/// Invalid configuration. The systemd unit sets `RestartPreventExitStatus=2`
/// so a bad config does not cause a restart loop.
const EXIT_CONFIG: u8 = 2;

fn main() -> ExitCode {
    let cli = Cli::parse();
    logging::init(LevelFilter::from(cli.log_level));

    let settings = match Settings::load(&cli.config) {
        Ok(settings) => settings,
        Err(err) => return config_error(&err),
    };
    let policy = match ActivePolicy::load(&settings.groups.path) {
        Ok(policy) => Arc::new(policy),
        Err(err) => return config_error(&err),
    };
    let vllm = match HttpVllm::new(&settings.vllm.host, settings.vllm.token.expose_secret()) {
        Ok(vllm) => vllm,
        Err(err) => return config_error(&err),
    };
    // Before the old table is read: it may be the reason for a new one.
    if let Some(Command::Benchmark { runs }) = cli.command {
        return run(benchmark(&settings, policy, vllm, runs.into()));
    }
    let max_active = settings.scheduler.max_active.get();
    let benchmark = match load_speeds(&settings.scheduler.benchmark, max_active) {
        Ok(benchmark) => benchmark,
        Err(err) => return config_error(&err),
    };
    if cli.command == Some(Command::Check) {
        let bounds = BrokerConfig::new(&settings.scheduler).bounds;
        print!(
            "{}",
            policy_report(
                &policy.current(),
                benchmark.as_ref().map(|b| &b.speeds),
                bounds
            )
        );
        return ExitCode::SUCCESS;
    }
    let groups = policy.current().groups().len();
    tracing::info!(
        config = %cli.config.display(),
        groups,
        "configuration loaded from {} ({groups} groups)",
        cli.config.display()
    );

    run(serve(&settings, policy, benchmark, vllm))
}

/// Runs `work` to its end and reports how it went.
fn run(work: impl Future<Output = Result<(), Box<dyn Error>>>) -> ExitCode {
    let result = tokio::runtime::Runtime::new()
        .map_err(Into::into)
        .and_then(|runtime| runtime.block_on(work));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "stopped: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Measures the server and saves the table.
async fn benchmark(
    settings: &Settings,
    policy: Arc<ActivePolicy>,
    vllm: HttpVllm,
    runs: u32,
) -> Result<(), Box<dyn Error>> {
    let config = benchmark::broker_config(BrokerConfig::new(&settings.scheduler));
    let broker = Broker::new(policy, config, None);
    tokio::spawn(Arc::clone(&broker).run());
    tokio::spawn(listen_for_plugins(settings, &broker)?);

    let plan = BenchmarkPlan::new(settings, runs);
    let table = benchmark::measure(Arc::new(vllm), broker, &plan, |run, speed| {
        let Speed {
            running,
            request_tps,
            total_tps,
        } = *speed;
        tracing::info!(
            run,
            running,
            request_tps,
            total_tps,
            "run {run} of {runs}, {running} running: {request_tps:.1} tokens per second each, \
             {total_tps:.1} in total"
        );
    });
    let table = tokio::select! {
        table = table => table?,
        () = shutdown_signal() => return Err("interrupted, nothing was saved".into()),
    };
    let path = &settings.scheduler.benchmark;
    table.save(path)?;
    let most = table.speed.len();
    let path = path.display();
    tracing::info!(
        %path, most,
        "saved {path}: at most {most} requests fit in memory, so scheduler.max_active may be \
         up to {most}; start the service to use the table"
    );
    Ok(())
}

/// Binds the plugins' socket and returns the task that serves it.
fn listen_for_plugins(
    settings: &Settings,
    broker: &Arc<Broker>,
) -> io::Result<impl Future<Output = ()> + use<>> {
    let socket = settings.scheduler.socket.display();
    let listener = link::bind(&settings.scheduler.socket)
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {socket}: {err}")))?;
    tracing::info!(%socket, "waiting for the scheduler plugin on {socket}");
    Ok(link::serve(listener, Arc::clone(broker)))
}

async fn serve(
    settings: &Settings,
    policy: Arc<ActivePolicy>,
    benchmark: Option<Benchmarked>,
    vllm: HttpVllm,
) -> Result<(), Box<dyn Error>> {
    let dir = policy.dir().display().to_string();
    match active_policy::watch(Arc::clone(&policy), POLICY_QUIET_PERIOD) {
        Ok(_watcher) => tracing::info!(%dir, "watching {dir} for policy changes"),
        Err(err) => tracing::warn!(
            error = %err,
            "cannot watch {dir} for policy changes, reload with SIGHUP instead: {err}"
        ),
    }
    reload_on_sighup(Arc::clone(&policy));

    let config = BrokerConfig::new(&settings.scheduler);
    tokio::spawn(log_policy_warnings(
        policy.subscribe(),
        benchmark.as_ref().map(|b| b.speeds.clone()),
        config.bounds,
    ));
    let broker = Broker::new(policy, config, benchmark);
    tokio::spawn(Arc::clone(&broker).run());
    tokio::spawn(listen_for_plugins(settings, &broker)?);

    if let Some(address) = settings.server.status_listen {
        let listener = listen(address).await?;
        tracing::info!(%address, "BAND data at http://{address}/band");
        let broker = Arc::clone(&broker);
        tokio::spawn(async move {
            if let Err(err) = status::serve(listener, broker).await {
                tracing::error!(error = %err, "BAND data is no longer served: {err}");
            }
        });
    }

    let address = settings.server.listen;
    let listener = listen(address).await?;
    tracing::info!(listen = %address, "gateway listening on {address}");
    tracing::warn!(
        "this version cannot look up users at the Domain Controller yet; \
         every request is answered as unavailable"
    );
    let gateway = Gateway {
        clients: ClientRegistry::new(),
        identity: NoDirectory,
        vllm,
        broker,
        config: GatewayConfig::new(settings),
    };
    gateway::serve(listener, Arc::new(gateway), shutdown_signal()).await?;
    Ok(())
}

async fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {address}: {err}")))
}

fn config_error(err: &dyn Error) -> ExitCode {
    tracing::error!(error = %err, "invalid configuration: {err}");
    ExitCode::from(EXIT_CONFIG)
}

/// Reloads the policy on `SIGHUP` (`systemctl reload tokenmeter`).
fn reload_on_sighup(policy: Arc<ActivePolicy>) {
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::hangup()) {
            Ok(mut hangups) => {
                while hangups.recv().await.is_some() {
                    policy.reload_and_log("SIGHUP").await;
                }
            }
            Err(err) => tracing::warn!(error = %err, "cannot listen for SIGHUP: {err}"),
        }
    });
    #[cfg(not(unix))]
    drop(policy);
}

/// Completes on Ctrl-C or, on Unix, SIGTERM (sent by `systemctl stop`).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "cannot listen for Ctrl-C: {err}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "cannot listen for SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}
