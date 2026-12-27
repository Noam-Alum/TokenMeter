//! Which waiting requests start, and shares over time.

mod common;

use std::collections::HashMap;

use common::*;
use tokenmeter_allocator::{Ledger, Request, RequestId, Room, admit, divide};
use tokenmeter_config::Policy;

fn two_groups() -> Policy {
    policy(&[
        (
            "cp",
            "priority: 5\npromised_tps: 30\nspeed_level: 50",
            &[
                ("alon", "priority: 2\nassured_requests: 2"),
                ("talya", "priority: 5\nassured_requests: 2"),
            ],
        ),
        (
            "lend",
            "priority: 1\npromised_tps: 0",
            &[("borrower", "priority: 1"), ("other", "priority: 1")],
        ),
    ])
}

fn started(policy: &Policy, positions: u32, requests: &[Request<'_>], room: Room) -> Vec<u64> {
    admit(
        &divide(policy, positions, requests),
        &Ledger::default(),
        room,
        false,
    )
    .into_iter()
    .map(|id| id.0)
    .collect()
}

#[test]
fn starts_only_as_many_as_there_are_positions() {
    let policy = two_groups();
    let mut requests = requests(&[("borrower", 150, false)]);
    start(&policy, 100, &mut requests);
    assert_eq!(running(&requests, "borrower"), 100);
    assert!(requests[..100].iter().all(|r| r.started), "oldest first");
    start(&policy, 100, &mut requests);
    assert_eq!(running(&requests, "borrower"), 100, "the rest stays queued");
}

// Many users with one request each: nobody is owed a whole position, so the
// lenders' requests must not keep the promised group out.
#[test]
fn a_promised_group_of_many_small_users_starts_at_once() {
    let names: Vec<String> = (0..7).map(|i| format!("cp{i}")).collect();
    let members: Vec<_> = names.iter().map(|n| (n.as_str(), "priority: 1")).collect();
    let policy = policy(&[
        ("cp", "priority: 1\npromised_tps: 30", &members),
        (
            "lend",
            "priority: 1\npromised_tps: 70",
            &[("borrower", "priority: 1")],
        ),
    ]);
    let mut batches = vec![("borrower", 10, true)];
    batches.extend(names.iter().map(|name| (name.as_str(), 1, false)));
    let requests = requests(&batches);
    assert_eq!(started(&policy, 10, &requests, UNLIMITED), [10, 11, 12]);
}

#[test]
fn a_promise_smaller_than_one_position_still_starts() {
    let policy = policy(&[
        (
            "tiny",
            "priority: 1\npromised_tps: 3",
            &[("small", "priority: 1")],
        ),
        (
            "big",
            "priority: 1\npromised_tps: 97",
            &[("large", "priority: 1")],
        ),
    ]);
    let requests = requests(&[("large", 50, true), ("small", 1, false)]);
    assert_eq!(started(&policy, 10, &requests, UNLIMITED), [50]);
}

#[test]
fn a_user_owed_whole_positions_takes_turns_with_a_user_holding_too_many() {
    let policy = two_groups();
    let requests = requests(&[("borrower", 10, true), ("other", 20, false)]);
    let ids = started(&policy, 10, &requests, UNLIMITED);
    assert_eq!(ids, [10, 11, 12, 13, 14]);
}

#[test]
fn equal_users_without_a_whole_position_wait_for_a_free_one() {
    let policy = policy(&[]);
    let names: Vec<String> = (0..50).map(|i| format!("u{i}")).collect();
    let batches: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), 1, i < 10))
        .collect();
    let mut requests = requests(&batches);
    assert!(started(&policy, 10, &requests, UNLIMITED).is_empty());
    requests.remove(3);
    assert_eq!(started(&policy, 10, &requests, UNLIMITED), [10]);
}

#[test]
fn short_memory_keeps_room_for_the_next_assured_request() {
    let policy = two_groups();
    let requests = requests(&[
        ("other", 1, true),
        ("borrower", 5, false),
        ("alon", 5, false),
    ]);
    let room = |assured, others| Room { assured, others };
    // Assured requests first, although they arrived last.
    assert_eq!(started(&policy, 60, &requests, room(4, 3)), [6, 7, 8]);
    assert_eq!(started(&policy, 60, &requests, room(1, 0)), [6]);
    assert!(started(&policy, 60, &requests, room(0, 0)).is_empty());
}

// Section 4.3: unmet promises are restored before new loans are made, even
// if the borrower is further from its share.
#[test]
fn short_memory_goes_to_unmet_promises_before_loans() {
    let policy = policy(&[
        (
            "big",
            "priority: 9\npromised_tps: 10",
            &[("ben", "priority: 1")],
        ),
        (
            "small",
            "priority: 1\npromised_tps: 10",
            &[("sam", "priority: 1")],
        ),
    ]);
    let requests = requests(&[
        ("ben", 10, true),
        ("sam", 5, true),
        ("ben", 60, false),
        ("sam", 5, false),
    ]);
    let room = |others| Room {
        assured: others,
        others,
    };
    let ids = started(&policy, 100, &requests, room(5));
    assert_eq!(ids, [75, 76, 77, 78, 79]);
    assert_eq!(started(&policy, 100, &requests, room(6)).last(), Some(&15));
}

#[test]
fn an_empty_engine_takes_one_request_whatever_the_estimate_says() {
    let policy = two_groups();
    let requests = requests(&[("borrower", 3, false)]);
    let none = Room {
        assured: 0,
        others: 0,
    };
    assert_eq!(started(&policy, 60, &requests, none), [0]);
}

#[test]
fn compact_requests_go_first_only_while_asked() {
    let policy = two_groups();
    let mut requests = requests(&[("borrower", 1, true), ("borrower", 3, false)]);
    requests[3].compact = true;
    let division = divide(&policy, 2, &requests);
    let first = |compact_first| admit(&division, &Ledger::default(), UNLIMITED, compact_first)[0];
    assert_eq!(first(false), RequestId(1));
    assert_eq!(first(true), RequestId(3));
}

#[test]
fn a_request_for_several_answers_needs_several_positions() {
    let policy = two_groups();
    let mut requests = requests(&[("borrower", 1, true), ("other", 1, true)]);
    requests[0].sequences = 4;
    let division = divide(&policy, 3, &requests);
    assert_close(user_share(&division, "borrower"), 2.0);
    let shares = division.requests();
    assert_close(shares[0].share, 0.5);
    assert_close(shares[1].share, 1.0);
}

/// Runs users who always have one request in flight, each needing `work`
/// position-seconds, and returns the service each user got.
fn simulate<'a>(
    policy: &Policy,
    positions: u32,
    users: &[(&'a str, f64)],
    seconds: u32,
) -> HashMap<&'a str, f64> {
    let work: HashMap<&str, f64> = users.iter().copied().collect();
    let mut ledger = Ledger::default();
    let mut next_id = 0;
    let mut arrive = |user: &'a str| {
        next_id += 1;
        Request {
            id: RequestId(next_id),
            user,
            sequences: 1,
            started: false,
            compact: false,
        }
    };
    let mut live: Vec<(Request<'a>, f64)> =
        users.iter().map(|&(user, _)| (arrive(user), 0.0)).collect();
    let mut service = HashMap::new();

    for _ in 0..seconds {
        let all: Vec<_> = live.iter().map(|(request, _)| *request).collect();
        let entitled = divide(policy, positions, &all);
        let starts = admit(&entitled, &ledger, UNLIMITED, false);
        for (request, _) in &mut live {
            request.started |= starts.contains(&request.id);
        }
        let running: Vec<_> = live
            .iter()
            .map(|(request, _)| *request)
            .filter(|request| request.started)
            .collect();
        let served = divide(policy, positions, &running);
        ledger.follow(&entitled, &served);
        ledger.advance(1.0);
        for share in served.requests() {
            let (request, done) = live
                .iter_mut()
                .find(|(request, _)| request.id == share.id)
                .expect("running");
            *done += share.share;
            *service.entry(request.user).or_insert(0.0) += share.share;
            if *done >= work[request.user] {
                (*request, *done) = (arrive(request.user), 0.0);
            }
        }
    }
    service
}

// One request per user is the case where weights cannot act through the
// number of running requests: only the account of past service gives 5:2.
#[test]
fn single_request_users_get_their_ratio_over_time() {
    let names: Vec<(String, u32)> = (0..20)
        .map(|i| (format!("u{i}"), if i % 2 == 0 { 5 } else { 2 }))
        .collect();
    let fields: Vec<String> = names
        .iter()
        .map(|(_, p)| format!("priority: {p}"))
        .collect();
    let members: Vec<_> = names
        .iter()
        .zip(&fields)
        .map(|((name, _), fields)| (name.as_str(), fields.as_str()))
        .collect();
    let policy = policy(&[("g", "priority: 1\npromised_tps: 100", &members)]);
    let users: Vec<_> = names
        .iter()
        .map(|(name, _)| (name.as_str(), 10.0))
        .collect();

    let service = simulate(&policy, 4, &users, 20_000);
    let total = |priority| -> f64 {
        names
            .iter()
            .filter(|(_, p)| *p == priority)
            .map(|(name, _)| service.get(name.as_str()).copied().unwrap_or(0.0))
            .sum()
    };
    let ratio = total(5) / total(2);
    assert!((ratio - 2.5).abs() < 0.1, "5:2 became {ratio:.2}:1");
    let sum = total(5) + total(2);
    assert!(sum > 0.99 * 4.0 * 20_000.0, "positions stayed empty: {sum}");
}

// Equal users with requests of different sizes get equal service.
#[test]
fn long_requests_do_not_earn_more_service() {
    let policy = policy(&[]);
    let users = [("long", 60.0), ("short-a", 5.0), ("short-b", 5.0)];
    let service = simulate(&policy, 2, &users, 20_000);
    for (user, _) in users {
        let share = service[user] / 40_000.0;
        assert!((share - 1.0 / 3.0).abs() < 0.02, "{user} got {share:.3}");
    }
}
