//! How many requests are selected per decode step.
//!
//! Every selected request runs at the step rate, and the step rate falls as
//! more are selected. A promised speed therefore limits how many may run.

use std::time::Duration;

use tokenmeter_config::Percent;

use crate::SpeedTable;
use crate::division::{EPSILON, whole_down};

/// The operator's limits on the number of running requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveBounds {
    /// No speed level lowers the limit below this.
    pub min: u32,
    /// The limit without any speed level. Wins if it is below `min`.
    pub max: u32,
}

/// The number of requests selected per step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunningLimit {
    /// Positions to divide.
    pub positions: u32,
    /// Step rate that must hold, in tokens per second per request. `None`
    /// when no running request has a speed promise.
    pub required_rate: Option<f64>,
}

/// The running limit while `level` is the highest level that must hold.
///
/// Without a benchmark `table` a level has no known speed, so it limits
/// nothing.
pub fn running_limit(
    table: Option<&SpeedTable>,
    bounds: ActiveBounds,
    level: Percent,
) -> RunningLimit {
    let unlimited = RunningLimit {
        positions: bounds.max,
        required_rate: None,
    };
    let Some(table) = table.filter(|_| !level.is_zero()) else {
        return unlimited;
    };
    let target = table.target(level);
    let positions = table
        .most_running_at(target)
        .unwrap_or(0)
        .max(bounds.min)
        .min(bounds.max);
    RunningLimit {
        positions,
        // At `min` the server may be slower than the target; that speed is
        // then what the level gives.
        required_rate: Some(target.min(table.rate(positions))),
    }
}

/// Splits `limit` positions over engines in proportion to the shares their
/// requests hold (`loads`), in whole positions.
///
/// An engine with a share gets at least one position, or its requests would
/// never run. The parts can so exceed `limit`, by less than one for each
/// engine that is owed less than a whole one. That slows nobody down: an
/// engine that runs a single request is at its fastest.
pub fn split_limit(limit: u32, loads: &[f64]) -> Vec<u32> {
    if let [_] = loads {
        return vec![limit];
    }
    // Loads add up to at most the limit.
    let mut parts: Vec<u32> = loads
        .iter()
        .map(|load| whole_down(*load).max(u32::from(*load > EPSILON)))
        .collect();
    let left = limit.saturating_sub(parts.iter().sum());
    let mut rest: Vec<(usize, f64)> = loads
        .iter()
        .zip(&parts)
        .map(|(load, part)| load - f64::from(*part))
        .enumerate()
        .filter(|(_, rest)| *rest > EPSILON)
        .collect();
    rest.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (i, _) in rest.into_iter().zip(0..left).map(|(rest, _)| rest) {
        parts[i] += 1;
    }
    parts
}

/// Measured speed must exceed the required one by this much before the limit
/// is raised again, so that it does not swing around the requirement.
const WELL_ABOVE: f64 = 1.1;

/// Keeps the running limit steady over time.
///
/// Lowering is immediate. Raising waits until the lower limit has not been
/// needed for the hold time, because agents send requests in bursts. When the
/// measured step rate stays below the required one, the limit goes below the
/// table's value one step at a time, and returns when there is room again.
///
/// Times are durations since any fixed moment the caller chooses.
#[derive(Debug, Clone)]
pub struct LimitControl {
    hold: Duration,
    current: RunningLimit,
    /// Since when a higher limit than `current` would do.
    raise_since: Option<Duration>,
    /// Steps below the table's value.
    correction: u32,
    /// Since when the measured rate has been too low (`true`) or well above
    /// the requirement (`false`).
    drift: Option<(bool, Duration)>,
}

impl LimitControl {
    /// Starts at the unlimited value.
    pub fn new(bounds: ActiveBounds, hold: Duration) -> Self {
        Self {
            hold,
            current: running_limit(None, bounds, Percent::default()),
            raise_since: None,
            correction: 0,
            drift: None,
        }
    }

    /// Applies the limit needed now and returns the one in force.
    pub fn update(
        &mut self,
        now: Duration,
        needed: RunningLimit,
        bounds: ActiveBounds,
    ) -> RunningLimit {
        if needed.positions > self.current.positions {
            let since = *self.raise_since.get_or_insert(now);
            if now.saturating_sub(since) >= self.hold {
                self.replace(needed);
            }
        } else {
            if needed != self.current {
                self.replace(needed);
            }
            self.raise_since = None;
        }
        self.in_force(bounds)
    }

    /// Takes a measured step rate, in tokens per second per request, with
    /// `active` requests selected per step. The change shows in the next
    /// [`update`](Self::update).
    pub fn measured(&mut self, now: Duration, rate: f64, active: u32, bounds: ActiveBounds) {
        let Some(required) = self.current.required_rate else {
            self.drift = None;
            return;
        };
        let direction = if rate < required {
            Some(true)
        } else if rate > required * WELL_ABOVE && self.correction > 0 {
            Some(false)
        } else {
            None
        };
        let Some(too_slow) = direction else {
            self.drift = None;
            return;
        };
        let since = match self.drift {
            Some((same, since)) if same == too_slow => since,
            _ => {
                self.drift = Some((too_slow, now));
                now
            }
        };
        if now.saturating_sub(since) < self.hold {
            return;
        }
        self.drift = Some((too_slow, now));
        if too_slow {
            // Fewer may be running than the limit allows; the next step down
            // has to start from what runs, or it would change nothing.
            let limit = self.in_force(bounds).positions.min(active.max(1));
            let lower = limit.saturating_sub(1).max(bounds.min);
            self.correction = self.current.positions.saturating_sub(lower);
        } else {
            self.correction -= 1;
        }
    }

    fn replace(&mut self, limit: RunningLimit) {
        self.current = limit;
        self.raise_since = None;
        self.correction = 0;
        self.drift = None;
    }

    fn in_force(&self, bounds: ActiveBounds) -> RunningLimit {
        RunningLimit {
            positions: self
                .current
                .positions
                .saturating_sub(self.correction)
                .max(bounds.min)
                .min(bounds.max),
            ..self.current
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_split_by_load() {
        assert_eq!(split_limit(60, &[12.0]), [60]);
        assert_eq!(split_limit(60, &[30.0, 30.0]), [30, 30]);
        assert_eq!(split_limit(5, &[2.5, 2.5]), [3, 2]);
        assert_eq!(split_limit(100, &[1.0, 0.0]), [1, 0]);
        let parts = split_limit(7, &[2.4, 2.4, 2.2]);
        assert_eq!(parts.iter().sum::<u32>(), 7);
    }

    #[test]
    fn an_engine_with_a_share_always_gets_a_position() {
        assert_eq!(split_limit(20, &[19.6, 0.4]), [19, 1]);
        assert_eq!(split_limit(100, &[19.0, 0.4]), [19, 1]);
        assert_eq!(split_limit(20, &[19.5, 0.25, 0.25]), [19, 1, 1]);
        assert_eq!(split_limit(1, &[0.5, 0.5]), [1, 1]);
    }
}
