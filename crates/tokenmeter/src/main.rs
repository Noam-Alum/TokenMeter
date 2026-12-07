//! `tokenmeter` service entry point.

mod cli;
mod logging;

use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use std::time::Duration;

use tokenmeter::{ActivePolicy, ClientRegistry, active_policy, gateway};
use tokenmeter_config::Settings;
use tokio::net::TcpListener;
use tracing::level_filters::LevelFilter;

use crate::cli::Cli;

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
    let groups = policy.current().groups().len();
    tracing::info!(
        config = %cli.config.display(),
        groups,
        "configuration loaded from {} ({groups} groups)",
        cli.config.display()
    );

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "cannot start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&settings, policy)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "gateway stopped: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: &Settings, policy: Arc<ActivePolicy>) -> io::Result<()> {
    let dir = policy.dir().display().to_string();
    match active_policy::watch(Arc::clone(&policy), POLICY_QUIET_PERIOD) {
        Ok(_watcher) => tracing::info!(%dir, "watching {dir} for policy changes"),
        Err(err) => tracing::warn!(
            error = %err,
            "cannot watch {dir} for policy changes, reload with SIGHUP instead: {err}"
        ),
    }
    reload_on_sighup(policy);

    let listen = settings.server.listen;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {listen}: {err}")))?;
    tracing::info!(%listen, "gateway listening on {listen}");
    gateway::serve(listener, Arc::new(ClientRegistry::new()), shutdown_signal()).await
}

fn config_error(err: &dyn std::error::Error) -> ExitCode {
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
                    policy.reload_and_log("SIGHUP");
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
