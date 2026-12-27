//! Which waiting requests start now.
//!
//! A request starts only when it has a position. Someone who is owed whole
//! positions starts at once, even if every position is taken: the requests
//! that hold too many then take turns. A fraction of a position does not
//! justify that, so it waits until a position is free. Work beyond that stays
//! in the queue.

use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;

use crate::division::{EPSILON, Tier, whole_down};
use crate::{Class, Division, Request, RequestId, UnitShare, UserShare};

/// How many more sequences fit in the engine's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// For assured requests.
    pub assured: u32,
    /// For all others. Lower than `assured`, so that room for the next
    /// assured request stays free.
    pub others: u32,
}

/// Position-seconds each active user was entitled to but did not get.
///
/// Decides who takes the next free position among users who are all owed
/// less than a whole one. Users lose their balance when they go idle, so
/// nobody saves up credit.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    accounts: HashMap<String, Account>,
}

#[derive(Debug, Clone, Copy)]
struct Account {
    /// The balance; negative after getting more than the share.
    owed: f64,
    /// Positions the user is entitled to now and does not get.
    missing: f64,
}

impl Ledger {
    /// Lets `seconds` pass with the shares last given to
    /// [`follow`](Self::follow).
    pub fn advance(&mut self, seconds: f64) {
        for account in self.accounts.values_mut() {
            account.owed += account.missing * seconds;
        }
    }

    /// From now on users are entitled to the shares in `entitled` and get the
    /// ones in `served`. Users in neither are forgotten.
    pub fn follow(&mut self, entitled: &Division<'_>, served: &Division<'_>) {
        let mut missing: HashMap<&str, f64> =
            users(entitled).map(|u| (u.user, u.share())).collect();
        for user in users(served) {
            *missing.entry(user.user).or_default() -= user.share();
        }
        self.accounts.retain(|user, account| {
            let missing = missing.remove(user.as_str());
            account.missing = missing.unwrap_or_default();
            missing.is_some()
        });
        self.accounts
            .extend(missing.into_iter().map(|(user, missing)| {
                let new = Account { owed: 0.0, missing };
                (user.to_owned(), new)
            }));
    }

    fn owed(&self, user: &str) -> f64 {
        self.accounts.get(user).map_or(0.0, |account| account.owed)
    }
}

fn users<'d, 'a>(division: &'d Division<'a>) -> impl Iterator<Item = &'d UserShare<'a>> {
    division.units.iter().flat_map(|unit| &unit.users)
}

/// The waiting requests of `division` that start now, in starting order.
///
/// `division` must cover started and waiting requests. With `compact_first`,
/// compact requests go ahead of other waiting work of their class, because
/// they free memory once they finish.
pub fn admit(
    division: &Division<'_>,
    ledger: &Ledger,
    mut room: Room,
    compact_first: bool,
) -> Vec<RequestId> {
    let mut units: Vec<Unit<'_>> = division
        .units
        .iter()
        .map(|unit| Unit::new(unit, ledger, compact_first))
        .collect();
    let capacity = whole_up(division.units.iter().map(|unit| unit.share).sum());
    let mut nothing_runs = units.iter().all(|unit| unit.holding.held == 0);

    let mut starts = Vec::new();
    loop {
        let unit_spare = spare(capacity, units.iter().map(|unit| &unit.holding));
        let next = units
            .iter()
            .enumerate()
            .flat_map(|(index, unit)| unit.candidates(index, unit_spare))
            .filter(|candidate| {
                let free = match candidate.class {
                    Class::Assured => room.assured,
                    _ => room.others,
                };
                // An empty engine takes any request. One for more answers
                // than ever fit at once would otherwise wait forever.
                nothing_runs || candidate.request.sequences <= free
            })
            .min_by(Candidate::compare);
        let Some(Candidate {
            request,
            unit,
            user,
            ..
        }) = next
        else {
            return starts;
        };

        starts.push(request.id);
        nothing_runs = false;
        room.assured = room.assured.saturating_sub(request.sequences);
        room.others = room.others.saturating_sub(request.sequences);
        let unit = &mut units[unit];
        unit.holding.held += request.sequences;
        let user = &mut unit.users[user];
        user.holding.held += request.sequences;
        user.waiting.pop();
    }
}

/// What someone is entitled to and what they hold, in positions.
struct Holding {
    share: f64,
    /// Whole positions they may take at once.
    whole: u32,
    held: u32,
}

impl Holding {
    fn ceiling(&self) -> u32 {
        whole_up(self.share)
    }
}

/// Positions left for fractions of a position, given what everyone holds or
/// may take. Whoever holds more than their share adds what they hold too
/// much: those requests give up their turns.
fn spare<'h>(capacity: u32, holdings: impl Iterator<Item = &'h Holding>) -> i64 {
    let used: i64 = holdings
        .map(|holding| {
            let within = holding.held.min(holding.ceiling()).max(holding.whole);
            let excess = holding.held.saturating_sub(holding.ceiling());
            i64::from(within) - i64::from(excess)
        })
        .sum();
    i64::from(capacity) - used
}

struct Unit<'a> {
    unit: &'a UnitShare<'a>,
    holding: Holding,
    users: Vec<User<'a>>,
}

struct User<'a> {
    holding: Holding,
    owed: f64,
    /// Waiting requests, and whether each is assured; the next one to start
    /// is last.
    waiting: Vec<(bool, Request<'a>)>,
}

impl<'a> Unit<'a> {
    fn new(unit: &'a UnitShare<'a>, ledger: &Ledger, compact_first: bool) -> Self {
        let users: Vec<User<'a>> = unit
            .users
            .iter()
            .map(|user| {
                let mut waiting: Vec<_> = user
                    .requests
                    .iter()
                    .enumerate()
                    .filter(|(_, request)| !request.started)
                    .map(|(index, request)| (index < user.assured_requests, *request))
                    .collect();
                waiting.sort_by_key(|(assured, request)| {
                    Reverse((!assured, compact_first && !request.compact, request.id))
                });
                User {
                    holding: Holding {
                        share: user.share(),
                        whole: whole_down(user.share()),
                        held: user.started(),
                    },
                    owed: ledger.owed(user.user),
                    waiting,
                }
            })
            .collect();
        let whole = whole_down(unit.share);
        Self {
            unit,
            holding: Holding {
                share: unit.share,
                // However small a promise is, its group is not kept waiting
                // by borrowers.
                whole: if unit.tier == Tier::Promised && unit.share > EPSILON {
                    whole.max(1)
                } else {
                    whole
                },
                held: users.iter().map(|user| user.holding.held).sum(),
            },
            users,
        }
    }

    /// The next request of every user who may start one.
    fn candidates(&self, index: usize, unit_spare: i64) -> impl Iterator<Item = Candidate<'a>> {
        let user_spare = spare(
            self.holding.ceiling(),
            self.users.iter().map(|user| &user.holding),
        );
        // At its ceiling the unit takes nothing from others; a user can
        // still take a turn from another user of the same unit.
        let unit_may_start = self.holding.held >= self.holding.ceiling()
            || self.holding.held < self.holding.whole
            || unit_spare > 0;
        self.users
            .iter()
            .enumerate()
            .filter(move |(_, user)| {
                let holding = &user.holding;
                unit_may_start
                    && (holding.held < holding.whole
                        || (user_spare > 0 && holding.held < holding.ceiling()))
            })
            .filter_map(move |(position, user)| {
                let (assured, request) = *user.waiting.last()?;
                Some(Candidate {
                    request,
                    // Section 4.3: unmet promises come before new loans.
                    class: self.unit.class(assured, self.holding.held),
                    tier: self.unit.tier,
                    unit_missing: self.holding.share - f64::from(self.holding.held),
                    owed: user.owed,
                    unit: index,
                    user: position,
                })
            })
    }
}

struct Candidate<'a> {
    request: Request<'a>,
    class: Class,
    tier: Tier,
    unit_missing: f64,
    owed: f64,
    unit: usize,
    user: usize,
}

impl Candidate<'_> {
    /// Orders by who starts first. It matters when memory runs out before
    /// the positions do.
    fn compare(a: &Self, b: &Self) -> Ordering {
        (a.class, a.tier)
            .cmp(&(b.class, b.tier))
            .then_with(|| b.unit_missing.total_cmp(&a.unit_missing))
            .then_with(|| b.owed.total_cmp(&a.owed))
            .then_with(|| a.request.id.cmp(&b.request.id))
    }
}

fn whole_up(share: f64) -> u32 {
    (share - EPSILON).ceil().max(0.0) as u32
}
