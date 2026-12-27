//! What a policy costs on this server, shown before it becomes active.

use tokenmeter_config::{Group, Percent, Policy};

use crate::division::whole_down;
use crate::{ActiveBounds, SpeedTable, running_limit};

/// The result of checking a policy against the benchmark.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyCheck<'a> {
    /// Every speed level in use. Empty without a benchmark table.
    pub levels: Vec<LevelReport<'a>>,
    /// Groups that promise more assured requests than their share holds.
    pub oversold: Vec<Oversold<'a>>,
    /// Members whose `assured_requests` has no effect.
    pub unused: Vec<UnusedAssurance<'a>>,
    /// The policy uses speed levels but there is no benchmark table, so they
    /// have no effect yet.
    pub levels_without_benchmark: bool,
}

/// What one speed level means on this server.
#[derive(Debug, Clone, PartialEq)]
pub struct LevelReport<'a> {
    /// The group.
    pub group: &'a str,
    /// The file label of the member that sets it, or `None` for the group.
    pub member: Option<&'a str>,
    /// The level.
    pub level: Percent,
    /// Tokens per second it promises.
    pub target: f64,
    /// The running limit while one of its assured requests runs.
    pub positions: u32,
    /// Tokens per second each request gets at that limit. Below the target
    /// when the limit is held at `min_active`.
    pub delivered: f64,
    /// Output of the whole server at that limit, in tokens per second.
    pub total_at_limit: f64,
    /// Output of the whole server at `max_active`, in tokens per second.
    pub total_at_max: f64,
    /// Assured requests the group's promise holds at that limit.
    pub assured_capacity: u32,
}

/// A group whose assurance would break in the worst case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Oversold<'a> {
    /// The group.
    pub group: &'a str,
    /// All members' `assured_requests` together, active or not.
    pub assured: u64,
    /// Assured requests the promise holds.
    pub backed: u32,
    /// The highest level in the group, which the check uses because the
    /// running limit is lowest while that user is active.
    pub level: Percent,
}

/// `assured_requests` set for a user without a speed level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnusedAssurance<'a> {
    /// The group.
    pub group: &'a str,
    /// The member's file label.
    pub member: &'a str,
}

/// Checks `policy` against the benchmark `table` of this server.
pub fn check<'a>(
    policy: &'a Policy,
    table: Option<&SpeedTable>,
    bounds: ActiveBounds,
) -> PolicyCheck<'a> {
    let mut result = PolicyCheck {
        levels: Vec::new(),
        oversold: Vec::new(),
        unused: Vec::new(),
        levels_without_benchmark: false,
    };
    for group in policy.groups() {
        let levels = levels_of(group);
        result.unused.extend(
            group
                .members()
                .iter()
                .filter(|m| m.sets_assured_requests() && group.speed_level_of(m).is_zero())
                .map(|member| UnusedAssurance {
                    group: group.name(),
                    member: member.label(),
                }),
        );
        let Some(highest) = levels.iter().map(|(_, level)| *level).max() else {
            continue;
        };
        let Some(table) = table else {
            result.levels_without_benchmark = true;
            continue;
        };

        result.levels.extend(
            levels
                .into_iter()
                .map(|(member, level)| report(group, member, level, table, bounds)),
        );
        let backed = assured_capacity(group, running_limit(Some(table), bounds, highest).positions);
        let assured: u64 = group
            .members()
            .iter()
            .filter(|m| !group.speed_level_of(m).is_zero())
            .map(|member| u64::from(member.assured_requests().get()))
            .sum();
        if assured > u64::from(backed) {
            result.oversold.push(Oversold {
                group: group.name(),
                assured,
                backed,
                level: highest,
            });
        }
    }
    result
}

/// The levels in use in a group, with the member that sets each. A member's
/// own level counts only when it is above the group's.
fn levels_of(group: &Group) -> Vec<(Option<&str>, Percent)> {
    let own = group
        .members()
        .iter()
        .map(|member| (Some(member.label()), group.speed_level_of(member)))
        .filter(|(_, level)| *level > group.speed_level());
    let base = Some((None, group.speed_level())).filter(|(_, level)| !level.is_zero());
    base.into_iter().chain(own).collect()
}

fn report<'a>(
    group: &'a Group,
    member: Option<&'a str>,
    level: Percent,
    table: &SpeedTable,
    bounds: ActiveBounds,
) -> LevelReport<'a> {
    let limit = running_limit(Some(table), bounds, level);
    let total = |running: u32| f64::from(running) * table.rate(running);
    LevelReport {
        group: group.name(),
        member,
        level,
        target: table.target(level),
        positions: limit.positions,
        delivered: table.rate(limit.positions),
        total_at_limit: total(limit.positions),
        total_at_max: total(bounds.max),
        assured_capacity: assured_capacity(group, limit.positions),
    }
}

fn assured_capacity(group: &Group, positions: u32) -> u32 {
    whole_down(group.promised_tps().of(f64::from(positions)))
}
