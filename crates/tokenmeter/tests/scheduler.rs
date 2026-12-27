//! The broker and the socket protocol against a fake plugin, on a paused
//! clock. Expected numbers come from the November specification and from the
//! worked examples of the scheduler plan.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    FakePlugin, active_policy, broker, broker_config, broker_following, hello, plan_policy,
    plan_table, policy_dir, ready, start, submit,
};
use serde_json::json;
use tokenmeter::scheduler::{BrokerConfig, Placement, Refusal, Submission, link};
use tokenmeter_allocator::ActiveBounds;

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{actual} is not {expected}"
    );
}

/// Two groups without speed levels, as in spec section 4.4.
fn walkthrough_policy() -> tempfile::TempDir {
    policy_dir(&[
        (
            "cp",
            "priority: 5\npromised_tps: 30\n",
            &[("alon", "name: alon\npriority: 2\n")],
        ),
        (
            "e-plan",
            "priority: 1\npromised_tps: 0\n",
            &[("eve", "name: eve\npriority: 1\n")],
        ),
    ])
}

#[tokio::test(start_paused = true)]
async fn requests_wait_until_the_plugin_is_connected() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let ticket = submit(&broker, "alon");
    assert_eq!(ready(ticket.started()).await, None);
    assert_eq!(broker.status().waiting, 1);

    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    assert_eq!(
        ready(ticket.started()).await,
        Some(Placement { rank: None })
    );
    plugin
        .until("the rule arrives", |p| p.rules.len() == 1)
        .await;
    let rule = plugin.rule(&ticket).clone();
    assert_eq!(rule["class"], "assured");
    assert_eq!(rule["user"], "alon");
    assert_eq!(rule["share"], 1.0);
    assert_eq!(rule["turn_secs"], 5.0);
    assert_eq!(rule.get("max_output_tokens"), None);
}

/// Spec section 4.4, end state only: the plan replaces the middle step, and
/// that change still needs the spec owner's approval.
#[tokio::test(start_paused = true)]
async fn section_4_4_ends_with_80_and_20() {
    let dir = walkthrough_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;

    let e_plan: Vec<_> = (0..100).map(|_| submit(&broker, "eve")).collect();
    assert_eq!(broker.status().running, 100);
    assert_eq!(broker.status().band, 0);
    let cp: Vec<_> = (0..20).map(|_| submit(&broker, "alon")).collect();
    plugin
        .until("CP has its rules", |p| p.rules.len() == 120)
        .await;
    plugin.settle().await;
    assert_eq!(plugin.limit, 100);
    assert_close(cp.iter().map(|t| plugin.share(t)).sum(), 20.0);
    assert_close(e_plan.iter().map(|t| plugin.share(t)).sum(), 80.0);

    for ticket in e_plan.into_iter().take(20) {
        ticket.complete();
    }
    plugin.until("20 are gone", |p| p.rules.len() == 100).await;
    assert!(plugin.rules.values().all(|rule| rule["share"] == 1.0));
}

/// The plan's case A, and the hold time after the last assured request.
#[tokio::test(start_paused = true)]
async fn a_speed_level_lowers_the_limit_at_once_and_holds_it() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let e_plan: Vec<_> = (0..100).map(|_| submit(&broker, "eve")).collect();
    plugin.until("all run", |p| p.rules.len() == 100).await;
    assert_eq!(plugin.limit, 100);

    let alon = submit(&broker, "alon");
    let talya = submit(&broker, "talya");
    plugin.until("CP runs", |p| p.rules.len() == 102).await;
    assert_eq!(plugin.limit, 60);
    assert_close(plugin.share(&alon), 1.0);
    assert_close(plugin.share(&talya), 1.0);
    assert_close(plugin.share(&e_plan[0]), 0.58);

    alon.complete();
    talya.complete();
    plugin.until("CP is gone", |p| p.rules.len() == 100).await;
    assert_eq!(plugin.limit, 60);
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    plugin.settle().await;
    assert_eq!(plugin.limit, 60, "held for 5 seconds");
    plugin.until("the limit returns", |p| p.limit == 100).await;
}

#[tokio::test(start_paused = true)]
async fn a_level_that_is_not_met_lowers_the_limit_further() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let _e_plan: Vec<_> = (0..100).map(|_| submit(&broker, "eve")).collect();
    let _alon = submit(&broker, "alon");
    plugin.until("limited", |p| p.limit == 60).await;
    // Twice a second, for the 5 seconds a lower limit has to be needed.
    for _ in 0..10 {
        plugin.stats(29.0, 60.0, 100_000).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let cp = |broker: &tokenmeter::scheduler::Broker| {
        let groups = broker.status().groups;
        let cp = groups
            .into_iter()
            .find(|g| g.group.as_deref() == Some("cp"));
        cp.and_then(|g| g.assurance).expect("an assurance")
    };
    assert_eq!(cp(&broker).held, Some(false));
    assert_eq!(cp(&broker).target_tps, Some(30.0));
    plugin.stats(29.0, 60.0, 100_000).await;
    plugin.until("one lower", |p| p.limit == 59).await;
    plugin.stats(30.5, 59.0, 100_000).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(cp(&broker).held, Some(true));
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_holds_new_requests_and_a_new_one_starts_them() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let running = submit(&broker, "alon");
    plugin.until("it runs", |p| p.rules.len() == 1).await;
    plugin.added(running.wire_id(), 100).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(1)).await;

    let waiting = submit(&broker, "talya");
    assert_eq!(ready(waiting.started()).await, None);
    assert_eq!(broker.status().running, 1);
    assert!(!broker.status().replicas[0].connected);

    let mut again = hello(0, "a");
    again["requests"] = json!([
        {"id": running.wire_id(), "tokens": 100, "first_token": true, "in_memory": true},
    ]);
    let mut plugin = FakePlugin::connect(&broker, again).await;
    assert!(
        plugin.rules.contains_key(running.wire_id()),
        "in the snapshot"
    );
    assert_eq!(ready(running.first_token()).await, Some(()));
    assert!(ready(waiting.started()).await.is_some());
    plugin.until("both run", |p| p.rules.len() == 2).await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_request_keeps_its_binding_until_the_engine_confirms() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let ticket = submit(&broker, "alon");
    let id = ticket.wire_id().to_owned();
    plugin.until("it runs", |p| p.rules.len() == 1).await;
    plugin.added(&id, 100).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(ticket);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(broker.status().running, 1, "not confirmed");
    plugin.event("finished", &id).await;
    plugin.event("finished", &id).await;
    plugin
        .until("the rule is gone", |p| p.rules.is_empty())
        .await;
    assert_eq!(broker.status().running, 0);
}

#[tokio::test(start_paused = true)]
async fn bindings_the_engine_cannot_confirm_are_released() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;

    // Cancelled before the engine saw it.
    drop(start(&broker, "alon").await);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(broker.status().running, 1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(broker.status().running, 0);

    // Cancelled during an outage, and finished before its end.
    let ticket = start(&broker, "alon").await;
    plugin.added(ticket.wire_id(), 100).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(ticket);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(broker.status().running, 1, "it may still run");
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    assert_eq!(broker.status().running, 0);

    // The engine restarted.
    let ticket = start(&broker, "alon").await;
    plugin.added(ticket.wire_id(), 100).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(ticket);
    assert_eq!(broker.status().running, 1);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "b")).await;
    assert_eq!(broker.status().running, 0);
    plugin.settle().await;
    assert!(plugin.rules.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_waiting_request_leaves_the_queue_at_once() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    drop(submit(&broker, "alon"));
    assert_eq!(broker.status().waiting, 0);
}

/// Moves `id` out of memory and back.
async fn move_out_and_back(plugin: &mut FakePlugin, id: &str) {
    plugin.event("moved_out", id).await;
    plugin.event("brought_back", id).await;
}

#[tokio::test(start_paused = true)]
async fn turns_grow_while_memory_is_starved_and_return_to_normal() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let ticket = submit(&broker, "eve");
    let id = ticket.wire_id().to_owned();
    for expected in [5.0, 7.5, 11.25] {
        plugin
            .until("the next turn", |p| {
                p.rules
                    .get(&id)
                    .is_some_and(|rule| rule["turn_secs"] == expected)
            })
            .await;
        move_out_and_back(&mut plugin, &id).await;
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(broker.status().memory_starved);
    assert_eq!(broker.status().moved_out_total, 3);
    plugin
        .until("back to normal", |p| p.rules[&id]["turn_secs"] == 5.0)
        .await;
    assert!(!broker.status().memory_starved);
}

#[tokio::test(start_paused = true)]
async fn moves_during_a_lost_connection_are_counted() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let ticket = submit(&broker, "eve");
    plugin.until("it runs", |p| p.rules.len() == 1).await;
    for in_memory in [false, true] {
        drop(plugin);
        let mut again = hello(0, "a");
        again["requests"] = json!([{
            "id": ticket.wire_id(),
            "tokens": 100,
            "first_token": true,
            "in_memory": in_memory,
        }]);
        plugin = FakePlugin::connect(&broker, again).await;
    }
    plugin
        .until("a longer turn", |p| {
            p.rules
                .get(ticket.wire_id())
                .is_some_and(|rule| rule["turn_secs"] == 7.5)
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn large_contexts_are_refused_only_while_memory_is_starved() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let eve = start(&broker, "eve").await;
    let answered = start(&broker, "talya").await;
    let large = start(&broker, "alon").await;
    plugin.added(answered.wire_id(), 200_001).await;
    plugin.event("first_token", answered.wire_id()).await;
    plugin.added(large.wire_id(), 200_001).await;
    assert_eq!(ready(large.refused()).await, None, "memory is not starved");

    move_out_and_back(&mut plugin, eve.wire_id()).await;
    assert_eq!(
        ready(large.refused()).await,
        Some(Refusal {
            tokens: 200_001,
            limit: 200_000
        })
    );
    assert_eq!(ready(answered.refused()).await, None, "already answering");
    let exact = start(&broker, "alon").await;
    plugin.added(exact.wire_id(), 200_000).await;
    assert_eq!(ready(exact.refused()).await, None, "at the limit");
}

/// A context that is cached is read at once, so its size and its first token
/// can arrive before the next decision.
#[tokio::test(start_paused = true)]
async fn a_large_context_is_refused_however_fast_it_is_read() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let eve = start(&broker, "eve").await;
    move_out_and_back(&mut plugin, eve.wire_id()).await;
    let large = start(&broker, "alon").await;
    plugin.added(large.wire_id(), 200_001).await;
    plugin.event("first_token", large.wire_id()).await;
    assert!(ready(large.refused()).await.is_some());

    // One that began to answer during an outage is not taken back.
    let answering = start(&broker, "talya").await;
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(1)).await;
    let mut again = hello(0, "a");
    again["requests"] = json!([
        {"id": answering.wire_id(), "tokens": 200_001, "first_token": true, "in_memory": true},
    ]);
    let _plugin = FakePlugin::connect(&broker, again).await;
    assert!(broker.status().memory_starved);
    assert_eq!(ready(answering.refused()).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_large_compact_request_is_served_with_a_limited_output() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let eve = submit(&broker, "eve");
    move_out_and_back(&mut plugin, eve.wire_id()).await;
    let compact = broker.submit(Submission {
        user: "alon".to_owned(),
        sequences: 1,
        compact: true,
    });
    compact.started().await;
    let id = compact.wire_id().to_owned();
    plugin.added(&id, 300_000).await;
    plugin
        .until("the output is limited", |p| {
            p.rules
                .get(&id)
                .is_some_and(|r| r["max_output_tokens"] == 20_000)
        })
        .await;
    assert_eq!(ready(compact.refused()).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_context_limit_of_zero_switches_the_rule_off() {
    let dir = plan_policy();
    let config = BrokerConfig {
        context_limit: None,
        ..broker_config()
    };
    let broker = broker(&dir, config, None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let eve = submit(&broker, "eve");
    move_out_and_back(&mut plugin, eve.wire_id()).await;
    let large = start(&broker, "alon").await;
    plugin.added(large.wire_id(), 1_000_000).await;
    assert_eq!(ready(large.refused()).await, None);
    assert!(broker.status().memory_starved);
}

#[tokio::test(start_paused = true)]
async fn room_for_one_request_is_kept_for_an_assured_one() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let first = start(&broker, "eve").await;
    // 1,600 tokens are 100 blocks, and one more for the output.
    plugin.added(first.wire_id(), 1_600).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    plugin.stats(50.0, 1.0, 150).await;
    tokio::time::sleep(Duration::from_millis(1)).await;

    let borrower = submit(&broker, "eve");
    let assured = submit(&broker, "alon");
    assert_eq!(
        ready(borrower.started()).await,
        None,
        "would take the last room"
    );
    assert!(ready(assured.started()).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn a_policy_reload_reaches_running_requests() {
    let dir = walkthrough_policy();
    let policy = active_policy(&dir);
    let config = BrokerConfig {
        bounds: ActiveBounds { min: 1, max: 10 },
        ..broker_config()
    };
    let broker = broker_following(Arc::clone(&policy), config, None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let eve: Vec<_> = (0..10).map(|_| submit(&broker, "eve")).collect();
    plugin
        .until("E-PLAN borrows all", |p| p.rules.len() == 10)
        .await;
    let alon: Vec<_> = (0..10).map(|_| submit(&broker, "alon")).collect();
    plugin
        .until("only CP's promise and more", |p| p.rules.len() == 20)
        .await;
    plugin.settle().await;
    assert_close(plugin.share(&alon[0]), 1.0);
    assert_close(plugin.share(&eve[0]), 0.0);

    common::write_groups(&dir, &[("e-plan", "priority: 5\npromised_tps: 70\n", &[])]);
    policy.reload().expect("valid");
    plugin
        .until("the new promises apply", |p| {
            (p.share(&eve[0]) - 0.7).abs() < 1e-6
        })
        .await;
    assert_close(plugin.share(&alon[0]), 0.3);
}

/// While only one rank is known, the endpoint chooses the rank itself, so a
/// request can turn up at one that connects later.
#[tokio::test(start_paused = true)]
async fn rules_go_to_the_replica_that_has_the_request() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut one = FakePlugin::connect(&broker, hello(0, "a")).await;
    let held = submit(&broker, "alon");
    let queued = submit(&broker, "talya");
    one.until("both start", |p| p.rules.len() == 2).await;

    let mut second = hello(1, "b");
    second["requests"] = json!([
        {"id": held.wire_id(), "tokens": 100, "first_token": false, "in_memory": true},
    ]);
    let mut two = FakePlugin::connect(&broker, second).await;
    assert_eq!(two.share(&held), 1.0, "already in the first snapshot");
    two.added(queued.wire_id(), 100).await;
    two.until("the queued one follows", |p| p.rules.len() == 2)
        .await;
    one.until("the other replica lets go", |p| p.rules.is_empty())
        .await;
}

/// The slowest engine decides whether a level holds; one that is fast, or
/// has stopped measuring, does not cover for it.
#[tokio::test(start_paused = true)]
async fn the_slowest_replica_lowers_the_limit() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut slow = FakePlugin::connect(&broker, hello(0, "a")).await;
    let mut fast = FakePlugin::connect(&broker, hello(1, "b")).await;
    let _e_plan: Vec<_> = (0..100).map(|_| submit(&broker, "eve")).collect();
    let _alon = start(&broker, "alon").await;
    assert_eq!(broker.status().limit, 60);
    for _ in 0..12 {
        slow.stats(29.0, 30.0, 100_000).await;
        fast.stats(40.0, 30.0, 100_000).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let status = broker.status();
    assert_eq!(status.limit, 59);
    assert_close(status.measured_tps.expect("measured"), 29.0);

    fast.stats(40.0, 30.0, 100_000).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(broker.status().measured_tps, None, "nothing recent");
}

/// Whole positions are given to whole engines. One that is owed less than a
/// position, here because the others were there first, must not get none.
#[tokio::test(start_paused = true)]
async fn an_engine_owed_a_part_of_a_position_still_runs() {
    let dir = policy_dir(&[
        (
            "big",
            "priority: 1\npromised_tps: 98\n",
            &[("bob", "name: bob\npriority: 1\n")],
        ),
        (
            "small",
            "priority: 1\npromised_tps: 2\n",
            &[("sue", "name: sue\npriority: 1\n")],
        ),
    ]);
    let config = BrokerConfig {
        bounds: ActiveBounds { min: 1, max: 20 },
        ..broker_config()
    };
    let broker = broker(&dir, config, None);
    let mut one = FakePlugin::connect(&broker, hello(0, "a")).await;
    let _big: Vec<_> = (0..20).map(|_| submit(&broker, "bob")).collect();
    one.until("they run", |p| p.rules.len() == 20).await;

    let mut two = FakePlugin::connect(&broker, hello(1, "b")).await;
    let small = start(&broker, "sue").await;
    one.until("it gives one back", |p| p.limit == 19).await;
    two.until("the other gets it", |p| p.limit == 1).await;
    assert_close(two.share(&small), 0.4);
}

#[tokio::test(start_paused = true)]
async fn a_request_goes_to_an_engine_that_has_memory_for_it() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut one = FakePlugin::connect(&broker, hello(0, "a")).await;
    let mut two = FakePlugin::connect(&broker, hello(1, "b")).await;
    let large = start(&broker, "eve").await;
    let several = broker.submit(Submission {
        user: "eve".to_owned(),
        sequences: 3,
        compact: false,
    });
    assert_eq!(large.started().await.rank, Some(0));
    assert_eq!(several.started().await.rank, Some(1));
    // 1,600 tokens are 100 blocks, and one more for the output.
    one.added(large.wire_id(), 1_600).await;
    two.added(several.wire_id(), 1_600).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    one.stats(50.0, 1.0, 10).await;
    two.stats(50.0, 3.0, 90_000).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let next = start(&broker, "alon").await;
    assert_eq!(next.started().await.rank, Some(1), "the other one is full");

    // Its last report says full, but an engine without requests is empty.
    large.complete();
    let next = start(&broker, "talya").await;
    assert_eq!(next.started().await.rank, Some(0));
}

#[tokio::test(start_paused = true)]
async fn an_assurance_holds_only_when_that_is_known() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let alon = start(&broker, "alon").await;
    let held = || {
        let groups = broker.status().groups;
        let assurance = groups.into_iter().find_map(|group| group.assurance);
        assurance.expect("an assurance").held
    };
    assert_eq!(held(), None, "nothing measured yet");
    plugin.added(alon.wire_id(), 100).await;
    plugin.stats(31.0, 1.0, 1000).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(held(), Some(true));

    plugin.event("moved_out", alon.wire_id()).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(held(), Some(false), "it does not run");
    plugin.event("brought_back", alon.wire_id()).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(held(), Some(true));

    drop(plugin);
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(held(), None, "the engine cannot be asked");
}

#[tokio::test(start_paused = true)]
async fn a_benchmark_of_another_server_is_reported() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let _same = FakePlugin::connect(&broker, hello(0, "a")).await;
    assert!(!broker.status().benchmark_outdated);
    let mut other = hello(1, "b");
    other["setup"] = json!({"model": "another"});
    let _other = FakePlugin::connect(&broker, other).await;
    assert!(broker.status().benchmark_outdated);
}

/// Many requests that arrive together are decided on together.
#[tokio::test(start_paused = true)]
async fn a_burst_is_one_decision() {
    let dir = walkthrough_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    plugin.settle().await;
    let before = plugin.version;
    let _burst: Vec<_> = (0..1000).map(|_| submit(&broker, "alon")).collect();
    plugin
        .until("the limit is reached", |p| p.rules.len() == 100)
        .await;
    assert_eq!(plugin.version, before + 1);
}

#[tokio::test(start_paused = true)]
async fn replicas_share_one_budget() {
    let dir = walkthrough_policy();
    let config = BrokerConfig {
        bounds: ActiveBounds { min: 1, max: 10 },
        ..broker_config()
    };
    let broker = broker(&dir, config, None);
    let mut one = FakePlugin::connect(&broker, hello(0, "a")).await;
    let mut two = FakePlugin::connect(&broker, hello(1, "b")).await;
    let tickets: Vec<_> = (0..10).map(|_| submit(&broker, "alon")).collect();
    let mut ranks = Vec::new();
    for ticket in &tickets {
        ranks.push(ready(ticket.started()).await.and_then(|p| p.rank));
    }
    assert_eq!(ranks.iter().filter(|r| **r == Some(0)).count(), 5);
    assert_eq!(ranks.iter().filter(|r| **r == Some(1)).count(), 5);
    one.settle().await;
    two.settle().await;
    one.settle().await;
    assert_eq!((one.limit, two.limit), (5, 5));

    // Replica 0 empties but does not confirm its lower limit.
    one.acknowledge = false;
    for (ticket, rank) in tickets.into_iter().zip(&ranks) {
        if *rank == Some(0) {
            ticket.complete();
        } else {
            std::mem::forget(ticket);
        }
    }
    let more: Vec<_> = (0..4).map(|_| submit(&broker, "alon")).collect();
    one.settle().await;
    two.settle().await;
    let limits = one.limit + two.limit;
    assert!(limits <= 10, "{limits} positions handed out");
    drop(more);

    // Without a connection its positions stay taken.
    let before = broker.status().replicas[0].limit;
    drop(one);
    tokio::time::sleep(Duration::from_secs(1)).await;
    two.settle().await;
    assert!(two.limit + u64::from(before) <= 10);
}

#[tokio::test(start_paused = true)]
async fn a_failed_update_is_answered_with_a_snapshot() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let _ticket = submit(&broker, "alon");
    plugin.until("it runs", |p| p.rules.len() == 1).await;
    plugin.send(json!({"type": "resync"})).await;
    let message = plugin.receive().await;
    assert_eq!(message["type"], "snapshot");
    assert_eq!(plugin.rules.len(), 1);
    assert_eq!(plugin.limit, 100);
}

#[tokio::test(start_paused = true)]
async fn strangers_on_the_socket_are_turned_away() {
    use tokio::io::AsyncWriteExt;

    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), None);
    let session = async |message: &'static str| {
        let (mut ours, theirs) = tokio::io::duplex(4096);
        ours.write_all(message.as_bytes()).await.expect("written");
        link::session(theirs, std::sync::Arc::clone(&broker)).await
    };
    let mut other_version = hello(0, "a")
        .to_string()
        .replace("\"protocol\":1", "\"protocol\":2");
    other_version.push('\n');
    let wrong = session(other_version.leak()).await;
    assert!(matches!(wrong, Err(link::LinkError::WrongProtocol(2))));
    let silent = session("").await;
    assert!(matches!(silent, Err(link::LinkError::NoHello)));
    let early = session("{\"type\":\"resync\"}\n").await;
    assert!(matches!(early, Err(link::LinkError::NoHello)));
    let noise = session("GET / HTTP/1.1\n").await;
    assert!(matches!(noise, Err(link::LinkError::Malformed(_))));
    assert!(broker.status().replicas.is_empty());
}

#[tokio::test]
async fn the_socket_replaces_a_stale_one_but_no_other_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("scheduler.sock");
    drop(link::bind(&path).expect("first start"));
    let _listener = link::bind(&path).expect("after a crash");
    let second = link::bind(&path).expect_err("one TokenMeter at a time");
    assert_eq!(second.kind(), std::io::ErrorKind::AddrInUse);
    let mode = std::fs::metadata(&path)
        .expect("exists")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o660);

    let file = dir.path().join("data");
    std::fs::write(&file, "keep").expect("written");
    assert!(link::bind(&file).is_err());
    assert_eq!(std::fs::read_to_string(&file).expect("still there"), "keep");
}
