//! Rules that depend on time, driven with explicit times.

mod common;

use std::time::Duration;

use common::example_table;
use tokenmeter_allocator::{
    ActiveBounds, LimitControl, RequestId, RunningLimit, Starvation, TurnRule, running_limit,
};
use tokenmeter_config::Percent;

const BOUNDS: ActiveBounds = ActiveBounds { min: 20, max: 100 };

fn secs(value: u64) -> Duration {
    Duration::from_secs(value)
}

fn needed(level: u8) -> RunningLimit {
    let level = Percent::try_from(level).expect("valid");
    running_limit(Some(&example_table()), BOUNDS, level)
}

#[test]
fn lowering_is_immediate_and_raising_waits_for_the_hold_time() {
    let mut control = LimitControl::new(BOUNDS, secs(5));
    let mut at = |time, level| control.update(secs(time), needed(level), BOUNDS).positions;
    assert_eq!(at(0, 0), 100);
    assert_eq!(at(1, 50), 60);
    assert_eq!(at(10, 0), 60, "the assured request just ended");
    assert_eq!(at(14, 0), 60);
    // Another burst: the hold starts again when it ends.
    assert_eq!(at(14, 50), 60);
    assert_eq!(at(16, 0), 60);
    assert_eq!(at(20, 0), 60);
    assert_eq!(at(21, 0), 100);
}

#[test]
fn a_slow_server_lowers_the_limit_and_a_fast_one_returns_it() {
    let mut control = LimitControl::new(BOUNDS, secs(5));
    let limit =
        |control: &mut LimitControl, time| control.update(secs(time), needed(50), BOUNDS).positions;
    assert_eq!(limit(&mut control, 0), 60);
    // Below the required 30 T/s, but not for long enough yet.
    control.measured(secs(1), 28.0, 60, BOUNDS);
    control.measured(secs(5), 28.0, 60, BOUNDS);
    assert_eq!(limit(&mut control, 5), 60);
    control.measured(secs(6), 28.0, 60, BOUNDS);
    assert_eq!(limit(&mut control, 6), 59);
    control.measured(secs(11), 29.0, 59, BOUNDS);
    assert_eq!(limit(&mut control, 11), 58);
    // At the required rate nothing changes.
    for time in 12..30 {
        control.measured(secs(time), 30.5, 58, BOUNDS);
    }
    assert_eq!(limit(&mut control, 30), 58);
    // Well above it, the limit returns, but never past the table's value.
    for time in 30..60 {
        control.measured(secs(time), 40.0, 58, BOUNDS);
    }
    assert_eq!(limit(&mut control, 60), 60);
}

#[test]
fn correction_starts_from_what_runs_and_stops_at_min_active() {
    let mut control = LimitControl::new(BOUNDS, secs(0));
    control.update(secs(0), needed(50), BOUNDS);
    // Only 30 run, so a limit of 59 would change nothing.
    control.measured(secs(1), 10.0, 30, BOUNDS);
    let limit = |control: &mut LimitControl| control.update(secs(1), needed(50), BOUNDS).positions;
    assert_eq!(limit(&mut control), 29);
    for _ in 0..50 {
        control.measured(secs(1), 10.0, 100, BOUNDS);
    }
    assert_eq!(limit(&mut control), BOUNDS.min);
}

const RULE: TurnRule = TurnRule {
    first: Duration::from_secs(5),
    growth: 1.5,
};

// The plan: 5, 7.5, 11.25, 16.9 seconds and so on, without a limit.
#[test]
fn turns_grow_by_half_each_time_a_request_is_brought_back() {
    let turns: Vec<f64> = (1..=4).map(|n| RULE.turn(n).as_secs_f64()).collect();
    assert_eq!(turns, [5.0, 7.5, 11.25, 16.875]);
    assert!(RULE.turn(20) > secs(3600));
    assert_eq!(RULE.turn(u32::MAX), Duration::MAX);
}

#[test]
fn starvation_begins_with_a_return_and_ends_after_a_quiet_round() {
    let mut memory = Starvation::new(RULE);
    let (a, b) = (RequestId(1), RequestId(2));
    memory.moved_out(secs(10), a);
    assert!(
        !memory.is_starved(secs(10)),
        "moving out once is not starvation"
    );
    memory.brought_back(secs(12), a);
    assert!(memory.is_starved(secs(12)));
    assert_eq!(memory.next_turn(a), Duration::from_millis(7500));
    assert_eq!(
        memory.next_turn(b),
        secs(5),
        "each request has its own turn"
    );

    // While something is out, the starvation continues.
    memory.moved_out(secs(13), b);
    assert!(memory.is_starved(secs(60)));
    memory.brought_back(secs(60), b);
    assert!(memory.is_starved(secs(64)));
    assert!(!memory.is_starved(secs(65)), "5 seconds without a move");
    assert_eq!(memory.next_turn(a), secs(5), "back to normal");
}

#[test]
fn a_request_that_ends_while_out_of_memory_does_not_prolong_starvation() {
    let mut memory = Starvation::new(RULE);
    let (a, b) = (RequestId(1), RequestId(2));
    memory.moved_out(secs(0), a);
    memory.brought_back(secs(1), a);
    memory.moved_out(secs(2), b);
    memory.ended(b);
    assert!(memory.is_starved(secs(6)));
    assert!(!memory.is_starved(secs(7)));
}
