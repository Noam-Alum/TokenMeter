//! TokenMeter with the real scheduler plugin, over a real socket. The plugin
//! runs on vLLM's own scheduler with a pretended model.
//!
//! Needs Python 3.12 and the Python files of vLLM 0.35.0:
//! `VLLM_SOURCE=<checkout> cargo test --test plugin -- --ignored`

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use common::endpoint::{eventually, within};
use common::{broker, broker_config, plan_policy, submit};
use tokenmeter::scheduler::{BrokerConfig, Ticket, link};
use tokenmeter_allocator::ActiveBounds;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

struct Engine {
    _process: Child,
    commands: ChildStdin,
    reports: Lines<BufReader<ChildStdout>>,
}

impl Engine {
    fn start(socket: &Path) -> Self {
        let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vllm-scheduler");
        let source = std::env::var_os("VLLM_SOURCE").expect("VLLM_SOURCE is set");
        let mut process = Command::new("python3")
            .arg(plugin.join("tests/engine_process.py"))
            .arg(source)
            .env("PYTHONPATH", &plugin)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("TOKENMETER_SOCKET", socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start python3");
        Self {
            commands: process.stdin.take().expect("piped"),
            reports: BufReader::new(process.stdout.take().expect("piped")).lines(),
            _process: process,
        }
    }

    async fn tell(&mut self, command: String) {
        self.commands
            .write_all(format!("{command}\n").as_bytes())
            .await
            .expect("the engine runs");
    }

    async fn add(&mut self, ticket: &Ticket, max_tokens: u32) {
        within("it starts", ticket.started()).await;
        let id = ticket.wire_id();
        self.tell(format!("add chatcmpl-{id}-1a2b3c4d {max_tokens}"))
            .await;
    }

    async fn ended(&mut self) -> String {
        within("a request ends", self.reports.next_line())
            .await
            .expect("readable")
            .expect("the engine runs")
    }
}

/// One request at a time.
fn config() -> BrokerConfig {
    BrokerConfig {
        bounds: ActiveBounds { min: 1, max: 1 },
        ..broker_config()
    }
}

#[tokio::test]
#[ignore = "needs python3 and VLLM_SOURCE"]
async fn the_real_plugin_follows_the_real_broker() {
    let dir = plan_policy();
    let socket = dir.path().join("scheduler.sock");
    let broker = broker(&dir, config(), None);
    let listener = link::bind(&socket).expect("bind");
    let serving = tokio::spawn(link::serve(listener, Arc::clone(&broker)));
    let mut engine = Engine::start(&socket);
    eventually("the plugin connects", || {
        let replicas = broker.status().replicas;
        replicas.first().is_some_and(|r| r.connected)
    })
    .await;

    // A borrower runs alone, until an assured request takes its position.
    let eve = submit(&broker, "eve");
    engine.add(&eve, 1_000_000).await;
    within("eve gets a token", eve.first_token()).await;
    let alon = submit(&broker, "alon");
    engine.add(&alon, 300).await;
    within("alon gets a token", alon.first_token()).await;
    let id = alon.wire_id().to_owned();
    assert_eq!(
        engine.ended().await,
        format!("ended chatcmpl-{id}-1a2b3c4d 300")
    );
    alon.complete();
    eventually("one is left", || broker.status().running == 1).await;

    // The rules survive a lost connection, and the plugin comes back.
    serving.abort();
    let _ = serving.await;
    let listener = link::bind(&socket).expect("bind again");
    tokio::spawn(link::serve(listener, Arc::clone(&broker)));
    eventually("the plugin is back", || {
        broker.status().replicas[0].connected
    })
    .await;

    // The engine confirms a cancellation.
    let id = eve.wire_id().to_owned();
    drop(eve);
    assert_eq!(broker.status().running, 1, "still bound");
    engine.tell(format!("abort chatcmpl-{id}-1a2b3c4d")).await;
    eventually("nothing is left", || broker.status().running == 0).await;
}
