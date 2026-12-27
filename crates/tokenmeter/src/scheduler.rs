//! Deciding who runs on vLLM, together with the scheduler plugin inside it.
//!
//! The [`Broker`] owns the queue of waiting requests and the one global
//! budget of positions. Its decisions reach vLLM as versioned rules over a
//! Unix socket ([`link`]); the plugin applies the last complete rules on
//! every decode step by itself and reports what happened.

mod broker;
pub mod link;
mod protocol;
mod replica;

pub use broker::{
    AssuranceStatus, BandStatus, Benchmarked, Broker, BrokerConfig, GroupStatus, Placement,
    Refusal, ReplicaStatus, Submission, Ticket,
};
pub use protocol::{Setup, Timing};
