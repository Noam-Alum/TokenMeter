//! The queue of waiting requests and the global budget of positions.

mod status;
mod ticket;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokenmeter_allocator::{
    ActiveBounds, Demand, Ledger, LimitControl, Request, RequestId, RequestShare, Room,
    RunningLimit, SpeedTable, Starvation, TurnRule, admit, divide, running_limit, split_limit,
};
use tokenmeter_config::{Policy, SchedulerSettings};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;

pub use self::status::{AssuranceStatus, BandStatus, GroupStatus, ReplicaStatus};
use self::ticket::Progress;
pub use self::ticket::{Placement, Refusal, Submission, Ticket};
use super::protocol::{FromPlugin, Hello, Rule, Setup, Stats, Timing, ToPlugin, wire_id};
use super::replica::Replica;
use crate::ActivePolicy;

/// How often time-dependent decisions are looked at again when nothing else
/// happens.
const TICK: Duration = Duration::from_millis(250);

/// How long a cancelled request that the engine never reported may still
/// turn up there, because it was being tokenized when it was cancelled.
const LATE_ARRIVAL: Duration = Duration::from_secs(5);

/// The parts of `config.toml` the broker follows.
#[derive(Debug, Clone, Copy)]
pub struct BrokerConfig {
    /// `min_active` and `max_active`.
    pub bounds: ActiveBounds,
    /// How long the running limit stays low after it was needed.
    pub limit_hold: Duration,
    /// Turns under memory starvation.
    pub turns: TurnRule,
    /// Largest context served under memory starvation, in tokens.
    pub context_limit: Option<u64>,
    /// Output limit of a compact request above `context_limit`, in tokens.
    pub compact_output_tokens: u32,
    /// Times the plugin enforces.
    pub timing: Timing,
    /// Whether requests wait while memory is full, with room kept free for
    /// the next assured one. `false` leaves memory to the engine altogether:
    /// the benchmark looks for the point where it is full.
    pub watches_memory: bool,
}

impl BrokerConfig {
    /// The configuration for serving agents.
    pub fn new(settings: &SchedulerSettings) -> Self {
        Self {
            bounds: ActiveBounds {
                min: settings.min_active.get(),
                max: settings.max_active.get(),
            },
            limit_hold: Duration::from_secs(settings.limit_hold_secs),
            turns: TurnRule {
                first: Duration::from_secs(settings.starved_turn_secs),
                growth: settings.starved_turn_growth,
            },
            context_limit: Some(settings.starved_context_tokens).filter(|tokens| *tokens > 0),
            compact_output_tokens: settings.compact_max_output_tokens.get(),
            timing: Timing {
                start_protect_secs: settings.start_protect_secs,
                max_pause_secs: settings.max_pause_secs.get(),
                reconnect_limit_secs: settings.reconnect_limit_secs.get(),
            },
            watches_memory: true,
        }
    }
}

/// The benchmark that gives speed levels their meaning.
#[derive(Debug, Clone, PartialEq)]
pub struct Benchmarked {
    /// The measured speeds.
    pub speeds: SpeedTable,
    /// The server they were measured on.
    pub setup: Setup,
}

/// Decides who runs. Shared by the gateway and the plugin connections; every
/// method takes `&self` and returns without waiting.
///
/// Events only record what happened. [`run`](Self::run) then decides once for
/// everything that arrived, so a burst of requests costs one decision and not
/// one for each.
#[derive(Debug)]
pub struct Broker {
    policy: Arc<ActivePolicy>,
    /// The moment the core's times count from.
    start: Instant,
    /// Wakes [`run`](Self::run) after an event.
    happened: Notify,
    core: Mutex<Core>,
}

#[derive(Debug)]
struct Core {
    config: BrokerConfig,
    benchmark: Option<Benchmarked>,
    /// The policy of the last decision.
    policy: Arc<Policy>,
    next_id: u64,
    next_connection: u64,
    entries: BTreeMap<RequestId, Entry>,
    ids: HashMap<String, RequestId>,
    replicas: BTreeMap<u32, Replica>,
    control: LimitControl,
    ledger: Ledger,
    starvation: Starvation,
    /// Whether memory is starved, as of the last decision.
    starved: bool,
    /// When the last decision was made.
    decided: Duration,
    /// The limit in force since the last decision.
    limit: RunningLimit,
    moved_out: u64,
    memory_waits: u64,
}

#[derive(Debug)]
struct Entry {
    /// The id the engine knows the request by.
    wire: String,
    user: String,
    sequences: u32,
    compact: bool,
    progress: watch::Sender<Progress>,
    placed: Option<Placed>,
    /// Since when the gateway has been gone while the engine may still work
    /// on the request. The binding then lasts until the engine confirms.
    cancelled: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
struct Placed {
    replica: u32,
    /// The replica's generation it was sent to.
    generation: u64,
    at: Duration,
    /// Prompt size, once the engine has counted it.
    tokens: Option<u64>,
    /// The engine is done with everything it got of the request.
    finished: bool,
    /// Served above the context limit, with a limited output.
    capped: bool,
}

impl Broker {
    /// Creates a broker without any engine. Requests wait until the plugin
    /// connects and [`run`](Self::run) decides.
    pub fn new(
        policy: Arc<ActivePolicy>,
        config: BrokerConfig,
        benchmark: Option<Benchmarked>,
    ) -> Arc<Self> {
        let core = Core {
            config,
            benchmark,
            policy: policy.current(),
            next_id: 0,
            next_connection: 0,
            entries: BTreeMap::new(),
            ids: HashMap::new(),
            replicas: BTreeMap::new(),
            control: LimitControl::new(config.bounds, config.limit_hold),
            ledger: Ledger::default(),
            starvation: Starvation::new(config.turns),
            starved: false,
            decided: Duration::ZERO,
            limit: running_limit(None, config.bounds, Default::default()),
            moved_out: 0,
            memory_waits: 0,
        };
        Arc::new(Self {
            policy,
            start: Instant::now(),
            happened: Notify::new(),
            core: Mutex::new(core),
        })
    }

    /// Makes the decisions: after every event, and regularly because some
    /// depend on time. Runs until dropped.
    pub async fn run(self: Arc<Self>) {
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = self.happened.notified() => {}
                _ = ticks.tick() => {}
            }
            self.decide();
        }
    }

    /// Queues a request. Dropping the ticket cancels it.
    pub fn submit(self: &Arc<Self>, submission: Submission) -> Ticket {
        let wire = wire_id();
        let (sender, progress) = watch::channel(Progress::default());
        let id = self.record(|core, _| {
            let id = RequestId(core.next_id);
            core.next_id += 1;
            core.ids.insert(wire.clone(), id);
            core.entries.insert(
                id,
                Entry {
                    wire: wire.clone(),
                    user: submission.user,
                    // More than can ever run at once would wait forever.
                    sequences: submission.sequences.clamp(1, core.config.bounds.max),
                    compact: submission.compact,
                    progress: sender,
                    placed: None,
                    cancelled: None,
                },
            );
            id
        });
        Ticket::new(Arc::clone(self), id, wire, progress)
    }

    /// The current state of the budget, for operators.
    pub fn status(&self) -> BandStatus {
        // Everything that has happened until now counts.
        self.decide();
        self.lock().status(self.start.elapsed())
    }

    pub(super) fn connect(&self, hello: Hello, sender: mpsc::UnboundedSender<ToPlugin>) -> u64 {
        let Hello {
            replica,
            max_sequences,
            blocks_total,
            ..
        } = hello;
        let setup: Vec<String> = hello
            .setup
            .iter()
            .map(|(name, value)| format!("{name} {value}"))
            .collect();
        let setup = setup.join(", ");
        tracing::info!(
            replica,
            %setup,
            max_sequences,
            blocks_total,
            "scheduler plugin connected: replica {replica}, {setup}, \
             {max_sequences} sequences, {blocks_total} KV blocks"
        );
        let changes = self.lock().changes_since_benchmark(&hello.setup).join(", ");
        if !changes.is_empty() {
            tracing::warn!(
                replica,
                %changes,
                "the benchmark was made on another server than replica {replica}: {changes}; \
                 speed levels are inaccurate until `tokenmeter benchmark` runs again"
            );
        }
        self.record(|core, now| core.connect(now, hello, sender))
    }

    pub(super) fn disconnect(&self, replica: u32, connection: u64) {
        let current = self.record(|core, _| {
            let replica = core.replicas.get_mut(&replica);
            replica.is_some_and(|r| r.disconnect(connection))
        });
        if current {
            tracing::warn!(
                replica,
                "scheduler plugin of replica {replica} disconnected; new requests wait"
            );
        }
    }

    pub(super) fn receive(&self, replica: u32, connection: u64, message: FromPlugin) {
        self.record(|core, now| {
            let current = core.replicas.get(&replica);
            if current.is_some_and(|r| r.is_current(connection)) {
                core.receive(now, replica, message);
            }
        });
    }

    /// Applies an event. The next decision takes it into account.
    fn record<T>(&self, event: impl FnOnce(&mut Core, Duration) -> T) -> T {
        let result = event(&mut self.lock(), self.start.elapsed());
        self.happened.notify_one();
        result
    }

    fn decide(&self) {
        // Declared before the lock, so that the old policy, which can be
        // large, is freed after the lock is released.
        let mut policy = self.policy.current();
        let mut core = self.lock();
        std::mem::swap(&mut core.policy, &mut policy);
        core.decide(self.start.elapsed());
    }

    fn lock(&self) -> MutexGuard<'_, Core> {
        // `Core` stays usable after a panic: the next decision derives
        // everything again from the entries.
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Core {
    fn connect(
        &mut self,
        now: Duration,
        mut hello: Hello,
        sender: mpsc::UnboundedSender<ToPlugin>,
    ) -> u64 {
        self.next_connection += 1;
        let connection = self.next_connection;
        let index = hello.replica;
        let held = std::mem::take(&mut hello.requests);
        self.replicas
            .entry(index)
            .or_insert_with(|| Replica::new(hello.clone()))
            .connect(connection, hello, sender);

        // Reconcile what was sent here with what the engine still holds.
        for resident in &held {
            self.moved(now, &resident.id, resident.in_memory);
            if resident.first_token {
                self.has_first_token(&resident.id);
            }
            self.arrived(now, index, &resident.id, resident.tokens);
        }
        // A request the engine is done with is over once it is cancelled.
        // Without a cancellation the gateway's own connection tells.
        let held: HashSet<&str> = held.iter().map(|resident| resident.id.as_str()).collect();
        self.release_all(self.find(|entry| {
            entry.cancelled.is_some()
                && entry
                    .placed
                    .is_some_and(|p| p.replica == index && p.tokens.is_some())
                && !held.contains(entry.wire.as_str())
        }));

        self.send_snapshot(index);
        connection
    }

    fn receive(&mut self, now: Duration, index: u32, message: FromPlugin) {
        match message {
            // A second introduction changes nothing.
            FromPlugin::Hello(_) => {}
            FromPlugin::Ack { version } => {
                if let Some(replica) = self.replicas.get_mut(&index) {
                    replica.acknowledged(version);
                }
            }
            FromPlugin::Added { id, tokens } => self.arrived(now, index, &id, tokens),
            FromPlugin::FirstToken { id } => self.has_first_token(&id),
            FromPlugin::MovedOut { id } => {
                self.moved_out += 1;
                self.moved(now, &id, false);
            }
            FromPlugin::BroughtBack { id } => self.moved(now, &id, true),
            FromPlugin::Finished { id } => {
                // Without a cancellation the answer is still on its way
                // through the gateway, which closes the ticket at its end.
                let Some(&id) = self.ids.get(&id) else { return };
                let Some(entry) = self.entries.get_mut(&id) else {
                    return;
                };
                if entry.cancelled.is_some() {
                    self.release(id);
                } else if let Some(placed) = entry.placed.as_mut() {
                    placed.finished = true;
                }
            }
            FromPlugin::Stats(stats) => {
                self.memory_waits += stats.memory_waits;
                if let Some(replica) = self.replicas.get_mut(&index) {
                    replica.stats = Some((now, stats));
                }
                if let Some(rate) = self.measured_rate(now) {
                    // Counted per replica, while the limit is for all.
                    let active: f64 = self.fresh(now).map(|replica| replica.active).sum();
                    let bounds = self.bounds();
                    self.control
                        .measured(now, rate, active.ceil() as u32, bounds);
                }
            }
            FromPlugin::Resync => self.send_snapshot(index),
        }
    }

    /// Notes that an engine has a request. It can be another one than
    /// planned: while only one data-parallel rank is known, the endpoint
    /// chooses the rank itself.
    fn arrived(&mut self, now: Duration, index: u32, wire: &str, tokens: u64) {
        let generation = self.replicas.get(&index).map_or(0, |r| r.generation);
        // At once and not with the next decision: its first token may be
        // reported before that.
        let limit = self
            .config
            .context_limit
            .filter(|_| self.starvation.is_starved(now));
        let Some(entry) = self.entry(wire) else {
            return;
        };
        if let Some(placed) = entry.placed.as_mut() {
            placed.replica = index;
            placed.generation = generation;
            placed.tokens = Some(tokens);
            placed.finished = false;
        }
        if let Some(limit) = limit {
            entry.limit_context(limit);
        }
    }

    fn has_first_token(&mut self, wire: &str) {
        if let Some(entry) = self.entry(wire) {
            entry.saw_first_token();
        }
    }

    /// Notes that a request's context came into GPU memory or left it.
    fn moved(&mut self, now: Duration, wire: &str, in_memory: bool) {
        let Some(&id) = self.ids.get(wire) else {
            return;
        };
        if in_memory {
            self.starvation.brought_back(now, id);
        } else {
            self.starvation.moved_out(now, id);
        }
    }

    fn entry(&mut self, wire: &str) -> Option<&mut Entry> {
        self.entries.get_mut(self.ids.get(wire)?)
    }

    /// Ends a request whose gateway is done with it.
    fn close(&mut self, now: Duration, id: RequestId, completed: bool) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if completed || entry.placed.is_none_or(|placed| placed.finished) {
            self.release(id);
        } else {
            entry.cancelled = Some(now);
        }
    }

    fn release(&mut self, id: RequestId) {
        if let Some(entry) = self.entries.remove(&id) {
            self.ids.remove(&entry.wire);
            self.starvation.ended(id);
        }
    }

    fn release_all(&mut self, ids: Vec<RequestId>) {
        ids.into_iter().for_each(|id| self.release(id));
    }

    fn find(&self, wanted: impl Fn(&Entry) -> bool) -> Vec<RequestId> {
        let found = self.entries.iter().filter(|(_, entry)| wanted(entry));
        found.map(|(id, _)| *id).collect()
    }

    /// Decides who runs and tells the engines and the gateway.
    fn decide(&mut self, now: Duration) {
        self.ledger
            .advance(now.saturating_sub(self.decided).as_secs_f64());
        self.decided = now;
        self.release_unconfirmed(now);
        self.starved = self.starvation.is_starved(now);
        let bounds = self.bounds();
        let spaces = self.spaces();
        let connected = !spaces.is_empty();

        let mut all = requests(&self.entries, |_| true);
        let demand = Demand::new(&self.policy, &all);
        // Waiting requests lower the limit only if they can start.
        let level = if connected {
            demand.highest_level()
        } else {
            Demand::new(&self.policy, &requests(&self.entries, Entry::is_started)).highest_level()
        };
        let needed = running_limit(self.speeds(), bounds, level);
        self.limit = self.control.update(now, needed, bounds);

        let entitled = demand.divide(self.limit.positions);
        let starts = if connected {
            admit(&entitled, &self.ledger, room(&spaces), self.starved)
        } else {
            Vec::new()
        };
        all.retain(|request| request.started || starts.contains(&request.id));
        let served = divide(&self.policy, self.limit.positions, &all);
        self.ledger.follow(&entitled, &served);
        let shares = served.requests();

        self.place(now, &starts, spaces);
        if let Some(limit) = self.config.context_limit.filter(|_| self.starved) {
            for entry in self.entries.values_mut() {
                entry.limit_context(limit);
            }
        }
        self.send_changes(&shares);
    }

    /// Frees bindings whose cancellation nobody will confirm.
    fn release_unconfirmed(&mut self, now: Duration) {
        self.release_all(self.find(|entry| {
            let (Some(cancelled), Some(placed)) = (entry.cancelled, entry.placed) else {
                return false;
            };
            let Some(replica) = self.replicas.get(&placed.replica) else {
                return true;
            };
            let restarted = replica.generation != placed.generation;
            let never_arrived = placed.tokens.is_none()
                && replica.is_connected()
                && now.saturating_sub(cancelled) >= LATE_ARRIVAL;
            restarted || never_arrived
        }));
    }

    /// The configured bounds, within what the engines hold.
    fn bounds(&self) -> ActiveBounds {
        let sequences = self
            .replicas
            .values()
            .map(|replica| replica.hello.max_sequences)
            .reduce(u32::saturating_add);
        let ActiveBounds { min, max } = self.config.bounds;
        ActiveBounds {
            min,
            max: sequences.map_or(max, |sequences| max.min(sequences)),
        }
    }

    /// Measurements of the connected engines that are working.
    fn fresh(&self, now: Duration) -> impl Iterator<Item = Stats> {
        self.replicas
            .values()
            .filter_map(move |replica| replica.fresh(now))
    }

    fn speeds(&self) -> Option<&SpeedTable> {
        self.benchmark.as_ref().map(|benchmark| &benchmark.speeds)
    }

    /// How an engine with `setup` differs from the one that was measured.
    fn changes_since_benchmark(&self, setup: &Setup) -> Vec<String> {
        let Some(measured) = self.benchmark.as_ref().map(|benchmark| &benchmark.setup) else {
            return Vec::new();
        };
        let names: BTreeSet<&String> = measured.keys().chain(setup.keys()).collect();
        names
            .into_iter()
            .filter(|name| measured.get(*name) != setup.get(*name))
            .map(|name| {
                let value = |setup: &Setup| setup.get(name).cloned().unwrap_or("unknown".into());
                format!("{name} {} instead of {}", value(setup), value(measured))
            })
            .collect()
    }

    /// Step rate of the slowest engine: it decides whether an assurance
    /// holds.
    fn measured_rate(&self, now: Duration) -> Option<f64> {
        self.fresh(now)
            .filter_map(|stats| stats.step_rate())
            .min_by(f64::total_cmp)
    }

    /// Sequences placed on a replica.
    fn placed_on(&self, replica: u32) -> u32 {
        self.entries
            .values()
            .filter(|entry| entry.placed.is_some_and(|p| p.replica == replica))
            .map(|entry| entry.sequences)
            .sum()
    }

    /// Blocks an average running request takes; `None` before any is known.
    fn typical_blocks(&self) -> Option<u64> {
        let sizes: Vec<u64> = self
            .entries
            .values()
            .filter_map(|entry| {
                let placed = entry.placed?;
                let block = u64::from(self.replicas.get(&placed.replica)?.hello.block_size.max(1));
                Some(placed.tokens?.div_ceil(block) + 1)
            })
            .collect();
        let count = u64::try_from(sizes.len()).ok().filter(|count| *count > 0)?;
        Some(sizes.iter().sum::<u64>().div_ceil(count))
    }

    /// What every connected engine can still take. The size of a waiting
    /// request is unknown until the engine has counted its tokens, so the
    /// running ones stand in for it.
    fn spaces(&self) -> Vec<Space> {
        let typical = self.typical_blocks().filter(|_| self.config.watches_memory);
        self.replicas
            .iter()
            .filter(|(_, replica)| replica.is_connected())
            .map(|(index, replica)| {
                let placed = self.placed_on(*index);
                let fits = match (typical, &replica.stats) {
                    // An idle engine measures nothing; all its memory is free.
                    (Some(typical), _) if placed == 0 => replica.hello.blocks_total / typical,
                    (Some(typical), Some((measured, stats))) => {
                        let unmeasured = self.unmeasured_on(*index, *measured);
                        (stats.blocks_free / typical).saturating_sub(unmeasured)
                    }
                    _ => u64::MAX,
                };
                Space {
                    replica: *index,
                    generation: replica.generation,
                    placed,
                    places: replica.hello.max_sequences.saturating_sub(placed),
                    fits: u32::try_from(fits).unwrap_or(u32::MAX),
                }
            })
            .collect()
    }

    /// Sequences on a replica whose memory is not in the measurement of
    /// `measured` yet.
    fn unmeasured_on(&self, replica: u32, measured: Duration) -> u64 {
        self.entries
            .values()
            .filter(|entry| {
                entry.placed.is_some_and(|p| {
                    p.replica == replica && (p.tokens.is_none() || p.at >= measured)
                })
            })
            .map(|entry| u64::from(entry.sequences))
            .sum()
    }

    /// Sends each request to an engine that has room for it, among those to
    /// the one that then has the fewest sequences.
    fn place(&mut self, now: Duration, ids: &[RequestId], mut spaces: Vec<Space>) {
        let several = self.replicas.len() > 1;
        for id in ids {
            let Some(entry) = self.entries.get_mut(id) else {
                continue;
            };
            let sequences = entry.sequences;
            let target = spaces
                .iter_mut()
                .min_by_key(|space| (space.strain(sequences), space.placed, space.replica));
            let Some(space) = target else { return };
            space.take(sequences);
            entry.placed = Some(Placed {
                replica: space.replica,
                generation: space.generation,
                at: now,
                tokens: None,
                finished: false,
                capped: false,
            });
            let rank = several.then_some(space.replica);
            entry
                .progress
                .send_modify(|p| p.placement = Some(Placement { rank }));
        }
    }

    /// What each replica has to do for its running requests.
    fn work(&self, shares: &[RequestShare]) -> BTreeMap<u32, Work> {
        let mut work: BTreeMap<u32, Work> = BTreeMap::new();
        for share in shares {
            let Some(entry) = self.entries.get(&share.id) else {
                continue;
            };
            let Some(placed) = entry.placed else { continue };
            let work = work.entry(placed.replica).or_default();
            work.load += share.share * f64::from(entry.sequences);
            work.rules.push(Rule {
                id: entry.wire.clone(),
                user: entry.user.clone(),
                arrival: share.id.0,
                share: share.share,
                class: share.class,
                turn_secs: self.starvation.next_turn(share.id).as_secs_f64(),
                max_output_tokens: placed.capped.then_some(self.config.compact_output_tokens),
            });
        }
        work
    }

    /// Tells a replica everything, at no more than the limit it already has.
    /// The next decision raises it if the others leave room.
    fn send_snapshot(&mut self, index: u32) {
        let running = requests(&self.entries, Entry::is_started);
        let shares = divide(&self.policy, self.limit.positions, &running).requests();
        let work = self.work(&shares).remove(&index).unwrap_or_default();
        if let Some(replica) = self.replicas.get_mut(&index) {
            let limit = replica.limit_in_force().min(self.limit.positions);
            replica.send_snapshot(limit, self.config.timing, work.rules);
        }
    }

    /// Gives every connected replica its rules and its part of the limit.
    ///
    /// A replica gets a higher limit only from positions no other replica
    /// may still be using: the others must have confirmed a lower limit
    /// first. A replica that lost its connection keeps its positions.
    fn send_changes(&mut self, shares: &[RequestShare]) {
        let mut work = self.work(shares);
        let limit = self.limit.positions;
        let work: Vec<(u32, Work)> = self
            .replicas
            .keys()
            .map(|index| (*index, work.remove(index).unwrap_or_default()))
            .collect();
        let loads: Vec<f64> = work.iter().map(|(_, work)| work.load).collect();
        let parts = split_limit(limit, &loads);
        let limit = limit.max(parts.iter().sum());
        for ((index, work), target) in work.into_iter().zip(parts) {
            let taken: u32 = self
                .replicas
                .iter()
                .filter(|(other, _)| **other != index)
                .map(|(_, replica)| replica.limit_in_force())
                .fold(0, u32::saturating_add);
            if let Some(replica) = self.replicas.get_mut(&index).filter(|r| r.is_connected()) {
                let current = replica.limit_in_force();
                let allowed = current.max(limit.saturating_sub(taken));
                replica.send_changes(target.min(allowed), work.rules);
            }
        }
    }
}

/// What one connected engine can still take.
#[derive(Debug, Clone, Copy)]
struct Space {
    replica: u32,
    generation: u64,
    /// Sequences it has.
    placed: u32,
    /// Sequences it can still hold by its own limit.
    places: u32,
    /// Sequences its free memory holds.
    fits: u32,
}

impl Space {
    /// How hard more `sequences` are to take: 0 if there is room for another
    /// one afterwards, 1 if they just fit, 2 if they do not.
    fn strain(&self, sequences: u32) -> u8 {
        let room = self.places.min(self.fits);
        u8::from(room <= sequences) + u8::from(room < sequences)
    }

    fn take(&mut self, sequences: u32) {
        self.placed = self.placed.saturating_add(sequences);
        self.places = self.places.saturating_sub(sequences);
        self.fits = self.fits.saturating_sub(sequences);
    }
}

/// How many more sequences fit in all engines together.
fn room(spaces: &[Space]) -> Room {
    let sum = |room: fn(&Space) -> u32| spaces.iter().map(room).fold(0, u32::saturating_add);
    Room {
        assured: sum(|space| space.places.min(space.fits)),
        // The room of one request is kept for the next assured one.
        others: sum(|space| space.places.min(space.fits.saturating_sub(1))),
    }
}

/// The running requests of one replica.
#[derive(Debug, Default)]
struct Work {
    /// Positions they hold together.
    load: f64,
    rules: Vec<Rule>,
}

impl Entry {
    fn is_started(&self) -> bool {
        self.placed.is_some()
    }

    fn saw_first_token(&self) {
        self.progress.send_modify(|p| p.first_token = true);
    }

    /// Stops the request if its context is larger than `limit` tokens and it
    /// has produced nothing yet. A compact one may continue, but only reduce.
    fn limit_context(&mut self, limit: u64) {
        let Some(placed) = self.placed.as_mut() else {
            return;
        };
        let Some(tokens) = placed.tokens.filter(|tokens| *tokens > limit) else {
            return;
        };
        let progress = *self.progress.borrow();
        if progress.first_token || progress.refusal.is_some() {
            return;
        }
        if self.compact {
            placed.capped = true;
        } else {
            self.progress
                .send_modify(|p| p.refusal = Some(Refusal { tokens, limit }));
        }
    }
}

/// The entries as the allocator sees them, oldest first.
fn requests(
    entries: &BTreeMap<RequestId, Entry>,
    include: impl Fn(&Entry) -> bool,
) -> Vec<Request<'_>> {
    entries
        .iter()
        .filter(|(_, entry)| include(entry))
        .map(|(id, entry)| Request {
            id: *id,
            user: &entry.user,
            sequences: entry.sequences,
            started: entry.is_started(),
            compact: entry.compact,
        })
        .collect()
}
