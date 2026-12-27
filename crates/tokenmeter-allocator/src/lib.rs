//! The allocation rules of TokenMeter, without networking, clocks or global
//! state. Callers pass in the policy, the measured speeds, the requests and,
//! where a rule depends on time, the current time as a value.
//!
//! One decode step gives every selected request one token, so a *position*
//! (being selected in a step) is the unit everything is divided in. A share
//! of positions is the same share of output tokens, which is what spec
//! section 3 divides.
//!
//! - [`running_limit`]: how many positions there are, from the speed levels
//!   and the measured [`SpeedTable`]. [`LimitControl`] keeps it steady.
//! - [`divide`]: spec sections 3.1 to 3.3, then assured before other
//!   requests inside a group.
//! - [`admit`]: which waiting requests start now.
//! - [`Starvation`]: longer turns while memory is short.
//! - [`check`]: what a policy will cost on this server, before it is active.

mod admission;
mod check;
mod division;
mod limit;
mod request;
mod speed;
mod starvation;

pub use admission::{Ledger, Room, admit};
pub use check::{LevelReport, Oversold, PolicyCheck, UnusedAssurance, check};
pub use division::{Class, Demand, Division, RequestShare, UnitShare, UserShare, divide};
pub use limit::{ActiveBounds, LimitControl, RunningLimit, running_limit, split_limit};
pub use request::{Request, RequestId};
pub use speed::{SpeedTable, SpeedTableError};
pub use starvation::{Starvation, TurnRule};
