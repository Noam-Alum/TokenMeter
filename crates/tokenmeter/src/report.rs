//! What a policy means on this server, for `tokenmeter check` and the log.

use std::fmt::Write;
use std::sync::Arc;

use tokenmeter_allocator::{ActiveBounds, PolicyCheck, SpeedTable, check};
use tokenmeter_config::Policy;
use tokio::sync::watch::Receiver;

/// Describes every speed level in use, what it costs, and what in the
/// policy cannot work as written.
pub fn policy_report(policy: &Policy, table: Option<&SpeedTable>, bounds: ActiveBounds) -> String {
    let result = check(policy, table, bounds);
    let mut report = String::new();
    // Writing to a String cannot fail.
    let mut line = |text: String| {
        let _ = writeln!(report, "{text}");
    };
    line(format!(
        "the policy is valid; groups: {}",
        policy.groups().len()
    ));
    for level in &result.levels {
        let owner = match level.member {
            Some(member) => format!("{}/{member}", level.group),
            None => level.group.to_owned(),
        };
        line(format!(
            "{owner}: speed level {} is {:.1} tokens/s for each assured request",
            level.level.get(),
            level.target
        ));
        line(format!(
            "  at most {} requests run while one is active; {:.1} tokens/s delivered{}",
            level.positions,
            level.delivered,
            if level.delivered < level.target {
                ", held at min_active"
            } else {
                ""
            }
        ));
        line(format!(
            "  total output {:.0} tokens/s, instead of {:.0} without a level",
            level.total_at_limit, level.total_at_max
        ));
        line(format!(
            "  the promise of {} backs {} assured requests",
            level.group, level.assured_capacity
        ));
    }
    for warning in warnings(&result) {
        line(format!("warning: {warning}"));
    }
    report
}

/// Logs what cannot work as written in the active policy, now and after
/// every change. Runs until the policy is gone.
pub async fn log_policy_warnings(
    mut policies: Receiver<Arc<Policy>>,
    table: Option<SpeedTable>,
    bounds: ActiveBounds,
) {
    loop {
        let policy = Arc::clone(&policies.borrow_and_update());
        for warning in warnings(&check(&policy, table.as_ref(), bounds)) {
            tracing::warn!("policy: {warning}");
        }
        drop(policy);
        if policies.changed().await.is_err() {
            return;
        }
    }
}

/// What an operator should change or know, one sentence each.
fn warnings(check: &PolicyCheck<'_>) -> Vec<String> {
    let mut warnings = Vec::new();
    if check.levels_without_benchmark {
        warnings.push(
            "speed levels have no effect until `tokenmeter benchmark` has measured this server"
                .to_owned(),
        );
    }
    for oversold in &check.oversold {
        warnings.push(format!(
            "group {} assures {} requests at speed level {}, but its promise backs {}; raise \
             promised_tps, or lower speed_level or assured_requests",
            oversold.group,
            oversold.assured,
            oversold.level.get(),
            oversold.backed
        ));
    }
    for unused in &check.unused {
        warnings.push(format!(
            "assured_requests of {}/{} has no effect without a speed_level",
            unused.group, unused.member
        ));
    }
    warnings
}
