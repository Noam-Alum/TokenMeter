//! Policies, requests and the plan's example benchmark for the tests.
#![allow(
    dead_code,
    reason = "each test binary uses a different part of this module"
)]

use std::fs;

use tokenmeter_allocator::{
    Class, Division, Ledger, Request, RequestId, Room, SpeedTable, admit, divide,
};
use tokenmeter_config::Policy;

/// `(name, contents of config.yaml, members)`.
pub type GroupFiles<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

/// Memory is not a limit.
pub const UNLIMITED: Room = Room {
    assured: u32::MAX,
    others: u32::MAX,
};

/// Loads a policy from its groups; members are `(name, other fields)`. A
/// member's identity is its file label.
pub fn policy(groups: &[GroupFiles<'_>]) -> Policy {
    let root = tempfile::tempdir().expect("temp dir");
    for (group, config, members) in groups {
        let dir = root.path().join(group);
        fs::create_dir(&dir).expect("create group");
        fs::write(dir.join("config.yaml"), config).expect("write group");
        for (member, fields) in *members {
            let yaml = format!("name: {member}\n{fields}\n");
            fs::write(dir.join(format!("{member}.yaml")), yaml).expect("write member");
        }
    }
    Policy::load(root.path()).expect("valid policy")
}

/// The plan's illustration table: six points joined by straight lines.
pub fn example_table() -> SpeedTable {
    let points = [
        (1.0, 60.0),
        (20.0, 50.0),
        (40.0, 40.0),
        (60.0, 30.0),
        (80.0, 24.0),
        (100.0, 20.0),
    ];
    let rates = (1..=100)
        .map(|n| {
            let n = f64::from(n);
            let pair = points
                .windows(2)
                .find(|pair| n <= pair[1].0)
                .expect("within the table");
            let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
            y0 + (y1 - y0) * (n - x0) / (x1 - x0)
        })
        .collect();
    SpeedTable::new(rates).expect("valid table")
}

/// Requests in arrival order: `(user, count, started)`.
pub fn requests<'a>(batches: &[(&'a str, usize, bool)]) -> Vec<Request<'a>> {
    batches
        .iter()
        .flat_map(|&(user, count, started)| std::iter::repeat_n((user, started), count))
        .zip(0..)
        .map(|((user, started), id)| Request {
            id: RequestId(id),
            user,
            sequences: 1,
            started,
            compact: false,
        })
        .collect()
}

pub fn unit_share(division: &Division<'_>, group: &str) -> f64 {
    division
        .units
        .iter()
        .filter(|unit| unit.group.is_some_and(|g| g.name() == group))
        .map(|unit| unit.share)
        .sum()
}

pub fn user_share(division: &Division<'_>, user: &str) -> f64 {
    division
        .units
        .iter()
        .flat_map(|unit| &unit.users)
        .filter(|share| share.user == user)
        .map(|share| share.share())
        .sum()
}

/// Shares of one user's requests in `class`, oldest first.
pub fn shares_of(
    division: &Division<'_>,
    requests: &[Request<'_>],
    user: &str,
    class: Class,
) -> Vec<f64> {
    division
        .requests()
        .iter()
        .filter(|share| {
            share.class == class && requests.iter().any(|r| r.id == share.id && r.user == user)
        })
        .map(|share| share.share)
        .collect()
}

/// Starts what may start and returns how many requests of each user run.
pub fn start(policy: &Policy, positions: u32, requests: &mut [Request<'_>]) {
    let started = admit(
        &divide(policy, positions, requests),
        &Ledger::default(),
        UNLIMITED,
        false,
    );
    for request in requests.iter_mut() {
        request.started |= started.contains(&request.id);
    }
}

pub fn running(requests: &[Request<'_>], user: &str) -> usize {
    requests
        .iter()
        .filter(|r| r.started && r.user == user)
        .count()
}

#[track_caller]
pub fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 0.005,
        "{actual} is not {expected}"
    );
}
