//! The scheduler plan's worked examples ("Speed levels and the running
//! limit"), on its illustration table.

mod common;

use common::*;
use tokenmeter_allocator::{
    ActiveBounds, Class, Demand, Division, Request, RunningLimit, SpeedTable, check, divide,
    running_limit,
};
use tokenmeter_config::{Percent, Policy};

const BOUNDS: ActiveBounds = ActiveBounds { min: 20, max: 100 };

fn percent(value: u8) -> Percent {
    Percent::try_from(value).expect("valid")
}

/// CP (30%, level 50) with Alon 2 and Talya 5, two assured requests each;
/// E-PLAN without a promise; TEAM promised the other 70%.
fn example_policy(cp_level: u8, talya: &str) -> Policy {
    policy(&[
        (
            "cp",
            &format!("priority: 5\npromised_tps: 30\nspeed_level: {cp_level}"),
            &[
                ("alon", "priority: 2\nassured_requests: 2"),
                ("talya", talya),
            ],
        ),
        (
            "e-plan",
            "priority: 1\npromised_tps: 0",
            &[("planner", "priority: 1")],
        ),
        (
            "team",
            "priority: 1\npromised_tps: 70",
            &[("teammate", "priority: 1")],
        ),
    ])
}

const TALYA: &str = "priority: 5\nassured_requests: 2";

/// The limit and division for requests that all run, and the step rate.
fn run<'a>(policy: &'a Policy, requests: &[Request<'a>]) -> (RunningLimit, Division<'a>, f64) {
    let table = example_table();
    let demand = Demand::new(policy, requests);
    let limit = running_limit(Some(&table), BOUNDS, demand.highest_level());
    let division = demand.divide(limit.positions);
    let rate = table.rate(limit.positions);
    (limit, division, rate)
}

/// Checks every request of `user` in `class`: how many, and their T/s.
#[track_caller]
fn assert_speeds(
    (division, requests, rate): (&Division<'_>, &[Request<'_>], f64),
    (user, class): (&str, Class),
    (count, speed): (usize, f64),
) {
    let shares = shares_of(division, requests, user, class);
    assert_eq!(shares.len(), count, "{user} {class:?}");
    shares
        .iter()
        .for_each(|share| assert_close(share * rate, speed));
}

#[test]
fn case_a_two_assured_requests_limit_the_server_to_60() {
    let policy = example_policy(50, TALYA);
    let requests = requests(&[
        ("planner", 100, true),
        ("alon", 1, true),
        ("talya", 1, true),
    ]);
    let (limit, division, rate) = run(&policy, &requests);
    assert_eq!(limit.positions, 60);
    assert_eq!(limit.required_rate, Some(30.0));
    let view = (&division, requests.as_slice(), rate);
    assert_speeds(view, ("alon", Class::Assured), (1, 30.0));
    assert_speeds(view, ("talya", Class::Assured), (1, 30.0));
    assert_close(unit_share(&division, "e-plan"), 58.0);
    assert_speeds(view, ("planner", Class::PriorityZero), (100, 17.4));
}

#[test]
fn case_b_extra_requests_get_positions_before_leftovers() {
    let policy = example_policy(50, TALYA);
    let requests = requests(&[
        ("planner", 100, true),
        ("alon", 10, true),
        ("talya", 10, true),
    ]);
    let (limit, division, rate) = run(&policy, &requests);
    assert_eq!(limit.positions, 60);
    let view = (&division, requests.as_slice(), rate);
    for user in ["alon", "talya"] {
        assert_speeds(view, (user, Class::Assured), (2, 30.0));
    }
    assert_close(unit_share(&division, "cp"), 20.0);
    assert_speeds(view, ("planner", Class::PriorityZero), (100, 12.0));
}

#[test]
fn case_c_extras_slow_down_first_and_by_member_priority() {
    let policy = example_policy(50, TALYA);
    let requests = requests(&[
        ("planner", 100, true),
        ("alon", 10, true),
        ("talya", 10, true),
        ("teammate", 100, true),
    ]);
    let (limit, division, rate) = run(&policy, &requests);
    assert_eq!(limit.positions, 60);
    assert_close(unit_share(&division, "cp"), 18.0);
    let extras = |user| {
        let mut shares = shares_of(&division, &requests, user, Class::Extra);
        shares.extend(shares_of(&division, &requests, user, Class::Borrowed));
        shares
    };
    for (user, speed) in [("alon", 22.5), ("talya", 30.0)] {
        let view = (&division, requests.as_slice(), rate);
        assert_speeds(view, (user, Class::Assured), (2, 30.0));
        let extras = extras(user);
        assert_eq!(extras.len(), 8);
        extras.iter().for_each(|s| assert_close(s * rate, speed));
    }
    assert_close(unit_share(&division, "e-plan"), 0.0);
}

#[test]
fn case_d_without_a_level_nothing_is_limited() {
    let policy = example_policy(0, TALYA);
    let requests = requests(&[
        ("planner", 100, true),
        ("alon", 10, true),
        ("talya", 10, true),
    ]);
    let (limit, division, rate) = run(&policy, &requests);
    assert_eq!((limit.positions, limit.required_rate), (100, None));
    assert_close(unit_share(&division, "cp"), 20.0);
    let view = (&division, requests.as_slice(), rate);
    assert_speeds(view, ("planner", Class::PriorityZero), (100, 16.0));
    assert!(shares_of(&division, &requests, "alon", Class::Assured).is_empty());
}

// "Talya has speed_level: 75 in her file and the group has 50."
#[test]
fn a_users_higher_level_applies_only_while_that_user_is_active() {
    let policy = example_policy(50, "priority: 5\nspeed_level: 75");
    let both = requests(&[
        ("planner", 100, true),
        ("alon", 1, true),
        ("talya", 1, true),
    ]);
    assert_eq!(run(&policy, &both).0.positions, 30);
    let alon = requests(&[("planner", 100, true), ("alon", 1, true)]);
    assert_eq!(run(&policy, &alon).0.positions, 60);
}

#[test]
fn a_users_lower_level_does_not_undercut_the_group() {
    let policy = example_policy(50, "priority: 5\nspeed_level: 10");
    let requests = requests(&[("talya", 1, true)]);
    assert_eq!(Demand::new(&policy, &requests).highest_level(), percent(50));
}

#[test]
fn a_level_without_a_group_level_covers_only_that_user() {
    let policy = example_policy(0, "priority: 5\nspeed_level: 50");
    let requests = requests(&[
        ("alon", 3, true),
        ("talya", 3, true),
        ("teammate", 100, true),
    ]);
    let (limit, division, _) = run(&policy, &requests);
    assert_eq!(limit.positions, 60);
    assert_eq!(
        shares_of(&division, &requests, "talya", Class::Assured).len(),
        1
    );
    assert!(shares_of(&division, &requests, "alon", Class::Assured).is_empty());
}

// The plan's table of levels: running limit and delivered speed.
#[test]
fn levels_map_to_the_plans_limits() {
    let table = example_table();
    for (level, positions, delivered, held) in [
        (30, 100, 20.0, false),
        (33, 100, 20.0, false),
        (40, 80, 24.0, false),
        (50, 60, 30.0, false),
        (60, 48, 36.0, false),
        (75, 30, 45.0, false),
        (100, 20, 50.0, true),
    ] {
        let limit = running_limit(Some(&table), BOUNDS, percent(level));
        assert_eq!(limit.positions, positions, "level {level}");
        assert_close(table.rate(limit.positions), delivered);
        let below = limit.required_rate < Some(table.target(percent(level)));
        assert_eq!(below, held, "level {level}");
    }
}

// "On a slower model with a top speed of 30 T/s, level 50 means 15 T/s."
#[test]
fn a_level_follows_the_model() {
    let slower =
        SpeedTable::new((1..=100).map(|n| example_table().rate(n) / 2.0).collect()).expect("valid");
    assert_close(slower.target(percent(50)), 15.0);
    assert_eq!(
        running_limit(Some(&slower), BOUNDS, percent(50)).positions,
        60
    );
}

#[test]
fn levels_limit_nothing_without_a_benchmark() {
    assert_eq!(running_limit(None, BOUNDS, percent(75)).positions, 100);
}

#[test]
fn an_extra_request_becomes_assured_when_an_older_one_ends() {
    let policy = example_policy(50, TALYA);
    let mut requests = requests(&[("alon", 3, true)]);
    let class = |requests: &[Request<'_>], index: usize| {
        let id = requests[index].id;
        let shares = divide(&policy, 60, requests).requests();
        shares.iter().find(|s| s.id == id).map(|s| s.class)
    };
    assert_eq!(class(&requests, 1), Some(Class::Assured));
    assert_eq!(class(&requests, 2), Some(Class::Extra));
    requests.remove(0);
    assert_eq!(class(&requests, 1), Some(Class::Assured));
}

// Pausing goes: priority zero, borrowed, extra, assured; newest first.
#[test]
fn borrowed_work_is_the_newest_beyond_the_promise() {
    let policy = example_policy(50, TALYA);
    let requests = requests(&[("alon", 30, true), ("planner", 5, true)]);
    let classes: Vec<_> = divide(&policy, 60, &requests)
        .requests()
        .iter()
        .map(|share| share.class)
        .collect();
    assert_eq!(classes[..2], [Class::Assured; 2]);
    assert_eq!(classes[2..18], [Class::Extra; 16], "18 promised positions");
    assert_eq!(classes[18..30], [Class::Borrowed; 12]);
    assert_eq!(classes[30..], [Class::PriorityZero; 5]);
    assert!(Class::Assured < Class::Extra && Class::Borrowed < Class::PriorityZero);
}

// The plan pauses priority-0 users before all others, so they have no
// assured requests even in a group with a level.
#[test]
fn a_priority_zero_member_is_never_assured() {
    let policy = example_policy(50, "priority: 0");
    let requests = requests(&[("talya", 1, true)]);
    assert!(Demand::new(&policy, &requests).highest_level().is_zero());
}

#[test]
fn check_leaves_out_the_level_of_a_priority_zero_member() {
    let table = example_table();
    let policy = example_policy(50, "priority: 0\nspeed_level: 75\nassured_requests: 2");
    let result = check(&policy, Some(&table), BOUNDS);
    let members: Vec<_> = result.levels.iter().map(|level| level.member).collect();
    assert_eq!(members, [None], "only the group's level");
    let unused: Vec<_> = result.unused.iter().map(|u| u.member).collect();
    assert_eq!(unused, ["talya"]);
}

#[test]
fn check_reports_what_each_level_costs() {
    let table = example_table();
    let policy = example_policy(50, "priority: 5\nspeed_level: 75");
    let result = check(&policy, Some(&table), BOUNDS);
    let [group, talya] = result.levels.as_slice() else {
        panic!("expected two levels, got {:?}", result.levels);
    };
    assert_eq!((group.group, group.member), ("cp", None));
    assert_close(group.target, 30.0);
    assert_eq!((group.positions, group.assured_capacity), (60, 18));
    assert_close(group.total_at_limit, 1800.0);
    assert_close(group.total_at_max, 2000.0);
    assert_eq!((talya.member, talya.positions), (Some("talya"), 30));
    assert_close(talya.total_at_limit, 1350.0);
    assert!(result.oversold.is_empty());
}

#[test]
fn check_warns_when_the_assurance_is_oversold() {
    let table = example_table();
    // 30% of 60 positions backs 18 assured requests.
    let at =
        |assured: u32| example_policy(50, &format!("priority: 5\nassured_requests: {assured}"));
    let fits = at(16);
    assert!(check(&fits, Some(&table), BOUNDS).oversold.is_empty());
    let over = at(17);
    let result = check(&over, Some(&table), BOUNDS);
    let [oversold] = result.oversold.as_slice() else {
        panic!("expected one warning, got {:?}", result.oversold);
    };
    assert_eq!(
        (oversold.group, oversold.assured, oversold.backed),
        ("cp", 19, 18)
    );
}

#[test]
fn check_warns_about_values_without_effect() {
    let table = example_table();
    let policy = example_policy(0, TALYA);
    let result = check(&policy, Some(&table), BOUNDS);
    let unused: Vec<_> = result.unused.iter().map(|u| u.member).collect();
    assert_eq!(unused, ["alon", "talya"]);

    let leveled = example_policy(50, TALYA);
    assert!(check(&leveled, None, BOUNDS).levels_without_benchmark);
}
