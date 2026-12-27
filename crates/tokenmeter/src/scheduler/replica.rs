//! One engine: what it was told, what it confirmed, and what it measured.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use super::protocol::{Hello, Rule, Stats, Timing, ToPlugin};

/// How long a measurement counts. The plugin sends two per second while the
/// engine works and none while it is idle.
const FRESH: Duration = Duration::from_secs(2);

/// An engine that has connected at least once.
///
/// It outlives its connection: while the connection is down the engine keeps
/// running under the last rules, so its positions stay taken.
#[derive(Debug)]
pub(super) struct Replica {
    pub(super) hello: Hello,
    /// Counts engine restarts, to recognize requests of an earlier engine.
    pub(super) generation: u64,
    /// Set while connected, with the number of the connection.
    connection: Option<(u64, UnboundedSender<ToPlugin>)>,
    version: u64,
    /// Limits the engine may still be applying: the last confirmed one
    /// first, then every one sent since.
    limits: VecDeque<(u64, u32)>,
    rules: HashMap<String, Rule>,
    /// The last measurements and when they arrived.
    pub(super) stats: Option<(Duration, Stats)>,
}

impl Replica {
    pub(super) fn new(hello: Hello) -> Self {
        Self {
            hello,
            generation: 0,
            connection: None,
            version: 0,
            limits: VecDeque::new(),
            rules: HashMap::new(),
            stats: None,
        }
    }

    /// Takes over a new connection. An engine that restarted since the last
    /// one holds none of the old requests.
    pub(super) fn connect(
        &mut self,
        connection: u64,
        hello: Hello,
        sender: UnboundedSender<ToPlugin>,
    ) {
        if self.hello.epoch != hello.epoch {
            self.generation += 1;
            self.limits.clear();
            self.stats = None;
        }
        self.hello = hello;
        self.connection = Some((connection, sender));
    }

    /// Ends the connection if it is still the current one.
    pub(super) fn disconnect(&mut self, connection: u64) -> bool {
        let current = self.is_current(connection);
        if current {
            self.connection = None;
        }
        current
    }

    pub(super) fn is_current(&self, connection: u64) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|(c, _)| *c == connection)
    }

    pub(super) fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    /// The last measurements, if the engine is connected and working.
    pub(super) fn fresh(&self, now: Duration) -> Option<Stats> {
        let (at, stats) = self.stats.filter(|_| self.is_connected())?;
        (now.saturating_sub(at) <= FRESH).then_some(stats)
    }

    /// The highest limit the engine may be applying right now.
    pub(super) fn limit_in_force(&self) -> u32 {
        self.limits
            .iter()
            .map(|(_, limit)| *limit)
            .max()
            .unwrap_or(0)
    }

    pub(super) fn acknowledged(&mut self, version: u64) {
        while self.limits.get(1).is_some_and(|(sent, _)| *sent <= version) {
            self.limits.pop_front();
        }
    }

    /// Sends everything, for a new connection or after a failed update.
    pub(super) fn send_snapshot(&mut self, limit: u32, timing: Timing, rules: Vec<Rule>) {
        self.version += 1;
        self.send(limit, |epoch, version| ToPlugin::Snapshot {
            epoch,
            version,
            limit,
            timing,
            requests: rules.clone(),
        });
        self.rules = rules
            .into_iter()
            .map(|rule| (rule.id.clone(), rule))
            .collect();
    }

    /// Sends the difference to what the engine was last told, if any.
    pub(super) fn send_changes(&mut self, limit: u32, rules: Vec<Rule>) {
        let new: HashMap<String, Rule> = rules
            .into_iter()
            .map(|rule| (rule.id.clone(), rule))
            .collect();
        let mut set: Vec<Rule> = new
            .values()
            .filter(|rule| self.rules.get(&rule.id) != Some(rule))
            .cloned()
            .collect();
        set.sort_by_key(|rule| rule.arrival);
        let remove: Vec<String> = self
            .rules
            .keys()
            .filter(|id| !new.contains_key(*id))
            .cloned()
            .collect();
        let last_limit = self.limits.back().map(|(_, limit)| *limit);
        if set.is_empty() && remove.is_empty() && last_limit == Some(limit) {
            return;
        }
        self.version += 1;
        self.send(limit, |epoch, version| ToPlugin::Update {
            epoch,
            version,
            limit,
            set,
            remove,
        });
        self.rules = new;
    }

    fn send(&mut self, limit: u32, message: impl FnOnce(String, u64) -> ToPlugin) {
        if let Some((_, sender)) = &self.connection {
            // Fails only when the connection is ending; the next one starts
            // with a snapshot.
            let _ = sender.send(message(self.hello.epoch.clone(), self.version));
            self.limits.push_back((self.version, limit));
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::*;

    fn hello(epoch: &str) -> Hello {
        Hello {
            protocol: 1,
            replica: 0,
            epoch: epoch.to_owned(),
            setup: Default::default(),
            max_sequences: 256,
            block_size: 16,
            blocks_total: 1000,
            requests: Vec::new(),
        }
    }

    fn connected() -> (Replica, UnboundedReceiver<ToPlugin>) {
        let (sender, receiver) = unbounded_channel();
        let mut replica = Replica::new(hello("a"));
        replica.connect(1, hello("a"), sender);
        (replica, receiver)
    }

    #[test]
    fn a_lower_limit_counts_only_once_confirmed() {
        let (mut replica, _receiver) = connected();
        replica.send_changes(60, Vec::new());
        replica.acknowledged(1);
        assert_eq!(replica.limit_in_force(), 60);
        replica.send_changes(20, Vec::new());
        replica.send_changes(30, Vec::new());
        assert_eq!(replica.limit_in_force(), 60, "still running under 60");
        replica.acknowledged(2);
        assert_eq!(replica.limit_in_force(), 30);
        replica.acknowledged(3);
        assert_eq!(replica.limit_in_force(), 30);
    }

    #[test]
    fn a_lost_connection_keeps_the_limit_and_a_restart_clears_it() {
        let (mut replica, _receiver) = connected();
        replica.send_changes(60, Vec::new());
        assert!(replica.disconnect(1));
        assert_eq!(replica.limit_in_force(), 60);
        let (sender, _receiver) = unbounded_channel();
        replica.connect(2, hello("a"), sender.clone());
        assert_eq!((replica.generation, replica.limit_in_force()), (0, 60));
        assert!(!replica.disconnect(1), "an old connection ends late");
        replica.connect(3, hello("b"), sender);
        assert_eq!((replica.generation, replica.limit_in_force()), (1, 0));
    }

    #[test]
    fn nothing_is_sent_when_nothing_changed() {
        let (mut replica, mut receiver) = connected();
        replica.send_changes(60, Vec::new());
        replica.send_changes(60, Vec::new());
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
    }
}
