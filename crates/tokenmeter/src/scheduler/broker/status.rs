//! The BAND data: what operators see of the budget.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;
use tokenmeter_allocator::{Request, UnitShare, divide, running_limit};
use tokenmeter_config::Group;

use super::{Core, Entry, requests};
use crate::scheduler::Setup;

/// The state of the global budget of positions.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BandStatus {
    /// Requests selected per step.
    pub limit: u32,
    /// Positions nobody holds.
    pub band: u32,
    /// Sequences forwarded to the engine. Above `limit` they take turns.
    pub running: u32,
    /// Requests in TokenMeter's queue.
    pub waiting: usize,
    /// Step rate the speed levels need now, in tokens per second.
    pub required_tps: Option<f64>,
    /// Step rate of the slowest working engine, in tokens per second. `None`
    /// while no engine works.
    pub measured_tps: Option<f64>,
    /// The benchmark was made on another server than a connected engine, so
    /// speed levels are inaccurate until it runs again.
    pub benchmark_outdated: bool,
    /// Requests are moved out of GPU memory and back to complete a round.
    pub memory_starved: bool,
    /// How often a request lost its place in GPU memory.
    pub moved_out_total: u64,
    /// Decode steps that left a request waiting because GPU memory was full.
    pub memory_waits_total: u64,
    /// Every group with requests.
    pub groups: Vec<GroupStatus>,
    /// Every engine that has connected.
    pub replicas: Vec<ReplicaStatus>,
}

/// One group's part of the budget.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GroupStatus {
    /// The group's name; `None` for users without a group.
    pub group: Option<String>,
    /// Its promise.
    pub promised_percent: u8,
    /// Positions it has now.
    pub share: f64,
    /// Its running sequences.
    pub running: u32,
    /// Its waiting requests.
    pub waiting: usize,
    /// Set while assured requests of the group run.
    pub assurance: Option<AssuranceStatus>,
}

/// Whether a group's speed promise holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssuranceStatus {
    /// Highest speed level among its active users.
    pub level: u8,
    /// Tokens per second that level gives on this server; `None` without a
    /// benchmark table.
    pub target_tps: Option<f64>,
    /// Running sequences that carry the promise.
    pub requests: u32,
    /// Whether all of them get the target speed: they are in memory, selected
    /// in every step, and their engines are fast enough. `None` while that is
    /// not known, because an engine has not been measured for a while or
    /// there is no benchmark table.
    pub held: Option<bool>,
}

/// One engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReplicaStatus {
    /// Data-parallel rank.
    pub replica: u32,
    /// What its speed depends on: the vLLM version, the model, the GPU.
    pub setup: Setup,
    /// Whether its plugin is connected.
    pub connected: bool,
    /// Its part of the limit.
    pub limit: u32,
    /// Most sequences it holds.
    pub max_sequences: u32,
    /// KV cache blocks in total.
    pub kv_blocks_total: u64,
    /// KV cache blocks free at the last report.
    pub kv_blocks_free: Option<u64>,
}

impl Core {
    pub(super) fn status(&self, now: Duration) -> BandStatus {
        let requests = requests(&self.entries, Entry::is_started);
        let running = requests.iter().map(|r| r.sequences).sum::<u32>();
        let mut groups = BTreeMap::new();
        for entry in self.entries.values().filter(|e| !e.is_started()) {
            let found = self.policy.lookup(&entry.user);
            row(&mut groups, found.map(|(group, _)| group)).waiting += 1;
        }
        for unit in divide(&self.policy, self.limit.positions, &requests).units {
            let status = row(&mut groups, unit.group);
            status.share += unit.share;
            status.running += unit.demand();
            if unit.assured_demand() > 0 {
                status.assurance = Some(self.assurance(now, &unit));
            }
        }

        BandStatus {
            limit: self.limit.positions,
            band: self.limit.positions.saturating_sub(running),
            running,
            waiting: self.entries.len() - requests.len(),
            required_tps: self.limit.required_rate,
            measured_tps: self.measured_rate(now),
            benchmark_outdated: self.replicas.values().any(|replica| {
                replica.is_connected()
                    && !self
                        .changes_since_benchmark(&replica.hello.setup)
                        .is_empty()
            }),
            memory_starved: self.starved,
            moved_out_total: self.moved_out,
            memory_waits_total: self.memory_waits,
            groups: groups.into_values().collect(),
            replicas: self
                .replicas
                .iter()
                .map(|(index, replica)| ReplicaStatus {
                    replica: *index,
                    setup: replica.hello.setup.clone(),
                    connected: replica.is_connected(),
                    limit: replica.limit_in_force(),
                    max_sequences: replica.hello.max_sequences,
                    kv_blocks_total: replica.hello.blocks_total,
                    kv_blocks_free: replica.stats.map(|(_, stats)| stats.blocks_free),
                })
                .collect(),
        }
    }

    fn assurance(&self, now: Duration, unit: &UnitShare<'_>) -> AssuranceStatus {
        let level = unit.highest_level();
        let target_tps = running_limit(self.speeds(), self.bounds(), level).required_rate;
        let is_fast = |request: &Request<'_>| {
            if self.starvation.is_out(request.id) {
                return Some(false);
            }
            let placed = self.entries.get(&request.id)?.placed?;
            let stats = self.replicas.get(&placed.replica)?.fresh(now)?;
            Some(stats.step_rate()? >= target_tps?)
        };
        let fast: Vec<Option<bool>> = unit.assured_requests().map(is_fast).collect();
        let held = if !unit.assured_in_full() || fast.contains(&Some(false)) {
            Some(false)
        } else if fast.contains(&None) {
            None
        } else {
            Some(true)
        };
        AssuranceStatus {
            level: level.get(),
            target_tps,
            requests: unit.assured_demand(),
            held,
        }
    }
}

/// The group's row, made when it is first needed.
fn row<'r, 'g>(
    rows: &'r mut BTreeMap<Option<&'g str>, GroupStatus>,
    group: Option<&'g Group>,
) -> &'r mut GroupStatus {
    rows.entry(group.map(Group::name))
        .or_insert_with(|| GroupStatus {
            group: group.map(|group| group.name().to_owned()),
            promised_percent: group.map_or(0, |group| group.promised_tps().get()),
            share: 0.0,
            running: 0,
            waiting: 0,
            assurance: None,
        })
}
