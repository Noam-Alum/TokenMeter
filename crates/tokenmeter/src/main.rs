//! `tokenmeter` service entry point.

mod cli;

use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use tokenmeter::{ClientRegistry, gateway};
use tokenmeter_config::{Policy, Settings};
use tokio::net::TcpListener;
use tracing::level_filters::LevelFilter;

use crate::cli::Cli;

/// Invalid configuration. The systemd unit sets `RestartPreventExitStatus=2`
/// so a bad config does not cause a restart loop.
const EXIT_CONFIG: u8 = 2;

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Under systemd, stdout is appended to /var/log/tokenmeter/tokenmeter.log,
    // so colour codes are only emitted for an interactive terminal.
    tracing_subscriber::fmt()
        .with_max_level(LevelFilter::from(cli.log_level))
        .with_ansi(io::stdout().is_terminal())
        .init();

    let settings = match Settings::load(&cli.config) {
        Ok(settings) => settings,
        Err(err) => return config_error(&err),
    };
    let policy = match Policy::load(&settings.groups.path) {
        Ok(policy) => policy,
        Err(err) => return config_error(&err),
    };
    tracing::info!(
        config = %cli.config.display(),
        groups = policy.groups().len(),
        "configuration loaded"
    );

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "cannot start async runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&settings)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "gateway stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: &Settings) -> io::Result<()> {
    let listen = settings.server.listen;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {listen}: {err}")))?;
    tracing::info!(%listen, "gateway listening");
    gateway::serve(listener, Arc::new(ClientRegistry::new()), shutdown_signal()).await
}

fn config_error(err: &dyn std::error::Error) -> ExitCode {
    tracing::error!(error = %err, "invalid configuration");
    ExitCode::from(EXIT_CONFIG)
}

/// Completes on Ctrl-C or, on Unix, SIGTERM (sent by `systemctl stop`).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "cannot listen for Ctrl-C");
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
                tracing::error!(error = %err, "cannot listen for SIGTERM");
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
