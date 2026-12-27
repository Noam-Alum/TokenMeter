//! Who gets the positions of a step (spec sections 3.1 to 3.3).
//!
//! Shares are fractions of a position: a request with 0.75 is selected in
//! three of four steps.

use std::collections::HashMap;

use tokenmeter_config::{Group, Percent, Policy};

use crate::{Request, RequestId};

/// Shares closer than this are equal; hides floating-point noise when a
/// share is turned into whole positions.
pub(crate) const EPSILON: f64 = 1e-6;

/// The whole positions in `share`.
pub(crate) fn whole_down(share: f64) -> u32 {
    // A share never exceeds the number of positions, which is a u32.
    (share + EPSILON).floor() as u32
}

/// Which stage of the division serves a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Tier {
    /// Members with a priority, in a group with a promise (section 3.1).
    Promised,
    /// Groups without a promise (section 3.3), and members with priority 0.
    /// Served from what the promised tier leaves.
    PriorityZero,
    /// Identified users that no group lists. The spec does not mention them;
    /// they are served from what everyone else leaves.
    Ungrouped,
}

/// How strongly a request is kept running, strongest first. When work has to
/// be paused or moved out of memory, the last class goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// Carries its user's speed promise.
    Assured,
    /// Within its group's promise, without a speed promise.
    Extra,
    /// Runs on capacity its group borrowed above its promise.
    Borrowed,
    /// Served only while resources remain.
    PriorityZero,
}

/// Everything that is requested, grouped by who shares with whom.
#[derive(Debug, Clone, PartialEq)]
pub struct Demand<'a> {
    /// Nothing is divided yet: every share is 0.
    units: Vec<UnitShare<'a>>,
}

/// How the positions of a step are divided.
#[derive(Debug, Clone, PartialEq)]
pub struct Division<'a> {
    /// The units they were divided among: groups, a group's priority-0
    /// members, and the users without a group.
    pub units: Vec<UnitShare<'a>>,
}

/// One unit of the division between groups.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitShare<'a> {
    /// The group, or `None` for users without one.
    pub group: Option<&'a Group>,
    /// Positions it was given.
    pub share: f64,
    /// Its active users, by first arrival.
    pub users: Vec<UserShare<'a>>,
    /// The stage that serves it.
    pub(crate) tier: Tier,
    /// Positions its promise is worth.
    pub(crate) promised: f64,
}

/// One user's part of a unit. A user's weight counts once, whatever the
/// number of requests (section 3.2).
#[derive(Debug, Clone, PartialEq)]
pub struct UserShare<'a> {
    /// The user's identity.
    pub user: &'a str,
    /// Speed level that applies, 0 for none.
    pub level: Percent,
    /// Positions given to the assured requests.
    pub assured_share: f64,
    /// Sequences of the assured requests.
    pub assured_sequences: u32,
    /// Member priority; equal weights for users without a group.
    weight: u32,
    /// Positions given to the other requests.
    other_share: f64,
    /// Sequences of the other requests.
    other_sequences: u32,
    /// The user's requests, oldest first; the first ones are the assured.
    pub(crate) requests: Vec<Request<'a>>,
    pub(crate) assured_requests: usize,
}

/// One request's share.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RequestShare {
    /// The request.
    pub id: RequestId,
    /// Part of the steps each of its sequences is selected in, 0 to 1.
    pub share: f64,
    /// How strongly it is kept running.
    pub class: Class,
}

impl UserShare<'_> {
    /// All positions of the user.
    pub fn share(&self) -> f64 {
        self.assured_share + self.other_share
    }

    pub(crate) fn started(&self) -> u32 {
        self.requests
            .iter()
            .filter(|request| request.started)
            .map(|request| request.sequences)
            .sum()
    }
}

impl UnitShare<'_> {
    /// Sequences its users want to run.
    pub fn demand(&self) -> u32 {
        self.assured_demand() + self.users.iter().map(|u| u.other_sequences).sum::<u32>()
    }

    /// Sequences of its assured requests.
    pub fn assured_demand(&self) -> u32 {
        self.users.iter().map(|u| u.assured_sequences).sum()
    }

    /// Its assured requests.
    pub fn assured_requests(&self) -> impl Iterator<Item = &Request<'_>> {
        self.users
            .iter()
            .flat_map(|user| &user.requests[..user.assured_requests])
    }

    /// Whether its assured requests are selected in every step.
    pub fn assured_in_full(&self) -> bool {
        self.users
            .iter()
            .all(|u| u.assured_share + EPSILON >= f64::from(u.assured_sequences))
    }

    /// The highest speed level among users with an assured request, 0 if
    /// there is none.
    pub fn highest_level(&self) -> Percent {
        self.users
            .iter()
            .filter(|user| user.assured_sequences > 0)
            .map(|user| user.level)
            .max()
            .unwrap_or_default()
    }

    /// The class of a request when `before` sequences of its unit go first.
    pub(crate) fn class(&self, assured: bool, before: u32) -> Class {
        match self.tier {
            Tier::PriorityZero | Tier::Ungrouped => Class::PriorityZero,
            Tier::Promised if assured => Class::Assured,
            Tier::Promised if f64::from(before) < self.promised - EPSILON => Class::Extra,
            Tier::Promised => Class::Borrowed,
        }
    }
}

impl Division<'_> {
    /// The share and class of every request, oldest first.
    pub fn requests(&self) -> Vec<RequestShare> {
        let mut shares = Vec::new();
        for unit in &self.units {
            let mut others = Vec::new();
            for user in &unit.users {
                let (assured, rest) = user.requests.split_at(user.assured_requests);
                shares.extend(assured.iter().map(|request| RequestShare {
                    id: request.id,
                    share: per_sequence(user.assured_share, user.assured_sequences),
                    class: unit.class(true, 0),
                }));
                let share = per_sequence(user.other_share, user.other_sequences);
                others.extend(rest.iter().map(|request| (request, share)));
            }

            // The oldest requests are the ones inside the promise, so the
            // newest are the first to be paused.
            others.sort_by_key(|(request, _)| request.id);
            let mut before = unit.assured_demand();
            for (request, share) in others {
                shares.push(RequestShare {
                    id: request.id,
                    share,
                    class: unit.class(false, before),
                });
                before += request.sequences;
            }
        }
        shares.sort_by_key(|share| share.id);
        shares
    }
}

fn per_sequence(share: f64, sequences: u32) -> f64 {
    if sequences == 0 {
        0.0
    } else {
        (share / f64::from(sequences)).clamp(0.0, 1.0)
    }
}

/// Divides `positions` among `requests` by policy.
///
/// Every sequence wants one position. In order:
///
/// 1. each group with a promise, up to its promise or its demand;
/// 2. what is left, among groups with a promise and unmet demand, by group
///    priority (section 3.1);
/// 3. what is left, equally among groups without a promise (section 3.3) and
///    the priority-0 members of the other groups;
/// 4. what is left, equally among users without a group.
///
/// Inside a group, assured requests come first and the others share what
/// remains, both by member priority (section 3.2). At every stage a share
/// someone cannot use goes to the others.
pub fn divide<'a>(policy: &'a Policy, positions: u32, requests: &[Request<'a>]) -> Division<'a> {
    Demand::new(policy, requests).divide(positions)
}

impl<'a> Demand<'a> {
    /// Groups `requests` by `policy`.
    pub fn new(policy: &'a Policy, requests: &[Request<'a>]) -> Self {
        Self {
            units: units(policy, requests),
        }
    }

    /// The highest speed level that an assured request carries.
    pub fn highest_level(&self) -> Percent {
        let levels = self.units.iter().map(UnitShare::highest_level);
        levels.max().unwrap_or_default()
    }

    /// Divides `positions`, as [`divide`] describes.
    pub fn divide(self, positions: u32) -> Division<'a> {
        Division {
            units: share_among_units(self.units, f64::from(positions)),
        }
    }
}

fn share_among_units(mut units: Vec<UnitShare<'_>>, capacity: f64) -> Vec<UnitShare<'_>> {
    let demands: Vec<f64> = units.iter().map(|u| f64::from(u.demand())).collect();

    let mut left = capacity;
    for (unit, demand) in units.iter_mut().zip(&demands) {
        if let (Tier::Promised, Some(group)) = (unit.tier, unit.group) {
            unit.promised = group.promised_tps().of(capacity);
            unit.share = unit.promised.min(*demand);
            left -= unit.share;
        }
    }
    for tier in [Tier::Promised, Tier::PriorityZero, Tier::Ungrouped] {
        let claims: Vec<Claim> = units
            .iter()
            .zip(&demands)
            .map(|(unit, demand)| Claim {
                weight: match (tier, unit.group) {
                    (Tier::Promised, Some(group)) => group.priority(),
                    // Section 3.3: group priority does not apply.
                    _ => 1,
                },
                demand: if unit.tier == tier {
                    demand - unit.share
                } else {
                    0.0
                },
            })
            .collect();
        for (unit, extra) in units.iter_mut().zip(share_out(left, &claims)) {
            unit.share += extra;
            left -= extra;
        }
    }

    for unit in &mut units {
        divide_among_users(unit);
    }
    units
}

/// Groups the requests by unit and user, without shares.
fn units<'a>(policy: &'a Policy, requests: &[Request<'a>]) -> Vec<UnitShare<'a>> {
    let mut requests = requests.to_vec();
    requests.sort_by_key(|request| request.id);

    let mut units: Vec<UnitShare<'a>> = Vec::new();
    let mut unit_index = HashMap::new();
    let mut user_index = HashMap::new();
    for request in requests {
        let found = policy.lookup(request.user);
        let tier = match found {
            None => Tier::Ungrouped,
            Some((group, member)) if group.is_out_of_band() || member.priority() == 0 => {
                Tier::PriorityZero
            }
            Some(_) => Tier::Promised,
        };
        let group = found.map(|(group, _)| group);
        let unit = *unit_index
            .entry((group.map(Group::name), tier))
            .or_insert_with(|| {
                units.push(UnitShare {
                    group,
                    share: 0.0,
                    users: Vec::new(),
                    tier,
                    promised: 0.0,
                });
                units.len() - 1
            });
        let users = &mut units[unit].users;
        let user = *user_index.entry(request.user).or_insert_with(|| {
            users.push(UserShare {
                user: request.user,
                level: found.map_or_else(Percent::default, |(group, member)| {
                    group.speed_level_of(member)
                }),
                assured_share: 0.0,
                assured_sequences: 0,
                weight: found.map_or(1, |(_, member)| member.priority()),
                other_share: 0.0,
                other_sequences: 0,
                requests: Vec::new(),
                assured_requests: 0,
            });
            users.len() - 1
        });
        let user = &mut users[user];
        let assured_limit = match found {
            Some((_, member)) if !user.level.is_zero() => member.assured_requests().get(),
            _ => 0,
        };
        if user.requests.len() < usize::try_from(assured_limit).unwrap_or(usize::MAX) {
            user.assured_requests += 1;
            user.assured_sequences += request.sequences;
        } else {
            user.other_sequences += request.sequences;
        }
        user.requests.push(request);
    }
    units
}

/// Assured requests first, then the others, each by member priority.
fn divide_among_users(unit: &mut UnitShare<'_>) {
    let claims = |unit: &UnitShare<'_>, demand: fn(&UserShare<'_>) -> u32| -> Vec<Claim> {
        unit.users
            .iter()
            .map(|user| Claim {
                weight: user.weight,
                demand: f64::from(demand(user)),
            })
            .collect()
    };
    let assured = share_out(unit.share, &claims(unit, |user| user.assured_sequences));
    let left = unit.share - assured.iter().sum::<f64>();
    let others = share_out(left, &claims(unit, |user| user.other_sequences));
    for ((user, assured), other) in unit.users.iter_mut().zip(assured).zip(others) {
        user.assured_share = assured;
        user.other_share = other;
    }
}

struct Claim {
    weight: u32,
    demand: f64,
}

/// Divides `capacity` by weight, gives nobody more than their demand, and
/// redistributes what someone cannot use. Claims with weight 0 share, equally,
/// what the others leave.
fn share_out(capacity: f64, claims: &[Claim]) -> Vec<f64> {
    let mut given = vec![0.0; claims.len()];
    let (weighted, unweighted): (Vec<usize>, Vec<usize>) =
        (0..claims.len()).partition(|&i| claims[i].weight > 0);
    let left = fill(
        capacity,
        claims,
        weighted,
        |c| f64::from(c.weight),
        &mut given,
    );
    fill(left, claims, unweighted, |_| 1.0, &mut given);
    given
}

/// Serves `order` by `weight` and returns what is left of `capacity`.
fn fill(
    capacity: f64,
    claims: &[Claim],
    mut order: Vec<usize>,
    weight: impl Fn(&Claim) -> f64,
    given: &mut [f64],
) -> f64 {
    // Whoever needs the least per weight is satisfied first. Once one claim
    // takes only its fair part, so do all after it.
    let need = |i: &usize| claims[*i].demand / weight(&claims[*i]);
    order.sort_by(|a, b| need(a).total_cmp(&need(b)));
    let mut left = capacity.max(0.0);
    let mut weights: f64 = order.iter().map(|&i| weight(&claims[i])).sum();
    for i in order {
        let claim_weight = weight(&claims[i]);
        given[i] = (left * claim_weight / weights).min(claims[i].demand);
        left = (left - given[i]).max(0.0);
        weights -= claim_weight;
    }
    left
}
