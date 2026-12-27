//! Cross-file rules that no single YAML file can express.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use super::loader::GROUP_CONFIG;
use super::{Group, Policy, PolicyError};
use crate::Percent;

/// Checks the whole policy and builds the member index.
///
/// Per-field rules (types, ranges, non-empty names, unknown keys) are already
/// enforced while parsing.
pub(super) fn validate(groups: Vec<Group>) -> Result<Policy, PolicyError> {
    if let Some(group) = groups.iter().find(|group| group.members.is_empty()) {
        return Err(PolicyError::EmptyGroup {
            dir: group.dir.clone(),
        });
    }

    for group in groups.iter().filter(|group| group.is_out_of_band()) {
        if !group.speed_level.is_zero() {
            return Err(PolicyError::SpeedLevelWithoutPromise {
                path: group.dir.join(GROUP_CONFIG),
            });
        }
        if let Some(member) = group.members.iter().find(|m| !m.speed_level.is_zero()) {
            return Err(PolicyError::SpeedLevelWithoutPromise {
                path: member.path.clone(),
            });
        }
    }

    let mut by_name = HashMap::new();
    for (group_index, group) in groups.iter().enumerate() {
        for (member_index, member) in group.members.iter().enumerate() {
            match by_name.entry(member.name.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert((group_index, member_index));
                }
                Entry::Occupied(slot) => {
                    let &(first_group, first_member) = slot.get();
                    return Err(PolicyError::DuplicateMember {
                        name: member.name.clone(),
                        first: groups[first_group].members[first_member].path.clone(),
                        second: member.path.clone(),
                    });
                }
            }
        }
    }

    // Spec section 2: totals above 100% are rejected; below 100% is allowed.
    let total: u32 = groups
        .iter()
        .map(|group| u32::from(group.promised_tps.get()))
        .sum();
    if total > u32::from(Percent::MAX) {
        return Err(PolicyError::PromisesExceed {
            total,
            groups: groups
                .iter()
                .filter(|group| !group.is_out_of_band())
                .map(|group| group.name.clone())
                .collect(),
        });
    }

    Ok(Policy { groups, by_name })
}
