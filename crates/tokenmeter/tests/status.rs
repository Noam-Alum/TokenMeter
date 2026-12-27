//! The BAND data over HTTP.

mod common;

use std::net::Ipv4Addr;
use std::time::Duration;

use common::endpoint::{Agent, body_of};
use common::{FakePlugin, broker, broker_config, hello, plan_policy, plan_table, submit};
use serde_json::{Value, json};
use tokenmeter::status;
use tokio::net::TcpListener;

#[tokio::test]
async fn operators_see_the_budget_and_every_assurance() {
    let dir = plan_policy();
    let broker = broker(&dir, broker_config(), Some(plan_table()));
    let mut plugin = FakePlugin::connect(&broker, hello(0, "a")).await;
    let _alon = submit(&broker, "alon");
    let _eve = submit(&broker, "eve");
    plugin.until("both run", |p| p.rules.len() == 2).await;
    plugin.stats(31.0, 2.0, 5000).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(status::serve(listener, broker));
    let get = async |path: &str| {
        Agent::send(
            address,
            Ipv4Addr::LOCALHOST,
            &format!("GET {path} HTTP/1.1"),
            "",
        )
        .await
        .read()
        .await
    };
    let answer = get("/band").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let band: Value = serde_json::from_str(&body_of(&answer)).expect("JSON");
    // Half of the top speed of 60 tokens/s holds up to 60 requests.
    assert_eq!(band["limit"], 60);
    assert_eq!(band["running"], 2);
    assert_eq!(band["band"], 58);
    assert_eq!(band["measured_tps"], 31.0);
    assert_eq!(band["replicas"][0]["connected"], true);
    assert_eq!(band["replicas"][0]["kv_blocks_free"], 5000);
    let groups = band["groups"].as_array().expect("groups");
    let cp = groups.iter().find(|g| g["group"] == "cp").expect("cp");
    assert_eq!(
        cp["assurance"],
        json!({"level": 50, "target_tps": 30.0, "requests": 1, "held": true})
    );
    assert_eq!(band["benchmark_outdated"], false);
    assert_eq!(band["replicas"][0]["setup"]["model"], "m");
    assert!(get("/").await.starts_with("HTTP/1.1 404"));
}
