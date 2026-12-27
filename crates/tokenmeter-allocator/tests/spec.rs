//! Conformance with the developer specification, sections 3 to 5.
//!
//! With 100 positions, a share is a percentage of the endpoint, so on the
//! spec's 100 T/s endpoint it is also the rate in T/s.

mod common;

use common::*;
use tokenmeter_allocator::{Class, divide};

const BUSY: usize = 200;

/// Spec section 2: CP is promised 30%, Alon:Talya = 2:5.
fn cp_and_plan(plan_promise: u32) -> tokenmeter_config::Policy {
    policy(&[
        (
            "cp",
            "priority: 5\npromised_tps: 30",
            &[("alon", "priority: 2"), ("talya", "priority: 5")],
        ),
        (
            "e-plan",
            &format!("priority: 1\npromised_tps: {plan_promise}"),
            &[("planner", "priority: 1")],
        ),
    ])
}

// Section 5, row 1.
#[test]
fn cp_receives_its_promise_while_everyone_is_busy() {
    let policy = cp_and_plan(70);
    let requests = requests(&[
        ("planner", BUSY, true),
        ("alon", BUSY, true),
        ("talya", BUSY, true),
    ]);
    let division = divide(&policy, 100, &requests);
    assert_close(unit_share(&division, "cp"), 30.0);
    assert_close(user_share(&division, "alon"), 8.57);
    assert_close(user_share(&division, "talya"), 21.43);
}

// Section 5, row 2.
#[test]
fn cp_alone_uses_the_whole_endpoint() {
    let policy = cp_and_plan(70);
    let requests = requests(&[("alon", BUSY, true), ("talya", BUSY, true)]);
    let division = divide(&policy, 100, &requests);
    assert_close(unit_share(&division, "cp"), 100.0);
    assert_close(user_share(&division, "alon"), 28.57);
    assert_close(user_share(&division, "talya"), 71.43);
}

// Section 5, row 3.
#[test]
fn one_active_user_gets_everything() {
    let policy = cp_and_plan(70);
    let requests = requests(&[("talya", BUSY, true)]);
    let division = divide(&policy, 100, &requests);
    assert_close(user_share(&division, "talya"), 100.0);
    assert_close(user_share(&division, "alon"), 0.0);
}

// Section 3.1: extra share = free capacity × weight / sum of weights.
#[test]
fn surplus_is_shared_by_group_priority() {
    let policy = policy(&[
        (
            "a",
            "priority: 3\npromised_tps: 10",
            &[("ua", "priority: 1")],
        ),
        (
            "b",
            "priority: 1\npromised_tps: 10",
            &[("ub", "priority: 1")],
        ),
        (
            "idle",
            "priority: 9\npromised_tps: 80",
            &[("ui", "priority: 1")],
        ),
    ]);
    let busy = requests(&[("ua", BUSY, true), ("ub", BUSY, true)]);
    let division = divide(&policy, 100, &busy);
    assert_close(unit_share(&division, "a"), 10.0 + 60.0);
    assert_close(unit_share(&division, "b"), 10.0 + 20.0);

    // "When a group cannot use its full share, redistribute the remainder."
    let modest = requests(&[("ua", 25, true), ("ub", BUSY, true)]);
    let division = divide(&policy, 100, &modest);
    assert_close(unit_share(&division, "a"), 25.0);
    assert_close(unit_share(&division, "b"), 75.0);
}

// Section 3.2: a user's weight counts once across all their requests.
#[test]
fn more_requests_do_not_raise_a_users_share() {
    let policy = policy(&[(
        "g",
        "priority: 1\npromised_tps: 100",
        &[("many", "priority: 1"), ("few", "priority: 1")],
    )]);
    let requests = requests(&[("many", 90, true), ("few", 10, true)]);
    let division = divide(&policy, 10, &requests);
    assert_close(user_share(&division, "many"), 5.0);
    assert_close(user_share(&division, "few"), 5.0);
}

// Section 3.3: four groups get 25% each; a user entitled to 20% of one group
// gets 5% of the remainder. Group priority does not apply.
#[test]
fn out_of_band_groups_share_leftovers_equally() {
    let policy = policy(&[
        (
            "a",
            "priority: 9\npromised_tps: 0",
            &[("fifth", "priority: 1"), ("rest", "priority: 4")],
        ),
        (
            "b",
            "priority: 1\npromised_tps: 0",
            &[("ub", "priority: 1")],
        ),
        (
            "c",
            "priority: 5\npromised_tps: 0",
            &[("uc", "priority: 1")],
        ),
        (
            "d",
            "priority: 0\npromised_tps: 0",
            &[("ud", "priority: 1")],
        ),
    ]);
    let requests = requests(&[
        ("fifth", BUSY, true),
        ("rest", BUSY, true),
        ("ub", BUSY, true),
        ("uc", BUSY, true),
        ("ud", BUSY, true),
    ]);
    let division = divide(&policy, 100, &requests);
    for group in ["a", "b", "c", "d"] {
        assert_close(unit_share(&division, group), 25.0);
    }
    assert_close(user_share(&division, "fifth"), 5.0);
}

#[test]
fn out_of_band_groups_get_nothing_while_promised_groups_need_it_all() {
    let policy = cp_and_plan(0);
    let requests = requests(&[("planner", BUSY, true), ("talya", BUSY, true)]);
    let division = divide(&policy, 100, &requests);
    assert_close(unit_share(&division, "cp"), 100.0);
    assert_close(unit_share(&division, "e-plan"), 0.0);
}

// Section 4.4: the end state, E-PLAN 80 and CP 20. The scheduler plan
// replaces the spec's middle step (waiting for 20 requests to finish) with
// turns; that change awaits the spec owner, so only the end state and the
// plan's first row are checked here.
#[test]
fn band_walkthrough_ends_with_80_and_20() {
    let policy = cp_and_plan(0);
    let mut requests = requests(&[
        ("planner", 100, true),
        ("alon", 10, false),
        ("talya", 10, false),
    ]);

    // E-PLAN has borrowed everything: BAND 0, yet CP starts at once.
    start(&policy, 100, &mut requests);
    assert_eq!(running(&requests, "alon") + running(&requests, "talya"), 20);
    assert_eq!(running(&requests, "planner"), 100, "nobody is ended");
    let division = divide(&policy, 100, &requests);
    assert_close(unit_share(&division, "cp"), 20.0);
    assert_close(unit_share(&division, "e-plan"), 80.0);

    // Twenty E-PLAN requests finish; each remaining one has a position.
    requests.drain(..20);
    let division = divide(&policy, 100, &requests);
    assert_close(unit_share(&division, "cp"), 20.0);
    let plan = shares_of(&division, &requests, "planner", Class::PriorityZero);
    assert_eq!(plan.len(), 80);
    plan.iter().for_each(|share| assert_close(*share, 1.0));
}

// Not in the spec; decided for this issue. Priority 0 is served only while
// resources remain, and users without a group after everyone else.
#[test]
fn priority_zero_and_ungrouped_users_get_leftovers_in_that_order() {
    let policy = policy(&[(
        "g",
        "priority: 1\npromised_tps: 50",
        &[("normal", "priority: 1"), ("zero", "priority: 0")],
    )]);
    let batch = |normal, zero, stranger| {
        requests(&[
            ("stranger", stranger, true),
            ("zero", zero, true),
            ("normal", normal, true),
        ])
    };
    let full = batch(BUSY, 10, 10);
    let division = divide(&policy, 100, &full);
    assert_close(user_share(&division, "normal"), 100.0);
    assert_close(user_share(&division, "zero"), 0.0);

    let some = batch(85, 10, 10);
    let division = divide(&policy, 100, &some);
    assert_close(user_share(&division, "zero"), 10.0);
    assert_close(user_share(&division, "stranger"), 5.0);
}
