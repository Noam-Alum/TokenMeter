//! A fake scheduler plugin and policies shared by the test binaries.

// Each test binary uses its own part of this module.
#![allow(dead_code)]

pub mod endpoint;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokenmeter::ActivePolicy;
use tokenmeter::scheduler::{
    Benchmarked, Broker, BrokerConfig, Setup, Submission, Ticket, Timing, link,
};
use tokenmeter_allocator::{ActiveBounds, SpeedTable, TurnRule};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
};

/// How long a test waits for something that should happen.
const PATIENCE: Duration = Duration::from_secs(20);

/// A group's name, its `config.yaml`, and its members.
pub type GroupFiles<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

/// A policy directory with groups given as `(name, config, members)`; each
/// member is `(file name, content)`.
pub fn policy_dir(groups: &[GroupFiles<'_>]) -> TempDir {
    let dir = tempfile::tempdir().expect("temporary directory");
    write_groups(&dir, groups);
    dir
}

pub fn write_groups(dir: &TempDir, groups: &[GroupFiles<'_>]) {
    for (name, config, members) in groups {
        let group = dir.path().join(name);
        std::fs::create_dir_all(&group).expect("create group");
        std::fs::write(group.join("config.yaml"), config).expect("write group");
        for (file, content) in *members {
            std::fs::write(group.join(format!("{file}.yaml")), content).expect("write member");
        }
    }
}

/// CP promised 30% with a speed level of 50, E-PLAN promised nothing: the
/// plan's worked example.
pub fn plan_policy() -> TempDir {
    policy_dir(&[
        (
            "cp",
            "priority: 5\npromised_tps: 30\nspeed_level: 50\n",
            &[
                ("alon", "name: alon\npriority: 2\nassured_requests: 2\n"),
                ("talya", "name: talya\npriority: 5\nassured_requests: 2\n"),
            ],
        ),
        (
            "e-plan",
            "priority: 1\npromised_tps: 0\n",
            &[("eve", "name: eve\npriority: 1\n")],
        ),
    ])
}

/// The plan's illustrative benchmark, straight lines between its points.
pub fn plan_table() -> SpeedTable {
    let points = [
        (1, 60.0),
        (20, 50.0),
        (40, 40.0),
        (60, 30.0),
        (80, 24.0),
        (100, 20.0),
    ];
    let rates = (1..=100)
        .map(|n| {
            let after = points
                .iter()
                .position(|(count, _)| *count >= n)
                .expect("in range");
            let (n1, r1) = points[after];
            if n1 == n {
                return r1;
            }
            let (n0, r0) = points[after - 1];
            r0 + (r1 - r0) * f64::from(n - n0) / f64::from(n1 - n0)
        })
        .collect();
    SpeedTable::new(rates).expect("valid table")
}

pub fn broker_config() -> BrokerConfig {
    BrokerConfig {
        bounds: ActiveBounds { min: 20, max: 100 },
        limit_hold: Duration::from_secs(5),
        turns: TurnRule {
            first: Duration::from_secs(5),
            growth: 1.5,
        },
        context_limit: Some(200_000),
        compact_output_tokens: 20_000,
        timing: Timing {
            start_protect_secs: 2,
            max_pause_secs: 14_400,
            reconnect_limit_secs: 7_200,
        },
        watches_memory: true,
    }
}

/// A running broker on the policy in `dir`.
pub fn broker(dir: &TempDir, config: BrokerConfig, table: Option<SpeedTable>) -> Arc<Broker> {
    broker_following(active_policy(dir), config, table)
}

pub fn active_policy(dir: &TempDir) -> Arc<ActivePolicy> {
    Arc::new(ActivePolicy::load(dir.path()).expect("valid policy"))
}

pub fn broker_following(
    policy: Arc<ActivePolicy>,
    config: BrokerConfig,
    table: Option<SpeedTable>,
) -> Arc<Broker> {
    let setup = Setup::from([("model".to_owned(), "m".to_owned())]);
    let benchmark = table.map(|speeds| Benchmarked { speeds, setup });
    let broker = Broker::new(policy, config, benchmark);
    tokio::spawn(Arc::clone(&broker).run());
    broker
}

pub fn submit(broker: &Arc<Broker>, user: &str) -> Ticket {
    broker.submit(Submission {
        user: user.to_owned(),
        sequences: 1,
        compact: false,
    })
}

/// Submits a request and waits until it may go to the engine.
pub async fn start(broker: &Arc<Broker>, user: &str) -> Ticket {
    let ticket = submit(broker, user);
    ready(ticket.started()).await.expect("it starts");
    ticket
}

/// The scheduler plugin as TokenMeter sees it: applies what it is told and
/// reports what a test wants it to report.
pub struct FakePlugin {
    pub replica: u32,
    pub epoch: String,
    pub limit: u64,
    pub version: u64,
    pub rules: HashMap<String, Value>,
    /// Acknowledges every message, like the real plugin.
    pub acknowledge: bool,
    writer: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
}

pub fn hello(replica: u32, epoch: &str) -> Value {
    json!({
        "type": "hello", "protocol": 1, "replica": replica, "epoch": epoch,
        "setup": {"model": "m"}, "max_sequences": 256, "block_size": 16,
        "blocks_total": 100_000, "requests": [],
    })
}

impl FakePlugin {
    /// Connects and applies the first snapshot.
    pub async fn connect(broker: &Arc<Broker>, hello: Value) -> Self {
        let mut plugin = Self::connect_only(broker, hello).await;
        let first = plugin.receive().await;
        assert_eq!(first["type"], "snapshot");
        plugin
    }

    pub async fn connect_only(broker: &Arc<Broker>, hello: Value) -> Self {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(link::session(theirs, Arc::clone(broker)));
        let (reader, writer) = tokio::io::split(ours);
        let mut plugin = Self {
            replica: hello["replica"].as_u64().expect("replica") as u32,
            epoch: hello["epoch"].as_str().expect("epoch").to_owned(),
            limit: 0,
            version: 0,
            rules: HashMap::new(),
            acknowledge: true,
            writer,
            lines: BufReader::new(reader).lines(),
        };
        plugin.send(hello).await;
        plugin
    }

    pub async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("TokenMeter is connected");
    }

    /// Applies one message and returns it.
    pub async fn receive(&mut self) -> Value {
        let line = tokio::time::timeout(PATIENCE, self.lines.next_line())
            .await
            .expect("TokenMeter sends something")
            .expect("readable")
            .expect("connection open");
        let message: Value = serde_json::from_str(&line).expect("JSON");
        assert_eq!(message["epoch"], self.epoch.as_str());
        let version = message["version"].as_u64().expect("version");
        self.limit = message["limit"].as_u64().expect("limit");
        let set = if message["type"] == "snapshot" {
            self.rules.clear();
            &message["requests"]
        } else {
            assert_eq!(version, self.version + 1, "updates arrive in order");
            for id in message["remove"].as_array().expect("remove") {
                self.rules.remove(id.as_str().expect("id"));
            }
            &message["set"]
        };
        for rule in set.as_array().expect("rules") {
            self.rules
                .insert(rule["id"].as_str().expect("id").to_owned(), rule.clone());
        }
        self.version = version;
        if self.acknowledge {
            self.send(json!({"type": "ack", "version": version})).await;
        }
        message
    }

    /// Applies messages until `done` holds.
    pub async fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        while !done(self) {
            let waiting = tokio::time::timeout(PATIENCE, self.receive()).await;
            assert!(waiting.is_ok(), "never happened: {what}");
        }
    }

    /// Applies everything already sent.
    pub async fn settle(&mut self) {
        while tokio::time::timeout(Duration::from_millis(1), async {
            self.receive().await;
        })
        .await
        .is_ok()
        {}
    }

    pub fn rule(&self, ticket: &Ticket) -> &Value {
        self.rules
            .get(ticket.wire_id())
            .expect("request has a rule")
    }

    pub fn share(&self, ticket: &Ticket) -> f64 {
        self.rule(ticket)["share"].as_f64().expect("share")
    }

    pub async fn added(&mut self, id: &str, tokens: u64) {
        self.send(json!({"type": "added", "id": id, "tokens": tokens}))
            .await;
    }

    pub async fn event(&mut self, kind: &str, id: &str) {
        self.send(json!({"type": kind, "id": id})).await;
    }

    pub async fn stats(&mut self, rate: f64, active: f64, blocks_free: u64) {
        self.send(json!({
            "type": "stats", "steps": 1000, "seconds": 1000.0 / rate,
            "active": active, "memory_waits": 0, "blocks_free": blocks_free,
        }))
        .await;
    }
}

/// Whether `future` completes without anything else happening.
pub async fn ready<T>(future: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout(Duration::from_millis(10), future)
        .await
        .ok()
}
