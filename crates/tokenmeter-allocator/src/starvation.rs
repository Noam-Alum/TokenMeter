//! Longer turns while memory is short.
//!
//! Memory is starved when a round of turns cannot be completed without
//! moving the same request out of memory and back. Each time a request is
//! brought back its turn grows, so less time goes into moving contexts.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::RequestId;

/// How long a request runs after it is brought back into memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnRule {
    /// The first turn.
    pub first: Duration,
    /// Factor for each further time; at least 1.
    pub growth: f64,
}

impl TurnRule {
    /// The turn of a request brought back for the `returns`-th time. Grows
    /// without limit; an unrepresentable length becomes the longest one.
    pub fn turn(&self, returns: u32) -> Duration {
        let exponent = f64::from(returns.saturating_sub(1));
        Duration::try_from_secs_f64(self.first.as_secs_f64() * self.growth.powf(exponent))
            .unwrap_or(Duration::MAX)
    }
}

/// Follows requests out of memory and back.
///
/// Times are durations since any fixed moment the caller chooses.
#[derive(Debug, Clone)]
pub struct Starvation {
    rule: TurnRule,
    /// How often each request has come back since memory became short.
    returns: HashMap<RequestId, u32>,
    out: HashSet<RequestId>,
    last_move: Duration,
}

impl Starvation {
    /// Starts with enough memory.
    pub fn new(rule: TurnRule) -> Self {
        Self {
            rule,
            returns: HashMap::new(),
            out: HashSet::new(),
            last_move: Duration::ZERO,
        }
    }

    /// The request's context left memory.
    pub fn moved_out(&mut self, now: Duration, id: RequestId) {
        self.out.insert(id);
        self.last_move = now;
    }

    /// The request's context is back in memory.
    pub fn brought_back(&mut self, now: Duration, id: RequestId) {
        if self.out.remove(&id) {
            *self.returns.entry(id).or_insert(0) += 1;
            self.last_move = now;
        }
    }

    /// Whether the request's context is out of memory.
    pub fn is_out(&self, id: RequestId) -> bool {
        self.out.contains(&id)
    }

    /// The request has ended.
    pub fn ended(&mut self, id: RequestId) {
        self.out.remove(&id);
        self.returns.remove(&id);
    }

    /// The turn the request gets the next time it is brought back.
    pub fn next_turn(&self, id: RequestId) -> Duration {
        let returns = self.returns.get(&id).copied().unwrap_or(0);
        self.rule.turn(returns.saturating_add(1))
    }

    /// Whether memory is starved now. Turns return to normal when nothing is
    /// out of memory and the longest turn has passed without a move, because
    /// a full round then went by without one.
    pub fn is_starved(&mut self, now: Duration) -> bool {
        let Some(most) = self.returns.values().max() else {
            return false;
        };
        let round = self.rule.turn(*most);
        if self.out.is_empty() && now.saturating_sub(self.last_move) >= round {
            self.returns.clear();
            return false;
        }
        true
    }
}
