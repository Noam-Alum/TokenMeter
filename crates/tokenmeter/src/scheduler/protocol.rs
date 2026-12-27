//! Messages between TokenMeter and the vLLM scheduler plugin: one JSON
//! object per line, in both directions.
//!
//! The plugin connects and sends [`Hello`]. TokenMeter answers with a
//! [`ToPlugin::Snapshot`] and then sends ordered [`ToPlugin::Update`]s, each
//! acknowledged. Every message to the plugin names the engine epoch it was
//! made for, so rules for an engine that has restarted are never applied.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use serde::{Deserialize, Serialize};
use tokenmeter_allocator::Class;

/// Version of this protocol. The plugin and TokenMeter must agree on it.
pub const PROTOCOL: u32 = 1;

/// A new name for a request: 32 lower-case hex digits, the form vLLM gives
/// its own requests, because agents see it in the answer.
///
/// vLLM puts it into a longer id, together with whatever id the client sent.
/// The plugin takes the last 32 hex digits it finds there.
pub fn wire_id() -> String {
    // Every `RandomState` has different keys, derived from random numbers of
    // the operating system.
    let random = || RandomState::new().hash_one(());
    format!("{:016x}{:016x}", random(), random())
}

/// A message from the plugin.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromPlugin {
    /// First message on every connection.
    Hello(Hello),
    /// Every rule up to `version` is applied.
    Ack {
        /// The version.
        version: u64,
    },
    /// The engine has counted the request's tokens and queued it.
    Added {
        /// The request.
        id: String,
        /// Prompt size in tokens.
        tokens: u64,
    },
    /// The request produced its first output token.
    FirstToken {
        /// The request.
        id: String,
    },
    /// The request lost its place in GPU memory.
    MovedOut {
        /// The request.
        id: String,
    },
    /// The request is back in GPU memory.
    BroughtBack {
        /// The request.
        id: String,
    },
    /// The engine holds nothing of the request any more: it completed or its
    /// cancellation took effect.
    Finished {
        /// The request.
        id: String,
    },
    /// Measurements since the last report.
    Stats(Stats),
    /// An update could not be applied; the plugin needs a snapshot.
    Resync,
}

/// What an engine's speed depends on, by name: the vLLM version, the model,
/// the GPU and more. The plugin chooses the names; TokenMeter only compares.
pub type Setup = BTreeMap<String, String>;

/// Introduces one engine. A data-parallel deployment has one per rank.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Hello {
    /// [`PROTOCOL`] as the plugin knows it.
    pub protocol: u32,
    /// Data-parallel rank: the stable identity of the replica.
    pub replica: u32,
    /// Changes whenever the engine process starts.
    pub epoch: String,
    /// What its speed depends on.
    pub setup: Setup,
    /// Most sequences the engine holds (`--max-num-seqs`).
    pub max_sequences: u32,
    /// Tokens per KV cache block.
    pub block_size: u32,
    /// KV cache blocks in total.
    pub blocks_total: u64,
    /// Requests the engine holds now.
    pub requests: Vec<Resident>,
}

/// A request the engine already holds when the plugin connects.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Resident {
    /// The request.
    pub id: String,
    /// Prompt size in tokens.
    pub tokens: u64,
    /// Whether it has produced output.
    pub first_token: bool,
    /// Whether its context is in GPU memory, or was moved out.
    pub in_memory: bool,
}

/// What the engine measured since the last report.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Stats {
    /// Decode steps that ran.
    pub steps: u64,
    /// Time those steps took, in seconds.
    pub seconds: f64,
    /// Requests selected per step, on average.
    pub active: f64,
    /// Steps that left a request waiting because GPU memory was full.
    pub memory_waits: u64,
    /// KV cache blocks free now.
    pub blocks_free: u64,
}

impl Stats {
    /// Tokens per second each selected request got, if any step ran.
    pub fn step_rate(&self) -> Option<f64> {
        (self.steps > 0 && self.seconds > 0.0).then(|| self.steps as f64 / self.seconds)
    }
}

/// A message to the plugin.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToPlugin {
    /// Replaces everything the plugin knew.
    Snapshot {
        /// Engine epoch the rules are for.
        epoch: String,
        /// Version of the rules.
        version: u64,
        /// Requests to select per step.
        limit: u32,
        /// Timing values.
        timing: Timing,
        /// Rules of every request on this replica.
        requests: Vec<Rule>,
    },
    /// Changes the version before it into this one.
    Update {
        /// Engine epoch the rules are for.
        epoch: String,
        /// Version of the rules: one more than the last message's.
        version: u64,
        /// Requests to select per step.
        limit: u32,
        /// New and changed rules.
        set: Vec<Rule>,
        /// Requests that need no rule any more.
        remove: Vec<String>,
    },
}

/// Times the plugin enforces on its own, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Timing {
    /// A started request runs at least this long before it can be paused.
    pub start_protect_secs: u64,
    /// Longest single pause; the request then gets a turn.
    pub max_pause_secs: u64,
    /// How long a request without a rule is kept paused before it is ended.
    pub reconnect_limit_secs: u64,
}

/// How the plugin treats one request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rule {
    /// The request.
    pub id: String,
    /// Its user; differences in service carry over between their requests.
    pub user: String,
    /// Arrival order: lower is older.
    pub arrival: u64,
    /// Part of the steps each of its sequences is selected in, 0 to 1.
    pub share: f64,
    /// Decides who is paused or moved out first.
    #[serde(serialize_with = "class_name")]
    pub class: Class,
    /// How long it runs after it is brought back into memory, in seconds.
    pub turn_secs: f64,
    /// Lowers the request's output limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

fn class_name<S: serde::Serializer>(class: &Class, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match class {
        Class::Assured => "assured",
        Class::Extra => "extra",
        Class::Borrowed => "borrowed",
        Class::PriorityZero => "priority_zero",
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn step_rate_needs_a_step() {
        let stats = |steps, seconds| Stats {
            steps,
            seconds,
            active: 1.0,
            memory_waits: 0,
            blocks_free: 0,
        };
        assert_eq!(stats(50, 2.0).step_rate(), Some(25.0));
        assert_eq!(stats(0, 0.0).step_rate(), None);
    }
    /// Examples of every message, which the plugin's tests read, too: both
    /// sides keep to the same format.
    fn examples(direction: &str) -> Vec<Value> {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/messages.json");
        let text = std::fs::read_to_string(file).expect("readable");
        let mut examples: Value = serde_json::from_str(&text).expect("JSON");
        serde_json::from_value(examples[direction].take()).expect("a list")
    }

    #[test]
    fn writes_what_the_plugin_reads() {
        let rule = |id: &str, user: &str, arrival, share, class, turn_secs| Rule {
            id: id.to_owned(),
            user: user.to_owned(),
            arrival,
            share,
            class,
            turn_secs,
            max_output_tokens: None,
        };
        let messages = [
            ToPlugin::Snapshot {
                epoch: "e1".to_owned(),
                version: 1,
                limit: 60,
                timing: Timing {
                    start_protect_secs: 2,
                    max_pause_secs: 14_400,
                    reconnect_limit_secs: 7_200,
                },
                requests: vec![
                    rule("a", "alon", 7, 1.0, Class::Assured, 5.0),
                    rule("b", "alon", 8, 0.75, Class::Extra, 7.5),
                ],
            },
            ToPlugin::Update {
                epoch: "e1".to_owned(),
                version: 2,
                limit: 59,
                set: vec![
                    rule("b", "alon", 8, 0.5, Class::Borrowed, 7.5),
                    Rule {
                        max_output_tokens: Some(20_000),
                        ..rule("c", "eve", 9, 0.0, Class::PriorityZero, 5.0)
                    },
                ],
                remove: vec!["a".to_owned()],
            },
        ];
        let written: Vec<Value> = messages
            .iter()
            .map(|message| serde_json::to_value(message).expect("JSON"))
            .collect();
        assert_eq!(written, examples("to_plugin"));
    }

    #[test]
    fn reads_what_the_plugin_writes() {
        let read: Vec<FromPlugin> = examples("from_plugin")
            .into_iter()
            .map(|message| serde_json::from_value(message).expect("understood"))
            .collect();
        let id = || "b".to_owned();
        let expected = [
            FromPlugin::Hello(Hello {
                protocol: PROTOCOL,
                replica: 0,
                epoch: "e1".to_owned(),
                setup: Setup::from([
                    ("vllm".to_owned(), "0.35.0".to_owned()),
                    ("model".to_owned(), "m".to_owned()),
                ]),
                max_sequences: 256,
                block_size: 16,
                blocks_total: 1000,
                requests: vec![Resident {
                    id: "a".to_owned(),
                    tokens: 100,
                    first_token: true,
                    in_memory: false,
                }],
            }),
            FromPlugin::Added {
                id: id(),
                tokens: 200,
            },
            FromPlugin::FirstToken { id: id() },
            FromPlugin::MovedOut { id: id() },
            FromPlugin::BroughtBack { id: id() },
            FromPlugin::Finished { id: id() },
            FromPlugin::Stats(Stats {
                steps: 50,
                seconds: 2.0,
                active: 20.5,
                memory_waits: 3,
                blocks_free: 400,
            }),
            FromPlugin::Ack { version: 1 },
            FromPlugin::Resync,
        ];
        assert_eq!(read, expected);
    }
}
